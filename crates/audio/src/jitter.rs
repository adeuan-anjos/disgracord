//! Jitter buffer de um participante: ordenação, DTX, FEC/PLC e deriva de clock.
//!
//! Tudo é alocado na criação. O relógio é o de quem consome: cada [`pull`]
//! entrega 20 ms, e a fila é reconduzida ao alvo descartando ou inserindo
//! silêncio e, em fala contínua, reamostrando em ±0,5 %.
//!
//! [`pull`]: ParticipantJitterBuffer::pull

use crate::FRAME_SAMPLES;
use crate::codec::{MAX_PACKET_BYTES, VoiceDecoder, has_fec};
use crate::dsp::rms;

const SLOTS: i64 = 64;
const FRAME: i64 = FRAME_SAMPLES as i64;
const FRAME_MS: f32 = 20.0;
const SAMPLES_PER_MS: f32 = 48.0;

const MIN_TARGET_MS: f32 = 20.0;
const MAX_TARGET_MS: f32 = 60.0;
/// Alvo com jitter zero: um frame em uso mais folga para a fase de chegada.
const BASE_TARGET_MS: f32 = 25.0;
const JITTER_MARGIN: f32 = 3.0;
/// Folga extra com perda recente: o FEC de um frame viaja no pacote seguinte,
/// que precisa já estar na fila quando a falta é notada.
const LOSS_MARGIN_MS: f32 = 20.0;
/// Taxa de perda que ativa a folga inteira.
const LOSS_FOR_FULL_MARGIN: f32 = 0.02;
const LOSS_SMOOTHING: f32 = 1.0 / 256.0;

/// Histerese da reamostragem e ponto em que a correção para.
const SHRINK_ABOVE_MS: f32 = 20.0;
const GROW_BELOW_MS: f32 = 15.0;
const SETTLED_MS: f32 = 5.0;
/// Durante silêncio a correção é inaudível, então age mais cedo.
const SILENCE_SLACK_MS: f32 = 10.0;
/// Amostras de entrada a mais ou a menos por frame: 5/960 ≈ 0,5 %.
const RESAMPLE_STEP: usize = 5;

const DEPTH_SMOOTHING: f32 = 1.0 / 32.0;
/// Acima disso houve uma rajada após travamento: corta direto para o alvo.
const OVERFLOW_MS: f32 = 200.0;
/// PLC da Opus já decaiu depois de 100 ms.
const MAX_CONCEALED: u32 = 5;
const MAX_CONCEALABLE_GAP: i64 = 10;
/// Pacotes após um DTX que não entram no jitter (rajada do pre-roll).
const SPURT_GRACE: u32 = 3;
/// Abaixo de -60 dBFS o frame conta como silêncio.
const SILENCE_RMS: f32 = 1e-3;
/// Salto de `seq` que indica outra stream, e não perda.
const RESTART_DISTANCE: i64 = 1_000;
const RESTART_AFTER_LATE: u32 = 10;

const FIFO_SAMPLES: usize = FRAME_SAMPLES * 3;

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct JitterStats {
    pub jitter_ms: f32,
    /// Ocupação média (EWMA) antes de cada `pull`.
    pub buffer_depth_ms: f32,
    pub target_ms: f32,
    pub packets_received: u64,
    /// Pacotes ausentes na hora de tocar, recuperados por FEC ou não.
    pub packets_lost: u64,
    /// Pacotes que chegaram depois da hora de tocar.
    pub late_packets: u64,
    pub plc_frames: u64,
    pub fec_recovered: u64,
    /// Vezes em que a fila secou no meio da fala.
    pub underruns: u64,
    /// Frames reamostrados mais ajustes feitos em silêncio.
    pub clock_drift_adjustments: u64,
    pub overflow_drops: u64,
}

struct Slot {
    seq: Option<i64>,
    timestamp: i64,
    len: usize,
    data: [u8; MAX_PACKET_BYTES],
}

impl Slot {
    const EMPTY: Self = Self {
        seq: None,
        timestamp: 0,
        len: 0,
        data: [0; MAX_PACKET_BYTES],
    };

    fn payload(&self) -> &[u8] {
        &self.data[..self.len]
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    /// Silêncio: aguarda fila suficiente para começar um trecho de fala.
    Waiting {
        pulls: u32,
    },
    Playing,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Correction {
    None,
    Shrink,
    Grow,
}

pub struct ParticipantJitterBuffer {
    decoder: VoiceDecoder,
    slots: Box<[Slot]>,
    /// `(seq, timestamp)` estendidos mais altos já recebidos.
    newest: Option<(i64, i64)>,
    next_seq: i64,
    next_timestamp: i64,
    phase: Phase,
    correction: Correction,
    last_silent: bool,
    concealed: u32,
    insert_silence: bool,
    consecutive_late: u32,
    last_transit_ms: Option<f64>,
    spurt_grace: u32,
    /// Média móvel da taxa de perda.
    loss_rate: f32,
    fifo: Box<[f32; FIFO_SAMPLES]>,
    fifo_len: usize,
    stats: JitterStats,
}

impl ParticipantJitterBuffer {
    pub fn new() -> Result<Self, opus::Error> {
        Ok(Self {
            decoder: VoiceDecoder::new()?,
            slots: (0..SLOTS).map(|_| Slot::EMPTY).collect(),
            newest: None,
            next_seq: 0,
            next_timestamp: 0,
            phase: Phase::Waiting { pulls: 0 },
            correction: Correction::None,
            last_silent: true,
            concealed: 0,
            insert_silence: false,
            consecutive_late: 0,
            last_transit_ms: None,
            spurt_grace: 0,
            loss_rate: 0.0,
            fifo: Box::new([0.0; FIFO_SAMPLES]),
            fifo_len: 0,
            stats: JitterStats {
                target_ms: BASE_TARGET_MS,
                ..JitterStats::default()
            },
        })
    }

    pub fn stats(&self) -> JitterStats {
        self.stats
    }

    /// Há um trecho de fala em reprodução.
    pub fn is_playing(&self) -> bool {
        self.phase == Phase::Playing
    }

    /// Timestamp RTP da próxima amostra a sair, durante a fala.
    pub fn playout_timestamp(&self) -> Option<u32> {
        self.is_playing()
            .then_some((self.next_timestamp - self.fifo_len as i64) as u32)
    }

    /// Descarta a stream atual (nova sessão ou SSRC), preservando contadores.
    pub fn reset(&mut self) {
        for slot in &mut self.slots {
            slot.seq = None;
        }
        self.newest = None;
        self.phase = Phase::Waiting { pulls: 0 };
        self.correction = Correction::None;
        self.last_silent = true;
        self.concealed = 0;
        self.insert_silence = false;
        self.consecutive_late = 0;
        self.last_transit_ms = None;
        self.fifo_len = 0;
        if let Err(error) = self.decoder.reset() {
            tracing::warn!(%error, "falha ao reiniciar o decoder Opus");
        }
    }

    /// Recebe um pacote RTP. `arrival_us` é um relógio monotônico qualquer.
    pub fn push(&mut self, seq: u16, timestamp: u32, payload: &[u8], arrival_us: u64) {
        if payload.is_empty() || payload.len() > MAX_PACKET_BYTES {
            return;
        }
        self.stats.packets_received += 1;

        let (mut seq_ext, mut ts_ext) = self.extend(seq, timestamp);
        if self
            .newest
            .is_some_and(|(newest, _)| (seq_ext - newest).abs() > RESTART_DISTANCE)
        {
            self.reset();
            (seq_ext, ts_ext) = self.extend(seq, timestamp);
        }
        if self.newest.is_some() && seq_ext < self.next_seq {
            self.stats.late_packets += 1;
            self.consecutive_late += 1;
            if self.consecutive_late < RESTART_AFTER_LATE {
                return;
            }
            // O emissor recomeçou a contagem um pouco atrás.
            self.reset();
            (seq_ext, ts_ext) = self.extend(seq, timestamp);
        }
        self.consecutive_late = 0;

        if self.newest.is_none() {
            self.next_seq = seq_ext;
            self.next_timestamp = ts_ext;
        } else if seq_ext >= self.next_seq + SLOTS {
            self.record_lost(seq_ext - self.next_seq);
            for slot in &mut self.slots {
                slot.seq = None;
            }
            self.next_seq = seq_ext;
            self.phase = Phase::Waiting { pulls: 0 };
        }

        self.measure_jitter(seq_ext, ts_ext, arrival_us);
        if self.newest.is_none_or(|(newest, _)| seq_ext > newest) {
            self.newest = Some((seq_ext, ts_ext));
        }

        let slot = &mut self.slots[seq_ext.rem_euclid(SLOTS) as usize];
        if slot.seq == Some(seq_ext) {
            return;
        }
        slot.seq = Some(seq_ext);
        slot.timestamp = ts_ext;
        slot.len = payload.len();
        slot.data[..payload.len()].copy_from_slice(payload);
    }

    /// Entrega os próximos 20 ms. Devolve `false` se for silêncio absoluto.
    pub fn pull(&mut self, out: &mut [f32; FRAME_SAMPLES]) -> bool {
        self.track_depth();
        let need = match self.correction {
            Correction::None => FRAME_SAMPLES,
            Correction::Shrink => FRAME_SAMPLES + RESAMPLE_STEP,
            Correction::Grow => FRAME_SAMPLES - RESAMPLE_STEP,
        };
        if need != FRAME_SAMPLES {
            self.stats.clock_drift_adjustments += 1;
        }

        let mut audible = self.fifo_len > 0;
        let mut ends_in_silence = false;
        while self.fifo_len < need {
            let mut frame = [0.0; FRAME_SAMPLES];
            let produced = self.next_frame(&mut frame);
            audible |= produced;
            ends_in_silence = !produced;
            self.fifo[self.fifo_len..self.fifo_len + FRAME_SAMPLES].copy_from_slice(&frame);
            self.fifo_len += FRAME_SAMPLES;
        }

        if need == FRAME_SAMPLES {
            out.copy_from_slice(&self.fifo[..FRAME_SAMPLES]);
        } else {
            stretch(&self.fifo[..need], out);
        }
        self.fifo.copy_within(need..self.fifo_len, 0);
        self.fifo_len -= need;
        if ends_in_silence && !self.is_playing() {
            // A sobra é silêncio puro; mantê-la só atrasaria a próxima fala.
            self.fifo_len = 0;
        }
        audible
    }

    fn extend(&self, seq: u16, timestamp: u32) -> (i64, i64) {
        match self.newest {
            None => (i64::from(seq), i64::from(timestamp)),
            Some((newest_seq, newest_ts)) => (
                newest_seq + i64::from(seq.wrapping_sub(newest_seq as u16) as i16),
                newest_ts + i64::from(timestamp.wrapping_sub(newest_ts as u32) as i32),
            ),
        }
    }

    /// Jitter da RFC 3550 §6.4.1, sem contar pausas nem a rajada do pre-roll.
    fn measure_jitter(&mut self, seq: i64, timestamp: i64, arrival_us: u64) {
        let transit = arrival_us as f64 / 1_000.0 - timestamp as f64 / f64::from(SAMPLES_PER_MS);
        let previous = self.last_transit_ms.replace(transit);
        if let Some((newest_seq, newest_ts)) = self.newest
            && seq == newest_seq + 1
            && timestamp > newest_ts + FRAME
        {
            self.spurt_grace = SPURT_GRACE;
            return;
        }
        if self.spurt_grace > 0 {
            self.spurt_grace -= 1;
            return;
        }
        if let Some(previous) = previous {
            let deviation = (transit - previous).abs().min(200.0) as f32;
            self.stats.jitter_ms += (deviation - self.stats.jitter_ms) / 16.0;
            self.update_target();
        }
    }

    fn update_target(&mut self) {
        let loss_margin = LOSS_MARGIN_MS * (self.loss_rate / LOSS_FOR_FULL_MARGIN).min(1.0);
        self.stats.target_ms =
            (BASE_TARGET_MS + JITTER_MARGIN * self.stats.jitter_ms + loss_margin)
                .clamp(MIN_TARGET_MS, MAX_TARGET_MS);
    }

    fn record_lost(&mut self, count: i64) {
        self.stats.packets_lost += count as u64;
        for _ in 0..count.min(SLOTS) {
            self.loss_rate += (1.0 - self.loss_rate) * LOSS_SMOOTHING;
        }
        self.update_target();
    }

    fn queued_packets(&self) -> i64 {
        self.newest
            .map_or(0, |(newest, _)| (newest - self.next_seq + 1).max(0))
    }

    /// Conta por `seq`, e não por timestamp, para que DTX não pareça fila.
    fn depth_ms(&self) -> f32 {
        self.queued_packets() as f32 * FRAME_MS + self.fifo_len as f32 / SAMPLES_PER_MS
    }

    fn track_depth(&mut self) {
        if !self.is_playing() {
            self.correction = Correction::None;
            return;
        }
        let depth = self.depth_ms();
        self.stats.buffer_depth_ms += (depth - self.stats.buffer_depth_ms) * DEPTH_SMOOTHING;

        if depth > OVERFLOW_MS {
            let keep = (self.stats.target_ms / FRAME_MS).ceil() as i64;
            let first_kept = self.newest.map_or(0, |(newest, _)| newest - keep + 1);
            self.stats.overflow_drops += (first_kept - self.next_seq).max(0) as u64;
            self.next_seq = self.next_seq.max(first_kept);
            self.correction = Correction::None;
            self.phase = Phase::Waiting { pulls: 0 };
            return;
        }

        let error = self.stats.buffer_depth_ms - self.stats.target_ms;
        self.correction = match self.correction {
            Correction::None if error > SHRINK_ABOVE_MS => Correction::Shrink,
            Correction::None if error < -GROW_BELOW_MS => Correction::Grow,
            Correction::Shrink if error <= SETTLED_MS => Correction::None,
            Correction::Grow if error >= -SETTLED_MS => Correction::None,
            unchanged => unchanged,
        };
    }

    fn slot_index(&self, seq: i64) -> Option<usize> {
        let index = seq.rem_euclid(SLOTS) as usize;
        (self.slots[index].seq == Some(seq)).then_some(index)
    }

    fn first_available(&self) -> Option<(i64, usize)> {
        let (newest, _) = self.newest?;
        (self.next_seq..=newest).find_map(|seq| Some((seq, self.slot_index(seq)?)))
    }

    /// Produz 20 ms na linha do tempo do emissor. `false` = silêncio absoluto.
    fn next_frame(&mut self, out: &mut [f32; FRAME_SAMPLES]) -> bool {
        loop {
            if let Phase::Waiting { pulls } = self.phase {
                if !self.last_silent {
                    return self.fade_to_silence(out);
                }
                let Some((seq, index)) = self.first_available() else {
                    self.phase = Phase::Waiting { pulls: 0 };
                    self.next_timestamp += FRAME;
                    return false;
                };
                let queued_ms = self.queued_packets().min(SLOTS) - (seq - self.next_seq);
                let ready = queued_ms as f32 * FRAME_MS >= self.stats.target_ms
                    || pulls as f32 * FRAME_MS >= self.stats.target_ms;
                if !ready {
                    self.phase = Phase::Waiting { pulls: pulls + 1 };
                    self.next_timestamp += FRAME;
                    return false;
                }
                if self.start_spurt(seq, index, out) {
                    return true;
                }
                continue;
            }

            if std::mem::take(&mut self.insert_silence) {
                return true;
            }

            let Some(index) = self.slot_index(self.next_seq) else {
                match self.handle_missing(out) {
                    Some(produced) => return produced,
                    None => continue,
                }
            };

            if self.slots[index].timestamp - self.next_timestamp >= FRAME {
                // `seq` contínua com salto de timestamp: DTX, não perda.
                self.phase = Phase::Waiting { pulls: 0 };
                continue;
            }

            let slot = &mut self.slots[index];
            slot.seq = None;
            self.loss_rate -= self.loss_rate * LOSS_SMOOTHING;
            self.next_seq += 1;
            self.next_timestamp = slot.timestamp + FRAME;
            self.concealed = 0;
            if let Err(error) = self.decoder.decode(slot.payload(), out) {
                tracing::debug!(%error, "pacote Opus inválido");
                self.conceal(out);
            }
            self.last_silent = rms(out) < SILENCE_RMS;
            if self.last_silent {
                let error = self.stats.buffer_depth_ms - self.stats.target_ms;
                if error > SILENCE_SLACK_MS && self.queued_packets() > 0 {
                    self.stats.clock_drift_adjustments += 1;
                    self.stats.buffer_depth_ms -= FRAME_MS;
                    out.fill(0.0);
                    continue;
                }
                if error < -SILENCE_SLACK_MS {
                    self.stats.clock_drift_adjustments += 1;
                    self.stats.buffer_depth_ms += FRAME_MS;
                    self.insert_silence = true;
                }
            }
            return true;
        }
    }

    /// Sai do silêncio. Devolve `true` se já produziu áudio (FEC).
    fn start_spurt(&mut self, seq: i64, index: usize, out: &mut [f32; FRAME_SAMPLES]) -> bool {
        let missing = seq - self.next_seq;
        let timestamp = self.slots[index].timestamp;
        // A pausa tocada difere da pausa real: a fila voltou ao alvo aqui.
        if (timestamp - self.next_timestamp).abs() >= FRAME {
            self.stats.clock_drift_adjustments += 1;
        }
        self.record_lost(missing);
        self.next_seq = seq;
        self.next_timestamp = timestamp;
        self.phase = Phase::Playing;
        self.concealed = 0;
        self.stats.buffer_depth_ms = self.depth_ms();
        missing > 0 && self.recover_with_fec(index, out)
    }

    /// `next_seq` não está na fila. `None` pede nova avaliação do estado.
    fn handle_missing(&mut self, out: &mut [f32; FRAME_SAMPLES]) -> Option<bool> {
        let Some((seq, index)) = self.first_available() else {
            if self.last_silent {
                // O emissor entrou em DTX.
                self.phase = Phase::Waiting { pulls: 0 };
                return None;
            }
            if self.concealed == 0 {
                self.stats.underruns += 1;
            }
            if self.concealed >= MAX_CONCEALED {
                self.phase = Phase::Waiting { pulls: 0 };
                return None;
            }
            // `next_seq` fica: o pacote pode estar só atrasado.
            self.conceal(out);
            self.next_timestamp += FRAME;
            return Some(true);
        };

        let missing = seq - self.next_seq;
        let owed = (self.slots[index].timestamp - self.next_timestamp) / FRAME;
        if (self.last_silent && owed > missing) || missing > MAX_CONCEALABLE_GAP {
            self.phase = Phase::Waiting { pulls: 0 };
            return None;
        }
        if owed <= 0 {
            // O tempo destes pacotes já foi coberto por PLC.
            self.record_lost(missing);
            self.next_seq = seq;
            return None;
        }

        self.next_timestamp += FRAME;
        if owed == 1 || missing == 1 {
            self.record_lost(missing);
            self.next_seq = seq;
            if !self.recover_with_fec(index, out) {
                self.conceal(out);
            }
        } else {
            self.record_lost(1);
            self.next_seq += 1;
            self.conceal(out);
        }
        Some(true)
    }

    fn recover_with_fec(&mut self, index: usize, out: &mut [f32; FRAME_SAMPLES]) -> bool {
        let packet = self.slots[index].payload();
        if !has_fec(packet) || self.decoder.decode_fec(packet, out).is_err() {
            return false;
        }
        self.stats.fec_recovered += 1;
        self.concealed = 0;
        self.last_silent = rms(out) < SILENCE_RMS;
        true
    }

    fn conceal(&mut self, out: &mut [f32; FRAME_SAMPLES]) {
        self.stats.plc_frames += 1;
        self.concealed += 1;
        if let Err(error) = self.decoder.conceal(out) {
            tracing::debug!(%error, "PLC falhou");
            out.fill(0.0);
        }
    }

    /// Último frame antes do silêncio, com rampa para não estalar.
    fn fade_to_silence(&mut self, out: &mut [f32; FRAME_SAMPLES]) -> bool {
        if self.decoder.conceal(out).is_err() {
            out.fill(0.0);
        }
        for (i, s) in out.iter_mut().enumerate() {
            *s *= 1.0 - (i + 1) as f32 / FRAME_SAMPLES as f32;
        }
        self.last_silent = true;
        self.next_timestamp += FRAME;
        true
    }
}

/// Interpolação linear de `input` para 960 amostras.
///
/// A fase volta a zero a cada frame, então não há estado entre chamadas.
fn stretch(input: &[f32], out: &mut [f32; FRAME_SAMPLES]) {
    let step = input.len() as f32 / FRAME_SAMPLES as f32;
    for (i, o) in out.iter_mut().enumerate() {
        let position = i as f32 * step;
        let index = (position as usize).min(input.len() - 1);
        let next = input[(index + 1).min(input.len() - 1)];
        *o = input[index] + (next - input[index]) * (position - index as f32);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codec::{DEFAULT_BITRATE, VoiceEncoder};
    use crate::sim::SpeechSynth;

    const TS: u32 = FRAME_SAMPLES as u32;

    fn speech_packets(count: usize) -> Vec<Vec<u8>> {
        let mut encoder = VoiceEncoder::new(DEFAULT_BITRATE).unwrap();
        let mut synth = SpeechSynth::new(120.0, 5);
        let mut buf = [0; MAX_PACKET_BYTES];
        (0..count)
            .map(|_| {
                let mut pcm = [0.0; FRAME_SAMPLES];
                synth.fill(&mut pcm, true);
                encoder.encode(&pcm, &mut buf).unwrap().unwrap().to_vec()
            })
            .collect()
    }

    fn pull(jb: &mut ParticipantJitterBuffer) -> bool {
        jb.pull(&mut [0.0; FRAME_SAMPLES])
    }

    #[test]
    fn reorders_across_seq_and_timestamp_wraparound() {
        let packets = speech_packets(40);
        let mut jb = ParticipantJitterBuffer::new().unwrap();
        let base_seq = u16::MAX - 10;
        let base_ts = u32::MAX - 5 * TS;
        let mut order: Vec<usize> = (0..40).collect();
        for pair in order[1..].as_chunks_mut::<2>().0 {
            pair.swap(0, 1);
        }
        for (n, i) in order.into_iter().enumerate() {
            jb.push(
                base_seq.wrapping_add(i as u16),
                base_ts.wrapping_add(i as u32 * TS),
                &packets[i],
                n as u64 * 20_000,
            );
            if n >= 2 {
                pull(&mut jb);
            }
        }
        let s = jb.stats();
        assert_eq!((s.packets_lost, s.plc_frames, s.late_packets), (0, 0, 0));
        assert_eq!(s.packets_received, 40);
    }

    #[test]
    fn dtx_gap_is_neither_loss_nor_concealment() {
        let mut encoder = VoiceEncoder::new(DEFAULT_BITRATE).unwrap();
        let mut buf = [0; MAX_PACKET_BYTES];
        let mut jb = ParticipantJitterBuffer::new().unwrap();
        let mut seq = 0u16;
        for i in 0..1_000u32 {
            if let Some(p) = encoder.encode(&[0.0; FRAME_SAMPLES], &mut buf).unwrap() {
                jb.push(seq, i * TS, p, u64::from(i) * 20_000);
                seq += 1;
            }
            pull(&mut jb);
        }
        assert!(seq < 100, "DTX inativo");
        let s = jb.stats();
        assert_eq!(
            (s.packets_lost, s.plc_frames, s.underruns, s.fec_recovered),
            (0, 0, 0, 0)
        );
    }

    #[test]
    fn single_losses_use_fec_and_bursts_use_plc() {
        let packets = speech_packets(300);
        let mut jb = ParticipantJitterBuffer::new().unwrap();
        let mut dropped = 0;
        for (i, p) in packets.iter().enumerate() {
            // Primo com o período das sílabas, para não cair sempre no vale.
            let isolated = i % 23 == 22;
            let burst = (150..153).contains(&i);
            if isolated || burst {
                dropped += 1;
            } else {
                jb.push(i as u16, i as u32 * TS, p, i as u64 * 20_000);
            }
            if i >= 3 {
                pull(&mut jb);
            }
        }
        for _ in 0..3 {
            pull(&mut jb);
        }
        let s = jb.stats();
        assert!(s.packets_lost <= dropped && s.packets_lost >= dropped - 1);
        assert!(s.fec_recovered >= 6, "{s:?}");
        assert!(s.plc_frames >= 2, "{s:?}");
    }

    #[test]
    fn stall_burst_is_cut_back_to_target() {
        let packets = speech_packets(100);
        let mut jb = ParticipantJitterBuffer::new().unwrap();
        for (i, p) in packets.iter().enumerate() {
            let arrival = if (50..75).contains(&i) { 75 } else { i };
            jb.push(i as u16, i as u32 * TS, p, arrival as u64 * 20_000);
            if !(50..75).contains(&i) {
                pull(&mut jb);
            }
        }
        let s = jb.stats();
        assert!(s.overflow_drops > 0);
        assert!(s.buffer_depth_ms < 100.0, "{s:?}");
    }

    #[test]
    fn restarted_stream_is_accepted() {
        let packets = speech_packets(60);
        for (first, restart) in [(40_000u16, 100u16), (500, 440)] {
            let mut jb = ParticipantJitterBuffer::new().unwrap();
            for (i, p) in packets.iter().enumerate() {
                let i16 = i as u16;
                let seq = if i < 30 {
                    first + i16
                } else {
                    restart + i16 - 30
                };
                jb.push(seq, i as u32 * TS, p, i as u64 * 20_000);
                pull(&mut jb);
            }
            assert!(jb.is_playing(), "parou após reinício em {restart}");
        }
    }

    #[test]
    fn stretch_preserves_level_and_continuity() {
        for len in [955, 965] {
            let wave = |i: usize| (i as f32 * 440.0 * std::f32::consts::TAU / 48_000.0).sin();
            let input: Vec<f32> = (0..len).map(wave).collect();
            let mut out = [0.0; FRAME_SAMPLES];
            stretch(&input, &mut out);
            assert!((rms(&out) - rms(&input)).abs() < 0.01);
            // O maior degrau de um seno de 440 Hz é ~0,058 por amostra.
            assert!(out.windows(2).all(|w| (w[1] - w[0]).abs() < 0.07));
            assert!((wave(len) - out[FRAME_SAMPLES - 1]).abs() < 0.07);
        }
    }
}
