//! Teste do caminho real na GPU: cor conhecida → NV12 → H.264 → decoder → conferência.
//! Pula sozinho em máquinas sem encoder de hardware.

use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;

use crate::bitstream::nals;
use crate::decoder::{DecodedFrame, Decoder};
use crate::encoder::Encoder;
use crate::gpu::{self, Gpu};
use crate::platform::{MediaRuntime, wait_any};
use crate::share::Converter;
use crate::{DEFAULT_BITRATE, HEIGHT, VideoFrame, WIDTH};

/// Lê Y, Cb e Cr de um ponto da imagem decodificada.
fn sample(gpu: &Gpu, frame: &DecodedFrame, points: &[(usize, usize)]) -> Result<Vec<[u8; 3]>> {
    // SAFETY: a textura de leitura tem a mesma descrição da decodificada; os índices ficam
    // dentro da área mapeada (NV12: luma e, depois dela, croma intercalado).
    unsafe {
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        frame.texture.GetDesc(&mut desc);
        let rows = desc.Height as usize;
        desc.ArraySize = 1;
        desc.Usage = D3D11_USAGE_STAGING;
        desc.BindFlags = 0;
        desc.MiscFlags = 0;
        desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
        let mut staging = None;
        gpu.device
            .CreateTexture2D(&desc, None, Some(&mut staging))?;
        let staging = staging.context("textura nula")?;
        gpu.context
            .CopySubresourceRegion(&staging, 0, 0, 0, 0, &frame.texture, frame.slice, None);
        let mut map = D3D11_MAPPED_SUBRESOURCE::default();
        gpu.context
            .Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut map))?;
        let data = map.pData.cast::<u8>();
        let pitch = map.RowPitch as usize;
        let out = points
            .iter()
            .map(|&(x, y)| {
                let chroma = data.add((rows + y / 2) * pitch + (x & !1));
                [*data.add(y * pitch + x), *chroma, *chroma.add(1)]
            })
            .collect();
        gpu.context.Unmap(&staging, 0);
        Ok(out)
    }
}

fn check(adapter: &gpu::Adapter) -> Result<()> {
    let gpu = Gpu::new(adapter)?;
    let mut encoder = Encoder::new(&gpu, adapter, DEFAULT_BITRATE)?;

    // Fonte quadrada: metade branca, metade vermelha, com faixas pretas dos lados.
    const SIDE: usize = 540;
    let pixels: Vec<u32> = (0..SIDE * SIDE)
        .map(|i| {
            if i % SIDE < SIDE / 2 {
                0xffff_ffff
            } else {
                0xffff_0000
            }
        })
        .collect();
    let texture = gpu.texture(
        (SIDE as u32, SIDE as u32),
        DXGI_FORMAT_B8G8R8A8_UNORM,
        D3D11_BIND_SHADER_RESOURCE | D3D11_BIND_RENDER_TARGET,
    )?;
    // SAFETY: `pixels` tem o tamanho da textura.
    unsafe {
        gpu.context.UpdateSubresource(
            &texture,
            0,
            None,
            pixels.as_ptr().cast(),
            SIDE as u32 * 4,
            0,
        );
    }
    let size = (SIDE as u32, SIDE as u32);
    let mut converter = Converter::new(&gpu, None)?;

    const FRAMES: u64 = 40;
    const REQUESTED_KEYFRAME: u64 = 25;
    let mut output: Vec<VideoFrame> = Vec::new();
    let mut sent = 0;
    let start = Instant::now();
    while (output.len() as u64) < FRAMES {
        assert!(
            start.elapsed() < Duration::from_secs(10),
            "encoder parou em {} de {FRAMES}",
            output.len()
        );
        while sent < FRAMES && encoder.wants_input() {
            let free = converter.convert(&gpu, &texture, size, |slot| encoder.is_busy(slot))?;
            if !free {
                break;
            }
            if sent == 15 {
                encoder.set_bitrate(DEFAULT_BITRATE / 2)?;
            }
            if sent == REQUESTED_KEYFRAME {
                encoder.request_keyframe()?;
            }
            let (slot, nv12) = converter.current();
            if !encoder.submit(nv12, slot, sent, Instant::now())? {
                break;
            }
            sent += 1;
        }
        wait_any(&[encoder.ready()], Duration::from_millis(100))?;
        encoder.poll(|encoded| output.push(encoded.frame))?;
    }

    let keys: Vec<usize> = (0..output.len()).filter(|&i| output[i].keyframe).collect();
    assert_eq!(keys, [0, REQUESTED_KEYFRAME as usize], "quadros-chave");
    for &key in &keys {
        let kinds: Vec<u8> = nals(&output[key].data)
            .iter()
            .map(|n| n[0] & 0x1f)
            .collect();
        assert!(kinds.starts_with(&[7, 8]), "sem SPS/PPS: {kinds:?}");
    }

    let mut decoder = Decoder::new(&gpu)?;
    let mut last = None;
    let mut decoded = 0;
    for (i, frame) in output.iter().enumerate() {
        for image in decoder.decode(&frame.data, i as i64 * 166_667)? {
            assert!(!image.corrupted);
            decoded += 1;
            last = Some(image);
        }
        // Baixa latência: cada quadro sai antes de o próximo entrar.
        assert_eq!(decoded, i + 1, "o decoder segurou quadros");
    }
    let last = last.context("nada decodificado")?;
    assert_eq!(last.visible, (WIDTH, HEIGHT));

    // Lixo no meio do fluxo pode dar erro, mas não pode travar nem impedir a volta.
    let mut broken = output[1].data.clone();
    broken.iter_mut().skip(6).for_each(|byte| *byte ^= 0x5a);
    let _ = decoder.decode(&broken, 0);
    let _ = decoder.decode(&[0, 0, 1], 0);
    decoder.reset()?;
    let recovered = decoder.decode(&output[0].data, 0)?;
    assert!(recovered.last().is_some_and(|image| !image.corrupted));

    // BT.709 limitado: branco 235, vermelho puro (63, 102, 240), preto 16.
    let points = [(100, 540), (600, 540), (1300, 540), (1850, 540)];
    let expected = [
        [16, 128, 128],
        [235, 128, 128],
        [63, 102, 240],
        [16, 128, 128],
    ];
    let colors = sample(&gpu, &last, &points)?;
    for (color, expected) in colors.iter().zip(expected) {
        let mut color = *color;
        // Há driver que pinta a faixa com Y = 0: abaixo de 16 tudo é o mesmo preto.
        if expected[0] == 16 {
            color[0] = color[0].max(16);
        }
        let near = color.iter().zip(expected).all(|(&a, b)| a.abs_diff(b) <= 3);
        assert!(
            near,
            "{}: cor {colors:?}, esperado {expected:?}",
            adapter.name
        );
    }
    crate::surface::tests::reaches_another_device(&gpu, adapter, &last)
}

#[test]
fn encodes_and_decodes_with_exact_colors() {
    let Ok(_runtime) = MediaRuntime::enter() else {
        eprintln!("pulado: sem Media Foundation");
        return;
    };
    let mut tested = 0;
    for adapter in gpu::adapters().unwrap_or_default() {
        if !Encoder::available(&adapter) {
            eprintln!("pulado: {} não tem encoder H.264", adapter.name);
            continue;
        }
        check(&adapter).unwrap_or_else(|error| panic!("{}: {error:#}", adapter.name));
        eprintln!("testado: {}", adapter.name);
        tested += 1;
    }
    eprintln!("placas testadas: {tested}");
}
