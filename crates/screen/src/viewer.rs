//! Exibição: decodifica tudo em ordem e mostra sempre o quadro mais novo.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel, sync_channel};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::Graphics::Direct3D11::{ID3D11Texture2D, ID3D11VideoProcessorOutputView};
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::Graphics::Gdi::{MONITOR_DEFAULTTONEAREST, MonitorFromWindow};
use windows::Win32::UI::WindowsAndMessaging::{PostMessageW, WM_CLOSE};
use windows::core::Interface;

use crate::decoder::{DecodedFrame, Decoder};
use crate::gpu::{self, Gpu, VideoProcessor};
use crate::platform::{Event, MediaRuntime, wait_any};
use crate::stats::{ViewerStats, Window};
use crate::window::{self, WindowSignals};

/// Intervalo entre pedidos de quadro-chave enquanto nenhum chega.
const KEYFRAME_RETRY: Duration = Duration::from_millis(500);
/// Um segundo sem conseguir decodificar: melhor recomeçar do próximo quadro-chave.
const QUEUE_FRAMES: usize = 60;
/// Meio segundo decodificando sem produzir nada: o decoder perdeu o fio e não avisou.
const SILENT_LIMIT: u32 = 30;
const GPU_RETRY: Duration = Duration::from_millis(500);

#[derive(Debug, Clone, Default)]
pub struct ViewerConfig {
    pub title: String,
    /// Índice em [`crate::adapters`]; `None` usa a placa do monitor da janela.
    pub adapter: Option<u32>,
    /// Deixa a janela fora de qualquer captura de tela.
    pub hide_from_capture: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ViewerNotice {
    /// O usuário fechou a janela.
    Closed,
    /// A imagem está parada até chegar um quadro-chave. Repetido enquanto faltar.
    KeyframeNeeded,
    Failed(String),
}

struct Input {
    data: Vec<u8>,
    keyframe: bool,
    contiguous: bool,
}

#[derive(Default)]
struct Recorder {
    totals: ViewerStats,
    presented: Window,
    decode_ms: Window,
}

struct Shared {
    queue: Mutex<VecDeque<Input>>,
    stats: Mutex<Recorder>,
    signals: Arc<WindowSignals>,
}

/// Janela de exibição; soltar fecha.
pub struct Viewer {
    shared: Arc<Shared>,
    frame: isize,
    threads: Vec<JoinHandle<()>>,
}

impl Viewer {
    pub fn open(config: ViewerConfig) -> Result<(Self, Receiver<ViewerNotice>)> {
        let signals = Arc::new(WindowSignals {
            closed: AtomicBool::new(false),
            resized: AtomicBool::new(false),
            showing: AtomicBool::new(false),
            wake: Arc::new(Event::new()?),
        });
        let shared = Arc::new(Shared {
            queue: Mutex::default(),
            stats: Mutex::default(),
            signals: signals.clone(),
        });
        let (created, handles) = sync_channel(1);
        let ui = std::thread::Builder::new()
            .name("screen-window".into())
            .spawn(move || {
                window::run(config.title, config.hide_from_capture, signals, &created)
            })?;
        let (frame, video) = handles
            .recv()
            .map_err(|_| anyhow!("a janela não pôde ser criada"))??;
        let mut viewer = Self {
            shared: shared.clone(),
            frame,
            threads: vec![ui],
        };
        let (notices, receiver) = channel();
        viewer.threads.push(
            std::thread::Builder::new()
                .name("screen-render".into())
                .spawn(move || render_thread(config.adapter, video, &shared, &notices))?,
        );
        Ok((viewer, receiver))
    }

    /// Entrega uma unidade de acesso em ordem de decodificação. `contiguous` é falso quando
    /// se perdeu algum quadro logo antes deste.
    pub fn push(&self, data: Vec<u8>, keyframe: bool, contiguous: bool) {
        let mut queue = self.shared.queue.lock().expect("lock");
        let mut contiguous = contiguous;
        // Um quadro-chave dispensa tudo o que veio antes; e uma fila que não anda é
        // descartada, para o atraso não crescer sem limite.
        if keyframe || queue.len() >= QUEUE_FRAMES {
            let dropped = queue.len() as u64;
            queue.clear();
            contiguous &= dropped == 0;
            self.shared.stats.lock().expect("lock").totals.discarded += dropped;
        }
        queue.push_back(Input {
            data,
            keyframe,
            contiguous,
        });
        drop(queue);
        self.shared.signals.wake.signal();
    }

    pub fn stats(&self) -> ViewerStats {
        let now = Instant::now();
        let mut stats = self.shared.stats.lock().expect("lock");
        let Recorder {
            totals,
            presented,
            decode_ms,
        } = &mut *stats;
        ViewerStats {
            fps: presented.count(now) as f64,
            decode_ms_p50: decode_ms.percentile(now, 50.0),
            decode_ms_p99: decode_ms.percentile(now, 99.0),
            ..totals.clone()
        }
    }
}

impl Drop for Viewer {
    fn drop(&mut self) {
        self.shared.signals.closed.store(true, Ordering::Release);
        self.shared.signals.wake.signal();
        // SAFETY: se a janela já fechou, a mensagem só falha.
        let _ = unsafe {
            PostMessageW(
                Some(HWND(self.frame as *mut _)),
                WM_CLOSE,
                WPARAM(0),
                LPARAM(0),
            )
        };
        for thread in self.threads.drain(..) {
            let _ = thread.join();
        }
    }
}

fn render_thread(
    adapter: Option<u32>,
    video: isize,
    shared: &Shared,
    notices: &Sender<ViewerNotice>,
) {
    let end = (|| {
        let _runtime = MediaRuntime::enter()?;
        let _priority = crate::platform::CaptureThread::enter();
        let mut failures = 0;
        loop {
            let mut progressed = false;
            let result = Renderer::new(adapter, HWND(video as *mut _))
                .and_then(|mut renderer| renderer.run(shared, notices, &mut progressed));
            let Err(error) = result else {
                return Ok(());
            };
            if shared.signals.closed.load(Ordering::Acquire) {
                return Ok(());
            }
            failures = if progressed { 1 } else { failures + 1 };
            if failures > 20 {
                return Err(error);
            }
            // GPU reiniciada ou driver trocado: recria tudo e pede um quadro-chave.
            tracing::warn!(failures, "exibição interrompida: {error:#}");
            std::thread::sleep(GPU_RETRY);
        }
    })();
    let _ = notices.send(match end {
        Ok(()) => ViewerNotice::Closed,
        Err(error) => ViewerNotice::Failed(format!("{error:#}")),
    });
}

struct Renderer {
    presenter: Option<Presenter>,
    last: Option<DecodedFrame>,
    decoder: Decoder,
    gpu: Gpu,
    factory: IDXGIFactory2,
    hwnd: HWND,
}

impl Renderer {
    fn new(adapter: Option<u32>, hwnd: HWND) -> Result<Self> {
        let adapters = gpu::adapters()?;
        let chosen = match adapter {
            Some(index) => adapters.iter().find(|a| a.index == index),
            None => {
                // A placa do monitor evita copiar cada quadro entre placas.
                // SAFETY: consulta que tolera uma janela já fechada.
                let monitor = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) };
                let home = gpu::monitor_output(&adapters, monitor).map_or(0, |(i, _)| i);
                adapters.get(home)
            }
        };
        let gpu = Gpu::new(chosen.context("nenhuma placa de vídeo compatível foi encontrada")?)?;
        // SAFETY: interfaces vivas; o dispositivo sabe de qual fábrica veio.
        let factory = unsafe {
            gpu.device
                .cast::<IDXGIDevice>()?
                .GetAdapter()?
                .GetParent()?
        };
        Ok(Self {
            presenter: None,
            last: None,
            decoder: Decoder::new(&gpu)?,
            gpu,
            factory,
            hwnd,
        })
    }

    fn run(
        &mut self,
        shared: &Shared,
        notices: &Sender<ViewerNotice>,
        progressed: &mut bool,
    ) -> Result<()> {
        let signals = &shared.signals;
        let mut waiting_keyframe = true;
        let mut asked: Option<Instant> = None;
        let mut sequence = 0i64;
        // Entradas seguidas aceitas sem imagem nem erro.
        let mut silent = 0;
        loop {
            wait_any(&[signals.wake.handle()], KEYFRAME_RETRY / 2)?;
            if signals.closed.load(Ordering::Acquire) {
                return Ok(());
            }
            let mut newest = None;
            loop {
                let Some(input) = shared.queue.lock().expect("lock").pop_front() else {
                    break;
                };
                if input.keyframe {
                    if waiting_keyframe {
                        self.decoder.reset()?;
                    }
                    waiting_keyframe = false;
                } else if !input.contiguous {
                    // Decodificar com referência faltando mostraria blocos borrados: fica a
                    // última imagem boa até o próximo quadro-chave.
                    waiting_keyframe = true;
                }
                if waiting_keyframe {
                    shared.stats.lock().expect("lock").totals.discarded += 1;
                    continue;
                }
                let start = Instant::now();
                sequence += 1;
                let result = self
                    .decoder
                    .decode(&input.data, sequence * 10_000_000 / i64::from(crate::FPS));
                let mut stats = shared.stats.lock().expect("lock");
                match result {
                    Ok(frames) => {
                        let now = Instant::now();
                        let took = now.duration_since(start).as_secs_f64() * 1000.0;
                        stats.decode_ms.push(now, took);
                        silent = if frames.is_empty() { silent + 1 } else { 0 };
                        if silent >= SILENT_LIMIT {
                            tracing::debug!("decoder sem imagem; pedindo quadro-chave");
                            silent = 0;
                            waiting_keyframe = true;
                        }
                        for frame in frames {
                            if frame.corrupted {
                                waiting_keyframe = true;
                            } else {
                                stats.totals.decoded += 1;
                                newest = Some(frame);
                            }
                        }
                    }
                    Err(error) => {
                        if self.gpu.is_lost() || gpu::is_device_lost(&error) {
                            return Err(error);
                        }
                        tracing::debug!("quadro rejeitado pelo decoder: {error:#}");
                        stats.totals.discarded += 1;
                        waiting_keyframe = true;
                    }
                }
            }

            if !waiting_keyframe {
                asked = None;
            } else if asked.is_none_or(|at| at.elapsed() >= KEYFRAME_RETRY) {
                asked = Some(Instant::now());
                shared.stats.lock().expect("lock").totals.keyframe_requests += 1;
                let _ = notices.send(ViewerNotice::KeyframeNeeded);
            }

            let resized = signals.resized.swap(false, Ordering::AcqRel);
            let fresh = newest.is_some();
            if fresh {
                self.last = newest;
            }
            // Redimensionar com a transmissão parada também redesenha a última imagem.
            if fresh || resized {
                self.present(signals)?;
                *progressed = true;
                if fresh {
                    let now = Instant::now();
                    let mut stats = shared.stats.lock().expect("lock");
                    stats.totals.presented += 1;
                    stats.presented.push(now, 1.0);
                }
            }
        }
    }

    fn present(&mut self, signals: &WindowSignals) -> Result<()> {
        let Some(frame) = &self.last else {
            return Ok(());
        };
        let size = window::client_size(self.hwnd);
        // Minimizada: continua decodificando, sem desenhar.
        if size.0 == 0 || size.1 == 0 {
            return Ok(());
        }
        let input = gpu::texture_size(&frame.texture);
        let presenter = match &mut self.presenter {
            Some(presenter) => {
                presenter.adapt(&self.gpu, input, size)?;
                presenter
            }
            // Só agora: até o primeiro quadro a área mostra o texto de espera.
            none => {
                signals.showing.store(true, Ordering::Release);
                none.insert(Presenter::new(
                    &self.gpu,
                    &self.factory,
                    self.hwnd,
                    input,
                    size,
                )?)
            }
        };
        presenter.present(&self.gpu, frame)
    }
}

/// Swap chain da janela e o conversor NV12 → RGB no tamanho dela.
struct Presenter {
    swapchain: IDXGISwapChain1,
    processor: VideoProcessor,
    view: Option<ID3D11VideoProcessorOutputView>,
    input: (u32, u32),
    size: (u32, u32),
}

impl Presenter {
    fn new(
        gpu: &Gpu,
        factory: &IDXGIFactory2,
        hwnd: HWND,
        input: (u32, u32),
        size: (u32, u32),
    ) -> Result<Self> {
        let desc = DXGI_SWAP_CHAIN_DESC1 {
            Width: size.0,
            Height: size.1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
            BufferCount: 3,
            Scaling: DXGI_SCALING_STRETCH,
            SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
            AlphaMode: DXGI_ALPHA_MODE_IGNORE,
            ..Default::default()
        };
        // SAFETY: dispositivo, janela e descrição válidos durante as chamadas.
        let swapchain = unsafe {
            let swapchain = factory.CreateSwapChainForHwnd(&gpu.device, hwnd, &desc, None, None)?;
            factory.MakeWindowAssociation(hwnd, DXGI_MWA_NO_ALT_ENTER)?;
            swapchain
        };
        Ok(Self {
            swapchain,
            processor: Self::processor(gpu, input, size)?,
            view: None,
            input,
            size,
        })
    }

    fn processor(gpu: &Gpu, input: (u32, u32), size: (u32, u32)) -> Result<VideoProcessor> {
        VideoProcessor::new(
            gpu,
            input,
            size,
            DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709,
            DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709,
        )
    }

    fn adapt(&mut self, gpu: &Gpu, input: (u32, u32), size: (u32, u32)) -> Result<()> {
        if input == self.input && size == self.size {
            return Ok(());
        }
        self.view = None;
        if size != self.size {
            // SAFETY: a única referência aos buffers era a vista solta acima.
            unsafe {
                gpu.context.Flush();
                self.swapchain
                    .ResizeBuffers(
                        0,
                        size.0,
                        size.1,
                        DXGI_FORMAT_UNKNOWN,
                        DXGI_SWAP_CHAIN_FLAG(0),
                    )
                    .context("redimensionamento da janela de vídeo")?;
            }
        }
        self.processor = Self::processor(gpu, input, size)?;
        (self.input, self.size) = (input, size);
        Ok(())
    }

    fn present(&mut self, gpu: &Gpu, frame: &DecodedFrame) -> Result<()> {
        let view = match &self.view {
            Some(view) => view,
            None => {
                // No modelo flip o buffer 0 é sempre o da próxima imagem.
                // SAFETY: interface viva.
                let buffer: ID3D11Texture2D = unsafe { self.swapchain.GetBuffer(0)? };
                self.view.insert(self.processor.output_view(gpu, &buffer)?)
            }
        };
        self.processor
            .draw(gpu, &frame.texture, frame.slice, frame.visible, view)?;
        // Intervalo 0 no modelo flip: não bloqueia, não rasga a imagem e, se dois quadros
        // caírem na mesma atualização do monitor, só o mais novo aparece.
        // SAFETY: interface viva.
        let status = unsafe { self.swapchain.Present(0, DXGI_PRESENT(0)) };
        if status.is_err() {
            bail!(anyhow!(windows::core::Error::from(status)).context("apresentação da imagem"));
        }
        Ok(())
    }
}
