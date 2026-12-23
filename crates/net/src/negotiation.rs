//! Fila serial de renegociação de uma sessão SFU (lógica pura, sem I/O).
//!
//! Em vez de acumular comandos, compara as tracks desejadas com as inscritas e
//! emite uma operação por vez. A próxima só sai depois de [`NegotiationQueue::finish`],
//! portanto subscribe / accept_offer / renegotiate / close nunca se sobrepõem.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use disgracord_protocol::{RemoteTrackSpec, SubscribedTrackResult};

const MAX_CLOSE_ATTEMPTS: u32 = 3;

/// Backoff exponencial de 500 ms até 15 s.
pub fn backoff(attempt: u32) -> Duration {
    Duration::from_millis((500_u64 << attempt.min(5)).min(15_000))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Operation {
    Subscribe(Vec<RemoteTrackSpec>),
    Close(Vec<String>),
}

type TrackKey = (String, String);

fn key(spec: &RemoteTrackSpec) -> TrackKey {
    (spec.publisher_session_id.clone(), spec.track_name.clone())
}

#[derive(Debug)]
struct Track {
    desired: bool,
    /// `Some` quando a track ocupa um `mid` na sessão.
    mid: Option<String>,
    attempts: u32,
    retry_at: Option<Instant>,
}

/// Track recusada individualmente pelo SFU (mesmo com HTTP 200).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TrackFailure {
    pub track_name: String,
    pub error_code: String,
}

#[derive(Debug, Default)]
pub struct NegotiationQueue {
    tracks: BTreeMap<TrackKey, Track>,
    in_flight: Option<Operation>,
}

impl NegotiationQueue {
    /// Define o conjunto completo de tracks remotas desejadas.
    pub fn set_desired(&mut self, desired: &[RemoteTrackSpec]) {
        for track in self.tracks.values_mut() {
            track.desired = false;
        }
        for spec in desired {
            self.tracks
                .entry(key(spec))
                .and_modify(|t| t.desired = true)
                .or_insert(Track {
                    desired: true,
                    mid: None,
                    attempts: 0,
                    retry_at: None,
                });
        }
        self.prune();
    }

    /// O publicador avisou que está pronto: tenta de novo sem esperar o backoff.
    pub fn retry_now(&mut self, spec: &RemoteTrackSpec) {
        if let Some(track) = self.tracks.get_mut(&key(spec)) {
            track.retry_at = None;
        }
    }

    pub fn is_busy(&self) -> bool {
        self.in_flight.is_some()
    }

    pub fn active_count(&self) -> usize {
        self.tracks.values().filter(|t| t.mid.is_some()).count()
    }

    /// Track inscrita que ocupa `mid`: `(sessão publicadora, nome)`.
    pub fn track_of_mid(&self, mid: &str) -> Option<(&str, &str)> {
        self.tracks
            .iter()
            .find(|(_, t)| t.mid.as_deref() == Some(mid))
            .map(|((session, name), _)| (session.as_str(), name.as_str()))
    }

    /// Emite a próxima operação, ou `None` se houver uma em andamento.
    pub fn next_operation(&mut self, now: Instant) -> Option<Operation> {
        if self.is_busy() {
            return None;
        }
        let due = |t: &Track| t.retry_at.is_none_or(|at| at <= now);

        let stale: Vec<String> = self
            .tracks
            .values()
            .filter(|t| !t.desired && due(t))
            .filter_map(|t| t.mid.clone())
            .collect();
        let op = if stale.is_empty() {
            let wanted: Vec<RemoteTrackSpec> = self
                .tracks
                .iter()
                .filter(|(_, t)| t.desired && t.mid.is_none() && due(t))
                .map(|((session, name), _)| RemoteTrackSpec {
                    publisher_session_id: session.clone(),
                    track_name: name.clone(),
                })
                .collect();
            if wanted.is_empty() {
                return None;
            }
            Operation::Subscribe(wanted)
        } else {
            Operation::Close(stale)
        };
        self.in_flight = Some(op.clone());
        Some(op)
    }

    /// Quando `next_operation` deve ser consultada de novo por causa de backoff.
    pub fn next_retry(&self) -> Option<Instant> {
        if self.is_busy() {
            return None;
        }
        self.tracks
            .values()
            .filter(|t| t.desired == t.mid.is_none())
            .filter_map(|t| t.retry_at)
            .min()
    }

    /// Aplica o resultado por track da inscrição em andamento.
    ///
    /// A operação continua ocupando a fila até [`Self::finish`], pois ainda pode
    /// faltar responder à oferta do SFU.
    pub fn apply_subscribe(
        &mut self,
        results: &[SubscribedTrackResult],
        now: Instant,
    ) -> Vec<TrackFailure> {
        let Some(Operation::Subscribe(requested)) = &self.in_flight else {
            return Vec::new();
        };
        let mut failures = Vec::new();
        for (index, spec) in requested.iter().enumerate() {
            // Em caso de erro o SFU pode omitir os identificadores; a ordem é a do pedido.
            let result = results
                .iter()
                .find(|r| {
                    r.publisher_session_id == spec.publisher_session_id
                        && r.track_name == spec.track_name
                })
                .or_else(|| {
                    results
                        .get(index)
                        .filter(|r| r.publisher_session_id.is_empty() || r.track_name.is_empty())
                });
            let outcome = match result {
                None => Err("missing_result".to_owned()),
                Some(r) => match (&r.error_code, &r.mid) {
                    (Some(code), _) => Err(code.clone()),
                    (None, Some(mid)) => Ok(mid.clone()),
                    (None, None) => Err("missing_mid".to_owned()),
                },
            };
            let Some(track) = self.tracks.get_mut(&key(spec)) else {
                continue;
            };
            match outcome {
                Ok(mid) => {
                    track.mid = Some(mid);
                    track.attempts = 0;
                    track.retry_at = None;
                }
                Err(error_code) => {
                    track.retry_at = Some(now + backoff(track.attempts));
                    track.attempts += 1;
                    failures.push(TrackFailure {
                        track_name: spec.track_name.clone(),
                        error_code,
                    });
                }
            }
        }
        failures
    }

    /// A requisição inteira falhou: reagenda tudo que fazia parte dela.
    pub fn fail(&mut self, now: Instant) {
        match self.in_flight.take() {
            Some(Operation::Subscribe(specs)) => {
                for spec in &specs {
                    if let Some(track) = self.tracks.get_mut(&key(spec)) {
                        track.retry_at = Some(now + backoff(track.attempts));
                        track.attempts += 1;
                    }
                }
            }
            Some(Operation::Close(mids)) => {
                for track in self.tracks.values_mut() {
                    if track.mid.as_ref().is_some_and(|m| mids.contains(m)) {
                        track.retry_at = Some(now + backoff(track.attempts));
                        track.attempts += 1;
                        if track.attempts >= MAX_CLOSE_ATTEMPTS {
                            // O SFU encerra sozinho tracks cujo publicador sumiu.
                            track.mid = None;
                            track.attempts = 0;
                            track.retry_at = None;
                        }
                    }
                }
            }
            None => {}
        }
        self.prune();
    }

    /// Conclui a operação em andamento e libera a fila.
    pub fn finish(&mut self) {
        if let Some(Operation::Close(mids)) = self.in_flight.take() {
            for track in self.tracks.values_mut() {
                if track.mid.as_ref().is_some_and(|m| mids.contains(m)) {
                    track.mid = None;
                    track.attempts = 0;
                    track.retry_at = None;
                }
            }
        }
        self.prune();
    }

    fn prune(&mut self) {
        // Durante uma operação, o resultado ainda precisa encontrar a track.
        if !self.is_busy() {
            self.tracks.retain(|_, t| t.desired || t.mid.is_some());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec(n: &str) -> RemoteTrackSpec {
        RemoteTrackSpec {
            publisher_session_id: format!("s{n}"),
            track_name: format!("t{n}"),
        }
    }

    fn result(n: &str, mid: Option<&str>, error: Option<&str>) -> SubscribedTrackResult {
        SubscribedTrackResult {
            publisher_session_id: format!("s{n}"),
            track_name: format!("t{n}"),
            mid: mid.map(Into::into),
            error_code: error.map(Into::into),
            error_description: None,
        }
    }

    #[test]
    fn operations_never_overlap() {
        let now = Instant::now();
        let mut q = NegotiationQueue::default();
        q.set_desired(&[spec("1")]);
        assert_eq!(
            q.next_operation(now),
            Some(Operation::Subscribe(vec![spec("1")]))
        );

        // Um segundo peer chega e o primeiro sai durante a negociação.
        q.set_desired(&[spec("2")]);
        assert_eq!(q.next_operation(now), None);
        assert!(
            q.apply_subscribe(&[result("1", Some("5"), None)], now)
                .is_empty()
        );
        assert_eq!(q.next_operation(now), None, "falta o renegotiate");
        q.finish();

        assert_eq!(
            q.next_operation(now),
            Some(Operation::Close(vec!["5".into()]))
        );
        assert_eq!(q.next_operation(now), None);
        q.finish();
        assert_eq!(
            q.next_operation(now),
            Some(Operation::Subscribe(vec![spec("2")]))
        );
    }

    #[test]
    fn per_track_error_is_retried_without_affecting_the_others() {
        let now = Instant::now();
        let mut q = NegotiationQueue::default();
        q.set_desired(&[spec("1"), spec("2")]);
        q.next_operation(now).unwrap();
        let failures = q.apply_subscribe(
            &[
                result("1", Some("1"), None),
                result("2", None, Some("not_found")),
            ],
            now,
        );
        q.finish();
        assert_eq!(failures.len(), 1);
        assert_eq!(failures[0].error_code, "not_found");
        assert_eq!(q.active_count(), 1);

        assert_eq!(q.next_operation(now), None);
        let retry = q.next_retry().unwrap();
        assert_eq!(
            q.next_operation(retry),
            Some(Operation::Subscribe(vec![spec("2")]))
        );
    }

    #[test]
    fn anonymous_errors_match_by_position() {
        let now = Instant::now();
        let mut q = NegotiationQueue::default();
        q.set_desired(&[spec("1")]);
        q.next_operation(now).unwrap();
        let mut r = result("1", None, Some("boom"));
        r.publisher_session_id.clear();
        r.track_name.clear();
        assert_eq!(q.apply_subscribe(&[r], now)[0].error_code, "boom");
    }

    #[test]
    fn publisher_ready_skips_backoff() {
        let now = Instant::now();
        let mut q = NegotiationQueue::default();
        q.set_desired(&[spec("1")]);
        q.next_operation(now).unwrap();
        q.fail(now);
        assert_eq!(q.next_operation(now), None);
        q.retry_now(&spec("1"));
        assert!(q.next_operation(now).is_some());
    }

    #[test]
    fn close_gives_up_eventually() {
        let mut now = Instant::now();
        let mut q = NegotiationQueue::default();
        q.set_desired(&[spec("1")]);
        q.next_operation(now).unwrap();
        q.apply_subscribe(&[result("1", Some("1"), None)], now);
        q.finish();
        q.set_desired(&[]);
        for _ in 0..MAX_CLOSE_ATTEMPTS {
            assert!(matches!(q.next_operation(now), Some(Operation::Close(_))));
            q.fail(now);
            now += Duration::from_secs(60);
        }
        assert_eq!(q.next_operation(now), None);
        assert_eq!(q.active_count(), 0);
    }
}
