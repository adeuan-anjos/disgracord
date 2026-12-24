//! Ícone na bandeja do sistema (a marca com o ponto do estado) e seu menu.
//!
//! Tudo roda em uma thread com janela oculta. A aplicação envia o estado com
//! [`Tray::set_state`] e recebe [`TrayCommand`].

use std::cell::RefCell;
use std::io;
use std::sync::mpsc::{Sender, channel};
use std::sync::{Arc, LazyLock, Mutex, PoisonError};
use std::thread::{self, JoinHandle};

use image::RgbaImage;
use image::imageops::{FilterType, resize};
use tokio::sync::mpsc::UnboundedSender;
use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateBitmap, CreateDIBSection, DIB_RGB_COLORS,
    DeleteObject,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Shell::{
    NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_MODIFY, NOTIFYICONDATAW,
    Shell_NotifyIconW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreateIconIndirect, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyIcon,
    DestroyMenu, DestroyWindow, DispatchMessageW, GetCursorPos, GetMessageW, GetSystemMetrics,
    HICON, ICONINFO, MENU_ITEM_FLAGS, MF_CHECKED, MF_GRAYED, MF_SEPARATOR, MF_STRING, MSG,
    PostMessageW, PostQuitMessage, RegisterClassW, RegisterWindowMessageW, SM_CXSMICON,
    SetForegroundWindow, TPM_NONOTIFY, TPM_RETURNCMD, TPM_RIGHTBUTTON, TrackPopupMenu,
    WINDOW_EX_STYLE, WM_APP, WM_CLOSE, WM_DESTROY, WM_LBUTTONUP, WM_NULL, WM_RBUTTONUP, WNDCLASSW,
    WS_OVERLAPPED,
};
use windows::core::{HSTRING, PCWSTR, w};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrayCommand {
    OpenUi,
    ToggleVoice,
    ToggleMute,
    ToggleDeafen,
    Quit,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TrayState {
    pub online: bool,
    pub in_voice: bool,
    pub muted: bool,
    pub deafened: bool,
    pub unread: bool,
}

type Color = [u8; 3];

impl TrayState {
    fn color(self) -> Color {
        if !self.online {
            [0x8A, 0x8F, 0x98] // cinza
        } else if self.muted {
            [0xE5, 0x48, 0x4D] // vermelho
        } else if self.in_voice {
            [0x6E, 0x6A, 0xF2] // roxo-azul
        } else {
            [0x3B, 0xB2, 0x73] // verde
        }
    }

    fn tooltip(self) -> &'static str {
        match self {
            Self { online: false, .. } => "Disgraçord — offline",
            Self { deafened: true, .. } => "Disgraçord — ensurdecido",
            Self { muted: true, .. } => "Disgraçord — microfone mutado",
            Self { in_voice: true, .. } => "Disgraçord — em chamada",
            Self { unread: true, .. } => "Disgraçord — mensagens não lidas",
            _ => "Disgraçord — conectado",
        }
    }
}

pub(crate) const BRAND_PNG: &[u8] = include_bytes!("../../../assets/tray-32.png");

/// A marca em RGBA com a cor multiplicada pelo alfa, para que os cantos
/// transparentes não escureçam o contorno ao reduzir. Decodificada uma vez.
static BRAND: LazyLock<RgbaImage> = LazyLock::new(|| {
    let mut image = image::load_from_memory(BRAND_PNG)
        .expect("a marca embutida é um PNG válido")
        .into_rgba8();
    for pixel in image.pixels_mut() {
        let [r, g, b, a] = pixel.0;
        let multiply = |c: u8| (u16::from(c) * u16::from(a) / 255) as u8;
        pixel.0 = [multiply(r), multiply(g), multiply(b), a];
    }
    image
});

/// Ponto sobre a marca, em frações do lado do ícone.
struct Dot {
    center: (f32, f32),
    radius: f32,
    color: Color,
}

impl Dot {
    /// Quanto do pixel fica dentro do ponto, com `margin` a mais de raio.
    fn coverage(&self, x: f32, y: f32, size: f32, margin: f32) -> f32 {
        let (dx, dy) = (x - self.center.0 * size, y - self.center.1 * size);
        ((self.radius + margin) * size + 0.5 - dx.hypot(dy)).clamp(0.0, 1.0)
    }
}

/// A marca com o ponto do estado embaixo à direita e, se houver não lidas,
/// outro em cima. Devolve BGRA de cima para baixo, com alfa não
/// pré-multiplicado.
fn render_icon(size: u32, state: TrayState) -> Vec<u8> {
    /// Vão transparente que separa cada ponto da marca.
    const GAP: f32 = 0.06;
    let status = Dot {
        center: (0.82, 0.82),
        radius: 0.17,
        color: state.color(),
    };
    let unread = state.unread.then_some(Dot {
        center: (0.86, 0.14),
        radius: 0.13,
        color: [0xFF, 0xD1, 0x4A],
    });
    let brand = resize(&*BRAND, size, size, FilterType::Triangle);
    let s = size as f32;
    let mut pixels = Vec::with_capacity((size * size * 4) as usize);
    for (column, row, pixel) in brand.enumerate_pixels() {
        let (x, y) = (column as f32 + 0.5, row as f32 + 0.5);
        // Contas com a cor multiplicada pelo alfa, de 0 a 255.
        let mut rgba = pixel.0.map(f32::from);
        for dot in [Some(&status), unread.as_ref()].into_iter().flatten() {
            let keep = 1.0 - dot.coverage(x, y, s, GAP);
            let inside = dot.coverage(x, y, s, 0.0);
            let [r, g, b] = dot.color.map(f32::from);
            for (channel, dot) in rgba.iter_mut().zip([r, g, b, 255.0]) {
                *channel = *channel * keep + dot * inside;
            }
        }
        let [r, g, b, a] = rgba;
        let straight = |c: f32| (c * 255.0 / a.max(1.0)).round() as u8;
        pixels.extend_from_slice(&[straight(b), straight(g), straight(r), a.round() as u8]);
    }
    pixels
}

struct Icon(HICON);

impl Icon {
    fn new(state: TrayState) -> windows::core::Result<Self> {
        // SAFETY: consulta sem pré-condições.
        let size = unsafe { GetSystemMetrics(SM_CXSMICON) }.clamp(16, 64);
        let pixels = render_icon(size as u32, state);
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: size,
                biHeight: -size, // de cima para baixo
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        // Máscara zerada (1 bit, linhas alinhadas a 16 bits): vale o alfa.
        let mask_bits = vec![0u8; (size as usize).div_ceil(16) * 2 * size as usize];
        // SAFETY: `bits` aponta para `size * size * 4` bytes enquanto `color`
        // existir. `CreateIconIndirect` copia os bitmaps, liberados em seguida.
        unsafe {
            let mut bits = std::ptr::null_mut();
            let color = CreateDIBSection(None, &info, DIB_RGB_COLORS, &mut bits, None, 0)?;
            std::ptr::copy_nonoverlapping(pixels.as_ptr(), bits.cast(), pixels.len());
            let mask = CreateBitmap(size, size, 1, 1, Some(mask_bits.as_ptr().cast()));
            let icon = CreateIconIndirect(&ICONINFO {
                fIcon: true.into(),
                xHotspot: 0,
                yHotspot: 0,
                hbmMask: mask,
                hbmColor: color,
            });
            let _ = DeleteObject(color.into());
            let _ = DeleteObject(mask.into());
            icon.map(Self)
        }
    }
}

impl Drop for Icon {
    fn drop(&mut self) {
        // SAFETY: ícone próprio, destruído uma vez.
        let _ = unsafe { DestroyIcon(self.0) };
    }
}

/// Ícone visível. Some da bandeja no `Drop`.
pub struct Tray {
    window: isize,
    state: Arc<Mutex<TrayState>>,
    thread: Option<JoinHandle<()>>,
}

impl Tray {
    pub fn start(commands: UnboundedSender<TrayCommand>) -> io::Result<Self> {
        let state = Arc::new(Mutex::new(TrayState::default()));
        let (ready_tx, ready_rx) = channel();
        let shared = Arc::clone(&state);
        let thread = thread::Builder::new()
            .name("tray".into())
            .spawn(move || run(shared, commands, &ready_tx))?;
        let window = ready_rx
            .recv()
            .map_err(|_| io::Error::other("a thread da bandeja terminou"))??;
        Ok(Self {
            window,
            state,
            thread: Some(thread),
        })
    }

    pub fn set_state(&self, state: TrayState) {
        let mut current = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if std::mem::replace(&mut *current, state) != state {
            self.post(WM_REFRESH);
        }
    }

    fn post(&self, message: u32) -> bool {
        // SAFETY: a janela só é destruída em resposta ao `WM_CLOSE` do `Drop`.
        unsafe {
            PostMessageW(
                Some(HWND(self.window as *mut _)),
                message,
                WPARAM(0),
                LPARAM(0),
            )
        }
        .is_ok()
    }
}

impl Drop for Tray {
    fn drop(&mut self) {
        if self.post(WM_CLOSE)
            && let Some(thread) = self.thread.take()
        {
            let _ = thread.join();
        }
    }
}

const CLASS_NAME: PCWSTR = w!("DisgracordTray");
const ICON_ID: u32 = 1;
const WM_ICON: u32 = WM_APP + 1;
const WM_REFRESH: u32 = WM_APP + 2;

struct Context {
    shared: Arc<Mutex<TrayState>>,
    commands: UnboundedSender<TrayCommand>,
    icon: Option<Icon>,
    /// O Explorer reiniciou e perdeu os ícones.
    taskbar_created: u32,
}

impl Context {
    fn state(&self) -> TrayState {
        *self.shared.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

thread_local! {
    static CONTEXT: RefCell<Option<Context>> = const { RefCell::new(None) };
}

fn run(
    shared: Arc<Mutex<TrayState>>,
    commands: UnboundedSender<TrayCommand>,
    ready: &Sender<io::Result<isize>>,
) {
    let window = match create_window() {
        Ok(window) => window,
        Err(error) => {
            let _ = ready.send(Err(error.into()));
            return;
        }
    };
    CONTEXT.set(Some(Context {
        shared,
        commands,
        icon: None,
        // SAFETY: texto constante terminado em zero.
        taskbar_created: unsafe { RegisterWindowMessageW(w!("TaskbarCreated")) },
    }));
    // Sem Explorer (ex.: ainda iniciando) isto falha; `TaskbarCreated` resolve.
    show_icon(window, true);
    let _ = ready.send(Ok(window.0 as isize));

    let mut message = MSG::default();
    // SAFETY: laço de mensagens padrão desta thread.
    unsafe {
        while GetMessageW(&mut message, None, 0, 0).0 > 0 {
            DispatchMessageW(&message);
        }
    }
    CONTEXT.set(None);
}

/// Janela oculta comum: uma message-only não recebe `TaskbarCreated`.
fn create_window() -> windows::core::Result<HWND> {
    // SAFETY: procedimento `'static`; registrar a classe de novo é inofensivo.
    unsafe {
        let instance = HINSTANCE::from(GetModuleHandleW(None)?);
        RegisterClassW(&WNDCLASSW {
            lpfnWndProc: Some(window_proc),
            hInstance: instance,
            lpszClassName: CLASS_NAME,
            ..Default::default()
        });
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            CLASS_NAME,
            w!("Disgraçord"),
            WS_OVERLAPPED,
            0,
            0,
            0,
            0,
            None,
            None,
            Some(instance),
            None,
        )
    }
}

fn notify_data(window: HWND) -> NOTIFYICONDATAW {
    NOTIFYICONDATAW {
        cbSize: size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: window,
        uID: ICON_ID,
        ..Default::default()
    }
}

fn show_icon(window: HWND, add: bool) {
    CONTEXT.with_borrow_mut(|context| {
        let Some(context) = context else { return };
        let state = context.state();
        let icon = match Icon::new(state) {
            Ok(icon) => icon,
            Err(error) => {
                tracing::warn!(%error, "não foi possível desenhar o ícone");
                return;
            }
        };
        let mut data = notify_data(window);
        data.uFlags = NIF_ICON | NIF_MESSAGE | NIF_TIP;
        data.uCallbackMessage = WM_ICON;
        data.hIcon = icon.0;
        for (slot, unit) in data.szTip[..127]
            .iter_mut()
            .zip(state.tooltip().encode_utf16())
        {
            *slot = unit;
        }
        // SAFETY: `data` é válido durante a chamada e o ícone vive no contexto
        // até ser substituído.
        let shown =
            unsafe { Shell_NotifyIconW(if add { NIM_ADD } else { NIM_MODIFY }, &data) }.as_bool();
        if !shown {
            tracing::debug!("a bandeja não aceitou o ícone");
        }
        context.icon = Some(icon);
    });
}

fn send(command: TrayCommand) {
    CONTEXT.with_borrow(|context| {
        if let Some(context) = context {
            let _ = context.commands.send(command);
        }
    });
}

extern "system" fn window_proc(window: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_ICON => {
            match lparam.0 as u32 {
                // Um clique duplo também passa por aqui; a aplicação ignora repetidos.
                WM_LBUTTONUP => send(TrayCommand::OpenUi),
                WM_RBUTTONUP => {
                    if let Some(command) = show_menu(window) {
                        send(command);
                    }
                }
                _ => {}
            }
            return LRESULT(0);
        }
        WM_REFRESH => {
            show_icon(window, false);
            return LRESULT(0);
        }
        WM_CLOSE => {
            // SAFETY: janela e ícone desta thread.
            unsafe {
                let _ = Shell_NotifyIconW(NIM_DELETE, &notify_data(window));
                let _ = DestroyWindow(window);
            }
            return LRESULT(0);
        }
        WM_DESTROY => {
            // SAFETY: encerra o laço desta thread.
            unsafe { PostQuitMessage(0) };
            return LRESULT(0);
        }
        // O menu roda um laço de mensagens próprio, então o contexto pode
        // estar emprestado só por chamadas curtas: nunca durante o menu.
        _ => {
            let restarted = CONTEXT.with_borrow(|c| {
                c.as_ref()
                    .is_some_and(|c| c.taskbar_created != 0 && c.taskbar_created == msg)
            });
            if restarted {
                show_icon(window, true);
                return LRESULT(0);
            }
        }
    }
    // SAFETY: repasse padrão.
    unsafe { DefWindowProcW(window, msg, wparam, lparam) }
}

fn menu_items(state: TrayState) -> [Option<(TrayCommand, &'static str, MENU_ITEM_FLAGS)>; 6] {
    let enabled = if state.online {
        MF_STRING
    } else {
        MF_STRING | MF_GRAYED
    };
    let checked = |on| if on { MF_CHECKED } else { MF_STRING };
    let voice = if state.in_voice {
        "Sair da Voz"
    } else {
        "Entrar na Voz"
    };
    [
        Some((TrayCommand::OpenUi, "Abrir Disgraçord", MF_STRING)),
        Some((TrayCommand::ToggleVoice, voice, enabled)),
        Some((
            TrayCommand::ToggleMute,
            "Mutar Microfone",
            checked(state.muted),
        )),
        Some((
            TrayCommand::ToggleDeafen,
            "Ensurdecer (Deafen)",
            checked(state.deafened),
        )),
        None,
        Some((TrayCommand::Quit, "Encerrar Disgraçord", MF_STRING)),
    ]
}

/// Bloqueia até a escolha; as mensagens da thread continuam sendo atendidas.
fn show_menu(window: HWND) -> Option<TrayCommand> {
    let state = CONTEXT.with_borrow(|c| c.as_ref().map(Context::state))?;
    let items = menu_items(state);
    // SAFETY: o menu é destruído no fim e os textos vivem durante `AppendMenuW`.
    let chosen = unsafe {
        let menu = CreatePopupMenu().ok()?;
        for (index, item) in items.iter().enumerate() {
            let _ = match item {
                Some((_, text, flags)) => {
                    AppendMenuW(menu, *flags, index + 1, &HSTRING::from(*text))
                }
                None => AppendMenuW(menu, MF_SEPARATOR, 0, None),
            };
        }
        let mut cursor = POINT::default();
        let _ = GetCursorPos(&mut cursor);
        // Sem o foco, o menu não fecharia ao clicar fora dele.
        let _ = SetForegroundWindow(window);
        let chosen = TrackPopupMenu(
            menu,
            TPM_RETURNCMD | TPM_NONOTIFY | TPM_RIGHTBUTTON,
            cursor.x,
            cursor.y,
            None,
            window,
            None,
        );
        let _ = PostMessageW(Some(window), WM_NULL, WPARAM(0), LPARAM(0));
        let _ = DestroyMenu(menu);
        chosen.0
    };
    let index = usize::try_from(chosen).ok()?.checked_sub(1)?;
    items.get(index)?.map(|(command, ..)| command)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pixel(icon: &[u8], size: usize, x: usize, y: usize) -> [u8; 4] {
        icon[(y * size + x) * 4..][..4].try_into().unwrap()
    }

    #[test]
    fn icon_shows_the_brand_state_and_unread_dot() {
        let online = TrayState {
            online: true,
            ..TrayState::default()
        };
        let in_voice = TrayState {
            in_voice: true,
            ..online
        };
        let muted = TrayState {
            muted: true,
            ..in_voice
        };
        for size in [16usize, 32] {
            let states = [TrayState::default(), online, in_voice, muted];
            let icons = states.map(|s| render_icon(size as u32, s));
            for (icon, state) in icons.iter().zip(states) {
                let [r, g, b] = state.color();
                let dot = size * 25 / 32;
                assert_eq!(pixel(icon, size, dot, dot), [b, g, r, 255]);
                // O estado não muda a marca.
                let center = pixel(icon, size, size / 2, size / 2);
                assert_eq!(center[3], 255);
                assert_eq!(center, pixel(&icons[0], size, size / 2, size / 2));
                assert_eq!(pixel(icon, size, 0, 0)[3], 0, "canto transparente");
            }
            let unread = TrayState {
                unread: true,
                ..online
            };
            let dot = pixel(
                &render_icon(size as u32, unread),
                size,
                size * 26 / 32,
                size * 6 / 32,
            );
            assert_eq!(dot, [0x4A, 0xD1, 0xFF, 255]);
        }
    }

    #[test]
    fn menu_reflects_the_state() {
        let offline = menu_items(TrayState::default());
        assert!(offline[1].unwrap().2.contains(MF_GRAYED));
        let items = menu_items(TrayState {
            online: true,
            in_voice: true,
            muted: true,
            ..TrayState::default()
        });
        assert_eq!(items[1].unwrap().1, "Sair da Voz");
        assert!(items[2].unwrap().2.contains(MF_CHECKED));
        assert!(!items[3].unwrap().2.contains(MF_CHECKED));
    }

    #[test]
    fn tray_starts_updates_and_stops() {
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let tray = Tray::start(tx).unwrap();
        tray.set_state(TrayState {
            online: true,
            unread: true,
            ..TrayState::default()
        });
        drop(tray);
    }
}
