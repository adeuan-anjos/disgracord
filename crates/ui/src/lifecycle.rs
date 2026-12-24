//! Quando a interface deve se encerrar sozinha, e a instância única.

use std::time::{Duration, Instant};

use coss_gpui::kit::Window;
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use windows::Win32::Foundation::{HANDLE, HWND, WAIT_ABANDONED, WAIT_OBJECT_0};
use windows::Win32::Graphics::Gdi::{MONITOR_DEFAULTTONEAREST, MonitorFromWindow};
use windows::Win32::System::Threading::{
    CreateMutexW, OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
    QueryFullProcessImageNameW, WaitForSingleObject,
};
use windows::Win32::UI::Shell::{
    QUNS_BUSY, QUNS_RUNNING_D3D_FULL_SCREEN, SHQueryUserNotificationState,
};
use windows::Win32::UI::WindowsAndMessaging::{
    FindWindowW, GetForegroundWindow, GetWindowThreadProcessId, SW_RESTORE, SetForegroundWindow,
    ShowWindowAsync,
};
use windows::core::{HSTRING, Owned, PCWSTR, PWSTR};

/// Mostra a tela dos outros; o mesmo nome de `crates/daemon/src/screen.rs`.
const SCREEN_EXE: &str = "disgracord-screen.exe";

/// Prazo para encerrar depois de minimizar.
#[derive(Debug, Default)]
pub struct Grace(Option<Instant>);

impl Grace {
    /// Minimizou. Um segundo aviso não estende o prazo.
    pub fn start(&mut self, now: Instant, delay: Duration) {
        self.0.get_or_insert(now + delay);
    }

    /// Restaurou, ou o daemon pediu a janela.
    pub fn cancel(&mut self) {
        self.0 = None;
    }

    pub fn expired(&self, now: Instant) -> bool {
        self.0.is_some_and(|deadline| now >= deadline)
    }
}

/// Um jogo ou programa ocupa a tela inteira.
pub fn fullscreen_app_running() -> bool {
    // SAFETY: consulta sem argumentos.
    unsafe { SHQueryUserNotificationState() }
        .is_ok_and(|state| state == QUNS_RUNNING_D3D_FULL_SCREEN || state == QUNS_BUSY)
        && !watching_in_front()
}

pub fn hwnd(window: &Window) -> Option<HWND> {
    match HasWindowHandle::window_handle(window).ok()?.as_raw() {
        RawWindowHandle::Win32(handle) => Some(HWND(handle.hwnd.get() as *mut _)),
        _ => None,
    }
}

/// O programa em primeiro plano está em outro monitor.
pub fn foreground_on_another_monitor(window: &Window) -> bool {
    // SAFETY: consultas que toleram janelas já fechadas.
    hwnd(window).is_some_and(|window| unsafe {
        MonitorFromWindow(window, MONITOR_DEFAULTTONEAREST)
            != MonitorFromWindow(GetForegroundWindow(), MONITOR_DEFAULTTONEAREST)
    })
}

/// A tela de alguém em tela cheia não é um jogo: a interface continua aberta.
fn watching_in_front() -> bool {
    let mut path = [0u16; 1024];
    let mut length = path.len() as u32;
    let mut pid = 0;
    // SAFETY: ponteiros válidos durante as chamadas, e o handle é fechado por
    // `Owned`.
    let found = unsafe {
        GetWindowThreadProcessId(GetForegroundWindow(), Some(&mut pid));
        OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).and_then(|process| {
            let process = Owned::new(process);
            let path = PWSTR(path.as_mut_ptr());
            QueryFullProcessImageNameW(*process, PROCESS_NAME_WIN32, path, &mut length)
        })
    };
    let path = String::from_utf16_lossy(&path[..length as usize]);
    found.is_ok() && path.to_ascii_lowercase().ends_with(SCREEN_EXE)
}

/// Garante uma janela por usuário. Devolve `false`, depois de trazer a outra
/// para a frente, se já houver uma aberta.
pub fn claim_single_instance(name: &str, title: &str) -> bool {
    let name = HSTRING::from(format!("Local\\{name}"));
    let title = HSTRING::from(title);
    // SAFETY: as strings vivem durante as chamadas. O mutex fica aberto até o
    // processo terminar, de propósito.
    unsafe {
        let Ok(mutex) = CreateMutexW(None, false, &name) else {
            return true;
        };
        for _ in 0..50 {
            if acquired(mutex) {
                return true;
            }
            // Sem janela, a outra instância está abrindo ou se encerrando.
            if let Ok(window) = FindWindowW(PCWSTR::null(), &title) {
                let _ = ShowWindowAsync(window, SW_RESTORE);
                let _ = SetForegroundWindow(window);
                return false;
            }
        }
    }
    false
}

/// # Safety
/// `mutex` deve ser um handle válido.
unsafe fn acquired(mutex: HANDLE) -> bool {
    // SAFETY: garantido por quem chama.
    let result = unsafe { WaitForSingleObject(mutex, 100) };
    result == WAIT_OBJECT_0 || result == WAIT_ABANDONED
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grace_expires_only_while_minimized() {
        let start = Instant::now();
        let delay = Duration::from_secs(25);
        let mut grace = Grace::default();
        assert!(!grace.expired(start + delay * 10));

        grace.start(start, delay);
        assert!(!grace.expired(start + delay - Duration::from_millis(1)));
        assert!(grace.expired(start + delay));

        // Restaurar cancela; minimizar de novo conta do zero.
        grace.cancel();
        assert!(!grace.expired(start + delay));
        grace.start(start + delay, delay);
        assert!(!grace.expired(start + delay));
        assert!(grace.expired(start + delay * 2));
    }

    #[test]
    fn repeated_minimize_events_keep_the_first_deadline() {
        let start = Instant::now();
        let delay = Duration::from_secs(5);
        let mut grace = Grace::default();
        grace.start(start, delay);
        grace.start(start + Duration::from_secs(4), delay);
        assert!(grace.expired(start + delay));
    }
}
