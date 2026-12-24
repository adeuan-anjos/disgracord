//! Controle do bitrate alvo do encoder (lógica pura).
//!
//! O estimador do WebRTC (GCC) reage em milissegundos e serra em torno da
//! capacidade; repassá-lo direto ao encoder faria a qualidade pulsar. Aqui ele é
//! só um sinal: o alvo fica parado, cai com congestionamento sustentado e volta
//! em degraus depois de um período longo sem problema.

use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BitrateConfig {
    /// Alvo em condições normais, em bits por segundo.
    pub target: u32,
    pub floor: u32,
}

impl Default for BitrateConfig {
    fn default() -> Self {
        Self {
            target: 8_000_000,
            floor: 2_500_000,
        }
    }
}

/// Perda isolada de alguns por cento é típica de Wi-Fi e o NACK resolve; 10% é o
/// limiar em que o GCC também passa a reduzir.
const CONGESTED_LOSS: f32 = 0.10;
/// Congestionamento acumulado que justifica uma redução.
const SUSTAINED: Duration = Duration::from_millis(1_500);
/// Pressão a partir da qual o período saudável recomeça do zero.
const UNHEALTHY: Duration = Duration::from_millis(750);
/// Tempo para a fila da rede esvaziar antes de avaliar outra redução.
const SETTLE: Duration = Duration::from_secs(3);
const RAISE_AFTER: Duration = Duration::from_secs(10);
/// Espera antes de voltar ao nível que congestionou da última vez.
const RETRY_CEILING_AFTER: Duration = Duration::from_secs(60);
/// Uma pausa longa entre amostras não pode valer como evidência.
const MAX_SAMPLE_GAP: Duration = Duration::from_millis(1_000);

#[derive(Debug)]
pub struct BitrateController {
    config: BitrateConfig,
    current: u32,
    last_sample: Option<Instant>,
    /// Sobe enquanto há congestionamento e desce quando não há.
    pressure: Duration,
    healthy_since: Option<Instant>,
    reduced_at: Option<Instant>,
    /// Nível que congestionou e quando.
    ceiling: Option<(u32, Instant)>,
}

impl BitrateController {
    pub fn new(config: BitrateConfig) -> Self {
        let config = BitrateConfig {
            floor: config.floor.min(config.target),
            ..config
        };
        Self {
            config,
            current: config.target,
            last_sample: None,
            pressure: Duration::ZERO,
            healthy_since: None,
            reduced_at: None,
            ceiling: None,
        }
    }

    pub fn current(&self) -> u32 {
        self.current
    }

    /// Alvo do próximo degrau de subida (o atual, se já estiver no máximo).
    pub fn next_step(&self) -> u32 {
        (self.current + self.config.target / 16).min(self.config.target)
    }

    /// Descarta sinais da conexão anterior, mantendo o alvo e o teto aprendido.
    pub fn restart(&mut self) {
        self.last_sample = None;
        self.pressure = Duration::ZERO;
        self.healthy_since = None;
        self.reduced_at = None;
    }

    /// Registra uma amostra periódica; devolve o alvo quando ele muda.
    pub fn observe(
        &mut self,
        now: Instant,
        estimate: Option<u32>,
        loss: Option<f32>,
    ) -> Option<u32> {
        let elapsed = self
            .last_sample
            .replace(now)
            .map_or(Duration::ZERO, |last| now.saturating_duration_since(last))
            .min(MAX_SAMPLE_GAP);
        let congested = estimate.is_some_and(|e| e < self.current / 10 * 9)
            || loss.is_some_and(|l| l > CONGESTED_LOSS);
        if congested {
            self.pressure = (self.pressure + elapsed).min(SUSTAINED);
        } else {
            self.pressure = self.pressure.saturating_sub(elapsed);
        }
        if self.pressure >= UNHEALTHY {
            self.healthy_since = None;
        } else if !congested {
            self.healthy_since.get_or_insert(now);
        }

        let next = if self.pressure >= SUSTAINED {
            self.reduced(now, estimate)?
        } else {
            self.raised(now, estimate)?
        };
        self.current = next;
        Some(next)
    }

    fn reduced(&mut self, now: Instant, estimate: Option<u32>) -> Option<u32> {
        let settling = self
            .reduced_at
            .is_some_and(|at| now.saturating_duration_since(at) < SETTLE);
        if settling || self.current == self.config.floor {
            return None;
        }
        // Um degrau grande e único incomoda menos do que vários pequenos, mas uma
        // estimativa em colapso não pode derrubar tudo de uma vez.
        let highest = self.current / 100 * 85;
        let next = estimate
            .map_or(highest, |e| e / 10 * 9)
            .clamp(self.current / 100 * 60, highest);
        self.ceiling = Some((self.current, now));
        self.reduced_at = Some(now);
        self.pressure = Duration::ZERO;
        self.healthy_since = None;
        Some((next / 100_000 * 100_000).max(self.config.floor))
    }

    fn raised(&mut self, now: Instant, estimate: Option<u32>) -> Option<u32> {
        let healthy = now.saturating_duration_since(self.healthy_since?) >= RAISE_AFTER;
        let next = self.next_step();
        let blocked = self.ceiling.is_some_and(|(level, at)| {
            next >= level && now.saturating_duration_since(at) < RETRY_CEILING_AFTER
        });
        if !healthy || next == self.current || blocked || estimate.is_some_and(|e| e < next) {
            return None;
        }
        self.healthy_since = Some(now);
        Some(next)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TICK: Duration = Duration::from_millis(500);
    const MBPS: u32 = 1_000_000;

    struct Sim {
        controller: BitrateController,
        now: Instant,
    }

    impl Sim {
        fn new() -> Self {
            Self {
                controller: BitrateController::new(BitrateConfig::default()),
                now: Instant::now(),
            }
        }

        /// Alimenta amostras por `seconds` e devolve as mudanças de alvo.
        fn run(&mut self, seconds: u32, sample: impl Fn(u32, u32) -> (u32, f32)) -> Vec<u32> {
            (0..seconds * 2)
                .filter_map(|i| {
                    self.now += TICK;
                    let (estimate, loss) = sample(i, self.controller.current());
                    self.controller
                        .observe(self.now, Some(estimate), Some(loss))
                })
                .collect()
        }
    }

    #[test]
    fn noise_never_moves_the_target() {
        let mut sim = Sim::new();
        // Perda de até 6% e um tombo de um segundo na estimativa a cada cinco.
        let changes = sim.run(600, |i, _| {
            let estimate = if i % 10 < 2 { 3 * MBPS } else { 10 * MBPS };
            (estimate, (i % 7) as f32 / 100.0)
        });
        assert_eq!(changes, [0; 0]);
    }

    #[test]
    fn sustained_congestion_reduces_down_to_the_floor() {
        let mut sim = Sim::new();
        assert_eq!(sim.run(1, |_, _| (4 * MBPS, 0.0)), [0; 0]);
        let changes = sim.run(60, |_, _| (MBPS, 0.2));
        assert!(changes.windows(2).all(|w| w[1] < w[0]), "{changes:?}");
        assert_eq!(changes.last(), Some(&2_500_000));
        assert!(changes.len() <= 4, "{changes:?}");
    }

    #[test]
    fn recovers_slowly_and_settles_below_a_real_bottleneck() {
        let mut sim = Sim::new();
        sim.run(6, |_, _| (4 * MBPS, 0.0));
        let low = sim.controller.current();
        assert!(low < 4 * MBPS);

        // Rede livre de novo: um degrau a cada 10 s, nunca antes.
        assert_eq!(sim.run(8, |_, _| (12 * MBPS, 0.0)), [0; 0]);
        let changes = sim.run(200, |_, _| (12 * MBPS, 0.0));
        assert_eq!(changes[0], low + 500_000);
        assert_eq!(changes.last(), Some(&(8 * MBPS)));

        // Gargalo de 6 Mbps que só se revela ao ser ultrapassado.
        let changes = sim.run(600, |_, target| {
            if target > 6 * MBPS {
                (5 * MBPS, 0.05)
            } else {
                (9 * MBPS, 0.0)
            }
        });
        let drops = changes.windows(2).filter(|w| w[1] < w[0]).count();
        assert!(drops <= 10, "oscilou demais: {changes:?}");
    }
}
