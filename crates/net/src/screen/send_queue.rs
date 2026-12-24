//! Fila de envio: empacota H.264, espaça os pacotes e nunca acumula atraso
//! (lógica pura).
//!
//! O pacer do `str0m` libera até 40 ms de dados de uma vez e não deixa descartar
//! o que já entrou, por isso o espaçamento e o descarte acontecem aqui.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use str0m::DATAGRAM_MTU_TARGET;
use str0m::unversioned::{H264Packetizer, Packetizer};

use super::VideoFrame;

/// Espaço para cabeçalho RTP, extensões, SRTP e o prefixo de RTX.
const RTP_OVERHEAD: usize = 80;
/// Fila mais velha que isso significa que a rede ou a CPU não acompanham.
const MAX_DELAY: Duration = Duration::from_millis(150);
/// Um quadro-chave enorme acelera o envio para caber neste tempo; senão ele
/// mesmo estouraria `MAX_DELAY` e provocaria outro quadro-chave.
const KEYFRAME_SPREAD: Duration = Duration::from_millis(100);
/// Atraso do timer que ainda é compensado. O tick padrão do Windows é de 15,6 ms.
const MAX_CATCH_UP: Duration = Duration::from_millis(20);
/// Agrupa pacotes para não acordar a cada um deles.
const GROUP: Duration = Duration::from_millis(1);

#[derive(Debug)]
pub struct Packet {
    pub payload: Vec<u8>,
    pub captured_at: Instant,
    /// Último pacote do quadro.
    pub marker: bool,
}

#[derive(Debug)]
struct Queued {
    packets: VecDeque<Vec<u8>>,
    captured_at: Instant,
    queued_at: Instant,
    /// Bits por segundo.
    min_rate: u64,
    started: bool,
}

#[derive(Debug)]
pub struct SendQueue {
    frames: VecDeque<Queued>,
    packetizer: H264Packetizer,
    needs_keyframe: bool,
    rate: u64,
    next_send: Instant,
    dropped: u64,
}

impl SendQueue {
    pub fn new(now: Instant, bitrate: u32) -> Self {
        let mut queue = Self {
            frames: VecDeque::new(),
            packetizer: H264Packetizer::default(),
            needs_keyframe: true,
            rate: 0,
            next_send: now,
            dropped: 0,
        };
        queue.set_bitrate(bitrate);
        queue
    }

    /// O dobro do alvo: um quadro comum sai em meio intervalo de quadro.
    pub fn set_bitrate(&mut self, bitrate: u32) {
        self.rate = 2 * u64::from(bitrate.max(1));
    }

    /// Nada mais sai até chegar um quadro-chave.
    pub fn needs_keyframe(&self) -> bool {
        self.needs_keyframe
    }

    /// Quadros descartados desde a última chamada.
    pub fn take_dropped(&mut self) -> u64 {
        std::mem::take(&mut self.dropped)
    }

    pub fn push(&mut self, frame: &VideoFrame, now: Instant) {
        let late = self
            .frames
            .iter()
            .find(|f| !f.started)
            .is_some_and(|f| now.saturating_duration_since(f.queued_at) > MAX_DELAY);
        if late {
            // O quadro já iniciado termina, para não deixar um pedaço no receptor.
            let before = self.frames.len();
            self.frames.retain(|f| f.started);
            self.dropped += (before - self.frames.len()) as u64;
            self.needs_keyframe = true;
        }
        if self.needs_keyframe && !frame.keyframe {
            self.dropped += 1;
            return;
        }
        let packets: VecDeque<_> = self
            .packetizer
            .packetize(DATAGRAM_MTU_TARGET - RTP_OVERHEAD, &frame.data)
            .unwrap_or_default()
            .into();
        if packets.is_empty() {
            self.dropped += 1;
            return;
        }
        self.needs_keyframe = false;
        if self.frames.is_empty() {
            self.next_send = self.next_send.max(now);
        }
        let min_rate = if frame.keyframe {
            (frame.data.len() as u64 * 8 * 1_000) / KEYFRAME_SPREAD.as_millis() as u64
        } else {
            0
        };
        self.frames.push_back(Queued {
            packets,
            captured_at: frame.captured_at,
            queued_at: now,
            min_rate,
            started: false,
        });
    }

    /// Próximo pacote vencido.
    pub fn pop(&mut self, now: Instant) -> Option<Packet> {
        let frame = self.frames.front_mut()?;
        if self.next_send > now + GROUP {
            return None;
        }
        let payload = frame.packets.pop_front()?;
        frame.started = true;
        let packet = Packet {
            captured_at: frame.captured_at,
            marker: frame.packets.is_empty(),
            payload,
        };
        let rate = self.rate.max(frame.min_rate);
        let bits = (packet.payload.len() + RTP_OVERHEAD) as u64 * 8;
        let earliest = now.checked_sub(MAX_CATCH_UP).unwrap_or(now);
        self.next_send =
            self.next_send.max(earliest) + Duration::from_nanos(bits * 1_000_000_000 / rate);
        if packet.marker {
            self.frames.pop_front();
        }
        Some(packet)
    }

    pub fn deadline(&self) -> Option<Instant> {
        self.frames.front().map(|_| self.next_send)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: Duration = Duration::from_millis(1);

    fn frame(len: usize, keyframe: bool, now: Instant) -> VideoFrame {
        let mut data = vec![0, 0, 0, 1, if keyframe { 0x65 } else { 0x41 }];
        data.resize(len, 0x55);
        VideoFrame {
            data,
            captured_at: now,
            keyframe,
        }
    }

    #[test]
    fn keyframe_is_spread_instead_of_bursting() {
        let mut now = Instant::now();
        let mut queue = SendQueue::new(now, 8_000_000);
        queue.push(&frame(100_000, true, now), now);
        let mut per_ms = Vec::new();
        while queue.deadline().is_some() {
            per_ms.push(std::iter::from_fn(|| queue.pop(now)).count());
            now += MS;
        }
        // 100 kB a 16 Mbps: cerca de 50 ms, poucos pacotes por milissegundo.
        assert!((45..=60).contains(&per_ms.len()), "{}", per_ms.len());
        assert!(per_ms.iter().all(|n| *n <= 4), "{per_ms:?}");
    }

    #[test]
    fn stalled_network_drops_until_the_next_keyframe() {
        let mut now = Instant::now();
        let mut queue = SendQueue::new(now, 8_000_000);
        queue.push(&frame(16_000, false, now), now);
        assert_eq!(queue.take_dropped(), 1, "nada sai antes do quadro-chave");

        queue.push(&frame(16_000, true, now), now);
        assert!(queue.pop(now).is_some());
        // Ninguém drena a fila por 300 ms.
        for _ in 0..18 {
            now += 17 * MS;
            queue.push(&frame(16_000, false, now), now);
        }
        assert!(queue.needs_keyframe());
        assert_eq!(queue.take_dropped(), 18);

        let fresh = now;
        queue.push(&frame(16_000, true, now), now);
        assert!(!queue.needs_keyframe());
        let mut last = None;
        while queue.deadline().is_some() {
            last = queue.pop(now).or(last);
            now += MS;
        }
        assert_eq!(last.unwrap().captured_at, fresh);
        assert!(now - fresh < 40 * MS, "o atraso antigo não se acumula");
    }
}
