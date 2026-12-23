//! Lógica RTP pura (sem I/O): quando enviar Opus e como interpretar o que chega.

use std::time::{Duration, Instant};

use crate::SessionStats;

pub const OPUS_CLOCK_RATE: u32 = 48_000;
pub const FRAME_DURATION: Duration = Duration::from_millis(20);
pub const SAMPLES_PER_FRAME: u32 = 960;
/// Intervalo de keepalive em silêncio: 20 frames de 20 ms = 400 ms.
pub const DTX_INTERVAL_FRAMES: u64 = 20;
/// Frame Opus de silêncio (CELT fullband, 20 ms, mono; RFC 6716).
pub const OPUS_SILENCE: [u8; 3] = [0xF8, 0xFF, 0xFE];

/// Atraso máximo recuperado em rajada; além disso os frames são pulados.
const MAX_CATCH_UP_FRAMES: u64 = 5;

/// Pacote que o relógio decidiu enviar agora.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ScheduledPacket {
    pub seq: u64,
    pub timestamp: u32,
    /// Primeiro pacote após silêncio (RFC 7587 §4.2).
    pub marker: bool,
    pub is_dtx: bool,
    /// Instante nominal do frame.
    pub wallclock: Instant,
}

/// Agenda de envio numa grade fixa de 20 ms.
///
/// O timestamp RTP vem do índice do frame na grade, logo sempre avança na
/// proporção do tempo real, tanto em fala (960) quanto em silêncio (19 200).
#[derive(Debug)]
pub struct AudioClock {
    epoch: Instant,
    next_frame: u64,
    last_frame: Option<u64>,
    next_seq: u64,
    base_timestamp: u32,
    speaking: bool,
    in_silence: bool,
}

impl AudioClock {
    /// O primeiro pacote vence imediatamente, mesmo em silêncio.
    pub fn new(now: Instant, base_timestamp: u32, speaking: bool) -> Self {
        Self {
            epoch: now,
            next_frame: 0,
            last_frame: None,
            // ROC inicial precisa ser 0, então a sequência começa baixa.
            next_seq: 1,
            base_timestamp,
            speaking,
            in_silence: true,
        }
    }

    pub fn next_due(&self) -> Instant {
        self.instant_of(self.next_frame)
    }

    pub fn set_speaking(&mut self, now: Instant, speaking: bool) {
        if self.speaking == speaking {
            return;
        }
        self.speaking = speaking;
        let Some(last) = self.last_frame else { return };
        self.next_frame = if speaking {
            // Retoma já, sem esperar o resto do intervalo de 400 ms.
            (last + 1).max(self.frame_at(now))
        } else {
            last + DTX_INTERVAL_FRAMES
        };
    }

    /// Devolve o próximo pacote vencido. Chame em laço até `None`.
    pub fn poll(&mut self, now: Instant) -> Option<ScheduledPacket> {
        if now < self.next_due() {
            return None;
        }
        let current = self.frame_at(now);
        if current - self.next_frame > MAX_CATCH_UP_FRAMES {
            self.next_frame = current;
        }

        let frame = self.next_frame;
        let is_dtx = !self.speaking;
        let packet = ScheduledPacket {
            seq: self.next_seq,
            timestamp: self
                .base_timestamp
                .wrapping_add((frame as u32).wrapping_mul(SAMPLES_PER_FRAME)),
            marker: self.speaking && self.in_silence,
            is_dtx,
            wallclock: self.instant_of(frame),
        };

        self.next_seq += 1;
        self.last_frame = Some(frame);
        self.in_silence = is_dtx;
        self.next_frame = frame + if is_dtx { DTX_INTERVAL_FRAMES } else { 1 };
        Some(packet)
    }

    fn instant_of(&self, frame: u64) -> Instant {
        self.epoch + Duration::from_millis(frame * FRAME_DURATION.as_millis() as u64)
    }

    fn frame_at(&self, now: Instant) -> u64 {
        let elapsed = now.saturating_duration_since(self.epoch);
        (elapsed.as_millis() / FRAME_DURATION.as_millis()) as u64
    }
}

/// Sem áudio da engine por este tempo, a sessão envia silêncio sozinha: o SFU
/// descarta tracks ociosas e o microfone pode estar ausente ou bloqueado.
pub const KEEPALIVE_INTERVAL: Duration = Duration::from_secs(1);

/// Numera os pacotes vindos da engine de áudio, que dita o ritmo.
///
/// O timestamp acompanha o da engine enquanto ela for contínua. Depois de um
/// keepalive (ou no início) a relação entre as duas linhas do tempo é refeita a
/// partir do tempo decorrido, para que o timestamp nunca volte.
#[derive(Debug)]
pub struct ExternalClock {
    next_seq: u64,
    last_timestamp: u32,
    last_sent: Option<Instant>,
    created: Instant,
    /// Soma-se ao timestamp da engine. `None` exige nova sincronização.
    offset: Option<u32>,
    in_silence: bool,
}

impl ExternalClock {
    pub fn new(now: Instant, base_timestamp: u32) -> Self {
        Self {
            next_seq: 1, // ver `AudioClock::new`
            last_timestamp: base_timestamp,
            last_sent: None,
            created: now,
            offset: None,
            in_silence: true,
        }
    }

    /// Quando enviar o próximo keepalive. O primeiro é imediato.
    pub fn next_due(&self) -> Instant {
        self.last_sent
            .map_or(self.created, |at| at + KEEPALIVE_INTERVAL)
    }

    pub fn poll(&mut self, now: Instant) -> Option<ScheduledPacket> {
        if now < self.next_due() {
            return None;
        }
        self.offset = None;
        let timestamp = self.timestamp_at(now);
        Some(self.schedule(now, timestamp, true))
    }

    pub fn frame(&mut self, now: Instant, timestamp: u32, is_dtx: bool) -> ScheduledPacket {
        let offset = match self.offset {
            Some(offset) => offset,
            None => self.timestamp_at(now).wrapping_sub(timestamp),
        };
        self.offset = Some(offset);
        self.schedule(now, timestamp.wrapping_add(offset), is_dtx)
    }

    /// Timestamp proporcional ao tempo desde o último pacote, em frames inteiros.
    fn timestamp_at(&self, now: Instant) -> u32 {
        let Some(last) = self.last_sent else {
            return self.last_timestamp;
        };
        let elapsed = now.saturating_duration_since(last).as_millis();
        let frames = (elapsed / FRAME_DURATION.as_millis()).max(1) as u32;
        self.last_timestamp
            .wrapping_add(frames.wrapping_mul(SAMPLES_PER_FRAME))
    }

    fn schedule(&mut self, now: Instant, timestamp: u32, is_dtx: bool) -> ScheduledPacket {
        let packet = ScheduledPacket {
            seq: self.next_seq,
            timestamp,
            marker: !is_dtx && self.in_silence,
            is_dtx,
            wallclock: now,
        };
        self.next_seq += 1;
        self.last_timestamp = timestamp;
        self.last_sent = Some(now);
        self.in_silence = is_dtx;
        packet
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Arrival {
    First,
    Contiguous,
    /// `seq` contínua com salto de timestamp: o emissor ficou em silêncio.
    DtxJump {
        skipped_samples: u64,
    },
    /// `seq` saltou: há pacotes perdidos ou ainda em trânsito.
    Loss {
        missing: u64,
    },
    /// `seq` anterior à maior já vista.
    Late,
}

/// Classifica os pacotes de uma stream. Recebe `seq` e timestamp já estendidos.
#[derive(Debug, Default)]
pub struct ArrivalTracker {
    last: Option<(u32, u64, u64)>,
}

impl ArrivalTracker {
    pub fn observe(&mut self, ssrc: u32, seq: u64, timestamp: u64) -> Arrival {
        // SSRC novo significa outra stream: não há continuidade a comparar.
        let Some((_, last_seq, last_ts)) = self.last.filter(|(s, ..)| *s == ssrc) else {
            self.last = Some((ssrc, seq, timestamp));
            return Arrival::First;
        };
        if seq <= last_seq {
            return Arrival::Late;
        }
        self.last = Some((ssrc, seq, timestamp));

        let missing = seq - last_seq - 1;
        if missing > 0 {
            return Arrival::Loss { missing };
        }
        let frame = u64::from(SAMPLES_PER_FRAME);
        match timestamp.saturating_sub(last_ts) {
            delta if delta > frame => Arrival::DtxJump {
                skipped_samples: delta - frame,
            },
            _ => Arrival::Contiguous,
        }
    }
}

impl SessionStats {
    pub fn record_arrival(&mut self, mid: &str, arrival: Arrival) {
        self.rx_packets += 1;
        match self.rx_by_mid.get_mut(mid) {
            Some(count) => *count += 1,
            None => {
                self.rx_by_mid.insert(mid.to_owned(), 1);
            }
        }
        match arrival {
            Arrival::First | Arrival::Contiguous => {}
            Arrival::DtxJump { .. } => self.dtx_jumps += 1,
            Arrival::Loss { missing } => {
                self.seq_gaps += 1;
                self.lost_packets += missing;
            }
            Arrival::Late => {
                self.late_packets += 1;
                self.lost_packets = self.lost_packets.saturating_sub(1);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn external_clock_follows_the_engine_and_covers_its_silence() {
        let start = Instant::now();
        let ms = |n| start + Duration::from_millis(n);
        let mut clock = ExternalClock::new(start, 10_000);

        // Primeiro keepalive imediato; depois o áudio da engine assume.
        let first = clock.poll(start).unwrap();
        assert!(first.is_dtx && first.timestamp == 10_000 && first.seq == 1);
        assert_eq!(clock.poll(ms(500)), None);
        let a = clock.frame(ms(500), 777, false);
        assert!(a.marker);
        assert_eq!(a.timestamp, 10_000 + 25 * 960);
        // Rajada: o intervalo é o da engine, não o do relógio.
        let b = clock.frame(ms(501), 777 + 960, false);
        assert_eq!((b.timestamp - a.timestamp, b.marker), (960, false));
        // DTX da própria engine preserva o salto dela.
        let c = clock.frame(ms(900), 777 + 960 * 21, true);
        assert_eq!(c.timestamp - b.timestamp, 960 * 20);

        // Engine parada: keepalive a cada segundo.
        assert_eq!(clock.next_due(), ms(1_900));
        let d = clock.poll(ms(1_900)).unwrap();
        assert_eq!(d.timestamp - c.timestamp, 48_000);
        // Volta com outra base (pipeline recriado) sem retroceder.
        let e = clock.frame(ms(1_920), 0, false);
        assert_eq!((e.timestamp - d.timestamp, e.marker, e.seq), (960, true, 6));
    }

    fn ms(v: u64) -> Duration {
        Duration::from_millis(v)
    }

    #[test]
    fn dtx_is_not_loss_and_loss_is_not_dtx() {
        let mut t = ArrivalTracker::default();
        let mut stats = SessionStats::default();
        let packets = [
            (10, 1_000, Arrival::First),
            (11, 1_960, Arrival::Contiguous),
            // 400 ms de silêncio com seq contínua.
            (
                12,
                1_960 + 19_200,
                Arrival::DtxJump {
                    skipped_samples: 18_240,
                },
            ),
            // Dois pacotes sumiram; o timestamp também salta, mas é perda.
            (15, 21_160 + 2_880, Arrival::Loss { missing: 2 }),
            (14, 21_160 + 1_920, Arrival::Late),
            (16, 21_160 + 3_840, Arrival::Contiguous),
        ];
        for (seq, ts, expected) in packets {
            let got = t.observe(7, seq, ts);
            assert_eq!(got, expected, "seq {seq}");
            stats.record_arrival("a", got);
        }
        assert_eq!(stats.rx_packets, 6);
        assert_eq!(stats.rx_by_mid["a"], 6);
        assert_eq!(stats.dtx_jumps, 1);
        assert_eq!(stats.seq_gaps, 1);
        assert_eq!(stats.late_packets, 1);
        assert_eq!(stats.lost_packets, 1);
    }

    #[test]
    fn new_ssrc_restarts_tracking() {
        let mut t = ArrivalTracker::default();
        t.observe(1, 500, 1_000);
        assert_eq!(t.observe(2, 3, 90_000), Arrival::First);
    }

    #[test]
    fn muted_start_sends_immediately_then_every_400ms_for_ten_minutes() {
        let start = Instant::now();
        let mut clock = AudioClock::new(start, u32::MAX - 100, false);
        let mut previous: Option<ScheduledPacket> = None;
        let mut count = 0;
        while clock.next_due() < start + Duration::from_secs(600) {
            let now = clock.next_due();
            let p = clock.poll(now).unwrap();
            assert!(p.is_dtx && !p.marker);
            if let Some(prev) = previous {
                assert_eq!(p.seq, prev.seq + 1);
                assert_eq!(p.timestamp.wrapping_sub(prev.timestamp), 19_200);
                assert_eq!(p.wallclock - prev.wallclock, ms(400));
            } else {
                assert_eq!(p.wallclock, start);
            }
            previous = Some(p);
            count += 1;
        }
        assert_eq!(count, 1_500);
    }

    #[test]
    fn transitions_keep_timestamp_proportional_to_time() {
        let start = Instant::now();
        let mut clock = AudioClock::new(start, 0, true);
        assert!(clock.poll(start).unwrap().marker);
        let p = clock.poll(start + ms(20)).unwrap();
        assert_eq!((p.timestamp, p.marker), (960, false));

        clock.set_speaking(start + ms(25), false);
        assert_eq!(clock.next_due(), start + ms(420));
        assert!(clock.poll(start + ms(420)).unwrap().is_dtx);

        // Volta a falar 130 ms depois: retoma sem esperar os 400 ms.
        clock.set_speaking(start + ms(550), true);
        let p = clock.poll(start + ms(550)).unwrap();
        assert_eq!(p.timestamp, 27 * 960);
        assert!(p.marker && !p.is_dtx);
    }

    #[test]
    fn fast_toggle_never_repeats_a_timestamp() {
        let start = Instant::now();
        let mut clock = AudioClock::new(start, 0, true);
        clock.poll(start).unwrap();
        clock.set_speaking(start + ms(1), false);
        clock.set_speaking(start + ms(2), true);
        assert_eq!(clock.poll(start + ms(2)), None);
        assert_eq!(clock.poll(start + ms(20)).unwrap().timestamp, 960);
    }

    #[test]
    fn long_stall_skips_instead_of_bursting() {
        let start = Instant::now();
        let mut clock = AudioClock::new(start, 0, true);
        clock.poll(start).unwrap();
        let now = start + ms(2_000);
        let p = clock.poll(now).unwrap();
        assert_eq!((p.seq, p.timestamp), (2, 100 * 960));
        assert_eq!(clock.poll(now), None);
    }
}
