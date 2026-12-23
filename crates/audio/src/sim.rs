//! Simulação determinística e acelerada de uma chamada longa.
//!
//! Dois emissores com clocks opostos (+ppm e −ppm) passam pelo pipeline real
//! de captura, por uma rede com perda e jitter, e chegam ao mesmo [`Mixer`].

use std::cmp::Reverse;
use std::collections::BinaryHeap;
use std::f32::consts::TAU;
use std::sync::mpsc::{Receiver, sync_channel};
use std::thread;

use crate::capture::{CaptureConfig, CapturePipeline};
use crate::jitter::JitterStats;
use crate::mixer::Mixer;
use crate::{BLOCK_SAMPLES, FRAME_SAMPLES, SAMPLE_RATE};

/// SplitMix64: suficiente para simulação e reprodutível em qualquer versão.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    /// Uniforme em `[0, 1)`.
    fn unit(&mut self) -> f64 {
        (self.next() >> 11) as f64 / (1u64 << 53) as f64
    }
}

const TABLE: usize = 1024;
/// Formantes (Hz) de cinco vogais.
const VOWELS: [[f32; 3]; 5] = [
    [730.0, 1090.0, 2440.0],
    [530.0, 1840.0, 2480.0],
    [270.0, 2290.0, 3010.0],
    [570.0, 840.0, 2410.0],
    [300.0, 870.0, 2240.0],
];

/// Fala sintética: vogais com formantes, sílabas a ~4 Hz e entonação variável.
///
/// O volume nunca zera dentro da fala, o que é o pior caso para compensar
/// clock: não há silêncio onde esconder a correção.
pub struct SpeechSynth {
    tables: Vec<[f32; TABLE]>,
    pitch: f32,
    phase: f32,
    sample: u64,
    rng: Rng,
}

impl SpeechSynth {
    pub fn new(pitch: f32, seed: u64) -> Self {
        let tables = VOWELS
            .iter()
            .map(|formants| {
                let mut table = [0.0f32; TABLE];
                for k in 1..=(4_000.0 / pitch) as usize {
                    let hz = k as f32 * pitch;
                    let gain: f32 = formants
                        .iter()
                        .zip([1.0, 0.6, 0.3])
                        .map(|(f, g)| g * (-((hz - f) / 130.0).powi(2)).exp())
                        .sum::<f32>()
                        + 0.05 / k as f32;
                    for (i, s) in table.iter_mut().enumerate() {
                        *s += gain * (TAU * (k * i % TABLE) as f32 / TABLE as f32).sin();
                    }
                }
                let peak = table.iter().fold(0.0f32, |m, s| m.max(s.abs()));
                table.map(|s| 0.4 * s / peak)
            })
            .collect();
        Self {
            tables,
            pitch,
            phase: 0.0,
            sample: 0,
            rng: Rng(seed),
        }
    }

    /// Escreve fala ou só o ruído de fundo do microfone.
    pub fn fill(&mut self, out: &mut [f32], speaking: bool) {
        const SYLLABLE: u64 = SAMPLE_RATE as u64 / 4;
        for s in out {
            let noise = (self.rng.unit() as f32 - 0.5) * 2e-4;
            let progress = (self.sample % SYLLABLE) as f32 / SYLLABLE as f32;
            let vowel = (self.sample / SYLLABLE).wrapping_mul(7) as usize % VOWELS.len();
            let seconds = (self.sample % (60 * u64::from(SAMPLE_RATE))) as f32 / SAMPLE_RATE as f32;
            self.sample += 1;
            if !speaking {
                *s = noise;
                continue;
            }
            // 0,6 e 0,35 Hz dão ciclos inteiros por minuto: fase contínua.
            let intonation =
                1.0 + 0.12 * (TAU * 0.6 * seconds).sin() + 0.05 * (TAU * 0.35 * seconds).sin();
            self.phase += self.pitch * intonation / SAMPLE_RATE as f32;
            self.phase -= self.phase.floor();
            let index = (self.phase * TABLE as f32) as usize % TABLE;
            let blend = (progress * 5.0).min(1.0);
            let previous = (vowel + VOWELS.len() - 7 % VOWELS.len()) % VOWELS.len();
            let wave =
                self.tables[vowel][index] * blend + self.tables[previous][index] * (1.0 - blend);
            let envelope = 0.625 - 0.375 * (TAU * progress).cos();
            *s = wave * envelope + noise;
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Schedule {
    /// Ciclos de 30 min: conversa com pausas, mute e 20 min de fala contínua.
    Mixed,
    /// Fala sem nenhuma pausa.
    Continuous,
}

impl Schedule {
    /// `(falando, pode transmitir)` no instante dado.
    fn at(self, ms: u64) -> (bool, bool) {
        if self == Self::Continuous {
            return (true, true);
        }
        let in_cycle = ms % (30 * 60_000);
        match in_cycle / 60_000 {
            // Mutado, mas com som no microfone.
            5..8 => (true, false),
            10.. => (true, true),
            _ => (in_cycle % 3_700 < 2_500, true),
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct SoakConfig {
    pub seconds: u64,
    pub drift_ppm: f64,
    /// Fração de pacotes perdidos, em `0.0..1.0`.
    pub loss: f64,
    pub mean_jitter_ms: f64,
    pub denoise: bool,
    pub schedule: Schedule,
}

const NETWORK_DELAY_MS: f64 = 30.0;
const MAX_JITTER_MS: f64 = 40.0;
/// Um em cada dois mil pacotes sofre um pico extra de 60 ms.
const SPIKE_CHANCE: f64 = 1.0 / 2_000.0;
const SPIKE_MS: f64 = 60.0;

/// Tolerância pedida para o atraso em torno do alvo.
pub const DELAY_TOLERANCE_MS: f64 = 20.0;
const MIN_FEC_SHARE: f64 = 0.5;
const MAX_UNDERRUN_SHARE: f64 = 0.005;

/// Frames lembrados por emissor (mais de um segundo além da fila máxima).
const SENT_HISTORY: usize = 512;

struct SentPacket {
    sent_at_us: u64,
    frame_index: u64,
    payload: Vec<u8>,
}

/// Roda um emissor em sua própria thread, um segundo de captura por vez.
fn spawn_sender(config: SoakConfig, index: usize, clock: f64) -> Receiver<Vec<SentPacket>> {
    let (tx, rx) = sync_channel(64);
    thread::spawn(move || {
        let mut synth = SpeechSynth::new([120.0, 205.0][index % 2], index as u64 + 1);
        let mut pipeline = CapturePipeline::new(CaptureConfig {
            denoise: config.denoise,
            ..CaptureConfig::default()
        })
        .expect("configuração Opus padrão é válida");
        // Um segundo extra: o clock lento ainda precisa cobrir o fim.
        for second in 0..=config.seconds {
            let mut batch = Vec::new();
            for i in 0..100 {
                let block = second * 100 + i;
                let (speaking, may_transmit) = config.schedule.at(block * 10);
                let mut mic = [0.0; BLOCK_SAMPLES];
                synth.fill(&mut mic, speaking);
                let sent_at_us = ((block + 1) as f64 * 10_000.0 * clock) as u64;
                pipeline
                    .process_block(&mic, None, may_transmit, |f| {
                        batch.push(SentPacket {
                            sent_at_us,
                            frame_index: f.frame_index,
                            payload: f.payload.to_vec(),
                        });
                    })
                    .expect("frame de tamanho fixo sempre codifica");
            }
            if tx.send(batch).is_err() {
                return;
            }
        }
    });
    rx
}

/// Média e contagem acumuladas.
#[derive(Clone, Copy, Debug, Default)]
struct Mean {
    sum: f64,
    count: u64,
}

impl Mean {
    fn add(&mut self, value: f64) {
        self.sum += value;
        self.count += 1;
    }

    fn get(self) -> f64 {
        self.sum / self.count.max(1) as f64
    }
}

#[derive(Clone, Copy, Debug)]
pub struct StreamReport {
    pub drift_ppm: f64,
    pub packets_sent: u64,
    pub packets_dropped: u64,
    pub mean_depth_ms: f64,
    pub mean_target_ms: f64,
    /// Maior diferença entre profundidade e alvo na média de um minuto.
    pub worst_minute_error_ms: f64,
    /// Atraso real captura → saída no primeiro e no último terço.
    pub early_delay_ms: f64,
    pub late_delay_ms: f64,
    pub playing_frames: u64,
    pub stats: JitterStats,
}

impl StreamReport {
    /// Critérios de aceite; devolve uma descrição por violação.
    pub fn violations(&self) -> Vec<String> {
        let mut out = Vec::new();
        let error = self.mean_depth_ms - self.mean_target_ms;
        if error.abs() > DELAY_TOLERANCE_MS {
            out.push(format!("fila média a {error:+.1} ms do alvo"));
        }
        let trend = self.late_delay_ms - self.early_delay_ms;
        if trend.abs() > DELAY_TOLERANCE_MS {
            out.push(format!("atraso real variou {trend:+.1} ms"));
        }
        let lost = self.stats.packets_lost;
        if lost > 0 && (self.stats.fec_recovered as f64) < lost as f64 * MIN_FEC_SHARE {
            out.push(format!(
                "FEC recuperou só {} de {lost} perdas",
                self.stats.fec_recovered
            ));
        }
        if self.stats.underruns as f64 > self.playing_frames as f64 * MAX_UNDERRUN_SHARE {
            out.push(format!(
                "{} underruns em {} frames",
                self.stats.underruns, self.playing_frames
            ));
        }
        if self.playing_frames == 0 {
            out.push("nenhum áudio foi reproduzido".into());
        }
        out
    }
}

/// `(chegada em µs, seq, timestamp, payload)`; ordena por chegada.
type InFlight = (u64, u16, u32, Vec<u8>);

struct Stream {
    source: Receiver<Vec<SentPacket>>,
    generated_until_us: f64,
    /// `(frame_index, enviado em µs)` recentes, para medir o atraso real.
    sent_at: Vec<(u64, u64)>,
    clock: f64,
    rng: Rng,
    seq: u16,
    /// Pacotes em trânsito, por horário de chegada.
    in_flight: BinaryHeap<Reverse<InFlight>>,
    report: StreamReport,
    depth: Mean,
    target: Mean,
    minute_error: Mean,
    early_delay: Mean,
    late_delay: Mean,
}

impl Stream {
    fn new(config: SoakConfig, index: usize, drift_ppm: f64) -> Self {
        // Clock adiantado: cada amostra dura menos tempo real.
        let clock = 1.0 / (1.0 + drift_ppm * 1e-6);
        Self {
            source: spawn_sender(config, index, clock),
            generated_until_us: 0.0,
            sent_at: vec![(u64::MAX, 0); SENT_HISTORY],
            clock,
            rng: Rng(0xD15C + index as u64),
            // Começa perto do wraparound para exercitá-lo cedo.
            seq: u16::MAX - 100,
            in_flight: BinaryHeap::new(),
            report: StreamReport {
                drift_ppm,
                packets_sent: 0,
                packets_dropped: 0,
                mean_depth_ms: 0.0,
                mean_target_ms: 0.0,
                worst_minute_error_ms: 0.0,
                early_delay_ms: 0.0,
                late_delay_ms: 0.0,
                playing_frames: 0,
                stats: JitterStats::default(),
            },
            depth: Mean::default(),
            target: Mean::default(),
            minute_error: Mean::default(),
            early_delay: Mean::default(),
            late_delay: Mean::default(),
        }
    }

    fn transmit(&mut self, config: &SoakConfig, now_us: u64) {
        while self.generated_until_us <= now_us as f64 {
            let Ok(batch) = self.source.recv() else {
                self.generated_until_us = f64::INFINITY;
                return;
            };
            self.generated_until_us += 1e6 * self.clock;
            for p in batch {
                let seq = self.seq;
                self.seq = self.seq.wrapping_add(1);
                self.report.packets_sent += 1;
                self.sent_at[p.frame_index as usize % SENT_HISTORY] = (p.frame_index, p.sent_at_us);
                // Sorteia sempre, para a perda não alterar o jitter dos demais.
                let lost = self.rng.unit() < config.loss;
                let jitter = -config.mean_jitter_ms * (1.0 - self.rng.unit()).ln();
                let spike = self.rng.unit() < SPIKE_CHANCE && config.mean_jitter_ms > 0.0;
                if lost {
                    self.report.packets_dropped += 1;
                    continue;
                }
                let delay = NETWORK_DELAY_MS
                    + jitter.min(MAX_JITTER_MS)
                    + if spike { SPIKE_MS } else { 0.0 };
                self.in_flight.push(Reverse((
                    p.sent_at_us + (delay * 1_000.0) as u64,
                    seq,
                    (p.frame_index as u32).wrapping_mul(FRAME_SAMPLES as u32),
                    p.payload,
                )));
            }
        }
    }

    fn observe(&mut self, mixer: &Mixer, id: u64, frame: u64, total_frames: u64) {
        let Some(jitter) = mixer.jitter(id) else {
            return;
        };
        let stats = jitter.stats();
        self.report.stats = stats;
        if let Some(timestamp) = jitter.playout_timestamp() {
            self.report.playing_frames += 1;
            let (depth, target) = (f64::from(stats.buffer_depth_ms), f64::from(stats.target_ms));
            self.depth.add(depth);
            self.target.add(target);
            self.minute_error.add(depth - target);

            // O timestamp dá a volta em 24,8 h; a simulação é mais curta.
            let index = u64::from(timestamp) / FRAME_SAMPLES as u64;
            let into_frame_ms = (timestamp % FRAME_SAMPLES as u32) as f64 / 48.0;
            let (sent_index, sent_us) = self.sent_at[index as usize % SENT_HISTORY];
            if sent_index != index {
                return self.close_minute(frame);
            }
            // O pacote sai quando o fim do frame é capturado.
            let captured_ms = sent_us as f64 / 1_000.0 - 20.0 + into_frame_ms;
            let delay = (frame + 1) as f64 * 20.0 - captured_ms;
            if frame < total_frames / 3 {
                self.early_delay.add(delay);
            } else if frame >= total_frames * 2 / 3 {
                self.late_delay.add(delay);
            }
        }
        self.close_minute(frame);
    }

    fn close_minute(&mut self, frame: u64) {
        if (frame + 1).is_multiple_of(3_000) {
            // Minutos quase todos em silêncio não dão média confiável.
            if self.minute_error.count > 1_000 {
                let error = self.minute_error.get().abs();
                self.report.worst_minute_error_ms = self.report.worst_minute_error_ms.max(error);
            }
            self.minute_error = Mean::default();
        }
    }

    fn finish(mut self) -> StreamReport {
        self.report.mean_depth_ms = self.depth.get();
        self.report.mean_target_ms = self.target.get();
        self.report.early_delay_ms = self.early_delay.get();
        self.report.late_delay_ms = self.late_delay.get();
        self.report
    }
}

/// Executa a simulação. `progress` recebe os minutos já simulados.
pub fn run_soak(
    config: SoakConfig,
    mut progress: impl FnMut(u64),
) -> Result<Vec<StreamReport>, opus::Error> {
    let mut mixer = Mixer::new();
    let mut streams = Vec::new();
    for (index, ppm) in [config.drift_ppm, -config.drift_ppm]
        .into_iter()
        .enumerate()
    {
        mixer.add_participant(index as u64)?;
        streams.push(Stream::new(config, index, ppm));
    }

    let total_frames = config.seconds * 50;
    let mut out = [0.0; FRAME_SAMPLES];
    for frame in 0..total_frames {
        let now_us = frame * 20_000;
        for (id, stream) in streams.iter_mut().enumerate() {
            stream.transmit(&config, now_us);
            while let Some(Reverse((arrival, ..))) = stream.in_flight.peek()
                && *arrival <= now_us
                && let Some(Reverse((arrival, seq, ts, payload))) = stream.in_flight.pop()
            {
                mixer.push_packet(id as u64, seq, ts, &payload, arrival);
            }
        }
        mixer.mix(&mut out);
        assert!(
            out.iter().all(|s| s.is_finite() && s.abs() <= 1.0),
            "saída inválida no frame {frame}"
        );
        for (id, stream) in streams.iter_mut().enumerate() {
            stream.observe(&mixer, id as u64, frame, total_frames);
        }
        if (frame + 1).is_multiple_of(3_000) {
            progress((frame + 1) / 3_000);
        }
    }
    Ok(streams.into_iter().map(Stream::finish).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_healthy(config: SoakConfig) -> Vec<StreamReport> {
        let reports = run_soak(config, |_| {}).unwrap();
        for r in &reports {
            assert_eq!(r.violations(), Vec::<String>::new(), "{r:#?}");
        }
        reports
    }

    /// 20 min a 500 ppm acumulam 600 ms, mais que 1,5 h a 100 ppm.
    #[test]
    fn continuous_speech_with_strong_drift_stays_at_target() {
        let reports = assert_healthy(SoakConfig {
            seconds: 20 * 60,
            drift_ppm: 500.0,
            loss: 0.0,
            mean_jitter_ms: 3.0,
            denoise: false,
            schedule: Schedule::Continuous,
        });
        for r in reports {
            assert!(r.stats.clock_drift_adjustments > 1_000, "{r:#?}");
        }
    }

    #[test]
    fn hundred_ppm_with_five_percent_loss_and_denoise() {
        let reports = assert_healthy(SoakConfig {
            seconds: 12 * 60,
            drift_ppm: 100.0,
            loss: 0.05,
            mean_jitter_ms: 3.0,
            denoise: true,
            schedule: Schedule::Mixed,
        });
        for r in reports {
            assert!(r.stats.fec_recovered > 100, "{r:#?}");
        }
    }
}
