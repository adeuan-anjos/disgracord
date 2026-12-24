//! O chat: histórico virtual, compositor, anexos e visualizador de imagens.

use std::path::PathBuf;
use std::sync::Arc;

use coss_gpui::chat_composer::MAX_ROWS;
use coss_gpui::hover_group::HoverGroup;
use coss_gpui::kit::base::input::Paste;
use coss_gpui::kit::prelude::FluentBuilder as _;
use coss_gpui::kit::{
    AnyElement, App, AppContext as _, ClipboardEntry, ClipboardItem, Context, ElementId, Entity,
    ExternalPaths, FocusHandle, FontWeight, InteractiveElement as _, IntoElement, ListOffset,
    ObjectFit, ParentElement as _, PathPromptFilter, PathPromptOptions, RenderImage, Role,
    SharedString, StatefulInteractiveElement as _, Styled as _, StyledImage as _, Window, div, img,
    px, relative,
};
use coss_gpui::media::shell;
use coss_gpui::{
    ATTACHMENT_INSET, ActionAlign, ActiveTheme as _, Avatar, Button, ButtonSize, ButtonVariant,
    ChatBubble, ChatDatePill, ChatHistory, ChatImage, ChatMessage as MessageView,
    ChatMessageActionToolbar, ChatMessageText, ChatReplyReference, ChatRow, ChatSide,
    ChatUnreadDivider, Composer, ComposerActionGroup, ComposerActions, ComposerInput,
    ComposerLayout, ComposerPart, ComposerSubmit, IconName, Kbd, MediaDownload, MediaViewer,
    MenuItem, Side, SubmitOnEnter, Theme, ToastType, Tooltip, ViewerContent, ViewerIntent,
    ViewerItem, ViewerKind, ViewerLabels, ViewerSender,
};
use disgracord_protocol::ChatMessage;
use disgracord_protocol::ipc::IpcCommand;

use crate::app::{Root, TITLE_BAR};
use crate::clipboard::{self, AttachError, Pasted, Payload, Prepared};
use crate::model::{
    MAX_MESSAGE_CHARS, Media, capitalize, clock, day_label, grouped, local_time, preview, same_day,
};
use crate::store::{Change, Msg, Source};
use crate::suggestion::fill_on_tab;
use crate::wallpaper::{self, chip, panel, wallpaper};
use crate::widgets::{caption, column, heading, on_click, row, toast};

pub type History = ChatHistory<Source>;

const JUMP_LABEL: &str = "Ir para a última mensagem";

/// Páginas antigas percorridas atrás de uma citação antes de desistir.
const MAX_SEEK_PAGES: usize = 40;

pub struct Attachment {
    payload: Payload,
    name: SharedString,
    width: u32,
    height: u32,
    thumbnail: Arc<RenderImage>,
}

/// Mensagem enviada e ainda não confirmada, para devolver ao compositor se
/// falhar.
pub struct PendingSend {
    body: String,
    reply_to: Option<String>,
    attachment: Option<Attachment>,
}

pub struct Viewer {
    seq: i64,
    zoom: f32,
    focus: FocusHandle,
}

impl Root {
    // ----- Histórico -----

    fn source(&self) -> Source {
        Source {
            store: self.store.clone(),
            daemon: self.daemon.clone(),
        }
    }

    /// Recria a janela do histórico. Sem `anchor`, começa no fim.
    pub fn rebuild_history(&mut self, anchor: Option<i64>, cx: &mut Context<Self>) {
        let source = self.source();
        self.history = cx.new(|cx| History::new(source, cx));
        cx.observe(&self.history, |_, _, cx| cx.notify()).detach();
        self.restore_scroll = anchor;
        cx.notify();
    }

    /// Volta a pedir o histórico antigo depois de uma falha.
    fn retry_older(&mut self, cx: &mut Context<Self>) {
        self.store.borrow_mut().finish_older(false);
        let first = self.history.read(cx).get(0).map(|m| m.seq);
        self.rebuild_history(first, cx);
    }

    pub fn follow_change(&mut self, seq: i64, change: Change, cx: &mut Context<Self>) {
        let Some(message) = self.store.borrow().by_seq(seq).cloned() else {
            return;
        };
        match change {
            Change::None => {}
            Change::Pushed => self
                .history
                .update(cx, |history, cx| history.push(message, cx)),
            Change::Updated => self.history.update(cx, |history, cx| {
                history.update(&seq, |old| *old = message, cx);
            }),
            Change::Rebuilt => self.rebuild_history(None, cx),
        }
    }

    pub fn receive(&mut self, message: ChatMessage, cx: &mut Context<Self>) {
        let seq = message.seq;
        if self.model.is_own(&message.user_id) {
            let sent = self
                .pending
                .iter()
                .position(|p| p.body == message.body.trim());
            if let Some(sent) = sent.and_then(|index| self.pending.remove(index)) {
                release(sent.attachment, cx);
                self.unread_after = None;
                self.history.read(cx).scroll().set_at_bottom(true);
            }
        }
        let change = self.store.borrow_mut().upsert(message);
        self.follow_change(seq, change, cx);
    }

    pub fn deleted(&mut self, id: &str, cx: &mut Context<Self>) {
        let now = jiff::Timestamp::now().as_millisecond();
        let seq = self.store.borrow_mut().delete(id, now);
        if self.reply_to.as_deref() == Some(id) {
            self.reply_to = None;
        }
        if let Some(seq) = seq {
            if self.viewer.as_ref().is_some_and(|v| v.seq == seq) {
                self.viewer = None;
            }
            self.follow_change(seq, Change::Updated, cx);
        }
    }

    pub fn scroll_anchor(&self, cx: &App) -> Option<i64> {
        let history = self.history.read(cx);
        if history.scroll().at_bottom() {
            return None;
        }
        let top = history.list_state().logical_scroll_top().item_ix;
        history.get(top).map(|m| m.seq)
    }

    /// Volta para onde a pessoa estava lendo.
    fn apply_restored_scroll(&mut self, cx: &mut Context<Self>) {
        if self.history.read(cx).is_empty() {
            return;
        }
        let Some(anchor) = self.restore_scroll.take() else {
            return;
        };
        let history = self.history.read(cx);
        if let Some(item_ix) = history.index_of(&anchor) {
            history.scroll().set_at_bottom(false);
            history.list_state().scroll_to(ListOffset {
                item_ix,
                offset_in_item: px(0.),
            });
        } else if self.store.borrow().by_seq(anchor).is_some() {
            self.history.update(cx, |history, cx| {
                history.reveal(anchor, cx);
            });
        }
    }

    /// Marca como lido o que está à vista com a janela em uso.
    fn mark_read(&mut self, window: &Window, cx: &App) {
        let Some(last) = self.store.borrow().last_seq() else {
            return;
        };
        if last > self.model.last_read_seq
            && window.is_window_active()
            && window.visibility().is_visible()
            && self.restore_scroll.is_none()
            // Cobertas pela tela de alguém, ninguém as viu.
            && self.embedded.is_none()
            // Nem durante a saída da tela de entrada.
            && self.jump.is_none()
            && self.history.read(cx).scroll().at_bottom()
        {
            self.model.last_read_seq = last;
            self.send(IpcCommand::MarkChatRead { last_seq: last });
        }
    }

    /// Vai até a mensagem citada, buscando páginas antigas se preciso.
    fn jump_to(&mut self, id: String, cx: &mut Context<Self>) {
        if self.seeking {
            return;
        }
        self.seeking = true;
        let source = self.source();
        cx.spawn(async move |this, cx| {
            let mut pages = 0;
            let found = loop {
                let (seq, more) = {
                    let store = source.store.borrow();
                    (store.by_id(&id).map(|m| m.seq), store.has_more())
                };
                if seq.is_some() || !more || pages == MAX_SEEK_PAGES {
                    break seq;
                }
                pages += 1;
                let before = source.store.borrow().iter().next().map(|m| m.seq);
                cx.update(|cx| source.fetch_older(cx)).await;
                if source.store.borrow().iter().next().map(|m| m.seq) == before {
                    break None; // a busca falhou
                }
            };
            let _ = this.update(cx, |this, cx| {
                this.seeking = false;
                match found {
                    Some(seq) => this.history.update(cx, |history, cx| {
                        history.jump_to(seq, cx);
                    }),
                    None => toast(
                        ToastType::Info,
                        "A mensagem original não foi encontrada",
                        cx,
                    ),
                }
            });
        })
        .detach();
    }

    // ----- Mídia -----

    /// Pede a imagem uma vez, quando a linha dela é desenhada.
    fn request_media(&mut self, media_id: &str) {
        if !self.media.contains_key(media_id) {
            self.media.insert(media_id.to_owned(), Media::Loading);
            self.send(IpcCommand::FetchMedia {
                media_id: media_id.to_owned(),
            });
        }
    }

    pub fn media_changed(&mut self, media_id: String, media: Media, cx: &mut Context<Self>) {
        let seqs: Vec<i64> = self
            .store
            .borrow()
            .iter()
            .filter(|m| m.media_id.as_ref() == Some(&media_id))
            .map(|m| m.seq)
            .collect();
        self.media.insert(media_id, media);
        self.history.update(cx, |history, cx| {
            for seq in seqs {
                history.update(&seq, |_| {}, cx);
            }
        });
    }

    fn open_viewer(&mut self, seq: i64, cx: &mut Context<Self>) {
        self.viewer = Some(Viewer {
            seq,
            zoom: 1.,
            focus: cx.focus_handle(),
        });
        cx.notify();
    }

    /// As imagens já baixadas, na ordem da conversa.
    fn gallery(&self) -> Vec<(Msg, PathBuf)> {
        self.store
            .borrow()
            .iter()
            .filter_map(|m| match self.media.get(m.media_id.as_ref()?)? {
                Media::Ready(path) => Some((m.clone(), path.clone())),
                _ => None,
            })
            .collect()
    }

    pub fn viewer_layer(&self, window: &mut Window, cx: &mut Context<Self>) -> Option<AnyElement> {
        let viewer = self.viewer.as_ref()?;
        let gallery = self.gallery();
        let index = gallery.iter().position(|(m, _)| m.seq == viewer.seq)?;
        // O clique que abriu a imagem devolve o foco à conversa; sem ele, Esc e
        // as setas não chegam aqui.
        if !viewer.focus.contains_focused(window, cx) {
            window.focus(&viewer.focus, cx);
        }
        let (message, path) = &gallery[index];
        let items = gallery
            .iter()
            .map(|(message, path)| ViewerItem {
                kind: ViewerKind::Image,
                name: format!("Imagem de {}", message.display_name).into(),
                thumbnail: Some(path.clone().into()),
            })
            .collect();
        let at = local_time(message.created_at);
        let sender = ViewerSender {
            name: message.display_name.clone().into(),
            avatar: None,
            subtitle: format!(
                "{} às {}",
                day_label(&at, &jiff::Zoned::now()),
                clock(message.created_at)
            )
            .into(),
        };
        let root = cx.entity();
        // O mesmo cache do histórico: teto de memória para as miniaturas.
        let cache = self.history.read(cx).image_cache().clone();
        Some(
            div()
                .absolute()
                .inset_0()
                .occlude()
                .image_cache(cache)
                .child(
                    MediaViewer::new(
                        "viewer",
                        &viewer.focus,
                        ViewerContent::Image(path.clone().into()),
                    )
                    .items(items, index)
                    .sender(sender)
                    .zoom(viewer.zoom)
                    .wheel_zoom(true)
                    .can_open_external(true)
                    .labels(viewer_labels())
                    .header_height(TITLE_BAR)
                    .drag_region(true)
                    .on_intent(move |intent, window, cx| {
                        root.update(cx, |root, cx| root.on_viewer(intent, window, cx));
                    }),
                )
                .into_any_element(),
        )
    }

    fn on_viewer(&mut self, intent: ViewerIntent, window: &mut Window, cx: &mut Context<Self>) {
        let gallery = self.gallery();
        let Some(viewer) = &mut self.viewer else {
            return;
        };
        let index = gallery.iter().position(|(m, _)| m.seq == viewer.seq);
        let target = match intent {
            ViewerIntent::Close => {
                self.viewer = None;
                self.focus_composer(window, cx);
                return cx.notify();
            }
            ViewerIntent::Zoom(zoom) => {
                viewer.zoom = zoom;
                return cx.notify();
            }
            ViewerIntent::OpenExternal => {
                let path = index.map(|index| gallery[index].1.clone());
                if path.is_none_or(|path| shell::open_external(&path).is_err()) {
                    toast(ToastType::Error, "Não foi possível abrir a imagem", cx);
                }
                return;
            }
            ViewerIntent::Previous => index.and_then(|index| index.checked_sub(1)),
            ViewerIntent::Next => index.map(|index| index + 1),
            ViewerIntent::Select(index) => Some(index),
            _ => None,
        };
        if let Some((message, _)) = target.and_then(|index| gallery.get(index)) {
            viewer.seq = message.seq;
            viewer.zoom = 1.;
            cx.notify();
        }
    }

    // ----- Compositor -----

    pub fn set_draft(&mut self, text: String, window: &mut Window, cx: &mut Context<Self>) {
        let value = if text.is_empty() {
            Vec::new()
        } else {
            vec![ComposerPart::Text(text.into())]
        };
        self.composer
            .update(cx, |composer, cx| composer.set_value(value, window, cx));
    }

    pub fn focus_composer(&self, window: &mut Window, cx: &mut Context<Self>) {
        self.composer.read(cx).focus_handle(cx).focus(window, cx);
    }

    fn start_reply(&mut self, id: String, window: &mut Window, cx: &mut Context<Self>) {
        self.reply_to = Some(id);
        self.composer
            .update(cx, |composer, cx| composer.focus(window, cx));
        cx.notify();
    }

    pub fn clear_attachment(&mut self, cx: &mut Context<Self>) {
        release(self.attachment.take(), cx);
        cx.notify();
    }

    /// Prepara a imagem fora da thread da interface.
    fn attach(
        &mut self,
        prepare: impl FnOnce() -> Result<Prepared, AttachError> + Send + 'static,
        cx: &mut Context<Self>,
    ) {
        if self.attaching {
            return;
        }
        self.attaching = true;
        cx.notify();
        let prepared = cx.background_spawn(async move { prepare() });
        cx.spawn(async move |this, cx| {
            let prepared = prepared.await;
            let _ = this.update(cx, |this, cx| {
                this.attaching = false;
                match prepared {
                    Ok(prepared) => {
                        this.clear_attachment(cx);
                        this.attachment = Some(prepared.into());
                    }
                    Err(error) => toast(ToastType::Error, capitalize(&error.to_string()), cx),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn attach_paths(&mut self, paths: &[PathBuf], cx: &mut Context<Self>) {
        let Some(path) = paths.first().cloned() else {
            return;
        };
        if paths.len() > 1 {
            toast(ToastType::Info, "Só uma imagem por mensagem", cx);
        }
        self.attach(move || clipboard::prepare_file(&path), cx);
    }

    fn pick_image(&mut self, cx: &mut Context<Self>) {
        self.choose_image(
            "Anexar",
            |this, paths, cx| this.attach_paths(&paths, cx),
            cx,
        );
    }

    /// Abre a janela de arquivos do Windows, só com imagens.
    pub fn choose_image(
        &mut self,
        prompt: &'static str,
        chosen: impl FnOnce(&mut Self, Vec<PathBuf>, &mut Context<Self>) + 'static,
        cx: &mut Context<Self>,
    ) {
        let picked = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some(prompt.into()),
            filters: vec![PathPromptFilter {
                name: "Imagens".into(),
                patterns: clipboard::EXTENSIONS
                    .iter()
                    .map(|extension| format!("*.{extension}").into())
                    .collect(),
            }],
        });
        cx.spawn(async move |this, cx| {
            if let Ok(Ok(Some(paths))) = picked.await {
                let _ = this.update(cx, |this, cx| chosen(this, paths, cx));
            }
        })
        .detach();
    }

    /// Ctrl+V. Devolve se havia uma imagem; senão, o texto segue para o campo.
    fn paste(&mut self, cx: &mut Context<Self>) -> bool {
        if let Some(pasted) = clipboard::read_image() {
            self.attach_pasted(pasted, cx);
            return true;
        }
        let paths = cx.read_from_clipboard().and_then(|item| {
            item.entries().iter().find_map(|entry| match entry {
                ClipboardEntry::ExternalPaths(paths) => Some(paths.paths().to_vec()),
                _ => None,
            })
        });
        if let Some(paths) = &paths {
            self.attach_paths(paths, cx);
        }
        paths.is_some()
    }

    fn attach_pasted(&mut self, pasted: Pasted, cx: &mut Context<Self>) {
        self.attach(move || clipboard::prepare_pasted(pasted), cx);
    }

    fn submit_message(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let body = self.composer.read(cx).text().trim().to_owned();
        if (body.is_empty() && self.attachment.is_none()) || self.attaching {
            return;
        }
        let length = body.chars().count();
        if length > MAX_MESSAGE_CHARS {
            let message = format!("A mensagem tem {length} caracteres; o limite é 4000");
            return toast(ToastType::Error, message, cx);
        }
        let attachment = self.attachment.take();
        let reply_to = self.reply_to.take();
        let (image_path, image_png) = match attachment.as_ref().map(|a| a.payload.clone()) {
            Some(Payload::Path(path)) => (Some(path.to_string_lossy().into_owned()), None),
            Some(Payload::Png(png)) => (None, Some(png)),
            None => (None, None),
        };
        self.send(IpcCommand::SendMessage {
            body: body.clone(),
            reply_to: reply_to.clone(),
            image_path,
            image_rgba_png: image_png,
        });
        self.pending.push_back(PendingSend {
            body,
            reply_to,
            attachment,
        });
        self.composer
            .update(cx, |composer, cx| composer.clear(window, cx));
        cx.notify();
    }

    /// Devolve ao compositor o que não foi enviado, sem apagar o que a pessoa
    /// já começou a escrever.
    pub fn restore_failed_send(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(failed) = self.pending.pop_front() else {
            return;
        };
        let current = self.composer.read(cx).text();
        let draft = if current.trim().is_empty() {
            failed.body
        } else if failed.body.is_empty() {
            current
        } else {
            format!("{}\n{current}", failed.body)
        };
        self.set_draft(draft, window, cx);
        if self.reply_to.is_none() {
            self.reply_to = failed.reply_to;
        }
        if self.attachment.is_none() {
            self.attachment = failed.attachment;
        } else {
            release(failed.attachment, cx);
        }
    }

    // ----- Desenho -----

    pub fn chat(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        self.apply_restored_scroll(cx);
        self.mark_read(window, cx);
        let theme = *cx.theme();
        let root = cx.entity();
        // Cobertas pelo painel, as mensagens não são desenhadas; a posição da
        // rolagem fica no histórico.
        let content = match self.screen_panel(cx) {
            Some(panel) => panel.into_any_element(),
            None => self.conversation(&root, &theme).into_any_element(),
        };

        let paste = root.clone();
        column(0.)
            .id("chat")
            .relative()
            .flex_1()
            .min_w_0()
            .h_full()
            .on_drop(cx.listener(|this, paths: &ExternalPaths, _, cx| {
                this.attach_paths(paths.paths(), cx);
            }))
            .capture_action(move |_: &Paste, _, cx| {
                if paste.update(cx, |root, cx| root.paste(cx)) {
                    cx.stop_propagation();
                } else {
                    cx.propagate();
                }
            })
            .child(wallpaper(&theme))
            .child(
                div()
                    .relative()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_h_0()
                    // O indicador de carregamento fica direto sobre a arte.
                    .text_color(wallpaper::on_art())
                    .child(content),
            )
            .child(
                div()
                    .relative()
                    .flex_shrink_0()
                    .pt(px(12.))
                    .border_t_1()
                    .border_color(theme.border)
                    .bg(panel(&theme))
                    .child(self.composer_bar(&root, cx)),
            )
    }

    fn conversation(&self, root: &Entity<Self>, theme: &Theme) -> impl IntoElement + use<> {
        let rows = root.clone();
        History::conversation(
            &self.history,
            "conversation",
            "Conversa do squad",
            JUMP_LABEL,
            move |message, window, cx| message_row(&rows, message, window, cx),
        )
        .surface(wallpaper::edge(theme))
        .sticky_date(|message| {
            day_label(&local_time(message.created_at), &jiff::Zoned::now()).into()
        })
        .empty(empty_hint())
    }

    fn composer_bar(
        &self,
        root: &Entity<Self>,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let theme = *cx.theme();
        let reply = self.reply_to.as_ref().map(|id| {
            let store = self.store.borrow();
            let (author, text) = quote(store.by_id(id));
            row(8.)
                .child(
                    div().flex_1().min_w_0().child(
                        ChatReplyReference::new(
                            "composer-reply",
                            format!("Respondendo a {author}"),
                            text,
                        )
                        .disabled(true),
                    ),
                )
                .child(
                    Button::new("cancel-reply")
                        .variant(ButtonVariant::Ghost)
                        .size(ButtonSize::IconSm)
                        .icon(IconName::X)
                        .accessibility_label("Cancelar resposta")
                        .on_click(on_click(root, |root, _, cx| {
                            root.reply_to = None;
                            cx.notify();
                        })),
                )
        });
        let attachment = self.attachment.as_ref().map(|attachment| {
            row(12.)
                .p(px(8.))
                .rounded(px(10.))
                .border_1()
                .border_color(theme.border)
                .child(
                    img(attachment.thumbnail.clone())
                        .size(px(56.))
                        .rounded(px(6.))
                        .object_fit(ObjectFit::Cover),
                )
                .child(
                    column(2.)
                        .flex_1()
                        .min_w_0()
                        .child(heading(attachment.name.clone()).truncate())
                        .child(caption(
                            format!("{} × {}", attachment.width, attachment.height),
                            cx,
                        )),
                )
                .child(
                    Button::new("remove-attachment")
                        .variant(ButtonVariant::Ghost)
                        .size(ButtonSize::IconSm)
                        .icon(IconName::X)
                        .accessibility_label("Remover imagem")
                        .on_click(on_click(root, |root, _, cx| root.clear_attachment(cx))),
                )
        });
        let notice = if self.attaching {
            Some("Preparando a imagem…")
        } else if self.pending.is_empty() {
            None
        } else {
            Some("Enviando…")
        };
        let (pick, submit) = (root.clone(), root.clone());
        let phrase = self.suggestion.phrase();
        let attach = Button::new("composer-attach")
            .variant(ButtonVariant::Ghost)
            .size(ButtonSize::Icon)
            .icon(IconName::Paperclip)
            .accessibility_label("Anexar imagem")
            .on_click(move |_, _, cx| pick.update(cx, |root, cx| root.pick_image(cx)));
        let send = Button::new("composer-send")
            .size(ButtonSize::Icon)
            .radius(f32::INFINITY)
            .accessibility_label("Enviar")
            .icon_sized(IconName::ArrowUp, 18.);
        let tab_hint = self.composer.read(cx).is_empty().then(|| {
            div().mr(px(4.)).child(
                Tooltip::new("composer-tab-tip", Kbd::new("Tab"))
                    .content("Aperte Tab para preencher"),
            )
        });
        // O `ChatComposer` do coss-gpui não tem lugar para o aviso do Tab ao
        // lado do Enviar: estas são as mesmas peças e medidas dele.
        let composer = Composer::new(&self.composer)
            .layout(ComposerLayout::Adaptive)
            .submit_on_enter(SubmitOnEnter::Desktop)
            .min_rows(1)
            .max_rows(MAX_ROWS)
            .allow_empty(self.attachment.is_some())
            .on_submit(move |_, window, cx| {
                submit.update(cx, |root, cx| root.submit_message(window, cx));
            })
            .input(
                ComposerInput::new()
                    .accessibility_label("Mensagem")
                    .placeholder(phrase),
            )
            .actions(
                ComposerActions::new()
                    .group(
                        ComposerActionGroup::new()
                            .align(ActionAlign::Start)
                            .margin(0.)
                            .child(
                                Tooltip::new("composer-attach-tip", attach)
                                    .content("Anexar imagem"),
                            ),
                    )
                    .group(
                        ComposerActionGroup::new()
                            .align(ActionAlign::End)
                            .children(tab_hint)
                            .child(
                                Tooltip::new(
                                    "composer-send-tip",
                                    ComposerSubmit::new(&self.composer, send)
                                        .parent_surface(theme.background),
                                )
                                .side(Side::Bottom)
                                .content("Enviar"),
                            ),
                    ),
            );
        fill_on_tab(column(10.), &self.composer, phrase)
            .px(px(16.))
            .pb(px(16.))
            .when(reply.is_some() || attachment.is_some(), |this| {
                this.child(column(8.).children(reply).children(attachment))
            })
            .child(composer)
            .children(notice.map(|notice| caption(notice, cx).px(px(4.))))
    }
}

impl From<Prepared> for Attachment {
    fn from(prepared: Prepared) -> Self {
        let mut pixels = prepared.thumbnail;
        // O GPUI espera BGRA.
        for pixel in pixels.pixels_mut() {
            pixel.0.swap(0, 2);
        }
        Self {
            payload: prepared.payload,
            name: prepared.name.into(),
            width: prepared.width,
            height: prepared.height,
            thumbnail: Arc::new(RenderImage::new([image::Frame::new(pixels)])),
        }
    }
}

/// Tira a miniatura da memória da placa de vídeo.
fn release(attachment: Option<Attachment>, cx: &mut App) {
    if let Some(attachment) = attachment {
        cx.drop_image(attachment.thumbnail, None);
    }
}

fn quote(message: Option<&Msg>) -> (SharedString, SharedString) {
    match message {
        Some(message) => (message.display_name.clone().into(), preview(message).into()),
        None => ("mensagem anterior".into(), "Mensagem mais antiga".into()),
    }
}

fn viewer_labels() -> ViewerLabels {
    ViewerLabels {
        close: "Fechar".into(),
        previous: "Imagem anterior".into(),
        next: "Próxima imagem".into(),
        zoom_in: "Ampliar".into(),
        zoom_out: "Reduzir".into(),
        zoom_reset: "Ajustar à tela".into(),
        open_external: "Abrir no programa padrão".into(),
        retry: "Tentar de novo".into(),
        position: "{index} de {count}".into(),
        ..ViewerLabels::default()
    }
}

/// O aviso de conversa vazia: pequeno, para não tampar a arte.
fn empty_hint() -> impl IntoElement {
    column(2.)
        .id("chat-empty")
        .role(Role::Status)
        .items_center()
        .px(px(20.))
        .py(px(10.))
        .rounded(px(20.))
        .bg(wallpaper::hint())
        .child(
            div()
                .text_size(px(14.))
                .line_height(px(20.))
                .font_weight(FontWeight::MEDIUM)
                .text_color(wallpaper::on_art())
                .child("Boas-vindas ao squad"),
        )
        .child(
            div()
                .text_size(px(12.))
                .line_height(px(16.))
                .text_color(wallpaper::on_art_muted())
                .child("Mande a primeira mensagem para começar."),
        )
}

/// Uma mensagem, com a data e a marca de não lidas acima quando couber.
fn message_row(
    root: &Entity<Root>,
    item: ChatRow<Msg>,
    window: &mut Window,
    cx: &mut App,
) -> AnyElement {
    let message = &item.message;
    let hover = HoverGroup::new(("message-hover", message.seq as u64), window, cx);
    let show_actions = hover.active(window, cx);
    if let Some(media_id) = &message.media_id {
        root.update(cx, |root, _| root.request_media(media_id));
    }
    let state = root.read(cx);
    let own = state.model.is_own(&message.user_id);
    let previous = item.previous.as_ref();
    let new_day = previous.is_none_or(|previous| !same_day(previous, message));
    let unread = state
        .unread_after
        .is_some_and(|after| message.seq > after && previous.is_none_or(|p| p.seq <= after));
    let joined = !unread && previous.is_some_and(|previous| grouped(previous, message));
    let group_end = item
        .next
        .as_ref()
        .is_none_or(|next| !grouped(message, next));
    let load_more = item.first_in_conversation && state.store.borrow().has_more();
    let day = new_day.then(|| day_label(&local_time(message.created_at), &jiff::Zoned::now()));

    let theme = *cx.theme();
    let actions = message.deleted_at.is_none().then(|| {
        div()
            .rounded_full()
            .track_focus(&hover.focus_handle())
            // A barra da biblioteca é transparente: sem fundo, os ícones se
            // perdem na arte.
            .when(show_actions, |this| this.bg(panel(&theme)))
            .child(message_actions(root, message, own, &hover, cx))
            .into_any_element()
    });
    let view = message_view(root, message, own, joined, item.highlighted, actions, cx)
        .grouped(joined)
        .when(group_end, |this| {
            this.footer([chip(&theme)
                .child(SharedString::from(clock(message.created_at)))
                .into_any_element()])
        });
    column(0.)
        .pt(px(if joined { 4. } else { 16. }))
        .text_color(theme.foreground)
        .when(load_more, |this| {
            this.child(
                div().flex().justify_center().pb(px(8.)).child(
                    div().rounded(px(8.)).bg(panel(&theme)).child(
                        Button::new("load-older")
                            .variant(ButtonVariant::Outline)
                            .size(ButtonSize::Sm)
                            .label("Carregar mensagens antigas")
                            .on_click(on_click(root, |root, _, cx| root.retry_older(cx))),
                    ),
                ),
            )
        })
        .when_some(day, |this, day| {
            this.child(
                div()
                    .flex()
                    .justify_center()
                    .pb(px(12.))
                    .child(ChatDatePill::new(day)),
            )
        })
        .when(unread, |this| {
            this.child(
                ChatUnreadDivider::new("Novas mensagens")
                    .px(px(12.))
                    .py(px(4.))
                    .rounded_full()
                    .bg(panel(&theme)),
            )
        })
        .child(
            div()
                .id(("message-row", message.seq as u64))
                .on_hover(hover.on_hover())
                .child(view),
        )
        .into_any_element()
}

fn message_view(
    root: &Entity<Root>,
    message: &Msg,
    own: bool,
    joined: bool,
    highlighted: bool,
    actions: Option<AnyElement>,
    cx: &App,
) -> MessageView {
    let state = root.read(cx);
    let theme = cx.theme();
    let seq = message.seq;
    let side = if own {
        ChatSide::Outgoing
    } else {
        ChatSide::Incoming
    };
    let id = |part: &str| ElementId::Name(format!("{part}-{seq}").into());
    let view = MessageView::new(id("message"), side)
        .label(format!(
            "{}, às {}",
            message.display_name,
            clock(message.created_at)
        ))
        .author(
            div()
                .flex()
                .child(chip(theme).child(SharedString::from(message.display_name.clone()))),
        )
        .avatar(
            // A coluna do avatar tem 28 px.
            Avatar::new()
                .size(28.)
                .fallback(Avatar::initials(&message.display_name))
                .fallback_background(wallpaper::bubble(theme, true))
                .when_some(state.photo_of(&message.user_id), |this, photo| {
                    this.image(photo)
                }),
        )
        // O balão da biblioteca é translúcido demais para ficar sobre a arte:
        // `bare` mantém a linha e as ações, e o balão é o daqui.
        .bare(true)
        .highlighted(highlighted);
    let bubble = ChatBubble::new()
        .align(side.align())
        .grouped(joined)
        .bg(wallpaper::bubble(theme, own));
    if message.deleted_at.is_some() {
        return view.child(
            bubble.child(
                div()
                    .italic()
                    .opacity(wallpaper::DELETED_OPACITY)
                    .child(SharedString::from(preview(message))),
            ),
        );
    }

    let quoted = message.reply_to.clone().map(|reply_to| {
        let store = state.store.borrow();
        let (author, text) = quote(store.by_id(&reply_to));
        let root = root.clone();
        ChatReplyReference::new(id("quote"), author, text).on_click(move |_, cx| {
            root.update(cx, |root, cx| root.jump_to(reply_to.clone(), cx));
        })
    });
    let image = message
        .media_id
        .as_ref()
        .map(|media_id| chat_image(root, message, media_id, state.media.get(media_id)));
    let text = (!message.body.is_empty()).then(|| {
        ChatMessageText::new(message.body.clone())
            .id(id("text"))
            .selectable(true)
            .on_link_click(|url, _, cx| cx.open_url(url))
    });

    let bubble = match image {
        // Com imagem, ela quase encosta na borda e só os textos têm recuo.
        Some(image) => {
            let inset = |text: AnyElement| {
                // A largura é a da imagem: o texto quebra em vez de alargá-la.
                div()
                    .w(px(0.))
                    .min_w_full()
                    .px(px(10.))
                    .py(px(6.))
                    .child(text)
            };
            bubble
                .p(px(ATTACHMENT_INSET))
                .gap(px(ATTACHMENT_INSET))
                .children(quoted.map(|quoted| inset(quoted.into_any_element())))
                .child(image)
                .children(text.map(|text| inset(text.into_any_element())))
        }
        None => bubble.children(quoted).children(text),
    };
    view.child(
        div()
            .relative()
            .min_w_0()
            .child(bubble)
            .children(actions.map(|actions| {
                // Ao lado do balão, no meio da altura dele.
                div()
                    .absolute()
                    .top_0()
                    .bottom_0()
                    .flex()
                    .items_center()
                    .map(|this| {
                        if own {
                            this.right(relative(1.)).pr(px(8.))
                        } else {
                            this.left(relative(1.)).pl(px(8.))
                        }
                    })
                    .child(actions)
            })),
    )
}

/// Responder, copiar e apagar.
fn message_actions(
    root: &Entity<Root>,
    message: &Msg,
    own: bool,
    hover: &HoverGroup,
    cx: &App,
) -> ChatMessageActionToolbar {
    let (reply_root, reply_id) = (root.clone(), message.id.clone());
    let menu_root = root.clone();
    let (body, message_id) = (message.body.clone(), message.id.clone());
    let can_delete = root.read(cx).model.can_delete(message);
    let id = ElementId::Name(format!("actions-{}", message.seq).into());
    ChatMessageActionToolbar::new(id, "Ações da mensagem")
        .side(if own {
            ChatSide::Outgoing
        } else {
            ChatSide::Incoming
        })
        .group(hover)
        .reply(
            format!("Responder a {}", message.display_name),
            "Responder",
            move |window, cx| {
                reply_root.update(cx, |root, cx| {
                    root.start_reply(reply_id.clone(), window, cx);
                });
            },
        )
        .when(can_delete || !body.is_empty(), |this| {
            this.menu("Mais ações", "Mais", move |menu| {
                menu.when(!body.is_empty(), |menu| {
                    menu.item(MenuItem::new("Copiar texto").icon(IconName::Copy).on_click(
                        move |_, cx| {
                            cx.write_to_clipboard(ClipboardItem::new_string(body.clone()));
                        },
                    ))
                })
                .when(can_delete, |menu| {
                    menu.item(
                        MenuItem::new("Apagar")
                            .icon(IconName::Trash)
                            .destructive()
                            .on_click(move |window, cx| {
                                menu_root.update(cx, |root, cx| {
                                    root.ask_delete(message_id.clone(), window, cx);
                                });
                            }),
                    )
                })
            })
        })
}

impl Root {
    fn ask_delete(&mut self, id: String, window: &mut Window, cx: &mut Context<Self>) {
        self.ask(
            "Apagar a mensagem?",
            "Ela some para todo mundo, e não dá para desfazer.",
            "Apagar",
            move |root, _| root.send(IpcCommand::DeleteMessage { id: id.clone() }),
            window,
            cx,
        );
    }
}

/// A imagem já com o tamanho final, antes mesmo de baixar.
fn chat_image(
    root: &Entity<Root>,
    message: &ChatMessage,
    media_id: &str,
    media: Option<&Media>,
) -> ChatImage {
    let (path, download) = match media {
        Some(Media::Ready(path)) => (path.clone(), MediaDownload::Ready),
        Some(Media::Failed) => (
            PathBuf::new(),
            MediaDownload::Pending {
                size: "Tentar de novo".into(),
            },
        ),
        Some(Media::Loading) | None => (PathBuf::new(), MediaDownload::Downloading),
    };
    let seq = message.seq;
    let media_id = media_id.to_owned();
    ChatImage::new(
        ("image", seq as u64),
        path,
        message.media_width.unwrap_or(4).max(1),
        message.media_height.unwrap_or(3).max(1),
    )
    .label(format!("Imagem de {}", message.display_name))
    .download(download)
    .on_download(on_click(root, move |root, _, cx| {
        root.media.remove(&media_id);
        root.request_media(&media_id);
        root.media_changed(media_id.clone(), Media::Loading, cx);
    }))
    .on_click(on_click(root, move |root, _, cx| {
        root.open_viewer(seq, cx);
    }))
}
