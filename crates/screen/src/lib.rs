//! Motor de compartilhamento de tela para Windows: captura, H.264 por hardware e exibição.
//!
//! Não conhece a rede. Quem transmite usa [`ScreenShare`], que entrega [`VideoFrame`]s num
//! canal; quem assiste alimenta um [`Viewer`] e trata os [`ViewerNotice`]s.

mod bitstream;
mod cadence;
mod capture;
mod decoder;
mod encoder;
mod governor;
mod gpu;
mod letterbox;
mod platform;
mod share;
mod sources;
mod stats;
mod surface;
mod synthetic;
mod tonemap;
mod viewer;
mod window;

#[cfg(test)]
mod roundtrip;

pub mod bench;

use std::time::Instant;

pub use bitstream::is_keyframe;
pub use gpu::{Adapter, adapters};
pub use platform::disable_power_throttling;
pub use share::{ScreenShare, ShareConfig, ShareEnd};
pub use sources::{Source, SourceId, SourceKind, list_sources};
pub use stats::{ShareStats, ViewerStats};
pub use synthetic::{SyntheticOptions, run as run_synthetic};
pub use viewer::{Viewer, ViewerConfig, ViewerNotice};

pub const WIDTH: u32 = 1920;
pub const HEIGHT: u32 = 1080;
pub const FPS: u32 = 60;
pub const DEFAULT_BITRATE: u32 = 8_000_000;

/// Uma unidade de acesso H.264 em Annex B. Quadros-chave trazem SPS e PPS.
#[derive(Debug, Clone)]
pub struct VideoFrame {
    pub data: Vec<u8>,
    /// Horário na grade de 60 fps: intervalos regulares, próprios para o relógio RTP.
    pub captured_at: Instant,
    pub keyframe: bool,
}

/// Coordenadas da área de trabalho em pixels reais. Sem isso, com escala acima de 100% o
/// Windows informaria tamanhos menores e a miniatura sairia cortada.
pub fn enable_dpi_awareness() {
    use windows::Win32::UI::HiDpi::{
        DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
    };
    // SAFETY: constante do sistema; falha se já foi definido, o que não importa.
    let _ = unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
}
