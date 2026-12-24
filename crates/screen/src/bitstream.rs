//! H.264 em Annex B: divisão em NALs e normalização do que cada encoder entrega.

const NAL_NON_IDR: u8 = 1;
const NAL_IDR: u8 = 5;
const NAL_SPS: u8 = 7;
const NAL_PPS: u8 = 8;
const NAL_FILLER: u8 = 12;

const START_CODE: [u8; 4] = [0, 0, 0, 1];

/// NALs de uma unidade de acesso, sem o start code nem zeros de enchimento.
pub fn nals(data: &[u8]) -> Vec<&[u8]> {
    let mut starts = Vec::new();
    let mut i = 0;
    while i + 3 <= data.len() {
        if data[i + 2] > 1 {
            i += 3;
        } else if data[i..i + 3] == [0, 0, 1] {
            starts.push(i);
            i += 3;
        } else {
            i += 1;
        }
    }
    let mut out = Vec::with_capacity(starts.len());
    for (n, &start) in starts.iter().enumerate() {
        let end = starts.get(n + 1).copied().unwrap_or(data.len());
        let mut nal = &data[start + 3..end];
        // Um NAL nunca termina em zero: esses são do start code de 4 bytes ou enchimento.
        while let [rest @ .., 0] = nal {
            nal = rest;
        }
        if !nal.is_empty() {
            out.push(nal);
        }
    }
    out
}

fn kind(nal: &[u8]) -> u8 {
    nal[0] & 0x1f
}

/// A unidade de acesso traz um quadro IDR?
pub fn is_keyframe(data: &[u8]) -> bool {
    nals(data).iter().any(|nal| kind(nal) == NAL_IDR)
}

/// Uniformiza a saída dos encoders: SPS e PPS em todo quadro-chave, cor declarada no SPS
/// e sem NALs de enchimento (o CBR da AMD completa a taxa com zeros que só gastam rede).
#[derive(Debug, Default)]
pub struct Normalizer {
    sps: Vec<u8>,
    pps: Vec<u8>,
}

impl Normalizer {
    /// Aprende SPS/PPS do cabeçalho que alguns encoders só publicam no tipo de mídia.
    pub fn learn(&mut self, header: &[u8]) {
        for nal in nals(header) {
            match kind(nal) {
                NAL_SPS => self.sps = declare_color(nal).unwrap_or_else(|| nal.to_vec()),
                NAL_PPS => self.pps = nal.to_vec(),
                _ => {}
            }
        }
    }

    /// Devolve a unidade pronta para envio e se é quadro-chave; `None` se não há imagem.
    pub fn normalize(&mut self, data: &[u8]) -> Option<(Vec<u8>, bool)> {
        self.learn(data);
        let list = nals(data);
        let keyframe = list.iter().any(|nal| kind(nal) == NAL_IDR);
        if !keyframe && !list.iter().any(|nal| kind(nal) == NAL_NON_IDR) {
            return None;
        }
        let mut out = Vec::with_capacity(data.len() + 64);
        let mut push = |nal: &[u8]| {
            out.extend_from_slice(&START_CODE);
            out.extend_from_slice(nal);
        };
        if keyframe {
            push(&self.sps);
            push(&self.pps);
        }
        for nal in list {
            if !matches!(kind(nal), NAL_SPS | NAL_PPS | NAL_FILLER | 9) {
                push(nal);
            }
        }
        Some((out, keyframe))
    }
}

struct Bits<'a> {
    data: &'a [u8],
    pos: usize,
}

impl Bits<'_> {
    fn bit(&mut self) -> Option<u32> {
        let byte = *self.data.get(self.pos / 8)?;
        let bit = byte >> (7 - self.pos % 8) & 1;
        self.pos += 1;
        Some(u32::from(bit))
    }

    fn flag(&mut self) -> Option<bool> {
        self.bit().map(|b| b == 1)
    }

    fn skip(&mut self, count: usize) -> Option<()> {
        self.pos += count;
        (self.pos <= self.data.len() * 8).then_some(())
    }

    /// Exp-Golomb sem sinal.
    fn ue(&mut self) -> Option<u32> {
        let mut zeros = 0;
        while !self.flag()? {
            zeros += 1;
            if zeros > 31 {
                return None;
            }
        }
        let mut value = 1u32;
        for _ in 0..zeros {
            value = value << 1 | self.bit()?;
        }
        Some(value - 1)
    }

    fn se(&mut self) -> Option<i32> {
        let code = self.ue()? as i32;
        Some(if code & 1 == 1 {
            code / 2 + 1
        } else {
            -(code / 2)
        })
    }
}

#[derive(Default)]
struct BitWriter {
    data: Vec<u8>,
    len: usize,
}

impl BitWriter {
    fn bits(&mut self, value: u32, count: u32) {
        for i in (0..count).rev() {
            if self.len.is_multiple_of(8) {
                self.data.push(0);
            }
            let bit = (value >> i & 1) as u8;
            *self.data.last_mut().expect("byte recém-criado") |= bit << (7 - self.len % 8);
            self.len += 1;
        }
    }

    fn ue(&mut self, value: u32) {
        let code = value + 1;
        let size = 32 - code.leading_zeros();
        self.bits(0, size - 1);
        self.bits(code, size);
    }

    fn copy(&mut self, source: &[u8], from: usize, to: usize) {
        let mut bits = Bits {
            data: source,
            pos: from,
        };
        while bits.pos < to {
            let Some(bit) = bits.bit() else { return };
            self.bits(bit, 1);
        }
    }
}

fn skip_hrd(b: &mut Bits) -> Option<()> {
    let count = b.ue()? + 1;
    b.skip(8)?;
    for _ in 0..count {
        b.ue()?;
        b.ue()?;
        b.skip(1)?;
    }
    b.skip(20)
}

/// Reescreve a VUI do SPS declarando BT.709 em faixa limitada e ausência de reordenação.
/// Sem a primeira, cada decoder adivinha a cor; sem a segunda, alguns seguram quadros à
/// espera de quadros B que nunca vêm. `None` se o SPS não puder ser interpretado.
fn declare_color(sps: &[u8]) -> Option<Vec<u8>> {
    // Tira os bytes de prevenção de emulação (00 00 03).
    let mut rbsp = Vec::with_capacity(sps.len());
    let mut zeros = 0;
    for &byte in sps {
        if zeros >= 2 && byte == 3 {
            zeros = 0;
            continue;
        }
        zeros = if byte == 0 { zeros + 1 } else { 0 };
        rbsp.push(byte);
    }

    let mut b = Bits {
        data: &rbsp,
        pos: 8,
    };
    let profile = *rbsp.get(1)?;
    b.skip(24)?;
    b.ue()?;
    if matches!(
        profile,
        100 | 110 | 122 | 244 | 44 | 83 | 86 | 118 | 128 | 138 | 139 | 134 | 135
    ) {
        let chroma = b.ue()?;
        if chroma == 3 {
            b.skip(1)?;
        }
        b.ue()?;
        b.ue()?;
        b.skip(1)?;
        if b.flag()? {
            for list in 0..if chroma == 3 { 12 } else { 8 } {
                if !b.flag()? {
                    continue;
                }
                let (mut last, mut next) = (8, 8);
                for _ in 0..if list < 6 { 16 } else { 64 } {
                    if next != 0 {
                        next = (last + b.se()? + 256) % 256;
                    }
                    if next != 0 {
                        last = next;
                    }
                }
            }
        }
    }
    b.ue()?;
    match b.ue()? {
        0 => {
            b.ue()?;
        }
        1 => {
            b.skip(1)?;
            b.se()?;
            b.se()?;
            for _ in 0..b.ue()? {
                b.se()?;
            }
        }
        _ => {}
    }
    let references = b.ue()?;
    b.skip(1)?;
    b.ue()?;
    b.ue()?;
    if !b.flag()? {
        b.skip(1)?;
    }
    b.skip(1)?;
    if b.flag()? {
        for _ in 0..4 {
            b.ue()?;
        }
    }

    let mut out = BitWriter::default();
    out.copy(&rbsp, 0, b.pos);
    let has_vui = b.flag()?;
    out.bits(1, 1);
    let start = b.pos;
    if has_vui {
        // Proporção do pixel e overscan: mantidos.
        if b.flag()? {
            let mut idc = 0;
            for _ in 0..8 {
                idc = idc << 1 | b.bit()?;
            }
            if idc == 255 {
                b.skip(32)?;
            }
        }
        if b.flag()? {
            b.skip(1)?;
        }
        out.copy(&rbsp, start, b.pos);
        if b.flag()? {
            b.skip(4)?;
            if b.flag()? {
                b.skip(24)?;
            }
        }
    } else {
        out.bits(0, 2);
    }
    // video_signal_type: formato não especificado, faixa limitada, BT.709 nos três campos.
    out.bits(1, 1);
    out.bits(5, 3);
    out.bits(0, 1);
    out.bits(1, 1);
    for _ in 0..3 {
        out.bits(1, 8);
    }
    if has_vui {
        // Posição do croma, relógio e HRD: mantidos (os SEI do encoder dependem deles).
        let keep = b.pos;
        if b.flag()? {
            b.ue()?;
            b.ue()?;
        }
        if b.flag()? {
            b.skip(65)?;
        }
        let nal_hrd = b.flag()?;
        if nal_hrd {
            skip_hrd(&mut b)?;
        }
        let vcl_hrd = b.flag()?;
        if vcl_hrd {
            skip_hrd(&mut b)?;
        }
        if nal_hrd || vcl_hrd {
            b.skip(1)?;
        }
        b.skip(1)?;
        out.copy(&rbsp, keep, b.pos);
    } else {
        out.bits(0, 5);
    }
    // bitstream_restriction: nenhum quadro reordenado.
    out.bits(1, 1);
    out.bits(1, 1);
    out.ue(0);
    out.ue(0);
    out.ue(16);
    out.ue(16);
    out.ue(0);
    out.ue(references.max(1));
    out.bits(1, 1);

    Some(protect(&out.data))
}

/// Põe os bytes de prevenção de emulação: dados nunca podem parecer um start code.
fn protect(rbsp: &[u8]) -> Vec<u8> {
    let mut nal = Vec::with_capacity(rbsp.len() + 4);
    let mut zeros = 0;
    for &byte in rbsp {
        if zeros >= 2 && byte <= 3 {
            nal.push(3);
            zeros = 0;
        }
        zeros = if byte == 0 { zeros + 1 } else { 0 };
        nal.push(byte);
    }
    nal
}

#[cfg(test)]
mod tests {
    use super::*;

    /// SPS High 1920x1080, campo a campo, até antes do indicador de VUI.
    fn sps_until_vui() -> BitWriter {
        let mut w = BitWriter::default();
        for byte in [0x67, 100, 0, 42] {
            w.bits(byte, 8);
        }
        for value in [0, 1, 0, 0] {
            w.ue(value);
        }
        w.bits(0, 2);
        for value in [4, 2, 1] {
            w.ue(value);
        }
        w.bits(0, 1);
        w.ue(119);
        w.ue(67);
        w.bits(0b111, 3);
        for value in [0, 0, 0, 4] {
            w.ue(value);
        }
        w
    }

    fn plain_sps() -> Vec<u8> {
        let mut w = sps_until_vui();
        w.bits(0b01, 2);
        protect(&w.data)
    }

    /// Escreve a VUI entre a cor e a restrição final: base de tempo e HRD, ou nada.
    fn timing_and_hrd(w: &mut BitWriter, present: bool) {
        w.bits(0, 1);
        w.bits(present.into(), 1);
        if present {
            w.bits(1, 32);
            w.bits(120, 32);
            w.bits(1, 1);
        }
        w.bits(present.into(), 1);
        if present {
            // Um buffer: escalas, taxa, tamanho, CBR e quatro comprimentos de campo.
            w.ue(0);
            w.bits(0x46, 8);
            w.ue(7811);
            w.ue(1562);
            w.bits(1, 1);
            w.bits(0b10111_10111_00101_11000, 20);
        }
        w.bits(0, 1);
        if present {
            w.bits(1, 1);
        }
        w.bits(present.into(), 1);
    }

    /// O que `declare_color` deve produzir, escrito à parte com os valores da norma.
    fn expected_sps(aspect: bool, hrd: bool) -> Vec<u8> {
        let mut w = sps_until_vui();
        w.bits(1, 1);
        w.bits(aspect.into(), 1);
        if aspect {
            w.bits(1, 8);
        }
        w.bits(0, 1);
        // Sinal presente, formato 5, faixa limitada (0), cor presente, BT.709 (1, 1, 1).
        w.bits(0b11_0101, 6);
        w.bits(0x01_01_01, 24);
        timing_and_hrd(&mut w, hrd);
        // Restrição presente, vetores livres, 0, 0, 16, 16, nenhum reordenado, 1 no buffer.
        w.bits(0b11, 2);
        for value in [0, 0, 16, 16, 0, 1] {
            w.ue(value);
        }
        w.bits(1, 1);
        protect(&w.data)
    }

    #[test]
    fn splits_nals_with_both_start_codes() {
        let data = [
            0, 0, 0, 1, 0x67, 1, 0, 0, 1, 0x68, 2, 0, 0, 0, 1, 0x65, 9, 0, 0,
        ];
        assert_eq!(nals(&data), [&[0x67, 1][..], &[0x68, 2], &[0x65, 9]]);
        assert!(is_keyframe(&data));
        assert!(!is_keyframe(&[0, 0, 1, 0x41, 5]));
        assert!(nals(&[0, 0, 1]).is_empty());
        assert!(nals(&[]).is_empty());
    }

    #[test]
    fn keyframes_always_carry_parameter_sets_and_filler_is_dropped() {
        let mut normalizer = Normalizer::default();
        let mut header = vec![0, 0, 0, 1];
        header.extend(plain_sps());
        header.extend([0, 0, 0, 1, 0x68, 0xee]);
        normalizer.learn(&header);

        let (key, keyframe) = normalizer.normalize(&[0, 0, 1, 0x65, 7]).unwrap();
        assert!(keyframe);
        let kinds: Vec<u8> = nals(&key).iter().map(|nal| kind(nal)).collect();
        assert_eq!(kinds, [NAL_SPS, NAL_PPS, NAL_IDR]);

        let (delta, keyframe) = normalizer
            .normalize(&[0, 0, 1, 0x41, 7, 0, 0, 1, 0x0c, 0xff, 0x80])
            .unwrap();
        assert!(!keyframe);
        assert_eq!(delta, [0, 0, 0, 1, 0x41, 7]);
        assert!(normalizer.normalize(&[0, 0, 1, 0x0c, 0xff]).is_none());
    }

    #[test]
    fn color_declaration_is_idempotent() {
        let once = declare_color(&plain_sps()).unwrap();
        assert_ne!(once, plain_sps());
        // A segunda passada lê a VUI escrita pela primeira: se algum campo estivesse
        // desalinhado, o resultado mudaria.
        assert_eq!(declare_color(&once).unwrap(), once);
        assert_eq!(declare_color(&[0x67, 100]), None);
    }

    #[test]
    fn declares_limited_bt709_and_keeps_timing_and_hrd() {
        assert_eq!(
            declare_color(&plain_sps()).unwrap(),
            expected_sps(false, false)
        );

        // Encoder que declara o contrário (faixa completa, BT.601) e traz HRD.
        let mut w = sps_until_vui();
        w.bits(0b11, 2);
        w.bits(1, 8);
        w.bits(0, 1);
        w.bits(0b11_0111, 6);
        w.bits(0x06_06_06, 24);
        timing_and_hrd(&mut w, true);
        w.bits(0, 1);
        w.bits(1, 1);
        assert_eq!(
            declare_color(&protect(&w.data)).unwrap(),
            expected_sps(true, true)
        );
    }
}
