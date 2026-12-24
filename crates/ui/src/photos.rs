//! Fotos das pessoas: pedidas ao daemon e reduzidas ao tamanho em que aparecem.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::Arc;

use coss_gpui::kit::{App, AppContext as _, Context, RenderImage};
use disgracord_protocol::ipc::IpcCommand;
use image::imageops::FilterType;
use image::{ImageReader, Limits};

use crate::app::Root;

/// Lado em pixels físicos: a maior foto da interface tem 64 px, a 200%. A placa
/// de vídeo reduziria a original direto para 24 px, com serrilhado.
const SIDE: u32 = 128;
/// O daemon nunca envia mais que 512; a folga é para outros clientes.
const MAX_SOURCE_SIDE: u32 = 4096;

pub enum Photo {
    Loading,
    Ready(Arc<RenderImage>),
    Failed,
}

/// Por `avatar_id`, que muda a cada foto nova.
pub type Photos = HashMap<String, Photo>;

impl Root {
    /// Pede as fotos que faltam e solta as que ninguém mais usa. Com `retry`,
    /// pede de novo as que não chegaram.
    pub fn request_photos(&mut self, retry: bool, cx: &mut App) {
        let model = &self.model;
        let wanted: HashSet<String> = (model.participants.iter().map(|p| &p.avatar_id))
            .chain(model.users.iter().flatten().map(|u| &u.avatar_id))
            .chain(model.account.iter().map(|a| &a.avatar_id))
            .flatten()
            .cloned()
            .collect();
        self.photos.retain(|id, photo| {
            let keep = wanted.contains(id);
            if !keep {
                release(photo, cx);
            }
            keep
        });
        for avatar_id in wanted {
            let ask = match self.photos.get(&avatar_id) {
                None => true,
                Some(Photo::Ready(_)) => false,
                Some(_) => retry,
            };
            if ask {
                self.photos.insert(avatar_id.clone(), Photo::Loading);
                self.send(IpcCommand::FetchAvatar { avatar_id });
            }
        }
    }

    pub fn photo_ready(&mut self, avatar_id: String, path: String, cx: &mut Context<Self>) {
        let loaded = cx.background_spawn(async move { load(Path::new(&path)) });
        cx.spawn(async move |this, cx| {
            let loaded = loaded.await;
            let _ = this.update(cx, |this, cx| {
                // A pessoa pode ter trocado de foto nesse meio-tempo.
                if let Some(photo) = this.photos.get_mut(&avatar_id) {
                    release(photo, cx);
                    *photo = loaded.map_or(Photo::Failed, Photo::Ready);
                    cx.notify();
                }
            });
        })
        .detach();
    }

    pub fn photo(&self, avatar_id: Option<&str>) -> Option<Arc<RenderImage>> {
        match self.photos.get(avatar_id?)? {
            Photo::Ready(image) => Some(image.clone()),
            Photo::Loading | Photo::Failed => None,
        }
    }

    /// A foto de quem escreveu uma mensagem.
    pub fn photo_of(&self, user_id: &str) -> Option<Arc<RenderImage>> {
        self.photo(self.model.person(user_id)?.avatar_id.as_deref())
    }
}

/// Tira a foto da memória da placa de vídeo.
fn release(photo: &Photo, cx: &mut App) {
    if let Photo::Ready(image) = photo {
        cx.drop_image(image.clone(), None);
    }
}

fn load(path: &Path) -> Option<Arc<RenderImage>> {
    let mut reader = ImageReader::open(path).ok()?.with_guessed_format().ok()?;
    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_SOURCE_SIDE);
    limits.max_image_height = Some(MAX_SOURCE_SIDE);
    reader.limits(limits);
    let image = reader.decode().ok()?;
    let mut pixels = image
        .resize_to_fill(SIDE, SIDE, FilterType::Lanczos3)
        .into_rgba8();
    // O GPUI espera BGRA.
    for pixel in pixels.pixels_mut() {
        pixel.0.swap(0, 2);
    }
    Some(Arc::new(RenderImage::new([image::Frame::new(pixels)])))
}
