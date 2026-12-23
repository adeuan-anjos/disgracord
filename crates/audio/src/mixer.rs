//! Mixagem dos participantes e dos bips, com limiter na saída.

use crate::FRAME_SAMPLES;
use crate::chimes::{Chime, ChimePlayer};
use crate::dsp::{rms, soft_limit};
use crate::jitter::{JitterStats, ParticipantJitterBuffer};

/// Identificador escolhido por quem usa o mixer (ex.: hash do `user_id`).
pub type ParticipantId = u64;

const MAX_VOLUME: f32 = 2.0;
/// Queda do nível por frame de 20 ms: sobe na hora e desce suave.
const LEVEL_RELEASE: f32 = 0.8;

struct Participant {
    id: ParticipantId,
    jitter: ParticipantJitterBuffer,
    volume: f32,
    muted: bool,
    /// Ganho no fim do frame anterior, para que mudanças virem rampa.
    applied_gain: f32,
    level: f32,
}

#[derive(Default)]
pub struct Mixer {
    participants: Vec<Participant>,
    chimes: ChimePlayer,
    deafened: bool,
}

impl Mixer {
    pub fn new() -> Self {
        Self::default()
    }

    /// Sem efeito se o participante já existe. Aloca: não chame a cada frame.
    pub fn add_participant(&mut self, id: ParticipantId) -> Result<(), opus::Error> {
        if self.find(id).is_none() {
            self.participants.push(Participant {
                id,
                jitter: ParticipantJitterBuffer::new()?,
                volume: 1.0,
                muted: false,
                applied_gain: 1.0,
                level: 0.0,
            });
        }
        Ok(())
    }

    pub fn remove_participant(&mut self, id: ParticipantId) {
        self.participants.retain(|p| p.id != id);
    }

    /// Volume individual, limitado a `0.0..=2.0`.
    pub fn set_volume(&mut self, id: ParticipantId, volume: f32) {
        if let Some(p) = self.find(id)
            && volume.is_finite()
        {
            p.volume = volume.clamp(0.0, MAX_VOLUME);
        }
    }

    /// Silencia o participante só para este usuário.
    pub fn set_local_mute(&mut self, id: ParticipantId, muted: bool) {
        if let Some(p) = self.find(id) {
            p.muted = muted;
        }
    }

    pub fn set_deafened(&mut self, deafened: bool) {
        self.deafened = deafened;
    }

    pub fn play_chime(&mut self, chime: Chime) {
        self.chimes.play(chime);
    }

    /// Pacotes de participantes desconhecidos são ignorados.
    pub fn push_packet(
        &mut self,
        id: ParticipantId,
        seq: u16,
        timestamp: u32,
        payload: &[u8],
        arrival_us: u64,
    ) {
        if let Some(p) = self.find(id) {
            p.jitter.push(seq, timestamp, payload, arrival_us);
        }
    }

    pub fn jitter(&self, id: ParticipantId) -> Option<&ParticipantJitterBuffer> {
        self.participants
            .iter()
            .find(|p| p.id == id)
            .map(|p| &p.jitter)
    }

    pub fn stats(&self, id: ParticipantId) -> Option<JitterStats> {
        self.jitter(id).map(ParticipantJitterBuffer::stats)
    }

    /// Nível RMS da voz, em `0.0..=1.0`, antes do volume individual.
    ///
    /// Zero sem áudio, com o participante silenciado ou com deafen.
    pub fn peer_level(&self, id: ParticipantId) -> f32 {
        self.participants
            .iter()
            .find(|p| p.id == id)
            .map_or(0.0, |p| p.level)
    }

    /// Mixa os próximos 20 ms em mono.
    pub fn mix(&mut self, out: &mut [f32; FRAME_SAMPLES]) {
        out.fill(0.0);
        for p in &mut self.participants {
            // Silenciados também são consumidos: a fila deles não pode crescer.
            let mut pcm = [0.0; FRAME_SAMPLES];
            let audible = p.jitter.pull(&mut pcm);
            let silenced = self.deafened || p.muted;
            let target = if silenced { 0.0 } else { p.volume };
            p.level = if audible && !silenced {
                rms(&pcm).max(p.level * LEVEL_RELEASE).min(1.0)
            } else {
                0.0
            };
            let start = std::mem::replace(&mut p.applied_gain, target);
            if !audible || (start == 0.0 && target == 0.0) {
                continue;
            }
            let slope = (target - start) / FRAME_SAMPLES as f32;
            for (i, (o, s)) in out.iter_mut().zip(&pcm).enumerate() {
                *o += s * (start + slope * (i + 1) as f32);
            }
        }
        // Os bips tocam mesmo com deafen: são eles que confirmam a tecla.
        self.chimes.mix_into(out);
        for s in out {
            *s = soft_limit(*s);
        }
    }

    fn find(&mut self, id: ParticipantId) -> Option<&mut Participant> {
        self.participants.iter_mut().find(|p| p.id == id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codec::{DEFAULT_BITRATE, MAX_PACKET_BYTES, VoiceEncoder};
    use crate::sim::SpeechSynth;

    /// Toca 100 frames de fala de `voices` participantes e devolve o RMS final.
    fn play(voices: u64, configure: impl Fn(&mut Mixer)) -> (f32, f32) {
        let mut mixer = Mixer::new();
        let mut sources: Vec<_> = (0..voices)
            .map(|id| {
                mixer.add_participant(id).unwrap();
                (
                    SpeechSynth::new(120.0, 1),
                    VoiceEncoder::new(DEFAULT_BITRATE).unwrap(),
                )
            })
            .collect();
        configure(&mut mixer);
        let mut buf = [0; MAX_PACKET_BYTES];
        let (mut energy, mut peak) = (0.0, 0.0f32);
        for i in 0..100u32 {
            for (id, (synth, encoder)) in sources.iter_mut().enumerate() {
                let mut pcm = [0.0; FRAME_SAMPLES];
                synth.fill(&mut pcm, true);
                let packet = encoder.encode(&pcm, &mut buf).unwrap().unwrap();
                mixer.push_packet(id as u64, i as u16, i * 960, packet, u64::from(i) * 20_000);
            }
            let mut out = [0.0; FRAME_SAMPLES];
            mixer.mix(&mut out);
            if i >= 10 {
                energy += rms(&out);
                peak = out.iter().fold(peak, |m, s| m.max(s.abs()));
            }
        }
        (energy / 90.0, peak)
    }

    #[test]
    fn volume_local_mute_and_deafen() {
        let (full, _) = play(1, |_| {});
        assert!(full > 0.01);
        let (half, _) = play(1, |m| m.set_volume(0, 0.5));
        assert!((half / full - 0.5).abs() < 0.05, "{half} / {full}");
        assert_eq!(play(1, |m| m.set_local_mute(0, true)).0, 0.0);
        assert_eq!(play(3, |m| m.set_deafened(true)).0, 0.0);
    }

    #[test]
    fn peer_level_follows_the_voice_and_ignores_volume() {
        let mut mixer = Mixer::new();
        mixer.add_participant(1).unwrap();
        mixer.add_participant(2).unwrap();
        let mut encoder = VoiceEncoder::new(DEFAULT_BITRATE).unwrap();
        let mut buf = [0; MAX_PACKET_BYTES];
        let mut out = [0.0; FRAME_SAMPLES];
        // Seno de 200 Hz com RMS de 0,2: exatamente 4 ciclos por frame.
        let pcm: [f32; FRAME_SAMPLES] = std::array::from_fn(|i| {
            let phase = std::f32::consts::TAU * 200.0 * i as f32 / 48_000.0;
            0.2 * std::f32::consts::SQRT_2 * phase.sin()
        });
        let mut speak = |mixer: &mut Mixer, frames: std::ops::Range<u32>| {
            for i in frames {
                let packet = encoder.encode(&pcm, &mut buf).unwrap().unwrap();
                mixer.push_packet(1, i as u16, i * 960, packet, u64::from(i) * 20_000);
                mixer.mix(&mut out);
            }
        };

        speak(&mut mixer, 0..50);
        let level = mixer.peer_level(1);
        assert!((level - 0.2).abs() < 0.05, "{level}");
        assert_eq!((mixer.peer_level(2), mixer.peer_level(99)), (0.0, 0.0));

        mixer.set_volume(1, 0.0);
        speak(&mut mixer, 50..60);
        assert!((mixer.peer_level(1) - level).abs() < 0.05);

        mixer.set_local_mute(1, true);
        speak(&mut mixer, 60..61);
        assert_eq!(mixer.peer_level(1), 0.0);
        mixer.set_local_mute(1, false);
        mixer.set_deafened(true);
        speak(&mut mixer, 61..62);
        assert_eq!(mixer.peer_level(1), 0.0);
        mixer.set_deafened(false);
        speak(&mut mixer, 62..70);
        assert!(mixer.peer_level(1) > 0.1);

        // Quem para de falar volta a zero.
        for _ in 0..50 {
            mixer.mix(&mut [0.0; FRAME_SAMPLES]);
        }
        assert_eq!(mixer.peer_level(1), 0.0);
    }

    #[test]
    fn many_loud_voices_never_clip() {
        let (_, peak) = play(8, |m| (0..8).for_each(|id| m.set_volume(id, 2.0)));
        assert!((0.85..=1.0).contains(&peak), "{peak}");
    }

    #[test]
    fn chimes_are_audible_while_deafened() {
        for chime in Chime::ALL {
            let mut mixer = Mixer::new();
            mixer.set_deafened(true);
            mixer.play_chime(chime);
            let mut level = 0.0f32;
            for _ in 0..10 {
                let mut out = [0.0; FRAME_SAMPLES];
                mixer.mix(&mut out);
                level = level.max(rms(&out));
            }
            assert!(level > 0.01, "{chime:?}: {level}");
        }
    }
}
