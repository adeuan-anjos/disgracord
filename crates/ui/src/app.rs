//! A raiz da janela: dona de todo o estado, liga o daemon às telas.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::rc::Rc;
use std::time::{Duration, Instant};

use coss_gpui::kit::prelude::FluentBuilder as _;
use coss_gpui::kit::{
    AnyElement, App, AppContext as _, Context, Div, Entity, FontWeight, InteractiveElement as _,
    IntoElement, KeyDownEvent, ParentElement as _, Render, SharedString, Styled as _, Subscription,
    Window, WindowControlArea, div, px, white,
};
use coss_gpui::theme::with_alpha;
use coss_gpui::window_controls::{TOTAL_WIDTH, window_controls};
use coss_gpui::{
    ActiveTheme as _, AlertDialog, AlertDialogClose, AlertDialogDescription, AlertDialogFooter,
    AlertDialogHeader, AlertDialogPopup, AlertDialogTitle, Button, ButtonSize, ButtonVariant,
    ComposerState, DialogHandle, Empty, EmptyContent, EmptyHeader, EmptyMedia, Icon, IconName,
    Separator, Spinner, ToastType, ToastViewport,
};
use disgracord_protocol::ipc::{
    ConnectionState, DaemonSnapshot, IpcCommand, IpcEvent, LocalScreenState, ToastLevel, UiState,
    UpdatePhase,
};

use crate::admin::Admin;
use crate::brand::brand;
use crate::chat::{Attachment, History, PendingSend, Viewer};
use crate::icons::{Glyph, glyph};
use crate::ipc::{Daemon, Link};
use crate::jump::{Jump, JumpEvent};
use crate::lifecycle::{Grace, foreground_on_another_monitor, fullscreen_app_running};
use crate::model::{Media, MediaMap, Model, admin_label, capitalize, counter_text};
use crate::onboarding::Onboarding;
use crate::photos::{Photo, Photos};
use crate::screen::{Embedded, ScreenPicker};
use crate::settings::SettingsView;
use crate::store::{Change, Source, Store};
use crate::suggestion::Suggestion;
use crate::theme::FONT;
use crate::widgets::{column, icon_button, row, toast, with_counter};

pub const TITLE_BAR: f32 = 40.;
/// O nome em caixa alta. O espaço fino da Merriweather mede 0,06 em, que é o
/// espaçamento entre letras do desenho (o GPUI não tem um próprio).
const WORDMARK: &str =
    "D\u{200a}I\u{200a}S\u{200a}G\u{200a}R\u{200a}A\u{200a}Ç\u{200a}O\u{200a}R\u{200a}D";
/// Altura do compositor de uma linha.
const TOAST_BOTTOM: f32 = 64.;
const FULLSCREEN_POLL: Duration = Duration::from_secs(3);

/// Conexão com o daemon.
pub enum LinkState {
    Starting,
    Online,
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
    /// Já recebeu um snapshot do daemon.
    connected_once: bool,

    pub store: Rc<RefCell<Store>>,
    pub history: Entity<History>,
    /// Aonde rolar assim que o histórico tiver mensagens.
    pub restore_scroll: Option<i64>,
    /// A linha "novas mensagens" fica depois desta.
    pub unread_after: Option<i64>,
    /// Citação procurada nas páginas antigas.
    pub seeking: bool,
    pub media: MediaMap,
    pub photos: Photos,
    pub composer: Entity<ComposerState>,
    pub suggestion: Suggestion,
    /// `id` da mensagem respondida.
    pub reply_to: Option<String>,
    pub attachment: Option<Attachment>,
    pub attaching: bool,
    pub pending: VecDeque<PendingSend>,
    pub viewer: Option<Viewer>,

    pub onboarding: Onboarding,
    /// O fundo animado da tela de entrada, enquanto ela estiver à vista.
    pub jump: Option<(Entity<Jump>, Subscription)>,
    pub settings: SettingsView,
    pub admin: Admin,
    pub screen_picker: ScreenPicker,
    /// A tela mostrada no lugar das mensagens.
    pub embedded: Option<Embedded>,
    /// Fora das capturas de tela agora.
    pub hidden_from_capture: bool,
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
        let settings = SettingsView::new(window, cx);
        let composer = cx.new(|cx| ComposerState::new(window, cx));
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
            cx.observe_window_activation(window, |this, window, cx| {
                this.report_focus(window);
                cx.notify();
            }),
            cx.observe(&history, |_, _, cx| cx.notify()),
            cx.observe(&composer, |this, composer, cx| {
                if this.suggestion.draft_changed(composer.read(cx).is_empty()) {
                    cx.notify();
                }
            }),
        ];
        subscriptions.push(onboarding.subscription(cx));
        subscriptions.extend(settings.profile.subscriptions(cx));

        let this = cx.weak_entity();
        window.on_window_should_close(cx, move |_, cx| {
            let _ = this.update(cx, |this, cx| this.save_ui_state(cx));
            true
        });

        cx.spawn_in(window, async move |this, cx| {
            while let Ok(link) = links.recv().await {
                let applied = this.update_in(cx, |this, window, cx| {
                    this.on_link(link, window, cx);
                    this.update_jump(window, cx);
                });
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
            connected_once: false,
            store,
            history,
            restore_scroll: None,
            unread_after: None,
            seeking: false,
            media: MediaMap::new(),
            photos: Photos::new(),
            composer,
            suggestion: Suggestion::new(),
            reply_to: None,
            attachment: None,
            attaching: false,
            pending: VecDeque::new(),
            viewer: None,
            onboarding,
            jump: None,
            settings,
            admin: Admin::new(cx),
            screen_picker: ScreenPicker::new(cx),
            embedded: None,
            hidden_from_capture: false,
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

    /// Com a janela em uso, o daemon não mostra avisos do Windows.
    fn report_focus(&self, window: &Window) {
        self.send(IpcCommand::SetWindowFocused(window.is_window_active()));
    }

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
            // A pessoa pode estar jogando em um monitor e assistindo em outro.
            && !(self.embedded.is_some()
                && window.visibility().is_visible()
                && foreground_on_another_monitor(window))
            && fullscreen_app_running()
        {
            self.close(window, cx);
        }
    }

    // ----- Daemon -----

    fn on_link(&mut self, link: Link, window: &mut Window, cx: &mut Context<Self>) {
        match link {
            Link::Connected(welcome) => {
                let first = !std::mem::replace(&mut self.connected_once, true);
                self.link = LinkState::Online;
                self.report_focus(window);
                self.apply_snapshot(welcome.snapshot, first, window, cx);
                // Ao abrir: se houver versão nova, o daemon já a instala.
                if first && !self.model.settings.update_repo.is_empty() {
                    self.send(IpcCommand::CheckForUpdate);
                }
            }
            Link::Event(event) => return self.on_event(*event, window, cx),
            Link::Offline(reason) => self.disconnected(LinkState::Offline(reason), window, cx),
        }
        cx.notify();
    }

    /// Começa, encerra ou descarta o salto conforme a tela de entrada aparece ou
    /// dá lugar ao aplicativo.
    fn update_jump(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let online = matches!(self.link, LinkState::Online);
        let login = online && self.model.account.is_none();
        if let Some((jump, _)) = &self.jump {
            let leaving = jump.read(cx).leaving();
            if online && leaving != login {
                return;
            }
            if online && !leaving && window.visibility().is_visible() && !cx.reduce_motion() {
                jump.update(cx, |jump, cx| jump.leave(window, cx));
                return;
            }
            self.end_jump(window, cx);
        }
        if login {
            let jump = cx.new(|cx| Jump::new(window, cx));
            let events = cx.subscribe_in(&jump, window, |this, jump, event, window, cx| {
                match event {
                    JumpEvent::Peak if !jump.read(cx).leaving() => this.focus_server(window, cx),
                    JumpEvent::Peak => {}
                    JumpEvent::Left => this.end_jump(window, cx),
                }
                cx.notify();
            });
            self.jump = Some((jump, events));
            if cx.reduce_motion() {
                self.focus_server(window, cx);
            }
        }
    }

    fn end_jump(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some((jump, _)) = self.jump.take() {
            jump.update(cx, |jump, cx| jump.release(window, cx));
        }
    }

    fn disconnected(&mut self, link: LinkState, window: &mut Window, cx: &mut Context<Self>) {
        self.link = link;
        self.model.login_in_progress = false;
        self.settings.profile.busy = false;
        self.settings.capture = None;
        self.admin.loading = false;
        self.model.screen = LocalScreenState::default();
        self.screens_changed(window, cx);
        self.store.borrow_mut().finish_older(true);
        // Os pedidos de mídia em andamento se perderam.
        self.media.retain(|_, media| *media != Media::Loading);
        self.restore_failed_send(window, cx);
    }

    fn on_event(&mut self, event: IpcEvent, window: &mut Window, cx: &mut Context<Self>) {
        match event {
            IpcEvent::Snapshot(snapshot) => self.apply_snapshot(*snapshot, false, window, cx),
            IpcEvent::PresenceChanged(participants) => {
                self.model.participants = participants;
                self.request_photos(false, cx);
            }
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
            } => {
                if self.photos.contains_key(&media_id) {
                    self.photo_ready(media_id, local_path, cx);
                } else {
                    self.media_changed(media_id, Media::Ready(local_path.into()), cx);
                }
            }
            IpcEvent::MediaError { media_id, .. } => match self.photos.get_mut(&media_id) {
                Some(photo) => *photo = Photo::Failed,
                None => self.media_changed(media_id, Media::Failed, cx),
            },
            IpcEvent::DevicesUpdated(devices) => self.model.devices = devices,
            IpcEvent::AdminUsersLoaded(users) => {
                self.admin.loading = false;
                self.model.users = Some(users);
                self.request_photos(false, cx);
            }
            IpcEvent::AccessRequestCount(count) => {
                self.model.access_requests = count;
                self.refresh_admin(cx);
            }
            IpcEvent::AccessRequestsLoaded(requests) => self.model.requests = requests,
            IpcEvent::ScreenSourcesLoaded(sources) => self.screen_sources_loaded(sources, cx),
            IpcEvent::ScreenSourcesFailed { message } => self.screen_sources_failed(message),
            IpcEvent::ScreenStateChanged(screen) => {
                self.model.screen = screen;
                self.screens_changed(window, cx);
            }
            IpcEvent::GameChanged(game) => self.model.game = game,
            IpcEvent::UpdateStatus(update) => {
                let restarting = update.phase == UpdatePhase::Restarting;
                self.model.update = update;
                // O instalador só roda depois que a janela fecha, e a reabre.
                if restarting {
                    self.close(window, cx);
                }
            }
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
        self.admin.loading = false;
        self.settings.profile.busy = false;
        self.restore_failed_send(window, cx);
        if self.model.account.is_none() {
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
        self.screens_changed(window, cx);
        self.settings.profile.busy = false;
        self.request_photos(true, cx);
        if self.model.account.is_none()
            && let Some(server) = self.model.settings.last_server.clone()
        {
            self.onboarding.suggest(server, window, cx);
        }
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
            self.admin.loading = false;
            self.onboarding.error = None;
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
        let connected = matches!(self.link, LinkState::Online) && self.model.account.is_some();
        div()
            .id("title-bar")
            .relative()
            .flex()
            .flex_shrink_0()
            .items_center()
            .h(px(TITLE_BAR))
            .pl(px(16.))
            .pr(px(TOTAL_WIDTH + 8.))
            .text_size(px(13.))
            .bg(theme.sidebar)
            .window_control_area(WindowControlArea::Drag)
            .gap(px(8.))
            .child(brand(20., window))
            .child(
                row(10.)
                    .child(div().font_weight(FontWeight::BOLD).child(WORDMARK))
                    .when(connected, |this| {
                        this.child(div().w(px(1.)).h(px(14.)).bg(with_alpha(white(), 0.15)))
                            .child(
                                div()
                                    .text_color(theme.muted_foreground)
                                    .child(connection_label(&self.model.connection)),
                            )
                    }),
            )
            .when(connected, |this| this.child(self.title_actions(cx)))
            .child(
                div()
                    .absolute()
                    .top_0()
                    .right_0()
                    .child(window_controls(window, &theme, TITLE_BAR)),
            )
    }

    /// Na tela de entrada: só os botões da janela, e a barra inteira a arrasta.
    fn login_title_bar(window: &Window, cx: &App) -> impl IntoElement + use<> {
        div()
            .id("title-bar")
            .flex()
            .justify_end()
            .h(px(TITLE_BAR))
            .window_control_area(WindowControlArea::Drag)
            .child(window_controls(window, cx.theme(), TITLE_BAR))
    }

    /// A tela de entrada e a saída dela, que cobrem a janela.
    fn login_layers(
        &mut self,
        jump: &Entity<Jump>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> [Div; 2] {
        let content = self.onboarding_screen(jump, window, cx);
        let (leaving, arrived) = (jump.read(cx).leaving(), jump.read(cx).arrived());
        let screen = div()
            .absolute()
            .inset_0()
            .occlude()
            .child(jump.clone())
            .children(content)
            // O que está sumindo não recebe mais cliques.
            .when(leaving, |this| {
                this.child(div().absolute().inset_0().occlude())
            });
        let bar = div().absolute().top_0().left_0().right_0().map(|this| {
            if arrived {
                this.child(self.title_bar(window, cx))
                    .child(Separator::horizontal())
            } else {
                this.child(Self::login_title_bar(window, cx))
            }
        });
        [screen, bar]
    }

    /// Ao lado do botão de minimizar.
    fn title_actions(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let dim = cx.theme().muted_foreground;
        row(8.)
            .relative()
            .ml_auto()
            // Sem tampar a barra, o Windows trataria o clique como arraste.
            .occlude()
            .when(self.model.is_admin(), |this| {
                let count = self.model.access_requests;
                let shield = Icon::new(IconName::ShieldAlert).size(16.).color(dim);
                this.child(icon_button(
                    "open-admin",
                    admin_label(count),
                    with_counter(shield, counter_text(count), cx),
                    cx.listener(|this, _, window, cx| this.open_admin(window, cx)),
                ))
            })
            .child(icon_button(
                "open-settings",
                "Configurações",
                glyph(Glyph::Sliders, 16., dim),
                cx.listener(|this, _, window, cx| this.open_settings(window, cx)),
            ))
            // Só depois do fim da saída da tela de entrada.
            .when(self.jump.is_some(), |this| {
                this.child(div().absolute().inset_0().occlude())
            })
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
            None if self.model.account.is_none() => div().into_any_element(),
            None => self.main_screen(window, cx),
        };
        let jump = self.jump.as_ref().map(|(jump, _)| jump.clone());
        let login = jump.map(|jump| self.login_layers(&jump, window, cx));
        let viewer = self.viewer_layer(window, cx);
        let online = matches!(self.link, LinkState::Online) && self.model.account.is_some();
        div()
            .id("root")
            .relative()
            .size_full()
            .flex()
            .flex_col()
            .font_family(FONT)
            .font_variations(coss_gpui::font_variations())
            .text_size(px(14.))
            .line_height(px(20.))
            .bg(theme.background)
            .text_color(theme.foreground)
            // Só chega aqui o Esc que o campo, um menu ou um diálogo não usou.
            // Segurar a tecla não desfaz duas coisas.
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                if event.keystroke.key == "escape" && !event.is_held && this.viewer.is_none() {
                    this.escape(window, cx);
                }
            }))
            // Coberta pelo visualizador, a barra não pode responder por baixo.
            .when(viewer.is_none(), |this| {
                if login.is_some() {
                    // A barra vai por cima da tela de entrada.
                    this.child(div().flex_shrink_0().h(px(TITLE_BAR)))
                } else {
                    this.child(self.title_bar(window, cx))
                }
            })
            .child(Separator::horizontal())
            .child(div().flex_1().min_h_0().child(content))
            // Um diálogo que ficou aberto passaria por cima da tela de entrada.
            .when(online && self.jump.is_none(), |this| {
                this.child(self.settings_dialog(cx))
                    .child(self.admin_dialog(cx))
                    .child(self.screen_dialog(cx))
            })
            .when(self.jump.is_none(), |this| {
                this.children(self.confirm_dialog(cx))
            })
            .children(viewer)
            .children(login.into_iter().flatten())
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

fn connection_label(connection: &ConnectionState) -> &'static str {
    match connection {
        ConnectionState::Connected => "Conectado",
        ConnectionState::Connecting => "Conectando...",
        ConnectionState::Reconnecting => "Reconectando...",
        ConnectionState::LoggedOut => "Desconectado",
        ConnectionState::Rejected { .. } => "Acesso recusado",
    }
}

#[cfg(test)]
mod tests {
    use disgracord_protocol::ipc::{AccountInfo, IPC_PROTOCOL_VERSION, IpcWelcome, UserSettings};
    use gpui::{TestAppContext, WindowVisibility};

    use super::*;

    fn snapshot(signed_in: bool) -> DaemonSnapshot {
        let mut settings = UserSettings::default();
        // Um jogo aberto neste computador fecharia a janela do teste.
        settings.minimize_behavior.auto_close_on_fullscreen_game = false;
        DaemonSnapshot {
            settings,
            account: signed_in.then(|| AccountInfo {
                server_url: String::new(),
                user_id: "ana".into(),
                display_name: "Ana".into(),
                bio: String::new(),
                avatar_id: None,
                role: disgracord_protocol::Role::User,
            }),
            ..DaemonSnapshot::default()
        }
    }

    fn connected(signed_in: bool) -> Link {
        Link::Connected(Box::new(IpcWelcome {
            ipc_version: IPC_PROTOCOL_VERSION,
            daemon_version: String::new(),
            snapshot: snapshot(signed_in),
        }))
    }

    fn changed(signed_in: bool) -> Link {
        Link::Event(Box::new(IpcEvent::Snapshot(Box::new(snapshot(signed_in)))))
    }

    /// Sem simular nenhum quadro: só o relógio leva a saída até o fim.
    #[gpui::test]
    fn the_clock_ends_the_exit_and_frees_the_keyboard(cx: &mut TestAppContext) {
        cx.update(coss_gpui::init);
        let (daemon, _) = Daemon::recorded();
        let (links, receiver) = async_channel::unbounded();
        let (root, cx) = cx.add_window_view(|window, cx| Root::new(daemon, receiver, window, cx));
        let leaving = |cx: &mut gpui::VisualTestContext| {
            cx.run_until_parked();
            root.read_with(cx, |root, cx| {
                (root.jump.as_ref()).map(|(jump, _)| jump.read(cx).leaving())
            })
        };
        let wait = |cx: &mut gpui::VisualTestContext, ms| {
            cx.executor().advance_clock(Duration::from_millis(ms));
        };
        // Já conectado: direto ao aplicativo.
        links.try_send(connected(true)).unwrap();
        assert_eq!(leaving(cx), None);
        // Ao sair da conta, a entrada; depois, o cruzeiro, sem fim.
        links.try_send(changed(false)).unwrap();
        assert_eq!(leaving(cx), Some(false));
        wait(cx, 60_000);
        assert_eq!(leaving(cx), Some(false));

        links.try_send(changed(true)).unwrap();
        assert_eq!(leaving(cx), Some(true));
        let composer = root.read_with(cx, |root, _| root.composer.clone());
        let typed = |cx: &mut gpui::VisualTestContext, key| {
            composer.update_in(cx, |composer, window, cx| composer.focus(window, cx));
            cx.simulate_keystrokes(key);
            composer.read_with(cx, |composer, _| composer.text())
        };
        wait(cx, 3_700);
        assert_eq!(leaving(cx), Some(true));
        assert_eq!(typed(cx, "a"), "");
        wait(cx, 100);
        assert_eq!(leaving(cx), None);
        assert_eq!(typed(cx, "b"), "b");

        // Escondida, a janela troca direto. Sem o serviço, o efeito acaba.
        let window = cx.update(|window, _| window.window_handle());
        links.try_send(changed(false)).unwrap();
        assert_eq!(leaving(cx), Some(false));
        cx.simulate_window_visibility_change(window, WindowVisibility::Hidden);
        links.try_send(changed(true)).unwrap();
        assert_eq!(leaving(cx), None);
        links.try_send(changed(false)).unwrap();
        assert_eq!(leaving(cx), Some(false));
        links.try_send(Link::Offline("caiu".into())).unwrap();
        assert_eq!(leaving(cx), None);
    }
}
