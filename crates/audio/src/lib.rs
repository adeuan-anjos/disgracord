//! Engine de áudio do Disgraçord (somente Windows).
//!
//! - [`platform`]: EcoQoS, MMCSS, eventos Win32 e medição de recursos.
//! - [`wasapi_io`]: captura e saída WASAPI com reconexão automática.
//! - [`capture`]: ganho, supressão de ruído, gate de voz e Opus.
//! - [`codec`]: configuração do Opus.
//! - [`jitter`]: jitter buffer por participante com compensação de clock.
//! - [`mixer`] e [`chimes`]: mixagem final e sons sintetizados.
//! - [`controls`]: estado de mute/deafen/push-to-talk.
//! - [`hotkeys`]: atalhos globais via Raw Input ou `RegisterHotKey`.
//! - [`sim`]: simulação determinística de rede usada em testes e no laboratório.

pub mod capture;
pub mod chimes;
pub mod codec;
pub mod controls;
pub mod dsp;
pub mod hotkeys;
pub mod jitter;
pub mod mixer;
pub mod platform;
pub mod sim;
pub mod wasapi_io;

pub const SAMPLE_RATE: u32 = 48_000;
/// Bloco de 10 ms: unidade de captura e da supressão de ruído.
pub const BLOCK_SAMPLES: usize = 480;
/// Frame Opus de 20 ms.
pub const FRAME_SAMPLES: usize = 960;
