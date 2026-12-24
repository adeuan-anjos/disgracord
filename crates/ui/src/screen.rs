//! Compartilhamento de tela: escolha da fonte, aviso de transmissão e o botão
//! de assistir. A imagem dos outros aparece em janelas do próprio daemon.

use std::sync::Arc;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use coss_gpui::kit::prelude::FluentBuilder as _;
use coss_gpui::kit::{
    AnyElement, App, AppContext as _, Context, Div, ElementId, Entity, IntoElement, ObjectFit,
    ParentElement as _, RenderImage, SharedString, Styled as _, StyledImage as _, Window, div, img,
    px,
};
use coss_gpui::theme::with_alpha;
use coss_gpui::{
    ActiveTheme as _, Button, ButtonSize, ButtonVariant, Dialog, DialogClose, DialogDescription,
    DialogFooter, DialogHandle, DialogHeader, DialogPanel, DialogPopup, DialogTitle, IconName,
    Spinner, Tabs, TabsList, TabsPanel, TabsTab,
};
use disgracord_protocol::ParticipantState;
use disgracord_protocol::ipc::{IpcCommand, ScreenShareStatus, ScreenSource, ScreenSourceKind};
use image::{ImageFormat, ImageReader, Limits};

use crate::app::Root;
use crate::icons::{Glyph, glyph};
use crate::model::capitalize;
use crate::widgets::{caption, column, error_line, heading, on_click, row};

const MONITORS: &str = "monitors";
const WINDOWS: &str = "windows";
const DIALOG_WIDTH: f32 = 640.;
const COLUMNS: usize = 3;
const CARD_GAP: f32 = 8.;
const CARD_PADDING: f32 = 6.;
/// Três por linha, já descontadas as margens do painel (24 px de cada lado).
const CARD_WIDTH: f32 = (DIALOG_WIDTH - 2. - 48. - 2. * CARD_GAP) / COLUMNS as f32;
const PREVIEW_WIDTH: f32 = CARD_WIDTH - 2. * CARD_PADDING;
const PREVIEW_HEIGHT: f32 = PREVIEW_WIDTH * 9. / 16.;
/// O daemon envia até 320x180.
const MAX_THUMBNAIL_SIDE: u32 = 1024;

struct Choice {
    source: ScreenSource,
    image: Option<Arc<RenderImage>>,
}

pub struct ScreenPicker {
    dialog: DialogHandle,
    tab: SharedString,
    choices: Vec<Choice>,
    selected: Option<String>,
    loading: bool,
    error: Option<SharedString>,
}

impl ScreenPicker {
    pub fn new(cx: &mut Context<Root>) -> Self {
        Self {
            dialog: DialogHandle::create(cx),
            tab: MONITORS.into(),
            choices: Vec::new(),
            selected: None,
            loading: false,
            error: None,
        }
    }

    /// Solta também as miniaturas na memória da placa de vídeo.
    fn set_choices(&mut self, choices: Vec<Choice>, cx: &mut App) {
        for old in std::mem::replace(&mut self.choices, choices) {
            if let Some(image) = old.image {
                cx.drop_image(image, None);
            }
        }
    }
}

impl Root {
    pub fn open_screen_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.load_screen_sources(cx);
        let dialog = self.screen_picker.dialog.clone();
        window.defer(cx, move |window, cx| dialog.open(window, cx));
    }

    fn load_screen_sources(&mut self, cx: &mut Context<Self>) {
        self.screen_picker.loading = true;
        self.screen_picker.error = None;
        self.send(IpcCommand::ListScreenSources);
        cx.notify();
    }

    pub fn screen_sources_loaded(&mut self, sources: Vec<ScreenSource>, cx: &mut Context<Self>) {
        // Outra janela pediu, ou o diálogo já fechou.
        if !self.screen_picker.loading {
            return;
        }
        let decoded = cx.background_spawn(async move {
            sources
                .into_iter()
                .map(|mut source| Choice {
                    image: source.thumbnail.take().and_then(|text| decode(&text)),
                    source,
                })
                .collect::<Vec<_>>()
        });
        cx.spawn(async move |this, cx| {
            let choices = decoded.await;
            let _ = this.update(cx, |this, cx| {
                let picker = &mut this.screen_picker;
                if !std::mem::take(&mut picker.loading) {
                    return;
                }
                let gone = |id: &String| choices.iter().all(|c| c.source.id != *id);
                if picker.selected.as_ref().is_some_and(gone) {
                    picker.selected = None;
                }
                picker.set_choices(choices, cx);
                cx.notify();
            });
        })
        .detach();
    }

    pub fn screen_sources_failed(&mut self, message: String) {
        self.screen_picker.loading = false;
        self.screen_picker.error = Some(message.into());
    }

    fn screen_picker_closed(&mut self, cx: &mut Context<Self>) {
        self.screen_picker.loading = false;
        self.screen_picker.selected = None;
        self.screen_picker.error = None;
        // Os títulos das janelas não têm por que continuar na memória.
        self.screen_picker.set_choices(Vec::new(), cx);
    }

    fn share_selected(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(source_id) = self.screen_picker.selected.clone() {
            self.send(IpcCommand::StartScreenShare { source_id });
            self.screen_picker.dialog.clone().close(window, cx);
        }
    }

    pub fn screen_dialog(&self, cx: &Context<Self>) -> Dialog {
        let root = cx.entity();
        let closed = root.downgrade();
        Dialog::new(&self.screen_picker.dialog)
            .on_open_change_complete(move |open, _, cx| {
                if !open {
                    let _ = closed.update(cx, |root, cx| root.screen_picker_closed(cx));
                }
            })
            .popup(move |dialog, _, cx| {
                let picker = &root.read(cx).screen_picker;
                let tab = picker.tab.clone();
                let error = picker.error.clone().map(|error| error_line(error, cx));
                let change = root.clone();
                DialogPopup::new()
                    .max_w(px(DIALOG_WIDTH))
                    .header(
                        DialogHeader::new()
                            .child(DialogTitle::new("Compartilhar tela"))
                            .child(DialogDescription::new(
                                "Quem está na chamada poderá assistir. O som do computador não é \
                                 transmitido.",
                            )),
                    )
                    .panel(
                        DialogPanel::new("screen-panel").child(
                            Tabs::new("screen-tabs")
                                .value(tab.clone())
                                .on_value_change(move |value, _, cx| {
                                    change.update(cx, |root, cx| {
                                        root.screen_picker.tab = value;
                                        // O escolhido ficaria fora da vista.
                                        root.screen_picker.selected = None;
                                        cx.notify();
                                    });
                                })
                                .list(
                                    TabsList::new()
                                        .tab(TabsTab::new(MONITORS).label("Telas"))
                                        .tab(TabsTab::new(WINDOWS).label("Janelas")),
                                )
                                .panel(
                                    TabsPanel::new(tab).child(
                                        column(12.)
                                            .pt(px(16.))
                                            .min_h(px(320.))
                                            .children(error)
                                            .child(choices(&root, cx)),
                                    ),
                                ),
                        ),
                    )
                    .footer(
                        DialogFooter::new()
                            .child(
                                Button::new("screen-reload")
                                    .variant(ButtonVariant::Ghost)
                                    .icon(IconName::RefreshCw)
                                    .label("Atualizar")
                                    .disabled(picker.loading)
                                    .on_click(on_click(&root, |root, _, cx| {
                                        root.load_screen_sources(cx);
                                    })),
                            )
                            .child(DialogClose::new(
                                dialog,
                                Button::new("screen-cancel")
                                    .variant(ButtonVariant::Ghost)
                                    .label("Cancelar"),
                            ))
                            .child(
                                Button::new("screen-share")
                                    .label("Compartilhar")
                                    .disabled(picker.selected.is_none())
                                    .on_click(on_click(&root, |root, window, cx| {
                                        root.share_selected(window, cx);
                                    })),
                            ),
                    )
            })
    }

    /// Faixa acima dos controles de voz enquanto há algo a dizer.
    pub fn share_notice(&self, cx: &mut Context<Self>) -> Option<impl IntoElement + use<>> {
        let (text, action) = match &self.model.screen.share {
            ScreenShareStatus::Stopped => return None,
            ScreenShareStatus::Starting { problem: None } => {
                ("Iniciando o compartilhamento…".to_owned(), "Parar")
            }
            ScreenShareStatus::Starting {
                problem: Some(problem),
            } => (capitalize(problem), "Parar"),
            ScreenShareStatus::Live { fps, kbps } => (live_label(*fps, *kbps), "Parar"),
            ScreenShareStatus::Failed { message } => (capitalize(message), "Fechar"),
        };
        Some(
            row(8.)
                .flex_shrink_0()
                .pl(px(20.))
                .pr(px(12.))
                .pt(px(8.))
                .child(caption(text, cx).flex_1().min_w_0())
                .child(
                    Button::new("share-stop")
                        .size(ButtonSize::Xs)
                        .variant(ButtonVariant::Ghost)
                        .label(action)
                        .accessibility_label(if action == "Parar" {
                            "Parar de compartilhar a tela"
                        } else {
                            "Fechar o aviso"
                        })
                        .on_click(
                            cx.listener(|this, _, _, _| this.send(IpcCommand::StopScreenShare)),
                        ),
                ),
        )
    }

    /// Só para quem está na chamada. Na própria linha, abre a prévia.
    pub fn watch_button(
        &self,
        person: &ParticipantState,
        root: &Entity<Self>,
        width: f32,
    ) -> Option<Button> {
        if !self.model.can_watch(person) {
            return None;
        }
        let watching = self.model.is_watching(&person.user_id);
        let user_id = person.user_id.clone();
        let label = if watching { "Fechar" } else { "Assistir" };
        let name = &person.display_name;
        let description = match (self.model.is_own(&person.user_id), watching) {
            (true, true) => "Fechar a prévia da sua tela".to_owned(),
            (true, false) => "Ver a prévia da sua tela".to_owned(),
            (false, true) => format!("Fechar a tela de {name}"),
            (false, false) => format!("Assistir à tela de {name}"),
        };
        Some(
            Button::new(ElementId::Name(format!("watch-{user_id}").into()))
                .size(ButtonSize::Xs)
                .variant(ButtonVariant::Outline)
                .min_w(width)
                .label(label)
                .accessibility_label(description)
                .on_click(on_click(root, move |root, _, _| {
                    let user_id = user_id.clone();
                    root.send(if watching {
                        IpcCommand::StopWatching { user_id }
                    } else {
                        IpcCommand::WatchScreen { user_id }
                    });
                })),
        )
    }
}

fn live_label(fps: u32, kbps: u32) -> String {
    if fps == 0 {
        return "Compartilhando a tela".into();
    }
    let mbps = format!("{:.1}", kbps as f32 / 1_000.).replace('.', ",");
    format!("Compartilhando a tela\n{fps} fps · {mbps} Mbps")
}

fn choices(root: &Entity<Root>, cx: &App) -> AnyElement {
    let picker = &root.read(cx).screen_picker;
    let kind = if picker.tab == WINDOWS {
        ScreenSourceKind::Window
    } else {
        ScreenSourceKind::Monitor
    };
    let shown: Vec<_> = picker
        .choices
        .iter()
        .filter(|c| c.source.kind == kind)
        .collect();
    if shown.is_empty() {
        let empty = column(0.).items_center().pt(px(120.));
        return if picker.loading {
            empty.child(Spinner::new()).into_any_element()
        } else {
            let text = if kind == ScreenSourceKind::Window {
                "Nenhuma janela aberta."
            } else {
                "Nenhuma tela encontrada."
            };
            empty.child(caption(text, cx)).into_any_element()
        };
    }
    column(CARD_GAP)
        .children(shown.chunks(COLUMNS).map(|line| {
            row(CARD_GAP)
                .items_start()
                .children(line.iter().map(|choice| card(root, choice, cx)))
        }))
        .into_any_element()
}

fn card(root: &Entity<Root>, choice: &Choice, cx: &App) -> impl IntoElement + use<> {
    let theme = cx.theme();
    let source = &choice.source;
    let selected = root.read(cx).screen_picker.selected.as_ref() == Some(&source.id);
    let detail = match source.kind {
        ScreenSourceKind::Monitor if source.primary => {
            format!("{} × {} · Principal", source.width, source.height)
        }
        ScreenSourceKind::Monitor => format!("{} × {}", source.width, source.height),
        ScreenSourceKind::Window if source.minimized => format!("{} · Minimizada", source.app),
        ScreenSourceKind::Window => source.app.clone(),
    };
    let id = source.id.clone();
    let content = column(6.)
        .w(px(CARD_WIDTH))
        .p(px(CARD_PADDING))
        .rounded(px(10.))
        .border_1()
        .border_color(if selected {
            theme.foreground
        } else {
            theme.border
        })
        .child(preview(choice, cx))
        .child(
            column(0.)
                .w(px(PREVIEW_WIDTH))
                .child(heading(source.title.clone()).truncate())
                .child(caption(detail, cx).truncate()),
        );
    Button::new(ElementId::Name(format!("source-{id}").into()))
        .variant(ButtonVariant::Ghost)
        .h_auto()
        .padding_x(0.)
        .padding_y(0.)
        .radius(10.)
        .pressed(selected)
        .accessibility_label(source.title.clone())
        // Por cima da borda transparente do botão.
        .child(content.m(px(-1.)))
        .on_click(on_click(root, move |root, _, cx| {
            root.screen_picker.selected = Some(id.clone());
            cx.notify();
        }))
}

fn preview(choice: &Choice, cx: &App) -> Div {
    let dim = cx.theme().muted_foreground;
    div()
        .flex()
        .items_center()
        .justify_center()
        .w(px(PREVIEW_WIDTH))
        .h(px(PREVIEW_HEIGHT))
        .rounded(px(6.))
        .overflow_hidden()
        .bg(with_alpha(cx.theme().foreground, 0.05))
        .map(|this| match &choice.image {
            Some(image) => this.child(
                img(image.clone())
                    .size_full()
                    .rounded(px(6.))
                    .object_fit(ObjectFit::Contain),
            ),
            None => this.child(glyph(Glyph::Screen, 24., dim)),
        })
}

fn decode(text: &str) -> Option<Arc<RenderImage>> {
    let bytes = STANDARD.decode(text).ok()?;
    let mut reader = ImageReader::with_format(std::io::Cursor::new(bytes), ImageFormat::Jpeg);
    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_THUMBNAIL_SIDE);
    limits.max_image_height = Some(MAX_THUMBNAIL_SIDE);
    reader.limits(limits);
    let mut pixels = reader.decode().ok()?.into_rgba8();
    // O GPUI espera BGRA.
    for pixel in pixels.pixels_mut() {
        pixel.0.swap(0, 2);
    }
    Some(Arc::new(RenderImage::new([image::Frame::new(pixels)])))
}
