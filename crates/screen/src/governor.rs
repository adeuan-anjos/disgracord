//! Regulador de taxa: contém o encoder quando ele passa da taxa pedida.

use std::time::{Duration, Instant};

const WINDOW: Duration = Duration::from_millis(500);
/// Acima disto a taxa saiu do controle. Um quadro-chave sozinho soma uns 16% na janela.
const EXCESS: f64 = 1.25;
/// Já corrigindo, a tolerância é menor, para convergir ao alvo.
const EXCESS_CORRECTING: f64 = 1.08;
const SLACK: f64 = 0.92;
/// Abaixo deste QP o piso não muda nada na prática: a taxa já o mantém acima.
const FIRST_FLOOR: u32 = 28;
const MAX_FLOOR: u32 = 51;

/// O CBR da AMD perde a conta quando há quadros repetidos entre os novos (jogo a 20 ou 30
/// fps, vídeo a 24): cada repetição quase vazia o convence de que sobra taxa, e a média
/// chega ao dobro da pedida, seja qual for o alvo ou o modo. O QP mínimo ele respeita,
/// então é por ali que o excesso é contido. Com um encoder que cumpre a taxa, nada acontece.
#[derive(Debug)]
pub(crate) struct Governor {
    floor: u32,
    start: Instant,
    bytes: usize,
    /// A primeira janela traz o quadro-chave inicial e não vale como medida.
    warm: bool,
}

impl Governor {
    pub fn new(now: Instant) -> Self {
        Self {
            floor: 0,
            start: now,
            bytes: 0,
            warm: false,
        }
    }

    pub fn add(&mut self, bytes: usize) {
        self.bytes += bytes;
    }

    /// Fecha a janela, se já passou, e devolve o novo QP mínimo (0 = livre) quando ele muda.
    pub fn update(&mut self, now: Instant, bitrate: u32) -> Option<u32> {
        let elapsed = now.duration_since(self.start);
        if elapsed < WINDOW {
            return None;
        }
        let ratio = self.bytes as f64 * 8.0 / elapsed.as_secs_f64() / f64::from(bitrate);
        self.start = now;
        self.bytes = 0;
        if !std::mem::replace(&mut self.warm, true) {
            return None;
        }
        let before = self.floor;
        let limit = if before > 0 {
            EXCESS_CORRECTING
        } else {
            EXCESS
        };
        if ratio > limit {
            // Cada 6 pontos de QP dividem a taxa por dois, aproximadamente.
            let step = (6.0 * ratio.log2()).ceil() as u32;
            self.floor = (before.max(FIRST_FLOOR) + step).min(MAX_FLOOR);
        } else if ratio < SLACK && before > 0 {
            self.floor = if before > FIRST_FLOOR { before - 1 } else { 0 };
        }
        (self.floor != before).then_some(self.floor)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BITRATE: u32 = 8_000_000;

    /// Alimenta o regulador com `model(piso)`, a taxa relativa que o encoder produz.
    fn run(windows: u32, model: impl Fn(u32) -> f64) -> (u32, f64) {
        let start = Instant::now();
        let mut governor = Governor::new(start);
        let mut ratio = 0.0;
        for i in 1..=windows {
            ratio = model(governor.floor);
            let bits = f64::from(BITRATE) * ratio * WINDOW.as_secs_f64();
            governor.add((bits / 8.0) as usize);
            governor.update(start + WINDOW * i, BITRATE);
        }
        (governor.floor, ratio)
    }

    #[test]
    fn contains_a_runaway_encoder_and_ignores_a_good_one() {
        assert_eq!(run(20, |_| 1.0).0, 0);
        assert_eq!(run(20, |_| 1.16).0, 0, "quadro-chave não é excesso");
        assert_eq!(run(20, |_| 0.1).0, 0, "tela parada");
        // Encoder que ignora a taxa: o dobro com QP 30, metade a cada 6 pontos.
        let runaway = |floor: u32| 2.0 * 2f64.powf(-(floor.max(30) as f64 - 30.0) / 6.0);
        let (floor, ratio) = run(8, runaway);
        assert!((0.85..1.1).contains(&ratio), "piso {floor}, taxa {ratio}");
    }
}
