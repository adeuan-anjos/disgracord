//! Exibição dentro da interface: a imagem vai para texturas que ela abre na mesma
//! placa. O contrato está em [`disgracord_protocol::surface`].

use anyhow::{Context, Result, bail};
use disgracord_protocol::surface::{self, BUFFERS, Header, Published, SIZE};
use windows::Win32::Foundation::{
    ERROR_ALREADY_EXISTS, GetLastError, HANDLE, HLOCAL, INVALID_HANDLE_VALUE, LocalFree, S_OK,
    WAIT_TIMEOUT,
};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::{
    DXGI_SHARED_RESOURCE_READ, DXGI_SHARED_RESOURCE_WRITE, IDXGIKeyedMutex, IDXGIResource1,
};
use windows::Win32::Security::Authorization::{
    ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows::Win32::Security::{PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES};
use windows::Win32::System::Memory::{
    CreateFileMappingW, FILE_MAP_ALL_ACCESS, MEMORY_MAPPED_VIEW_ADDRESS, MapViewOfFile,
    PAGE_READWRITE, UnmapViewOfFile,
};
use windows::Win32::System::Threading::{CreateEventW, SetEvent};
use windows::core::{GUID, HRESULT, HSTRING, Interface, Owned, w};

use crate::decoder::DecodedFrame;
use crate::gpu::{self, Gpu, VideoProcessor};
use crate::letterbox;

/// Acesso só para o dono, sem herança e fora do alcance de processos de integridade
/// menor, como os isolados de um navegador.
struct OwnerOnly(PSECURITY_DESCRIPTOR);

impl OwnerOnly {
    fn new() -> Result<Self> {
        let mut descriptor = PSECURITY_DESCRIPTOR::default();
        // SAFETY: texto estático e saída válida; a memória é liberada no `Drop`.
        unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                w!("D:P(A;;GA;;;OW)S:(ML;;NWNRNX;;;ME)"),
                SDDL_REVISION_1,
                &mut descriptor,
                None,
            )?;
        }
        Ok(Self(descriptor))
    }

    /// Válido enquanto `self` existir.
    fn attributes(&self) -> SECURITY_ATTRIBUTES {
        SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: self.0.0,
            bInheritHandle: false.into(),
        }
    }
}

impl Drop for OwnerOnly {
    fn drop(&mut self) {
        // SAFETY: alocado pelo Windows, liberado uma vez.
        unsafe { LocalFree(Some(HLOCAL(self.0.0))) };
    }
}

/// O que não depende da placa de vídeo e por isso sobrevive a ela.
pub(crate) struct Channel {
    name: String,
    security: OwnerOnly,
    header: MEMORY_MAPPED_VIEW_ADDRESS,
    _memory: Owned<HANDLE>,
    frame: Owned<HANDLE>,
    epoch: u32,
}

// SAFETY: handles e memória do processo, sem dono de thread; o `Header` só tem atômicos.
unsafe impl Send for Channel {}

impl Channel {
    pub fn new() -> Result<Self> {
        let name = format!("Local\\DisgracordScreen-{:?}", GUID::new()?);
        let security = OwnerOnly::new()?;
        let attributes = security.attributes();
        // SAFETY: nomes e atributos vivem durante as chamadas; os handles passam a
        // `Owned`, e a vista é desfeita no `Drop`.
        unsafe {
            let memory = Owned::new(CreateFileMappingW(
                INVALID_HANDLE_VALUE,
                Some(&attributes),
                PAGE_READWRITE,
                0,
                size_of::<Header>() as u32,
                &HSTRING::from(surface::header_name(&name)),
            )?);
            created()?;
            let frame = Owned::new(CreateEventW(
                Some(&attributes),
                false,
                false,
                &HSTRING::from(surface::event_name(&name)),
            )?);
            created()?;
            let header = MapViewOfFile(*memory, FILE_MAP_ALL_ACCESS, 0, 0, size_of::<Header>());
            if header.Value.is_null() {
                return Err(windows::core::Error::from_thread()).context("memória compartilhada");
            }
            Ok(Self {
                name,
                security,
                header,
                _memory: memory,
                frame,
                epoch: 0,
            })
        }
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    fn header(&self) -> &Header {
        // SAFETY: vista do tamanho e alinhamento de `Header`, viva até o `Drop`; o
        // conteúdo inicial, zero, é válido, e os dois processos só usam os atômicos.
        unsafe { &*self.header.Value.cast::<Header>() }
    }
}

impl Drop for Channel {
    fn drop(&mut self) {
        // SAFETY: vista criada em `new`.
        let _ = unsafe { UnmapViewOfFile(self.header) };
    }
}

/// O nome é novo: se o objeto já existia, não é nosso.
fn created() -> Result<()> {
    // SAFETY: consulta simples, logo depois da criação.
    if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
        bail!("o nome da imagem compartilhada já existe");
    }
    Ok(())
}

struct Buffer {
    texture: ID3D11Texture2D,
    mutex: IDXGIKeyedMutex,
    /// Mantém o nome da textura; ela mesma vive enquanto alguém a usar.
    _shared: Owned<HANDLE>,
    view: Option<ID3D11VideoProcessorOutputView>,
}

/// As texturas em uma placa.
pub(crate) struct Surface {
    buffers: Vec<Buffer>,
    processor: Option<VideoProcessor>,
    epoch: u32,
    sequence: u32,
    last: usize,
}

impl Surface {
    pub fn new(gpu: &Gpu, channel: &mut Channel) -> Result<Self> {
        channel.epoch += 1;
        let buffers = (0..BUFFERS)
            .map(|index| Buffer::new(gpu, channel, index))
            .collect::<Result<_>>()
            .context("textura compartilhada com a interface")?;
        Ok(Self {
            buffers,
            processor: None,
            epoch: channel.epoch,
            sequence: 0,
            last: 0,
        })
    }

    /// Nunca espera a interface: sem textura livre, o quadro é descartado.
    pub fn present(&mut self, gpu: &Gpu, channel: &Channel, frame: &DecodedFrame) -> Result<()> {
        let input = gpu::texture_size(&frame.texture);
        if self.processor.as_ref().is_none_or(|p| p.input != input) {
            self.processor = Some(VideoProcessor::for_display(gpu, input, SIZE)?);
            for buffer in &mut self.buffers {
                buffer.view = None;
            }
        }
        let processor = self.processor.as_mut().expect("criado acima");
        let header = channel.header();
        for step in 1..BUFFERS {
            let index = (self.last + step) % BUFFERS;
            let buffer = &mut self.buffers[index];
            if !acquire(&buffer.mutex)? {
                continue;
            }
            // Sem o tamanho da interface, vai o da imagem.
            let area = header.wanted().unwrap_or(frame.visible);
            let area = (area.0.min(SIZE.0), area.1.min(SIZE.1));
            let fitted = letterbox::fit(frame.visible, area);
            let content = (fitted.width, fitted.height);
            let drawn = buffer.draw(gpu, processor, frame, content);
            header.set_content(index, content);
            // SAFETY: mutex adquirido acima. Soltar envia os comandos à placa.
            let released = unsafe { buffer.mutex.ReleaseSync(0) };
            drawn?;
            released?;
            self.last = index;
            self.sequence = self.sequence.wrapping_add(1);
            header.publish(Published {
                epoch: self.epoch,
                sequence: self.sequence,
                buffer: index,
            });
            // SAFETY: handle vivo.
            let _ = unsafe { SetEvent(*channel.frame) };
            break;
        }
        Ok(())
    }
}

impl Buffer {
    fn new(gpu: &Gpu, channel: &Channel, index: usize) -> Result<Self> {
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
            BindFlags: (D3D11_BIND_RENDER_TARGET | D3D11_BIND_SHADER_RESOURCE).0 as u32,
            MiscFlags: (D3D11_RESOURCE_MISC_SHARED_NTHANDLE | D3D11_RESOURCE_MISC_SHARED_KEYEDMUTEX)
                .0 as u32,
            ..Default::default()
        };
        let name = surface::texture_name(&channel.name, channel.epoch, index);
        let mut texture = None;
        // SAFETY: descrição, atributos e nome vivem durante as chamadas; o handle passa a
        // `Owned`.
        unsafe {
            gpu.device
                .CreateTexture2D(&desc, None, Some(&mut texture))?;
            let texture = texture.context("textura nula")?;
            let shared = texture.cast::<IDXGIResource1>()?.CreateSharedHandle(
                Some(&channel.security.attributes()),
                DXGI_SHARED_RESOURCE_READ.0 | DXGI_SHARED_RESOURCE_WRITE.0,
                &HSTRING::from(name),
            )?;
            Ok(Self {
                mutex: texture.cast()?,
                texture,
                _shared: Owned::new(shared),
                view: None,
            })
        }
    }

    fn draw(
        &mut self,
        gpu: &Gpu,
        processor: &mut VideoProcessor,
        frame: &DecodedFrame,
        content: (u32, u32),
    ) -> Result<()> {
        let view = match &self.view {
            Some(view) => view,
            None => self.view.insert(processor.output_view(gpu, &self.texture)?),
        };
        processor.output = content;
        processor.draw(gpu, &frame.texture, frame.slice, frame.visible, view)
    }
}

/// Tenta sem esperar. O `AcquireSync` do crate não serve: ele trata como sucesso o prazo
/// esgotado e o mutex abandonado, que são códigos positivos.
pub(crate) fn acquire(mutex: &IDXGIKeyedMutex) -> Result<bool> {
    // SAFETY: interface viva, e a chamada é a da própria tabela dela.
    let result = unsafe { (mutex.vtable().AcquireSync)(mutex.as_raw(), 0, 0) };
    if result == HRESULT(WAIT_TIMEOUT.0 as i32) {
        return Ok(false);
    }
    result.ok()?;
    if result != S_OK {
        // A interface morreu com ele: só texturas novas voltam a servir.
        bail!("a imagem compartilhada foi abandonada");
    }
    Ok(true)
}

#[cfg(test)]
pub(crate) mod tests {
    use std::time::Duration;

    use windows::Win32::Foundation::WAIT_OBJECT_0;
    use windows::Win32::System::Threading::WaitForSingleObject;

    use super::*;

    /// O papel da interface: outro dispositivo, que só conhece o nome.
    struct Reader {
        gpu: Gpu,
        staging: ID3D11Texture2D,
    }

    impl Reader {
        fn open(&self, channel: &Channel, epoch: u32, buffer: usize) -> Result<ID3D11Texture2D> {
            let name = HSTRING::from(surface::texture_name(channel.name(), epoch, buffer));
            // SAFETY: dispositivo vivo e nome válido durante a chamada.
            Ok(unsafe {
                self.gpu
                    .device
                    .cast::<ID3D11Device1>()?
                    .OpenSharedResourceByName(&name, DXGI_SHARED_RESOURCE_READ.0)?
            })
        }

        /// Pixels em BGRA, com o mutex já adquirido por quem chama.
        fn pixels(&self, texture: &ID3D11Texture2D, points: &[(usize, usize)]) -> Vec<[u8; 4]> {
            // SAFETY: as texturas têm o mesmo tamanho e formato, e os pontos ficam dentro
            // da área mapeada.
            unsafe {
                self.gpu.context.CopyResource(&self.staging, texture);
                let mut map = D3D11_MAPPED_SUBRESOURCE::default();
                self.gpu
                    .context
                    .Map(&self.staging, 0, D3D11_MAP_READ, 0, Some(&mut map))
                    .unwrap();
                let pixels = points
                    .iter()
                    .map(|(x, y)| {
                        let offset = y * map.RowPitch as usize + x * 4;
                        map.pData.cast::<u8>().add(offset).cast::<[u8; 4]>().read()
                    })
                    .collect();
                self.gpu.context.Unmap(&self.staging, 0);
                pixels
            }
        }
    }

    fn signaled(channel: &Channel) -> bool {
        // SAFETY: handle vivo.
        unsafe { WaitForSingleObject(*channel.frame, 0) == WAIT_OBJECT_0 }
    }

    /// `frame`: 1080p com faixa preta, branco, vermelho e faixa preta, da esquerda para a
    /// direita (ver `roundtrip`).
    pub fn reaches_another_device(
        writer: &Gpu,
        adapter: &gpu::Adapter,
        frame: &DecodedFrame,
    ) -> Result<()> {
        let gpu = Gpu::new(adapter)?;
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
            Usage: D3D11_USAGE_STAGING,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            ..Default::default()
        };
        let mut staging = None;
        // SAFETY: descrição e saída válidas durante a chamada.
        unsafe {
            gpu.device
                .CreateTexture2D(&desc, None, Some(&mut staging))?
        };
        let reader = Reader {
            gpu,
            staging: staging.context("textura nula")?,
        };

        let mut channel = Channel::new()?;
        assert!(channel.header().latest().is_none() && !signaled(&channel));
        for epoch in 1..=2 {
            let mut surface = Surface::new(writer, &mut channel)?;
            for (wanted, expected) in [
                ((1920, 1080), (1920, 1080)),
                ((960, 700), (960, 540)),
                ((640, 360), (640, 360)),
            ] {
                channel.header().want(wanted);
                surface.present(writer, &channel, frame)?;
                assert!(signaled(&channel) && !signaled(&channel));
                let latest = channel.header().latest().context("nada publicado")?;
                assert_eq!(latest.epoch, epoch);
                assert_eq!(channel.header().content(latest.buffer), Some(expected));

                let texture = reader.open(&channel, epoch, latest.buffer)?;
                let mutex: IDXGIKeyedMutex = texture.cast()?;
                // O escritor já soltou: a espera é só pela placa.
                assert!(acquire(&mutex)?);
                let (width, height) = (expected.0 as usize, expected.1 as usize);
                let points = [100, 600, 1300, 1850].map(|x| (x * width / 1920, height / 2));
                let check = || {
                    let pixels = reader.pixels(&texture, &points);
                    let colors = [[0, 0, 0], [255, 255, 255], [0, 0, 255], [0, 0, 0]];
                    for (pixel, color) in pixels.iter().zip(colors) {
                        let near = pixel.iter().zip(color).all(|(a, b)| a.abs_diff(b) <= 6);
                        assert!(near, "{}: {pixels:?} em {expected:?}", adapter.name);
                    }
                };
                check();
                // Segurando a imagem, a interface não atrasa quem escreve, que usa as outras.
                let start = std::time::Instant::now();
                for _ in 0..4 {
                    surface.present(writer, &channel, frame)?;
                    let next = channel.header().latest().context("nada publicado")?;
                    assert_ne!(next.buffer, latest.buffer);
                }
                assert!(start.elapsed() < Duration::from_secs(1));
                check();
                // SAFETY: mutex adquirido acima.
                unsafe { mutex.ReleaseSync(0)? };
                assert!(signaled(&channel));
                // Com todas livres, a última publicada também não é reescrita: a
                // interface pode estar indo buscá-la.
                for _ in 0..2 * BUFFERS {
                    let before = channel.header().latest().context("nada publicado")?;
                    surface.present(writer, &channel, frame)?;
                    let next = channel.header().latest().context("nada publicado")?;
                    assert_ne!(next.buffer, before.buffer);
                }
                assert!(signaled(&channel));
            }
            drop(surface);
            assert!(reader.open(&channel, epoch, 0).is_err(), "textura vazada");
        }
        Ok(())
    }
}
