//! Opus 48 kHz mono, frames de 20 ms, com FEC in-band e DTX.

use opus::{Application, Bitrate, Channels, Signal};

use crate::{FRAME_SAMPLES, SAMPLE_RATE};

/// Maior payload possível de um frame Opus de 20 ms (RFC 6716).
pub const MAX_PACKET_BYTES: usize = 1275;
pub const DEFAULT_BITRATE: i32 = 48_000;
/// O padrão da libopus é 10; em voz, 5 soa praticamente igual e gasta bem menos.
const COMPLEXITY: i32 = 5;

pub struct VoiceEncoder {
    encoder: opus::Encoder,
    dtx: bool,
}

impl VoiceEncoder {
    pub fn new(bitrate: i32) -> Result<Self, opus::Error> {
        let mut encoder = opus::Encoder::new(SAMPLE_RATE, Channels::Mono, Application::Voip)?;
        encoder.set_bitrate(Bitrate::Bits(bitrate))?;
        encoder.set_complexity(COMPLEXITY)?;
        encoder.set_vbr(true)?;
        encoder.set_signal(Signal::Voice)?;
        encoder.set_inband_fec(true)?;
        encoder.set_packet_loss_perc(10)?;
        encoder.set_dtx(false)?;
        Ok(Self {
            encoder,
            dtx: false,
        })
    }

    /// `None` significa DTX: nada deve ser transmitido neste frame.
    ///
    /// A libopus sinaliza isso com payload de até 2 bytes e, em silêncio
    /// contínuo, ainda produz um pacote de atualização a cada 400 ms.
    ///
    /// Só silêncio digital entra em DTX. Quem separa voz de ruído é o gate da
    /// captura; com esta complexidade a libopus confundiria sons baixos e
    /// constantes com ruído de fundo e os cortaria.
    pub fn encode<'a>(
        &mut self,
        pcm: &[f32; FRAME_SAMPLES],
        out: &'a mut [u8; MAX_PACKET_BYTES],
    ) -> Result<Option<&'a [u8]>, opus::Error> {
        let silent = pcm.iter().all(|s| *s == 0.0);
        if silent != self.dtx {
            self.encoder.set_dtx(silent)?;
            self.dtx = silent;
        }
        let len = self.encoder.encode_float(pcm, out)?;
        Ok((len > 2).then_some(&out[..len]))
    }
}

pub struct VoiceDecoder(opus::Decoder);

impl VoiceDecoder {
    pub fn new() -> Result<Self, opus::Error> {
        opus::Decoder::new(SAMPLE_RATE, Channels::Mono).map(Self)
    }

    /// Decodifica exatamente um frame de 20 ms; outras durações são erro.
    pub fn decode(
        &mut self,
        packet: &[u8],
        out: &mut [f32; FRAME_SAMPLES],
    ) -> Result<(), opus::Error> {
        self.run(packet, out, false)
    }

    /// Reconstrói o frame anterior a `packet` a partir do FEC que ele carrega.
    pub fn decode_fec(
        &mut self,
        packet: &[u8],
        out: &mut [f32; FRAME_SAMPLES],
    ) -> Result<(), opus::Error> {
        self.run(packet, out, true)
    }

    /// Ocultação de perda (PLC).
    pub fn conceal(&mut self, out: &mut [f32; FRAME_SAMPLES]) -> Result<(), opus::Error> {
        self.run(&[], out, false)
    }

    pub fn reset(&mut self) -> Result<(), opus::Error> {
        self.0.reset_state()
    }

    fn run(
        &mut self,
        packet: &[u8],
        out: &mut [f32; FRAME_SAMPLES],
        fec: bool,
    ) -> Result<(), opus::Error> {
        let written = self.0.decode_float(packet, out, fec)?;
        // Frames mais curtos de outro cliente deixariam lixo no fim.
        out[written..].fill(0.0);
        Ok(())
    }
}

/// O pacote carrega FEC (LBRR) do frame anterior?
pub fn has_fec(packet: &[u8]) -> bool {
    let Ok(len) = i32::try_from(packet.len()) else {
        return false;
    };
    // SAFETY: ponteiro e tamanho vêm do mesmo slice, que a função só lê.
    len > 0 && unsafe { opusic_sys::opus_packet_has_lbrr(packet.as_ptr(), len) } == 1
}

/// Configuração do byte TOC: 0–11 SILK, 12–15 híbrido, 16–31 CELT (sem FEC).
pub fn toc_config(packet: &[u8]) -> Option<u8> {
    packet.first().map(|toc| toc >> 3)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{dsp::rms, sim::SpeechSynth};

    fn encode_speech(frames: usize) -> Vec<Vec<u8>> {
        let mut encoder = VoiceEncoder::new(DEFAULT_BITRATE).unwrap();
        let mut synth = SpeechSynth::new(120.0, 1);
        let mut out = [0; MAX_PACKET_BYTES];
        (0..frames)
            .map(|_| {
                let mut pcm = [0.0; FRAME_SAMPLES];
                synth.fill(&mut pcm, true);
                encoder.encode(&pcm, &mut out).unwrap().unwrap().to_vec()
            })
            .collect()
    }

    #[test]
    fn toc_proves_silk_or_hybrid_with_fec_at_48_kbps() {
        let packets = encode_speech(500);
        for p in &packets {
            assert!(toc_config(p).unwrap() < 16, "CELT não carrega FEC");
        }
        let with_fec = packets.iter().filter(|p| has_fec(p)).count();
        assert!(with_fec > 350, "só {with_fec}/500 pacotes com FEC");
        let kbps = packets.iter().map(Vec::len).sum::<usize>() as f32 * 8.0 / 10_000.0;
        assert!((30.0..60.0).contains(&kbps), "{kbps} kbps");
    }

    #[test]
    fn fec_restores_a_lost_frame_better_than_plc() {
        let packets = encode_speech(300);
        let error = |fec: bool| {
            let mut reference = VoiceDecoder::new().unwrap();
            let mut lossy = VoiceDecoder::new().unwrap();
            let (mut a, mut b) = ([0.0; FRAME_SAMPLES], [0.0; FRAME_SAMPLES]);
            let mut total = 0.0;
            for i in 0..packets.len() - 1 {
                reference.decode(&packets[i], &mut a).unwrap();
                if i % 10 != 9 || !has_fec(&packets[i + 1]) {
                    lossy.decode(&packets[i], &mut b).unwrap();
                    continue;
                }
                if fec {
                    lossy.decode_fec(&packets[i + 1], &mut b).unwrap();
                } else {
                    lossy.conceal(&mut b).unwrap();
                }
                let diff: Vec<f32> = a.iter().zip(&b).map(|(x, y)| x - y).collect();
                total += rms(&diff);
            }
            total
        };
        let (with_fec, with_plc) = (error(true), error(false));
        assert!(with_fec < with_plc, "FEC {with_fec} x PLC {with_plc}");
    }

    #[test]
    fn quiet_sound_is_never_dropped_by_dtx() {
        let mut encoder = VoiceEncoder::new(DEFAULT_BITRATE).unwrap();
        let mut out = [0; MAX_PACKET_BYTES];
        let mut synth = SpeechSynth::new(120.0, 1);
        let (mut tone_sent, mut speech_sent) = (0, 0);
        for i in 0..1_000usize {
            let pcm: [f32; FRAME_SAMPLES] = std::array::from_fn(|n| {
                let t = (i % 50 * FRAME_SAMPLES + n) as f32 / SAMPLE_RATE as f32;
                0.004 * (std::f32::consts::TAU * 200.0 * t).sin()
            });
            tone_sent += i32::from(encoder.encode(&pcm, &mut out).unwrap().is_some());
        }
        for _ in 0..1_000 {
            let mut pcm = [0.0; FRAME_SAMPLES];
            synth.fill(&mut pcm, true);
            let pcm = pcm.map(|s| s * 0.03);
            speech_sent += i32::from(encoder.encode(&pcm, &mut out).unwrap().is_some());
        }
        assert_eq!((tone_sent, speech_sent), (1_000, 1_000));
    }

    #[test]
    fn digital_silence_sends_one_packet_every_400_ms() {
        let mut encoder = VoiceEncoder::new(DEFAULT_BITRATE).unwrap();
        let mut out = [0; MAX_PACKET_BYTES];
        let mut sent = Vec::new();
        for i in 0..3_000 {
            let packet = encoder.encode(&[0.0; FRAME_SAMPLES], &mut out).unwrap();
            if packet.is_some() {
                sent.push(i);
            }
        }
        let steady: Vec<i32> = sent.windows(2).map(|w| w[1] - w[0]).skip(20).collect();
        assert!(steady.len() > 100);
        assert!(
            steady.iter().all(|gap| (1..=21).contains(gap)),
            "{steady:?}"
        );
        assert!(sent.len() < 200, "DTX inativo: {} pacotes", sent.len());
    }
}
