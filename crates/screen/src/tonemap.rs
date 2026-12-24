//! HDR para SDR: a captura de um monitor HDR vem em scRGB linear (ponto flutuante).

use anyhow::{Context, Result, bail};
use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
use windows::Win32::Graphics::Direct3D::{D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST, ID3DBlob};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::core::PCSTR;

use crate::gpu::Gpu;

/// Tudo é medido em relação ao branco SDR do Windows. Até 80% dele nada muda; dali para
/// cima uma curva suave comprime os brilhos HDR em vez de estourá-los, ao custo de o branco
/// SDR sair levemente abaixo do máximo.
const HLSL: &str = r"
cbuffer C : register(b0) { float white; float3 pad; };
Texture2D<float4> src : register(t0);
float4 vs(uint id : SV_VertexID) : SV_Position {
    float2 uv = float2((id << 1) & 2, id & 2);
    return float4(uv * float2(2, -2) + float2(-1, 1), 0, 1);
}
float4 ps(float4 pos : SV_Position) : SV_Target {
    float3 c = max(src.Load(int3(pos.xy, 0)).rgb, 0) / white;
    float peak = max(c.r, max(c.g, c.b));
    if (peak > 0.8) {
        float over = (peak - 0.8) / 0.2;
        c *= (0.8 + 0.2 * over / (1 + over)) / peak;
    }
    c = c <= 0.0031308 ? c * 12.92 : 1.055 * pow(abs(c), 1 / 2.4) - 0.055;
    return float4(c, 1);
}
";

pub(crate) fn blob_bytes(blob: &ID3DBlob) -> &[u8] {
    // SAFETY: ponteiro e tamanho vêm do próprio blob, vivo pelo empréstimo.
    unsafe { std::slice::from_raw_parts(blob.GetBufferPointer().cast(), blob.GetBufferSize()) }
}

/// Compila `vs` e `ps` de um fonte HLSL.
pub(crate) fn shaders(
    device: &ID3D11Device,
    source: &str,
) -> Result<(ID3D11VertexShader, ID3D11PixelShader)> {
    let compile = |entry: PCSTR, target: PCSTR| -> Result<ID3DBlob> {
        let (mut code, mut errors) = (None, None);
        // SAFETY: fonte e saídas vivem durante a chamada.
        let result = unsafe {
            D3DCompile(
                source.as_ptr().cast(),
                source.len(),
                PCSTR::null(),
                None,
                None,
                entry,
                target,
                0,
                0,
                &mut code,
                Some(&mut errors),
            )
        };
        if let Err(error) = result {
            let message = errors.map(|b: ID3DBlob| {
                String::from_utf8_lossy(blob_bytes(&b))
                    .trim_end_matches('\0')
                    .to_owned()
            });
            bail!(
                "compilação de shader: {error} {}",
                message.unwrap_or_default()
            );
        }
        code.context("shader vazio")
    };
    let vs_code = compile(windows::core::s!("vs"), windows::core::s!("vs_5_0"))?;
    let ps_code = compile(windows::core::s!("ps"), windows::core::s!("ps_5_0"))?;
    let (mut vs, mut ps) = (None, None);
    // SAFETY: bytecode recém-compilado e saídas válidas.
    unsafe {
        device.CreateVertexShader(blob_bytes(&vs_code), None, Some(&mut vs))?;
        device.CreatePixelShader(blob_bytes(&ps_code), None, Some(&mut ps))?;
    }
    Ok((
        vs.context("vertex shader nulo")?,
        ps.context("pixel shader nulo")?,
    ))
}

/// Buffer de constantes com o conteúdo inicial `data` (múltiplo de 16 bytes).
pub(crate) fn constants(device: &ID3D11Device, data: &[f32]) -> Result<ID3D11Buffer> {
    let mut buffer = None;
    // SAFETY: descrição, dados iniciais e saída vivem durante a chamada.
    unsafe {
        device.CreateBuffer(
            &D3D11_BUFFER_DESC {
                ByteWidth: size_of_val(data) as u32,
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
                ..Default::default()
            },
            Some(&D3D11_SUBRESOURCE_DATA {
                pSysMem: data.as_ptr().cast(),
                ..Default::default()
            }),
            Some(&mut buffer),
        )?;
    }
    buffer.context("buffer de constantes nulo")
}

pub(crate) struct ToneMapper {
    vs: ID3D11VertexShader,
    ps: ID3D11PixelShader,
    params: ID3D11Buffer,
    target: ID3D11RenderTargetView,
    pub output: ID3D11Texture2D,
    pub size: (u32, u32),
}

impl ToneMapper {
    /// `white`: brilho do branco SDR em scRGB (1,0 = 80 nits).
    pub fn new(gpu: &Gpu, size: (u32, u32), white: f32) -> Result<Self> {
        let (vs, ps) = shaders(&gpu.device, HLSL)?;
        let params = constants(&gpu.device, &[white.max(1.0), 0.0, 0.0, 0.0])?;
        let output = gpu.texture(
            size,
            DXGI_FORMAT_B8G8R8A8_UNORM,
            D3D11_BIND_RENDER_TARGET | D3D11_BIND_SHADER_RESOURCE,
        )?;
        let mut target = None;
        // SAFETY: textura do mesmo dispositivo e saída válida.
        unsafe {
            gpu.device
                .CreateRenderTargetView(&output, None, Some(&mut target))?
        };
        Ok(Self {
            vs,
            ps,
            params,
            target: target.context("alvo nulo")?,
            output,
            size,
        })
    }

    pub fn draw(&self, gpu: &Gpu, source: &ID3D11Texture2D) -> Result<()> {
        // SAFETY: recursos do mesmo dispositivo, vivos até o fim das chamadas; as ligações
        // são desfeitas no final para a captura e o processador de vídeo poderem usá-los.
        unsafe {
            let mut view = None;
            gpu.device
                .CreateShaderResourceView(source, None, Some(&mut view))?;
            let c = &gpu.context;
            c.OMSetRenderTargets(Some(&[Some(self.target.clone())]), None);
            c.RSSetViewports(Some(&[D3D11_VIEWPORT {
                Width: self.size.0 as f32,
                Height: self.size.1 as f32,
                MaxDepth: 1.0,
                ..Default::default()
            }]));
            c.IASetPrimitiveTopology(D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            c.VSSetShader(&self.vs, None);
            c.PSSetShader(&self.ps, None);
            c.PSSetConstantBuffers(0, Some(&[Some(self.params.clone())]));
            c.PSSetShaderResources(0, Some(&[view]));
            c.Draw(3, 0);
            c.PSSetShaderResources(0, Some(&[None]));
            c.OMSetRenderTargets(None, None);
        }
        Ok(())
    }
}
