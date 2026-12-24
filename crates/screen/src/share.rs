//! Transmissão: captura → conversão → encoder, numa única thread de cadência fixa.

use std::sync::mpsc::{Receiver, SyncSender, TrySendError, sync_channel};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, ID3D11Texture2D,
    ID3D11VideoProcessorOutputView,
};
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, IDXGIFactory1};
use windows::Win32::Graphics::Gdi::HMONITOR;

use crate::cadence::{Pacer, Tick};
use crate::capture::{Capture, CapturedFrame};
use crate::encoder::{Encoded, Encoder};
use crate::governor::Governor;
use crate::gpu::{self, Adapter, Gpu, VideoProcessor};
use crate::platform::{CaptureThread, Event, MediaRuntime, Timer, wait_any};
use crate::sources::{self, SourceId};
use crate::stats::{ShareStats, Window};
use crate::tonemap::ToneMapper;
use crate::{FPS, HEIGHT, VideoFrame, WIDTH};

/// Quadros prontos à espera de quem consome (~0,25 s). Cheio, o resto é descartado até o
/// próximo quadro-chave: atraso na rede não pode virar atraso na imagem.
const CHANNEL_FRAMES: usize = 15;
/// Texturas NV12: a da tela parada, a em conversão e as que o encoder ainda lê.
const SLOTS: usize = 6;
/// Tentativas de recriar tudo após perder a GPU (o driver leva alguns segundos para voltar).
const REBUILD_ATTEMPTS: u32 = 20;
const REBUILD_WAIT: Duration = Duration::from_millis(500);
/// Intervalo mínimo entre quadros-chave pedidos: vários espectadores pedindo juntos, ou um
/// consumidor travado, não podem transformar o vídeo numa sequência deles.
const KEYFRAME_SPACING: Duration = Duration::from_millis(250);
const BITRATE_RANGE: (u32, u32) = (500_000, 50_000_000);

#[derive(Debug, Clone)]
pub struct ShareConfig {
    pub source: SourceId,
    /// Índice em [`crate::adapters`]. `None` usa a placa que alimenta o monitor da fonte e,
    /// se ela não codificar H.264, as demais.
    pub adapter: Option<u32>,
    pub bitrate: u32,
    /// Trata a fonte como HDR mesmo num monitor SDR, para testar o caminho de conversão.
    pub force_hdr: bool,
}

impl ShareConfig {
    pub fn new(source: SourceId) -> Self {
        Self {
            source,
            adapter: None,
            bitrate: crate::DEFAULT_BITRATE,
            force_hdr: false,
        }
    }
}

/// Por que a transmissão terminou.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ShareEnd {
    Stopped,
    /// A janela foi fechada ou o monitor foi desconectado.
    SourceClosed,
    Failed(String),
}

#[derive(Default)]
struct Requests {
    stop: bool,
    keyframe: bool,
    bitrate: Option<u32>,
}

struct Control {
    requests: Mutex<Requests>,
    changed: Event,
    stats: Mutex<Recorder>,
}

/// Transmissão em andamento; soltar encerra.
pub struct ScreenShare {
    control: Arc<Control>,
    thread: Option<JoinHandle<ShareEnd>>,
}

impl ScreenShare {
    /// Inicia captura e encoder e só retorna com tudo funcionando (ou com o motivo da falha).
    /// O canal fecha quando a transmissão termina; o motivo está em [`ScreenShare::wait`].
    pub fn start(config: ShareConfig) -> Result<(Self, Receiver<VideoFrame>)> {
        let control = Arc::new(Control {
            requests: Mutex::default(),
            changed: Event::new()?,
            stats: Mutex::default(),
        });
        let (frames, output) = sync_channel(CHANNEL_FRAMES);
        let (ready, started) = sync_channel(1);
        let shared = control.clone();
        let thread = std::thread::Builder::new()
            .name("screen-share".into())
            .spawn(move || run(&config, &shared, frames, &ready))?;
        let share = Self {
            control,
            thread: Some(thread),
        };
        started
            .recv()
            .map_err(|_| anyhow!("a captura terminou antes de começar"))??;
        Ok((share, output))
    }

    fn request(&self, change: impl FnOnce(&mut Requests)) {
        change(&mut self.control.requests.lock().expect("lock"));
        self.control.changed.signal();
    }

    /// Muda a taxa sem reiniciar o encoder (limitada a 0,5–50 Mbps).
    pub fn set_bitrate(&self, bits_per_second: u32) {
        self.request(|r| r.bitrate = Some(clamp_bitrate(bits_per_second)));
    }

    pub fn request_keyframe(&self) {
        self.request(|r| r.keyframe = true);
    }

    pub fn stats(&self) -> ShareStats {
        self.control.stats.lock().expect("lock").snapshot()
    }

    /// Passa a guardar a latência de cada quadro (só para medição: cresce sem limite).
    pub(crate) fn record_latencies(&self) {
        self.control.stats.lock().expect("lock").latencies = Some(Vec::new());
    }

    pub(crate) fn take_latencies(&self) -> Vec<f64> {
        let mut stats = self.control.stats.lock().expect("lock");
        stats.latencies.take().unwrap_or_default()
    }

    pub fn stop(self) -> ShareEnd {
        self.request(|r| r.stop = true);
        self.wait()
    }

    /// Espera o fim da transmissão.
    pub fn wait(mut self) -> ShareEnd {
        self.thread
            .take()
            .and_then(|thread| thread.join().ok())
            .unwrap_or_else(|| ShareEnd::Failed("falha interna na captura".into()))
    }
}

impl Drop for ScreenShare {
    fn drop(&mut self) {
        if let Some(thread) = self.thread.take() {
            self.request(|r| r.stop = true);
            let _ = thread.join();
        }
    }
}

fn clamp_bitrate(bitrate: u32) -> u32 {
    bitrate.clamp(BITRATE_RANGE.0, BITRATE_RANGE.1)
}

#[derive(Default)]
struct Recorder {
    totals: ShareStats,
    bytes: Window,
    encode_ms: Window,
    latencies: Option<Vec<f64>>,
}

impl Recorder {
    fn snapshot(&mut self) -> ShareStats {
        let now = Instant::now();
        ShareStats {
            fps: self.bytes.count(now) as f64,
            kbps: self.bytes.sum(now) * 8.0 / 1000.0,
            encode_ms_p50: self.encode_ms.percentile(now, 50.0),
            encode_ms_p99: self.encode_ms.percentile(now, 99.0),
            ..self.totals.clone()
        }
    }
}

/// Saída para o canal, com descarte até o próximo quadro-chave quando ele enche.
struct Outlet {
    frames: SyncSender<VideoFrame>,
    broken: bool,
    disconnected: bool,
}

impl Outlet {
    /// `true` se for preciso pedir um quadro-chave.
    fn send(&mut self, encoded: Encoded, stats: &mut Recorder) -> bool {
        let now = Instant::now();
        let keyframe = encoded.frame.keyframe;
        stats.totals.frames += 1;
        stats.totals.keyframes += u64::from(keyframe);
        stats.bytes.push(now, encoded.frame.data.len() as f64);
        let took = now.duration_since(encoded.submitted).as_secs_f64() * 1000.0;
        stats.encode_ms.push(now, took);
        if let Some(latencies) = &mut stats.latencies {
            latencies.push(took);
        }

        if self.broken && !keyframe {
            stats.totals.dropped += 1;
            return false;
        }
        match self.frames.try_send(encoded.frame) {
            Ok(()) => {
                self.broken = false;
                false
            }
            Err(TrySendError::Full(_)) => {
                stats.totals.dropped += 1;
                self.broken = true;
                true
            }
            Err(TrySendError::Disconnected(_)) => {
                self.disconnected = true;
                false
            }
        }
    }
}

fn run(
    config: &ShareConfig,
    control: &Control,
    frames: SyncSender<VideoFrame>,
    ready: &SyncSender<Result<()>>,
) -> ShareEnd {
    let runtime = match MediaRuntime::enter() {
        Ok(runtime) => runtime,
        Err(error) => {
            let _ = ready.send(Err(error));
            return ShareEnd::Failed(String::new());
        }
    };
    let _priority = CaptureThread::enter();
    let mut bitrate = clamp_bitrate(config.bitrate);
    let mut outlet = Outlet {
        frames,
        broken: false,
        disconnected: false,
    };
    let mut pacer = None;
    let mut started = false;
    let mut failures = 0;
    let end = loop {
        let result = Pipeline::build(config, bitrate).and_then(|mut pipeline| {
            if !started {
                started = true;
                let _ = ready.send(Ok(()));
            }
            // A grade de tempo é uma só, mesmo se o encoder for recriado no meio.
            let pacer = pacer.get_or_insert_with(|| Pacer::new(Instant::now(), FPS));
            let before = control.stats.lock().expect("lock").totals.frames;
            let exit = pipeline.run(control, pacer, &mut outlet, &mut bitrate);
            if control.stats.lock().expect("lock").totals.frames > before {
                failures = 0;
            }
            // Um encoder que falha com a GPU perdida nem sempre devolve o código certo.
            exit.map_err(|error| match pipeline.gpu.is_lost() {
                true => error.context(DeviceLost),
                false => error,
            })
        });
        let error = match result {
            Ok(Exit::End(end)) => break end,
            Ok(Exit::Rebuild) => {
                control.stats.lock().expect("lock").totals.rebuilds += 1;
                continue;
            }
            Err(error) => error,
        };
        if !started {
            let _ = ready.send(Err(error));
            break ShareEnd::Failed(String::new());
        }
        if !sources::exists(config.source) {
            break ShareEnd::SourceClosed;
        }
        failures += 1;
        tracing::warn!(failures, "captura interrompida: {error:#}");
        let lost = error.downcast_ref::<DeviceLost>().is_some() || gpu::is_device_lost(&error);
        // Falha sem perda da GPU ganha poucas chances: repetir não a conserta.
        if failures > if lost { REBUILD_ATTEMPTS } else { 3 } {
            break ShareEnd::Failed(format!("{error:#}"));
        }
        control.stats.lock().expect("lock").totals.rebuilds += 1;
        std::thread::sleep(REBUILD_WAIT);
        if control.requests.lock().expect("lock").stop {
            break ShareEnd::Stopped;
        }
    };
    drop(runtime);
    tracing::info!(?end, "transmissão encerrada");
    end
}

#[derive(Debug)]
struct DeviceLost;

impl std::fmt::Display for DeviceLost {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("a placa de vídeo foi reiniciada")
    }
}

enum Exit {
    End(ShareEnd),
    Rebuild,
}

struct Slot {
    texture: ID3D11Texture2D,
    view: ID3D11VideoProcessorOutputView,
}

/// Leva o quadro capturado (qualquer tamanho, SDR ou HDR) para NV12 1080p.
pub(crate) struct Converter {
    processor: VideoProcessor,
    slots: Vec<Slot>,
    tone: Option<ToneMapper>,
    /// Brilho do branco SDR, quando a captura é HDR.
    white: Option<f32>,
    current: Option<usize>,
}

impl Converter {
    pub fn new(gpu: &Gpu, input: (u32, u32), white: Option<f32>) -> Result<Self> {
        let processor = Self::processor(gpu, input)?;
        let slots = (0..SLOTS)
            .map(|_| {
                let texture = gpu.texture(
                    (WIDTH, HEIGHT),
                    DXGI_FORMAT_NV12,
                    D3D11_BIND_RENDER_TARGET | D3D11_BIND_SHADER_RESOURCE,
                )?;
                let view = processor.output_view(gpu, &texture)?;
                Ok(Slot { texture, view })
            })
            .collect::<Result<_>>()?;
        Ok(Self {
            processor,
            slots,
            tone: None,
            white,
            current: None,
        })
    }

    fn processor(gpu: &Gpu, input: (u32, u32)) -> Result<VideoProcessor> {
        VideoProcessor::new(
            gpu,
            input,
            (WIDTH, HEIGHT),
            DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709,
            DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709,
        )
    }

    /// Converte para uma textura que `busy` não marque como em uso. `false` se não houver.
    pub fn convert(
        &mut self,
        gpu: &Gpu,
        texture: &ID3D11Texture2D,
        content: (u32, u32),
        busy: impl Fn(usize) -> bool,
    ) -> Result<bool> {
        // A atual também fica de fora: é a que se repete se a conversão falhar.
        let free = (0..self.slots.len()).find(|&i| Some(i) != self.current && !busy(i));
        let Some(free) = free else {
            return Ok(false);
        };
        let size = gpu::texture_size(texture);
        if size != self.processor.input {
            self.processor = Self::processor(gpu, size)?;
            for slot in &mut self.slots {
                slot.view = self.processor.output_view(gpu, &slot.texture)?;
            }
        }
        let mut input = texture;
        if let Some(white) = self.white {
            if self.tone.as_ref().is_none_or(|tone| tone.size != size) {
                self.tone = Some(ToneMapper::new(gpu, size, white)?);
            }
            let tone = self.tone.as_ref().expect("criado acima");
            tone.draw(gpu, texture)?;
            input = &tone.output;
        }
        self.processor
            .draw(gpu, input, 0, content, &self.slots[free].view)?;
        // O encoder lê a textura por outra fila: sem enviar os comandos agora, alguns
        // drivers codificariam o conteúdo anterior.
        // SAFETY: interface viva.
        unsafe { gpu.context.Flush() };
        self.current = Some(free);
        Ok(true)
    }

    pub fn current(&self) -> Option<(usize, &ID3D11Texture2D)> {
        self.current.map(|slot| (slot, &self.slots[slot].texture))
    }
}

struct Pipeline {
    // A ordem é a de encerramento: para a captura, depois o encoder, por fim a GPU.
    capture: Capture,
    encoder: Encoder,
    converter: Converter,
    gpu: Gpu,
    source: SourceId,
    /// Só serve para saber se a configuração de monitores mudou.
    factory: IDXGIFactory1,
    monitor: HMONITOR,
    hdr: bool,
    force_hdr: bool,
    adapter: String,
    /// Horários de quadros prontos ainda não codificados.
    pending: Option<Tick>,
    last_keyframe: Option<Instant>,
}

impl Pipeline {
    fn build(config: &ShareConfig, bitrate: u32) -> Result<Self> {
        let adapters = gpu::adapters()?;
        let monitor = sources::monitor_of(config.source).context("a fonte não existe mais")?;
        let (home, hdr) = gpu::monitor_output(&adapters, monitor).unwrap_or((0, false));
        let candidates: Vec<&Adapter> = match config.adapter {
            Some(index) => adapters.iter().filter(|a| a.index == index).collect(),
            None => {
                let mut all: Vec<_> = adapters.iter().collect();
                if home < all.len() {
                    all[..=home].rotate_right(1);
                }
                all
            }
        };
        let mut first_error = None;
        for adapter in candidates {
            let attempt = (|| {
                let gpu = Gpu::new(adapter)?;
                let encoder = Encoder::new(&gpu, adapter, bitrate)?;
                Ok((gpu, encoder))
            })();
            match attempt {
                Ok((gpu, encoder)) => {
                    gpu.raise_priority();
                    let hdr = hdr || config.force_hdr;
                    let item = sources::capture_item(config.source)?;
                    let capture = Capture::start(&gpu, &item, hdr)?;
                    let white = hdr.then(|| sources::sdr_white_level(monitor));
                    let size = item.Size()?;
                    let input = (size.Width.max(1) as u32, size.Height.max(1) as u32);
                    return Ok(Self {
                        converter: Converter::new(&gpu, input, white)?,
                        capture,
                        encoder,
                        gpu,
                        source: config.source,
                        // SAFETY: chamada DXGI sem ponteiros externos.
                        factory: unsafe { CreateDXGIFactory1()? },
                        monitor,
                        hdr,
                        force_hdr: config.force_hdr,
                        adapter: adapter.name.clone(),
                        pending: None,
                        last_keyframe: None,
                    });
                }
                Err(error) => {
                    tracing::warn!(placa = %adapter.name, "placa descartada: {error:#}");
                    first_error.get_or_insert(error);
                }
            }
        }
        match first_error {
            Some(error) => Err(error),
            None => bail!("nenhuma placa de vídeo compatível foi encontrada"),
        }
    }

    fn run(
        &mut self,
        control: &Control,
        pacer: &mut Pacer,
        outlet: &mut Outlet,
        bitrate: &mut u32,
    ) -> Result<Exit> {
        let timer = Timer::new()?;
        let mut keyframe_wanted = true;
        let mut checked = Instant::now();
        let mut governor = Governor::new(checked);
        {
            let mut stats = control.stats.lock().expect("lock");
            stats.totals.adapter = self.adapter.clone();
            stats.totals.encoder = self.encoder.name.clone();
        }
        loop {
            timer.arm(pacer.next_deadline())?;
            wait_any(
                &[
                    self.encoder.ready(),
                    control.changed.handle(),
                    timer.handle(),
                ],
                Duration::from_secs(1),
            )?;

            let requests = std::mem::take(&mut *control.requests.lock().expect("lock"));
            if requests.stop || outlet.disconnected {
                return Ok(Exit::End(ShareEnd::Stopped));
            }
            keyframe_wanted |= requests.keyframe;
            if let Some(value) = requests.bitrate
                && value != *bitrate
            {
                *bitrate = value;
                self.encoder.set_bitrate(value)?;
            }

            self.encoder.poll(|encoded| {
                governor.add(encoded.frame.data.len());
                let mut stats = control.stats.lock().expect("lock");
                keyframe_wanted |= outlet.send(encoded, &mut stats);
            })?;

            let now = Instant::now();
            if let Some(floor) = governor.update(now, *bitrate) {
                tracing::debug!(floor, "QP mínimo ajustado para conter a taxa");
                self.encoder.set_min_qp(floor);
            }
            if let Some(tick) = pacer.poll(now) {
                // Um horário que o encoder não atendeu até aqui está perdido.
                let missed = tick.skipped + u64::from(self.pending.is_some());
                if missed > 0 {
                    control.stats.lock().expect("lock").totals.skipped += missed;
                }
                self.pending = Some(tick);
            }
            if self.pending.is_some() && self.encoder.wants_input() {
                self.encode(control, &mut keyframe_wanted)?;
            }

            if now.duration_since(checked) >= Duration::from_secs(1) {
                checked = now;
                if self.capture.closed() || !sources::exists(self.source) {
                    return Ok(Exit::End(ShareEnd::SourceClosed));
                }
                if self.display_changed() {
                    tracing::info!("configuração do monitor mudou; recriando a captura");
                    return Ok(Exit::Rebuild);
                }
                if self.gpu.is_lost() {
                    bail!(DeviceLost);
                }
            }
        }
    }

    /// Codifica o quadro mais novo, ou repete o último se a fonte não mudou. Repetir custa
    /// só o encoder: não há cópia nem conversão.
    fn encode(&mut self, control: &Control, keyframe_wanted: &mut bool) -> Result<()> {
        let mut fresh = None;
        if let Some(frame) = self.capture.take()? {
            let encoder = &self.encoder;
            let CapturedFrame {
                texture, content, ..
            } = &frame;
            if self
                .converter
                .convert(&self.gpu, texture, *content, |slot| encoder.is_busy(slot))?
            {
                fresh = Some(*content);
            }
        }
        // Ainda não chegou a primeira imagem (janela minimizada, por exemplo).
        let Some((slot, texture)) = self.converter.current() else {
            self.pending = None;
            return Ok(());
        };
        let Some(tick) = self.pending.take() else {
            return Ok(());
        };
        let now = Instant::now();
        let keyframe = *keyframe_wanted
            && self
                .last_keyframe
                .is_none_or(|at| now.duration_since(at) >= KEYFRAME_SPACING);
        if keyframe {
            self.encoder.request_keyframe()?;
        }
        let accepted = self
            .encoder
            .submit(texture, slot, tick.index, tick.deadline)?;
        let mut stats = control.stats.lock().expect("lock");
        if !accepted {
            stats.totals.skipped += 1;
        } else if keyframe {
            *keyframe_wanted = false;
            self.last_keyframe = Some(now);
        }
        match fresh {
            Some((width, height)) => {
                stats.totals.source_width = width;
                stats.totals.source_height = height;
            }
            None => stats.totals.repeated += 1,
        }
        Ok(())
    }

    /// HDR ligado ou desligado, ou janela levada a um monitor de outro tipo.
    fn display_changed(&mut self) -> bool {
        let Some(monitor) = sources::monitor_of(self.source) else {
            return false;
        };
        // SAFETY: interface viva.
        let current = unsafe { self.factory.IsCurrent() }.as_bool();
        // Enumerar as placas leva milissegundos: só quando algo mudou.
        if current && monitor == self.monitor {
            return false;
        }
        self.monitor = monitor;
        // SAFETY: chamada DXGI sem ponteiros externos.
        if let Ok(factory) = unsafe { CreateDXGIFactory1() } {
            self.factory = factory;
        }
        gpu::adapters()
            .ok()
            .and_then(|adapters| gpu::monitor_output(&adapters, monitor))
            .is_some_and(|(_, hdr)| (hdr || self.force_hdr) != self.hdr)
    }
}
