//! Medição do caminho inteiro: captura → codificação → decodificação.

use std::io::{BufRead, BufReader};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::RecvTimeoutError;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use serde::Serialize;

use crate::decoder::Decoder;
use crate::gpu::{self, Gpu};
use crate::platform::{MediaRuntime, process_cpu_time};
use crate::share::{ScreenShare, ShareConfig, ShareEnd};
use crate::sources::SourceId;
use crate::stats::{one_percent_low_fps, percentile};
use crate::{SyntheticOptions, VideoFrame, Viewer, ViewerConfig, ViewerNotice, ViewerStats};

/// O começo fica fora da conta: primeiro quadro-chave e aquecimento da GPU.
const WARM_UP: Duration = Duration::from_secs(2);

/// Janela de teste num processo à parte, para não entrar na conta de CPU.
pub struct Synthetic {
    child: Child,
    pub id: SourceId,
}

impl Synthetic {
    pub fn spawn(adapter: Option<u32>, options: &SyntheticOptions) -> Result<Self> {
        let mut command = Command::new(std::env::current_exe()?);
        command.arg("synthetic").args(options.to_args());
        if let Some(adapter) = adapter {
            command.args(["--adapter", &adapter.to_string()]);
        }
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()?;
        let mut line = String::new();
        let output = child.stdout.take().context("saída da fonte de teste")?;
        BufReader::new(output).read_line(&mut line)?;
        match line.trim().parse() {
            Ok(id) => Ok(Self { child, id }),
            Err(error) => {
                let _ = child.kill();
                Err(error).context("a fonte de teste não abriu")
            }
        }
    }
}

impl Drop for Synthetic {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[derive(Debug, Clone)]
pub struct BenchConfig {
    pub share: ShareConfig,
    pub seconds: u32,
    /// Pede um quadro-chave a cada tantos segundos (0 = nunca).
    pub keyframe_every: u32,
    /// Taxas seguintes: o tempo é dividido por igual entre a inicial e estas.
    pub bitrate_steps: Vec<u32>,
    /// Com show, perde um quadro a cada tantos, como uma rede ruim (0 = nunca).
    pub lose_every: u32,
    /// Mostra na janela de exibição em vez de só decodificar.
    pub show: bool,
}

#[derive(Debug, Serialize)]
pub struct BenchReport {
    pub adapter: String,
    pub encoder: String,
    pub source: String,
    pub seconds: f64,
    pub fps: f64,
    pub interval_ms_p50: f64,
    pub interval_ms_p99: f64,
    pub fps_1pct_low: f64,
    pub encode_ms_p50: f64,
    pub encode_ms_p99: f64,
    /// Do horário do quadro na grade até sair codificado: inclui a espera pelo encoder.
    pub total_ms_p50: f64,
    pub total_ms_p99: f64,
    pub decode_ms_p50: f64,
    pub decode_ms_p99: f64,
    pub decoded: u64,
    pub decode_errors: u64,
    pub repeated: u64,
    pub skipped: u64,
    pub dropped: u64,
    pub kbps_mean: f64,
    pub kbps_stddev: f64,
    pub kbps_peak: f64,
    pub kbps: Vec<u64>,
    pub keyframes: u64,
    pub largest_keyframe_kb: f64,
    pub largest_frame_kb: f64,
    /// Percentual de um núcleo.
    pub cpu_core_percent: f64,
    pub viewer: Option<ViewerStats>,
}

/// Quem recebe os quadros: só o decoder, ou a janela de exibição.
enum Sink {
    Decoder {
        decoder: Decoder,
        _gpu: Gpu,
    },
    Window {
        viewer: Viewer,
        notices: std::sync::mpsc::Receiver<ViewerNotice>,
    },
}

pub fn run(config: &BenchConfig) -> Result<BenchReport> {
    let _runtime = MediaRuntime::enter()?;
    let (share, frames) = ScreenShare::start(config.share.clone())?;
    share.record_latencies();
    let mut sink = if config.show {
        let (viewer, notices) = Viewer::open(ViewerConfig {
            title: "Tela de teste".into(),
            adapter: config.share.adapter,
            hide_from_capture: false,
        })?;
        Sink::Window { viewer, notices }
    } else {
        // Outro dispositivo na mesma placa, como seria no computador de quem assiste.
        let name = share.stats().adapter;
        let adapters = gpu::adapters()?;
        let adapter = adapters.iter().find(|a| a.name == name);
        let gpu = Gpu::new(adapter.context("placa da captura não encontrada")?)?;
        Sink::Decoder {
            decoder: Decoder::new(&gpu)?,
            _gpu: gpu,
        }
    };

    let begin = Instant::now() + WARM_UP;
    let end = begin + Duration::from_secs(config.seconds.into());
    let span = (end - begin) / (config.bitrate_steps.len() as u32 + 1);
    let mut steps = (1u32..).zip(&config.bitrate_steps).peekable();
    let mut next_keyframe = begin;
    let mut measured = None;
    let (mut arrivals, mut totals, mut decode_ms) = (vec![], vec![], vec![]);
    let mut bytes = vec![0u64; config.seconds as usize];
    let (mut decoded, mut decode_errors, mut keyframes) = (0, 0, 0);
    let (mut largest_keyframe, mut largest_frame) = (0, 0);
    let mut time = 0;
    let (mut received, mut lost) = (0u32, false);
    loop {
        let now = Instant::now();
        if now >= end {
            break;
        }
        if now >= begin {
            if measured.is_none() {
                measured = Some((share.stats(), process_cpu_time()));
                share.record_latencies();
            }
            if config.keyframe_every > 0 && now >= next_keyframe {
                share.request_keyframe();
                next_keyframe = now + Duration::from_secs(config.keyframe_every.into());
            }
        }
        if let Some((_, &bitrate)) = steps.next_if(|&(n, _)| now >= begin + span * n) {
            share.set_bitrate(bitrate);
        }
        if let Sink::Window { notices, .. } = &sink {
            match notices.try_recv() {
                Ok(ViewerNotice::KeyframeNeeded) => share.request_keyframe(),
                Ok(ViewerNotice::Closed) => break,
                Ok(ViewerNotice::Failed(reason)) => bail!(reason),
                Err(_) => {}
            }
        }
        let frame: VideoFrame = match frames.recv_timeout(Duration::from_millis(100)) {
            Ok(frame) => frame,
            Err(RecvTimeoutError::Timeout) => continue,
            Err(RecvTimeoutError::Disconnected) => match share.wait() {
                ShareEnd::Failed(reason) => bail!(reason),
                end => bail!("a transmissão terminou antes da hora: {end:?}"),
            },
        };
        let arrived = Instant::now();
        let size = frame.data.len();
        if let Some(offset) = arrived.checked_duration_since(begin)
            && let Some(second) = bytes.get_mut(offset.as_secs() as usize)
        {
            *second += size as u64;
            arrivals.push(arrived);
            totals.push(ms(arrived.saturating_duration_since(frame.captured_at)));
            largest_frame = largest_frame.max(size);
            if frame.keyframe {
                keyframes += 1;
                largest_keyframe = largest_keyframe.max(size);
            }
        }
        match &mut sink {
            Sink::Decoder { decoder, .. } => {
                time += 166_667;
                let result = decoder.decode(&frame.data, time);
                if arrived >= begin {
                    decode_ms.push(ms(arrived.elapsed()));
                    match result {
                        Ok(out) => {
                            decoded += out.iter().filter(|f| !f.corrupted).count() as u64;
                            decode_errors += out.iter().filter(|f| f.corrupted).count() as u64;
                        }
                        Err(_) => decode_errors += 1,
                    }
                }
            }
            Sink::Window { viewer, .. } => {
                received += 1;
                if config.lose_every > 0 && received.is_multiple_of(config.lose_every) {
                    lost = true;
                } else {
                    viewer.push(frame.data, frame.keyframe, !std::mem::take(&mut lost));
                }
            }
        }
    }

    let (before, cpu) = measured.context("o teste terminou antes de começar a medir")?;
    let cpu = process_cpu_time().saturating_sub(cpu);
    let seconds = begin.elapsed().as_secs_f64();
    let mut encode_ms = share.take_latencies();
    let after = share.stats();
    let viewer = match &sink {
        Sink::Window { viewer, .. } => Some(viewer.stats()),
        Sink::Decoder { .. } => None,
    };
    share.stop();
    drop(sink);

    let mut intervals: Vec<f64> = arrivals.windows(2).map(|w| ms(w[1] - w[0])).collect();
    // A janela pode ter sido fechada antes do fim: só contam os segundos completos.
    bytes.truncate(seconds as usize);
    let kbps: Vec<f64> = bytes.iter().map(|&b| b as f64 * 8.0 / 1000.0).collect();
    let mean = kbps.iter().sum::<f64>() / kbps.len().max(1) as f64;
    let variance = kbps.iter().map(|v| (v - mean).powi(2)).sum::<f64>() / kbps.len().max(1) as f64;
    Ok(BenchReport {
        source: format!("{}x{}", after.source_width, after.source_height),
        seconds,
        fps: arrivals.len() as f64 / seconds,
        interval_ms_p50: percentile(&mut intervals, 50.0),
        interval_ms_p99: percentile(&mut intervals, 99.0),
        fps_1pct_low: one_percent_low_fps(&mut intervals),
        encode_ms_p50: percentile(&mut encode_ms, 50.0),
        encode_ms_p99: percentile(&mut encode_ms, 99.0),
        total_ms_p50: percentile(&mut totals, 50.0),
        total_ms_p99: percentile(&mut totals, 99.0),
        decode_ms_p50: percentile(&mut decode_ms, 50.0),
        decode_ms_p99: percentile(&mut decode_ms, 99.0),
        decoded,
        decode_errors,
        repeated: after.repeated - before.repeated,
        skipped: after.skipped - before.skipped,
        dropped: after.dropped - before.dropped,
        kbps_mean: mean,
        kbps_stddev: variance.sqrt(),
        kbps_peak: kbps.iter().copied().fold(0.0, f64::max),
        kbps: kbps.iter().map(|&v| v as u64).collect(),
        keyframes,
        largest_keyframe_kb: largest_keyframe as f64 / 1000.0,
        largest_frame_kb: largest_frame as f64 / 1000.0,
        cpu_core_percent: cpu.as_secs_f64() / seconds * 100.0,
        adapter: after.adapter,
        encoder: after.encoder,
        viewer,
    })
}

fn ms(duration: Duration) -> f64 {
    duration.as_secs_f64() * 1000.0
}
