//! Limites de pedidos de quadro-chave (lógica pura).
//!
//! Um quadro-chave custa vários quadros comuns. Quem não consegue receber o vídeo
//! pediria um atrás do outro, piorando a imagem de todos sem melhorar a sua.

use std::time::{Duration, Instant};

const MIN_INTERVAL: Duration = Duration::from_millis(500);
const MAX_INTERVAL: Duration = Duration::from_secs(4);
/// Tempo sem precisar de quadro-chave que encerra um episódio.
const QUIET: Duration = Duration::from_secs(5);

/// Pedidos de um espectador: 0,5 s, 1 s, 2 s e depois 4 s entre eles.
#[derive(Debug, Default)]
pub struct KeyframeRequester {
    pending: bool,
    not_before: Option<Instant>,
    /// Última vez em que faltou um quadro-chave.
    needed_at: Option<Instant>,
    /// Pedidos feitos no episódio atual.
    attempts: u32,
}

impl KeyframeRequester {
    pub fn request(&mut self, now: Instant) {
        if self
            .needed_at
            .is_none_or(|at| now.saturating_duration_since(at) >= QUIET)
        {
            self.attempts = 0;
            self.not_before = None;
        }
        self.needed_at = Some(now);
        self.pending = true;
    }

    /// Chegou um quadro-chave.
    pub fn satisfied(&mut self) {
        self.pending = false;
    }

    /// Verdadeiro quando um pedido deve sair agora.
    pub fn poll(&mut self, now: Instant) -> bool {
        if self.deadline(now).is_none_or(|at| now < at) {
            return false;
        }
        self.pending = false;
        let interval = MIN_INTERVAL * (1 << self.attempts.min(3));
        self.not_before = Some(now + interval.min(MAX_INTERVAL));
        self.attempts += 1;
        true
    }

    /// O pedido liberado por [`Self::poll`] não pôde sair; tenta em `at`.
    pub fn retry_at(&mut self, at: Instant) {
        self.pending = true;
        self.not_before = Some(at);
        self.attempts -= 1;
    }

    pub fn attempts(&self) -> u32 {
        self.attempts
    }

    /// Quando chamar [`Self::poll`].
    pub fn deadline(&self, now: Instant) -> Option<Instant> {
        self.pending.then(|| self.not_before.unwrap_or(now))
    }
}

/// Pedidos ao encoder, vindos de todos os espectadores.
///
/// O PLI não diz quem pediu, então um intervalo crescente puniria quem acaba de
/// chegar. Em vez disso há um saldo: até [`BURST`] pedidos próximos e, em média,
/// um a cada [`REFILL`]. Um espectador em dificuldade (um pedido a cada 4 s) gasta
/// menos do que entra, e sobra para o próximo.
#[derive(Debug, Default)]
pub struct KeyframeLimiter {
    pending: bool,
    /// Liberações recentes, em ordem; o saldo é o que falta para [`BURST`].
    spent: [Option<Instant>; BURST],
    last: Option<Instant>,
}

const BURST: usize = 3;
const REFILL: Duration = Duration::from_secs(2);

impl KeyframeLimiter {
    pub fn request(&mut self) {
        self.pending = true;
    }

    /// Um quadro-chave passou: atende a todos que pediram até aqui.
    pub fn satisfied(&mut self) {
        self.pending = false;
    }

    pub fn poll(&mut self, now: Instant) -> bool {
        if self.deadline(now).is_none_or(|at| now < at) {
            return false;
        }
        self.pending = false;
        self.last = Some(now);
        // Cada vaga volta `REFILL` depois da anterior, nunca antes de agora.
        let newest = self.spent[BURST - 1].map_or(now, |at| at.max(now));
        self.spent.rotate_left(1);
        self.spent[BURST - 1] = Some(newest + REFILL);
        true
    }

    /// Quando chamar [`Self::poll`].
    pub fn deadline(&self, now: Instant) -> Option<Instant> {
        self.pending.then(|| {
            [self.last.map(|at| at + MIN_INTERVAL), self.spent[0]]
                .into_iter()
                .flatten()
                .fold(now, Instant::max)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: Duration = Duration::from_millis(1);

    #[test]
    fn requester_backs_off_and_recovers_after_a_quiet_period() {
        let start = Instant::now();
        let mut requester = KeyframeRequester::default();
        let mut sent = Vec::new();
        for step in 0..2_000 {
            let now = start + step * 10 * MS;
            requester.request(now);
            if requester.poll(now) {
                sent.push(step * 10);
            }
        }
        assert_eq!(sent, [0, 500, 1_500, 3_500, 7_500, 11_500, 15_500, 19_500]);

        let later = start + Duration::from_secs(30);
        requester.request(later);
        assert!(requester.poll(later));
        requester.request(later);
        requester.satisfied();
        assert!(!requester.poll(later + 10 * QUIET));
    }

    #[test]
    fn limiter_bounds_a_crowd_but_serves_a_newcomer_quickly() {
        let start = Instant::now();
        let mut limiter = KeyframeLimiter::default();
        let mut sent = 0;
        // Cinco espectadores insistem a cada 10 ms durante 20 s.
        for step in 0..2_000 {
            for _ in 0..5 {
                limiter.request();
            }
            sent += u32::from(limiter.poll(start + step * 10 * MS));
        }
        assert!((10..=13).contains(&sent), "{sent}");

        // Resta só um em dificuldade, a cada 4 s; outro chega no meio.
        let mut now = start + Duration::from_secs(20);
        for _ in 0..5 {
            now += Duration::from_secs(4);
            limiter.request();
            assert!(limiter.poll(now));
        }
        now += 600 * MS;
        limiter.request();
        assert!(limiter.poll(now));
    }
}
