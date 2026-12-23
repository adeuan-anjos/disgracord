//! Estado de mute, deafen e push-to-talk, compartilhável entre threads.

use std::sync::atomic::{AtomicU8, Ordering};

const MUTED: u8 = 1 << 0;
const DEAFENED: u8 = 1 << 1;
const WAS_MUTED: u8 = 1 << 2;
const PTT_MODE: u8 = 1 << 3;
const PTT_HELD: u8 = 1 << 4;

/// Um único byte atômico: as threads de áudio leem sem travar.
#[derive(Debug, Default)]
pub struct VoiceControls(AtomicU8);

impl VoiceControls {
    pub fn new() -> Self {
        Self::default()
    }

    fn has(&self, bit: u8) -> bool {
        self.0.load(Ordering::Acquire) & bit != 0
    }

    fn update(&self, f: impl Fn(u8) -> u8) -> u8 {
        let mut current = self.0.load(Ordering::Acquire);
        loop {
            let next = f(current);
            match self
                .0
                .compare_exchange_weak(current, next, Ordering::AcqRel, Ordering::Acquire)
            {
                Ok(_) => return next,
                Err(actual) => current = actual,
            }
        }
    }

    pub fn muted(&self) -> bool {
        self.has(MUTED)
    }

    pub fn deafened(&self) -> bool {
        self.has(DEAFENED)
    }

    /// O microfone só pode ser codificado quando isto é verdadeiro.
    pub fn may_transmit(&self) -> bool {
        let state = self.0.load(Ordering::Acquire);
        state & (MUTED | DEAFENED) == 0 && (state & PTT_MODE == 0 || state & PTT_HELD != 0)
    }

    /// Desmutar com deafen ativo também desfaz o deafen: falar sem ouvir
    /// ninguém nunca é o que a pessoa quer.
    pub fn set_muted(&self, muted: bool) {
        self.update(|s| {
            if muted {
                s | MUTED
            } else {
                s & !(MUTED | DEAFENED | WAS_MUTED)
            }
        });
    }

    /// Devolve o novo estado do mute.
    pub fn toggle_mute(&self) -> bool {
        self.update(|s| {
            if s & MUTED == 0 {
                s | MUTED
            } else {
                s & !(MUTED | DEAFENED | WAS_MUTED)
            }
        }) & MUTED
            != 0
    }

    pub fn set_deafened(&self, deafened: bool) {
        self.update(|s| Self::with_deafen(s, deafened));
    }

    /// Devolve o novo estado do deafen.
    pub fn toggle_deafen(&self) -> bool {
        self.update(|s| Self::with_deafen(s, s & DEAFENED == 0)) & DEAFENED != 0
    }

    fn with_deafen(state: u8, deafened: bool) -> u8 {
        match (state & DEAFENED != 0, deafened) {
            (false, true) => {
                let was_muted = if state & MUTED != 0 { WAS_MUTED } else { 0 };
                (state & !WAS_MUTED) | DEAFENED | MUTED | was_muted
            }
            (true, false) => {
                let muted = if state & WAS_MUTED != 0 { MUTED } else { 0 };
                (state & !(DEAFENED | MUTED | WAS_MUTED)) | muted
            }
            _ => state,
        }
    }

    pub fn set_push_to_talk_mode(&self, enabled: bool) {
        self.update(|s| {
            if enabled {
                s | PTT_MODE
            } else {
                s & !(PTT_MODE | PTT_HELD)
            }
        });
    }

    pub fn set_push_to_talk_held(&self, held: bool) {
        self.update(|s| if held { s | PTT_HELD } else { s & !PTT_HELD });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deafen_forces_mute_and_restores_previous_state() {
        for initially_muted in [false, true] {
            let c = VoiceControls::new();
            c.set_muted(initially_muted);
            assert!(c.toggle_deafen());
            assert!(c.muted() && c.deafened() && !c.may_transmit());
            // Repetir o comando não pode sobrescrever o estado salvo.
            c.set_deafened(true);
            assert!(!c.toggle_deafen());
            assert_eq!(c.muted(), initially_muted);
            assert_eq!(c.may_transmit(), !initially_muted);
        }
    }

    #[test]
    fn unmuting_while_deafened_also_undeafens() {
        let c = VoiceControls::new();
        c.set_deafened(true);
        assert!(!c.toggle_mute());
        assert!(!c.deafened() && c.may_transmit());
    }

    #[test]
    fn push_to_talk_gates_transmission_but_never_overrides_mute() {
        let c = VoiceControls::new();
        c.set_push_to_talk_mode(true);
        assert!(!c.may_transmit());
        c.set_push_to_talk_held(true);
        assert!(c.may_transmit());
        c.set_muted(true);
        assert!(!c.may_transmit());
    }
}
