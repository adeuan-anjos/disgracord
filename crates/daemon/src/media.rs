//! Imagens do chat e avatares: recompressão antes do envio e cache local do que é baixado.

use std::collections::HashSet;
use std::fs::File;
use std::io::{self, Cursor};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use disgracord_net::sfu_client::{DownloadedMedia, MAX_AVATAR_BYTES, MAX_MEDIA_BYTES};
use image::codecs::jpeg::JpegEncoder;
use image::imageops::FilterType;
use image::{DynamicImage, ImageDecoder, ImageFormat, ImageReader, Limits, Rgb, RgbImage};

/// Mesmo limite do Worker.
const MAX_DIMENSION: u32 = 8192;
/// Lado máximo do que é enviado.
const MAX_UPLOAD_SIDE: u32 = 2560;
/// Lado máximo de um avatar.
const AVATAR_SIDE: u32 = 512;
const JPEG_QUALITY: u8 = 90;
/// Só usadas se a imagem ainda passar do limite de bytes (ex.: ruído puro).
const FALLBACK_QUALITIES: [u8; 2] = [75, 50];
/// Um PNG 8192×8192 legítimo não passa disto.
const MAX_SOURCE_BYTES: u64 = 300 * 1024 * 1024;
const MAX_DECODE_ALLOC: u64 = 600 * 1024 * 1024;
const CACHE_LIMIT: u64 = 128 * 1024 * 1024;

#[derive(Debug, thiserror::Error)]
pub enum MediaError {
    #[error("formato não suportado; use PNG, JPEG ou WebP")]
    Unsupported,
    #[error("imagem de {0}×{1} passa do limite de 8192×8192")]
    TooManyPixels(u32, u32),
    #[error("arquivo de imagem grande demais")]
    FileTooLarge,
    #[error("não foi possível ler a imagem: {0}")]
    Invalid(image::ImageError),
    #[error("identificador de mídia inválido")]
    InvalidId,
    #[error("falha ao acessar o arquivo: {0}")]
    Io(#[from] io::Error),
}

impl From<image::ImageError> for MediaError {
    fn from(error: image::ImageError) -> Self {
        match error {
            image::ImageError::IoError(error) => Self::Io(error),
            image::ImageError::Unsupported(_) => Self::Unsupported,
            error => Self::Invalid(error),
        }
    }
}

/// JPEG pronto para o Worker, sem nenhum metadado.
#[derive(Debug)]
pub struct PreparedImage {
    pub jpeg: Vec<u8>,
    pub width: u32,
    pub height: u32,
}

pub const UPLOAD_MIME: &str = "image/jpeg";

pub fn prepare_file(path: &Path) -> Result<PreparedImage, MediaError> {
    prepare_bytes(&read_source(path)?)
}

/// Reduz se preciso e recomprime. Pesado: rode fora do runtime.
pub fn prepare_bytes(source: &[u8]) -> Result<PreparedImage, MediaError> {
    let mut rgb = flatten(decode(source)?);
    let (width, height) = rgb.dimensions();
    if width.max(height) > MAX_UPLOAD_SIDE {
        let scale = f64::from(MAX_UPLOAD_SIDE) / f64::from(width.max(height));
        let side = |value: u32| ((f64::from(value) * scale).round() as u32).max(1);
        rgb = image::imageops::resize(&rgb, side(width), side(height), FilterType::CatmullRom);
    }
    compress(&rgb, MAX_MEDIA_BYTES)
}

/// O quadrado central da imagem, reduzido se preciso. Também pesado.
pub fn prepare_avatar(path: &Path) -> Result<PreparedImage, MediaError> {
    avatar_from_bytes(&read_source(path)?)
}

fn avatar_from_bytes(source: &[u8]) -> Result<PreparedImage, MediaError> {
    let image = decode(source)?;
    let side = image.width().min(image.height());
    let (x, y) = ((image.width() - side) / 2, (image.height() - side) / 2);
    let square = image.crop_imm(x, y, side, side);
    // A original pode ter centenas de MB: sai antes da conversão.
    drop(image);
    let mut rgb = flatten(square);
    if side > AVATAR_SIDE {
        rgb = image::imageops::resize(&rgb, AVATAR_SIDE, AVATAR_SIDE, FilterType::CatmullRom);
    }
    compress(&rgb, MAX_AVATAR_BYTES)
}

fn read_source(path: &Path) -> Result<Vec<u8>, MediaError> {
    if std::fs::metadata(path)?.len() > MAX_SOURCE_BYTES {
        return Err(MediaError::FileTooLarge);
    }
    Ok(std::fs::read(path)?)
}

/// Decodifica com limites e já na orientação certa.
fn decode(source: &[u8]) -> Result<DynamicImage, MediaError> {
    let (format, ..) = probe(source)?;
    let mut reader = ImageReader::with_format(Cursor::new(source), format);
    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_DIMENSION);
    limits.max_image_height = Some(MAX_DIMENSION);
    limits.max_alloc = Some(MAX_DECODE_ALLOC);
    reader.limits(limits);
    let mut decoder = reader.into_decoder()?;
    // O EXIF é descartado, então a rotação que ele pede vira pixels.
    let orientation = decoder.orientation()?;
    let mut image = DynamicImage::from_decoder(decoder)?;
    image.apply_orientation(orientation);
    Ok(image)
}

fn compress(rgb: &RgbImage, limit: usize) -> Result<PreparedImage, MediaError> {
    let mut jpeg = encode_jpeg(rgb, JPEG_QUALITY)?;
    for quality in FALLBACK_QUALITIES {
        if jpeg.len() <= limit {
            break;
        }
        jpeg = encode_jpeg(rgb, quality)?;
    }
    if jpeg.len() > limit {
        return Err(MediaError::FileTooLarge);
    }
    Ok(PreparedImage {
        jpeg,
        width: rgb.width(),
        height: rgb.height(),
    })
}

fn encode_jpeg(image: &RgbImage, quality: u8) -> Result<Vec<u8>, MediaError> {
    let mut jpeg = Vec::new();
    JpegEncoder::new_with_quality(&mut jpeg, quality).encode_image(image)?;
    Ok(jpeg)
}

/// JPEG não tem transparência: compõe sobre branco.
fn flatten(image: DynamicImage) -> RgbImage {
    if !image.color().has_alpha() {
        return image.into_rgb8();
    }
    let rgba = image.into_rgba8();
    RgbImage::from_fn(rgba.width(), rgba.height(), |x, y| {
        let [r, g, b, a] = rgba.get_pixel(x, y).0;
        let over = |c: u8| ((u32::from(c) * u32::from(a) + 255 * (255 - u32::from(a))) / 255) as u8;
        Rgb([over(r), over(g), over(b)])
    })
}

/// Formato e dimensões lidos só do cabeçalho, sem decodificar pixels.
fn probe(data: &[u8]) -> Result<(ImageFormat, u32, u32), MediaError> {
    let reader = ImageReader::new(Cursor::new(data)).with_guessed_format()?;
    let format = reader
        .format()
        .filter(|f| matches!(f, ImageFormat::Png | ImageFormat::Jpeg | ImageFormat::WebP))
        .ok_or(MediaError::Unsupported)?;
    let (width, height) = reader.into_dimensions()?;
    if width.max(height) > MAX_DIMENSION {
        return Err(MediaError::TooManyPixels(width, height));
    }
    Ok((format, width, height))
}

fn is_media_id(id: &str) -> bool {
    (16..=32).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b))
}

/// Imagem disponível em disco.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CachedMedia {
    pub path: PathBuf,
    pub width: u32,
    pub height: u32,
}

/// Cache com teto de tamanho. A data de modificação marca o último uso.
#[derive(Clone, Debug)]
pub struct MediaCache {
    dir: PathBuf,
    limit: u64,
}

const EXTENSIONS: [(&str, ImageFormat); 3] = [
    ("jpg", ImageFormat::Jpeg),
    ("png", ImageFormat::Png),
    ("webp", ImageFormat::WebP),
];

impl MediaCache {
    pub fn new(dir: PathBuf) -> Self {
        Self {
            dir,
            limit: CACHE_LIMIT,
        }
    }

    /// Devolve a mídia se estiver no cache, e a marca como usada agora.
    pub fn get(&self, media_id: &str) -> Result<Option<CachedMedia>, MediaError> {
        // Também impede que o id escape da pasta.
        if !is_media_id(media_id) {
            return Err(MediaError::InvalidId);
        }
        for (extension, _) in EXTENSIONS {
            let path = self.dir.join(format!("{media_id}.{extension}"));
            let Ok(data) = std::fs::read(&path) else {
                continue;
            };
            let Ok((_, width, height)) = probe(&data) else {
                let _ = std::fs::remove_file(&path);
                continue;
            };
            let touched = File::options()
                .write(true)
                .open(&path)
                .and_then(|f| f.set_modified(SystemTime::now()));
            if let Err(error) = touched {
                tracing::debug!(%error, "não foi possível marcar o uso da mídia");
            }
            return Ok(Some(CachedMedia {
                path,
                width,
                height,
            }));
        }
        Ok(None)
    }

    /// Valida o que veio da rede antes de gravar.
    pub fn insert(
        &self,
        media_id: &str,
        media: &DownloadedMedia,
    ) -> Result<CachedMedia, MediaError> {
        if !is_media_id(media_id) {
            return Err(MediaError::InvalidId);
        }
        // O conteúdo decide o formato; o `Content-Type` não é confiável.
        let (format, width, height) = probe(&media.bytes)?;
        let extension = EXTENSIONS
            .iter()
            .find(|(_, f)| *f == format)
            .map(|(e, _)| *e)
            .ok_or(MediaError::Unsupported)?;
        std::fs::create_dir_all(&self.dir)?;
        let path = self.dir.join(format!("{media_id}.{extension}"));
        crate::storage::write_atomic(&path, &media.bytes)?;
        self.evict(&path);
        Ok(CachedMedia {
            path,
            width,
            height,
        })
    }

    /// Remove os menos usados até caber no limite, preservando `keep`.
    fn evict(&self, keep: &Path) {
        let Ok(entries) = std::fs::read_dir(&self.dir) else {
            return;
        };
        let mut files: Vec<_> = entries
            .flatten()
            .filter_map(|entry| {
                let meta = entry.metadata().ok().filter(|m| m.is_file())?;
                Some((meta.modified().ok()?, meta.len(), entry.path()))
            })
            .collect();
        files.sort();
        let mut total: u64 = files.iter().map(|(_, len, _)| len).sum();
        for (_, len, path) in files {
            if total <= self.limit {
                return;
            }
            // Um arquivo aberto pela interface fica para a próxima vez.
            if path != keep && std::fs::remove_file(&path).is_ok() {
                total -= len;
            }
        }
    }
}

/// Downloads em andamento, para não baixar a mesma mídia duas vezes.
pub type InFlight = HashSet<String>;

#[cfg(test)]
mod tests {
    use super::*;
    use image::{ImageBuffer, Rgba};
    use std::time::Duration;

    const ID: &str = "abcdefghijklmnopqrstuvwx";

    fn png(image: impl Into<DynamicImage>) -> Vec<u8> {
        let mut out = Cursor::new(Vec::new());
        image.into().write_to(&mut out, ImageFormat::Png).unwrap();
        out.into_inner()
    }

    /// Textura com gradientes e ruído, parecida com uma captura de jogo.
    fn screenshot(width: u32, height: u32) -> RgbImage {
        let mut noise = 1u32;
        ImageBuffer::from_fn(width, height, |x, y| {
            noise = noise.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let n = (noise >> 28) as u8;
            Rgb([(x / 16) as u8 ^ n, (y / 9) as u8 ^ n, ((x + y) / 24) as u8])
        })
    }

    /// Marcadores APPn/COM presentes no JPEG.
    fn metadata_markers(jpeg: &[u8]) -> Vec<u8> {
        let (mut pos, mut found) = (2, Vec::new());
        while jpeg[pos + 1] != 0xDA {
            let marker = jpeg[pos + 1];
            if (0xE1..=0xEF).contains(&marker) || marker == 0xFE {
                found.push(marker);
            }
            pos += 2 + usize::from(u16::from_be_bytes([jpeg[pos + 2], jpeg[pos + 3]]));
        }
        found
    }

    #[test]
    fn a_4k_screenshot_fits_and_keeps_its_proportion() {
        let prepared = prepare_bytes(&png(screenshot(3840, 2160))).unwrap();
        assert_eq!((prepared.width, prepared.height), (2560, 1440));
        assert!(prepared.jpeg.len() < MAX_MEDIA_BYTES);
        let (format, width, height) = probe(&prepared.jpeg).unwrap();
        assert_eq!((format, width, height), (ImageFormat::Jpeg, 2560, 1440));
        assert!(metadata_markers(&prepared.jpeg).is_empty());
    }

    #[test]
    fn small_images_keep_their_exact_size() {
        let prepared = prepare_bytes(&png(screenshot(1921, 333))).unwrap();
        assert_eq!((prepared.width, prepared.height), (1921, 333));
    }

    /// A imagem com EXIF que pede para girar 90°.
    fn rotated_jpeg(image: &RgbImage) -> Vec<u8> {
        let plain = encode_jpeg(image, 90).unwrap();
        // APP1 com Orientation = 6 (girar 90°) e um texto que faria as vezes do GPS.
        let mut exif =
            b"Exif\0\0MM\0\x2A\0\0\0\x08\0\x01\x01\x12\0\x03\0\0\0\x01\0\x06\0\0\0\0\0\0".to_vec();
        exif.extend_from_slice(b"GPS-SECRETO");
        let mut source = plain[..2].to_vec();
        source.extend_from_slice(&[0xFF, 0xE1]);
        source.extend_from_slice(&((exif.len() + 2) as u16).to_be_bytes());
        source.extend_from_slice(&exif);
        source.extend_from_slice(&plain[2..]);
        source
    }

    #[test]
    fn avatars_are_the_upright_center_square() {
        // Deitada: vermelho, verde, azul. Em pé, o verde continua no meio.
        let image = RgbImage::from_fn(2100, 700, |x, _| {
            let mut color = [0; 3];
            color[(x / 700) as usize] = 255;
            Rgb(color)
        });
        let avatar = avatar_from_bytes(&rotated_jpeg(&image)).unwrap();
        assert_eq!((avatar.width, avatar.height), (512, 512));
        assert!(avatar.jpeg.len() <= MAX_AVATAR_BYTES);
        let decoded = image::load_from_memory(&avatar.jpeg).unwrap().into_rgb8();
        for (x, y) in [(20, 20), (256, 256), (490, 490)] {
            let [r, g, b] = decoded.get_pixel(x, y).0;
            assert!(g > 200 && r < 60 && b < 60, "({x}, {y}): {r} {g} {b}");
        }
        // Fotos pequenas não são ampliadas.
        let small = avatar_from_bytes(&rotated_jpeg(&screenshot(64, 32))).unwrap();
        assert_eq!((small.width, small.height), (32, 32));
    }

    #[test]
    fn exif_is_removed_but_its_rotation_is_applied() {
        let prepared = prepare_bytes(&rotated_jpeg(&screenshot(64, 32))).unwrap();
        assert_eq!((prepared.width, prepared.height), (32, 64));
        assert!(metadata_markers(&prepared.jpeg).is_empty());
        assert!(!prepared.jpeg.windows(11).any(|w| w == b"GPS-SECRETO"));
    }

    #[test]
    fn transparency_becomes_white() {
        let image = ImageBuffer::from_pixel(16, 16, Rgba([0u8, 0, 0, 0]));
        let prepared = prepare_bytes(&png(image)).unwrap();
        let decoded = image::load_from_memory(&prepared.jpeg).unwrap().into_rgb8();
        assert!(decoded.get_pixel(8, 8).0.iter().all(|c| *c > 250));
    }

    #[test]
    fn oversized_dimensions_are_rejected_from_the_header() {
        // Só o cabeçalho é adulterado: nenhum pixel precisa existir.
        let mut bomb = png(RgbImage::new(1, 1));
        bomb[16..20].copy_from_slice(&8193u32.to_be_bytes());
        let crc = crc32(&bomb[12..29]);
        bomb[29..33].copy_from_slice(&crc.to_be_bytes());
        assert!(matches!(
            prepare_bytes(&bomb),
            Err(MediaError::TooManyPixels(8193, 1))
        ));
        let dir = tempfile::tempdir().unwrap();
        let cache = MediaCache::new(dir.path().join("media-cache"));
        let media = DownloadedMedia {
            bytes: bomb,
            mime: "image/png".into(),
        };
        assert!(matches!(
            cache.insert(ID, &media),
            Err(MediaError::TooManyPixels(..))
        ));
        assert!(cache.get(ID).unwrap().is_none());
    }

    fn crc32(data: &[u8]) -> u32 {
        !data.iter().fold(!0u32, |mut crc, byte| {
            crc ^= u32::from(*byte);
            for _ in 0..8 {
                crc = (crc >> 1) ^ (0xEDB8_8320 * (crc & 1));
            }
            crc
        })
    }

    #[test]
    fn unsupported_content_and_ids_are_rejected() {
        assert!(matches!(
            prepare_bytes(b"GIF89a\x01\0\x01\0\0\0\0;"),
            Err(MediaError::Unsupported)
        ));
        assert!(prepare_bytes(b"").is_err());
        let cache = MediaCache::new("inexistente".into());
        for id in ["", "curto", "../../../../windows/x", "aaaaaaaaaaaaaaaa.a"] {
            assert!(matches!(cache.get(id), Err(MediaError::InvalidId)), "{id}");
        }
    }

    #[test]
    fn cache_evicts_the_least_recently_used() {
        let dir = tempfile::tempdir().unwrap();
        let media = DownloadedMedia {
            bytes: png(screenshot(64, 64)),
            mime: "image/png".into(),
        };
        let size = media.bytes.len() as u64;
        let cache = MediaCache {
            dir: dir.path().join("media-cache"),
            limit: size * 2,
        };
        let ids = ["a", "b", "c"].map(|c| c.repeat(20));
        for (age, id) in [(30, &ids[0]), (20, &ids[1])] {
            let path = cache.insert(id, &media).unwrap().path;
            let file = File::options().write(true).open(path).unwrap();
            file.set_modified(SystemTime::now() - Duration::from_secs(age))
                .unwrap();
        }
        // Usar `a` a torna mais recente que `b`.
        assert_eq!(cache.get(&ids[0]).unwrap().unwrap().width, 64);
        cache.insert(&ids[2], &media).unwrap();
        assert!(cache.get(&ids[0]).unwrap().is_some());
        assert!(cache.get(&ids[1]).unwrap().is_none());
        assert!(cache.get(&ids[2]).unwrap().is_some());
    }
}
