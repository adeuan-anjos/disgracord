//! Bips curtos sintetizados em memória; nenhum arquivo de som externo.

use std::f32::consts::{PI, TAU};

use crate::SAMPLE_RATE;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Chime {
    Mute,
    Unmute,
    Deafen,
    Undeafen,
    PeerJoined,
    PeerLeft,
}

impl Chime {
    pub const ALL: [Self; 6] = [
        Self::Mute,
        Self::Unmute,
        Self::Deafen,
        Self::Undeafen,
        Self::PeerJoined,
        Self::PeerLeft,
    ];

    /// Notas em Hz e duração total em ms. Subir = ligar, descer = desligar.
    fn score(self) -> (&'static [f32], u32) {
        match self {
            Self::Mute => (&[587.3, 440.0], 90),
            Self::Unmute => (&[440.0, 587.3], 90),
            Self::Deafen => (&[587.3, 440.0, 329.6], 130),
            Self::Undeafen => (&[329.6, 440.0, 587.3], 130),
            Self::PeerJoined => (&[523.3, 784.0], 140),
            Self::PeerLeft => (&[784.0, 523.3], 140),
        }
    }
}

const LEVEL: f32 = 0.18;
const FADE_MS: u32 = 8;
const MAX_VOICES: usize = 4;

fn synthesize(chime: Chime) -> Box<[f32]> {
    let (notes, duration_ms) = chime.score();
    let total = (SAMPLE_RATE * duration_ms / 1000) as usize;
    let fade = (SAMPLE_RATE * FADE_MS / 1000) as usize;
    let mut phase = 0.0f32;
    (0..total)
        .map(|i| {
            // Fase contínua entre notas: trocar de frequência não estala.
            phase = (phase + TAU * notes[i * notes.len() / total] / SAMPLE_RATE as f32) % TAU;
            let edge = i.min(total - 1 - i).min(fade) as f32 / fade as f32;
            let envelope = 0.5 - 0.5 * (PI * edge).cos();
            LEVEL * envelope * (phase.sin() + 0.2 * (2.0 * phase).sin())
        })
        .collect()
}

/// Toca até quatro bips sobrepostos, sem alocar depois de criado.
pub struct ChimePlayer {
    bank: [Box<[f32]>; Chime::ALL.len()],
    voices: [Option<(Chime, usize)>; MAX_VOICES],
}

impl Default for ChimePlayer {
    fn default() -> Self {
        Self {
            bank: Chime::ALL.map(synthesize),
            voices: [None; MAX_VOICES],
        }
    }
}

impl ChimePlayer {
    /// Com todas as vozes ocupadas o bip é ignorado: quem aperta a tecla tão
    /// rápido já está ouvindo os anteriores.
    pub fn play(&mut self, chime: Chime) {
        if let Some(slot) = self.voices.iter_mut().find(|v| v.is_none()) {
            *slot = Some((chime, 0));
        }
    }

    pub fn mix_into(&mut self, out: &mut [f32]) {
        for voice in &mut self.voices {
            let Some((chime, position)) = voice else {
                continue;
            };
            let rest = &self.bank[*chime as usize][*position..];
            for (o, s) in out.iter_mut().zip(rest) {
                *o += s;
            }
            *position += out.len().min(rest.len());
            if rest.len() <= out.len() {
                *voice = None;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chimes_are_short_quiet_and_fade_at_both_ends() {
        for chime in Chime::ALL {
            let pcm = synthesize(chime);
            let ms = pcm.len() as u32 * 1000 / SAMPLE_RATE;
            assert!((80..=140).contains(&ms), "{chime:?}: {ms} ms");
            assert!(pcm[0].abs() < 1e-3 && pcm[pcm.len() - 1].abs() < 1e-3);
            let peak = pcm.iter().fold(0.0f32, |m, s| m.max(s.abs()));
            assert!((0.1..0.3).contains(&peak), "{chime:?}: {peak}");
        }
    }

    #[test]
    fn player_finishes_and_frees_the_voice() {
        let mut player = ChimePlayer::default();
        player.play(Chime::Mute);
        let mut energy = 0.0;
        for _ in 0..10 {
            let mut out = [0.0; 960];
            player.mix_into(&mut out);
            energy += out.iter().map(|s| s * s).sum::<f32>();
        }
        assert!(energy > 1.0);
        assert!(player.voices.iter().all(Option::is_none));
    }
}
