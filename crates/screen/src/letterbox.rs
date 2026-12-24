//! Encaixe de uma imagem em outra mantendo a proporção.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rect {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

/// Maior retângulo com a proporção de `source` centrado em `target`; o resto vira faixa preta.
/// Tudo em números pares, porque o croma 4:2:0 tem metade da resolução e uma borda ímpar
/// mancharia a faixa com a cor da imagem.
pub fn fit(source: (u32, u32), target: (u32, u32)) -> Rect {
    let (sw, sh) = (u64::from(source.0.max(1)), u64::from(source.1.max(1)));
    let (tw, th) = (u64::from(target.0), u64::from(target.1));
    let (width, height) = if sw * th >= sh * tw {
        (tw, sh * tw / sw)
    } else {
        (sw * th / sh, th)
    };
    let even = |value: u64, max: u64| ((value + 1) & !1).clamp(2, max.max(2)) as u32;
    let (width, height) = (even(width, tw), even(height, th));
    Rect {
        x: (target.0.saturating_sub(width) / 2) & !1,
        y: (target.1.saturating_sub(height) / 2) & !1,
        width,
        height,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fits_common_sources_in_1080p() {
        const FULL_HD: (u32, u32) = (1920, 1080);
        let rect = |x, y, width, height| Rect {
            x,
            y,
            width,
            height,
        };
        assert_eq!(fit((3840, 2160), FULL_HD), rect(0, 0, 1920, 1080));
        assert_eq!(fit((1280, 720), FULL_HD), rect(0, 0, 1920, 1080));
        assert_eq!(fit((3440, 1440), FULL_HD), rect(0, 138, 1920, 804));
        assert_eq!(fit((1080, 1920), FULL_HD), rect(656, 0, 608, 1080));
        // Tamanhos degenerados não podem gerar retângulo vazio nem fora da tela.
        for source in [(1, 5000), (5000, 1), (0, 0), (1921, 1079)] {
            let r = fit(source, FULL_HD);
            assert!(r.width >= 2 && r.height >= 2);
            assert!(r.x + r.width <= 1920 && r.y + r.height <= 1080, "{r:?}");
            assert_eq!((r.x | r.y | r.width | r.height) & 1, 0);
        }
    }
}
