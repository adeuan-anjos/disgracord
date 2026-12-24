//! A imagem de uma tela, levada do `disgracord-screen.exe` à interface sem
//! passar pelo daemon, que só entrega o nome.
//!
//! O processo de tela cria, só para o usuário e com um nome imprevisível:
//!
//! - uma memória compartilhada com o [`Header`], que começa zerada;
//! - um evento de reset automático, sinalizado a cada quadro;
//! - [`BUFFERS`] texturas BGRA8 de [`SIZE`] com *keyed mutex* (sempre a chave
//!   0), recriadas com outra `epoch` quando a placa de vídeo é reiniciada.
//!
//! Ele nunca escreve na textura publicada por último. A interface a copia para
//! uma textura própria com o mutex adquirido, sem esperar por ele: ocupado, é
//! porque já há outra publicada.

use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};

pub const BUFFERS: usize = 3;
/// De cada textura. A imagem ocupa o canto de cima, à esquerda.
pub const SIZE: (u32, u32) = (1920, 1080);

pub fn header_name(name: &str) -> String {
    format!("{name}-header")
}

pub fn event_name(name: &str) -> String {
    format!("{name}-frame")
}

pub fn texture_name(name: &str, epoch: u32, buffer: usize) -> String {
    format!("{name}-{epoch}-{buffer}")
}

/// Um quadro publicado. A sequência dá a volta: só serve para comparar.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Published {
    /// Começa em 1.
    pub epoch: u32,
    pub sequence: u32,
    pub buffer: usize,
}

const SEQUENCE_BITS: u32 = 30;

#[repr(C)]
pub struct Header {
    published: AtomicU64,
    wanted: AtomicU32,
    content: [AtomicU32; BUFFERS],
}

impl Header {
    pub fn publish(&self, frame: Published) {
        let sequence = frame.sequence & ((1 << SEQUENCE_BITS) - 1);
        let low = sequence << 2 | frame.buffer as u32;
        let value = u64::from(frame.epoch) << 32 | u64::from(low);
        self.published.store(value, Ordering::Release);
    }

    /// `None` até o primeiro quadro.
    pub fn latest(&self) -> Option<Published> {
        let value = self.published.load(Ordering::Acquire);
        let frame = Published {
            epoch: (value >> 32) as u32,
            sequence: value as u32 >> 2,
            buffer: (value & 3) as usize,
        };
        (frame.epoch > 0 && frame.buffer < BUFFERS).then_some(frame)
    }

    /// Onde a interface desenha a imagem, em pixels da tela: o processo de tela
    /// já a entrega reduzida, com um filtro melhor que o da interface.
    pub fn want(&self, size: (u32, u32)) {
        self.wanted.store(pack(size), Ordering::Relaxed);
    }

    /// Limitado ao tamanho das texturas; `None` se a interface não informou.
    pub fn wanted(&self) -> Option<(u32, u32)> {
        unpack(self.wanted.load(Ordering::Relaxed))
    }

    /// O tamanho da imagem em uma textura. Com o mutex dela adquirido.
    pub fn set_content(&self, buffer: usize, size: (u32, u32)) {
        self.content[buffer].store(pack(size), Ordering::Relaxed);
    }

    pub fn content(&self, buffer: usize) -> Option<(u32, u32)> {
        unpack(self.content[buffer].load(Ordering::Relaxed))
    }
}

fn pack((width, height): (u32, u32)) -> u32 {
    width.min(SIZE.0) << 16 | height.min(SIZE.1)
}

fn unpack(value: u32) -> Option<(u32, u32)> {
    let (width, height) = (value >> 16, value & 0xffff);
    (width > 0 && height > 0).then_some((width.min(SIZE.0), height.min(SIZE.1)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_header_starts_empty_and_keeps_sizes_inside_the_textures() {
        // SAFETY: só inteiros atômicos, para os quais zero é um valor válido.
        let header: Header = unsafe { std::mem::zeroed() };
        assert_eq!((header.latest(), header.wanted()), (None, None));
        for (sequence, buffer) in [(0, 0), (7, 2), ((1 << SEQUENCE_BITS) - 1, 1)] {
            let frame = Published {
                epoch: u32::MAX,
                sequence,
                buffer,
            };
            header.publish(frame);
            assert_eq!(header.latest(), Some(frame));
        }
        header.want((3840, 900));
        assert_eq!(header.wanted(), Some((1920, 900)));
        header.set_content(1, (800, 450));
        assert_eq!(header.content(1), Some((800, 450)));
        assert_eq!(header.content(0), None);
    }
}
