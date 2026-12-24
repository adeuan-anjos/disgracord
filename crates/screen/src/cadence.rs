//! Cadência fixa a partir de um relógio monotônico.

use std::time::{Duration, Instant};

/// Marca prazos em `origem + n/fps`. O prazo vem sempre da origem, nunca do quadro
/// anterior, então atrasos pontuais não se acumulam nem mudam a taxa média.
#[derive(Debug)]
pub struct Pacer {
    origin: Instant,
    fps: u32,
    next: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Tick {
    pub index: u64,
    pub deadline: Instant,
    /// Prazos perdidos antes deste: são pulados, nunca recuperados em rajada.
    pub skipped: u64,
}

impl Pacer {
    pub fn new(origin: Instant, fps: u32) -> Self {
        Self {
            origin,
            fps: fps.max(1),
            next: 0,
        }
    }

    fn deadline(&self, index: u64) -> Instant {
        let nanos = u128::from(index) * 1_000_000_000 / u128::from(self.fps);
        self.origin + Duration::from_nanos(nanos as u64)
    }

    pub fn next_deadline(&self) -> Instant {
        self.deadline(self.next)
    }

    /// O prazo vencido mais recente, ou `None` se ainda não chegou a hora.
    pub fn poll(&mut self, now: Instant) -> Option<Tick> {
        if now < self.next_deadline() {
            return None;
        }
        let elapsed = now.duration_since(self.origin).as_nanos();
        let current = (elapsed * u128::from(self.fps) / 1_000_000_000) as u64;
        // O prazo é truncado em nanossegundos, então a conta inversa pode dar um a menos.
        let index = current.max(self.next);
        let tick = Tick {
            index,
            deadline: self.deadline(index),
            skipped: index - self.next,
        };
        self.next = index + 1;
        Some(tick)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_average_rate_and_skips_instead_of_bursting() {
        let origin = Instant::now();
        let mut pacer = Pacer::new(origin, 60);
        // Acordar sempre 0,4 ms atrasado não pode reduzir a taxa.
        for expected in 0..600 {
            let now = pacer.next_deadline() + Duration::from_micros(400);
            let tick = pacer.poll(now).unwrap();
            assert_eq!((tick.index, tick.skipped), (expected, 0));
            assert_eq!(pacer.poll(now), None);
        }
        assert_eq!(pacer.next_deadline(), origin + Duration::from_secs(10));

        // Travou 100 ms: um só quadro na volta, e a grade continua a mesma.
        let late = pacer.next_deadline() + Duration::from_millis(100);
        let tick = pacer.poll(late).unwrap();
        assert_eq!((tick.index, tick.skipped), (606, 6));
        assert_eq!(pacer.poll(late), None);
    }
}
