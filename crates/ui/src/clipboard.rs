//! Imagens da área de transferência do Windows (Ctrl+V de um print) e a
//! preparação de anexos.

use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use disgracord_protocol::ipc::MAX_INLINE_PNG;
use image::codecs::bmp::BmpDecoder;
use image::codecs::png::{CompressionType, FilterType, PngEncoder};
use image::{DynamicImage, ImageDecoder, ImageFormat, ImageReader, Limits, RgbaImage};
use windows::Win32::Foundation::HGLOBAL;
use windows::Win32::System::DataExchange::{
    CloseClipboard, GetClipboardData, IsClipboardFormatAvailable, OpenClipboard,
    RegisterClipboardFormatW,
};
use windows::Win32::System::Memory::{GlobalLock, GlobalSize, GlobalUnlock};
use windows::core::w;

const CF_DIB: u32 = 8;
const CF_UNICODETEXT: u32 = 13;
/// Maior lado da miniatura no compositor, em pixels físicos.
const THUMBNAIL: u32 = 192;
const MAX_SIDE: u32 = 16_384;
pub const EXTENSIONS: [&str; 4] = ["png", "jpg", "jpeg", "webp"];

/// Bytes copiados da área de transferência, ainda sem conferir.
pub enum Pasted {
    Png(Vec<u8>),
    Dib(Vec<u8>),
}

/// Lê a imagem copiada. Com texto junto (planilhas, por exemplo), devolve
/// `None` e o texto é colado.
pub fn read_image() -> Option<Pasted> {
    // SAFETY: chamadas sem ponteiros próprios; a área de transferência é
    // fechada em todos os caminhos depois de aberta.
    unsafe {
        if IsClipboardFormatAvailable(CF_UNICODETEXT).is_ok() {
            return None;
        }
        let png = RegisterClipboardFormatW(w!("PNG"));
        let has_png = png != 0 && IsClipboardFormatAvailable(png).is_ok();
        if !has_png && IsClipboardFormatAvailable(CF_DIB).is_err() {
            return None;
        }
        // Outro programa pode estar com ela aberta por um instante.
        (0..5).find(|_| {
            let opened = OpenClipboard(None).is_ok();
            if !opened {
                std::thread::sleep(Duration::from_millis(10));
            }
            opened
        })?;
        let image = has_png
            .then(|| copy_format(png).map(Pasted::Png))
            .flatten()
            .or_else(|| copy_format(CF_DIB).map(Pasted::Dib));
        let _ = CloseClipboard();
        image
    }
}

/// # Safety
/// A área de transferência deve estar aberta por esta thread.
unsafe fn copy_format(format: u32) -> Option<Vec<u8>> {
    // SAFETY: o bloco pertence à área de transferência e fica travado durante a
    // cópia; `GlobalSize` dá o tamanho dele.
    unsafe {
        let memory = HGLOBAL(GetClipboardData(format).ok()?.0);
        let data = GlobalLock(memory).cast::<u8>();
        if data.is_null() {
            return None;
        }
        let bytes = std::slice::from_raw_parts(data, GlobalSize(memory)).to_vec();
        let _ = GlobalUnlock(memory);
        Some(bytes)
    }
}

#[derive(Debug, thiserror::Error)]
pub enum AttachError {
    #[error("use uma imagem PNG, JPEG ou WebP")]
    Unsupported,
    #[error("não foi possível ler a imagem: {0}")]
    Image(#[from] image::ImageError),
    #[error("não foi possível ler o arquivo: {0}")]
    Io(#[from] std::io::Error),
}

/// De onde o daemon vai ler a imagem ao enviar.
#[derive(Clone, Debug)]
pub enum Payload {
    Path(PathBuf),
    Png(Vec<u8>),
}

/// Imagem pronta para enviar, com a miniatura já decodificada.
pub struct Prepared {
    pub payload: Payload,
    pub name: String,
    pub width: u32,
    pub height: u32,
    pub thumbnail: RgbaImage,
}

impl Prepared {
    fn new(payload: Payload, name: String, image: &DynamicImage) -> Self {
        Self {
            payload,
            name,
            width: image.width(),
            height: image.height(),
            thumbnail: image.thumbnail(THUMBNAIL, THUMBNAIL).into_rgba8(),
        }
    }
}

fn limits() -> Limits {
    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_SIDE);
    limits.max_image_height = Some(MAX_SIDE);
    limits
}

/// Confere e prepara o que foi colado. Demora: chame fora da thread da
/// interface.
pub fn prepare_pasted(pasted: Pasted) -> Result<Prepared, AttachError> {
    let (png, image) = match pasted {
        Pasted::Png(bytes) => {
            let mut reader = ImageReader::with_format(Cursor::new(&bytes), ImageFormat::Png);
            reader.limits(limits());
            let image = reader.decode()?;
            (bytes, image)
        }
        Pasted::Dib(bytes) => {
            let image = decode_dib(&bytes)?;
            (encode_png(&image)?, image)
        }
    };
    // Um frame do IPC não comporta prints muito grandes.
    let payload = if png.len() > MAX_INLINE_PNG {
        Payload::Path(write_temporary(&png)?)
    } else {
        Payload::Png(png)
    };
    Ok(Prepared::new(payload, "Imagem colada".into(), &image))
}

/// Confere e prepara um arquivo escolhido. Demora, como [`prepare_pasted`].
pub fn prepare_file(path: &Path) -> Result<Prepared, AttachError> {
    let mut reader = ImageReader::open(path)?.with_guessed_format()?;
    if !matches!(
        reader.format(),
        Some(ImageFormat::Png | ImageFormat::Jpeg | ImageFormat::WebP)
    ) {
        return Err(AttachError::Unsupported);
    }
    reader.limits(limits());
    let mut decoder = reader.into_decoder()?;
    let orientation = decoder.orientation()?;
    let mut image = DynamicImage::from_decoder(decoder)?;
    image.apply_orientation(orientation);
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let payload = Payload::Path(path.to_owned());
    Ok(Prepared::new(payload, name.into_owned(), &image))
}

/// `CF_DIB`: um BMP sem o cabeçalho de arquivo. O canal alfa é descartado,
/// porque muitos programas o deixam zerado e a imagem sairia invisível.
fn decode_dib(bytes: &[u8]) -> Result<DynamicImage, image::ImageError> {
    let mut decoder = BmpDecoder::new_without_file_header(Cursor::new(bytes))?;
    decoder.set_limits(limits())?;
    Ok(DynamicImage::from_decoder(decoder)?.into_rgb8().into())
}

fn encode_png(image: &DynamicImage) -> Result<Vec<u8>, image::ImageError> {
    let mut png = Vec::new();
    let encoder =
        PngEncoder::new_with_quality(&mut png, CompressionType::Fast, FilterType::Adaptive);
    image.write_with_encoder(encoder)?;
    Ok(png)
}

fn temporary_dir() -> PathBuf {
    std::env::temp_dir().join("disgracord-colagens")
}

fn write_temporary(png: &[u8]) -> std::io::Result<PathBuf> {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let dir = temporary_dir();
    std::fs::create_dir_all(&dir)?;
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    let path = dir.join(format!("{}-{n}.png", std::process::id()));
    std::fs::write(&path, png)?;
    Ok(path)
}

/// Apaga colagens antigas. As recentes podem ainda estar sendo enviadas.
pub fn clean_temporary() {
    let Ok(entries) = std::fs::read_dir(temporary_dir()) else {
        return;
    };
    for entry in entries.flatten() {
        let old = entry
            .metadata()
            .and_then(|meta| meta.modified())
            .is_ok_and(|at| at.elapsed().is_ok_and(|age| age.as_secs() > 3600));
        if old {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// DIB de 2×2, de baixo para cima: azul e branco; vermelho e verde no alto.
    fn dib(bits: u16, compression: u32) -> Vec<u8> {
        let mut dib = Vec::new();
        dib.extend(40u32.to_le_bytes());
        dib.extend(2i32.to_le_bytes());
        dib.extend(2i32.to_le_bytes());
        dib.extend(1u16.to_le_bytes());
        dib.extend(bits.to_le_bytes());
        dib.extend(compression.to_le_bytes());
        dib.extend([0; 20]);
        if compression == 3 {
            for mask in [0x00FF_0000u32, 0x0000_FF00, 0x0000_00FF] {
                dib.extend(mask.to_le_bytes());
            }
        }
        let rows: [[[u8; 3]; 2]; 2] = [[[255, 0, 0], [255, 255, 255]], [[0, 0, 255], [0, 255, 0]]];
        for row in rows {
            for bgr in row {
                dib.extend(bgr);
                if bits == 32 {
                    dib.push(0); // alfa zerado, como na captura de tela
                }
            }
            if bits == 24 {
                dib.extend([0; 2]); // linhas múltiplas de 4 bytes
            }
        }
        dib
    }

    #[test]
    fn dib_becomes_an_opaque_png() {
        for (bits, compression) in [(24, 0), (32, 0), (32, 3)] {
            let prepared = prepare_pasted(Pasted::Dib(dib(bits, compression))).unwrap();
            let Payload::Png(png) = prepared.payload else {
                panic!("cabe no IPC")
            };
            let image = image::load_from_memory_with_format(&png, ImageFormat::Png)
                .unwrap()
                .into_rgba8();
            assert_eq!(image.dimensions(), (2, 2));
            let pixels: Vec<_> = image.pixels().map(|p| p.0).collect();
            assert_eq!(
                pixels,
                [
                    [255, 0, 0, 255],
                    [0, 255, 0, 255],
                    [0, 0, 255, 255],
                    [255, 255, 255, 255]
                ],
                "{bits} bits, compressão {compression}"
            );
        }
    }

    #[test]
    fn broken_clipboard_data_is_an_error() {
        assert!(prepare_pasted(Pasted::Dib(Vec::new())).is_err());
        assert!(prepare_pasted(Pasted::Dib(dib(32, 0)[..44].to_vec())).is_err());
        assert!(prepare_pasted(Pasted::Png(b"nada".to_vec())).is_err());
        let mut huge = dib(24, 0);
        huge[4..8].copy_from_slice(&1_000_000i32.to_le_bytes());
        assert!(prepare_pasted(Pasted::Dib(huge)).is_err());
    }

    #[test]
    fn large_pastes_go_through_a_file() {
        // Ruído não comprime.
        let mut seed = 1u32;
        let image = image::RgbImage::from_fn(1100, 1000, |_, _| {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            let [r, g, b, _] = seed.to_le_bytes();
            image::Rgb([r, g, b])
        });
        let png = encode_png(&image.into()).unwrap();
        assert!(png.len() > MAX_INLINE_PNG);
        let prepared = prepare_pasted(Pasted::Png(png)).unwrap();
        let Payload::Path(path) = prepared.payload else {
            panic!("deveria ir por arquivo")
        };
        let from_file = prepare_file(&path).unwrap();
        std::fs::remove_file(&path).unwrap();
        assert_eq!((from_file.width, from_file.height), (1100, 1000));
        assert!(from_file.thumbnail.width() <= THUMBNAIL);
    }
}
