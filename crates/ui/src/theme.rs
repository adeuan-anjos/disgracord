//! As cores do aplicativo: o tema escuro do coss-gpui com os tons do Disgraçord.

use coss_gpui::Theme;
use coss_gpui::kit::{App, Hsla, rgb, white};
use coss_gpui::theme::with_alpha;

/// Cores dos avatares, todas legíveis com texto branco.
const AVATARS: [u32; 8] = [
    0xa8641b, 0x7d4bb0, 0x2b719c, 0xb3283d, 0x4b7d3a, 0xa34f35, 0x2e7d6f, 0x8a4b76,
];

/// O único tema. Chame depois de `coss_gpui::init`, que segue o do Windows.
pub fn init(cx: &mut App) {
    cx.set_global(theme());
}

pub fn theme() -> Theme {
    let line = with_alpha(white(), 0.07);
    Theme {
        background: rgb(0x141414).into(),
        sidebar: rgb(0x111111).into(),
        popover: rgb(0x1d1d1d).into(),
        foreground: rgb(0xf5f5f5).into(),
        muted_foreground: rgb(0xa3a3a3).into(),
        accent: with_alpha(white(), 0.05),
        border: line,
        sidebar_border: line,
        success: rgb(0x10b981).into(),
        destructive_foreground: rgb(0xf87171).into(),
        ..Theme::dark()
    }
}

/// A cor do avatar de alguém, sempre a mesma em qualquer computador.
pub fn avatar_color(user_id: &str) -> Hsla {
    rgb(AVATARS[avatar_index(user_id)]).into()
}

/// FNV-1a: o hash da biblioteca padrão pode mudar entre versões do Rust.
fn avatar_index(user_id: &str) -> usize {
    let hash = user_id.bytes().fold(0x811c_9dc5_u32, |hash, byte| {
        (hash ^ u32::from(byte)).wrapping_mul(0x0100_0193)
    });
    hash as usize % AVATARS.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn avatar_colors_are_stable_and_varied() {
        // Valores fixos: mudar o hash trocaria a cor de todo mundo.
        assert_eq!(["", "a", "foobar"].map(avatar_index), [5, 4, 0]);
        let used: std::collections::HashSet<_> =
            (0..100).map(|i| avatar_index(&format!("u_{i}"))).collect();
        assert_eq!(used.len(), AVATARS.len());
    }
}
