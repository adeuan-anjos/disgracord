//! Limite de pedidos de quadro-chave (lógica pura), usado nos dois lados.

use std::time::{Duration, Instant};

/// Um quadro-chave custa vários quadros comuns: dois por segundo já é o máximo
/// que cabe no bitrate sem virar atraso.
pub const KEYFRAME_INTERVAL: Duration = Duration::from_millis(500);

/// Junta pedidos simultâneos em um só e guarda o que chega cedo demais.
#[derive(Debug, Default)]
pub struct KeyframeGate {
    pending: bool,
    not_before: Option<Instant>,
}

impl KeyframeGate {
    pub fn request(&mut self) {
        self.pending = true;
    }

    /// Um quadro-chave passou: atende a todos que pediram até aqui.
    pub fn satisfied(&mut self) {
        self.pending = false;
    }

    /// Verdadeiro quando um pedido deve sair agora.
    pub fn poll(&mut self, now: Instant) -> bool {
        if !self
            .next_due()
            .is_some_and(|due| due.is_none_or(|at| now >= at))
        {
            return false;
        }
        self.pending = false;
        self.not_before = Some(now + KEYFRAME_INTERVAL);
        true
    }

    /// O pedido liberado por [`Self::poll`] não pôde sair; tenta em `at`.
    pub fn retry_at(&mut self, at: Instant) {
        self.pending = true;
        self.not_before = Some(at);
    }

    /// Quando chamar [`Self::poll`]; `Some(None)` é imediatamente.
    fn next_due(&self) -> Option<Option<Instant>> {
        self.pending.then_some(self.not_before)
    }

    pub fn deadline(&self, now: Instant) -> Option<Instant> {
        self.next_due().map(|due| due.unwrap_or(now))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn simultaneous_requests_become_one() {
        let start = Instant::now();
        let mut gate = KeyframeGate::default();
        let mut sent = 0;
        // Cinco espectadores insistem a cada 10 ms durante 1 s.
        for step in 0..100 {
            for _ in 0..5 {
                gate.request();
            }
            sent += u32::from(gate.poll(start + step * Duration::from_millis(10)));
        }
        assert_eq!(sent, 2);
    }

    #[test]
    fn early_request_is_kept_unless_a_keyframe_answers_it() {
        let start = Instant::now();
        let mut gate = KeyframeGate::default();
        gate.request();
        assert!(gate.poll(start));
        gate.request();
        assert!(!gate.poll(start + Duration::from_millis(100)));
        assert!(gate.poll(start + KEYFRAME_INTERVAL));

        gate.request();
        gate.satisfied();
        assert!(!gate.poll(start + 10 * KEYFRAME_INTERVAL));
    }
}
