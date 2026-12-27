//! Prioridade com que o Windows abre os jogos protegidos.
//!
//! O próprio Windows a aplica ao criar o processo (`PerfOptions`): ninguém abre o
//! jogo para ajuste, e o anti-cheat não tem o que recusar. Fica no registro da
//! máquina, então gravar exige administrador.

use std::io;

use windows::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS, WIN32_ERROR};
use windows::Win32::System::Registry::{
    HKEY, HKEY_LOCAL_MACHINE, REG_DWORD, RRF_RT_REG_DWORD, RegDeleteKeyValueW, RegDeleteKeyW,
    RegGetValueW, RegQueryInfoKeyW, RegSetKeyValueW,
};
use windows::core::{HSTRING, w};

use super::PROTECTED_GAMES;

const OPTIONS: &str = r"SOFTWARE\Microsoft\Windows NT\CurrentVersion\Image File Execution Options";
static HIGH: u32 = 3;

/// Onde ficam as opções; nos testes, uma chave própria.
struct Place<'a>(HKEY, &'a str);

const WINDOWS: Place = Place(HKEY_LOCAL_MACHINE, OPTIONS);

/// Todos os jogos protegidos já abrem com prioridade alta.
pub fn is_on() -> bool {
    WINDOWS.is_on()
}

/// Exige administrador.
pub fn set(on: bool) -> io::Result<()> {
    WINDOWS.set(on)
}

impl Place<'_> {
    fn game(&self, game: &str) -> HSTRING {
        HSTRING::from(format!(r"{}\{game}", self.1))
    }

    fn options(&self, game: &str) -> HSTRING {
        HSTRING::from(format!(r"{}\{game}\PerfOptions", self.1))
    }

    fn is_on(&self) -> bool {
        PROTECTED_GAMES
            .iter()
            .all(|game| self.class(game) == Some(HIGH))
    }

    fn class(&self, game: &str) -> Option<u32> {
        let mut class = 0u32;
        let mut size = size_of::<u32>() as u32;
        // SAFETY: ponteiros válidos, e `size` é o tamanho de `class`.
        let result = unsafe {
            RegGetValueW(
                self.0,
                &self.options(game),
                w!("CpuPriorityClass"),
                RRF_RT_REG_DWORD,
                None,
                Some((&raw mut class).cast()),
                Some(&mut size),
            )
        };
        (result == ERROR_SUCCESS).then_some(class)
    }

    fn set(&self, on: bool) -> io::Result<()> {
        PROTECTED_GAMES.iter().try_for_each(|game| {
            if on {
                self.raise(game)
            } else {
                self.forget(game)
            }
        })
    }

    fn raise(&self, game: &str) -> io::Result<()> {
        // SAFETY: o valor vive durante a chamada, e o tamanho é o dele.
        check(unsafe {
            RegSetKeyValueW(
                self.0,
                &self.options(game),
                w!("CpuPriorityClass"),
                REG_DWORD.0,
                Some((&raw const HIGH).cast()),
                size_of::<u32>() as u32,
            )
        })
    }

    /// Tira só o nosso valor; as chaves, só se ficarem vazias.
    fn forget(&self, game: &str) -> io::Result<()> {
        if self.class(game) != Some(HIGH) {
            return Ok(());
        }
        let (game, options) = (self.game(game), self.options(game));
        // SAFETY: strings vivas durante as chamadas.
        unsafe {
            check(RegDeleteKeyValueW(self.0, &options, w!("CpuPriorityClass")))?;
            for key in [&options, &game] {
                if self.is_empty(key) {
                    check(RegDeleteKeyW(self.0, key))?;
                }
            }
        }
        Ok(())
    }

    fn is_empty(&self, path: &HSTRING) -> bool {
        use windows::Win32::System::Registry::{KEY_READ, RegOpenKeyExW};
        use windows::core::Owned;
        let (mut key, mut keys, mut values) = (HKEY::default(), 1, 1);
        // SAFETY: ponteiros válidos; a chave é fechada por `Owned`.
        unsafe {
            if RegOpenKeyExW(self.0, path, None, KEY_READ, &mut key) != ERROR_SUCCESS {
                return false;
            }
            let key = Owned::new(key);
            let result = RegQueryInfoKeyW(
                *key,
                None,
                None,
                None,
                Some(&mut keys),
                None,
                None,
                Some(&mut values),
                None,
                None,
                None,
                None,
            );
            result == ERROR_SUCCESS && keys == 0 && values == 0
        }
    }
}

fn check(result: WIN32_ERROR) -> io::Result<()> {
    match result {
        ERROR_SUCCESS | ERROR_FILE_NOT_FOUND => Ok(()),
        error => Err(io::Error::from_raw_os_error(error.0 as i32)),
    }
}

#[cfg(test)]
mod tests {
    use windows::Win32::System::Registry::{HKEY_CURRENT_USER, RegDeleteTreeW};

    use super::*;

    #[test]
    fn sets_and_forgets_without_touching_the_rest() {
        let path = format!(r"Software\DisgracordTeste-{}", std::process::id());
        let place = Place(HKEY_CURRENT_USER, &path);
        assert!(!place.is_on());
        place.set(true).unwrap();
        assert!(place.is_on());
        // Outra opção da pessoa para o PUBG, e uma prioridade que não é nossa.
        let io: u32 = 1;
        let normal: u32 = 2;
        for (game, name, value) in [
            ("tslgame.exe", w!("IoPriority"), &io),
            ("cs2.exe", w!("CpuPriorityClass"), &normal),
        ] {
            // SAFETY: valor vivo durante a chamada, com o próprio tamanho.
            check(unsafe {
                RegSetKeyValueW(
                    place.0,
                    &place.options(game),
                    name,
                    REG_DWORD.0,
                    Some((&raw const *value).cast()),
                    4,
                )
            })
            .unwrap();
        }
        assert!(!place.is_on());
        place.set(false).unwrap();
        assert_eq!(place.class("tslgame.exe"), None);
        assert!(!place.is_empty(&place.options("tslgame.exe")));
        assert_eq!(place.class("cs2.exe"), Some(normal));
        place.set(false).unwrap();
        // SAFETY: apaga só a chave criada por este teste.
        let _ = unsafe { RegDeleteTreeW(place.0, &HSTRING::from(path.as_str())) };
    }
}
