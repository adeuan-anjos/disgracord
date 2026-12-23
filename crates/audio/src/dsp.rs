//! Funções de sinal compartilhadas.

const KNEE: f32 = 0.85;

/// Linear até `±0,85`; acima disso comprime com `tanh`, sem nunca passar de 1.
///
/// Valores não finitos viram silêncio: um único NaN contaminaria para sempre o
/// estado recorrente do `nnnoiseless`.
pub fn soft_limit(x: f32) -> f32 {
    if !x.is_finite() {
        return 0.0;
    }
    let magnitude = x.abs();
    if magnitude <= KNEE {
        return x;
    }
    let room = 1.0 - KNEE;
    (KNEE + room * ((magnitude - KNEE) / room).tanh()).copysign(x)
}

pub fn rms(samples: &[f32]) -> f32 {
    if samples.is_empty() {
        return 0.0;
    }
    (samples.iter().map(|s| s * s).sum::<f32>() / samples.len() as f32).sqrt()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn limiter_is_transparent_below_knee_and_bounded_above() {
        for x in [0.0, 0.3, -0.85, 0.85] {
            assert_eq!(soft_limit(x), x);
        }
        let mut last = 0.85;
        for i in 1..100 {
            let y = soft_limit(0.85 + i as f32 * 0.02);
            assert!(y >= last && y <= 1.0);
            assert_eq!(soft_limit(-(0.85 + i as f32 * 0.02)), -y);
            last = y;
        }
        assert_eq!(soft_limit(f32::NAN), 0.0);
        assert_eq!(soft_limit(f32::INFINITY), 0.0);
    }
}
