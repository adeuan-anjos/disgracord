//! O alocador do app: o mimalloc, com as páginas livres devolvidas na hora ao
//! sistema em vez de guardadas por um segundo.

use std::ffi::{c_int, c_long};

#[global_allocator]
static ALLOCATOR: mimalloc::MiMalloc = mimalloc::MiMalloc;

/// `mi_option_purge_delay` e `mi_option_page_commit_on_demand` no `mimalloc.h`
/// da versão fixada no `Cargo.toml`. O teste abaixo acusa se mudarem.
const PURGE_DELAY: c_int = 15;
const PAGE_COMMIT_ON_DEMAND: c_int = 40;

unsafe extern "C" {
    fn mi_option_set(option: c_int, value: c_long);
    #[cfg(test)]
    fn mi_option_get(option: c_int) -> c_long;
}

/// Antes de tudo no `main`: as opções valem para o que for alocado depois.
pub fn init() {
    // SAFETY: funções do mimalloc ligado acima, com opções que existem na
    // versão fixada.
    unsafe {
        mi_option_set(PURGE_DELAY, 0);
        mi_option_set(PAGE_COMMIT_ON_DEMAND, 1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Os valores de fábrica dizem que os números são das opções certas.
    #[test]
    fn the_option_numbers_match_the_pinned_mimalloc() {
        // SAFETY: só leitura e escrita de opções que existem.
        unsafe {
            assert_eq!(mi_option_get(PURGE_DELAY), 1000);
            assert_eq!(mi_option_get(PAGE_COMMIT_ON_DEMAND), 0);
            init();
            assert_eq!(mi_option_get(PURGE_DELAY), 0);
            assert_eq!(mi_option_get(PAGE_COMMIT_ON_DEMAND), 1);
        }
    }
}
