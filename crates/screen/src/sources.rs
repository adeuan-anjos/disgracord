//! Monitores e janelas que podem ser compartilhados, com miniatura.

use std::fmt;
use std::str::FromStr;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use base64::Engine;
use serde::{Serialize, Serializer};
use windows::Graphics::Capture::GraphicsCaptureItem;
use windows::Win32::Devices::Display::*;
use windows::Win32::Foundation::{CloseHandle, HWND, LPARAM, RECT};
use windows::Win32::Graphics::Dwm::{
    DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS, DwmGetWindowAttribute,
};
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::Storage::FileSystem::{
    GetFileVersionInfoSizeW, GetFileVersionInfoW, VerQueryValueW,
};
use windows::Win32::Storage::Xps::{PRINT_WINDOW_FLAGS, PrintWindow};
use windows::Win32::System::Threading::{
    OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{BOOL, HSTRING, PWSTR, factory};

const THUMBNAIL: (i32, i32) = (320, 180);
/// Prazo para as miniaturas: uma janela travada só fica sem a dela.
const THUMBNAIL_BUDGET: Duration = Duration::from_millis(600);

/// Identificador estável enquanto a fonte existir: `monitor:DISPLAY1` ou `window:<hwnd>:<pid>`.
/// O PID evita que um HWND reaproveitado aponte para a janela de outro programa.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SourceId {
    Monitor(u32),
    Window { hwnd: isize, pid: u32 },
}

impl fmt::Display for SourceId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Monitor(number) => write!(f, "monitor:DISPLAY{number}"),
            Self::Window { hwnd, pid } => write!(f, "window:{hwnd:x}:{pid}"),
        }
    }
}

impl FromStr for SourceId {
    type Err = anyhow::Error;

    fn from_str(text: &str) -> Result<Self> {
        let parse = || {
            if let Some(number) = text.strip_prefix("monitor:DISPLAY") {
                return number.parse().ok().map(Self::Monitor);
            }
            let (hwnd, pid) = text.strip_prefix("window:")?.split_once(':')?;
            Some(Self::Window {
                hwnd: isize::from_str_radix(hwnd, 16).ok()?,
                pid: pid.parse().ok()?,
            })
        };
        parse().ok_or_else(|| anyhow!("identificador de fonte inválido"))
    }
}

impl Serialize for SourceId {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SourceKind {
    Monitor,
    Window,
}

/// O título é dado pessoal: vai só para o seletor, nunca para os logs.
#[derive(Clone, Serialize)]
pub struct Source {
    pub id: SourceId,
    pub kind: SourceKind,
    pub title: String,
    /// Nome do programa; vazio para monitores.
    pub app: String,
    pub width: u32,
    pub height: u32,
    pub primary: bool,
    /// Janela minimizada: pode ser escolhida, mas só há imagem depois de restaurada.
    pub minimized: bool,
    /// JPEG em base64, até 320x180.
    pub thumbnail: Option<String>,
}

/// Lista as fontes. Chame [`crate::enable_dpi_awareness`] antes, no início do processo.
///
/// As miniaturas de janelas travadas ficam em threads que só terminam com o processo, então
/// isto é próprio para um comando curto como `disgracord-screen list`.
pub fn list_sources() -> Result<Vec<Source>> {
    let mut sources = monitors();
    sources.extend(windows());
    let deadline = Instant::now() + THUMBNAIL_BUDGET;
    let (sender, receiver) = mpsc::channel();
    for (index, source) in sources.iter().enumerate() {
        if source.minimized {
            continue;
        }
        let (id, sender) = (source.id, sender.clone());
        std::thread::Builder::new()
            .name("thumbnail".into())
            .spawn(move || {
                let _ = sender.send((index, thumbnail(id)));
            })?;
    }
    drop(sender);
    while let Ok((index, image)) =
        receiver.recv_timeout(deadline.saturating_duration_since(Instant::now()))
    {
        sources[index].thumbnail = image;
    }
    Ok(sources)
}

fn monitor_handles() -> Vec<(HMONITOR, MONITORINFOEXW)> {
    extern "system" fn collect(monitor: HMONITOR, _: HDC, _: *mut RECT, out: LPARAM) -> BOOL {
        // SAFETY: `out` é o vetor emprestado a `EnumDisplayMonitors`, que é síncrona.
        unsafe { (*(out.0 as *mut Vec<HMONITOR>)).push(monitor) };
        true.into()
    }
    let mut handles: Vec<HMONITOR> = Vec::new();
    // SAFETY: o callback só roda durante a chamada, com `handles` vivo.
    unsafe {
        let _ = EnumDisplayMonitors(
            None,
            None,
            Some(collect),
            LPARAM((&raw mut handles) as isize),
        );
    }
    handles
        .into_iter()
        .filter_map(|handle| {
            let mut info = MONITORINFOEXW::default();
            info.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
            // SAFETY: `cbSize` diz ao Windows que a estrutura é a estendida.
            unsafe { GetMonitorInfoW(handle, (&raw mut info).cast()) }
                .as_bool()
                .then_some((handle, info))
        })
        .collect()
}

/// Número em `\\.\DISPLAY<n>`.
fn monitor_number(info: &MONITORINFOEXW) -> Option<u32> {
    let name = wide_to_string(&info.szDevice);
    name.rsplit("DISPLAY").next()?.parse().ok()
}

fn monitors() -> Vec<Source> {
    let mut out: Vec<_> = monitor_handles()
        .into_iter()
        .filter_map(|(_, info)| {
            let number = monitor_number(&info)?;
            let area = info.monitorInfo.rcMonitor;
            Some(Source {
                id: SourceId::Monitor(number),
                kind: SourceKind::Monitor,
                title: format!("Tela {number}"),
                app: String::new(),
                width: (area.right - area.left) as u32,
                height: (area.bottom - area.top) as u32,
                primary: info.monitorInfo.dwFlags & MONITORINFOF_PRIMARY != 0,
                minimized: false,
                thumbnail: None,
            })
        })
        .collect();
    out.sort_by_key(|source| !source.primary);
    out
}

fn windows() -> Vec<Source> {
    extern "system" fn collect(hwnd: HWND, out: LPARAM) -> BOOL {
        // SAFETY: `out` é o vetor emprestado a `EnumWindows`, que é síncrona.
        let out = unsafe { &mut *(out.0 as *mut Vec<Source>) };
        out.extend(describe_window(hwnd));
        true.into()
    }
    let mut out: Vec<Source> = Vec::new();
    // SAFETY: o callback só roda durante a chamada, com `out` vivo.
    unsafe {
        let _ = EnumWindows(Some(collect), LPARAM((&raw mut out) as isize));
    }
    out
}

/// Só usa consultas que não enviam mensagem à janela: uma janela travada não atrasa a lista.
fn describe_window(hwnd: HWND) -> Option<Source> {
    // SAFETY: `hwnd` pode deixar de existir a qualquer momento; todas as chamadas toleram
    // isso, e os ponteiros de saída vivem durante cada uma.
    unsafe {
        if !IsWindowVisible(hwnd).as_bool() {
            return None;
        }
        let style = WINDOW_EX_STYLE(GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32);
        let owned = GetWindow(hwnd, GW_OWNER).is_ok_and(|owner| !owner.is_invalid());
        if style.contains(WS_EX_TOOLWINDOW) || (owned && !style.contains(WS_EX_APPWINDOW)) {
            return None;
        }
        // "Cloaked": existe mas não aparece (outra área de trabalho, app suspenso).
        let mut cloaked = 0u32;
        let _ = DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED,
            (&raw mut cloaked).cast(),
            size_of::<u32>() as u32,
        );
        let mut title = [0u16; 256];
        let length = InternalGetWindowText(hwnd, &mut title);
        let mut class = [0u16; 64];
        GetClassNameW(hwnd, &mut class);
        if cloaked != 0 || length == 0 || wide_to_string(&class) == "Progman" {
            return None;
        }
        let mut pid = 0;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        let (program, app) = program(pid);
        if program.to_ascii_lowercase().starts_with("disgracord") {
            return None;
        }
        let minimized = IsIconic(hwnd).as_bool();
        let area = if minimized {
            let mut placement = WINDOWPLACEMENT {
                length: size_of::<WINDOWPLACEMENT>() as u32,
                ..Default::default()
            };
            GetWindowPlacement(hwnd, &mut placement).ok()?;
            placement.rcNormalPosition
        } else {
            window_bounds(hwnd)?
        };
        let (width, height) = (area.right - area.left, area.bottom - area.top);
        if width < 32 || height < 32 {
            return None;
        }
        Some(Source {
            id: SourceId::Window {
                hwnd: hwnd.0 as isize,
                pid,
            },
            kind: SourceKind::Window,
            title: wide_to_string(&title),
            app,
            width: width as u32,
            height: height as u32,
            primary: false,
            minimized,
            thumbnail: None,
        })
    }
}

/// Retângulo visível, sem as bordas invisíveis de redimensionar.
fn window_bounds(hwnd: HWND) -> Option<RECT> {
    let mut area = RECT::default();
    // SAFETY: ponteiro e tamanho descrevem `area`.
    unsafe {
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_EXTENDED_FRAME_BOUNDS,
            (&raw mut area).cast(),
            size_of::<RECT>() as u32,
        )
        .or_else(|_| GetWindowRect(hwnd, &mut area))
        .ok()?;
    }
    Some(area)
}

/// Nome do executável (sem extensão) e nome de exibição do programa.
fn program(pid: u32) -> (String, String) {
    let mut path = [0u16; 1024];
    let mut length = path.len() as u32;
    // SAFETY: o handle é fechado aqui; `length` limita a escrita ao tamanho de `path`.
    let result = unsafe {
        OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).and_then(|process| {
            let result = QueryFullProcessImageNameW(
                process,
                PROCESS_NAME_WIN32,
                PWSTR(path.as_mut_ptr()),
                &mut length,
            );
            let _ = CloseHandle(process);
            result
        })
    };
    if result.is_err() {
        return Default::default();
    }
    let path = wide_to_string(&path);
    let file = path.rsplit('\\').next().unwrap_or_default();
    let stem = file.rsplit_once('.').map_or(file, |(stem, _)| stem);
    let name = match stem {
        // Moldura comum dos apps da loja: o nome útil está no título da janela.
        "ApplicationFrameHost" => String::new(),
        _ => file_description(&path).unwrap_or_else(|| stem.to_owned()),
    };
    (stem.to_owned(), name)
}

/// "FileDescription" do executável, o nome que o Gerenciador de Tarefas mostra.
fn file_description(path: &str) -> Option<String> {
    let path = HSTRING::from(path);
    // SAFETY: `data` tem o tamanho pedido pelo Windows, e os ponteiros devolvidos por
    // `VerQueryValueW` apontam para dentro dele.
    unsafe {
        let size = GetFileVersionInfoSizeW(&path, None);
        if size == 0 {
            return None;
        }
        let mut data = vec![0u8; size as usize];
        GetFileVersionInfoW(&path, None, size, data.as_mut_ptr().cast()).ok()?;
        let query = |key: &HSTRING| {
            let (mut value, mut length) = (std::ptr::null_mut(), 0);
            VerQueryValueW(data.as_ptr().cast(), key, &mut value, &mut length)
                .as_bool()
                .then_some((value, length as usize))
        };
        let (table, length) = query(&HSTRING::from("\\VarFileInfo\\Translation"))?;
        if length < 4 {
            return None;
        }
        let [language, page] = table.cast::<[u16; 2]>().read_unaligned();
        let key = format!("\\StringFileInfo\\{language:04x}{page:04x}\\FileDescription");
        let (text, length) = query(&HSTRING::from(key))?;
        let text = wide_to_string(std::slice::from_raw_parts(text.cast::<u16>(), length));
        let text = text.trim();
        (!text.is_empty()).then(|| text.to_owned())
    }
}

fn wide_to_string(text: &[u16]) -> String {
    let end = text.iter().position(|&c| c == 0).unwrap_or(text.len());
    String::from_utf16_lossy(&text[..end])
}

/// Objetos GDI de uma miniatura, liberados juntos.
struct Canvas {
    dc: HDC,
    bitmap: HBITMAP,
    previous: HGDIOBJ,
}

impl Canvas {
    fn new(width: i32, height: i32) -> Option<Self> {
        // SAFETY: o DC da tela é devolvido aqui; os outros objetos, no `Drop`.
        unsafe {
            let screen = GetDC(None);
            let dc = CreateCompatibleDC(Some(screen));
            let bitmap = CreateCompatibleBitmap(screen, width, height);
            ReleaseDC(None, screen);
            if bitmap.is_invalid() {
                let _ = DeleteDC(dc);
                return None;
            }
            let previous = SelectObject(dc, bitmap.into());
            Some(Self {
                dc,
                bitmap,
                previous,
            })
        }
    }

    /// Reduz `source` para esta tela.
    fn shrink(&self, size: (i32, i32), source: HDC, area: RECT) -> bool {
        // SAFETY: os dois DCs estão vivos.
        unsafe {
            SetStretchBltMode(self.dc, HALFTONE);
            StretchBlt(
                self.dc,
                0,
                0,
                size.0,
                size.1,
                Some(source),
                area.left,
                area.top,
                area.right - area.left,
                area.bottom - area.top,
                SRCCOPY,
            )
            .as_bool()
        }
    }

    fn jpeg(&self, (width, height): (i32, i32)) -> Option<String> {
        let mut pixels = vec![0u8; (width * height * 4) as usize];
        let mut info = BITMAPINFO {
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
        // SAFETY: `pixels` comporta `height` linhas de 32 bits; altura negativa = de cima
        // para baixo.
        let lines = unsafe {
            GetDIBits(
                self.dc,
                self.bitmap,
                0,
                height as u32,
                Some(pixels.as_mut_ptr().cast()),
                &mut info,
                DIB_RGB_COLORS,
            )
        };
        if lines == 0 {
            return None;
        }
        let mut jpeg = Vec::new();
        jpeg_encoder::Encoder::new(&mut jpeg, 75)
            .encode(
                &pixels,
                width as u16,
                height as u16,
                jpeg_encoder::ColorType::Bgra,
            )
            .ok()?;
        Some(base64::engine::general_purpose::STANDARD.encode(jpeg))
    }
}

impl Drop for Canvas {
    fn drop(&mut self) {
        // SAFETY: objetos criados em `new`; o bitmap só pode ser apagado fora do DC.
        unsafe {
            SelectObject(self.dc, self.previous);
            let _ = DeleteObject(self.bitmap.into());
            let _ = DeleteDC(self.dc);
        }
    }
}

fn thumbnail(id: SourceId) -> Option<String> {
    let fit = |area: RECT| {
        let (w, h) = (area.right - area.left, area.bottom - area.top);
        let scale = (f64::from(THUMBNAIL.0) / f64::from(w))
            .min(f64::from(THUMBNAIL.1) / f64::from(h))
            .min(1.0);
        let side = |v: i32| ((f64::from(v) * scale).round() as i32).max(1);
        (side(w), side(h))
    };
    match id {
        SourceId::Monitor(_) => {
            let handle = monitor_of(id)?;
            let (_, info) = monitor_handles().into_iter().find(|(h, _)| *h == handle)?;
            let area = info.monitorInfo.rcMonitor;
            let size = fit(area);
            let small = Canvas::new(size.0, size.1)?;
            // SAFETY: o DC da tela é devolvido logo após a cópia.
            unsafe {
                let screen = GetDC(None);
                let copied = small.shrink(size, screen, area);
                ReleaseDC(None, screen);
                copied.then(|| small.jpeg(size)).flatten()
            }
        }
        SourceId::Window { hwnd, .. } => {
            let hwnd = HWND(hwnd as *mut _);
            // SAFETY: consulta que só lê o estado mantido pelo Windows.
            if unsafe { IsHungAppWindow(hwnd) }.as_bool() {
                return None;
            }
            let bounds = window_bounds(hwnd)?;
            let mut outer = RECT::default();
            // SAFETY: ponteiro de saída válido.
            unsafe { GetWindowRect(hwnd, &mut outer).ok()? };
            let full = Canvas::new(outer.right - outer.left, outer.bottom - outer.top)?;
            // PW_RENDERFULLCONTENT (WinUser.h): inclui o que é desenhado por GPU.
            const FULL_CONTENT: PRINT_WINDOW_FLAGS = PRINT_WINDOW_FLAGS(2);
            // SAFETY: DC vivo. Bloqueia se a janela travar agora; quem lista tem prazo.
            if !unsafe { PrintWindow(hwnd, full.dc, FULL_CONTENT) }.as_bool() {
                return None;
            }
            let area = RECT {
                left: bounds.left - outer.left,
                top: bounds.top - outer.top,
                right: bounds.right - outer.left,
                bottom: bounds.bottom - outer.top,
            };
            let size = fit(area);
            let small = Canvas::new(size.0, size.1)?;
            small
                .shrink(size, full.dc, area)
                .then(|| small.jpeg(size))
                .flatten()
        }
    }
}

/// A fonte ainda existe?
pub(crate) fn exists(id: SourceId) -> bool {
    monitor_of(id).is_some()
}

/// Monitor da fonte: o próprio, ou aquele em que está a maior parte da janela.
pub(crate) fn monitor_of(id: SourceId) -> Option<HMONITOR> {
    match id {
        SourceId::Monitor(number) => monitor_handles()
            .into_iter()
            .find(|(_, info)| monitor_number(info) == Some(number))
            .map(|(handle, _)| handle),
        SourceId::Window { hwnd, pid } => {
            let hwnd = HWND(hwnd as *mut _);
            let mut owner = 0;
            // SAFETY: chamadas que toleram um HWND inexistente.
            unsafe {
                GetWindowThreadProcessId(hwnd, Some(&mut owner));
                (owner == pid && owner != 0)
                    .then(|| MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST))
            }
        }
    }
}

pub(crate) fn capture_item(id: SourceId) -> Result<GraphicsCaptureItem> {
    let interop = factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()
        .context("captura de tela indisponível (requer Windows 10 1903 ou mais novo)")?;
    let Some(monitor) = monitor_of(id) else {
        bail!("a fonte escolhida não existe mais");
    };
    // SAFETY: handles conferidos acima; se deixarem de existir, a chamada só falha.
    unsafe {
        match id {
            SourceId::Monitor(_) => interop.CreateForMonitor(monitor),
            SourceId::Window { hwnd, .. } => interop.CreateForWindow(HWND(hwnd as *mut _)),
        }
    }
    .context("esta fonte não pode ser capturada")
}

/// Brilho do branco SDR do monitor em scRGB (1,0 = 80 nits), ajustado pelo usuário nas
/// configurações de HDR do Windows.
pub(crate) fn sdr_white_level(monitor: HMONITOR) -> f32 {
    const COMMON: f32 = 2.5;
    let find = || {
        let (_, info) = monitor_handles().into_iter().find(|(h, _)| *h == monitor)?;
        let (mut paths, mut modes) = (0, 0);
        // SAFETY: os vetores têm os tamanhos informados pelo Windows, e cada cabeçalho traz o
        // tamanho da própria estrutura.
        unsafe {
            GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS, &mut paths, &mut modes)
                .ok()
                .ok()?;
            let mut path = vec![DISPLAYCONFIG_PATH_INFO::default(); paths as usize];
            let mut mode = vec![DISPLAYCONFIG_MODE_INFO::default(); modes as usize];
            QueryDisplayConfig(
                QDC_ONLY_ACTIVE_PATHS,
                &mut paths,
                path.as_mut_ptr(),
                &mut modes,
                mode.as_mut_ptr(),
                None,
            )
            .ok()
            .ok()?;
            path.iter().take(paths as usize).find_map(|path| {
                let mut name = DISPLAYCONFIG_SOURCE_DEVICE_NAME::default();
                name.header.r#type = DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME;
                name.header.size = size_of_val(&name) as u32;
                name.header.adapterId = path.sourceInfo.adapterId;
                name.header.id = path.sourceInfo.id;
                if DisplayConfigGetDeviceInfo(&mut name.header) != 0
                    || name.viewGdiDeviceName != info.szDevice
                {
                    return None;
                }
                let mut level = DISPLAYCONFIG_SDR_WHITE_LEVEL::default();
                level.header.r#type = DISPLAYCONFIG_DEVICE_INFO_GET_SDR_WHITE_LEVEL;
                level.header.size = size_of_val(&level) as u32;
                level.header.adapterId = path.targetInfo.adapterId;
                level.header.id = path.targetInfo.id;
                (DisplayConfigGetDeviceInfo(&mut level.header) == 0)
                    .then_some(level.SDRWhiteLevel as f32 / 1000.0)
            })
        }
    };
    find().filter(|&level| level >= 1.0).unwrap_or(COMMON)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn source_ids_round_trip() {
        for id in [
            SourceId::Monitor(2),
            SourceId::Window {
                hwnd: 0x1a2b,
                pid: 77,
            },
        ] {
            assert_eq!(id.to_string().parse::<SourceId>().unwrap(), id);
        }
        for bad in ["", "monitor:", "window:12", "window:zz:1", "DISPLAY1"] {
            assert!(bad.parse::<SourceId>().is_err());
        }
    }
}
