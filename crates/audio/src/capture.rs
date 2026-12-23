//! Pipeline do microfone: ganho → limiter → supressão de ruído → gate → Opus.

use nnnoiseless::DenoiseState;

use crate::codec::{DEFAULT_BITRATE, MAX_PACKET_BYTES, VoiceEncoder};
use crate::dsp::{rms, soft_limit};
use crate::{BLOCK_SAMPLES, FRAME_SAMPLES};

/// `nnnoiseless` espera amostras na escala de PCM de 16 bits.
const PCM16_SCALE: f32 = 32_768.0;
const PRE_ROLL_BLOCKS: usize = 5;
const HANGOVER_BLOCKS: u32 = 30;
/// Frames de silêncio enviados antes de poder atrasar a linha do tempo: depois
/// deles quem recebe já ouve silêncio e não confunde o buraco com perda.
const SETTLED_SILENCE_FRAMES: u32 = 3;
/// Blocos de silêncio que cobrem todo o histórico interno do denoiser (36 ms).
const DENOISER_FLUSH_BLOCKS: usize = 5;
/// Rampa de 5 ms ao abrir e fechar o gate.
const GATE_FADE: usize = 240;

type Block = [f32; BLOCK_SAMPLES];

#[derive(Clone, Copy, Debug)]
pub struct CaptureConfig {
    /// Ganho manual, limitado a `0.0..=2.0`.
    pub gain: f32,
    pub denoise: bool,
    /// Com o gate desligado o microfone transmite o tempo todo.
    pub gate: bool,
    /// Probabilidade de voz que abre o gate (com `denoise`).
    pub vad_threshold: f32,
    /// RMS que abre o gate (sem `denoise`).
    pub rms_threshold: f32,
    pub bitrate: i32,
}

impl Default for CaptureConfig {
    fn default() -> Self {
        Self {
            gain: 1.0,
            denoise: true,
            gate: true,
            vad_threshold: 0.5,
            rms_threshold: 0.01,
            bitrate: DEFAULT_BITRATE,
        }
    }
}

/// Pacote pronto para RTP. Frames em DTX não geram pacote, então `seq` deve
/// avançar 1 por pacote e o timestamp seguir `frame_index`.
#[derive(Clone, Copy, Debug)]
pub struct EncodedFrame<'a> {
    pub payload: &'a [u8],
    /// Posição do frame na linha do tempo da captura.
    pub frame_index: u64,
    /// Primeiro frame de fala após silêncio (RFC 7587 §4.2).
    pub marker: bool,
}

impl EncodedFrame<'_> {
    pub fn timestamp_offset(&self) -> u32 {
        (self.frame_index as u32).wrapping_mul(FRAME_SAMPLES as u32)
    }
}

pub struct CapturePipeline {
    config: CaptureConfig,
    denoiser: Box<DenoiseState<'static>>,
    framer: Framer,
    pre_roll: PreRoll,
    /// Blocos capturados e ainda não codificados. O gate fechado acumula
    /// `PRE_ROLL_BLOCKS`, para que a rajada do pre-roll caia na posição real
    /// da linha do tempo. Fica negativo se a fala volta antes disso.
    lag_blocks: i64,
    open: bool,
    hangover: u32,
    was_muted: bool,
    vad: f32,
}

impl CapturePipeline {
    pub fn new(config: CaptureConfig) -> Result<Self, opus::Error> {
        Ok(Self {
            config,
            denoiser: DenoiseState::new(),
            framer: Framer::new(config.bitrate)?,
            pre_roll: PreRoll::default(),
            lag_blocks: 0,
            open: false,
            hangover: 0,
            was_muted: false,
            vad: 0.0,
        })
    }

    pub fn set_gain(&mut self, gain: f32) {
        self.config.gain = gain;
    }

    pub fn set_denoise(&mut self, enabled: bool) {
        if enabled && !self.config.denoise {
            self.flush_denoiser();
        }
        self.config.denoise = enabled;
    }

    /// Última probabilidade de voz (0 sem `denoise`).
    pub fn vad(&self) -> f32 {
        self.vad
    }

    pub fn gate_open(&self) -> bool {
        self.open
    }

    /// Processa 10 ms do microfone e chama `emit` para cada pacote produzido.
    ///
    /// Com `may_transmit` falso o conteúdo de `mic` nem é lido: só silêncio
    /// digital chega ao encoder, que mantém a track viva a cada 400 ms.
    ///
    /// `aec_reference` é o áudio que está saindo nos alto-falantes, reservado
    /// para um cancelador de eco futuro; hoje não tem efeito.
    pub fn process_block(
        &mut self,
        mic: &Block,
        aec_reference: Option<&[f32]>,
        may_transmit: bool,
        mut emit: impl FnMut(EncodedFrame<'_>),
    ) -> Result<(), opus::Error> {
        let _ = aec_reference;
        self.lag_blocks += 1;

        let mut block = [0.0; BLOCK_SAMPLES];
        let voice = if may_transmit {
            self.was_muted = false;
            self.condition(mic, &mut block)
        } else {
            if !self.was_muted {
                self.discard_microphone_audio();
            }
            false
        };

        if voice {
            self.hangover = HANGOVER_BLOCKS;
            if !self.open {
                self.open = true;
                // Um gate que pisca não pode adiantar a linha do tempo sem fim.
                let budget = (self.lag_blocks + PRE_ROLL_BLOCKS as i64).max(0) as usize;
                while self.pre_roll.len > budget {
                    self.pre_roll.pop();
                }
                self.pre_roll.fade_in_oldest();
                while let Some(old) = self.pre_roll.pop() {
                    self.lag_blocks -= 1;
                    self.framer.push(&old, true, &mut emit)?;
                }
            }
        } else if self.open {
            self.hangover -= 1;
            if self.hangover == 0 {
                self.open = false;
                fade_out(&mut block);
                self.lag_blocks -= 1;
                return self.framer.push(&block, true, &mut emit);
            }
        }

        if self.open {
            self.lag_blocks -= 1;
            return self.framer.push(&block, true, &mut emit);
        }

        self.pre_roll.push(&block);
        if self.framer.silent_frames < SETTLED_SILENCE_FRAMES
            || self.lag_blocks > PRE_ROLL_BLOCKS as i64
        {
            self.lag_blocks -= 1;
            self.framer.push(&[0.0; BLOCK_SAMPLES], false, &mut emit)?;
        }
        Ok(())
    }

    /// Ganho, limiter e denoise. Devolve se há voz no bloco.
    fn condition(&mut self, mic: &Block, out: &mut Block) -> bool {
        let gain = self.config.gain.clamp(0.0, 2.0);
        for (o, s) in out.iter_mut().zip(mic) {
            *o = soft_limit(s * gain);
        }
        self.vad = 0.0;
        let voice = if self.config.denoise {
            self.vad = denoise_block(&mut self.denoiser, out);
            self.vad >= self.config.vad_threshold
        } else {
            rms(out) >= self.config.rms_threshold
        };
        voice || !self.config.gate
    }

    /// Apaga todo áudio do microfone ainda não codificado.
    fn discard_microphone_audio(&mut self) {
        self.was_muted = true;
        self.open = false;
        self.hangover = 0;
        self.vad = 0.0;
        self.pre_roll.clear();
        self.framer.pcm.fill(0.0);
        self.flush_denoiser();
    }

    fn flush_denoiser(&mut self) {
        for _ in 0..DENOISER_FLUSH_BLOCKS {
            denoise_block(&mut self.denoiser, &mut [0.0; BLOCK_SAMPLES]);
        }
    }
}

/// Denoise no lugar, com a conversão de escala obrigatória. Devolve o VAD.
fn denoise_block(state: &mut DenoiseState<'static>, block: &mut Block) -> f32 {
    let scaled = block.map(|s| s * PCM16_SCALE);
    let vad = state.process_frame(block, &scaled);
    for s in block.iter_mut() {
        *s /= PCM16_SCALE;
    }
    vad
}

fn fade_in(block: &mut Block) {
    for (i, s) in block[..GATE_FADE].iter_mut().enumerate() {
        *s *= i as f32 / GATE_FADE as f32;
    }
}

fn fade_out(block: &mut Block) {
    for (i, s) in block[BLOCK_SAMPLES - GATE_FADE..].iter_mut().enumerate() {
        *s *= 1.0 - (i + 1) as f32 / GATE_FADE as f32;
    }
}

/// Fila circular com os últimos 50 ms antes de o gate abrir.
struct PreRoll {
    blocks: [Block; PRE_ROLL_BLOCKS],
    head: usize,
    len: usize,
}

impl Default for PreRoll {
    fn default() -> Self {
        Self {
            blocks: [[0.0; BLOCK_SAMPLES]; PRE_ROLL_BLOCKS],
            head: 0,
            len: 0,
        }
    }
}

impl PreRoll {
    fn push(&mut self, block: &Block) {
        if self.len == PRE_ROLL_BLOCKS {
            self.pop();
        }
        self.blocks[(self.head + self.len) % PRE_ROLL_BLOCKS] = *block;
        self.len += 1;
    }

    fn pop(&mut self) -> Option<Block> {
        if self.len == 0 {
            return None;
        }
        let block = self.blocks[self.head];
        self.head = (self.head + 1) % PRE_ROLL_BLOCKS;
        self.len -= 1;
        Some(block)
    }

    fn fade_in_oldest(&mut self) {
        if self.len > 0 {
            fade_in(&mut self.blocks[self.head]);
        }
    }

    fn clear(&mut self) {
        *self = Self::default();
    }
}

/// Junta blocos de 10 ms em frames de 20 ms e codifica.
struct Framer {
    encoder: VoiceEncoder,
    pcm: [f32; FRAME_SAMPLES],
    half_full: bool,
    voiced: bool,
    last_voiced: bool,
    /// Frames seguidos de silêncio digital já codificados.
    silent_frames: u32,
    next_frame: u64,
    packet: [u8; MAX_PACKET_BYTES],
}

impl Framer {
    fn new(bitrate: i32) -> Result<Self, opus::Error> {
        Ok(Self {
            encoder: VoiceEncoder::new(bitrate)?,
            pcm: [0.0; FRAME_SAMPLES],
            half_full: false,
            voiced: false,
            last_voiced: false,
            silent_frames: SETTLED_SILENCE_FRAMES,
            next_frame: 0,
            packet: [0; MAX_PACKET_BYTES],
        })
    }

    fn push(
        &mut self,
        block: &Block,
        voiced: bool,
        emit: &mut impl FnMut(EncodedFrame<'_>),
    ) -> Result<(), opus::Error> {
        let offset = if self.half_full { BLOCK_SAMPLES } else { 0 };
        self.pcm[offset..offset + BLOCK_SAMPLES].copy_from_slice(block);
        self.voiced |= voiced;
        self.half_full = !self.half_full;
        if self.half_full {
            return Ok(());
        }

        let voiced = std::mem::take(&mut self.voiced);
        self.silent_frames = if voiced {
            0
        } else {
            self.silent_frames.saturating_add(1)
        };
        let marker = voiced && !std::mem::replace(&mut self.last_voiced, voiced);
        let frame_index = self.next_frame;
        self.next_frame += 1;
        let packet = self.encoder.encode(&self.pcm, &mut self.packet)?;
        if let Some(payload) = packet {
            emit(EncodedFrame {
                payload,
                frame_index,
                marker,
            });
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codec::VoiceDecoder;
    use crate::sim::SpeechSynth;

    struct Harness {
        pipeline: CapturePipeline,
        synth: SpeechSynth,
        /// `(frame_index, marker, payload)`
        packets: Vec<(u64, bool, Vec<u8>)>,
        blocks: u64,
    }

    impl Harness {
        fn new(config: CaptureConfig) -> Self {
            Self {
                pipeline: CapturePipeline::new(config).unwrap(),
                synth: SpeechSynth::new(120.0, 3),
                packets: Vec::new(),
                blocks: 0,
            }
        }

        fn run(&mut self, blocks: usize, speaking: bool, may_transmit: bool) {
            for _ in 0..blocks {
                let mut mic = [0.0; BLOCK_SAMPLES];
                self.synth.fill(&mut mic, speaking);
                self.feed(&mic, may_transmit);
            }
        }

        fn feed(&mut self, mic: &Block, may_transmit: bool) {
            let packets = &mut self.packets;
            self.pipeline
                .process_block(mic, None, may_transmit, |f| {
                    packets.push((f.frame_index, f.marker, f.payload.to_vec()));
                })
                .unwrap();
            self.blocks += 1;
        }

        fn decoded_energy(&self) -> f32 {
            let mut decoder = VoiceDecoder::new().unwrap();
            let mut pcm = [0.0; FRAME_SAMPLES];
            self.packets.iter().fold(0.0, |peak, (_, _, p)| {
                decoder.decode(p, &mut pcm).unwrap();
                peak.max(rms(&pcm))
            })
        }
    }

    fn without_denoise() -> CaptureConfig {
        CaptureConfig {
            denoise: false,
            ..CaptureConfig::default()
        }
    }

    #[test]
    fn denoiser_receives_pcm16_scale_and_returns_unit_scale() {
        let mut synth = SpeechSynth::new(120.0, 3);
        let mut ours = DenoiseState::new();
        let mut reference = DenoiseState::new();
        let mut unscaled = DenoiseState::new();
        let (mut voiced, mut voiced_unscaled) = (0, 0);
        for _ in 0..300 {
            let mut block = [0.0; BLOCK_SAMPLES];
            synth.fill(&mut block, true);
            let mut expected = [0.0; BLOCK_SAMPLES];
            let vad = reference.process_frame(&mut expected, &block.map(|s| s * 32_768.0));
            let mut ignored = [0.0; BLOCK_SAMPLES];
            voiced_unscaled += i32::from(unscaled.process_frame(&mut ignored, &block) > 0.5);

            assert_eq!(denoise_block(&mut ours, &mut block), vad);
            assert_eq!(block, expected.map(|s| s / 32_768.0));
            assert!(rms(&block) < 1.0);
            voiced += i32::from(vad > 0.5);
        }
        assert!(voiced > 200, "VAD não reconheceu a fala: {voiced}/300");
        assert!(voiced_unscaled < voiced, "a escala deveria importar");
    }

    #[test]
    fn pre_roll_keeps_the_audio_right_before_the_gate_opens() {
        let mut h = Harness::new(without_denoise());
        h.run(100, false, true);
        h.packets.clear();
        let before = h.blocks;
        // 50 ms de consoante fraca, abaixo do limiar de RMS (0,01).
        let quiet: Block = std::array::from_fn(|i| 0.009 * (i as f32 * 0.2).sin());
        for _ in 0..PRE_ROLL_BLOCKS {
            h.feed(&quiet, true);
        }
        assert!(h.packets.is_empty());
        h.run(1, true, true);
        h.run(10, true, true);
        let (first, marker, _) = h.packets[0];
        assert!(marker);
        // O frame inicial está onde a consoante começou, não 50 ms depois.
        assert!(first * 2 <= before, "{first} x {before}");
        assert!(first * 2 + 2 >= before);
    }

    #[test]
    fn hangover_lasts_300_ms() {
        let mut h = Harness::new(without_denoise());
        let loud: Block = std::array::from_fn(|i| 0.3 * (i as f32 * 0.05).sin());
        h.feed(&loud, true);
        for i in 1..=HANGOVER_BLOCKS {
            assert!(h.pipeline.gate_open(), "fechou no bloco {i}");
            h.feed(&[0.0; BLOCK_SAMPLES], true);
        }
        assert!(!h.pipeline.gate_open());
    }

    #[test]
    fn timeline_follows_capture_time_across_many_talk_spurts() {
        let mut h = Harness::new(without_denoise());
        for i in 0..200 {
            h.run(10 + i % 7, true, true);
            // Pausas curtas (sem DTX) e longas (com DTX).
            h.run([32, 35, 60, 150][i % 4], false, true);
        }
        h.run(20, true, true);
        let elapsed_frames = h.blocks / 2;
        let last = h.packets.last().unwrap().0;
        assert!(
            last.abs_diff(elapsed_frames) < 12,
            "{last} x {elapsed_frames}"
        );
        assert!(h.packets.windows(2).all(|w| w[1].0 > w[0].0));
    }

    #[test]
    fn mute_sends_only_silence_and_keeps_the_track_alive() {
        for config in [CaptureConfig::default(), without_denoise()] {
            let mut h = Harness::new(config);
            h.run(101, true, true);
            // Esvazia a memória do encoder/decoder antes de medir.
            h.run(20, true, false);
            h.packets.clear();
            h.run(6_000, true, false);
            assert!(h.decoded_energy() < 1e-3, "{}", h.decoded_energy());
            // Um minuto mudo: nunca mais de ~400 ms sem pacote.
            let max_gap = h.packets.windows(2).map(|w| w[1].0 - w[0].0).max();
            assert!(max_gap.unwrap() <= 21, "{max_gap:?}");
            assert!(h.packets.len() < 200, "{}", h.packets.len());
        }
    }

    #[test]
    fn muted_microphone_content_cannot_influence_the_stream() {
        let run = |muted_speech: bool| {
            let mut h = Harness::new(CaptureConfig::default());
            h.run(151, true, true);
            let quiet = [0.0; BLOCK_SAMPLES];
            let mut other = SpeechSynth::new(210.0, 9);
            for _ in 0..333 {
                let mut mic = quiet;
                if muted_speech {
                    other.fill(&mut mic, true);
                }
                h.feed(&mic, false);
            }
            h.run(200, true, true);
            h.packets
        };
        assert_eq!(run(true), run(false));
    }

    #[test]
    fn shouting_never_exceeds_full_scale() {
        let mut p = CapturePipeline::new(CaptureConfig {
            gain: 2.0,
            ..without_denoise()
        })
        .unwrap();
        let mut out = [0.0; BLOCK_SAMPLES];
        p.condition(&[0.95; BLOCK_SAMPLES], &mut out);
        assert!(out.iter().all(|s| (0.85..=1.0).contains(s)));
    }
}
