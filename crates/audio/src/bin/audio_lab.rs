//! Laboratório de áudio: simulação longa, loopback real, dispositivos e atalhos.

use std::sync::Arc;
use std::sync::mpsc::{Receiver, channel};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use clap::{Args, Parser, Subcommand};
use disgracord_audio::capture::{CaptureConfig, CapturePipeline};
use disgracord_audio::chimes::Chime;
use disgracord_audio::codec::DEFAULT_BITRATE;
use disgracord_audio::controls::VoiceControls;
use disgracord_audio::hotkeys::{Backend, Binding, HotkeyConfig, HotkeyEvent, HotkeyListener};
use disgracord_audio::mixer::Mixer;
use disgracord_audio::platform::{
    Event, ProAudioThread, ResourceMeter, disable_power_throttling, process_cpu_time,
};
use disgracord_audio::sim::{DELAY_TOLERANCE_MS, Schedule, SoakConfig, StreamReport, run_soak};
use disgracord_audio::wasapi_io::{
    AudioStream, DeviceSelector, Direction, StreamEvent, list_devices,
};
use disgracord_audio::{BLOCK_SAMPLES, FRAME_SAMPLES};
use ringbuf::traits::{Consumer, Observer, Producer, Split};
use ringbuf::{HeapCons, HeapProd, HeapRb};

#[derive(Parser)]
#[command(name = "disgracord-audio-lab", version, about)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Simula horas de chamada com deriva de clock, perda e jitter.
    SoakSim(SoakArgs),
    /// Ouve o próprio microfone depois de todo o pipeline.
    Loopback(LoopbackArgs),
    /// Lista os dispositivos de áudio.
    Devices,
    /// Testa os atalhos globais com os bips reais.
    Hotkeys(HotkeyArgs),
    /// Toca todos os efeitos sonoros em sequência.
    Chimes,
}

#[derive(Args)]
struct SoakArgs {
    #[arg(long, default_value_t = 3.0)]
    hours: f64,
    #[arg(long, default_value_t = 100.0)]
    drift_ppm: f64,
    #[arg(long, default_value_t = 5.0)]
    loss_pct: f64,
    /// Jitter médio da rede (distribuição exponencial).
    #[arg(long, default_value_t = 3.0)]
    jitter_ms: f64,
}

#[derive(Args)]
struct LoopbackArgs {
    #[arg(long, default_value_t = 15)]
    seconds: u64,
    #[arg(long)]
    no_denoise: bool,
    #[arg(long, default_value_t = DEFAULT_BITRATE)]
    bitrate: i32,
}

#[derive(Args)]
struct HotkeyArgs {
    #[arg(long, default_value = "F9")]
    mute_key: Binding,
    #[arg(long, default_value = "F10")]
    deafen_key: Binding,
    /// Tecla de push-to-talk (ex.: XButton1).
    #[arg(long)]
    ptt_key: Option<Binding>,
    /// Usa `RegisterHotKey` em vez de Raw Input.
    #[arg(long)]
    fallback_register_hotkey: bool,
    /// Encerra sozinho após este tempo; sem isso, use Ctrl+C.
    #[arg(long)]
    seconds: Option<u64>,
}

fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "warn".into()),
        )
        .init();
    if let Err(error) = disable_power_throttling() {
        eprintln!("aviso: EcoQoS não pôde ser desativado: {error}");
    }
    match Cli::parse().command {
        Command::SoakSim(args) => soak_sim(&args),
        Command::Loopback(args) => loopback(&args),
        Command::Devices => devices(),
        Command::Hotkeys(args) => hotkeys(&args),
        Command::Chimes => chimes(),
    }
}

fn soak_sim(args: &SoakArgs) -> Result<()> {
    if !(0.0..=100.0).contains(&args.loss_pct) {
        bail!("--loss-pct deve estar entre 0 e 100");
    }
    // O timestamp RTP dá a volta em 24,8 h e a medição de atraso supõe menos.
    if !(args.hours > 0.0 && args.hours <= 24.0) {
        bail!("--hours deve estar entre 0 e 24");
    }
    if !(args.drift_ppm.abs() <= 5_000.0 && args.jitter_ms >= 0.0) {
        bail!("--drift-ppm vai até ±5000 e --jitter-ms não pode ser negativo");
    }
    let seconds = (args.hours * 3_600.0) as u64;
    let started = Instant::now();
    let reports = run_soak(
        SoakConfig {
            seconds,
            drift_ppm: args.drift_ppm,
            loss: args.loss_pct / 100.0,
            mean_jitter_ms: args.jitter_ms,
            denoise: true,
            schedule: Schedule::Mixed,
        },
        |minutes| {
            if minutes.is_multiple_of(30) {
                eprintln!("  {minutes} min simulados em {:.0?}", started.elapsed());
            }
        },
    )?;

    let wall = started.elapsed().as_secs_f64();
    println!(
        "{:.2} h simuladas em {wall:.1} s ({:.0}x tempo real), CPU {:.1} s",
        args.hours,
        seconds as f64 / wall,
        process_cpu_time()?.as_secs_f64(),
    );
    let mut failed = false;
    for report in &reports {
        print_stream(report, args.hours);
        for violation in report.violations() {
            failed = true;
            println!("  FALHA: {violation}");
        }
    }
    if failed {
        bail!("a simulação violou os critérios de aceite");
    }
    println!("\nOK: atraso dentro de ±{DELAY_TOLERANCE_MS:.0} ms do alvo, FEC ativo, sem panics");
    Ok(())
}

fn print_stream(r: &StreamReport, hours: f64) {
    let s = &r.stats;
    let percent = |part: u64, whole: u64| part as f64 * 100.0 / whole.max(1) as f64;
    println!("\nemissor {:+.0} ppm", r.drift_ppm);
    println!(
        "  deriva sem compensação : {:+.0} ms",
        r.drift_ppm * hours * 3.6
    );
    println!(
        "  fila média / alvo      : {:.1} / {:.1} ms (pior minuto: {:.1} ms do alvo)",
        r.mean_depth_ms, r.mean_target_ms, r.worst_minute_error_ms
    );
    println!(
        "  atraso captura→mixer   : {:.1} ms no 1º terço, {:.1} ms no último",
        r.early_delay_ms, r.late_delay_ms
    );
    println!(
        "  pacotes                : {} enviados, {} descartados pela rede",
        r.packets_sent, r.packets_dropped
    );
    println!(
        "  perdas                 : {} ({} recuperadas por FEC = {:.1}%), {} atrasados",
        s.packets_lost,
        s.fec_recovered,
        percent(s.fec_recovered, s.packets_lost),
        s.late_packets
    );
    println!(
        "  PLC / underruns        : {} / {} em {} frames ({:.3}% de underruns)",
        s.plc_frames,
        s.underruns,
        r.playing_frames,
        percent(s.underruns, r.playing_frames)
    );
    println!(
        "  ajustes de clock       : {} (cortes por estouro: {})",
        s.clock_drift_adjustments, s.overflow_drops
    );
    println!("  jitter medido          : {:.1} ms", s.jitter_ms);
}

fn devices() -> Result<()> {
    let devices = list_devices().context("falha ao listar dispositivos")?;
    for (direction, title) in [(Direction::Input, "Entrada"), (Direction::Output, "Saída")] {
        println!("{title}:");
        for d in devices.iter().filter(|d| d.direction == direction) {
            let mark = if d.is_default { '*' } else { ' ' };
            println!("  {mark} {}", d.name);
            if d.is_likely_bluetooth_handsfree {
                println!("      ! Bluetooth HFP/HSP: derruba a qualidade do áudio do jogo");
            }
        }
    }
    println!("(* = padrão do Windows)");
    Ok(())
}

/// Folga entre a mixagem e a thread de saída.
const RENDER_LEAD_SAMPLES: usize = BLOCK_SAMPLES;
const RING_SAMPLES: usize = FRAME_SAMPLES * 10;
const SELF_ID: u64 = 0;

struct Output {
    stream: AudioStream,
    ring: HeapProd<f32>,
    mixer: Mixer,
    events: Receiver<StreamEvent>,
}

impl Output {
    fn open(activity: &Arc<Event>) -> Result<Self> {
        let (ring, consumer): (_, HeapCons<f32>) = HeapRb::new(RING_SAMPLES).split();
        let (tx, events) = channel();
        let stream =
            AudioStream::render(DeviceSelector::Default, consumer, Arc::clone(activity), tx)?;
        Ok(Self {
            stream,
            ring,
            mixer: Mixer::new(),
            events,
        })
    }

    /// Mixa só o necessário para manter a folga.
    fn refill(&mut self) {
        while self.ring.occupied_len() < RENDER_LEAD_SAMPLES {
            let mut frame = [0.0; FRAME_SAMPLES];
            self.mixer.mix(&mut frame);
            self.ring.push_slice(&frame);
        }
    }

    fn print_events(&self) {
        for event in self.events.try_iter() {
            println!("[saída] {}", event.message());
        }
    }
}

/// Intervalo entre os efeitos: o mais longo tem menos de 450 ms.
const CHIME_INTERVAL: Duration = Duration::from_millis(600);

fn chimes() -> Result<()> {
    let activity = Arc::new(Event::new()?);
    let mut output = Output::open(&activity)?;
    let _priority = ProAudioThread::enter()?;
    let mut play_for = |duration: Duration, chime: Option<Chime>| {
        if let Some(chime) = chime {
            output.mixer.play_chime(chime);
        }
        let started = Instant::now();
        while started.elapsed() < duration {
            activity.wait(Duration::from_millis(20));
            output.refill();
            output.print_events();
        }
    };
    // Tempo para o dispositivo abrir, senão o primeiro rótulo sai adiantado.
    play_for(Duration::from_millis(300), None);
    for chime in Chime::ALL {
        println!("{}", label(chime));
        play_for(CHIME_INTERVAL, Some(chime));
    }
    Ok(())
}

fn label(chime: Chime) -> &'static str {
    match chime {
        Chime::Mute => "Microfone desligado",
        Chime::Unmute => "Microfone ligado",
        Chime::Deafen => "Fone desligado",
        Chime::Undeafen => "Fone ligado",
        Chime::SelfJoined => "Você entrou na chamada",
        Chime::SelfLeft => "Você saiu da chamada",
        Chime::PeerJoined => "Um amigo entrou",
        Chime::PeerLeft => "Um amigo saiu",
    }
}

fn loopback(args: &LoopbackArgs) -> Result<()> {
    let activity = Arc::new(Event::new()?);
    let mut output = Output::open(&activity)?;
    output.mixer.add_participant(SELF_ID)?;
    let (producer, mut mic) = HeapRb::new(RING_SAMPLES).split();
    let (tx, mic_events) = channel();
    let input = AudioStream::capture(DeviceSelector::Default, producer, Arc::clone(&activity), tx)?;
    let mut pipeline = CapturePipeline::new(CaptureConfig {
        denoise: !args.no_denoise,
        bitrate: args.bitrate,
        ..CaptureConfig::default()
    })
    .context("configuração de Opus recusada")?;

    let _priority = ProAudioThread::enter()?;
    let mut meter = ResourceMeter::new()?;
    let started = Instant::now();
    let mut next_report = Duration::from_secs(1);
    let (mut seq, mut tx_bytes) = (0u16, 0usize);
    let mut peak_vad = 0.0f32;
    println!("Use fone de ouvido para evitar microfonia.");
    while started.elapsed() < Duration::from_secs(args.seconds) {
        activity.wait(Duration::from_millis(100));
        while mic.occupied_len() >= BLOCK_SAMPLES {
            let mut block = [0.0; BLOCK_SAMPLES];
            mic.pop_slice(&mut block);
            let now_us = started.elapsed().as_micros() as u64;
            pipeline.process_block(&block, None, true, |frame| {
                tx_bytes += frame.payload.len();
                let timestamp = frame.timestamp_offset();
                output
                    .mixer
                    .push_packet(SELF_ID, seq, timestamp, frame.payload, now_us);
                seq = seq.wrapping_add(1);
            })?;
            peak_vad = peak_vad.max(pipeline.vad());
        }
        output.refill();

        if started.elapsed() >= next_report {
            next_report += Duration::from_secs(1);
            for event in mic_events.try_iter() {
                println!("[microfone] {}", event.message());
            }
            output.print_events();
            let usage = meter.sample()?;
            let stats = output.mixer.stats(SELF_ID).unwrap_or_default();
            println!(
                "cpu_ms_per_s={:.1} private_mb={:.1} vad={:.2} tx_kbps={:.1} buffer_ms={:.1} \
                 underruns={} mic_drops={} out_gaps={}",
                usage.cpu_ms_per_s,
                usage.private_bytes as f64 / (1024.0 * 1024.0),
                std::mem::take(&mut peak_vad),
                std::mem::take(&mut tx_bytes) as f64 * 8.0 / 1_000.0,
                stats.buffer_depth_ms,
                stats.underruns,
                input.glitched_samples(),
                output.stream.glitched_samples(),
            );
        }
    }
    Ok(())
}

fn hotkeys(args: &HotkeyArgs) -> Result<()> {
    let activity = Arc::new(Event::new()?);
    let mut output = Output::open(&activity)?;
    let controls = VoiceControls::new();
    controls.set_push_to_talk_mode(args.ptt_key.is_some());
    let (tx, events) = channel();
    let _listener = HotkeyListener::start(
        HotkeyConfig {
            toggle_mute: Some(args.mute_key),
            toggle_deafen: Some(args.deafen_key),
            push_to_talk: args.ptt_key,
            backend: if args.fallback_register_hotkey {
                Backend::RegisterHotKey
            } else {
                Backend::RawInput
            },
        },
        tx,
    )?;

    println!("Atalhos ativos em qualquer janela. Ctrl+C encerra.");
    let _priority = ProAudioThread::enter()?;
    let started = Instant::now();
    let limit = args.seconds.map(Duration::from_secs);
    while limit.is_none_or(|limit| started.elapsed() < limit) {
        activity.wait(Duration::from_millis(20));
        for event in events.try_iter() {
            let chime = match event {
                HotkeyEvent::ToggleMute if controls.toggle_mute() => Some(Chime::Mute),
                HotkeyEvent::ToggleMute => Some(Chime::Unmute),
                HotkeyEvent::ToggleDeafen if controls.toggle_deafen() => Some(Chime::Deafen),
                HotkeyEvent::ToggleDeafen => Some(Chime::Undeafen),
                HotkeyEvent::PushToTalk(held) => {
                    controls.set_push_to_talk_held(held);
                    None
                }
            };
            output.mixer.set_deafened(controls.deafened());
            if let Some(chime) = chime {
                output.mixer.play_chime(chime);
            }
            println!(
                "{event:?}: mute={} deafen={} transmitindo={}",
                controls.muted(),
                controls.deafened(),
                controls.may_transmit()
            );
        }
        output.refill();
        output.print_events();
    }
    Ok(())
}
