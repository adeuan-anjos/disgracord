//! O ícone da marca dentro da janela.

use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::Arc;

use coss_gpui::kit::{Img, RenderImage, Styled as _, Window, img, px};
use image::RgbaImage;
use image::imageops::{FilterType, resize};

const BRAND: &[u8] = include_bytes!("../../../assets/brand.png");

thread_local! {
    /// Uma cópia por tamanho em pixels da tela.
    static SIZES: RefCell<HashMap<u32, Arc<RenderImage>>> = RefCell::default();
}

/// A marca com `size` de lado. O GPUI reduz imagens sem mipmaps, o que
/// serrilha: aqui ela já vai no tamanho exato em pixels.
pub fn brand(size: f32, window: &Window) -> Img {
    let pixels = (size * window.scale_factor()).round().max(1.) as u32;
    let image = SIZES.with_borrow_mut(|sizes| {
        Arc::clone(sizes.entry(pixels).or_insert_with(|| {
            Arc::new(RenderImage::new([image::Frame::new(scaled_bgra(pixels))]))
        }))
    });
    img(image).size(px(size)).flex_shrink_0()
}

fn scaled_bgra(size: u32) -> RgbaImage {
    let mut source = image::load_from_memory(BRAND)
        .expect("a marca embutida é um PNG válido")
        .into_rgba8();
    // Com a cor multiplicada pelo alfa, os cantos transparentes não escurecem
    // o contorno.
    for pixel in source.pixels_mut() {
        let [r, g, b, a] = pixel.0;
        let multiply = |c: u8| (u16::from(c) * u16::from(a) / 255) as u8;
        pixel.0 = [multiply(r), multiply(g), multiply(b), a];
    }
    let mut scaled = resize(&source, size, size, FilterType::Lanczos3);
    for pixel in scaled.pixels_mut() {
        let [r, g, b, a] = pixel.0;
        let divide = |c: u8| (u16::from(c) * 255 / u16::from(a.max(1))).min(255) as u8;
        // O GPUI espera BGRA, com alfa não pré-multiplicado.
        pixel.0 = [divide(b), divide(g), divide(r), a];
    }
    scaled
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_brand_scales_with_transparent_corners() {
        for size in [20, 40, 112] {
            let image = scaled_bgra(size);
            assert_eq!(image.dimensions(), (size, size));
            // O filtro pode deixar um resíduo invisível.
            assert!(image.get_pixel(0, 0).0[3] < 4);
            assert_eq!(image.get_pixel(size / 2, size / 2).0[3], 255);
            // A parede à direita é vermelha: em BGRA, o terceiro canal.
            let [b, _, r, _] = image.get_pixel(size * 3 / 4, size / 2).0;
            assert!(r > b);
        }
    }
}
