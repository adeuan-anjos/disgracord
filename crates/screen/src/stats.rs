//! Medições do caminho de vídeo.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use serde::Serialize;

/// Estatísticas do último segundo (contadores são acumulados desde o início).
#[derive(Debug, Clone, Default, Serialize)]
pub struct ShareStats {
    pub adapter: String,
    pub encoder: String,
    /// Tamanho atual da fonte, antes de encaixar em 1080p.
    pub source_width: u32,
    pub source_height: u32,
    pub fps: f64,
    pub kbps: f64,
    pub encode_ms_p50: f64,
    pub encode_ms_p99: f64,
    pub frames: u64,
    /// Quadros repetidos porque a fonte não mudou.
    pub repeated: u64,
    /// Prazos perdidos (processo atrasado ou encoder ocupado).
    pub skipped: u64,
    /// Quadros codificados descartados porque quem consome o canal não acompanhou.
    pub dropped: u64,
    pub keyframes: u64,
    /// Vezes em que captura e encoder foram recriados (GPU reiniciada, HDR alterado).
    pub rebuilds: u64,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct ViewerStats {
    pub fps: f64,
    pub decode_ms_p50: f64,
    pub decode_ms_p99: f64,
    pub decoded: u64,
    pub presented: u64,
    pub discarded: u64,
    pub keyframe_requests: u64,
}

/// Amostras com horário, limitadas ao último segundo.
#[derive(Debug, Default)]
pub(crate) struct Window(VecDeque<(Instant, f64)>);

impl Window {
    pub fn push(&mut self, now: Instant, value: f64) {
        self.0.push_back((now, value));
        self.trim(now);
    }

    fn trim(&mut self, now: Instant) {
        while let Some(&(at, _)) = self.0.front()
            && now.duration_since(at) > Duration::from_secs(1)
        {
            self.0.pop_front();
        }
    }

    pub fn count(&mut self, now: Instant) -> usize {
        self.trim(now);
        self.0.len()
    }

    pub fn sum(&mut self, now: Instant) -> f64 {
        self.trim(now);
        self.0.iter().map(|&(_, v)| v).sum()
    }

    pub fn percentile(&mut self, now: Instant, p: f64) -> f64 {
        self.trim(now);
        percentile(&mut self.0.iter().map(|&(_, v)| v).collect::<Vec<_>>(), p)
    }
}

/// Percentil pelo posto mais próximo; zero sem amostras.
pub fn percentile(values: &mut [f64], p: f64) -> f64 {
    if values.is_empty() {
        return 0.0;
    }
    values.sort_by(f64::total_cmp);
    values[((values.len() - 1) as f64 * p / 100.0).round() as usize]
}

/// "1% low": média dos 1% maiores intervalos, convertida em quadros por segundo.
pub fn one_percent_low_fps(intervals_ms: &mut [f64]) -> f64 {
    if intervals_ms.is_empty() {
        return 0.0;
    }
    intervals_ms.sort_by(|a, b| b.total_cmp(a));
    let count = (intervals_ms.len() / 100).max(1);
    let mean = intervals_ms[..count].iter().sum::<f64>() / count as f64;
    1000.0 / mean
}
