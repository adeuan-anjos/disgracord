//! Ícones que o coss-gpui não tem, no mesmo traço dos dele.

use coss_gpui::kit::{Hsla, Styled as _, Svg, px, svg};

macro_rules! icon {
    ($shapes:literal) => {
        concat!(
            r#"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round">"#,
            $shapes,
            "</svg>"
        )
    };
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Glyph {
    Mic,
    MicOff,
    Headphones,
    HeadphonesOff,
    Sliders,
    Screen,
}

impl Glyph {
    fn svg(self) -> &'static str {
        match self {
            Self::Mic => icon!(
                r#"<path d="M12 2a3 3 0 0 0-3 3v7a3 3 0 0 0 6 0V5a3 3 0 0 0-3-3zM19 10v2a7 7 0 0 1-14 0v-2M12 19v3"/>"#
            ),
            Self::MicOff => icon!(
                r#"<path d="M12 2a3 3 0 0 0-3 3v7a3 3 0 0 0 6 0V5a3 3 0 0 0-3-3zM19 10v2a7 7 0 0 1-14 0v-2M12 19v3M3 3l18 18"/>"#
            ),
            Self::Headphones => icon!(
                r#"<path d="M3 14v-2a9 9 0 0 1 18 0v2M3 14h3a1 1 0 0 1 1 1v4a1 1 0 0 1-1 1H5a2 2 0 0 1-2-2zM21 14h-3a1 1 0 0 0-1 1v4a1 1 0 0 0 1 1h1a2 2 0 0 0 2-2z"/>"#
            ),
            Self::HeadphonesOff => icon!(
                r#"<path d="M3 14v-2a9 9 0 0 1 18 0v2M3 14h3a1 1 0 0 1 1 1v4a1 1 0 0 1-1 1H5a2 2 0 0 1-2-2zM21 14h-3a1 1 0 0 0-1 1v4a1 1 0 0 0 1 1h1a2 2 0 0 0 2-2zM3 3l18 18"/>"#
            ),
            Self::Screen => icon!(
                r#"<path d="M5 4h14a2 2 0 0 1 2 2v9a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2V6a2 2 0 0 1 2-2zM8 21h8M12 17v4"/>"#
            ),
            Self::Sliders => icon!(
                r#"<path d="M4 7h9M19 7h1M4 17h1M11 17h9"/><circle cx="16" cy="7" r="3"/><circle cx="8" cy="17" r="3"/>"#
            ),
        }
    }
}

pub fn glyph(glyph: Glyph, size: f32, color: Hsla) -> Svg {
    svg()
        .data(glyph.svg().as_bytes())
        .size(px(size))
        .flex_shrink_0()
        .text_color(color)
}
