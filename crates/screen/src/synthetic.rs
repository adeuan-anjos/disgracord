//! Fonte de teste: janela animada com texto rolando e ruído, para medir sem capturar nada
//! do usuário. Com `load`, também ocupa a GPU como um jogo pesado.

use std::io::Write;

use anyhow::{Context, Result};
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Direct3D::D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{Interface, w};

use crate::gpu::{self, Gpu};
use crate::sources::SourceId;
use crate::tonemap::{constants, shaders};
use crate::{HEIGHT, WIDTH};

/// Texto na esquerda (rolando na vertical), degradê com listras em movimento na direita e
/// uma faixa de ruído que muda a cada quadro, o pior caso para o encoder.
const STRIPS: u32 = 20;
const HLSL: &str = r"
cbuffer C : register(b0) { float time; float load; float scene; float calm; };
Texture2D<float4> text : register(t0);
float4 vs(uint id : SV_VertexID) : SV_Position {
    float2 uv = float2((id << 1) & 2, id & 2);
    return float4(uv * float2(2, -2) + float2(-1, 1), 0, 1);
}
float hash(float3 p) {
    p = frac(p * 0.1031);
    p += dot(p, p.zyx + 31.32);
    return frac((p.x + p.y) * p.z);
}
float4 ps(float4 pos : SV_Position) : SV_Target {
    int2 p = int2(pos.xy);
    bool other = frac(scene / 2) > 0.25;
    if (other) p = int2(1919 - p.x, p.y);
    float3 c;
    if (p.x < 960) {
        c = text.Load(int3(p.x, (p.y + int(time * 240)) % 1080, 0)).rgb;
    } else if (p.y > 810 && calm == 0) {
        c = hash(float3(p / 2, floor(time * 60)));
    } else {
        float stripe = step(0.5, frac((pos.x + pos.y * 0.5) / 120 - time * 2));
        c = lerp(float3(pos.x / 1920, pos.y / 1080, 0.5 + 0.5 * sin(time)), 0.15, stripe * 0.7);
    }
    if (other) c = 1 - c;
    float waste = 0;
    [loop] for (int i = 0; i < int(load); i++) waste = sin(waste + i * 0.001 + pos.x);
    return float4(c + waste * 1e-6, 1);
}
";

#[derive(Debug, Clone, Default, clap::Args)]
pub struct SyntheticOptions {
    /// Fonte de teste: iterações por pixel para ocupar a GPU.
    #[arg(long, default_value_t = 0)]
    pub load: u32,
    /// Fonte de teste: quadros por segundo do conteúdo, como um jogo lento (0 = máximo).
    #[arg(long, default_value_t = 0)]
    pub source_fps: u32,
    /// Fonte de teste: segundos entre trocas de cena (0 = nenhuma).
    #[arg(long, default_value_t = 0)]
    pub cut_every: u32,
    /// Fonte de teste: sem a faixa de ruído, que sozinha gasta uns 5 Mbps.
    #[arg(long)]
    pub calm: bool,
    /// Fonte de teste: imagem parada.
    #[arg(long)]
    pub still: bool,
}

impl SyntheticOptions {
    pub(crate) fn to_args(&self) -> Vec<String> {
        let mut args = Vec::new();
        for (name, value) in [
            ("--load", self.load),
            ("--source-fps", self.source_fps),
            ("--cut-every", self.cut_every),
        ] {
            args.extend([name.to_owned(), value.to_string()]);
        }
        for (name, on) in [("--calm", self.calm), ("--still", self.still)] {
            args.extend(on.then(|| name.to_owned()));
        }
        args
    }
}

/// Abre a janela e anima até a entrada padrão fechar. Escreve o identificador da fonte na
/// primeira linha da saída.
pub fn run(adapter: Option<u32>, options: &SyntheticOptions) -> Result<()> {
    // Morre junto com o processo que a abriu.
    std::thread::spawn(|| {
        let _ = std::io::copy(&mut std::io::stdin(), &mut std::io::sink());
        std::process::exit(0);
    });
    let adapters = gpu::adapters()?;
    let adapter = adapters
        .iter()
        .find(|a| adapter.is_none_or(|index| a.index == index))
        .context("placa de vídeo inexistente")?;
    let gpu = Gpu::new(adapter)?;
    let hwnd = window()?;
    let (vs, ps) = shaders(&gpu.device, HLSL)?;
    let params = constants(&gpu.device, &[0.0; 4])?;
    let text = text_texture(&gpu)?;

    // SAFETY: recursos do mesmo dispositivo, vivos durante todo o laço; as mensagens são da
    // janela criada nesta thread.
    unsafe {
        let mut text_view = None;
        gpu.device
            .CreateShaderResourceView(&text, None, Some(&mut text_view))?;
        let factory: IDXGIFactory2 = gpu
            .device
            .cast::<IDXGIDevice>()?
            .GetAdapter()?
            .GetParent()?;
        let swapchain = factory.CreateSwapChainForHwnd(
            &gpu.device,
            hwnd,
            &DXGI_SWAP_CHAIN_DESC1 {
                Width: WIDTH,
                Height: HEIGHT,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
                BufferCount: 3,
                SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
                ..Default::default()
            },
            None,
            None,
        )?;
        let buffer: ID3D11Texture2D = swapchain.GetBuffer(0)?;
        let mut target = None;
        gpu.device
            .CreateRenderTargetView(&buffer, None, Some(&mut target))?;

        let mut pid = 0;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        let id = SourceId::Window {
            hwnd: hwnd.0 as isize,
            pid,
        };
        println!("{id}");
        std::io::stdout().flush()?;

        let start = std::time::Instant::now();
        let c = &gpu.context;
        loop {
            let mut msg = MSG::default();
            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                if msg.message == WM_QUIT {
                    return Ok(());
                }
                DispatchMessageW(&msg);
            }
            let mut time = start.elapsed().as_secs_f32();
            let fps = options.source_fps as f32;
            if fps > 0.0 {
                time = (time * fps).floor() / fps;
            }
            let scene = match options.cut_every {
                0 => 0.0,
                every => (time / every as f32).floor(),
            };
            let data = [
                time,
                options.load as f32,
                scene,
                f32::from(u8::from(options.calm)),
            ];
            c.UpdateSubresource(&params, 0, None, data.as_ptr().cast(), 0, 0);
            c.OMSetRenderTargets(Some(std::slice::from_ref(&target)), None);

            c.IASetPrimitiveTopology(D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            c.VSSetShader(&vs, None);
            c.PSSetShader(&ps, None);
            c.PSSetConstantBuffers(0, Some(&[Some(params.clone())]));
            c.PSSetShaderResources(0, Some(std::slice::from_ref(&text_view)));
            // Em faixas, porque um jogo faz muitos desenhos curtos: um só, da tela inteira,
            // não daria à GPU ponto algum para atender outro processo.
            for strip in 0..STRIPS {
                let height = HEIGHT / STRIPS;
                c.RSSetViewports(Some(&[D3D11_VIEWPORT {
                    TopLeftY: (strip * height) as f32,
                    Width: WIDTH as f32,
                    Height: height as f32,
                    MaxDepth: 1.0,
                    ..Default::default()
                }]));
                c.Draw(3, 0);
            }
            // Com carga não há vsync: a GPU fica ocupada o tempo todo, como num jogo sem limite.
            swapchain
                .Present(u32::from(options.load == 0), DXGI_PRESENT(0))
                .ok()?;
            if options.still {
                // Nada mais é desenhado: só mensagens (mover, redimensionar, minimizar).
                while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
                    DispatchMessageW(&msg);
                }
                return Ok(());
            }
        }
    }
}

fn window() -> Result<HWND> {
    unsafe extern "system" fn procedure(h: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
        // SAFETY: repasse dos argumentos recebidos do Windows.
        unsafe {
            if msg == WM_DESTROY {
                PostQuitMessage(0);
            }
            DefWindowProcW(h, msg, wp, lp)
        }
    }
    // SAFETY: classe e janela criadas nesta thread, com nomes estáticos.
    unsafe {
        let instance = GetModuleHandleW(None)?.into();
        let class = w!("DisgracordScreenSynthetic");
        RegisterClassExW(&WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(procedure),
            hInstance: instance,
            hCursor: LoadCursorW(None, IDC_ARROW)?,
            lpszClassName: class,
            ..Default::default()
        });
        // Sem borda nem foco: não atrapalha quem usa a máquina durante o teste.
        let hwnd = CreateWindowExW(
            WS_EX_NOACTIVATE | WS_EX_APPWINDOW,
            class,
            w!("Disgraçord: fonte de teste"),
            WS_POPUP,
            0,
            0,
            WIDTH as i32,
            HEIGHT as i32,
            None,
            None,
            Some(instance),
            None,
        )?;
        let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        Ok(hwnd)
    }
}

/// Meia tela de texto pequeno, desenhado uma vez com GDI.
fn text_texture(gpu: &Gpu) -> Result<ID3D11Texture2D> {
    let (width, height) = (WIDTH as i32 / 2, HEIGHT as i32);
    let info = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: width,
            biHeight: -height,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };
    // SAFETY: a memória do bitmap (`width * height` pixels) vale até `DeleteObject`, depois
    // da cópia para a textura.
    unsafe {
        let dc = CreateCompatibleDC(None);
        let mut pixels = std::ptr::null_mut();
        let bitmap = CreateDIBSection(Some(dc), &info, DIB_RGB_COLORS, &mut pixels, None, 0)?;
        let previous = SelectObject(dc, bitmap.into());
        SetBkMode(dc, TRANSPARENT);
        for line in 0..height / 18 {
            let shade = 0x90 + (line as u32 * 37 % 0x70);
            SetTextColor(dc, COLORREF(shade << 16 | shade << 8 | (255 - shade / 3)));
            let mut text: Vec<u16> = format!(
                "{line:03}  O rato roeu a roupa do rei de Roma {:08x} fn main() {{ let x = {}; }}",
                line.wrapping_mul(0x9E37_79B1_u32 as i32),
                line * line
            )
            .encode_utf16()
            .collect();
            let mut area = RECT {
                left: 8,
                top: line * 18,
                right: width,
                bottom: (line + 1) * 18,
            };
            DrawTextW(dc, &mut text, &mut area, DT_SINGLELINE | DT_NOPREFIX);
        }
        let _ = GdiFlush();
        let texture = gpu.texture(
            (width as u32, height as u32),
            DXGI_FORMAT_B8G8R8A8_UNORM,
            D3D11_BIND_SHADER_RESOURCE,
        )?;
        gpu.context
            .UpdateSubresource(&texture, 0, None, pixels, width as u32 * 4, 0);
        SelectObject(dc, previous);
        let _ = DeleteObject(bitmap.into());
        let _ = DeleteDC(dc);
        Ok(texture)
    }
}
