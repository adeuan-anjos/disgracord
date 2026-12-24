//! Adaptadores, dispositivo D3D11 e processador de vídeo (cor e escala em hardware).

use std::mem::ManuallyDrop;

use anyhow::{Context, Result, bail};
use serde::Serialize;
use windows::Wdk::Graphics::Direct3D::{
    D3DKMT_SCHEDULINGPRIORITYCLASS_ABOVE_NORMAL, D3DKMT_SCHEDULINGPRIORITYCLASS_HIGH,
    D3DKMTSetProcessSchedulingPriorityClass,
};
use windows::Win32::Foundation::{HMODULE, LUID, RECT};
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1,
};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::Graphics::Gdi::HMONITOR;
use windows::Win32::System::Threading::GetCurrentProcess;
use windows::core::Interface;

use crate::letterbox::{self, Rect};

pub(crate) const VENDOR_AMD: u32 = 0x1002;
pub(crate) const VENDOR_NVIDIA: u32 = 0x10de;

#[derive(Debug, Clone, Serialize)]
pub struct Adapter {
    pub index: u32,
    pub name: String,
    #[serde(skip)]
    pub(crate) vendor: u32,
    #[serde(skip)]
    pub(crate) luid: LUID,
    #[serde(skip)]
    pub(crate) dxgi: IDXGIAdapter1,
}

/// Placas de vídeo reais, na ordem do sistema.
pub fn adapters() -> Result<Vec<Adapter>> {
    // SAFETY: chamadas DXGI sem ponteiros externos.
    unsafe {
        let factory: IDXGIFactory1 = CreateDXGIFactory1()?;
        let mut out = Vec::new();
        for index in 0.. {
            let Ok(dxgi) = factory.EnumAdapters1(index) else {
                break;
            };
            let desc = dxgi.GetDesc1()?;
            if desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32 != 0 {
                continue;
            }
            let name = String::from_utf16_lossy(&desc.Description);
            out.push(Adapter {
                index,
                name: name.trim_end_matches('\0').trim().to_owned(),
                vendor: desc.VendorId,
                luid: desc.AdapterLuid,
                dxgi,
            });
        }
        Ok(out)
    }
}

pub(crate) fn luid_value(luid: LUID) -> i64 {
    i64::from(luid.HighPart) << 32 | i64::from(luid.LowPart)
}

/// Adaptador que alimenta o monitor e se ele está em HDR agora.
pub(crate) fn monitor_output(adapters: &[Adapter], monitor: HMONITOR) -> Option<(usize, bool)> {
    for (position, adapter) in adapters.iter().enumerate() {
        // SAFETY: `dxgi` é uma interface viva; a enumeração termina em erro.
        unsafe {
            for index in 0.. {
                let Ok(output) = adapter.dxgi.EnumOutputs(index) else {
                    break;
                };
                if output.GetDesc().is_ok_and(|desc| desc.Monitor == monitor) {
                    let hdr = output
                        .cast::<IDXGIOutput6>()
                        .and_then(|output| output.GetDesc1())
                        .is_ok_and(|d| d.ColorSpace == DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020);
                    return Some((position, hdr));
                }
            }
        }
    }
    None
}

/// Dispositivo D3D11 com suporte a vídeo.
pub(crate) struct Gpu {
    pub device: ID3D11Device,
    pub context: ID3D11DeviceContext,
    pub video_device: ID3D11VideoDevice,
    pub video_context: ID3D11VideoContext1,
}

impl Gpu {
    pub fn new(adapter: &Adapter) -> Result<Self> {
        let (mut device, mut context) = (None, None);
        // SAFETY: os ponteiros de saída vivem durante a chamada; o adaptador está vivo.
        unsafe {
            D3D11CreateDevice(
                &adapter.dxgi,
                D3D_DRIVER_TYPE_UNKNOWN,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
                Some(&[D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0]),
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )
            .with_context(|| format!("não foi possível usar a placa de vídeo {}", adapter.name))?;
        }
        let device: ID3D11Device = device.context("dispositivo D3D11 nulo")?;
        let context: ID3D11DeviceContext = context.context("contexto D3D11 nulo")?;
        // O Media Foundation e a captura usam o mesmo dispositivo em threads próprias.
        // SAFETY: interface viva.
        let _ = unsafe {
            device
                .cast::<ID3D11Multithread>()?
                .SetMultithreadProtected(true)
        };
        Ok(Self {
            video_device: device.cast()?,
            video_context: context.cast()?,
            device,
            context,
        })
    }

    /// Passa à frente do jogo na fila da GPU: o trabalho aqui é curto (conversão e cópia),
    /// mas com a GPU cheia esperaria a vez por vários milissegundos.
    ///
    /// "Tempo real" fica de fora: com o agendamento por hardware da NVIDIA há relatos de
    /// travamento do encoder. As duas chamadas podem ser negadas sem administrador.
    pub fn raise_priority(&self) {
        // SAFETY: pseudo-handle do próprio processo; a interface está viva.
        unsafe {
            let class = [
                (D3DKMT_SCHEDULINGPRIORITYCLASS_HIGH, "alta"),
                (
                    D3DKMT_SCHEDULINGPRIORITYCLASS_ABOVE_NORMAL,
                    "acima do normal",
                ),
            ]
            .into_iter()
            .find(|(class, _)| {
                D3DKMTSetProcessSchedulingPriorityClass(GetCurrentProcess(), *class).is_ok()
            })
            .map_or("normal", |(_, name)| name);
            let thread = self
                .device
                .cast::<IDXGIDevice>()
                .and_then(|device| device.SetGPUThreadPriority(7))
                .is_ok();
            tracing::info!(processo = class, thread, "prioridade de GPU");
        }
    }

    pub fn is_lost(&self) -> bool {
        // SAFETY: interface viva.
        unsafe { self.device.GetDeviceRemovedReason() }.is_err()
    }

    pub fn texture(
        &self,
        size: (u32, u32),
        format: DXGI_FORMAT,
        bind: D3D11_BIND_FLAG,
    ) -> Result<ID3D11Texture2D> {
        let desc = D3D11_TEXTURE2D_DESC {
            Width: size.0,
            Height: size.1,
            MipLevels: 1,
            ArraySize: 1,
            Format: format,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: bind.0 as u32,
            ..Default::default()
        };
        let mut texture = None;
        // SAFETY: descrição e saída válidas durante a chamada.
        unsafe {
            self.device
                .CreateTexture2D(&desc, None, Some(&mut texture))?
        };
        texture.context("textura nula")
    }

    /// Pinta a textura (com `BIND_RENDER_TARGET`) de preto.
    pub fn clear(&self, texture: &ID3D11Texture2D) -> Result<()> {
        let mut target = None;
        // SAFETY: textura deste dispositivo e saída válida durante a chamada.
        unsafe {
            self.device
                .CreateRenderTargetView(texture, None, Some(&mut target))?;
            let target: ID3D11RenderTargetView = target.context("alvo nulo")?;
            self.context
                .ClearRenderTargetView(&target, &[0.0, 0.0, 0.0, 1.0]);
        }
        Ok(())
    }
}

/// O erro indica GPU reiniciada, removida ou com driver trocado?
pub(crate) fn is_device_lost(error: &anyhow::Error) -> bool {
    error
        .chain()
        .filter_map(|cause| cause.downcast_ref::<windows::core::Error>())
        .any(|error| {
            [
                DXGI_ERROR_DEVICE_REMOVED,
                DXGI_ERROR_DEVICE_RESET,
                DXGI_ERROR_DEVICE_HUNG,
                DXGI_ERROR_DRIVER_INTERNAL_ERROR,
            ]
            .contains(&error.code())
        })
}

pub(crate) fn texture_size(texture: &ID3D11Texture2D) -> (u32, u32) {
    let mut desc = D3D11_TEXTURE2D_DESC::default();
    // SAFETY: interface viva e ponteiro de saída válido.
    unsafe { texture.GetDesc(&mut desc) };
    (desc.Width, desc.Height)
}

fn to_win32(rect: Rect) -> RECT {
    RECT {
        left: rect.x as i32,
        top: rect.y as i32,
        right: (rect.x + rect.width) as i32,
        bottom: (rect.y + rect.height) as i32,
    }
}

/// Converte cor e tamanho no bloco fixo de vídeo da GPU, com faixas pretas.
pub(crate) struct VideoProcessor {
    enumerator: ID3D11VideoProcessorEnumerator,
    processor: ID3D11VideoProcessor,
    pub input: (u32, u32),
    pub output: (u32, u32),
}

impl VideoProcessor {
    /// Do vídeo decodificado para a tela.
    pub fn for_display(gpu: &Gpu, input: (u32, u32), output: (u32, u32)) -> Result<Self> {
        Self::new(
            gpu,
            input,
            output,
            DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709,
            DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709,
        )
    }

    pub fn new(
        gpu: &Gpu,
        input: (u32, u32),
        output: (u32, u32),
        input_color: DXGI_COLOR_SPACE_TYPE,
        output_color: DXGI_COLOR_SPACE_TYPE,
    ) -> Result<Self> {
        let rate = DXGI_RATIONAL {
            Numerator: 60,
            Denominator: 1,
        };
        let content = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
            InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            InputFrameRate: rate,
            InputWidth: input.0,
            InputHeight: input.1,
            OutputFrameRate: rate,
            OutputWidth: output.0,
            OutputHeight: output.1,
            Usage: D3D11_VIDEO_USAGE_OPTIMAL_SPEED,
        };
        // Sempre em RGB, mesmo com saída YCbCr: há driver que ignora a marcação de YCbCr e
        // pintaria as faixas de verde-azulado. O preto RGB sai com Y = 16 ou 0, que na tela é o mesmo.
        let black = D3D11_VIDEO_COLOR {
            Anonymous: D3D11_VIDEO_COLOR_0 {
                RGBA: D3D11_VIDEO_COLOR_RGBA {
                    A: 1.0,
                    ..Default::default()
                },
            },
        };
        // SAFETY: interfaces vivas e estruturas válidas durante cada chamada.
        unsafe {
            let enumerator = gpu
                .video_device
                .CreateVideoProcessorEnumerator(&content)
                .context("a placa de vídeo não tem processador de vídeo")?;
            let processor = gpu.video_device.CreateVideoProcessor(&enumerator, 0)?;
            let ctx = &gpu.video_context;
            ctx.VideoProcessorSetStreamFrameFormat(
                &processor,
                0,
                D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            );
            // Sem os "realces" do driver, que mudam a imagem e custam tempo de GPU.
            ctx.VideoProcessorSetStreamAutoProcessingMode(&processor, 0, false);
            ctx.VideoProcessorSetStreamColorSpace1(&processor, 0, input_color);
            ctx.VideoProcessorSetOutputColorSpace1(&processor, output_color);
            ctx.VideoProcessorSetOutputBackgroundColor(&processor, false, &black);
            Ok(Self {
                enumerator,
                processor,
                input,
                output,
            })
        }
    }

    pub fn output_view(
        &self,
        gpu: &Gpu,
        texture: &ID3D11Texture2D,
    ) -> Result<ID3D11VideoProcessorOutputView> {
        let desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
            ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 },
            },
        };
        let mut view = None;
        // SAFETY: textura e enumerador do mesmo dispositivo; saída válida.
        unsafe {
            gpu.video_device.CreateVideoProcessorOutputView(
                texture,
                &self.enumerator,
                &desc,
                Some(&mut view),
            )?;
        }
        view.context("vista de saída nula")
    }

    /// Desenha `visible` pixels (a partir do canto) da entrada, centrados na saída.
    pub fn draw(
        &self,
        gpu: &Gpu,
        texture: &ID3D11Texture2D,
        slice: u32,
        visible: (u32, u32),
        output: &ID3D11VideoProcessorOutputView,
    ) -> Result<()> {
        if visible.0 == 0 || visible.1 == 0 {
            bail!("imagem de entrada vazia");
        }
        let source = to_win32(Rect {
            x: 0,
            y: 0,
            width: visible.0.min(self.input.0),
            height: visible.1.min(self.input.1),
        });
        let target = to_win32(Rect {
            x: 0,
            y: 0,
            width: self.output.0,
            height: self.output.1,
        });
        let dest = to_win32(letterbox::fit(visible, self.output));
        let desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
            FourCC: 0,
            ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_VPIV {
                    MipSlice: 0,
                    ArraySlice: slice,
                },
            },
        };
        // SAFETY: textura, vistas e processador são do mesmo dispositivo e vivem até o fim
        // da chamada; a vista de entrada, guardada em `ManuallyDrop`, é solta logo depois.
        unsafe {
            let mut view = None;
            gpu.video_device.CreateVideoProcessorInputView(
                texture,
                &self.enumerator,
                &desc,
                Some(&mut view),
            )?;
            let ctx = &gpu.video_context;
            ctx.VideoProcessorSetStreamSourceRect(&self.processor, 0, true, Some(&source));
            ctx.VideoProcessorSetStreamDestRect(&self.processor, 0, true, Some(&dest));
            ctx.VideoProcessorSetOutputTargetRect(&self.processor, true, Some(&target));
            let mut streams = [D3D11_VIDEO_PROCESSOR_STREAM {
                Enable: true.into(),
                pInputSurface: ManuallyDrop::new(view),
                ..Default::default()
            }];
            let result = ctx.VideoProcessorBlt(&self.processor, output, 0, &streams);
            ManuallyDrop::drop(&mut streams[0].pInputSurface);
            result.context("conversão de cor na GPU")
        }
    }
}
