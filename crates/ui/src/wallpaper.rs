//! O papel de parede da conversa e as superfícies que ficam sobre ele.

use std::sync::{Arc, LazyLock};

use coss_gpui::Theme;
use coss_gpui::kit::{
    Bounds, Corners, Div, Hsla, ParentElement as _, Pixels, RenderImage, Styled as _, Window,
    canvas, div, point, px, rgb, size, white,
};
use coss_gpui::theme::{over, with_alpha};
use image::RgbaImage;

const WALLPAPER: &[u8] = include_bytes!("../../../assets/chat-bg.jpg");

/// Decodificado uma vez por processo: todos os quadros usam a mesma textura.
static IMAGE: LazyLock<Arc<RenderImage>> =
    LazyLock::new(|| Arc::new(RenderImage::new([image::Frame::new(decode_bgra())])));

/// Decodifica fora da thread da interface, antes do primeiro desenho.
pub fn preload() {
    LazyLock::force(&IMAGE);
}

fn decode_bgra() -> RgbaImage {
    let mut pixels = image::load_from_memory(WALLPAPER)
        .expect("o papel de parede embutido é um JPEG válido")
        .into_rgba8();
    // O GPUI espera BGRA.
    for pixel in pixels.pixels_mut() {
        pixel.0.swap(0, 2);
    }
    pixels
}

/// A arte e o véu escuro, para ser o primeiro filho de um contêiner
/// `relative`.
pub fn wallpaper(theme: &Theme) -> Div {
    div()
        .absolute()
        .inset_0()
        .overflow_hidden()
        .child(
            canvas(
                |_, _, _| {},
                |bounds, (), window, _| {
                    let art = IMAGE.size(0);
                    let image = cover_from_left(bounds, art.width.0 as f32, art.height.0 as f32);
                    // Só falha se a textura não couber na placa de vídeo: fica
                    // o véu.
                    let _ = window.paint_image(
                        bounds,
                        image,
                        Corners::default(),
                        Arc::clone(&IMAGE),
                        0,
                        false,
                    );
                },
            )
            .absolute()
            .inset_0()
            .size_full(),
        )
        .child(div().absolute().inset_0().bg(scrim(theme)))
}

/// Cobre a área toda sem deformar, a partir da borda esquerda: o que sobra na
/// largura é cortado só pela direita.
fn cover_from_left(area: Bounds<Pixels>, width: f32, height: f32) -> Bounds<Pixels> {
    let scale = (f32::from(area.size.width) / width).max(f32::from(area.size.height) / height);
    let drawn = size(px(width * scale), px(height * scale));
    Bounds::new(
        point(
            area.origin.x,
            area.origin.y + (area.size.height - drawn.height) / 2.,
        ),
        drawn,
    )
}

/// A arte sem o véu, centralizada e ampliada por `zoom`. O que passar da área
/// tem de ser cortado pelo contêiner.
pub fn paint_centered(area: Bounds<Pixels>, zoom: f32, window: &mut Window) {
    let art = IMAGE.size(0);
    let cover = cover_from_left(area, art.width.0 as f32, art.height.0 as f32);
    let image = Bounds::centered_at(area.center(), cover.size.map(|side| side * zoom));
    // Só falha se a textura não couber na placa de vídeo: fica sem a arte.
    let _ = window.paint_image(
        image,
        image,
        Corners::default(),
        Arc::clone(&IMAGE),
        0,
        false,
    );
}

fn scrim(theme: &Theme) -> Hsla {
    with_alpha(theme.background, 0.65)
}

/// O que fica direto sobre a arte.
pub fn on_art() -> Hsla {
    white()
}

pub fn on_art_muted() -> Hsla {
    with_alpha(white(), 0.8)
}

/// A pílula discreta do aviso de conversa vazia.
pub fn hint() -> Hsla {
    with_alpha(rgb(0x0b0f19).into(), 0.45)
}

/// Fundo dos textos sobre a arte.
pub fn panel(theme: &Theme) -> Hsla {
    with_alpha(theme.background, 0.88)
}

/// O desbotado do alto e do fim da lista, da cor do véu.
pub fn edge(theme: &Theme) -> Hsla {
    with_alpha(theme.background, 0.6)
}

/// O balão: a cor do tema, só que quase opaca.
pub fn bubble(theme: &Theme, own: bool) -> Hsla {
    let tint = with_alpha(theme.foreground, if own { 0.14 } else { 0.05 });
    with_alpha(over(tint, theme.background), 0.92)
}

/// Opacidade do texto de uma mensagem apagada.
pub const DELETED_OPACITY: f32 = 0.72;

/// Etiqueta para textos pequenos soltos (autor, horário).
pub fn chip(theme: &Theme) -> Div {
    div()
        .px(px(6.))
        .rounded_full()
        .bg(panel(theme))
        .text_color(theme.foreground)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::theme::theme;
    use coss_gpui::kit::Rgba;

    #[test]
    fn the_wallpaper_decodes_to_bgra_once() {
        let image = decode_bgra();
        assert!(image.width() <= 1920 && image.width() > image.height());
        // O céu no alto, ao centro, é azul: em BGRA, o primeiro canal.
        let [b, _, r, a] = image.get_pixel(image.width() / 2, 40).0;
        assert!(b > r);
        assert_eq!(a, 255);
        assert!(Arc::ptr_eq(&IMAGE, &IMAGE));
    }

    /// Contraste da WCAG.
    fn contrast(a: Hsla, b: Hsla) -> f32 {
        let luminance = |color: Hsla| {
            let color: Rgba = color.into();
            let linear = |c: f32| {
                if c <= 0.04045 {
                    c / 12.92
                } else {
                    ((c + 0.055) / 1.055).powf(2.4)
                }
            };
            0.2126 * linear(color.r) + 0.7152 * linear(color.g) + 0.0722 * linear(color.b)
        };
        let (a, b) = (luminance(a), luminance(b));
        (a.max(b) + 0.05) / (a.min(b) + 0.05)
    }

    /// A arte sob o véu, no pior caso: um pixel preto e um branco.
    fn backdrops(theme: &Theme) -> [Hsla; 2] {
        [0x000000, 0xffffff].map(|pixel| over(scrim(theme), rgb(pixel).into()))
    }

    /// O texto passa de 7:1 sobre o pior pixel possível.
    #[test]
    fn text_is_readable_over_any_pixel() {
        let theme = theme();
        for art in backdrops(&theme) {
            let surfaces = [
                panel(&theme),
                bubble(&theme, true),
                bubble(&theme, false),
                // As pílulas de data da biblioteca.
                with_alpha(theme.popover, 0.9),
            ];
            for surface in surfaces {
                let ratio = contrast(theme.foreground, over(surface, art));
                assert!(ratio >= 7., "{ratio}");
            }
        }
    }

    #[test]
    fn deleted_and_empty_texts_are_readable_over_any_pixel() {
        let theme = theme();
        for art in backdrops(&theme) {
            for own in [true, false] {
                let surface = over(bubble(&theme, own), art);
                let text = over(with_alpha(theme.foreground, DELETED_OPACITY), surface);
                let ratio = contrast(text, surface);
                assert!(ratio >= 4.5, "apagada: {ratio}");
            }
            let surface = over(hint(), art);
            let title = contrast(on_art(), surface);
            assert!(title >= 7., "título: {title}");
            let subtitle = contrast(over(on_art_muted(), surface), surface);
            assert!(subtitle >= 4.5, "subtítulo: {subtitle}");
        }
    }

    /// Estreita, larga ou baixa: começa na esquerda e cobre a área toda.
    #[test]
    fn the_art_is_anchored_to_the_left_and_covers_the_area() {
        for (width, height) in [(468., 440.), (828., 680.), (1668., 1040.), (2400., 600.)] {
            let area = Bounds::new(point(px(320.), px(40.)), size(px(width), px(height)));
            let drawn = cover_from_left(area, 1672., 941.);
            assert_eq!(drawn.origin.x, area.origin.x);
            assert!(drawn.size.width >= area.size.width - px(0.01));
            assert!(drawn.size.height >= area.size.height - px(0.01));
            let (above, below) = (
                area.origin.y - drawn.origin.y,
                drawn.bottom() - area.bottom(),
            );
            assert!((above - below).abs() < px(0.01));
            let ratio = drawn.size.width / drawn.size.height;
            assert!((ratio - 1672. / 941.).abs() < 0.001);
        }
    }
}
