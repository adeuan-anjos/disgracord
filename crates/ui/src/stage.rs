//! A tela de alguém dentro da janela: a imagem do `disgracord-screen.exe`,
//! copiada na placa de vídeo para uma textura que o GPUI desenha.
//!
//! O contrato com o outro processo está em [`disgracord_protocol::surface`]. O
//! GPUI não conhece o mutex das texturas compartilhadas e pode redesenhar um
//! quadro a qualquer momento: por isso a cópia, para uma textura só daqui.

use std::ffi::c_void;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, bail};
use coss_gpui::ActiveTheme as _;
use coss_gpui::kit::{
    App, AppContext as _, Bounds, Context, Corners, DevicePixels, Div, Entity, EventEmitter,
    ExternalTexture, ExternalTextureDevice, ExternalTextureSource, IntoElement, ParentElement as _,
    Pixels, Render, Size, Styled as _, WeakEntity, Window, canvas, div, point, px, size,
};
use disgracord_protocol::surface::{self, BUFFERS, Header, Published, SIZE};
use windows::Win32::Foundation::{HANDLE, S_OK, WAIT_OBJECT_0, WAIT_TIMEOUT};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::{DXGI_SHARED_RESOURCE_READ, IDXGIDevice, IDXGIKeyedMutex};
use windows::Win32::System::Memory::{
    FILE_MAP_READ, FILE_MAP_WRITE, MEMORY_MAPPED_VIEW_ADDRESS, MapViewOfFile, OpenFileMappingW,
    UnmapViewOfFile,
};
use windows::Win32::System::Threading::{
    CreateEventW, INFINITE, OpenEventW, SYNCHRONIZATION_SYNCHRONIZE, SetEvent,
    WaitForMultipleObjects,
};
use windows::Win32::UI::WindowsAndMessaging::{
    SetWindowDisplayAffinity, WDA_EXCLUDEFROMCAPTURE, WDA_NONE,
};
use windows::core::{HRESULT, HSTRING, Interface as _};

use crate::lifecycle::hwnd;

/// Com a placa reiniciada, o outro processo leva um instante para recriar as
/// texturas dele.
const RECOVERY: Duration = Duration::from_secs(3);

/// A placa da janela (o LUID), se ela puder mostrar vídeo.
pub fn adapter(window: &Window) -> Option<i64> {
    let device = window.external_texture_device().filter(|d| !d.software)?;
    // SAFETY: dispositivo vivo enquanto a janela não o recriar, o que não acontece
    // durante esta chamada.
    let luid = unsafe {
        let device = ID3D11Device::from_raw_borrowed(&device.native_device)?;
        let device = device.cast::<IDXGIDevice>().ok()?;
        device.GetAdapter().ok()?.GetDesc().ok()?.AdapterLuid
    };
    Some(i64::from(luid.HighPart) << 32 | i64::from(luid.LowPart))
}

/// Tira a janela das capturas de tela, ou a devolve.
pub fn hide_from_capture(window: &Window, hidden: bool) {
    if let Some(window) = hwnd(window) {
        let affinity = if hidden {
            WDA_EXCLUDEFROMCAPTURE
        } else {
            WDA_NONE
        };
        // SAFETY: a janela existe e é deste processo.
        let _ = unsafe { SetWindowDisplayAffinity(window, affinity) };
    }
}

/// O texto de quem ainda não tem imagem.
pub fn waiting(cx: &App) -> Div {
    div()
        .size_full()
        .flex()
        .items_center()
        .justify_center()
        .text_color(cx.theme().muted_foreground)
        .child("Aguardando a transmissão…")
}

/// Não há como mostrar a imagem aqui.
pub struct Broken;

/// O vídeo. Um quadro novo só reapresenta a última cena da janela; ela é refeita
/// quando a imagem muda de tamanho ou de textura.
pub struct Stage {
    link: Arc<Link>,
    textures: Option<Textures>,
    shown: Option<Shown>,
    /// Desde quando há quadros que não podem ser abertos.
    failing: Option<Instant>,
}

struct Shown {
    texture: ExternalTexture,
    frame: Published,
}

impl EventEmitter<Broken> for Stage {}

impl Stage {
    pub fn open(name: &str, window: &Window, cx: &mut App) -> Result<Entity<Self>> {
        let link = Arc::new(Link::open(name)?);
        let (sender, frames) = async_channel::bounded(1);
        let waiting = link.clone();
        std::thread::Builder::new()
            .name("screen-frames".into())
            .spawn(move || {
                while waiting.wait() {
                    // Cheio: a interface ainda não tratou o anterior, e vai
                    // encontrar o mais novo.
                    if let Err(async_channel::TrySendError::Closed(())) = sender.try_send(()) {
                        break;
                    }
                }
            })?;
        Ok(cx.new(|cx| {
            cx.spawn_in(window, async move |this: WeakEntity<Self>, cx| {
                while frames.recv().await.is_ok() {
                    if this.update_in(cx, Self::next_frame).is_err() {
                        break;
                    }
                }
            })
            .detach();
            Self {
                link,
                textures: None,
                shown: None,
                failing: None,
            }
        }))
    }

    /// Mostra o quadro mais novo, refazendo a janela só quando é preciso.
    fn next_frame(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let content = |stage: &Self| stage.shown.as_ref().map(|s| s.texture.content_size());
        let before = content(self);
        let done = match self.update(window.external_texture_device()) {
            // Quem trata as falhas, e o fim delas, é o `render`.
            _ if self.failing.is_some() => false,
            Ok(false) => true,
            Ok(true) => {
                content(self) == before
                    && (self.shown.as_ref())
                        .is_some_and(|s| window.refresh_external_texture(&s.texture))
            }
            Err(_) => false,
        };
        if !done {
            cx.notify();
        }
    }

    /// Traz o quadro mais novo. `false` se não havia um.
    fn update(&mut self, device: Option<ExternalTextureDevice>) -> Result<bool> {
        let header = self.link.header();
        let Some(latest) = header.latest() else {
            return Ok(false);
        };
        let device = device.context("a janela não aceita vídeo")?;
        let current = |t: &Textures| (t.epoch, t.generation) == (latest.epoch, device.generation);
        if !self.textures.as_ref().is_some_and(current) {
            self.textures = None;
            self.textures = Some(Textures::open(&self.link.name, latest.epoch, &device)?);
        } else if self.shown.as_ref().is_some_and(|s| s.frame == latest) {
            return Ok(false);
        }
        let textures = self.textures.as_ref().expect("aberto acima");
        let Some(shown) = textures.copy_latest(header)? else {
            return Ok(false);
        };
        self.shown = Some(shown);
        Ok(true)
    }
}

impl Drop for Stage {
    fn drop(&mut self) {
        self.link.stop();
    }
}

impl Render for Stage {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        match self.update(window.external_texture_device()) {
            Ok(_) => self.failing = None,
            Err(_) => {
                let since = *self.failing.get_or_insert_with(Instant::now);
                if self.shown.is_none() || since.elapsed() > RECOVERY {
                    cx.emit(Broken);
                }
            }
        }
        let content = div().size_full();
        let Some(shown) = &self.shown else {
            return content.child(waiting(cx));
        };
        let (texture, link) = (shown.texture.clone(), self.link.clone());
        content.child(
            canvas(
                |_, _, _| {},
                move |area, (), window, _| {
                    let scale = window.scale_factor();
                    let pixels = |length: Pixels| (f32::from(length) * scale).round() as u32;
                    link.header()
                        .want((pixels(area.size.width), pixels(area.size.height)));
                    let bounds = place(area, texture.content_size(), scale);
                    window.paint_external_texture(bounds, Corners::default(), texture);
                },
            )
            .size_full(),
        )
    }
}

/// No centro da área, inteira. Já entregue no tamanho certo, fica pixel a pixel.
fn place(area: Bounds<Pixels>, content: Size<DevicePixels>, scale: f32) -> Bounds<Pixels> {
    let width = content.width.0 as f32 / scale;
    let height = content.height.0 as f32 / scale;
    let zoom = (f32::from(area.size.width) / width).min(f32::from(area.size.height) / height);
    // A diferença de um arredondamento não vale borrar a imagem.
    let zoom = if (zoom - 1.).abs() < 0.005 { 1. } else { zoom };
    let drawn = size(px(width * zoom), px(height * zoom));
    let snap = |length: Pixels| px((f32::from(length) * scale).round() / scale);
    let origin = point(
        snap(area.origin.x + (area.size.width - drawn.width) / 2.),
        snap(area.origin.y + (area.size.height - drawn.height) / 2.),
    );
    Bounds::new(origin, drawn)
}

/// A memória e os eventos, abertos pelo nome.
struct Link {
    name: String,
    header: MEMORY_MAPPED_VIEW_ADDRESS,
    _memory: OwnedHandle,
    frame: OwnedHandle,
    stop: OwnedHandle,
}

// SAFETY: handles e memória do processo, sem dono de thread; o `Header` só tem
// atômicos.
unsafe impl Send for Link {}
// SAFETY: idem.
unsafe impl Sync for Link {}

impl Link {
    fn open(name: &str) -> Result<Self> {
        let header_name = HSTRING::from(surface::header_name(name));
        let event_name = HSTRING::from(surface::event_name(name));
        // SAFETY: nomes vivos durante as chamadas; cada handle novo tem um só dono, e
        // a vista é desfeita no `Drop`.
        unsafe {
            let access = FILE_MAP_READ | FILE_MAP_WRITE;
            let memory = OpenFileMappingW(access.0, false, &header_name)?;
            let memory = OwnedHandle::from_raw_handle(memory.0);
            let frame = OpenEventW(SYNCHRONIZATION_SYNCHRONIZE, false, &event_name)?;
            let frame = OwnedHandle::from_raw_handle(frame.0);
            let stop = OwnedHandle::from_raw_handle(CreateEventW(None, true, false, None)?.0);
            let handle = HANDLE(memory.as_raw_handle());
            let header = MapViewOfFile(handle, access, 0, 0, size_of::<Header>());
            if header.Value.is_null() {
                return Err(windows::core::Error::from_thread().into());
            }
            Ok(Self {
                name: name.to_owned(),
                header,
                _memory: memory,
                frame,
                stop,
            })
        }
    }

    fn header(&self) -> &Header {
        // SAFETY: vista do tamanho e alinhamento de `Header`, viva até o `Drop`, e os
        // dois processos só usam os atômicos.
        unsafe { &*self.header.Value.cast::<Header>() }
    }

    /// Dorme até o próximo quadro. `false` depois de [`Self::stop`].
    fn wait(&self) -> bool {
        let handles = [&self.stop, &self.frame].map(|h| HANDLE(h.as_raw_handle()));
        // SAFETY: handles vivos durante a espera.
        let result = unsafe { WaitForMultipleObjects(&handles, false, INFINITE) };
        result.0 == WAIT_OBJECT_0.0 + 1
    }

    fn stop(&self) {
        // SAFETY: handle vivo.
        let _ = unsafe { SetEvent(HANDLE(self.stop.as_raw_handle())) };
    }
}

impl Drop for Link {
    fn drop(&mut self) {
        // SAFETY: vista criada em `open`.
        let _ = unsafe { UnmapViewOfFile(self.header) };
    }
}

/// A textura só deste processo, reescrita a cada quadro mesmo estando na cena: a
/// cópia passa pelo contexto imediato da janela, que executa na ordem de envio, e o
/// desenho anterior termina de lê-la antes.
struct Frame {
    texture: ID3D11Texture2D,
    /// Largura e altura da imagem.
    content: [AtomicU32; 2],
}

// SAFETY: o GPUI protege o dispositivo para várias threads, e a textura só é
// escrita na thread da interface.
unsafe impl Send for Frame {}
// SAFETY: idem.
unsafe impl Sync for Frame {}

// SAFETY: `texture` vive enquanto o `Frame` viver.
unsafe impl ExternalTextureSource for Frame {
    fn native_texture(&self) -> *mut c_void {
        self.texture.as_raw()
    }

    fn size(&self) -> Size<DevicePixels> {
        device_size(SIZE)
    }

    fn content_size(&self) -> Size<DevicePixels> {
        let [width, height] = &self.content;
        device_size((
            width.load(Ordering::Relaxed),
            height.load(Ordering::Relaxed),
        ))
    }
}

fn device_size((width, height): (u32, u32)) -> Size<DevicePixels> {
    size(DevicePixels(width as i32), DevicePixels(height as i32))
}

/// As texturas do outro processo e a daqui, no dispositivo da janela.
struct Textures {
    epoch: u32,
    generation: u64,
    context: ID3D11DeviceContext,
    shared: Vec<(ID3D11Texture2D, IDXGIKeyedMutex)>,
    frame: Arc<Frame>,
}

impl Textures {
    fn open(name: &str, epoch: u32, device: &ExternalTextureDevice) -> Result<Self> {
        let desc = D3D11_TEXTURE2D_DESC {
            Width: SIZE.0,
            Height: SIZE.1,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
            ..Default::default()
        };
        // SAFETY: o dispositivo vale durante a chamada, e as interfaces criadas
        // guardam a própria referência; nomes e descrição vivem durante as chamadas.
        unsafe {
            let native = ID3D11Device::from_raw_borrowed(&device.native_device)
                .context("dispositivo nulo")?;
            let opener: ID3D11Device1 = native.cast()?;
            let shared = (0..BUFFERS)
                .map(|buffer| {
                    let name = HSTRING::from(surface::texture_name(name, epoch, buffer));
                    let texture: ID3D11Texture2D =
                        opener.OpenSharedResourceByName(&name, DXGI_SHARED_RESOURCE_READ.0)?;
                    let mut found = D3D11_TEXTURE2D_DESC::default();
                    texture.GetDesc(&mut found);
                    if (found.Width, found.Height, found.Format) != (SIZE.0, SIZE.1, desc.Format) {
                        bail!("textura inesperada");
                    }
                    let mutex = texture.cast()?;
                    Ok((texture, mutex))
                })
                .collect::<Result<_>>()?;
            let mut texture = None;
            native.CreateTexture2D(&desc, None, Some(&mut texture))?;
            Ok(Self {
                epoch,
                generation: device.generation,
                context: native.GetImmediateContext()?,
                shared,
                frame: Arc::new(Frame {
                    texture: texture.context("textura nula")?,
                    content: Default::default(),
                }),
            })
        }
    }

    /// `None`: nada a mostrar agora; um próximo quadro já vem.
    fn copy_latest(&self, header: &Header) -> Result<Option<Shown>> {
        // Ocupada só se o outro processo publicou outra e já voltou a esta.
        for _ in 0..BUFFERS {
            let Some(frame) = header.latest().filter(|f| f.epoch == self.epoch) else {
                break;
            };
            let (source, mutex) = &self.shared[frame.buffer];
            if !acquire(mutex)? {
                continue;
            }
            let content = header.content(frame.buffer);
            if let Some((width, height)) = content {
                let area = D3D11_BOX {
                    right: width,
                    bottom: height,
                    back: 1,
                    ..Default::default()
                };
                // SAFETY: texturas do mesmo dispositivo e tamanho, que contém `area`.
                unsafe {
                    self.context.CopySubresourceRegion(
                        &self.frame.texture,
                        0,
                        0,
                        0,
                        0,
                        source,
                        0,
                        Some(&area),
                    );
                }
                self.frame.content[0].store(width, Ordering::Relaxed);
                self.frame.content[1].store(height, Ordering::Relaxed);
            }
            // SAFETY: mutex adquirido acima.
            unsafe { mutex.ReleaseSync(0)? };
            if content.is_none() {
                break;
            }
            return Ok(Some(Shown {
                texture: ExternalTexture::new(self.frame.clone()),
                frame,
            }));
        }
        Ok(None)
    }
}

/// Tenta sem esperar. O `AcquireSync` do crate não serve: ele trata como sucesso
/// o prazo esgotado e o mutex abandonado, que são códigos positivos.
fn acquire(mutex: &IDXGIKeyedMutex) -> Result<bool> {
    // SAFETY: interface viva, e a chamada é a da própria tabela dela.
    let result = unsafe { (mutex.vtable().AcquireSync)(mutex.as_raw(), 0, 0) };
    if result == HRESULT(WAIT_TIMEOUT.0 as i32) {
        return Ok(false);
    }
    result.ok()?;
    if result != S_OK {
        bail!("o processo de tela terminou no meio de um quadro");
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::rc::Rc;

    use gpui::TestAppContext;
    use windows::Win32::Foundation::{HMODULE, INVALID_HANDLE_VALUE};
    use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_HARDWARE;
    use windows::Win32::Graphics::Dxgi::{DXGI_SHARED_RESOURCE_WRITE, IDXGIResource1};
    use windows::Win32::System::Memory::{CreateFileMappingW, PAGE_READWRITE};
    use windows::core::Owned;

    use super::*;

    fn device() -> Option<(ID3D11Device, ID3D11DeviceContext)> {
        let (mut device, mut context) = (None, None);
        // SAFETY: ponteiros de saída válidos durante a chamada.
        unsafe {
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_HARDWARE,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )
            .ok()?;
        }
        device.zip(context)
    }

    fn texture(device: &ID3D11Device, usage: D3D11_USAGE) -> ID3D11Texture2D {
        let shared = usage == D3D11_USAGE_DEFAULT;
        let desc = D3D11_TEXTURE2D_DESC {
            Width: SIZE.0,
            Height: SIZE.1,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: usage,
            BindFlags: if shared {
                (D3D11_BIND_RENDER_TARGET | D3D11_BIND_SHADER_RESOURCE).0 as u32
            } else {
                0
            },
            CPUAccessFlags: if shared {
                0
            } else {
                D3D11_CPU_ACCESS_READ.0 as u32
            },
            MiscFlags: if shared {
                (D3D11_RESOURCE_MISC_SHARED_NTHANDLE | D3D11_RESOURCE_MISC_SHARED_KEYEDMUTEX).0
                    as u32
            } else {
                0
            },
        };
        let mut texture = None;
        // SAFETY: descrição e saída válidas durante a chamada.
        unsafe { device.CreateTexture2D(&desc, None, Some(&mut texture)) }.unwrap();
        texture.unwrap()
    }

    /// O papel do processo de tela, com cores em vez de vídeo.
    struct Writer {
        name: String,
        device: ID3D11Device,
        context: ID3D11DeviceContext,
        _memory: Owned<HANDLE>,
        event: Owned<HANDLE>,
        textures: Vec<(ID3D11Texture2D, IDXGIKeyedMutex, Owned<HANDLE>)>,
        epoch: u32,
        sequence: u32,
    }

    impl Writer {
        fn new() -> Option<Self> {
            let (device, context) = device()?;
            let name = format!("Local\\DisgracordTest-{}", std::process::id());
            let memory = HSTRING::from(surface::header_name(&name));
            let event = HSTRING::from(surface::event_name(&name));
            // SAFETY: nomes vivos durante as chamadas; os handles passam a `Owned`.
            unsafe {
                Some(Self {
                    _memory: Owned::new(
                        CreateFileMappingW(
                            INVALID_HANDLE_VALUE,
                            None,
                            PAGE_READWRITE,
                            0,
                            size_of::<Header>() as u32,
                            &memory,
                        )
                        .unwrap(),
                    ),
                    event: Owned::new(CreateEventW(None, false, false, &event).unwrap()),
                    name,
                    device,
                    context,
                    textures: Vec::new(),
                    epoch: 0,
                    sequence: 0,
                })
            }
        }

        /// Como depois de reiniciar a placa.
        fn recreate(&mut self) {
            self.epoch += 1;
            self.textures = (0..BUFFERS)
                .map(|buffer| {
                    let name = surface::texture_name(&self.name, self.epoch, buffer);
                    let texture = texture(&self.device, D3D11_USAGE_DEFAULT);
                    let access = DXGI_SHARED_RESOURCE_READ.0 | DXGI_SHARED_RESOURCE_WRITE.0;
                    // SAFETY: nome vivo durante a chamada; o handle passa a `Owned`.
                    let handle = unsafe {
                        let resource: IDXGIResource1 = texture.cast().unwrap();
                        resource
                            .CreateSharedHandle(None, access, &HSTRING::from(name))
                            .map(|handle| Owned::new(handle))
                            .unwrap()
                    };
                    let mutex = texture.cast().unwrap();
                    (texture, mutex, handle)
                })
                .collect();
        }

        fn show(&mut self, link: &Link, buffer: usize, color: [f32; 4], content: (u32, u32)) {
            let (texture, mutex, _) = &self.textures[buffer];
            let mut target = None;
            assert!(acquire(mutex).unwrap());
            // SAFETY: recursos do mesmo dispositivo, com o mutex adquirido.
            unsafe {
                self.device
                    .CreateRenderTargetView(texture, None, Some(&mut target))
                    .unwrap();
                self.context
                    .ClearRenderTargetView(target.as_ref().unwrap(), &color);
                mutex.ReleaseSync(0).unwrap();
            }
            link.header().set_content(buffer, content);
            self.sequence += 1;
            link.header().publish(Published {
                epoch: self.epoch,
                sequence: self.sequence,
                buffer,
            });
            // SAFETY: handle vivo.
            unsafe { SetEvent(*self.event) }.unwrap();
        }
    }

    const RED: [f32; 4] = [1., 0., 0., 1.];
    const GREEN: [f32; 4] = [0., 1., 0., 1.];
    const BLUE: [f32; 4] = [0., 0., 1., 1.];

    #[test]
    fn frames_cross_devices_into_one_texture() {
        let (Some(mut writer), Some((device, context))) = (Writer::new(), device()) else {
            eprintln!("pulado: sem placa de vídeo");
            return;
        };
        let window = Some(ExternalTextureDevice {
            native_device: device.as_raw(),
            generation: 1,
            software: false,
            video_support: true,
        });
        let staging = texture(&device, D3D11_USAGE_STAGING);
        // O pixel do canto, na ordem vermelho, verde e azul, e o tamanho.
        let look = |frame: &ExternalTexture| {
            let raw = frame.native_texture();
            let mut map = D3D11_MAPPED_SUBRESOURCE::default();
            // SAFETY: a textura vive em `frame`; o pixel lido é o primeiro da área.
            let [b, g, r, _] = unsafe {
                let source = ID3D11Texture2D::from_raw_borrowed(&raw).unwrap();
                context.CopyResource(&staging, source);
                context
                    .Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut map))
                    .unwrap();
                let pixel = map.pData.cast::<[u8; 4]>().read();
                context.Unmap(&staging, 0);
                pixel
            };
            let size = frame.content_size();
            ([r, g, b].map(|v| v > 127), (size.width.0, size.height.0))
        };
        let (red, green, blue) = (
            [true, false, false],
            [false, true, false],
            [false, false, true],
        );

        assert!(Link::open("Local\\DisgracordTest-nenhum").is_err());
        let link = Arc::new(Link::open(&writer.name).unwrap());
        let mut stage = Stage {
            link: link.clone(),
            textures: None,
            shown: None,
            failing: None,
        };
        let shown = |stage: &Stage| stage.shown.as_ref().unwrap().texture.clone();
        assert!(!stage.update(window).unwrap());
        assert!(stage.shown.is_none(), "ainda sem quadro");

        writer.recreate();
        writer.show(&link, 0, RED, (800, 450));
        assert!(link.wait());
        assert!(stage.update(window).unwrap());
        let first = shown(&stage);
        assert_eq!(look(&first), (red, (800, 450)));
        assert!(!stage.update(window).unwrap(), "o mesmo quadro");

        // Ocupado, não espera: fica o que já estava.
        writer.show(&link, 1, GREEN, (1920, 1080));
        assert!(acquire(&writer.textures[1].1).unwrap());
        let start = Instant::now();
        assert!(!stage.update(window).unwrap());
        assert!(start.elapsed() < Duration::from_millis(500));
        assert_eq!(look(&first), (red, (800, 450)));
        // SAFETY: adquirido acima.
        unsafe { writer.textures[1].1.ReleaseSync(0) }.unwrap();

        // A textura que está na cena recebe os quadros seguintes.
        assert!(stage.update(window).unwrap());
        assert_eq!(look(&first), (green, (1920, 1080)));
        writer.show(&link, 0, BLUE, (640, 360));
        assert!(stage.update(window).unwrap());
        assert_eq!(look(&first), (blue, (640, 360)));
        assert!(shown(&stage) == first);

        // Placa reiniciada no outro processo, e depois na janela.
        writer.recreate();
        writer.show(&link, 2, RED, (320, 180));
        assert!(stage.update(window).unwrap());
        let second = shown(&stage);
        assert!(second != first);
        assert_eq!(look(&second), (red, (320, 180)));
        let recovered = window.map(|device| ExternalTextureDevice {
            generation: 2,
            ..device
        });
        assert!(stage.update(recovered).unwrap());
        assert!(shown(&stage) != second);
        assert_eq!(stage.textures.as_ref().unwrap().generation, 2);
        assert_eq!(look(&shown(&stage)).0, red);

        // Sem as texturas anunciadas, é erro, e não um quadro qualquer.
        writer.textures.clear();
        link.header().publish(Published {
            epoch: 9,
            sequence: 1,
            buffer: 0,
        });
        assert!(stage.update(recovered).is_err());
        assert!(stage.update(None).is_err());
        drop(stage);
        assert!(!link.wait(), "a thread do quadro termina");
    }

    struct Fake;

    // SAFETY: nulo; o renderizador de teste não abre a textura.
    unsafe impl ExternalTextureSource for Fake {
        fn native_texture(&self) -> *mut c_void {
            std::ptr::null_mut()
        }

        fn size(&self) -> Size<DevicePixels> {
            device_size(SIZE)
        }
    }

    struct Video {
        texture: ExternalTexture,
        renders: Rc<Cell<usize>>,
    }

    impl Render for Video {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            self.renders.set(self.renders.get() + 1);
            let texture = self.texture.clone();
            canvas(
                |_, _, _| {},
                move |area, (), window, _| {
                    // Durante o desenho, não.
                    assert!(!window.refresh_external_texture(&texture));
                    window.paint_external_texture(area, Corners::default(), texture);
                },
            )
            .size_full()
        }
    }

    /// O teste do GPUI não deixa ver a apresentação em si, só que ela foi aceita e
    /// que a janela não é refeita.
    #[gpui::test]
    fn a_new_frame_does_not_redraw_the_window(cx: &mut TestAppContext) {
        let texture = ExternalTexture::new(Arc::new(Fake));
        let renders = Rc::new(Cell::new(0));
        let (video, cx) = cx.add_window_view(|_, _| Video {
            texture: texture.clone(),
            renders: renders.clone(),
        });
        cx.run_until_parked();
        let drawn = renders.get();
        assert!(drawn > 0);

        assert!(cx.update(|window, _| window.refresh_external_texture(&texture)));
        cx.run_until_parked();
        assert_eq!(renders.get(), drawn);

        // Fora da cena, quem chamou tem de refazer a janela.
        let other = ExternalTexture::new(Arc::new(Fake));
        assert!(!cx.update(|window, _| window.refresh_external_texture(&other)));
        video.update(cx, |video, cx| {
            video.texture = other.clone();
            cx.notify();
        });
        cx.run_until_parked();
        assert_eq!(renders.get(), drawn + 1);
        assert!(cx.update(|window, _| window.refresh_external_texture(&other)));
        assert!(!cx.update(|window, _| window.refresh_external_texture(&texture)));
    }

    #[test]
    fn the_image_is_centered_and_not_resampled_at_the_right_size() {
        let area = Bounds::new(point(px(280.), px(42.)), size(px(800.), px(450.)));
        let content = |width, height| device_size((width, height));
        assert_eq!(place(area, content(1200, 675), 1.5), area);
        // Antes de o outro processo saber o tamanho.
        assert_eq!(place(area, content(1920, 1080), 1.5), area);
        // Mais alta que o vídeo: faixas em cima e embaixo.
        let tall = Bounds::new(area.origin, size(px(800.), px(550.)));
        let drawn = place(tall, content(800, 450), 1.);
        assert_eq!(drawn.origin, point(px(280.), px(92.)));
        assert_eq!(drawn.size, size(px(800.), px(450.)));
    }
}
