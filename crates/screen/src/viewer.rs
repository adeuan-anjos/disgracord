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
use windows::Win32::System::Power::{ES_CONTINUOUS, ES_DISPLAY_REQUIRED, SetThreadExecutionState};
use windows::Win32::UI::WindowsAndMessaging::{PostMessageW, WM_CLOSE};
use windows::core::Interface;

use crate::decoder::{DecodedFrame, Decoder};
use crate::gpu::{self, Gpu, VideoProcessor};
use crate::platform::{Event, MediaRuntime, wait_any};
use crate::stats::{ViewerStats, Window};
use crate::surface::{Channel, Surface};
use crate::window::{self, WindowSignals};

/// Intervalo entre pedidos de quadro-chave enquanto nenhum chega.
const KEYFRAME_RETRY: Duration = Duration::from_millis(500);
/// Um segundo sem conseguir decodificar: melhor recomeçar do próximo quadro-chave.
const QUEUE_FRAMES: usize = 60;
/// Meio segundo decodificando sem produzir nada: o decoder perdeu o fio e não avisou.
const SILENT_LIMIT: u32 = 30;
const GPU_RETRY: Duration = Duration::from_millis(500);
const RETRIES: u32 = 20;

#[derive(Debug, Clone, Default)]
pub struct ViewerConfig {
    pub title: String,
    /// Índice em [`crate::adapters`]; `None` usa a placa do monitor da janela.
    pub adapter: Option<u32>,
    /// Deixa a janela fora de qualquer captura de tela.
    pub hide_from_capture: bool,
    /// LUID da placa da interface: em vez de abrir a janela, entrega a imagem a ela
    /// (ver [`Viewer::surface`]).
    pub embed: Option<i64>,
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

/// Onde a imagem aparece.
enum Target {
    /// `video` é a janela filha que recebe a imagem.
    Window {
        adapter: Option<u32>,
        video: isize,
    },
    Interface {
        luid: i64,
        channel: Channel,
    },
}

/// Exibição em uma janela ou dentro da interface; soltar fecha.
pub struct Viewer {
    shared: Arc<Shared>,
    /// A moldura da janela.
    frame: Option<isize>,
    surface: Option<String>,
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
        let mut viewer = Self {
            shared: shared.clone(),
            frame: None,
            surface: None,
            threads: Vec::new(),
        };
        let mut target = if let Some(luid) = config.embed {
            let channel = Channel::new()?;
            viewer.surface = Some(channel.name().to_owned());
            Target::Interface { luid, channel }
        } else {
            let (created, handles) = sync_channel(1);
            viewer.threads.push(
                std::thread::Builder::new()
                    .name("screen-window".into())
                    .spawn(move || {
                        window::run(config.title, config.hide_from_capture, signals, &created);
                    })?,
            );
            let (frame, video) = handles
                .recv()
                .map_err(|_| anyhow!("a janela não pôde ser criada"))??;
            viewer.frame = Some(frame);
            Target::Window {
                adapter: config.adapter,
                video,
            }
        };
        let (notices, receiver) = channel();
        viewer.threads.push(
            std::thread::Builder::new()
                .name("screen-render".into())
                .spawn(move || render_thread(&mut target, &shared, &notices))?,
        );
        Ok((viewer, receiver))
    }

    /// Com `embed`, o nome da imagem que a interface deve abrir.
    pub fn surface(&self) -> Option<&str> {
        self.surface.as_deref()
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
        if let Some(frame) = self.frame {
            let frame = HWND(frame as *mut _);
            // SAFETY: se a janela já fechou, a mensagem só falha.
            let _ = unsafe { PostMessageW(Some(frame), WM_CLOSE, WPARAM(0), LPARAM(0)) };
        }
        for thread in self.threads.drain(..) {
            let _ = thread.join();
        }
    }
}

fn render_thread(target: &mut Target, shared: &Shared, notices: &Sender<ViewerNotice>) {
    let end = (|| {
        let _runtime = MediaRuntime::enter()?;
        let _priority = crate::platform::CaptureThread::enter();
        if let Target::Interface { .. } = target {
            // Na janela, a thread dela cuida disto. O pedido acaba com a thread.
            // SAFETY: sem ponteiros.
            unsafe { SetThreadExecutionState(ES_CONTINUOUS | ES_DISPLAY_REQUIRED) };
        }
        // Dentro da interface há a janela como alternativa: não insiste em uma placa que
        // nunca funcionou.
        let mut attempts = match target {
            Target::Window { .. } => RETRIES,
            Target::Interface { .. } => 0,
        };
        let mut failures = 0;
        loop {
            let mut progressed = false;
            let result = Renderer::new(target)
                .and_then(|mut renderer| renderer.run(shared, notices, &mut progressed));
            let Err(error) = result else {
                return Ok(());
            };
            if shared.signals.closed.load(Ordering::Acquire) {
                return Ok(());
            }
            if progressed {
                (failures, attempts) = (0, RETRIES);
            }
            failures += 1;
            if failures > attempts {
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

/// Para onde a imagem vai, em uma placa.
enum Output<'a> {
    Window {
        presenter: Option<Presenter>,
        factory: IDXGIFactory2,
        hwnd: HWND,
    },
    Interface {
        surface: Surface,
        channel: &'a Channel,
    },
}

struct Renderer<'a> {
    output: Output<'a>,
    last: Option<DecodedFrame>,
    decoder: Decoder,
    gpu: Gpu,
}

impl<'a> Renderer<'a> {
    fn new(target: &'a mut Target) -> Result<Self> {
        let adapters = gpu::adapters()?;
        let chosen = match target {
            Target::Window {
                adapter: Some(index),
                ..
            } => adapters.iter().find(|a| a.index == *index),
            Target::Window { video, .. } => {
                let hwnd = HWND(*video as *mut _);
                // A placa do monitor evita copiar cada quadro entre placas.
                // SAFETY: consulta que tolera uma janela já fechada.
                let monitor = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) };
                let home = gpu::monitor_output(&adapters, monitor).map_or(0, |(i, _)| i);
                adapters.get(home)
            }
            // Texturas só são abertas na placa em que foram criadas.
            Target::Interface { luid, .. } => {
                adapters.iter().find(|a| gpu::luid_value(a.luid) == *luid)
            }
        };
        let gpu = Gpu::new(chosen.context("nenhuma placa de vídeo compatível foi encontrada")?)?;
        let output = match target {
            Target::Window { video, .. } => Output::Window {
                presenter: None,
                // SAFETY: interfaces vivas; o dispositivo sabe de qual fábrica veio.
                factory: unsafe {
                    gpu.device
                        .cast::<IDXGIDevice>()?
                        .GetAdapter()?
                        .GetParent()?
                },
                hwnd: HWND(*video as *mut _),
            },
            Target::Interface { channel, .. } => Output::Interface {
                surface: Surface::new(&gpu, channel)?,
                channel,
            },
        };
        Ok(Self {
            output,
            last: None,
            decoder: Decoder::new(&gpu)?,
            gpu,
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
        let (presenter, factory, hwnd) = match &mut self.output {
            Output::Interface { surface, channel } => {
                return surface.present(&self.gpu, channel, frame);
            }
            Output::Window {
                presenter,
                factory,
                hwnd,
            } => (presenter, factory, *hwnd),
        };
        let size = window::client_size(hwnd);
        // Minimizada: continua decodificando, sem desenhar.
        if size.0 == 0 || size.1 == 0 {
            return Ok(());
        }
        let input = gpu::texture_size(&frame.texture);
        let presenter = match presenter {
            Some(presenter) => {
                presenter.adapt(&self.gpu, input, size)?;
                presenter
            }
            // Só agora: até o primeiro quadro a área mostra o texto de espera.
            none => {
                signals.showing.store(true, Ordering::Release);
                none.insert(Presenter::new(&self.gpu, factory, hwnd, input, size)?)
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
            processor: VideoProcessor::for_display(gpu, input, size)?,
            view: None,
            input,
            size,
        })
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
        self.processor = VideoProcessor::for_display(gpu, input, size)?;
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
