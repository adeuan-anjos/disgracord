//! Atalhos globais sem hooks nem injeção: Raw Input ou `RegisterHotKey`.
//!
//! O Raw Input recebe as teclas mesmo com o jogo em foco e sem tirá-las dele.
//! Um jogo elevado como administrador bloqueia essa entrega (UIPI); para esse
//! caso existe `RegisterHotKey`, que em troca consome a tecla.
//!
//! O registro de Raw Input vale para o processo inteiro: mantenha no máximo um
//! [`HotkeyListener`] ativo.

use std::cell::RefCell;
use std::str::FromStr;
use std::sync::mpsc::{Sender, channel};
use std::thread::{self, JoinHandle};

use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, HOT_KEY_MODIFIERS, MOD_ALT, MOD_CONTROL, MOD_NOREPEAT, MOD_SHIFT,
    RegisterHotKey, UnregisterHotKey, VK_CONTROL, VK_MENU, VK_SHIFT, VK_XBUTTON1, VK_XBUTTON2,
};
use windows::Win32::UI::Input::{
    GetRawInputData, HRAWINPUT, RAWINPUT, RAWINPUTDEVICE, RAWINPUTHEADER, RID_INPUT,
    RIDEV_INPUTSINK, RIDEV_REMOVE, RIM_TYPEKEYBOARD, RIM_TYPEMOUSE, RegisterRawInputDevices,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW, HWND_MESSAGE,
    KillTimer, MSG, PostMessageW, PostQuitMessage, RI_KEY_BREAK, RI_MOUSE_BUTTON_4_DOWN,
    RI_MOUSE_BUTTON_4_UP, RI_MOUSE_BUTTON_5_DOWN, RI_MOUSE_BUTTON_5_UP, RegisterClassW, SetTimer,
    WINDOW_EX_STYLE, WINDOW_STYLE, WM_CLOSE, WM_DESTROY, WM_HOTKEY, WM_INPUT, WM_TIMER, WNDCLASSW,
};
use windows::core::{PCWSTR, w};

/// Tecla ou botão lateral, com modificadores opcionais.
///
/// No Raw Input, modificadores extras são tolerados: segurar Ctrl para agachar
/// não pode impedir o atalho.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Binding {
    /// Virtual-key do Windows; botões laterais usam `VK_XBUTTON1/2`.
    vk: u16,
    ctrl: bool,
    alt: bool,
    shift: bool,
}

impl Binding {
    pub fn is_mouse(self) -> bool {
        [VK_XBUTTON1.0, VK_XBUTTON2.0].contains(&self.vk)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("atalho inválido: {0:?} (exemplos: F9, Ctrl+Shift+M, XButton1)")]
pub struct ParseBindingError(String);

impl FromStr for Binding {
    type Err = ParseBindingError;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let error = || ParseBindingError(text.to_owned());
        let mut binding = Self {
            vk: 0,
            ctrl: false,
            alt: false,
            shift: false,
        };
        let upper = text.to_ascii_uppercase();
        let mut parts = upper.split('+').map(str::trim).rev();
        binding.vk = parse_key(parts.next().unwrap_or_default()).ok_or_else(error)?;
        for modifier in parts {
            match modifier {
                "CTRL" => binding.ctrl = true,
                "ALT" => binding.alt = true,
                "SHIFT" => binding.shift = true,
                _ => return Err(error()),
            }
        }
        Ok(binding)
    }
}

fn parse_key(name: &str) -> Option<u16> {
    if let [c @ (b'A'..=b'Z' | b'0'..=b'9')] = name.as_bytes() {
        return Some(u16::from(*c));
    }
    if let Some(n) = name.strip_prefix('F').and_then(|n| n.parse::<u16>().ok()) {
        return (1..=24).contains(&n).then_some(0x70 + n - 1);
    }
    if let Some(n) = name.strip_prefix("NUM").and_then(|n| n.parse::<u16>().ok()) {
        return (n <= 9).then_some(0x60 + n);
    }
    Some(match name {
        "XBUTTON1" | "MOUSE4" => VK_XBUTTON1.0,
        "XBUTTON2" | "MOUSE5" => VK_XBUTTON2.0,
        "CAPSLOCK" => 0x14,
        "PAUSE" => 0x13,
        "SCROLLLOCK" => 0x91,
        "INSERT" => 0x2D,
        "DELETE" => 0x2E,
        "HOME" => 0x24,
        "END" => 0x23,
        "PAGEUP" => 0x21,
        "PAGEDOWN" => 0x22,
        _ => return None,
    })
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Backend {
    #[default]
    RawInput,
    /// Funciona sobre jogos elevados, mas a tecla deixa de chegar ao jogo e
    /// botões do mouse não são suportados.
    RegisterHotKey,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HotkeyConfig {
    pub toggle_mute: Option<Binding>,
    pub toggle_deafen: Option<Binding>,
    pub push_to_talk: Option<Binding>,
    pub backend: Backend,
}

impl HotkeyConfig {
    fn bindings(&self) -> [(Action, Option<Binding>); 3] {
        [
            (Action::ToggleMute, self.toggle_mute),
            (Action::ToggleDeafen, self.toggle_deafen),
            (Action::PushToTalk, self.push_to_talk),
        ]
    }

    /// O mouse só é registrado se um botão lateral for atalho: um mouse de
    /// 8 kHz acordaria o processo oito mil vezes por segundo.
    fn needs_mouse(&self) -> bool {
        self.bindings()
            .iter()
            .any(|(_, b)| b.is_some_and(Binding::is_mouse))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HotkeyEvent {
    ToggleMute,
    ToggleDeafen,
    /// `true` ao pressionar, `false` ao soltar.
    PushToTalk(bool),
}

#[derive(Debug, thiserror::Error)]
pub enum HotkeyError {
    #[error("botões do mouse exigem Raw Input")]
    MouseNeedsRawInput,
    #[error("o atalho já está em uso por outro programa: {0}")]
    Unavailable(windows::core::Error),
    #[error("falha ao preparar atalhos: {0}")]
    Windows(#[from] windows::core::Error),
    #[error("falha ao criar a thread de atalhos: {0}")]
    Thread(#[from] std::io::Error),
    #[error("a thread de atalhos terminou inesperadamente")]
    ThreadDied,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Action {
    ToggleMute,
    ToggleDeafen,
    PushToTalk,
}

/// Traduz teclas em eventos, ignorando a repetição automática.
#[derive(Debug)]
struct Matcher {
    config: HotkeyConfig,
    held: [bool; 3],
}

impl Matcher {
    fn new(config: HotkeyConfig) -> Self {
        Self {
            config,
            held: [false; 3],
        }
    }

    fn key(
        &mut self,
        vk: u16,
        down: bool,
        is_down: impl Fn(u16) -> bool,
        mut emit: impl FnMut(HotkeyEvent),
    ) {
        for (i, (action, binding)) in self.config.bindings().into_iter().enumerate() {
            let Some(binding) = binding.filter(|b| b.vk == vk) else {
                continue;
            };
            if !down {
                self.release(i, action, &mut emit);
                continue;
            }
            let modifiers_ok = [
                (binding.ctrl, VK_CONTROL.0),
                (binding.alt, VK_MENU.0),
                (binding.shift, VK_SHIFT.0),
            ]
            .into_iter()
            .all(|(required, modifier)| !required || is_down(modifier));
            if self.held[i] || !modifiers_ok {
                continue;
            }
            self.held[i] = true;
            emit(match action {
                Action::ToggleMute => HotkeyEvent::ToggleMute,
                Action::ToggleDeafen => HotkeyEvent::ToggleDeafen,
                Action::PushToTalk => HotkeyEvent::PushToTalk(true),
            });
        }
    }

    fn release(&mut self, index: usize, action: Action, emit: &mut impl FnMut(HotkeyEvent)) {
        if std::mem::take(&mut self.held[index]) && action == Action::PushToTalk {
            emit(HotkeyEvent::PushToTalk(false));
        }
    }

    /// Solta o que já não está fisicamente pressionado. O evento de soltar se
    /// perde se uma janela elevada ganhar foco, e isso não pode deixar o
    /// microfone aberto. Devolve se algo continua pressionado.
    fn sync(&mut self, is_down: impl Fn(u16) -> bool, mut emit: impl FnMut(HotkeyEvent)) -> bool {
        for (i, (action, binding)) in self.config.bindings().into_iter().enumerate() {
            if self.held[i] && !binding.is_some_and(|b| is_down(b.vk)) {
                self.release(i, action, &mut emit);
            }
        }
        self.held.contains(&true)
    }
}

/// Thread com a janela message-only que recebe as teclas. Encerra no `Drop`.
#[derive(Debug)]
pub struct HotkeyListener {
    window: isize,
    thread: Option<JoinHandle<()>>,
}

impl HotkeyListener {
    /// Só retorna depois que os atalhos estão registrados.
    pub fn start(config: HotkeyConfig, events: Sender<HotkeyEvent>) -> Result<Self, HotkeyError> {
        if config.backend == Backend::RegisterHotKey && config.needs_mouse() {
            return Err(HotkeyError::MouseNeedsRawInput);
        }
        let (ready_tx, ready_rx) = channel();
        let thread = thread::Builder::new()
            .name("hotkeys".into())
            .spawn(move || run_window(config, events, &ready_tx))?;
        let window = ready_rx.recv().map_err(|_| HotkeyError::ThreadDied)??;
        Ok(Self {
            window,
            thread: Some(thread),
        })
    }
}

impl Drop for HotkeyListener {
    fn drop(&mut self) {
        // SAFETY: a janela só é destruída em resposta a esta mensagem.
        let posted = unsafe {
            PostMessageW(
                Some(HWND(self.window as *mut _)),
                WM_CLOSE,
                WPARAM(0),
                LPARAM(0),
            )
        };
        if let Err(error) = posted {
            // Sem a mensagem, esperar a thread travaria para sempre.
            tracing::warn!(%error, "não foi possível encerrar os atalhos");
        } else if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

const CLASS_NAME: PCWSTR = w!("DisgracordHotkeys");
const RELEASE_TIMER: usize = 1;
/// `RegisterHotKey` não avisa quando a tecla sobe, então a consulta é rápida.
const HOTKEY_POLL_MS: u32 = 20;
/// No Raw Input a consulta é só uma rede de segurança.
const RAW_POLL_MS: u32 = 250;

struct WindowState {
    matcher: Matcher,
    events: Sender<HotkeyEvent>,
}

thread_local! {
    static STATE: RefCell<Option<WindowState>> = const { RefCell::new(None) };
}

fn run_window(
    config: HotkeyConfig,
    events: Sender<HotkeyEvent>,
    ready: &Sender<Result<isize, HotkeyError>>,
) {
    STATE.set(Some(WindowState {
        matcher: Matcher::new(config),
        events,
    }));
    let window = match create_window() {
        Ok(window) => window,
        Err(error) => {
            let _ = ready.send(Err(error.into()));
            return;
        }
    };
    let registered = register(window, &config);
    let failed = registered.is_err();
    let _ = ready.send(registered.map(|()| window.0 as isize));
    if failed {
        unregister(window, &config);
        // SAFETY: janela criada nesta thread.
        let _ = unsafe { DestroyWindow(window) };
        return;
    }

    let mut message = MSG::default();
    // SAFETY: laço de mensagens padrão desta thread. `GetMessageW` devolve -1
    // em erro, por isso a comparação com zero não basta.
    unsafe {
        while GetMessageW(&mut message, None, 0, 0).0 > 0 {
            DispatchMessageW(&message);
        }
    }
    unregister(window, &config);
}

fn create_window() -> windows::core::Result<HWND> {
    // SAFETY: a classe usa um procedimento `'static`; registrá-la de novo falha
    // sem efeito e a existente é usada.
    unsafe {
        let instance = HINSTANCE::from(GetModuleHandleW(None)?);
        let class = WNDCLASSW {
            lpfnWndProc: Some(window_proc),
            hInstance: instance,
            lpszClassName: CLASS_NAME,
            ..Default::default()
        };
        RegisterClassW(&class);
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            CLASS_NAME,
            PCWSTR::null(),
            WINDOW_STYLE(0),
            0,
            0,
            0,
            0,
            Some(HWND_MESSAGE),
            None,
            Some(instance),
            None,
        )
    }
}

const USAGE_PAGE_GENERIC: u16 = 1;
const USAGE_MOUSE: u16 = 2;
const USAGE_KEYBOARD: u16 = 6;

fn raw_devices(window: HWND, config: &HotkeyConfig, remove: bool) -> Vec<RAWINPUTDEVICE> {
    let device = |usage| RAWINPUTDEVICE {
        usUsagePage: USAGE_PAGE_GENERIC,
        usUsage: usage,
        dwFlags: if remove {
            RIDEV_REMOVE
        } else {
            RIDEV_INPUTSINK
        },
        // A remoção exige janela nula.
        hwndTarget: if remove { HWND::default() } else { window },
    };
    let mut devices = vec![device(USAGE_KEYBOARD)];
    if config.needs_mouse() {
        devices.push(device(USAGE_MOUSE));
    }
    devices
}

fn register(window: HWND, config: &HotkeyConfig) -> Result<(), HotkeyError> {
    match config.backend {
        Backend::RawInput => {
            let devices = raw_devices(window, config, false);
            // SAFETY: o tamanho informado é o de cada elemento do slice.
            unsafe { RegisterRawInputDevices(&devices, size_of::<RAWINPUTDEVICE>() as u32)? };
        }
        Backend::RegisterHotKey => {
            for (id, (_, binding)) in config.bindings().into_iter().enumerate() {
                let Some(binding) = binding else { continue };
                let mut modifiers: HOT_KEY_MODIFIERS = MOD_NOREPEAT;
                for (wanted, flag) in [
                    (binding.ctrl, MOD_CONTROL),
                    (binding.alt, MOD_ALT),
                    (binding.shift, MOD_SHIFT),
                ] {
                    if wanted {
                        modifiers |= flag;
                    }
                }
                // SAFETY: janela desta thread.
                unsafe {
                    RegisterHotKey(Some(window), id as i32, modifiers, u32::from(binding.vk))
                }
                .map_err(HotkeyError::Unavailable)?;
            }
        }
    }
    Ok(())
}

/// Desfaz [`register`]; tolera registros parciais e janela já destruída.
fn unregister(window: HWND, config: &HotkeyConfig) {
    // SAFETY: remover algo não registrado apenas devolve erro.
    unsafe {
        match config.backend {
            Backend::RawInput => {
                let devices = raw_devices(window, config, true);
                let _ = RegisterRawInputDevices(&devices, size_of::<RAWINPUTDEVICE>() as u32);
            }
            Backend::RegisterHotKey => {
                for id in 0..config.bindings().len() as i32 {
                    let _ = UnregisterHotKey(Some(window), id);
                }
            }
        }
    }
}

fn is_physically_down(vk: u16) -> bool {
    // SAFETY: sem pré-condições. O bit alto indica "pressionada agora".
    unsafe { GetAsyncKeyState(i32::from(vk)) < 0 }
}

extern "system" fn window_proc(window: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_INPUT => {
            if let Some((vk, down)) = read_raw_input(HRAWINPUT(lparam.0 as *mut _)) {
                handle_key(window, vk, down, RAW_POLL_MS);
            }
        }
        WM_HOTKEY => {
            let vk = (lparam.0 >> 16) as u16;
            handle_key(window, vk, true, HOTKEY_POLL_MS);
            return LRESULT(0);
        }
        WM_TIMER if wparam.0 == RELEASE_TIMER => {
            let still_held = with_state(|s| {
                let events = &s.events;
                s.matcher.sync(is_physically_down, |e| send(events, e))
            });
            if still_held != Some(true) {
                // SAFETY: timer criado para esta janela.
                let _ = unsafe { KillTimer(Some(window), RELEASE_TIMER) };
            }
            return LRESULT(0);
        }
        WM_CLOSE => {
            // SAFETY: janela desta thread.
            let _ = unsafe { DestroyWindow(window) };
            return LRESULT(0);
        }
        WM_DESTROY => {
            // Sair com a tecla de falar pressionada não pode travar o PTT.
            with_state(|s| {
                let events = &s.events;
                s.matcher.sync(|_| false, |e| send(events, e))
            });
            // SAFETY: encerra o laço desta thread.
            unsafe { PostQuitMessage(0) };
            return LRESULT(0);
        }
        _ => {}
    }
    // SAFETY: repasse padrão; `WM_INPUT` exige isto para liberar os dados.
    unsafe { DefWindowProcW(window, msg, wparam, lparam) }
}

fn with_state<T>(f: impl FnOnce(&mut WindowState) -> T) -> Option<T> {
    STATE.with_borrow_mut(|state| state.as_mut().map(f))
}

fn send(events: &Sender<HotkeyEvent>, event: HotkeyEvent) {
    // O receptor pode já ter sido solto durante o encerramento.
    let _ = events.send(event);
}

fn handle_key(window: HWND, vk: u16, down: bool, poll_ms: u32) {
    let held = with_state(|s| {
        let events = &s.events;
        s.matcher
            .key(vk, down, is_physically_down, |e| send(events, e));
        s.matcher.held.contains(&true)
    });
    if held == Some(true) && down {
        // SAFETY: janela desta thread; recriar o mesmo id só reinicia o prazo.
        unsafe { SetTimer(Some(window), RELEASE_TIMER, poll_ms, None) };
    }
}

/// `(virtual-key, pressionada)` de um `WM_INPUT`, se for tecla ou botão lateral.
fn read_raw_input(handle: HRAWINPUT) -> Option<(u16, bool)> {
    let mut input = RAWINPUT::default();
    let mut size = size_of::<RAWINPUT>() as u32;
    // SAFETY: teclado e mouse cabem em `RAWINPUT`; se não coubessem, a função
    // devolveria erro (u32::MAX) sem escrever além de `size`.
    let copied = unsafe {
        GetRawInputData(
            handle,
            RID_INPUT,
            Some((&raw mut input).cast()),
            &mut size,
            size_of::<RAWINPUTHEADER>() as u32,
        )
    };
    if copied == u32::MAX || copied == 0 {
        return None;
    }
    // SAFETY: `dwType` diz qual campo da união é válido.
    unsafe {
        match input.header.dwType {
            t if t == RIM_TYPEKEYBOARD.0 => {
                let key = input.data.keyboard;
                Some((key.VKey, u32::from(key.Flags) & RI_KEY_BREAK == 0))
            }
            t if t == RIM_TYPEMOUSE.0 => {
                let flags = u32::from(input.data.mouse.Anonymous.Anonymous.usButtonFlags);
                [
                    (RI_MOUSE_BUTTON_4_DOWN, VK_XBUTTON1.0, true),
                    (RI_MOUSE_BUTTON_4_UP, VK_XBUTTON1.0, false),
                    (RI_MOUSE_BUTTON_5_DOWN, VK_XBUTTON2.0, true),
                    (RI_MOUSE_BUTTON_5_UP, VK_XBUTTON2.0, false),
                ]
                .into_iter()
                .find_map(|(flag, vk, down)| (flags & flag != 0).then_some((vk, down)))
            }
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::UI::Input::GetRegisteredRawInputDevices;

    fn bind(text: &str) -> Option<Binding> {
        Some(text.parse().unwrap())
    }

    fn press(m: &mut Matcher, vk: u16, down: bool, modifiers: &[u16]) -> Vec<HotkeyEvent> {
        let mut events = Vec::new();
        m.key(vk, down, |k| modifiers.contains(&k), |e| events.push(e));
        events
    }

    #[test]
    fn parses_bindings() {
        assert_eq!(bind("f9").unwrap().vk, 0x78);
        let combo = bind("Ctrl + Shift + M").unwrap();
        assert!(combo.ctrl && combo.shift && !combo.alt && combo.vk == 0x4D);
        assert!(bind("Mouse4").unwrap().is_mouse());
        for bad in ["", "F25", "Ctrl", "Foo+F9", "+"] {
            assert!(bad.parse::<Binding>().is_err(), "{bad}");
        }
    }

    #[test]
    fn auto_repeat_toggles_once() {
        let mut m = Matcher::new(HotkeyConfig {
            toggle_mute: bind("F9"),
            ..Default::default()
        });
        assert_eq!(press(&mut m, 0x78, true, &[]), [HotkeyEvent::ToggleMute]);
        assert_eq!(press(&mut m, 0x78, true, &[]), []);
        assert_eq!(press(&mut m, 0x78, false, &[]), []);
        assert_eq!(press(&mut m, 0x78, true, &[]), [HotkeyEvent::ToggleMute]);
    }

    #[test]
    fn required_modifiers_are_enforced_and_extra_ones_ignored() {
        let mut m = Matcher::new(HotkeyConfig {
            toggle_mute: bind("Ctrl+M"),
            toggle_deafen: bind("F10"),
            ..Default::default()
        });
        assert_eq!(press(&mut m, 0x4D, true, &[]), []);
        assert_eq!(
            press(&mut m, 0x4D, true, &[VK_CONTROL.0]),
            [HotkeyEvent::ToggleMute]
        );
        assert_eq!(
            press(&mut m, 0x79, true, &[VK_CONTROL.0]),
            [HotkeyEvent::ToggleDeafen]
        );
    }

    #[test]
    fn push_to_talk_releases_even_if_key_up_is_lost() {
        let mut m = Matcher::new(HotkeyConfig {
            push_to_talk: bind("XButton1"),
            ..Default::default()
        });
        let vk = VK_XBUTTON1.0;
        assert_eq!(
            press(&mut m, vk, true, &[]),
            [HotkeyEvent::PushToTalk(true)]
        );
        let mut events = Vec::new();
        assert!(m.sync(|_| true, |e| events.push(e)));
        assert!(!m.sync(|_| false, |e| events.push(e)));
        assert_eq!(events, [HotkeyEvent::PushToTalk(false)]);
        assert_eq!(press(&mut m, vk, false, &[]), []);
    }

    fn registered_usages() -> Vec<u16> {
        let mut devices = [RAWINPUTDEVICE::default(); 8];
        let mut count = devices.len() as u32;
        // SAFETY: `count` é a capacidade do array.
        let written = unsafe {
            GetRegisteredRawInputDevices(
                Some(devices.as_mut_ptr()),
                &mut count,
                size_of::<RAWINPUTDEVICE>() as u32,
            )
        };
        devices[..written as usize]
            .iter()
            .map(|d| d.usUsage)
            .collect()
    }

    /// Um teste só, porque o registro é global ao processo.
    #[test]
    fn mouse_is_registered_only_when_bound_and_everything_is_released() {
        let (tx, _rx) = channel();
        let mut config = HotkeyConfig {
            toggle_mute: bind("F9"),
            ..Default::default()
        };
        let listener = HotkeyListener::start(config, tx.clone()).unwrap();
        assert_eq!(registered_usages(), [USAGE_KEYBOARD]);
        drop(listener);
        assert_eq!(registered_usages(), []);

        config.push_to_talk = bind("XButton2");
        let listener = HotkeyListener::start(config, tx.clone()).unwrap();
        let mut usages = registered_usages();
        usages.sort_unstable();
        assert_eq!(usages, [USAGE_MOUSE, USAGE_KEYBOARD]);
        drop(listener);
        assert_eq!(registered_usages(), []);

        config.backend = Backend::RegisterHotKey;
        assert!(matches!(
            HotkeyListener::start(config, tx),
            Err(HotkeyError::MouseNeedsRawInput)
        ));
    }

    #[test]
    fn register_hotkey_conflict_is_reported_and_drop_releases() {
        let config = HotkeyConfig {
            toggle_mute: bind("Ctrl+Alt+Shift+F23"),
            backend: Backend::RegisterHotKey,
            ..Default::default()
        };
        let (tx, _rx) = channel();
        let first = HotkeyListener::start(config, tx.clone()).unwrap();
        assert!(matches!(
            HotkeyListener::start(config, tx.clone()),
            Err(HotkeyError::Unavailable(_))
        ));
        drop(first);
        drop(HotkeyListener::start(config, tx).unwrap());
    }
}
