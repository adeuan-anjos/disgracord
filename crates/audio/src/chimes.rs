//! Efeitos sonoros da chamada, embutidos no executável.
//!
//! São sons originais do projeto, sob licença MIT: ver
//! `assets/sounds/ATTRIBUTION.md`.

use crate::SAMPLE_RATE;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Chime {
    Mute,
    Unmute,
    Deafen,
    Undeafen,
    /// Você entrou na chamada.
    SelfJoined,
    /// Você saiu da chamada.
    SelfLeft,
    PeerJoined,
    PeerLeft,
}

macro_rules! sound {
    ($name:literal) => {
        include_bytes!(concat!("../../../assets/sounds/", $name, ".wav"))
    };
}

impl Chime {
    /// Na ordem das variantes: o banco é indexado por elas.
    pub const ALL: [Self; 8] = [
        Self::Mute,
        Self::Unmute,
        Self::Deafen,
        Self::Undeafen,
        Self::SelfJoined,
        Self::SelfLeft,
        Self::PeerJoined,
        Self::PeerLeft,
    ];

    fn wav(self) -> &'static [u8] {
        match self {
            Self::Mute => sound!("mute"),
            Self::Unmute => sound!("unmute"),
            Self::Deafen => sound!("deafen"),
            Self::Undeafen => sound!("undeafen"),
            Self::SelfJoined => sound!("join"),
            Self::SelfLeft => sound!("leave"),
            Self::PeerJoined => sound!("peer_join"),
            Self::PeerLeft => sound!("peer_leave"),
        }
    }

    /// Complementa o nível de cada arquivo: mudo e desmudo já vêm mais baixos,
    /// por isso não são atenuados. Os sons dos amigos são os mais discretos.
    fn gain(self) -> f32 {
        match self {
            Self::Mute | Self::Unmute => 1.0,
            Self::Deafen | Self::Undeafen | Self::SelfJoined | Self::SelfLeft => 0.5,
            Self::PeerJoined | Self::PeerLeft => 0.4,
        }
    }
}

const MAX_VOICES: usize = 4;

/// Decodifica um WAV PCM de 16 bits, mono, na taxa do pipeline.
fn decode_wav(bytes: &[u8]) -> Result<Vec<f32>, &'static str> {
    let u16_at = |b: &[u8], at: usize| u16::from_le_bytes([b[at], b[at + 1]]);
    let u32_at = |b: &[u8], at: usize| u32::from_le_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]]);

    if bytes.len() < 12 || &bytes[..4] != b"RIFF" || &bytes[8..12] != b"WAVE" {
        return Err("não é RIFF/WAVE");
    }
    let mut rest = &bytes[12..];
    let mut format_ok = false;
    while rest.len() >= 8 {
        let size = u32_at(rest, 4) as usize;
        let chunk = rest[8..].get(..size).ok_or("chunk truncado")?;
        match &rest[..4] {
            b"fmt " => {
                if size < 16 {
                    return Err("chunk fmt curto demais");
                }
                let (codec, channels, bits) =
                    (u16_at(chunk, 0), u16_at(chunk, 2), u16_at(chunk, 14));
                if (codec, channels, u32_at(chunk, 4), bits) != (1, 1, SAMPLE_RATE, 16) {
                    return Err("o formato deve ser PCM de 16 bits, mono, 48 kHz");
                }
                format_ok = true;
            }
            b"data" if format_ok => {
                return Ok(chunk
                    .as_chunks()
                    .0
                    .iter()
                    .map(|s| f32::from(i16::from_le_bytes(*s)) / 32_768.0)
                    .collect());
            }
            _ => {}
        }
        // Chunks de tamanho ímpar têm um byte de preenchimento.
        rest = rest.get(8 + size + size % 2..).unwrap_or_default();
    }
    Err("sem fmt seguido de data")
}

fn load(chime: Chime) -> Box<[f32]> {
    let mut pcm = decode_wav(chime.wav()).expect("os WAVs embutidos são validados nos testes");
    for s in &mut pcm {
        *s *= chime.gain();
    }
    pcm.into()
}

/// Toca até quatro sons sobrepostos, sem alocar depois de criado.
pub struct ChimePlayer {
    bank: [Box<[f32]>; Chime::ALL.len()],
    voices: [Option<(Chime, usize)>; MAX_VOICES],
}

impl Default for ChimePlayer {
    fn default() -> Self {
        Self {
            bank: Chime::ALL.map(load),
            voices: [None; MAX_VOICES],
        }
    }
}

impl ChimePlayer {
    /// Com todas as vozes ocupadas o som é ignorado: quem aperta a tecla tão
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
    fn embedded_sounds_are_short_level_and_end_in_silence() {
        for (i, chime) in Chime::ALL.into_iter().enumerate() {
            assert_eq!(chime as usize, i);
            let pcm = decode_wav(chime.wav()).unwrap();
            let ms = pcm.len() as u32 * 1000 / SAMPLE_RATE;
            assert!((80..=450).contains(&ms), "{chime:?}: {ms} ms");
            assert!(pcm[0].abs() < 1e-3 && pcm[pcm.len() - 1].abs() < 1e-3);
            let peak = pcm.iter().fold(0.0f32, |m, s| m.max(s.abs()));
            assert!((0.25..=0.85).contains(&peak), "{chime:?}: {peak}");
            let played = peak * chime.gain();
            assert!(played <= 0.55, "{chime:?}: {played} com ganho");
        }
    }

    #[test]
    fn decoder_skips_extra_chunks_and_rejects_other_formats() {
        let wav = |rate: u32, channels: u16| {
            let mut b = b"RIFF\0\0\0\0WAVELIST\x03\0\0\0abc\0fmt \x10\0\0\0\x01\0".to_vec();
            b.extend(channels.to_le_bytes());
            b.extend(rate.to_le_bytes());
            b.extend([0; 6]);
            b.extend(16u16.to_le_bytes());
            b.extend(b"data\x04\0\0\0\x00\x40\x00\x80");
            b
        };
        let good = wav(48_000, 1);
        assert_eq!(decode_wav(&good).unwrap(), [0.5, -1.0]);
        assert!(decode_wav(&wav(44_100, 1)).is_err());
        assert!(decode_wav(&wav(48_000, 2)).is_err());
        for len in 0..good.len() {
            assert!(decode_wav(&good[..len]).is_err(), "{len} bytes");
        }
    }

    #[test]
    fn player_finishes_every_sound_and_frees_the_voice() {
        for chime in Chime::ALL {
            let mut player = ChimePlayer::default();
            player.play(chime);
            let mut energy = 0.0;
            for _ in 0..25 {
                let mut out = [0.0; 960];
                player.mix_into(&mut out);
                energy += out.iter().map(|s| s * s).sum::<f32>();
            }
            assert!(energy > 1.0, "{chime:?}: {energy}");
            assert!(player.voices.iter().all(Option::is_none), "{chime:?}");
        }
    }
}
