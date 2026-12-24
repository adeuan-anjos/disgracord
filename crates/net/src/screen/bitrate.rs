//! Controle do bitrate alvo do encoder (lógica pura).
//!
//! O estimador do WebRTC (GCC) reage em milissegundos e serra em torno da
//! capacidade; repassá-lo direto ao encoder faria a qualidade pulsar e encheria a
//! fila do roteador, que a voz também usa. Aqui ele é só um sinal: o alvo sobe
//! depressa na partida, cai com congestionamento sustentado e fica com folga
//! abaixo do nível que congestionou, que é testado de novo cada vez mais raro.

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
/// O mesmo, logo após uma subida: a causa mais provável é ela.
const SUSTAINED_ON_TRIAL: Duration = Duration::from_millis(1_000);
/// Pressão a partir da qual o período saudável recomeça do zero.
const UNHEALTHY: Duration = Duration::from_millis(750);
/// Tempo para a fila da rede esvaziar antes de avaliar outra redução.
const SETTLE: Duration = Duration::from_secs(3);
const RAISE_AFTER: Duration = Duration::from_secs(10);
/// Uma subida que dura isto foi bem-sucedida.
const TRIAL: Duration = Duration::from_secs(20);
/// Intervalo entre degraus na partida, para a estimativa acompanhar.
const RAMP_STEP: Duration = Duration::from_millis(1_000);
/// Duração máxima da partida; depois, só degraus lentos.
const RAMP: Duration = Duration::from_secs(10);
/// Espera antes de voltar ao nível que congestionou; dobra a cada fracasso.
const RETRY_FIRST: Duration = Duration::from_secs(60);
/// A mesma espera quando o nível já funcionava: deve ter sido um tropeço da rede.
const RETRY_TRANSIENT: Duration = Duration::from_secs(20);
const RETRY_MAX: Duration = Duration::from_secs(960);
/// Uma pausa longa entre amostras não pode valer como evidência.
const MAX_SAMPLE_GAP: Duration = Duration::from_millis(1_000);

/// Capacidade aprendida em um congestionamento.
#[derive(Clone, Copy, Debug)]
struct Ceiling {
    capacity: u32,
    at: Instant,
    retry: Duration,
    /// O nível já funcionava: a volta pode ser rápida, como na partida.
    transient: bool,
}

/// O que fazer depois de uma amostra.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    /// Novo alvo do encoder.
    Target(u32),
    /// A estimativa não vale: reinicie o estimador no alvo atual.
    ResetEstimate,
}

/// Uma amostra periódica da conexão, em bits por segundo.
#[derive(Clone, Copy, Debug)]
pub struct Sample {
    pub estimate: Option<u32>,
    pub loss: Option<f32>,
    /// Vídeo enviado de fato desde a amostra anterior.
    pub sent: u32,
}

#[derive(Debug)]
pub struct BitrateController {
    config: BitrateConfig,
    current: u32,
    /// Fim da partida rápida; `None` depois dela.
    ramp_until: Option<Instant>,
    ramping: bool,
    last_sample: Option<Instant>,
    /// Sobe enquanto há congestionamento e desce quando não há.
    pressure: Duration,
    healthy_since: Option<Instant>,
    reduced_at: Option<Instant>,
    /// Última subida: quando e de que nível.
    raised: Option<(Instant, u32)>,
    ceiling: Option<Ceiling>,
}

fn percent(value: u32, percent: u32) -> u32 {
    (u64::from(value) * u64::from(percent) / 100) as u32
}

impl BitrateController {
    pub fn new(config: BitrateConfig) -> Self {
        let config = BitrateConfig {
            floor: config.floor.min(config.target),
            ..config
        };
        Self {
            config,
            current: Self::start_level(config),
            ramp_until: None,
            ramping: true,
            last_sample: None,
            pressure: Duration::ZERO,
            healthy_since: None,
            reduced_at: None,
            raised: None,
            ceiling: None,
        }
    }

    /// Começar no alvo perderia metade dos pacotes em uma conexão fraca.
    fn start_level(config: BitrateConfig) -> u32 {
        percent(config.target, 40).max(config.floor)
    }

    pub fn current(&self) -> u32 {
        self.current
    }

    /// Banda que as sondagens do estimador devem comprovar.
    pub fn wanted(&self) -> u32 {
        let next = if self.ramping {
            self.config.target
        } else {
            self.next_step()
        };
        percent(next, 125)
    }

    fn next_step(&self) -> u32 {
        (self.current + self.config.target / 16).min(self.config.target)
    }

    /// Conexão nova: parte de baixo outra vez, mantendo o teto aprendido.
    pub fn restart(&mut self) {
        self.current = self.current.min(Self::start_level(self.config));
        self.ramping = true;
        self.ramp_until = None;
        self.last_sample = None;
        self.pressure = Duration::ZERO;
        self.healthy_since = None;
        self.reduced_at = None;
        self.raised = None;
    }

    pub fn observe(&mut self, now: Instant, sample: Sample) -> Option<Action> {
        let Sample {
            estimate,
            loss,
            sent,
        } = sample;
        let elapsed = self
            .last_sample
            .replace(now)
            .map_or(Duration::ZERO, |last| now.saturating_duration_since(last))
            .min(MAX_SAMPLE_GAP);
        let low_estimate = estimate.is_some_and(|e| e < percent(self.current, 90));
        let lossy = loss.is_some_and(|l| l > CONGESTED_LOSS);
        let congested = low_estimate || lossy;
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

        let on_trial = self
            .raised
            .is_some_and(|(at, _)| now.saturating_duration_since(at) < TRIAL);
        let sustained = if on_trial {
            SUSTAINED_ON_TRIAL
        } else {
            SUSTAINED
        };
        // Com a tela parada quase nada é enviado, e o GCC, que estima a partir do
        // que passou, desaba com qualquer pausa do Wi-Fi. Isso não diz nada sobre
        // a capacidade.
        if self.pressure >= sustained && !lossy && sent < self.current / 2 {
            self.pressure = Duration::ZERO;
            return Some(Action::ResetEstimate);
        }
        if let Some(ceiling) = &mut self.ceiling
            && ceiling.transient
            && now.saturating_duration_since(ceiling.at) >= ceiling.retry
            && !congested
        {
            ceiling.transient = false;
            self.ramping = true;
            self.ramp_until = None;
        }
        let next = if self.pressure >= sustained {
            self.reduced(now, estimate, on_trial)?
        } else if self.ramping {
            self.ramped(now, estimate, congested)?
        } else {
            self.stepped(now, estimate)?
        };
        self.current = (next / 100_000 * 100_000).max(self.config.floor);
        Some(Action::Target(self.current))
    }

    fn reduced(&mut self, now: Instant, estimate: Option<u32>, on_trial: bool) -> Option<u32> {
        let settling = self
            .reduced_at
            .is_some_and(|at| now.saturating_duration_since(at) < SETTLE);
        if settling || self.current == self.config.floor {
            return None;
        }
        self.ramping = false;
        // Em congestionamento o GCC informa 85% do que passou de fato.
        let capacity = estimate.map_or(self.current, |e| {
            (u64::from(e) * 100 / 85).min(self.current.into()) as u32
        });
        // Falhar de novo perto do mesmo teto dobra a espera; outro nível é outra
        // rede e recomeça a contagem.
        let retry = match self.ceiling {
            Some(old) if capacity.abs_diff(old.capacity) < old.capacity / 4 => {
                (old.retry * 2).min(RETRY_MAX)
            }
            _ if on_trial => RETRY_FIRST,
            _ => RETRY_TRANSIENT,
        };
        self.ceiling = Some(Ceiling {
            capacity,
            at: now,
            retry,
            transient: !on_trial,
        });
        // Uma tentativa que falhou volta ao nível que funcionava.
        let previous = self
            .raised
            .filter(|_| on_trial)
            .map_or(self.current, |(_, from)| from);
        let next = percent(capacity, 85)
            .min(previous)
            .min(percent(self.current, 95))
            .max(percent(self.current, 40))
            .max(self.config.floor);
        self.reduced_at = Some(now);
        self.raised = None;
        self.pressure = Duration::ZERO;
        self.healthy_since = None;
        Some(next)
    }

    /// Nível até onde se sobe sem esperar a nova tentativa.
    fn allowed(&self, now: Instant) -> u32 {
        match self.ceiling {
            Some(c) if now.saturating_duration_since(c.at) < c.retry => percent(c.capacity, 85),
            _ => self.config.target,
        }
    }

    fn ramped(&mut self, now: Instant, estimate: Option<u32>, congested: bool) -> Option<u32> {
        let until = *self.ramp_until.get_or_insert(now + RAMP);
        if now >= until || self.current == self.config.target {
            self.ramping = false;
            return None;
        }
        let last = self.raised.map_or(until - RAMP, |(at, _)| at);
        if congested || now.saturating_duration_since(last) < RAMP_STEP {
            return None;
        }
        let next = estimate
            .map_or(self.config.target, |e| percent(e, 85))
            .min(percent(self.current, 150))
            .min(self.allowed(now))
            .min(self.config.target);
        if next < percent(self.current, 105) {
            return None;
        }
        self.raised = Some((now, self.current));
        Some(next)
    }

    fn stepped(&mut self, now: Instant, estimate: Option<u32>) -> Option<u32> {
        let healthy = now.saturating_duration_since(self.healthy_since?) >= RAISE_AFTER;
        let next = self.next_step();
        if !healthy
            || next == self.current
            || next > self.allowed(now)
            || estimate.is_some_and(|e| e < next)
        {
            return None;
        }
        self.healthy_since = Some(now);
        self.raised = Some((now, self.current));
        Some(next)
    }
}
