//! Janela de exibição: barra de título escura própria e uma janela filha para o vídeo.
//!
//! A filha existe porque só ela recebe o swap chain; a barra é pintada com GDI e continua
//! respondendo mesmo sem vídeo. Tudo aqui roda numa thread que só processa mensagens:
//! arrastar ou redimensionar prende essa thread no laço do Windows, e não a do vídeo.

use std::cell::Cell;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::SyncSender;

use anyhow::Result;
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{DWMWA_USE_IMMERSIVE_DARK_MODE, DwmSetWindowAttribute};
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Power::{ES_CONTINUOUS, ES_DISPLAY_REQUIRED, SetThreadExecutionState};
use windows::Win32::UI::HiDpi::{
    AdjustWindowRectExForDpi, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, GetDpiForWindow,
    GetSystemMetricsForDpi, SetThreadDpiAwarenessContext,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    TME_LEAVE, TME_NONCLIENT, TRACKMOUSEEVENT, TrackMouseEvent, VIRTUAL_KEY, VK_ESCAPE, VK_F11,
};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{BOOL, HSTRING, PCWSTR, w};

use crate::platform::Event;

/// Medidas a 96 dpi (as da barra do Windows 11).
const BAR_HEIGHT: i32 = 32;
const BUTTON_WIDTH: i32 = 46;
/// Área inicial do vídeo, reduzida se não couber no monitor.
const INITIAL: (i32, i32) = (1280, 720);
const MINIMUM: (i32, i32) = (480, 300);

const fn gray(level: u32) -> COLORREF {
    COLORREF(level << 16 | level << 8 | level)
}
const BAR: COLORREF = gray(0x20);
const HOVER: COLORREF = gray(0x2d);
const PRESSED: COLORREF = gray(0x29);
const CLOSE_HOVER: COLORREF = COLORREF(0x1c2bc4);
const TEXT: COLORREF = gray(0xf0);
const TEXT_DIM: COLORREF = gray(0x80);

const STYLE: WINDOW_STYLE = WINDOW_STYLE(WS_OVERLAPPEDWINDOW.0 | WS_CLIPCHILDREN.0);

/// Avisos da janela para a thread do vídeo.
pub(crate) struct WindowSignals {
    pub closed: AtomicBool,
    pub resized: AtomicBool,
    /// Já há vídeo: a filha deixa de pintar o texto de espera.
    pub showing: AtomicBool,
    pub wake: Arc<Event>,
}

struct State {
    title: String,
    hide_from_capture: bool,
    signals: Arc<WindowSignals>,
    video: Cell<HWND>,
    fullscreen: Cell<bool>,
    saved: Cell<WINDOWPLACEMENT>,
    active: Cell<bool>,
    /// Botão sob o cursor e botão apertado (códigos HT*; 0 = nenhum).
    hover: Cell<u32>,
    pressed: Cell<u32>,
}

/// Cria a janela e processa as mensagens até ela fechar. Envia por `created` os HWND da
/// moldura e do vídeo.
pub(crate) fn run(
    title: String,
    hide_from_capture: bool,
    signals: Arc<WindowSignals>,
    created: &SyncSender<Result<(isize, isize)>>,
) {
    let state = Box::new(State::new(title, hide_from_capture, signals.clone()));
    match create(&state) {
        Ok(frame) => {
            let handles = (frame.0 as isize, state.video.get().0 as isize);
            let _ = created.send(Ok(handles));
            // SAFETY: laço de mensagens padrão; `state` vive até o fim dele, quando as
            // janelas já foram destruídas. O pedido de tela acesa acaba com a thread.
            unsafe {
                let _ = ShowWindow(frame, SW_SHOW);
                SetThreadExecutionState(ES_CONTINUOUS | ES_DISPLAY_REQUIRED);
                let mut msg = MSG::default();
                while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
                    DispatchMessageW(&msg);
                }
            }
        }
        Err(error) => {
            let _ = created.send(Err(error));
        }
    }
    signals.closed.store(true, Ordering::Release);
    signals.wake.signal();
}

/// A janela nasce escondida.
fn create(state: &State) -> Result<HWND> {
    // SAFETY: classes e janelas criadas na thread que processa as mensagens; o ponteiro de
    // `state` guardado nelas vale até a destruição (ver `run`).
    unsafe {
        SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let instance = GetModuleHandleW(None)?.into();
        let cursor = LoadCursorW(None, IDC_ARROW)?;
        // Ícone 1 do executável, se houver.
        let icon =
            LoadIconW(Some(instance), PCWSTR(std::ptr::without_provenance(1))).unwrap_or_default();
        let (frame_class, video_class) = (w!("DisgracordScreen"), w!("DisgracordScreenVideo"));
        for (name, procedure) in [
            (frame_class, frame_proc as WindowProc),
            (video_class, video_proc),
        ] {
            // Falha se a classe já existe, o que serve igualmente.
            RegisterClassExW(&WNDCLASSEXW {
                cbSize: size_of::<WNDCLASSEXW>() as u32,
                style: CS_DBLCLKS,
                lpfnWndProc: Some(procedure),
                hInstance: instance,
                hCursor: cursor,
                hIcon: icon,
                lpszClassName: name,
                ..Default::default()
            });
        }
        let frame = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            frame_class,
            &HSTRING::from(&state.title),
            STYLE,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            INITIAL.0,
            INITIAL.1,
            None,
            None,
            Some(instance),
            None,
        )?;
        // Antes de aparecer. No Windows anterior ao 10 2004, a captura mostra um
        // retângulo preto no lugar da janela.
        if state.hide_from_capture
            && let Err(error) = SetWindowDisplayAffinity(frame, WDA_EXCLUDEFROMCAPTURE)
        {
            tracing::warn!(%error, "a janela vai aparecer em capturas de tela");
        }
        let dark = BOOL(1);
        let _ = DwmSetWindowAttribute(
            frame,
            DWMWA_USE_IMMERSIVE_DARK_MODE,
            (&raw const dark).cast(),
            size_of::<BOOL>() as u32,
        );
        let video = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            video_class,
            None,
            WS_CHILD | WS_VISIBLE,
            0,
            0,
            1,
            1,
            Some(frame),
            None,
            Some(instance),
            None,
        )?;
        state.video.set(video);
        for window in [frame, video] {
            SetWindowLongPtrW(window, GWLP_USERDATA, std::ptr::from_ref(state) as isize);
        }

        let dpi = GetDpiForWindow(frame);
        let mut border = RECT::default();
        AdjustWindowRectExForDpi(&mut border, STYLE, false, WINDOW_EX_STYLE(0), dpi)?;
        let (side, bar) = (border.right - border.left, scale(frame, BAR_HEIGHT));
        let work = monitor_info(frame).rcWork;
        let (work_w, work_h) = (work.right - work.left, work.bottom - work.top);
        let ratio = (f64::from(work_w) / f64::from(scale(frame, INITIAL.0)))
            .min(f64::from(work_h - bar) / f64::from(scale(frame, INITIAL.1)))
            .min(1.0);
        let fit = |v: i32| (f64::from(scale(frame, v)) * ratio) as i32;
        let (width, height) = (fit(INITIAL.0) + side, fit(INITIAL.1) + bar + border.bottom);
        SetWindowPos(
            frame,
            None,
            work.left + (work_w - width) / 2,
            work.top + (work_h - height) / 2,
            width,
            height,
            SWP_NOZORDER | SWP_FRAMECHANGED,
        )?;
        Ok(frame)
    }
}

type WindowProc = unsafe extern "system" fn(HWND, u32, WPARAM, LPARAM) -> LRESULT;

fn state<'a>(hwnd: HWND) -> Option<&'a State> {
    // SAFETY: o campo é zero ou aponta para o `State` de `run`, vivo enquanto houver janela.
    unsafe { (GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const State).as_ref() }
}

fn scale(hwnd: HWND, value: i32) -> i32 {
    // SAFETY: consulta simples.
    let dpi = unsafe { GetDpiForWindow(hwnd) }.max(96) as i32;
    (value * dpi + 48) / 96
}

fn monitor_info(hwnd: HWND) -> MONITORINFO {
    let mut info = MONITORINFO {
        cbSize: size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    // SAFETY: `cbSize` descreve a estrutura, viva durante a chamada.
    unsafe {
        let monitor = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
        let _ = GetMonitorInfoW(monitor, &mut info);
    }
    info
}

fn client_rect(hwnd: HWND) -> RECT {
    let mut rect = RECT::default();
    // SAFETY: ponteiro de saída válido.
    let _ = unsafe { GetClientRect(hwnd, &mut rect) };
    rect
}

/// Tamanho da área do vídeo (de qualquer thread).
pub(crate) fn client_size(hwnd: HWND) -> (u32, u32) {
    let rect = client_rect(hwnd);
    (rect.right as u32, rect.bottom as u32)
}

fn zoomed(hwnd: HWND) -> bool {
    // SAFETY: consulta simples.
    unsafe { IsZoomed(hwnd) }.as_bool()
}

impl State {
    fn new(title: String, hide_from_capture: bool, signals: Arc<WindowSignals>) -> Self {
        Self {
            title,
            hide_from_capture,
            signals,
            video: Cell::default(),
            fullscreen: Cell::new(false),
            saved: Cell::default(),
            active: Cell::new(true),
            hover: Cell::new(0),
            pressed: Cell::new(0),
        }
    }

    fn bar_height(&self, hwnd: HWND) -> i32 {
        if self.fullscreen.get() {
            0
        } else {
            scale(hwnd, BAR_HEIGHT)
        }
    }

    /// Fechar, maximizar e minimizar, da direita para a esquerda.
    fn buttons(&self, hwnd: HWND) -> [(u32, RECT, &'static str); 3] {
        let (width, bottom) = (scale(hwnd, BUTTON_WIDTH), self.bar_height(hwnd));
        let right = client_rect(hwnd).right;
        let rect = |i: i32| RECT {
            left: right - (i + 1) * width,
            top: 0,
            right: right - i * width,
            bottom,
        };
        // Glifos da Segoe MDL2 Assets, presente no Windows 10 e no 11.
        let maximize = if zoomed(hwnd) { "\u{E923}" } else { "\u{E922}" };
        [
            (HTCLOSE, rect(0), "\u{E8BB}"),
            (HTMAXBUTTON, rect(1), maximize),
            (HTMINBUTTON, rect(2), "\u{E921}"),
        ]
    }

    fn repaint_bar(&self, hwnd: HWND) {
        let mut rect = client_rect(hwnd);
        rect.bottom = self.bar_height(hwnd);
        // SAFETY: retângulo válido durante a chamada.
        let _ = unsafe { InvalidateRect(Some(hwnd), Some(&rect), false) };
    }

    fn layout(&self, hwnd: HWND) {
        let (client, bar) = (client_rect(hwnd), self.bar_height(hwnd));
        // SAFETY: a filha pertence a esta thread.
        unsafe {
            let _ = MoveWindow(
                self.video.get(),
                0,
                bar,
                client.right,
                (client.bottom - bar).max(0),
                true,
            );
        }
        self.repaint_bar(hwnd);
    }

    fn set_hover(&self, hwnd: HWND, button: u32) {
        if self.hover.replace(button) != button {
            self.repaint_bar(hwnd);
        }
    }

    fn toggle_fullscreen(&self, frame: HWND) {
        let enter = !self.fullscreen.get();
        self.fullscreen.set(enter);
        // SAFETY: janela desta thread; `placement` tem o tamanho declarado.
        unsafe {
            if enter {
                let mut placement = WINDOWPLACEMENT {
                    length: size_of::<WINDOWPLACEMENT>() as u32,
                    ..Default::default()
                };
                let _ = GetWindowPlacement(frame, &mut placement);
                self.saved.set(placement);
                let area = monitor_info(frame).rcMonitor;
                let style = WS_POPUP | WS_VISIBLE | WS_CLIPCHILDREN;
                SetWindowLongPtrW(frame, GWL_STYLE, style.0 as isize);
                let _ = SetWindowPos(
                    frame,
                    Some(HWND_TOP),
                    area.left,
                    area.top,
                    area.right - area.left,
                    area.bottom - area.top,
                    SWP_FRAMECHANGED | SWP_NOOWNERZORDER,
                );
            } else {
                SetWindowLongPtrW(frame, GWL_STYLE, (STYLE | WS_VISIBLE).0 as isize);
                let _ = SetWindowPlacement(frame, &self.saved.get());
                let _ = SetWindowPos(
                    frame,
                    None,
                    0,
                    0,
                    0,
                    0,
                    SWP_FRAMECHANGED | SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER,
                );
            }
        }
        self.layout(frame);
    }

    fn hit_test(&self, hwnd: HWND, lp: LPARAM) -> u32 {
        let (x, y) = (lp.0 as i16 as i32, (lp.0 >> 16) as i16 as i32);
        let mut point = POINT { x, y };
        // SAFETY: ponteiro válido.
        let _ = unsafe { ScreenToClient(hwnd, &mut point) };
        if point.y >= self.bar_height(hwnd) {
            return HTCLIENT;
        }
        if !zoomed(hwnd) {
            // Sem a borda de cima do sistema, a faixa de redimensionar fica dentro da barra.
            // SAFETY: consulta simples.
            let edge = unsafe { GetSystemMetricsForDpi(SM_CYFRAME, GetDpiForWindow(hwnd)) };
            if point.y < edge {
                return if point.x < edge * 2 {
                    HTTOPLEFT
                } else if point.x >= client_rect(hwnd).right - edge * 2 {
                    HTTOPRIGHT
                } else {
                    HTTOP
                };
            }
        }
        // HTMAXBUTTON faz o Windows 11 mostrar os layouts de encaixe.
        self.buttons(hwnd)
            .iter()
            .find(|(_, r, _)| (r.left..r.right).contains(&point.x))
            .map_or(HTCAPTION, |button| button.0)
    }

    fn paint_bar(&self, hwnd: HWND) {
        paint(hwnd, self.bar_height(hwnd), |dc, bar| {
            fill(dc, bar, BAR);
            let color = if self.active.get() { TEXT } else { TEXT_DIM };
            let buttons = self.buttons(hwnd);
            let icons = Font::new(hwnd, 10, w!("Segoe MDL2 Assets"));
            for (code, rect, glyph) in buttons {
                if self.hover.get() == code {
                    let background = match (code, self.pressed.get() == code) {
                        (HTCLOSE, _) => CLOSE_HOVER,
                        (_, true) => PRESSED,
                        (_, false) => HOVER,
                    };
                    fill(dc, rect, background);
                }
                icons.draw(dc, glyph, rect, color, DT_CENTER);
            }
            let title = RECT {
                left: scale(hwnd, 14),
                right: buttons[2].1.left,
                ..bar
            };
            let font = Font::new(hwnd, 12, w!("Segoe UI"));
            font.draw(dc, &self.title, title, color, DT_LEFT | DT_END_ELLIPSIS);
        });
    }
}

struct Font(HFONT);

impl Font {
    fn new(hwnd: HWND, size: i32, face: PCWSTR) -> Self {
        // SAFETY: nome estático; a fonte é liberada no `Drop`.
        Self(unsafe {
            CreateFontW(
                -scale(hwnd, size),
                0,
                0,
                0,
                FW_NORMAL.0 as i32,
                0,
                0,
                0,
                DEFAULT_CHARSET,
                OUT_DEFAULT_PRECIS,
                CLIP_DEFAULT_PRECIS,
                CLEARTYPE_QUALITY,
                0,
                face,
            )
        })
    }

    fn draw(&self, dc: HDC, text: &str, rect: RECT, color: COLORREF, align: DRAW_TEXT_FORMAT) {
        let mut text: Vec<u16> = text.encode_utf16().collect();
        let mut rect = rect;
        // SAFETY: DC vivo; a fonte anterior volta antes de esta ser apagada.
        unsafe {
            let previous = SelectObject(dc, self.0.into());
            SetBkMode(dc, TRANSPARENT);
            SetTextColor(dc, color);
            let format = align | DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX;
            DrawTextW(dc, &mut text, &mut rect, format);
            SelectObject(dc, previous);
        }
    }
}

impl Drop for Font {
    fn drop(&mut self) {
        // SAFETY: fonte criada em `new` e já fora de qualquer DC.
        let _ = unsafe { DeleteObject(self.0.into()) };
    }
}

fn fill(dc: HDC, rect: RECT, color: COLORREF) {
    // SAFETY: DC vivo; o pincel é liberado aqui.
    unsafe {
        let brush = CreateSolidBrush(color);
        FillRect(dc, &rect, brush);
        let _ = DeleteObject(brush.into());
    }
}

/// Pinta as primeiras `height` linhas num bitmap e copia de uma vez, sem piscar.
fn paint(hwnd: HWND, height: i32, draw: impl FnOnce(HDC, RECT)) {
    let area = RECT {
        bottom: height,
        ..client_rect(hwnd)
    };
    // SAFETY: `BeginPaint`/`EndPaint` pareados; os objetos GDI são liberados na ordem inversa.
    unsafe {
        let mut ps = PAINTSTRUCT::default();
        let target = BeginPaint(hwnd, &mut ps);
        if area.right > 0 && area.bottom > 0 {
            let dc = CreateCompatibleDC(Some(target));
            let bitmap = CreateCompatibleBitmap(target, area.right, area.bottom);
            let previous = SelectObject(dc, bitmap.into());
            draw(dc, area);
            let _ = BitBlt(
                target,
                0,
                0,
                area.right,
                area.bottom,
                Some(dc),
                0,
                0,
                SRCCOPY,
            );
            SelectObject(dc, previous);
            let _ = DeleteObject(bitmap.into());
            let _ = DeleteDC(dc);
        }
        let _ = EndPaint(hwnd, &ps);
    }
}

fn is_button(code: u32) -> bool {
    matches!(code, HTCLOSE | HTMAXBUTTON | HTMINBUTTON)
}

const WM_NCMOUSELEAVE: u32 = 0x02A2;

unsafe extern "system" fn frame_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    // SAFETY: repasse dos argumentos recebidos do Windows.
    let default = || unsafe { DefWindowProcW(hwnd, msg, wp, lp) };
    let Some(state) = state(hwnd) else {
        return default();
    };
    let code = wp.0 as u32;
    match msg {
        // Área cliente = janela inteira menos as bordas laterais e de baixo: a barra do
        // sistema some e a nossa ocupa o topo.
        WM_NCCALCSIZE if wp.0 != 0 && !state.fullscreen.get() => {
            // SAFETY: com `wParam` verdadeiro, `lParam` é um NCCALCSIZE_PARAMS válido.
            unsafe {
                let params = lp.0 as *mut NCCALCSIZE_PARAMS;
                let top = (*params).rgrc[0].top;
                let result = default();
                // Maximizada, a janela passa da tela pela espessura da borda.
                let inset = if zoomed(hwnd) {
                    let dpi = GetDpiForWindow(hwnd);
                    GetSystemMetricsForDpi(SM_CYFRAME, dpi)
                        + GetSystemMetricsForDpi(SM_CXPADDEDBORDER, dpi)
                } else {
                    0
                };
                (*params).rgrc[0].top = top + inset;
                return result;
            }
        }
        WM_NCHITTEST => {
            let hit = default();
            if state.fullscreen.get() || hit.0 != HTCLIENT as isize {
                return hit;
            }
            return LRESULT(state.hit_test(hwnd, lp) as isize);
        }
        WM_NCMOUSEMOVE => {
            state.set_hover(hwnd, if is_button(code) { code } else { 0 });
            let mut track = TRACKMOUSEEVENT {
                cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                dwFlags: TME_LEAVE | TME_NONCLIENT,
                hwndTrack: hwnd,
                dwHoverTime: 0,
            };
            // SAFETY: estrutura válida durante a chamada.
            let _ = unsafe { TrackMouseEvent(&mut track) };
            if !is_button(code) {
                return default();
            }
        }
        WM_NCMOUSELEAVE => {
            state.pressed.set(0);
            state.set_hover(hwnd, 0);
        }
        // O tratamento padrão desenharia os botões antigos do Windows por cima dos nossos.
        WM_NCLBUTTONDOWN | WM_NCLBUTTONDBLCLK if is_button(code) => {
            state.pressed.set(code);
            state.repaint_bar(hwnd);
        }
        WM_NCLBUTTONUP if is_button(code) => {
            if state.pressed.replace(0) == code {
                let command = match code {
                    HTCLOSE => SC_CLOSE,
                    HTMINBUTTON => SC_MINIMIZE,
                    _ if zoomed(hwnd) => SC_RESTORE,
                    _ => SC_MAXIMIZE,
                };
                // SAFETY: mensagem para a própria janela.
                let _ = unsafe {
                    PostMessageW(
                        Some(hwnd),
                        WM_SYSCOMMAND,
                        WPARAM(command as usize),
                        LPARAM(0),
                    )
                };
            }
            state.repaint_bar(hwnd);
        }
        WM_ACTIVATE => {
            state.active.set(code & 0xffff != WA_INACTIVE);
            state.repaint_bar(hwnd);
            return default();
        }
        WM_SIZE => state.layout(hwnd),
        WM_GETMINMAXINFO => {
            // SAFETY: `lParam` é um MINMAXINFO válido nesta mensagem.
            unsafe {
                (*(lp.0 as *mut MINMAXINFO)).ptMinTrackSize = POINT {
                    x: scale(hwnd, MINIMUM.0),
                    y: scale(hwnd, MINIMUM.1),
                };
            }
        }
        WM_PAINT => state.paint_bar(hwnd),
        WM_ERASEBKGND => return LRESULT(1),
        WM_DPICHANGED => {
            // SAFETY: `lParam` aponta para o retângulo sugerido pelo Windows.
            unsafe {
                let r = *(lp.0 as *const RECT);
                let _ = SetWindowPos(
                    hwnd,
                    None,
                    r.left,
                    r.top,
                    r.right - r.left,
                    r.bottom - r.top,
                    SWP_NOZORDER | SWP_NOACTIVATE,
                );
            }
        }
        WM_KEYDOWN => match VIRTUAL_KEY(wp.0 as u16) {
            // O bit 30 indica repetição: segurar F11 não fica alternando.
            VK_F11 if lp.0 >> 30 & 1 == 0 => state.toggle_fullscreen(hwnd),
            VK_ESCAPE if state.fullscreen.get() => state.toggle_fullscreen(hwnd),
            _ => return default(),
        },
        // O padrão toca o som de alerta em Alt+tecla. Alt+Espaço segue abrindo o menu.
        WM_SYSCHAR if wp.0 != usize::from(b' ') => {}
        // SAFETY: encerra o laço de mensagens desta thread.
        WM_DESTROY => unsafe { PostQuitMessage(0) },
        _ => return default(),
    }
    LRESULT(0)
}

unsafe extern "system" fn video_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let Some(state) = state(hwnd) else {
        // SAFETY: repasse dos argumentos recebidos do Windows.
        return unsafe { DefWindowProcW(hwnd, msg, wp, lp) };
    };
    match msg {
        WM_SIZE => {
            state.signals.resized.store(true, Ordering::Release);
            state.signals.wake.signal();
        }
        WM_LBUTTONDBLCLK => {
            // SAFETY: a mãe existe enquanto a filha existir.
            if let Ok(frame) = unsafe { GetParent(hwnd) } {
                state.toggle_fullscreen(frame);
            }
        }
        WM_ERASEBKGND => return LRESULT(1),
        WM_PAINT => {
            // Depois do primeiro quadro a área é do swap chain: só confirma a pintura.
            let waiting = !state.signals.showing.load(Ordering::Acquire);
            let height = if waiting { client_rect(hwnd).bottom } else { 0 };
            paint(hwnd, height, |dc, area| {
                fill(dc, area, gray(0));
                Font::new(hwnd, 13, w!("Segoe UI")).draw(
                    dc,
                    "Aguardando a transmissão…",
                    area,
                    TEXT_DIM,
                    DT_CENTER,
                );
            });
        }
        // SAFETY: repasse dos argumentos recebidos do Windows.
        _ => return unsafe { DefWindowProcW(hwnd, msg, wp, lp) },
    }
    LRESULT(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_preview_is_hidden_from_capture() {
        for (hide, expected) in [(true, WDA_EXCLUDEFROMCAPTURE), (false, WDA_NONE)] {
            let signals = Arc::new(WindowSignals {
                closed: AtomicBool::new(false),
                resized: AtomicBool::new(false),
                showing: AtomicBool::new(false),
                wake: Arc::new(Event::new().unwrap()),
            });
            let state = State::new("teste".into(), hide, signals);
            let frame = create(&state).unwrap();
            let mut affinity = 0;
            // SAFETY: janela desta thread, nunca mostrada e destruída antes de `state`.
            unsafe {
                GetWindowDisplayAffinity(frame, &mut affinity).unwrap();
                assert!(!IsWindowVisible(frame).as_bool());
                DestroyWindow(frame).unwrap();
            }
            assert_eq!(affinity, expected.0);
        }
    }
}
