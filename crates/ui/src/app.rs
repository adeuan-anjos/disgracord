//! A raiz da janela: dona de todo o estado, liga o daemon às telas.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::rc::Rc;
use std::time::{Duration, Instant};

use coss_gpui::kit::prelude::FluentBuilder as _;
use coss_gpui::kit::{
    AnyElement, App, AppContext as _, Context, Entity, InteractiveElement as _, IntoElement,
    ParentElement as _, Render, SharedString, Styled as _, Subscription, Window, WindowControlArea,
    div, px,
};
use coss_gpui::window_controls::{TOTAL_WIDTH, window_controls};
use coss_gpui::{
    ActiveTheme as _, AlertDialog, AlertDialogClose, AlertDialogDescription, AlertDialogFooter,
    AlertDialogHeader, AlertDialogPopup, AlertDialogTitle, Button, ButtonSize, ButtonVariant,
    ComposerState, DialogHandle, Empty, EmptyContent, EmptyHeader, EmptyMedia, Icon, IconName,
    Separator, Spinner, Theme, ToastType, ToastViewport,
};
use disgracord_protocol::ipc::{
    ConnectionState, DaemonSnapshot, IpcCommand, IpcEvent, ToastLevel, UiState,
};

use crate::TITLE;
use crate::admin::Admin;
use crate::chat::{Attachment, History, PendingSend, Viewer};
use crate::ipc::{Daemon, Link};
use crate::lifecycle::{Grace, fullscreen_app_running};
use crate::model::{Media, MediaMap, Model, capitalize};
use crate::onboarding::Onboarding;
use crate::settings::SettingsView;
use crate::store::{Change, Source, Store};
use crate::widgets::{column, icon_button, row, toast};

pub const TITLE_BAR: f32 = 40.;
/// Altura do compositor de uma linha.
const TOAST_BOTTOM: f32 = 64.;
const FULLSCREEN_POLL: Duration = Duration::from_secs(3);

/// Conexão com o daemon.
pub enum LinkState {
    Starting,
    Online,
    Updating,
    Offline(String),
}

type ConfirmAction = Rc<dyn Fn(&mut Root, &mut Context<Root>)>;

/// O que a caixa de confirmação está perguntando.
#[derive(Clone)]
struct Confirm {
    title: SharedString,
    description: SharedString,
    label: &'static str,
    action: ConfirmAction,
}

pub struct Root {
    pub daemon: Daemon,
    pub model: Model,
    link: LinkState,
    daemon_version: Option<String>,

    pub store: Rc<RefCell<Store>>,
    pub history: Entity<History>,
    /// Aonde rolar assim que o histórico tiver mensagens.
    pub restore_scroll: Option<i64>,
    /// A linha "novas mensagens" fica depois desta.
    pub unread_after: Option<i64>,
    /// Citação procurada nas páginas antigas.
    pub seeking: bool,
    pub media: MediaMap,
    pub composer: Entity<ComposerState>,
    /// `id` da mensagem respondida.
    pub reply_to: Option<String>,
    pub attachment: Option<Attachment>,
    pub attaching: bool,
    pub pending: VecDeque<PendingSend>,
    pub viewer: Option<Viewer>,

    pub onboarding: Onboarding,
    pub settings: SettingsView,
    pub admin: Admin,
    /// Problema a mostrar dentro do diálogo aberto, que cobre os toasts.
    pub dialog_error: Option<SharedString>,
    confirm: Option<Confirm>,
    confirm_dialog: DialogHandle,

    grace: Grace,
    _subscriptions: Vec<Subscription>,
}

impl Root {
    pub fn new(
        daemon: Daemon,
        links: async_channel::Receiver<Link>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let store = Rc::new(RefCell::new(Store::default()));
        let source = Source {
            store: Rc::clone(&store),
            daemon: daemon.clone(),
        };
        let history = cx.new(|cx| History::new(source, cx));
        let onboarding = Onboarding::new(window, cx);
        let mut subscriptions = vec![
            cx.observe_window_visibility(window, |this, visibility, window, cx| {
                if visibility.is_visible() {
                    this.grace.cancel();
                    cx.notify();
                } else {
                    this.minimized(window, cx);
                }
            }),
            // A leitura do chat depende de a janela estar em uso.
            cx.observe_window_activation(window, |_, _, cx| cx.notify()),
            cx.observe_window_appearance(window, |_, window, cx| {
                Theme::apply(window.appearance(), cx);
                window.refresh();
            }),
            cx.observe(&history, |_, _, cx| cx.notify()),
        ];
        subscriptions.extend(onboarding.subscriptions(cx));

        let this = cx.weak_entity();
        window.on_window_should_close(cx, move |_, cx| {
            let _ = this.update(cx, |this, cx| this.save_ui_state(cx));
            true
        });

        cx.spawn_in(window, async move |this, cx| {
            while let Ok(link) = links.recv().await {
                let applied = this.update_in(cx, |this, window, cx| this.on_link(link, window, cx));
                if applied.is_err() {
                    break;
                }
            }
        })
        .detach();
        cx.spawn_in(window, async move |this, cx| {
            loop {
                cx.background_executor().timer(FULLSCREEN_POLL).await;
                let checked = this.update_in(cx, |this, window, cx| {
                    this.close_for_fullscreen(window, cx);
                });
                if checked.is_err() {
                    break;
                }
            }
        })
        .detach();

        Self {
            daemon,
            model: Model::default(),
            link: LinkState::Starting,
            daemon_version: None,
            store,
            history,
            restore_scroll: None,
            unread_after: None,
            seeking: false,
            media: MediaMap::new(),
            composer: cx.new(|cx| ComposerState::new(window, cx)),
            reply_to: None,
            attachment: None,
            attaching: false,
            pending: VecDeque::new(),
            viewer: None,
            onboarding,
            settings: SettingsView::new(cx),
            admin: Admin::new(cx),
            dialog_error: None,
            confirm: None,
            confirm_dialog: DialogHandle::create(cx),
            grace: Grace::default(),
            _subscriptions: subscriptions,
        }
    }

    pub fn send(&self, command: IpcCommand) {
        self.daemon.send(command);
    }

    // ----- Ciclo de vida -----

    fn save_ui_state(&mut self, cx: &App) {
        // Sem o snapshot, o estado salvo no daemon ainda não foi lido.
        if self.model.account.is_none() || !matches!(self.link, LinkState::Online) {
            return;
        }
        self.send(IpcCommand::SaveUiState(UiState {
            draft_text: self.composer.read(cx).text(),
            reply_to: self.reply_to.clone(),
            scroll_anchor_seq: self.scroll_anchor(cx),
        }));
    }

    fn close(&mut self, window: &mut Window, cx: &App) {
        self.save_ui_state(cx);
        window.remove_window();
    }

    fn minimized(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.save_ui_state(cx);
        let delay = self.model.settings.minimize_behavior.quit_delay_secs;
        let delay = Duration::from_secs(delay.into());
        self.grace.start(Instant::now(), delay);
        cx.spawn_in(window, async move |this, cx| {
            cx.background_executor().timer(delay).await;
            let _ = this.update_in(cx, |this, window, cx| {
                // Restaurada nesse meio-tempo, a janela tem outro prazo ou nenhum.
                if this.grace.expired(Instant::now()) && !window.visibility().is_visible() {
                    this.close(window, cx);
                }
            });
        })
        .detach();
    }

    fn close_for_fullscreen(&mut self, window: &mut Window, cx: &App) {
        if self
            .model
            .settings
            .minimize_behavior
            .auto_close_on_fullscreen_game
            && !window.is_window_active()
            && fullscreen_app_running()
        {
            self.close(window, cx);
        }
    }

    // ----- Daemon -----

    fn on_link(&mut self, link: Link, window: &mut Window, cx: &mut Context<Self>) {
        match link {
            Link::Connected(welcome) => {
                let first = self.daemon_version.is_none();
                let updated = self
                    .daemon_version
                    .replace(welcome.daemon_version.clone())
                    .is_some_and(|old| old != welcome.daemon_version);
                self.link = LinkState::Online;
                self.apply_snapshot(welcome.snapshot, first, window, cx);
                if updated {
                    let message = format!(
                        "Atualizado para a versão {}. Reabra a janela para usar a nova interface.",
                        welcome.daemon_version
                    );
                    toast(ToastType::Success, message, cx);
                }
            }
            Link::Event(event) => return self.on_event(*event, window, cx),
            Link::Offline(reason) => self.disconnected(LinkState::Offline(reason), window, cx),
            Link::Updating => self.disconnected(LinkState::Updating, window, cx),
        }
        cx.notify();
    }

    fn disconnected(&mut self, link: LinkState, window: &mut Window, cx: &mut Context<Self>) {
        self.link = link;
        self.onboarding.submitting = false;
        self.settings.capture = None;
        self.store.borrow_mut().finish_older(true);
        // Os pedidos de mídia em andamento se perderam.
        self.media.retain(|_, media| *media != Media::Loading);
        self.restore_failed_send(window, cx);
    }

    fn on_event(&mut self, event: IpcEvent, window: &mut Window, cx: &mut Context<Self>) {
        match event {
            IpcEvent::Snapshot(snapshot) => self.apply_snapshot(*snapshot, false, window, cx),
            IpcEvent::PresenceChanged(participants) => self.model.participants = participants,
            IpcEvent::VoiceStateChanged(voice) => self.model.set_voice(voice),
            IpcEvent::SpeakingLevels(levels) => {
                if !self.model.apply_levels(&levels) {
                    return;
                }
            }
            IpcEvent::Diagnostics(diagnostics) => {
                self.model.diagnostics = Some(diagnostics);
                // Uma vez por segundo: só redesenha se estiver à vista.
                if !self.settings.shows_diagnostics(cx) {
                    return;
                }
            }
            IpcEvent::MessagesLoaded {
                messages,
                has_more,
                next_before_seq,
                prepend: true,
            } => {
                self.store
                    .borrow_mut()
                    .prepend(messages, has_more, next_before_seq);
            }
            IpcEvent::MessagesLoaded {
                messages,
                has_more,
                next_before_seq,
                prepend: false,
            } => {
                self.store
                    .borrow_mut()
                    .replace(messages, has_more, next_before_seq);
                self.rebuild_history(None, cx);
            }
            IpcEvent::MessageReceived(message) => self.receive(message, cx),
            IpcEvent::MessageDeleted { id } => self.deleted(&id, cx),
            IpcEvent::MediaReady {
                media_id,
                local_path,
                ..
            } => self.media_changed(media_id, Media::Ready(local_path.into()), cx),
            IpcEvent::MediaError { media_id, .. } => {
                self.media_changed(media_id, Media::Failed, cx);
            }
            IpcEvent::DevicesUpdated(devices) => self.model.devices = devices,
            IpcEvent::AdminInviteCreated {
                invite_token,
                expires_at,
            } => self.admin.invite_created(invite_token, expires_at),
            IpcEvent::AdminUsersLoaded(users) => {
                self.admin.loading = false;
                self.model.users = Some(users);
            }
            IpcEvent::UpdateStatus(update) => self.model.update = update,
            IpcEvent::Toast { level, message } => {
                let kind = match level {
                    ToastLevel::Info => ToastType::Info,
                    ToastLevel::Success => ToastType::Success,
                    ToastLevel::Warning => ToastType::Warning,
                    ToastLevel::Error => ToastType::Error,
                };
                if matches!(level, ToastLevel::Warning | ToastLevel::Error) {
                    self.dialog_error = Some(message.clone().into());
                }
                toast(kind, message, cx);
            }
            IpcEvent::Error { message } => self.on_error(&message, window, cx),
            IpcEvent::FocusWindow => {
                self.grace.cancel();
                window.activate_window();
            }
        }
        cx.notify();
    }

    /// O protocolo não diz qual pedido falhou: libera todos os que esperavam.
    fn on_error(&mut self, message: &str, window: &mut Window, cx: &mut Context<Self>) {
        let message = capitalize(message);
        self.store.borrow_mut().finish_older(true);
        self.admin.failed();
        self.restore_failed_send(window, cx);
        if self.model.account.is_none() {
            self.onboarding.submitting = false;
            self.onboarding.error = Some(message.into());
        } else {
            self.dialog_error = Some(message.clone().into());
            toast(ToastType::Error, message, cx);
        }
    }

    fn apply_snapshot(
        &mut self,
        snapshot: DaemonSnapshot,
        first: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let account_changed = self.model.apply_snapshot(&snapshot);
        let DaemonSnapshot {
            messages,
            has_more,
            next_before_seq,
            unread_count,
            last_read_seq,
            ui_state,
            ..
        } = snapshot;
        if first || account_changed {
            self.media.clear();
            self.viewer = None;
            self.pending.clear();
            self.clear_attachment(cx);
            self.admin.reset();
            if self.model.account.is_some() {
                self.onboarding.reset(window, cx);
            }
            self.store
                .borrow_mut()
                .replace(messages, has_more, next_before_seq);
            self.unread_after = (unread_count > 0).then_some(last_read_seq);
            self.rebuild_history(ui_state.scroll_anchor_seq, cx);
            self.reply_to = ui_state.reply_to;
            self.set_draft(ui_state.draft_text, window, cx);
            return;
        }
        let changes = self
            .store
            .borrow_mut()
            .merge(messages, has_more, next_before_seq);
        if changes.iter().any(|(_, c)| *c == Change::Rebuilt) {
            self.rebuild_history(None, cx);
        } else {
            for (seq, change) in changes {
                self.follow_change(seq, change, cx);
            }
        }
    }

    // ----- Confirmação -----

    pub fn ask(
        &mut self,
        title: impl Into<SharedString>,
        description: impl Into<SharedString>,
        label: &'static str,
        action: impl Fn(&mut Root, &mut Context<Root>) + 'static,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.confirm = Some(Confirm {
            title: title.into(),
            description: description.into(),
            label,
            action: Rc::new(action),
        });
        // Depois desta atualização: abrir lê a raiz.
        let dialog = self.confirm_dialog.clone();
        window.defer(cx, move |window, cx| dialog.open(window, cx));
        cx.notify();
    }

    fn confirm_dialog(&self, cx: &Context<Self>) -> Option<AlertDialog> {
        let confirm = self.confirm.clone()?;
        let root = cx.entity();
        Some(
            AlertDialog::new(&self.confirm_dialog).popup(move |dialog, _, _| {
                let (root, action, handle) = (root.clone(), confirm.action.clone(), dialog.clone());
                AlertDialogPopup::new()
                    .max_w(px(440.))
                    .header(
                        AlertDialogHeader::new()
                            .child(AlertDialogTitle::new(confirm.title.clone()))
                            .child(AlertDialogDescription::new(confirm.description.clone())),
                    )
                    .footer(
                        AlertDialogFooter::new()
                            .child(AlertDialogClose::new(
                                dialog,
                                Button::new("confirm-cancel")
                                    .variant(ButtonVariant::Ghost)
                                    .label("Cancelar"),
                            ))
                            .child(
                                Button::new("confirm-accept")
                                    .variant(ButtonVariant::Destructive)
                                    .label(confirm.label)
                                    .on_click(move |_, window, cx| {
                                        handle.close(window, cx);
                                        root.update(cx, |root, cx| action(root, cx));
                                    }),
                            ),
                    )
            }),
        )
    }

    // ----- Desenho -----

    fn title_bar(&self, window: &Window, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let theme = *cx.theme();
        let (icon, label) = if theme.is_dark {
            (IconName::Sun, "Usar tema claro")
        } else {
            (IconName::Moon, "Usar tema escuro")
        };
        div()
            .id("title-bar")
            .relative()
            .flex()
            .flex_shrink_0()
            .items_center()
            .h(px(TITLE_BAR))
            .pl(px(16.))
            .pr(px(TOTAL_WIDTH + 4.))
            .bg(theme.sidebar)
            .window_control_area(WindowControlArea::Drag)
            .child(crate::widgets::heading(TITLE).flex_1())
            .child(div().occlude().child(icon_button(
                "toggle-theme",
                label,
                Icon::new(icon).size(16.),
                move |_, window, cx| {
                    Theme::set_dark(!theme.is_dark, cx);
                    window.refresh();
                },
            )))
            .child(
                div()
                    .absolute()
                    .top_0()
                    .right_0()
                    .child(window_controls(window, &theme, TITLE_BAR)),
            )
    }

    fn update_banner(&self, cx: &mut Context<Self>) -> Option<impl IntoElement + use<>> {
        let (message, enabled) = self.model.update_banner()?;
        let theme = *cx.theme();
        Some(
            row(12.)
                .flex_shrink_0()
                .justify_between()
                .px(px(16.))
                .py(px(6.))
                .border_b_1()
                .border_color(theme.border)
                .bg(theme.muted)
                .text_size(px(14.))
                .line_height(px(20.))
                .child(div().flex_1().min_w_0().child(message))
                .child(
                    Button::new("apply-update")
                        .size(ButtonSize::Xs)
                        .label("Atualizar agora")
                        .disabled(!enabled)
                        .on_click(cx.listener(|this, _, _, _| this.send(IpcCommand::ApplyUpdate))),
                ),
        )
    }

    /// Tela cheia enquanto não há daemon.
    fn link_screen(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let waiting = |text: &'static str| {
            column(12.)
                .size_full()
                .items_center()
                .justify_center()
                .text_color(cx.theme().muted_foreground)
                .child(Spinner::new())
                .child(text)
                .into_any_element()
        };
        match &self.link {
            LinkState::Online => None,
            LinkState::Starting => Some(waiting("Iniciando o Disgraçord…")),
            LinkState::Updating => Some(waiting("Instalando a atualização…")),
            LinkState::Offline(reason) => Some(
                div()
                    .size_full()
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(
                        Empty::new()
                            .header(
                                EmptyHeader::new()
                                    .media(EmptyMedia::icon(IconName::CircleAlert))
                                    .title("Sem conexão com o serviço")
                                    .description(reason.clone()),
                            )
                            .content(
                                EmptyContent::new().child(
                                    Button::new("start-daemon")
                                        .label("Iniciar serviço")
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.link = LinkState::Starting;
                                            this.daemon.start_daemon();
                                            cx.notify();
                                        })),
                                ),
                            ),
                    )
                    .into_any_element(),
            ),
        }
    }

    fn main_screen(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        column(0.)
            .size_full()
            .children(self.update_banner(cx))
            .child(
                div()
                    .flex()
                    .flex_1()
                    .min_h_0()
                    .child(self.sidebar(cx))
                    .child(Separator::vertical())
                    .child(self.chat(window, cx)),
            )
            .into_any_element()
    }
}

impl Render for Root {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = *cx.theme();
        let content = match self.link_screen(cx) {
            Some(screen) => screen,
            None if self.model.account.is_none() => self.onboarding_screen(cx),
            None => self.main_screen(window, cx),
        };
        let viewer = self.viewer_layer(window, cx);
        let online = matches!(self.link, LinkState::Online) && self.model.account.is_some();
        div()
            .id("root")
            .relative()
            .size_full()
            .flex()
            .flex_col()
            .font_family(coss_gpui::FONT_SANS)
            .font_variations(coss_gpui::font_variations())
            .text_size(px(14.))
            .line_height(px(20.))
            .bg(theme.background)
            .text_color(theme.foreground)
            // Coberta pelo visualizador, a barra não pode responder por baixo.
            .when(viewer.is_none(), |this| {
                this.child(self.title_bar(window, cx))
            })
            .child(Separator::horizontal())
            .child(div().flex_1().min_h_0().child(content))
            .when(online, |this| {
                this.child(self.settings_dialog(cx))
                    .child(self.admin_dialog(cx))
            })
            .children(self.confirm_dialog(cx))
            .children(viewer)
            // Acima do compositor: um aviso de falha não pode cobrir o Enviar.
            .child(
                div()
                    .absolute()
                    .top_0()
                    .left_0()
                    .right_0()
                    .bottom(px(TOAST_BOTTOM))
                    .child(ToastViewport::new()),
            )
    }
}

/// Texto curto do estado da conexão com o servidor.
pub fn connection_label(connection: &ConnectionState) -> &'static str {
    match connection {
        ConnectionState::LoggedOut => "Desconectado",
        ConnectionState::Connecting => "Conectando",
        ConnectionState::Connected => "Conectado",
        ConnectionState::Reconnecting => "Reconectando",
        ConnectionState::Rejected { .. } => "Acesso recusado",
    }
}
