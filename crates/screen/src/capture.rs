//! Captura com Windows.Graphics.Capture: sempre o quadro mais recente, sem fila.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use windows::Foundation::{TimeSpan, TypedEventHandler};
use windows::Graphics::Capture::{
    Direct3D11CaptureFrame, Direct3D11CaptureFramePool, GraphicsCaptureAccess,
    GraphicsCaptureAccessKind, GraphicsCaptureItem, GraphicsCaptureSession,
};
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Graphics::SizeInt32;
use windows::Win32::Graphics::Direct3D11::ID3D11Texture2D;
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::System::WinRT::Direct3D11::{
    CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess,
};
use windows::core::Interface;

use crate::gpu::{Gpu, texture_size};

/// Um quadro fica guardado aqui, outro pode estar em conversão e o terceiro recebe o próximo.
const BUFFERS: i32 = 3;
const INCOMPLETE_LIMIT: Duration = Duration::from_millis(200);

#[derive(Default)]
struct Shared {
    latest: Mutex<Option<Direct3D11CaptureFrame>>,
    closed: AtomicBool,
}

pub(crate) struct Capture {
    pool: Direct3D11CaptureFramePool,
    session: GraphicsCaptureSession,
    device: IDirect3DDevice,
    format: DirectXPixelFormat,
    size: SizeInt32,
    shared: Arc<Shared>,
    item: GraphicsCaptureItem,
    /// Desde quando falta um quadro que caiba na textura.
    incomplete: Option<Instant>,
}

pub(crate) struct CapturedFrame {
    /// Segura o buffer da captura até a conversão ser enviada à GPU.
    _frame: Direct3D11CaptureFrame,
    pub texture: ID3D11Texture2D,
    /// Tamanho do conteúdo, que pode ser menor que a textura logo após um redimensionamento.
    pub content: (u32, u32),
}

impl Capture {
    pub fn start(gpu: &Gpu, item: &GraphicsCaptureItem, hdr: bool) -> Result<Self> {
        let dxgi: IDXGIDevice = gpu.device.cast()?;
        // SAFETY: `dxgi` é o dispositivo vivo desta sessão.
        let device: IDirect3DDevice =
            unsafe { CreateDirect3D11DeviceFromDXGIDevice(&dxgi)? }.cast()?;
        let format = if hdr {
            DirectXPixelFormat::R16G16B16A16Float
        } else {
            DirectXPixelFormat::B8G8R8A8UIntNormalized
        };
        let size = at_least_one(item.Size()?);
        let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(&device, format, BUFFERS, size)
            .context("captura de tela indisponível (requer Windows 10 1903 ou mais novo)")?;
        let session = pool.CreateCaptureSession(item)?;

        let shared = Arc::new(Shared::default());
        // Esvazia a fila assim que cada quadro chega. Sem isso, num monitor de 144 Hz os
        // buffers encheriam com quadros velhos e o mais novo seria descartado pelo Windows.
        let sink = shared.clone();
        pool.FrameArrived(&TypedEventHandler::new(
            move |pool: windows::core::Ref<Direct3D11CaptureFramePool>, _| {
                if let Some(pool) = pool.as_ref()
                    && let Ok(frame) = pool.TryGetNextFrame()
                {
                    let old = sink.latest.lock().expect("lock").replace(frame);
                    if let Some(old) = old {
                        let _ = old.Close();
                    }
                }
                Ok(())
            },
        ))?;
        let sink = shared.clone();
        item.Closed(&TypedEventHandler::new(move |_, _| {
            sink.closed.store(true, Ordering::Release);
            Ok(())
        }))?;

        // Opcionais por versão do Windows: onde não existem, vale o padrão do sistema.
        let cursor = session.SetIsCursorCaptureEnabled(true).is_ok();
        let borderless =
            GraphicsCaptureAccess::RequestAccessAsync(GraphicsCaptureAccessKind::Borderless)
                .and_then(|request| request.join())
                .and_then(|_| session.SetIsBorderRequired(false))
                .is_ok();
        // Um jogo a 300 fps geraria uma cópia por quadro; 200 por segundo já bastam para
        // ter sempre um quadro recente. (Windows 11 24H2.)
        let _ = session.SetMinUpdateInterval(TimeSpan { Duration: 50_000 });
        session
            .StartCapture()
            .context("o Windows recusou a captura")?;
        tracing::info!(
            largura = size.Width,
            altura = size.Height,
            hdr,
            cursor,
            borderless,
            "captura iniciada"
        );
        Ok(Self {
            pool,
            session,
            device,
            format,
            size,
            shared,
            item: item.clone(),
            incomplete: None,
        })
    }

    /// A janela foi fechada ou o monitor foi desconectado?
    pub fn closed(&self) -> bool {
        self.shared.closed.load(Ordering::Acquire)
    }

    /// Recomeça a captura se a janela cresceu e ficou parada: o Windows só manda outro quadro
    /// quando algo muda nela, mas toda sessão nova começa com um completo.
    pub fn refresh_if_incomplete(&mut self, gpu: &Gpu) -> Result<()> {
        if self
            .incomplete
            .is_some_and(|since| since.elapsed() >= INCOMPLETE_LIMIT)
        {
            let hdr = self.format == DirectXPixelFormat::R16G16B16A16Float;
            *self = Self::start(gpu, &self.item, hdr)?;
        }
        Ok(())
    }

    /// Quadro novo desde a última chamada, se houver.
    pub fn take(&mut self) -> Result<Option<CapturedFrame>> {
        let Some(frame) = self.shared.latest.lock().expect("lock").take() else {
            return Ok(None);
        };
        let content = frame.ContentSize()?;
        let access: IDirect3DDxgiInterfaceAccess = frame.Surface()?.cast()?;
        // SAFETY: a superfície da captura é sempre uma textura D3D11.
        let texture: ID3D11Texture2D = unsafe { access.GetInterface()? };
        if content != self.size && content.Width > 0 && content.Height > 0 {
            // Vale a partir do próximo quadro.
            self.size = content;
            self.pool
                .Recreate(&self.device, self.format, BUFFERS, content)
                .context("redimensionamento da captura")?;
        }
        let size = at_least_one(content);
        // Ao crescer, o primeiro quadro ainda vem na textura antiga: só um pedaço da janela.
        let room = texture_size(&texture);
        if size.Width as u32 > room.0 || size.Height as u32 > room.1 {
            self.incomplete.get_or_insert_with(Instant::now);
            return Ok(None);
        }
        self.incomplete = None;
        Ok(Some(CapturedFrame {
            _frame: frame,
            texture,
            content: (size.Width as u32, size.Height as u32),
        }))
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        let _ = self.session.Close();
        let _ = self.pool.Close();
        if let Some(frame) = self.shared.latest.lock().expect("lock").take() {
            let _ = frame.Close();
        }
    }
}

fn at_least_one(size: SizeInt32) -> SizeInt32 {
    SizeInt32 {
        Width: size.Width.max(1),
        Height: size.Height.max(1),
    }
}
