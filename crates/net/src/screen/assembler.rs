//! Remonta quadros H.264 a partir de pacotes RTP (lógica pura).
//!
//! O buffer de amostras do `str0m` espera centenas de milissegundos por um pacote
//! perdido, mesmo com um quadro-chave novo já completo na fila. Para vídeo ao vivo
//! o quadro-chave deve passar na frente, e a espera precisa de um teto.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use str0m::format::CodecExtra;
use str0m::unversioned::{Depacketizer, H264Depacketizer};

/// O NACK sai a cada 33 ms; antes disso não há o que concluir de um buraco.
const MIN_REPAIR: Duration = Duration::from_millis(100);
const MAX_REPAIR: Duration = Duration::from_millis(250);
/// Tempo extra em que o reparo ainda pode vencer o quadro-chave já pedido.
const LAST_CHANCE: Duration = Duration::from_millis(100);
/// Cerca de 4 s a 8 Mbps; só estoura se os prazos acima não forem consultados.
const MAX_PACKETS: usize = 4_096;
/// A perda é medida nos últimos 10 a 20 s.
const LOSS_WINDOW: Duration = Duration::from_secs(10);

#[derive(Clone, Debug)]
pub struct Packet {
    pub seq: u64,
    pub time: u64,
    pub marker: bool,
    pub payload: Arc<[u8]>,
    pub arrival: Instant,
}

#[derive(Debug)]
pub struct Frame {
    pub data: Vec<u8>,
    pub time: u64,
    pub keyframe: bool,
    /// Falso se houve quadros perdidos antes deste.
    pub contiguous: bool,
    pub arrival: Instant,
}

#[derive(Clone, Copy, Debug, Default)]
struct Reception {
    expected: u64,
    received: u64,
}

#[derive(Debug, Default)]
pub struct Assembler {
    packets: BTreeMap<u64, Packet>,
    /// Início do próximo quadro; `None` quando só um quadro-chave serve.
    next: Option<u64>,
    /// Tudo antes disto já foi entregue. Sem isto, retransmissões tardias
    /// poderiam remontar um quadro-chave antigo e voltar no tempo.
    delivered: u64,
    last_seq: Option<u64>,
    /// Perda na janela atual e na anterior: a conexão inteira diluiria uma piora.
    recent: [Reception; 2],
    window_start: Option<Instant>,
    /// Pacote que falta e desde quando.
    gap: Option<(u64, Instant)>,
    repair: Duration,
}

impl Assembler {
    /// Tempo que uma retransmissão leva para chegar com este RTT.
    pub fn set_rtt(&mut self, rtt: Duration) {
        self.repair = (Duration::from_millis(50) + rtt * 3 / 2).min(MAX_REPAIR);
    }

    fn repair(&self) -> Duration {
        self.repair.max(MIN_REPAIR)
    }

    pub fn push(&mut self, packet: Packet) {
        if packet.seq < self.delivered {
            return; // retransmissão tardia
        }
        if self.packets.len() >= MAX_PACKETS {
            self.packets.clear();
            self.next = None;
        }
        let start = *self.window_start.get_or_insert(packet.arrival);
        if packet.arrival.saturating_duration_since(start) >= LOSS_WINDOW {
            self.recent = [Reception::default(), self.recent[0]];
            self.window_start = Some(packet.arrival);
        }
        let seq = packet.seq;
        let last = self.last_seq.unwrap_or(seq.saturating_sub(1));
        self.last_seq = Some(last.max(seq));
        self.recent[0].expected += seq.saturating_sub(last);
        self.recent[0].received += u64::from(self.packets.insert(seq, packet).is_none());
    }

    /// Fração dos pacotes recentes que não chegou, nem por retransmissão.
    pub fn missing(&self) -> f32 {
        let expected = self.recent.iter().map(|r| r.expected).sum::<u64>();
        let received = self.recent.iter().map(|r| r.received).sum::<u64>();
        expected.saturating_sub(received) as f32 / expected.max(1) as f32
    }

    /// Falta uma referência, ou provavelmente vai faltar: vale pedir um
    /// quadro-chave enquanto a retransmissão ainda tem chance.
    pub fn wants_keyframe(&self, now: Instant) -> bool {
        self.next.is_none()
            || self
                .gap
                .is_some_and(|(_, since)| now >= since + self.repair())
    }

    /// Quando chamar [`Self::pop`] de novo mesmo sem pacotes novos.
    pub fn deadline(&self, now: Instant) -> Option<Instant> {
        let (_, since) = self.gap?;
        let suspect = since + self.repair();
        Some(if now < suspect {
            suspect
        } else {
            suspect + LAST_CHANCE
        })
    }

    /// Próximo quadro completo, em ordem.
    pub fn pop(&mut self, now: Instant) -> Option<Frame> {
        if let Some(next) = self.next {
            match self.scan(next) {
                Ok(last) => return self.take(next, last, true),
                Err(missing) => self.track_gap(missing, now),
            }
        }
        if (self.next.is_none() || self.gap.is_some())
            && let Some((first, last)) = self.complete_keyframe()
        {
            return self.take(first, last, false);
        }
        let expired = now.checked_sub(self.repair() + LAST_CHANCE);
        if let (Some((_, since)), Some(limit)) = (self.gap, expired)
            && since <= limit
        {
            self.next = None;
            self.gap = None;
        }
        if let (None, Some(limit)) = (self.next, expired) {
            // Pode ser o começo de um quadro-chave ainda incompleto; o resto já
            // não serve.
            self.packets.retain(|_, p| p.arrival > limit);
        }
        None
    }

    fn track_gap(&mut self, missing: u64, now: Instant) {
        let blocked = self.packets.range(missing..).next().is_some();
        self.gap = match self.gap {
            _ if !blocked => None,
            Some((seq, since)) if seq == missing => Some((seq, since)),
            _ => Some((missing, now)),
        };
    }

    /// Percorre o quadro que começa em `first`: último pacote ou o que falta.
    fn scan(&self, first: u64) -> Result<u64, u64> {
        let mut time = None;
        let mut seq = first;
        for (&found, packet) in self.packets.range(first..) {
            if found != seq {
                return Err(seq);
            }
            // Preenchimento do SFU ocupa números de sequência sem ser vídeo.
            if !packet.payload.is_empty() {
                // O marcador é só indicativo; a troca de carimbo também encerra.
                if time.is_some_and(|time| time != packet.time) {
                    return Ok(seq - 1);
                }
                time = Some(packet.time);
                if packet.marker {
                    return Ok(seq);
                }
            }
            seq += 1;
        }
        Err(seq)
    }

    /// O quadro-chave completo mais recente. O SPS sempre abre o quadro.
    fn complete_keyframe(&self) -> Option<(u64, u64)> {
        self.packets
            .values()
            .rev()
            .filter(|p| starts_with_sps(&p.payload))
            .find_map(|p| Some((p.seq, self.scan(p.seq).ok()?)))
    }

    fn take(&mut self, first: u64, last: u64, contiguous: bool) -> Option<Frame> {
        let rest = self.packets.split_off(&(last + 1));
        let mut packets = std::mem::replace(&mut self.packets, rest);
        self.next = Some(last + 1);
        self.delivered = last + 1;
        self.gap = None;

        let mut depacketizer = H264Depacketizer::default();
        let mut extra = CodecExtra::None;
        let mut data = Vec::new();
        let mut frame = None;
        for packet in packets.split_off(&first).values() {
            if packet.payload.is_empty() {
                continue;
            }
            if let Err(error) = depacketizer.depacketize(&packet.payload, &mut data, &mut extra) {
                tracing::debug!(%error, "quadro H.264 corrompido");
                self.next = None;
                return None;
            }
            frame.get_or_insert((packet.time, packet.arrival));
        }
        let (time, arrival) = frame?;
        Some(Frame {
            data,
            time,
            keyframe: matches!(extra, CodecExtra::H264(h264) if h264.is_keyframe),
            contiguous,
            arrival,
        })
    }
}

/// SPS sozinho ou no início de um STAP-A.
fn starts_with_sps(payload: &[u8]) -> bool {
    const SPS: u8 = 7;
    const STAP_A: u8 = 24;
    let kind = |byte: Option<&u8>| byte.map(|b| b & 0x1f);
    match kind(payload.first()) {
        Some(SPS) => true,
        Some(STAP_A) => kind(payload.get(3)) == Some(SPS),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: Duration = Duration::from_millis(1);

    /// Dois pacotes por quadro: os quadros-chave abrem com um SPS.
    fn frame(index: u64, keyframe: bool, now: Instant) -> [Packet; 2] {
        let packet = |offset, payload: &[u8]| Packet {
            seq: index * 2 + offset,
            time: index * 1_500,
            marker: offset == 1,
            payload: payload.into(),
            arrival: now,
        };
        if keyframe {
            [packet(0, &[0x67, 1, 2, 3]), packet(1, &[0x65, index as u8])]
        } else {
            [packet(0, &[0x41, 9]), packet(1, &[0x41, index as u8])]
        }
    }

    fn push_all(assembler: &mut Assembler, packets: [Packet; 2]) {
        for packet in packets {
            assembler.push(packet);
        }
    }

    fn drain(assembler: &mut Assembler, now: Instant) -> Vec<(u64, bool)> {
        std::iter::from_fn(|| assembler.pop(now))
            .map(|f| (f.time / 1_500, f.contiguous))
            .collect()
    }

    #[test]
    fn repaired_loss_keeps_every_frame_in_order() {
        let now = Instant::now();
        let mut assembler = Assembler::default();
        push_all(&mut assembler, frame(0, false, now));
        assert_eq!(drain(&mut assembler, now), [], "começa em um quadro-chave");
        assert!(assembler.wants_keyframe(now));

        push_all(&mut assembler, frame(1, true, now));
        let [lost, tail] = frame(2, false, now);
        assembler.push(tail);
        push_all(&mut assembler, frame(3, false, now));
        assert_eq!(drain(&mut assembler, now), [(1, false)]);

        let later = now + 60 * MS;
        assert!(!assembler.wants_keyframe(later));
        assembler.push(lost);
        assert_eq!(drain(&mut assembler, later), [(2, true), (3, true)]);
        assert_eq!(assembler.deadline(later), None);
    }

    #[test]
    fn keyframe_jumps_an_unrepaired_gap() {
        let now = Instant::now();
        let mut assembler = Assembler::default();
        push_all(&mut assembler, frame(1, true, now));
        push_all(&mut assembler, frame(3, false, now));
        assert_eq!(drain(&mut assembler, now), [(1, false)]);

        let suspect = assembler.deadline(now).unwrap();
        assert!(assembler.wants_keyframe(suspect));
        push_all(&mut assembler, frame(4, true, suspect));
        push_all(&mut assembler, frame(5, false, suspect));
        assert_eq!(drain(&mut assembler, suspect), [(4, false), (5, true)]);
    }

    #[test]
    fn unrepaired_gap_never_holds_old_video() {
        let now = Instant::now();
        let mut assembler = Assembler::default();
        push_all(&mut assembler, frame(1, true, now));
        push_all(&mut assembler, frame(3, false, now));
        assert_eq!(drain(&mut assembler, now), [(1, false)]);
        let end = now + 201 * MS;
        assert_eq!(drain(&mut assembler, end), []);
        assert!(assembler.packets.is_empty());
        assert!(assembler.wants_keyframe(end));

        // Um quadro-chave já entregue não volta por retransmissão.
        push_all(&mut assembler, frame(1, true, end));
        assert_eq!(drain(&mut assembler, end), []);
    }
}
