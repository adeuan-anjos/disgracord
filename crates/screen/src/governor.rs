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
    /// Janelas seguidas com excesso.
    streak: u32,
}

impl Governor {
    pub fn new(now: Instant) -> Self {
        Self {
            floor: 0,
            start: now,
            bytes: 0,
            warm: false,
            streak: 0,
        }
    }

    pub fn add(&mut self, bytes: usize) {
        self.bytes += bytes;
    }

    /// O alvo mudou: recomeça a medida, que misturaria as duas taxas, e leva o piso junto.
    /// Devolve o novo QP mínimo quando ele muda.
    pub fn retarget(&mut self, now: Instant, from: u32, to: u32) -> Option<u32> {
        self.start = now;
        self.bytes = 0;
        let before = self.floor;
        if before > 0 {
            let shift = (6.0 * (f64::from(to) / f64::from(from)).log2()).round() as i32;
            self.floor = if shift >= 0 {
                lower(before, shift as u32)
            } else {
                (before + shift.unsigned_abs()).min(MAX_FLOOR)
            };
        }
        (self.floor != before).then_some(self.floor)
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
            // Se persiste, o piso ainda está abaixo do QP em uso: sobe cada vez mais rápido.
            self.streak += 1;
            let step = (6.0 * ratio.log2()).ceil() as u32 * self.streak;
            self.floor = (before.max(FIRST_FLOOR) + step).min(MAX_FLOOR);
            return (self.floor != before).then_some(self.floor);
        }
        self.streak = 0;
        if ratio < SLACK && before > 0 {
            // Um ponto por vez perto do alvo; de uma vez quando a cena parou, para a
            // imagem parada não ficar borrada por um piso que já não serve.
            let step = (-3.0 * ratio.max(0.01).log2()).floor().max(1.0) as u32;
            self.floor = lower(before, step);
        }
        (self.floor != before).then_some(self.floor)
    }
}

/// Desce o piso; abaixo de `FIRST_FLOOR` ele deixa de existir.
fn lower(floor: u32, step: u32) -> u32 {
    let floor = floor.saturating_sub(step);
    if floor < FIRST_FLOOR { 0 } else { floor }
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

    #[test]
    fn target_changes_do_not_leak_into_the_next_measure() {
        let start = Instant::now();
        let at = |windows: u32| start + WINDOW * windows;
        let mut governor = Governor::new(start);
        governor.update(at(1), BITRATE);
        // Meia janela à taxa antiga não pode parecer excesso na nova.
        governor.add(BITRATE as usize / 8 / 4);
        assert_eq!(
            governor.retarget(at(1) + WINDOW / 2, BITRATE, BITRATE / 2),
            None
        );
        governor.add(BITRATE as usize / 8 / 4);
        assert_eq!(governor.update(at(2) + WINDOW / 2, BITRATE / 2), None);

        // Com piso ativo, metade da taxa pede ~6 pontos a mais, e a volta os devolve.
        governor.floor = 36;
        assert_eq!(governor.retarget(at(3), BITRATE, BITRATE / 2), Some(42));
        assert_eq!(governor.retarget(at(3), BITRATE / 2, BITRATE), Some(36));
        // Tela parada: o piso some na primeira janela.
        assert_eq!(governor.update(at(4), BITRATE), Some(0));
    }
}
