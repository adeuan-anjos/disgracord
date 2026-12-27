//! A aplicação: um único laço dono de todo o estado.
//!
//! Trabalho demorado (HTTP, imagens, dispositivos) roda em tasks que devolvem um
//! [`Done`]. Com a interface fechada e fora de chamada, nada aqui acorda
//! sozinho além do WebSocket.

use std::collections::{BTreeSet, HashMap};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use disgracord_audio::chimes::Chime;
use disgracord_audio::platform::ResourceMeter;
use disgracord_audio::wasapi_io::StreamEvent;
use disgracord_net::sfu_client::{ApiError, DesktopSession, Secret, SfuClient};
use disgracord_net::voice_client::{
    self, AudioPorts, ClientOptions, VoiceCommand, VoiceError, VoiceStatus, WsState,
};
use disgracord_protocol::ipc::{
    AccountInfo, AudioDeviceList, ConnectionState, DaemonDiagnostics, DaemonSnapshot, GameStatus,
    HotkeySettings, IPC_PROTOCOL_VERSION, IpcCommand, IpcEvent, IpcWelcome, LocalScreenState,
    LocalVoiceState, PeerDiagnostics, SpeakingLevel, ToastLevel, UpdateInfo, UpdatePhase,
    UserSettings, encode_frame,
};
use disgracord_protocol::{
    AccessRequest, AdminUser, ChatMessage, MAX_BIO, MAX_DISPLAY_NAME, MessagesPage,
    ParticipantState, SelfProfile, SendMessageRequest, ServerWsMessage,
};
use semver::Version;
use tokio::sync::{mpsc, watch};
use tokio::task::{AbortHandle, JoinHandle, JoinSet};
use tokio::time::{Instant, MissedTickBehavior, interval, interval_at, sleep_until, timeout};
use windows::Win32::UI::WindowsAndMessaging::AllowSetForegroundWindow;

use crate::game_mode::{GameMode, launch};
use crate::ipc::{Frame, IpcInput, IpcServer};
use crate::login::{self, Browser, LoginError};
use crate::media::{self, CachedMedia, InFlight, MediaCache};
use crate::notify::{Notice, Notifier};
use crate::screen::{Access, Launcher, Outcome, Report, Screens};
use crate::storage::{ChatState, SavedAccount, Storage, StorageError, StoredCredentials, sanitize};
use crate::tray::{Tray, TrayCommand, TrayState};
use crate::updater::{self, UpdateError};
use crate::voice_bridge::{AudioBackend, AudioEngine, Hotkeys, Peer, VoiceEvent, device_list};

/// Mensagens recentes mantidas para o snapshot.
const CACHED_MESSAGES: usize = 100;
const PAGE_SIZE: u32 = 50;
const MAX_PAGE_SIZE: u32 = 100;
const MAX_MESSAGE_CHARS: usize = 4_000;
/// Um controle deslizante gera dezenas de mudanças por segundo.
const SAVE_DELAY: Duration = Duration::from_secs(1);
const DIAGNOSTICS_INTERVAL: Duration = Duration::from_secs(1);
/// A primeira busca é pedida pela interface, ao abrir.
const UPDATE_INTERVAL: Duration = Duration::from_secs(6 * 3600);
/// Entre um clique e a interface conectar.
const UI_LAUNCH_DEBOUNCE: Duration = Duration::from_secs(3);
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(4);
/// Quanto a interface tem para salvar o rascunho e fechar antes de atualizar.
const UI_CLOSE_TIMEOUT: Duration = Duration::from_secs(3);
pub const UI_EXE: &str = "disgracord.exe";
/// Áudio codificado esperando a rede: 640 ms.
const AUDIO_QUEUE: usize = 32;

/// Por que o laço terminou.
#[derive(Debug, PartialEq, Eq)]
pub enum Exit {
    Quit,
    /// Execute este instalador, já conferido.
    Install(PathBuf),
}

pub struct AppOptions {
    pub storage: Storage,
    pub server: IpcServer,
    /// Ícone na bandeja e avisos do Windows. Desligado em testes.
    pub tray: bool,
    /// Instala versões novas sem perguntar. Desligado em perfis de teste.
    pub auto_update: bool,
    /// Pode mexer na prioridade dos outros programas. Desligado em perfis de teste.
    pub game_mode: bool,
    pub audio: AudioBackend,
    /// Mostra a página de login à pessoa.
    pub browser: Browser,
    /// Pedidos externos, como o fim do `--print-stats`.
    pub commands: mpsc::UnboundedReceiver<TrayCommand>,
    pub command_sender: mpsc::UnboundedSender<TrayCommand>,
}

struct Client {
    pid: u32,
    frames: mpsc::Sender<Frame>,
    /// A janela está em uso. Falso até a interface dizer o contrário.
    focused: bool,
}

/// Conexão da conta atual.
struct Network {
    client: SfuClient,
    commands: mpsc::Sender<VoiceCommand>,
    status: watch::Receiver<VoiceStatus>,
    messages: mpsc::UnboundedReceiver<ServerWsMessage>,
    task: JoinHandle<Result<(), VoiceError>>,
}

enum NetEvent {
    Message(ServerWsMessage),
    Status,
    Ended(Result<(), VoiceError>),
}

impl Network {
    fn start(client: SfuClient, engine: &AudioEngine) -> Self {
        let handle = engine.handle().clone();
        let (commands, command_rx) = mpsc::channel(64);
        let (status_tx, status) = watch::channel(VoiceStatus::default());
        let (audio_tx, outgoing) = mpsc::channel(AUDIO_QUEUE);
        let (message_tx, messages) = mpsc::unbounded_channel();
        handle.set_network(Some(audio_tx));
        let options = ClientOptions {
            join_voice: false,
            muted: handle.controls.muted(),
            deafened: handle.controls.deafened(),
            audio: Some(AudioPorts {
                outgoing,
                incoming: Arc::new(move |packet| handle.push_rtp(packet)),
            }),
            messages: Some(message_tx),
        };
        let run = voice_client::run_with(client.clone(), options, command_rx, status_tx);
        Self {
            client,
            commands,
            status,
            messages,
            task: tokio::spawn(run),
        }
    }

    /// Cancel-safe.
    async fn next(&mut self) -> NetEvent {
        tokio::select! {
            biased;
            Some(message) = self.messages.recv() => NetEvent::Message(message),
            Ok(()) = self.status.changed() => NetEvent::Status,
            result = &mut self.task => NetEvent::Ended(
                result.unwrap_or_else(|_| Err(VoiceError::Signaling("falha interna".into()))),
            ),
        }
    }

    fn send(&self, command: VoiceCommand) {
        if self.commands.try_send(command).is_err() {
            tracing::warn!("comando de voz descartado");
        }
    }
}

/// Resultado de uma task. `epoch` identifica a conta em uso quando ela começou.
struct Done {
    epoch: u64,
    result: TaskResult,
}

enum TaskResult {
    Login {
        attempt: u64,
        server_url: String,
        result: Result<DesktopSession, LoginError>,
    },
    /// Depois de sair: se o servidor encerrou a sessão.
    SessionEnded(bool),
    /// Perfil lido ao conectar.
    Profile(Result<SelfProfile, ApiError>),
    /// Perfil depois de uma edição, com o aviso de sucesso.
    ProfileChanged(Result<SelfProfile, String>, &'static str),
    LatestMessages(Result<MessagesPage, String>),
    OlderMessages(Result<MessagesPage, String>),
    Sent(Result<ChatMessage, String>),
    Deleted {
        id: String,
        result: Result<(), String>,
    },
    Media {
        media_id: String,
        result: Result<CachedMedia, String>,
    },
    Users(Result<(Vec<AccessRequest>, Vec<AdminUser>), String>),
    Revoked(Result<(), String>),
    Restored(Result<(), String>),
    /// Pedido de entrada respondido, com o aviso de sucesso.
    RequestAnswered(Result<(), String>, &'static str),
    Devices(Result<AudioDeviceList, String>),
    UpdateChecked(Result<Option<Version>, UpdateError>),
    UpdateDownloaded(Result<Option<(Version, PathBuf)>, UpdateError>),
}

enum Step {
    Ipc(IpcInput),
    Tray(TrayCommand),
    Voice(VoiceEvent),
    Net(NetEvent),
    Done(Done),
    Screen(Report),
    Game(GameStatus),
    /// A sala ainda mostra um compartilhamento que já acabou aqui.
    GhostScreen,
    Diagnostics,
    Save,
    CheckUpdate,
    /// A interface não fechou a tempo.
    InstallNow,
    Interrupted,
}

pub struct App {
    storage: Storage,
    cache: MediaCache,
    version: Version,
    engine: AudioEngine,
    voice_tx: mpsc::UnboundedSender<VoiceEvent>,
    hotkeys: Option<Hotkeys>,
    tray: Option<Tray>,
    notifier: Option<Notifier>,
    clients: HashMap<u64, Client>,
    network: Option<Network>,
    account: Option<StoredCredentials>,
    /// Muda a cada login ou logout.
    epoch: u64,
    /// Login esperando o navegador: o número da tentativa e como encerrá-la.
    login: Option<(u64, AbortHandle)>,
    login_attempts: u64,
    browser: Browser,
    connection: ConnectionState,
    participants: Vec<ParticipantState>,
    /// Pedidos de entrada pendentes.
    access_requests: u32,
    voice: LocalVoiceState,
    screens: Screens,
    /// O último estado de tela enviado à interface.
    screen: LocalScreenState,
    game_mode: Option<GameMode>,
    game: GameStatus,
    settings: UserSettings,
    settings_dirty_at: Option<Instant>,
    devices: AudioDeviceList,
    /// Página mais recente, da mais antiga para a mais nova.
    messages: Vec<ChatMessage>,
    has_more: bool,
    next_before_seq: Option<i64>,
    chat: ChatState,
    update: UpdateInfo,
    auto_update: bool,
    /// O download em andamento começou sozinho, sem o botão.
    unattended: bool,
    /// Instalador pronto e até quando esperar a interface fechar.
    installer: Option<(PathBuf, Instant)>,
    in_flight: InFlight,
    peer_stats: Vec<PeerDiagnostics>,
    meter: ResourceMeter,
    last_tx: (Instant, u64),
    ui_launched_at: Option<Instant>,
    tasks: JoinSet<Done>,
    exit: Option<Exit>,
}

impl App {
    /// Roda até o encerramento, já com tudo fechado ao retornar.
    pub async fn run(options: AppOptions) -> anyhow::Result<Exit> {
        let AppOptions {
            storage,
            server,
            tray,
            auto_update,
            game_mode,
            audio,
            browser,
            mut commands,
            command_sender,
        } = options;
        let settings = storage.load_settings();
        let (voice_tx, mut voice_rx) = mpsc::unbounded_channel();
        let engine = AudioEngine::start(audio, (&settings).into(), voice_tx.clone())?;
        let notifier = tray
            .then(|| Notifier::start(storage.root(), command_sender.clone()))
            .transpose()
            .unwrap_or_else(|error| {
                tracing::error!(%error, "sem avisos do Windows");
                None
            });
        let tray = tray
            .then(|| Tray::start(command_sender))
            .transpose()
            .unwrap_or_else(|error| {
                tracing::error!(%error, "sem ícone na bandeja");
                None
            });
        let version: Version = env!("CARGO_PKG_VERSION").parse()?;
        let update = UpdateInfo {
            current_version: version.to_string(),
            available_version: None,
            phase: UpdatePhase::Idle,
        };
        let (screen_tx, mut screen_rx) = mpsc::unbounded_channel();
        let screens = Screens::new(Launcher::installed(storage.root())?, screen_tx);
        let (game_tx, mut game_rx) = mpsc::unbounded_channel();
        let game_mode = game_mode
            .then(|| GameMode::start(storage.root(), settings.game_priority, game_tx))
            .transpose()
            .unwrap_or_else(|error| {
                tracing::error!(%error, "sem prioridade para jogos");
                None
            });
        let game = GameStatus {
            available: game_mode.is_some(),
            ..GameStatus::default()
        };
        let mut app = Self {
            cache: MediaCache::new(storage.media_cache_dir()),
            chat: storage.load_chat_state(),
            storage,
            version,
            engine,
            voice_tx,
            hotkeys: None,
            tray,
            notifier,
            clients: HashMap::new(),
            network: None,
            account: None,
            epoch: 0,
            login: None,
            login_attempts: 0,
            browser,
            connection: ConnectionState::LoggedOut,
            participants: Vec::new(),
            access_requests: 0,
            voice: LocalVoiceState::default(),
            screens,
            screen: LocalScreenState::default(),
            game_mode,
            game,
            settings,
            settings_dirty_at: None,
            devices: AudioDeviceList::default(),
            messages: Vec::new(),
            has_more: false,
            next_before_seq: None,
            update,
            auto_update,
            unattended: false,
            installer: None,
            in_flight: InFlight::new(),
            peer_stats: Vec::new(),
            meter: ResourceMeter::new()?,
            last_tx: (Instant::now(), 0),
            ui_launched_at: None,
            tasks: JoinSet::new(),
            exit: None,
        };
        if let Err(error) = app.start_hotkeys() {
            tracing::warn!(%error, "atalhos globais indisponíveis");
        }
        app.restore_account();
        app.refresh_voice_state();

        let (ipc_tx, mut ipc_rx) = mpsc::channel(64);
        let ipc = tokio::spawn(server.serve(ipc_tx));
        let mut diagnostics = interval(DIAGNOSTICS_INTERVAL);
        diagnostics.set_missed_tick_behavior(MissedTickBehavior::Delay);
        let mut update_check = interval_at(Instant::now() + UPDATE_INTERVAL, UPDATE_INTERVAL);
        let update_configured = updater::is_configured(&app.settings.update_repo);

        let exit = loop {
            // Só esperas cancel-safe aqui; o trabalho acontece fora do select.
            let step = tokio::select! {
                Some(input) = ipc_rx.recv() => Step::Ipc(input),
                Some(command) = commands.recv() => Step::Tray(command),
                Some(event) = voice_rx.recv() => Step::Voice(event),
                event = next_network(&mut app.network) => Step::Net(event),
                Some(done) = app.tasks.join_next() => match done {
                    Ok(done) => Step::Done(done),
                    Err(error) if error.is_cancelled() => continue, // login cancelado
                    Err(error) => {
                        tracing::error!(%error, "uma tarefa falhou");
                        continue;
                    }
                },
                Some(report) = screen_rx.recv() => Step::Screen(report),
                Some(status) = game_rx.recv() => Step::Game(status),
                () = sleep_until(app.screens.ghost_due().unwrap_or_else(Instant::now)),
                    if app.screens.ghost_due().is_some() => Step::GhostScreen,
                _ = diagnostics.tick(), if !app.clients.is_empty() => Step::Diagnostics,
                () = sleep_until(app.settings_dirty_at.unwrap_or_else(Instant::now)),
                    if app.settings_dirty_at.is_some() => Step::Save,
                _ = update_check.tick(), if update_configured => Step::CheckUpdate,
                () = sleep_until(app.installer.as_ref().map_or_else(Instant::now, |i| i.1)),
                    if app.installer.is_some() => Step::InstallNow,
                _ = tokio::signal::ctrl_c() => Step::Interrupted,
            };
            match step {
                Step::Ipc(input) => app.on_ipc(input),
                Step::Tray(command) => app.on_tray(command),
                Step::Voice(event) => app.on_voice(event),
                Step::Net(event) => app.on_network(event),
                Step::Done(done) => app.on_done(done),
                Step::Screen(report) => app.on_screen(report),
                Step::Game(status) => {
                    app.game = status.clone();
                    app.broadcast(&IpcEvent::GameChanged(status));
                }
                Step::GhostScreen => app.stop_ghost_screen(),
                Step::Diagnostics => app.send_diagnostics(),
                Step::Save => app.save_settings(),
                Step::CheckUpdate => app.check_for_update(),
                Step::InstallNow => app.clients.clear(),
                Step::Interrupted => app.exit = Some(Exit::Quit),
            }
            app.update_screens();
            app.update_tray();
            if app.exit.is_none()
                && app.clients.is_empty()
                && let Some((installer, _)) = app.installer.take()
            {
                app.exit = Some(Exit::Install(installer));
            }
            if let Some(exit) = app.exit.take() {
                break exit;
            }
        };

        app.shut_down().await;
        ipc.abort();
        let _ = ipc.await; // o pipe só fica livre depois disto
        Ok(exit)
    }

    async fn shut_down(mut self) {
        self.save_settings();
        self.game_mode = None; // devolve as prioridades
        self.hotkeys = None;
        self.tray = None;
        self.notifier = None;
        let network = self.network.take();
        let leave = async {
            if let Some(mut network) = network {
                network.send(VoiceCommand::Leave);
                if timeout(SHUTDOWN_TIMEOUT, &mut network.task).await.is_err() {
                    network.task.abort();
                }
            }
        };
        // O instalador precisa do executável de tela livre.
        tokio::join!(leave, self.screens.shut_down());
    }

    // ----- Interface -----

    fn broadcast(&mut self, event: &IpcEvent) {
        if self.clients.is_empty() {
            return;
        }
        match encode_frame(event) {
            Ok(frame) => {
                let frame: Frame = frame.into();
                // Um cliente que parou de ler é desconectado ao perder o canal.
                self.clients
                    .retain(|_, c| c.frames.try_send(Arc::clone(&frame)).is_ok());
            }
            Err(error) => tracing::error!(%error, "evento não serializado"),
        }
    }

    fn error(&mut self, message: impl Into<String>) {
        self.broadcast(&IpcEvent::Error {
            message: message.into(),
        });
    }

    fn toast(&mut self, level: ToastLevel, message: impl Into<String>) {
        self.broadcast(&IpcEvent::Toast {
            level,
            message: message.into(),
        });
    }

    fn snapshot(&self) -> DaemonSnapshot {
        DaemonSnapshot {
            account: self.account.as_ref().map(|a| {
                let profile = a.profile.clone();
                AccountInfo {
                    server_url: a.server_url.clone(),
                    user_id: profile.user_id,
                    display_name: profile.display_name,
                    bio: profile.bio,
                    avatar_id: profile.avatar_id,
                    role: profile.role,
                }
            }),
            login_in_progress: self.login.is_some(),
            connection: self.connection.clone(),
            participants: self.participants.clone(),
            voice: self.voice,
            screen: self.screens.state(),
            settings: self.settings.clone(),
            devices: self.devices.clone(),
            messages: self.messages.clone(),
            has_more: self.has_more,
            next_before_seq: self.next_before_seq,
            unread_count: self.unread_count(),
            last_read_seq: self.chat.last_read_seq,
            ui_state: self.chat.ui.clone(),
            update: self.update.clone(),
            access_requests: self.access_requests,
            game: self.game.clone(),
            game_launch: launch::is_on(),
        }
    }

    fn broadcast_snapshot(&mut self) {
        if !self.clients.is_empty() {
            let snapshot = Box::new(self.snapshot());
            self.broadcast(&IpcEvent::Snapshot(snapshot));
        }
    }

    fn on_ipc(&mut self, input: IpcInput) {
        match input {
            IpcInput::Connected {
                client,
                pid,
                frames,
            } => {
                let welcome = IpcWelcome {
                    ipc_version: IPC_PROTOCOL_VERSION,
                    daemon_version: self.version.to_string(),
                    snapshot: self.snapshot(),
                };
                let Ok(frame) = encode_frame(&welcome) else {
                    return tracing::error!("snapshot não serializado");
                };
                if frames.try_send(frame.into()).is_err() {
                    return; // já desconectou
                }
                if self.clients.is_empty() {
                    // Primeira amostra depois de um tempo sem medir.
                    let _ = self.meter.sample();
                    self.refresh_devices();
                }
                let connected = Client {
                    pid,
                    frames,
                    focused: false,
                };
                self.clients.insert(client, connected);
                self.engine.handle().set_monitored(true);
            }
            IpcInput::Command { client, command } => {
                let Some(sender) = self.clients.get_mut(&client) else {
                    return;
                };
                if let IpcCommand::SetWindowFocused(focused) = command {
                    sender.focused = focused;
                    if focused {
                        self.clear_notices();
                    }
                } else {
                    self.on_command(command);
                }
            }
            IpcInput::Disconnected { client } => {
                self.clients.remove(&client);
            }
        }
        if self.clients.is_empty() {
            self.engine.handle().set_monitored(false);
            // Sem janela aberta, ninguém conseguiria desligar o teste nem ver a
            // tela que estava nela.
            self.set_mic_test(false);
            self.screens.close_embedded();
        }
    }

    fn on_command(&mut self, command: IpcCommand) {
        match command {
            IpcCommand::LoginWithGoogle { server_url } => self.begin_login(server_url),
            IpcCommand::CancelLogin => {
                self.stop_login();
                self.broadcast_snapshot();
                self.auto_apply_update();
            }
            IpcCommand::Logout => self.log_out(),
            IpcCommand::UpdateProfile { display_name, bio } => {
                self.update_profile(display_name, bio);
            }
            IpcCommand::SetAvatar { image_path } => self.with_client(async move |client| {
                let result = upload_avatar(&client, image_path).await;
                TaskResult::ProfileChanged(result, "Foto atualizada")
            }),
            IpcCommand::RemoveAvatar => self.with_client(async move |client| {
                let result = client.delete_avatar().await.map_err(friendly);
                TaskResult::ProfileChanged(result, "Foto removida")
            }),
            IpcCommand::FetchAvatar { avatar_id } => self.fetch_media(avatar_id, true),
            IpcCommand::JoinVoice => self.set_in_voice(true),
            IpcCommand::LeaveVoice => self.set_in_voice(false),
            IpcCommand::SetMuted(muted) => {
                if muted != self.voice.muted {
                    self.toggle_mute();
                }
            }
            IpcCommand::SetDeafened(deafened) => {
                if deafened != self.voice.deafened {
                    self.toggle_deafen();
                }
            }
            IpcCommand::ToggleMuted => self.toggle_mute(),
            IpcCommand::ToggleDeafened => self.toggle_deafen(),
            IpcCommand::SetNoiseSuppression(enabled) => {
                self.change_audio(|s| s.noise_suppression = enabled);
            }
            IpcCommand::SetInputGain(gain) => self.change_audio(|s| s.input_gain = gain),
            IpcCommand::SetVadThreshold(value) => self.change_audio(|s| s.vad_threshold = value),
            IpcCommand::SetInputDevice(id) => self.change_audio(|s| s.input_device = id),
            IpcCommand::SetOutputDevice(id) => self.change_audio(|s| s.output_device = id),
            IpcCommand::RefreshDevices => self.refresh_devices(),
            IpcCommand::SetUserVolume { user_id, volume } => self.change_peers(|s| {
                s.user_volumes.insert(user_id, volume);
            }),
            IpcCommand::SetUserLocalMute { user_id, muted } => self.change_peers(|s| {
                if muted {
                    s.local_mutes.insert(user_id);
                } else {
                    s.local_mutes.remove(&user_id);
                }
            }),
            IpcCommand::SetMicTest(enabled) => self.set_mic_test(enabled),
            IpcCommand::SetHotkeys(hotkeys) => self.change_hotkeys(hotkeys),
            IpcCommand::SetMinimizeBehavior(behavior) => {
                self.settings.minimize_behavior = behavior;
                self.settings_changed();
            }
            IpcCommand::SetNotificationsEnabled(enabled) => {
                self.settings.notifications_enabled = enabled;
                self.settings_changed();
                if !enabled {
                    self.clear_notices();
                }
            }
            IpcCommand::SetGamePriority(enabled) => {
                self.settings.game_priority = enabled;
                self.settings_changed();
                if let Some(game_mode) = &self.game_mode {
                    game_mode.set_enabled(enabled);
                }
                self.broadcast_snapshot();
            }
            IpcCommand::RefreshGameLaunch => self.broadcast_snapshot(),
            // Pertence à conexão: tratado em `on_ipc`.
            IpcCommand::SetWindowFocused(_) => {}
            IpcCommand::LoadOlderMessages { before_seq, limit } => {
                let limit = limit.clamp(1, MAX_PAGE_SIZE);
                self.with_client(async move |client| {
                    TaskResult::OlderMessages(
                        client
                            .list_messages(before_seq, limit)
                            .await
                            .map_err(friendly),
                    )
                });
            }
            IpcCommand::SendMessage {
                body,
                reply_to,
                image_path,
                image_rgba_png,
            } => self.send_message(body, reply_to, image_path, image_rgba_png),
            IpcCommand::DeleteMessage { id } => self.with_client(async move |client| {
                let result = client.delete_message(&id).await.map_err(friendly);
                TaskResult::Deleted { id, result }
            }),
            IpcCommand::FetchMedia { media_id } => self.fetch_media(media_id, false),
            IpcCommand::SaveUiState(state) => {
                self.chat.ui = state;
                self.save_chat_state();
            }
            IpcCommand::MarkChatRead { last_seq } => {
                // Nunca além do que existe: esconderia mensagens futuras.
                let newest = self.messages.last().map_or(0, |m| m.seq);
                let last_seq = last_seq.min(newest);
                if last_seq > self.chat.last_read_seq {
                    self.chat.last_read_seq = last_seq;
                    self.save_chat_state();
                    self.clear_notices();
                }
            }
            IpcCommand::AdminListUsers => self.list_users(),
            IpcCommand::AdminRevokeUser { user_id } => self.with_client(async move |client| {
                TaskResult::Revoked(client.revoke_user(&user_id).await.map_err(friendly))
            }),
            IpcCommand::AdminRestoreUser { user_id } => self.with_client(async move |client| {
                TaskResult::Restored(client.restore_user(&user_id).await.map_err(friendly))
            }),
            IpcCommand::AdminApproveRequest { email } => self.with_client(async move |client| {
                let result = client.approve_request(&email).await.map_err(friendly);
                TaskResult::RequestAnswered(result, "Acesso liberado")
            }),
            IpcCommand::AdminRefuseRequest { email } => self.with_client(async move |client| {
                let result = client.refuse_request(&email).await.map_err(friendly);
                TaskResult::RequestAnswered(result, "Pedido removido")
            }),
            IpcCommand::ListScreenSources => self.screens.list(),
            IpcCommand::StartScreenShare { source_id } => {
                self.use_screens(|screens, access| screens.start_share(access, source_id));
            }
            IpcCommand::StopScreenShare => self.screens.stop_share(),
            IpcCommand::WatchScreen { user_id, adapter } => {
                self.watch_screen(&user_id, adapter);
            }
            IpcCommand::StopWatching { user_id } => self.screens.stop_watching(&user_id),
            IpcCommand::CheckForUpdate => self.check_for_update(),
            IpcCommand::ApplyUpdate => self.apply_update(),
            IpcCommand::ShutdownDaemon => self.exit = Some(Exit::Quit),
        }
    }

    // ----- Bandeja -----

    fn on_tray(&mut self, command: TrayCommand) {
        match command {
            TrayCommand::OpenUi => self.open_ui(),
            TrayCommand::ToggleVoice => self.set_in_voice(!self.voice.in_voice),
            TrayCommand::ToggleMute => self.toggle_mute(),
            TrayCommand::ToggleDeafen => self.toggle_deafen(),
            TrayCommand::Quit => self.exit = Some(Exit::Quit),
        }
    }

    fn open_ui(&mut self) {
        if !self.clients.is_empty() {
            for client in self.clients.values() {
                // O clique foi neste processo; sem isto o Windows só piscaria a
                // janela da interface na barra de tarefas.
                // SAFETY: aceita qualquer PID.
                let _ = unsafe { AllowSetForegroundWindow(client.pid) };
            }
            self.broadcast(&IpcEvent::FocusWindow);
            return;
        }
        if self
            .ui_launched_at
            .is_some_and(|at| at.elapsed() < UI_LAUNCH_DEBOUNCE)
        {
            return;
        }
        self.ui_launched_at = Some(Instant::now());
        let launched = std::env::current_exe()
            .map(|exe| exe.with_file_name(UI_EXE))
            .and_then(|exe| std::process::Command::new(exe).spawn());
        if let Err(error) = launched {
            tracing::error!(%error, "não foi possível abrir a interface");
        }
    }

    fn update_tray(&self) {
        if let Some(tray) = &self.tray {
            tray.set_state(TrayState {
                online: self.connection == ConnectionState::Connected,
                in_voice: self.voice.in_voice,
                muted: self.voice.muted,
                deafened: self.voice.deafened,
                unread: self.unread_count() > 0,
            });
        }
    }

    // ----- Avisos do Windows -----

    /// Só para mensagens ao vivo: o que chegou com o daemon desconectado
    /// aparece como não lido, sem uma leva de avisos ao reconectar.
    fn notify(&self, message: &ChatMessage) {
        let (Some(notifier), Some(account)) = (&self.notifier, &self.account) else {
            return;
        };
        let notice = Notice::new(
            message,
            &account.profile.user_id,
            self.settings.notifications_enabled,
            self.clients.values().any(|c| c.focused),
        );
        if let Some(notice) = notice {
            notifier.show(notice);
        }
    }

    fn clear_notices(&self) {
        if let Some(notifier) = &self.notifier {
            notifier.clear();
        }
    }

    // ----- Conta -----

    fn restore_account(&mut self) {
        match self.storage.load_credentials() {
            Ok(SavedAccount::Current(account)) => self.connect_account(account),
            Ok(SavedAccount::Outdated { server_url }) => {
                tracing::info!("credencial de convite descartada");
                self.remember_server(&server_url);
                if let Err(error) = self.storage.delete_credentials() {
                    tracing::error!(%error, "credencial antiga não apagada");
                }
                self.reset_chat_state();
            }
            Ok(SavedAccount::None) => {}
            Err(error) => {
                tracing::error!(%error, "credencial não carregada");
                // Um erro de leitura pode ser passageiro; este, não.
                if matches!(error, StorageError::Undecryptable) {
                    self.reset_chat_state();
                }
                self.connection = ConnectionState::Rejected {
                    reason: error.to_string(),
                };
            }
        }
    }

    fn connect_account(&mut self, account: StoredCredentials) {
        let token = Secret::new(account.token.clone());
        match SfuClient::new(&account.server_url, Some(token)) {
            Ok(client) => {
                self.epoch += 1;
                self.account = Some(account);
                self.connection = ConnectionState::Connecting;
                self.last_tx = (Instant::now(), 0);
                self.network = Some(Network::start(client, &self.engine));
            }
            Err(error) => {
                self.connection = ConnectionState::Rejected {
                    reason: error.to_string(),
                };
            }
        }
    }

    fn remember_server(&mut self, server_url: &str) {
        self.settings.last_server = Some(server_url.to_owned());
        self.settings_changed();
    }

    /// Abre o navegador e espera a volta dele numa task.
    fn begin_login(&mut self, server_url: String) {
        if self.account.is_some() {
            return self.error("saia da conta atual antes de entrar em outra");
        }
        if matches!(
            self.update.phase,
            UpdatePhase::Downloading | UpdatePhase::Restarting
        ) {
            return self.error("o programa está sendo atualizado; entre quando ele reabrir");
        }
        self.stop_login();
        let server_url = server_url.trim().to_owned();
        let client = match SfuClient::new(&server_url, None) {
            Ok(client) => client,
            Err(error) => {
                self.broadcast_snapshot();
                self.auto_apply_update();
                return self.error(friendly(error));
            }
        };
        self.remember_server(&server_url);
        // Um motivo de recusa anterior não diz respeito a este login.
        self.connection = ConnectionState::LoggedOut;
        self.login_attempts += 1;
        let (attempt, browser) = (self.login_attempts, self.browser);
        let task = self.spawn(async move {
            TaskResult::Login {
                attempt,
                server_url,
                result: login::sign_in(client, browser).await,
            }
        });
        self.login = Some((attempt, task));
        self.broadcast_snapshot();
    }

    /// Encerrar a task fecha a porta que esperava o navegador.
    fn stop_login(&mut self) {
        if let Some((_, task)) = self.login.take() {
            task.abort();
        }
    }

    fn on_login(
        &mut self,
        attempt: u64,
        server_url: String,
        result: Result<DesktopSession, LoginError>,
    ) {
        if self.login.as_ref().map(|(current, _)| *current) != Some(attempt) {
            // Cancelado quando já tinha terminado: a sessão não fica aberta.
            if let Ok(session) = result {
                tokio::spawn(end_session(server_url, session.token));
            }
            return;
        }
        self.login = None;
        // A pessoa está no navegador: traz a janela, menos se ela desistiu.
        let open_ui = !matches!(result, Err(LoginError::TimedOut | LoginError::Cancelled));
        match result {
            Ok(session) => self.finish_login(StoredCredentials {
                server_url,
                token: session.token.expose().to_owned(),
                profile: session.user,
            }),
            Err(error) => {
                // No estado, e não num aviso: a janela pode estar fechada.
                self.connection = ConnectionState::Rejected {
                    reason: match error {
                        LoginError::Api(error) => friendly(error),
                        error => error.to_string(),
                    },
                };
                self.broadcast_snapshot();
            }
        }
        if open_ui {
            self.open_ui();
        }
        self.auto_apply_update();
    }

    fn finish_login(&mut self, account: StoredCredentials) {
        if let Err(error) = self.storage.save_credentials(&account) {
            tracing::error!(%error, "credencial não gravada");
            self.toast(
                ToastLevel::Warning,
                format!("Você entrou, mas a conta não foi salva: {error}"),
            );
        }
        self.connect_account(account);
        self.broadcast_snapshot();
    }

    fn update_profile(&mut self, display_name: String, bio: String) {
        let (display_name, bio) = (display_name.trim().to_owned(), bio.trim().to_owned());
        // Como o servidor conta.
        let name_len = display_name.encode_utf16().count();
        if name_len == 0 || name_len > MAX_DISPLAY_NAME {
            return self.error("o nome deve ter de 1 a 32 caracteres");
        }
        if bio.encode_utf16().count() > MAX_BIO {
            return self.error("a bio deve ter até 190 caracteres");
        }
        self.with_client(async move |client| {
            let result = client.update_profile(&display_name, &bio).await;
            TaskResult::ProfileChanged(result.map_err(friendly), "Perfil atualizado")
        });
    }

    /// Guarda o perfil recebido. Devolve se algo mudou.
    fn set_profile(&mut self, profile: SelfProfile) -> bool {
        let Some(account) = &mut self.account else {
            return false;
        };
        if account.profile == profile {
            return false;
        }
        account.profile = profile;
        if let Err(error) = self.storage.save_credentials(account) {
            tracing::error!(%error, "perfil não gravado");
        }
        true
    }

    fn log_out(&mut self) {
        if let Some(account) = &self.account {
            let token = Secret::new(account.token.clone());
            let ended = end_session(account.server_url.clone(), token);
            self.spawn(async move { TaskResult::SessionEnded(ended.await) });
        }
        if let Err(error) = self.storage.delete_credentials() {
            self.error(format!("a credencial não pôde ser apagada: {error}"));
        }
        if let Some(network) = self.network.take() {
            // A task termina sozinha depois de avisar a sala.
            network.send(VoiceCommand::Leave);
        }
        self.engine.handle().set_network(None);
        self.epoch += 1;
        self.account = None;
        self.connection = ConnectionState::LoggedOut;
        self.participants.clear();
        self.access_requests = 0;
        self.messages.clear();
        self.has_more = false;
        self.next_before_seq = None;
        self.in_flight.clear();
        self.reset_chat_state();
        self.clear_notices();
        self.sync_peers();
        self.refresh_voice_state();
        self.broadcast_snapshot();
    }

    // ----- Rede -----

    fn on_network(&mut self, event: NetEvent) {
        match event {
            NetEvent::Message(message) => self.on_server_message(message),
            NetEvent::Status => self.on_status(),
            NetEvent::Ended(result) => {
                self.network = None;
                self.engine.handle().set_network(None);
                self.participants.clear();
                self.access_requests = 0;
                let reason = match result {
                    Ok(()) => "conexão encerrada".to_owned(),
                    Err(error) => error.to_string(),
                };
                tracing::warn!(reason, "conexão com o servidor encerrada");
                self.connection = ConnectionState::Rejected { reason };
                self.sync_peers();
                self.refresh_voice_state();
                self.broadcast_snapshot();
            }
        }
    }

    fn on_status(&mut self) {
        let Some(network) = &mut self.network else {
            return;
        };
        let ws_state = network.status.borrow_and_update().ws_state;
        let connection = match ws_state {
            WsState::Connecting => ConnectionState::Connecting,
            WsState::Connected => ConnectionState::Connected,
            WsState::Reconnecting => ConnectionState::Reconnecting,
        };
        if connection != self.connection {
            self.connection = connection;
            if ws_state == WsState::Connected {
                self.load_latest_messages();
                self.with_client(async move |client| TaskResult::Profile(client.profile().await));
            }
            self.broadcast_snapshot();
        }
        self.refresh_voice_state();
    }

    fn on_server_message(&mut self, message: ServerWsMessage) {
        match message {
            ServerWsMessage::Welcome { participants, .. }
            | ServerWsMessage::PresenceSnapshot { participants } => {
                self.set_participants(participants);
            }
            ServerWsMessage::ChatMessage { message } => {
                self.notify(&message);
                self.receive_message(message);
            }
            ServerWsMessage::ChatMessageDeleted { id } => self.message_deleted(id),
            // Repassado mesmo sem mudar: um pedido pode ter trocado de lugar com outro.
            ServerWsMessage::AccessRequests { count } => {
                self.access_requests = count;
                self.broadcast(&IpcEvent::AccessRequestCount(count));
            }
            // A saída em si chega pelo estado da voz, como em qualquer outra.
            ServerWsMessage::Error { code, .. } if code == voice_client::VOICE_REPLACED => {
                self.toast(
                    ToastLevel::Warning,
                    "Você entrou na chamada em outro computador.",
                );
            }
            // Presença e voz já chegam por `PresenceSnapshot`; os demais erros
            // dizem respeito à sessão de voz, que se recupera sozinha.
            ServerWsMessage::TrackPublished { .. }
            | ServerWsMessage::TrackRemoved { .. }
            | ServerWsMessage::Error { .. }
            | ServerWsMessage::Unknown => {}
        }
    }

    fn others_in_voice(&self) -> BTreeSet<&str> {
        let own = self.account.as_ref().map(|a| a.profile.user_id.as_str());
        self.participants
            .iter()
            .filter(|p| p.in_voice && Some(p.user_id.as_str()) != own)
            .map(|p| p.user_id.as_str())
            .collect()
    }

    fn set_participants(&mut self, participants: Vec<ParticipantState>) {
        if participants == self.participants {
            return;
        }
        let before: BTreeSet<String> = self
            .others_in_voice()
            .into_iter()
            .map(str::to_owned)
            .collect();
        self.participants = participants;
        if self.voice.in_voice {
            let after = self.others_in_voice();
            let joined = after.iter().any(|id| !before.contains(*id));
            let left = before.iter().any(|id| !after.contains(id.as_str()));
            for (happened, chime) in [(joined, Chime::PeerJoined), (left, Chime::PeerLeft)] {
                if happened {
                    self.engine.handle().play(chime);
                }
            }
        }
        self.sync_peers();
        let participants = self.participants.clone();
        self.broadcast(&IpcEvent::PresenceChanged(participants));
        // Editado em outro computador, ou com o papel trocado no servidor.
        let own = self.account.as_ref().and_then(|account| {
            let id = &account.profile.user_id;
            self.participants.iter().find(|p| p.user_id == *id)
        });
        if let Some(own) = own {
            let profile = SelfProfile {
                user_id: own.user_id.clone(),
                display_name: own.display_name.clone(),
                bio: own.bio.clone(),
                avatar_id: own.avatar_id.clone(),
                role: own.role,
            };
            if self.set_profile(profile) {
                self.broadcast_snapshot();
            }
        }
    }

    fn sync_peers(&self) {
        let peers = self
            .others_in_voice()
            .into_iter()
            .map(|id| Peer {
                user_id: id.to_owned(),
                volume: self.settings.user_volumes.get(id).copied().unwrap_or(1.0),
                muted: self.settings.local_mutes.contains(id),
            })
            .collect();
        self.engine.handle().set_peers(peers);
    }

    // ----- Voz -----

    /// Repetir o estado atual é inofensivo.
    fn set_in_voice(&mut self, in_voice: bool) {
        if self.network.is_none() {
            if in_voice {
                self.error("entre em uma conta antes de usar a voz");
            }
            return;
        }
        if in_voice {
            self.set_mic_test(false);
        }
        if let Some(network) = &self.network {
            network.send(if in_voice {
                VoiceCommand::JoinVoice
            } else {
                VoiceCommand::LeaveVoice
            });
        }
    }

    fn toggle_mute(&mut self) {
        self.engine.handle().toggle_mute();
        self.controls_changed();
    }

    fn toggle_deafen(&mut self) {
        self.engine.handle().toggle_deafen();
        self.controls_changed();
    }

    fn controls_changed(&mut self) {
        let controls = &self.engine.handle().controls;
        let (muted, deafened) = (controls.muted(), controls.deafened());
        if let Some(network) = &self.network {
            network.send(VoiceCommand::SetVoiceState { muted, deafened });
        }
        self.refresh_voice_state();
    }

    fn set_mic_test(&mut self, enabled: bool) {
        if enabled != self.voice.mic_test {
            self.voice.mic_test = enabled;
            self.engine.handle().set_mic_test(enabled);
            let voice = self.voice;
            self.broadcast(&IpcEvent::VoiceStateChanged(voice));
        }
    }

    /// Recalcula o estado de voz a partir de quem o conhece e avisa se mudou.
    fn refresh_voice_state(&mut self) {
        let (in_voice, connected) = self.network.as_ref().map_or((false, false), |n| {
            let status = n.status.borrow();
            (status.in_voice, status.stats.ice_connected)
        });
        let controls = &self.engine.handle().controls;
        let voice = LocalVoiceState {
            in_voice,
            connected,
            muted: controls.muted(),
            deafened: controls.deafened(),
            push_to_talk: self.settings.hotkeys.ptt.is_some() && self.hotkeys.is_some(),
            mic_test: self.voice.mic_test,
        };
        if voice != self.voice {
            if voice.in_voice != self.voice.in_voice {
                // O som vai antes: ao sair, é ele que mantém a saída aberta.
                self.engine.handle().play(if voice.in_voice {
                    Chime::SelfJoined
                } else {
                    Chime::SelfLeft
                });
                self.engine.handle().set_in_voice(voice.in_voice);
                self.peer_stats.clear();
            }
            self.voice = voice;
            self.broadcast(&IpcEvent::VoiceStateChanged(voice));
            // Uma atualização pode ter esperado o fim da chamada.
            self.auto_apply_update();
        }
    }

    // ----- Tela -----

    /// Chamado a cada passo do laço: qualquer mudança de chamada, conta ou
    /// presença chega aos processos de tela sem que alguém precise lembrar.
    fn update_screens(&mut self) {
        let own_id = self.account.as_ref().map(|a| a.profile.user_id.as_str());
        let online = self.connection == ConnectionState::Connected;
        self.screens
            .sync(self.voice, online, &self.participants, own_id);
        let screen = self.screens.state();
        if screen != self.screen {
            self.screen = screen.clone();
            self.broadcast(&IpcEvent::ScreenStateChanged(screen));
        }
    }

    fn stop_ghost_screen(&mut self) {
        if let Some(network) = &self.network {
            self.screens.stop_ghost(network.client.clone());
        }
    }

    fn use_screens(
        &mut self,
        action: impl FnOnce(&mut Screens, Access) -> Result<(), &'static str>,
    ) {
        let result = match &self.account {
            Some(account) => action(
                &mut self.screens,
                Access {
                    server_url: account.server_url.clone(),
                    token: account.token.clone(),
                },
            ),
            None => Err("Entre em uma conta antes de usar o compartilhamento de tela"),
        };
        if let Err(message) = result {
            self.toast(ToastLevel::Error, message);
        }
    }

    fn watch_screen(&mut self, user_id: &str, adapter: Option<i64>) {
        let person = self.participants.iter().find(|p| p.user_id == user_id);
        let Some(person) = person.cloned() else {
            return self.toast(ToastLevel::Error, "Esta pessoa não está mais na sala");
        };
        self.use_screens(|screens, access| screens.watch(access, &person, adapter));
    }

    fn on_screen(&mut self, report: Report) {
        match self.screens.on_report(report) {
            None => {}
            Some(Outcome::Sources(Ok(sources))) => {
                self.broadcast(&IpcEvent::ScreenSourcesLoaded(sources));
            }
            Some(Outcome::Sources(Err(message))) => {
                self.broadcast(&IpcEvent::ScreenSourcesFailed { message });
            }
            Some(Outcome::Info(message)) => self.toast(ToastLevel::Info, message),
            Some(Outcome::Problem(message)) => self.toast(ToastLevel::Error, message),
        }
    }

    fn on_voice(&mut self, event: VoiceEvent) {
        match event {
            VoiceEvent::ControlsChanged => self.controls_changed(),
            VoiceEvent::Levels {
                own_level,
                own_speaking,
                peers,
            } => {
                let own_id = self.account.as_ref().map(|a| a.profile.user_id.clone());
                let mut levels = vec![SpeakingLevel {
                    user_id: own_id.unwrap_or_default(),
                    level: own_level,
                    speaking: own_speaking,
                }];
                levels.extend(peers.into_iter().map(|(user_id, speaking)| SpeakingLevel {
                    level: self.engine.handle().peer_level(&user_id),
                    user_id,
                    speaking,
                }));
                self.broadcast(&IpcEvent::SpeakingLevels(levels));
            }
            VoiceEvent::PeerStats(stats) => self.peer_stats = stats,
            VoiceEvent::Stream { input, event } => {
                let level = match event {
                    StreamEvent::Started {
                        fallback: false, ..
                    } => return,
                    StreamEvent::PermissionDenied | StreamEvent::NoDevice => ToastLevel::Error,
                    _ => ToastLevel::Warning,
                };
                let side = if input { "Microfone" } else { "Saída" };
                self.toast(level, format!("{side}: {}", event.message()));
            }
        }
    }

    fn send_diagnostics(&mut self) {
        let Ok(usage) = self.meter.sample() else {
            return;
        };
        let status = self.network.as_ref().map(|n| n.status.borrow().clone());
        let status = status.unwrap_or_default();
        let now = Instant::now();
        let (since, sent) = std::mem::replace(&mut self.last_tx, (now, status.stats.tx_bytes));
        let seconds = (now - since).as_secs_f32().max(1e-3);
        let bits = status.stats.tx_bytes.saturating_sub(sent) as f32 * 8.0;
        let diagnostics = DaemonDiagnostics {
            private_mb: usage.private_bytes as f32 / (1024.0 * 1024.0),
            cpu_ms_per_s: usage.cpu_ms_per_s as f32,
            ice_connected: status.stats.ice_connected,
            ws_connected: self.connection == ConnectionState::Connected,
            tx_kbps: bits / 1_000.0 / seconds,
            rx_peers: status.rx_peers as u32,
            per_peer: self.peer_stats.clone(),
        };
        self.broadcast(&IpcEvent::Diagnostics(diagnostics));
    }

    // ----- Preferências -----

    fn settings_changed(&mut self) {
        sanitize(&mut self.settings);
        self.settings_dirty_at
            .get_or_insert_with(|| Instant::now() + SAVE_DELAY);
    }

    fn save_settings(&mut self) {
        if self.settings_dirty_at.take().is_some()
            && let Err(error) = self.storage.save_settings(&self.settings)
        {
            tracing::error!(%error, "preferências não gravadas");
            self.error(format!("as preferências não foram salvas: {error}"));
        }
    }

    fn change_audio(&mut self, change: impl FnOnce(&mut UserSettings)) {
        change(&mut self.settings);
        self.settings_changed();
        self.engine.handle().set_settings((&self.settings).into());
    }

    fn change_peers(&mut self, change: impl FnOnce(&mut UserSettings)) {
        change(&mut self.settings);
        self.settings_changed();
        self.sync_peers();
    }

    fn start_hotkeys(&mut self) -> anyhow::Result<()> {
        // O registro é do processo inteiro: o anterior precisa sair antes.
        self.hotkeys = None;
        let controls = &self.engine.handle().controls;
        controls.set_push_to_talk_mode(false);
        let settings = &self.settings.hotkeys;
        self.hotkeys = Hotkeys::start(settings, self.engine.handle(), self.voice_tx.clone())?;
        // Só depois do registro: sem a tecla, o modo PTT mutaria para sempre.
        controls.set_push_to_talk_mode(settings.ptt.is_some() && self.hotkeys.is_some());
        Ok(())
    }

    fn change_hotkeys(&mut self, mut hotkeys: HotkeySettings) {
        for binding in [&mut hotkeys.mute, &mut hotkeys.deafen, &mut hotkeys.ptt] {
            *binding = binding.take().filter(|text| !text.trim().is_empty());
        }
        let previous = std::mem::replace(&mut self.settings.hotkeys, hotkeys);
        match self.start_hotkeys() {
            Ok(()) => self.settings_changed(),
            Err(error) => {
                self.settings.hotkeys = previous;
                if let Err(error) = self.start_hotkeys() {
                    tracing::warn!(%error, "atalhos anteriores não restaurados");
                }
                self.error(error.to_string());
            }
        }
        self.refresh_voice_state();
        self.broadcast_snapshot();
    }

    fn refresh_devices(&mut self) {
        self.spawn_blocking(|| TaskResult::Devices(device_list().map_err(|e| e.to_string())));
    }

    // ----- Chat -----

    /// Rascunho e leitura pertencem à conta.
    fn reset_chat_state(&mut self) {
        self.chat = ChatState::default();
        self.save_chat_state();
    }

    fn save_chat_state(&mut self) {
        if let Err(error) = self.storage.save_chat_state(&self.chat) {
            tracing::error!(%error, "estado do chat não gravado");
        }
    }

    fn unread_count(&self) -> u32 {
        let own = self.account.as_ref().map(|a| a.profile.user_id.as_str());
        self.messages
            .iter()
            .filter(|m| {
                m.seq > self.chat.last_read_seq
                    && m.deleted_at.is_none()
                    && Some(m.user_id.as_str()) != own
            })
            .count() as u32
    }

    fn load_latest_messages(&mut self) {
        self.with_client(async move |client| {
            TaskResult::LatestMessages(
                client
                    .list_messages(None, PAGE_SIZE)
                    .await
                    .map_err(friendly),
            )
        });
    }

    /// Junta a página mais recente ao que já existe. Só substitui a lista se
    /// houver um buraco, para não tirar da interface o histórico já aberto.
    fn merge_latest(&mut self, page: MessagesPage) {
        if self.chat.last_read_seq == 0 {
            // Conta nova: o histórico anterior não conta como não lido.
            self.chat.last_read_seq = page.messages.last().map_or(0, |m| m.seq);
            self.save_chat_state();
        }
        let newest = self.messages.last().map(|m| m.seq);
        let contiguous = newest.is_some_and(|newest| {
            page.messages
                .first()
                .is_none_or(|first| first.seq <= newest + 1)
        });
        if contiguous {
            for message in page.messages {
                if message.deleted_at.is_some() {
                    let known = |m: &ChatMessage| m.id == message.id && m.deleted_at.is_none();
                    if self.messages.iter().any(known) {
                        self.message_deleted(message.id.clone());
                    }
                }
                self.receive_message(message);
            }
            return;
        }
        self.messages = page.messages.clone();
        self.has_more = page.has_more;
        self.next_before_seq = page.next_before_seq;
        self.broadcast(&IpcEvent::MessagesLoaded {
            messages: page.messages,
            has_more: page.has_more,
            next_before_seq: page.next_before_seq,
            prepend: false,
        });
    }

    /// A mesma mensagem pode chegar por HTTP e WebSocket, em qualquer ordem.
    fn receive_message(&mut self, message: ChatMessage) {
        let Err(index) = self.messages.binary_search_by_key(&message.seq, |m| m.seq) else {
            return;
        };
        // Mais antiga que tudo que está em cache: pertence ao histórico.
        if index == 0 && !self.messages.is_empty() {
            return;
        }
        self.messages.insert(index, message.clone());
        if self.messages.len() > CACHED_MESSAGES {
            self.messages.remove(0);
            self.has_more = true;
            self.next_before_seq = self.messages.first().map(|m| m.seq);
        }
        self.broadcast(&IpcEvent::MessageReceived(message));
    }

    fn message_deleted(&mut self, id: String) {
        if let Some(notifier) = &self.notifier {
            notifier.remove(&id);
        }
        if let Some(message) = self.messages.iter_mut().find(|m| m.id == id) {
            let now = std::time::UNIX_EPOCH.elapsed().unwrap_or_default();
            message.mark_deleted(now.as_millis() as i64);
        }
        self.broadcast(&IpcEvent::MessageDeleted { id });
    }

    fn send_message(
        &mut self,
        body: String,
        reply_to: Option<String>,
        image_path: Option<String>,
        image_png: Option<Vec<u8>>,
    ) {
        let has_image = image_path.is_some() || image_png.is_some();
        if body.trim().is_empty() && !has_image {
            return;
        }
        if body.chars().count() > MAX_MESSAGE_CHARS {
            return self.error("a mensagem passa de 4000 caracteres");
        }
        self.with_client(async move |client| {
            let send = async {
                let media_id = if has_image {
                    Some(upload_image(&client, image_path, image_png).await?)
                } else {
                    None
                };
                let request = SendMessageRequest {
                    body,
                    reply_to,
                    media_id,
                };
                client.send_message(&request).await.map_err(friendly)
            };
            TaskResult::Sent(send.await)
        });
    }

    /// Avatares dividem o cache e a resposta com as imagens do chat.
    fn fetch_media(&mut self, media_id: String, avatar: bool) {
        if self.network.is_none() || !self.in_flight.insert(media_id.clone()) {
            // Já em andamento: o resultado vai para todos os clientes.
            return;
        }
        let cache = self.cache.clone();
        self.with_client(async move |client| {
            let result = fetch_into_cache(&client, cache, &media_id, avatar).await;
            TaskResult::Media { media_id, result }
        });
    }

    // ----- Administração -----

    fn list_users(&mut self) {
        self.with_client(async move |client| {
            let lists = tokio::try_join!(client.list_access_requests(), client.list_admin_users());
            TaskResult::Users(lists.map_err(friendly))
        });
    }

    // ----- Atualização -----

    fn set_update_phase(&mut self, phase: UpdatePhase) {
        self.update.phase = phase;
        let update = self.update.clone();
        self.broadcast(&IpcEvent::UpdateStatus(update));
    }

    fn update_busy(&self) -> bool {
        matches!(
            self.update.phase,
            UpdatePhase::Checking | UpdatePhase::Downloading | UpdatePhase::Restarting
        )
    }

    fn check_for_update(&mut self) {
        if self.update_busy() {
            return;
        }
        self.set_update_phase(UpdatePhase::Checking);
        let (repo, version) = (self.settings.update_repo.clone(), self.version.clone());
        self.spawn(async move {
            let result = updater::check(&repo, &version).await;
            TaskResult::UpdateChecked(result.map(|u| u.map(|u| u.manifest.version)))
        });
    }

    fn apply_update(&mut self) {
        if self.update_busy() {
            return;
        }
        if self.login.is_some() {
            return self.error("conclua ou cancele o login antes de atualizar");
        }
        self.unattended = false;
        self.set_update_phase(UpdatePhase::Downloading);
        let (repo, version) = (self.settings.update_repo.clone(), self.version.clone());
        self.spawn(async move {
            // Consulta de novo: o que foi anunciado pode ter sido substituído.
            let download = async {
                let Some(update) = updater::check(&repo, &version).await? else {
                    return Ok(None);
                };
                let path = updater::download(&update, &updater::download_dir()).await?;
                Ok(Some((update.manifest.version, path)))
            };
            TaskResult::UpdateDownloaded(download.await)
        });
    }

    fn update_failed(&mut self, error: &UpdateError) {
        tracing::warn!(%error, "atualização não aplicada");
        self.set_update_phase(UpdatePhase::Failed {
            message: error.to_string(),
        });
    }

    fn on_update_checked(&mut self, result: Result<Option<Version>, UpdateError>) {
        match result {
            Ok(None) => self.up_to_date(),
            Ok(Some(version)) => {
                self.update.available_version = Some(version.to_string());
                self.set_update_phase(UpdatePhase::Available);
                self.auto_apply_update();
            }
            Err(error) => self.update_failed(&error),
        }
    }

    /// Sozinho, só com a janela aberta (o instalador a reabre) e sem derrubar
    /// uma chamada nem um login. Se esta versão já foi tentada e não vingou,
    /// insistir entraria em laço: fica o botão.
    fn auto_apply_update(&mut self) {
        if self.auto_update
            && self.update.phase == UpdatePhase::Available
            && !self.clients.is_empty()
            && !self.voice.in_voice
            && self.login.is_none()
            && self.storage.update_attempt() != self.update.available_version
        {
            self.apply_update();
            self.unattended = true;
        }
    }

    fn on_update_downloaded(&mut self, result: Result<Option<(Version, PathBuf)>, UpdateError>) {
        match result {
            Ok(None) => self.up_to_date(),
            Ok(Some((version, installer))) => {
                let version = version.to_string();
                if self.unattended && self.voice.in_voice {
                    // A chamada começou durante o download: fica para a saída dela.
                    self.update.available_version = Some(version);
                    return self.set_update_phase(UpdatePhase::Available);
                }
                if let Err(error) = self.storage.save_update_attempt(&version) {
                    return self.update_failed(&error.into());
                }
                self.update.available_version = Some(version);
                self.installer = Some((installer, Instant::now() + UI_CLOSE_TIMEOUT));
                self.set_update_phase(UpdatePhase::Restarting);
            }
            Err(error) => self.update_failed(&error),
        }
    }

    fn up_to_date(&mut self) {
        self.update.available_version = None;
        self.set_update_phase(UpdatePhase::UpToDate);
    }

    // ----- Tasks -----

    fn spawn(&mut self, work: impl Future<Output = TaskResult> + Send + 'static) -> AbortHandle {
        let epoch = self.epoch;
        self.tasks.spawn(async move {
            Done {
                epoch,
                result: work.await,
            }
        })
    }

    fn spawn_blocking(&mut self, work: impl FnOnce() -> TaskResult + Send + 'static) {
        let epoch = self.epoch;
        self.tasks.spawn_blocking(move || Done {
            epoch,
            result: work(),
        });
    }

    /// Roda `work` com o cliente HTTP da conta, ou avisa que não há conta.
    fn with_client<F, Fut>(&mut self, work: F)
    where
        F: FnOnce(SfuClient) -> Fut,
        Fut: Future<Output = TaskResult> + Send + 'static,
    {
        match &self.network {
            Some(network) => {
                let work = work(network.client.clone());
                self.spawn(work);
            }
            None => self.error("sem conexão com o servidor"),
        }
    }

    fn on_done(&mut self, Done { epoch, result }: Done) {
        let global = matches!(
            result,
            TaskResult::Login { .. }
                | TaskResult::SessionEnded(_)
                | TaskResult::Devices(_)
                | TaskResult::UpdateChecked(_)
                | TaskResult::UpdateDownloaded(_)
        );
        if epoch != self.epoch && !global {
            return; // de uma conta que já saiu
        }
        match result {
            TaskResult::Login {
                attempt,
                server_url,
                result,
            } => self.on_login(attempt, server_url, result),
            TaskResult::SessionEnded(true) => {}
            TaskResult::SessionEnded(false) => self.toast(
                ToastLevel::Warning,
                "Você saiu neste computador, mas a sessão não pôde ser encerrada no servidor",
            ),
            TaskResult::Profile(Ok(profile)) => {
                if self.set_profile(profile) {
                    self.broadcast_snapshot();
                }
            }
            // Ninguém pediu: vale o perfil salvo até a próxima conexão.
            TaskResult::Profile(Err(error)) => tracing::warn!(%error, "perfil não lido"),
            TaskResult::ProfileChanged(Ok(profile), message) => {
                self.set_profile(profile);
                self.broadcast_snapshot();
                self.toast(ToastLevel::Success, message);
            }
            TaskResult::LatestMessages(Ok(page)) => self.merge_latest(page),
            TaskResult::OlderMessages(Ok(page)) => self.broadcast(&IpcEvent::MessagesLoaded {
                messages: page.messages,
                has_more: page.has_more,
                next_before_seq: page.next_before_seq,
                prepend: true,
            }),
            TaskResult::Sent(Ok(message)) => self.receive_message(message),
            TaskResult::Deleted { id, result: Ok(()) } => self.message_deleted(id),
            TaskResult::Media { media_id, result } => {
                self.in_flight.remove(&media_id);
                self.broadcast(&match result {
                    Ok(media) => IpcEvent::MediaReady {
                        media_id,
                        local_path: media.path.to_string_lossy().into_owned(),
                        width: media.width,
                        height: media.height,
                    },
                    Err(message) => IpcEvent::MediaError { media_id, message },
                });
            }
            TaskResult::Users(Ok((requests, users))) => {
                self.broadcast(&IpcEvent::AccessRequestsLoaded(requests));
                self.broadcast(&IpcEvent::AdminUsersLoaded(users));
            }
            TaskResult::Revoked(Ok(())) => {
                self.toast(ToastLevel::Success, "Acesso revogado");
                self.list_users();
            }
            TaskResult::Restored(Ok(())) => {
                self.toast(ToastLevel::Success, "Acesso restaurado");
                self.list_users();
            }
            TaskResult::RequestAnswered(result, message) => {
                match result {
                    Ok(()) => self.toast(ToastLevel::Success, message),
                    Err(message) => self.error(message),
                }
                // Também na falha: outro administrador pode ter respondido antes.
                self.list_users();
            }
            TaskResult::Devices(Ok(devices)) => {
                self.devices = devices.clone();
                self.broadcast(&IpcEvent::DevicesUpdated(devices));
            }
            TaskResult::UpdateChecked(result) => self.on_update_checked(result),
            TaskResult::UpdateDownloaded(result) => self.on_update_downloaded(result),
            TaskResult::LatestMessages(Err(message))
            | TaskResult::OlderMessages(Err(message))
            | TaskResult::Sent(Err(message))
            | TaskResult::Deleted {
                result: Err(message),
                ..
            }
            | TaskResult::ProfileChanged(Err(message), _)
            | TaskResult::Users(Err(message))
            | TaskResult::Revoked(Err(message))
            | TaskResult::Restored(Err(message))
            | TaskResult::Devices(Err(message)) => self.error(message),
        }
    }
}

async fn next_network(network: &mut Option<Network>) -> NetEvent {
    match network {
        Some(network) => network.next().await,
        None => std::future::pending().await,
    }
}

async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, media::MediaError> + Send + 'static,
) -> Result<T, String> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|_| "falha interna ao tratar a imagem".to_owned())?
        .map_err(|error| error.to_string())
}

async fn upload_image(
    client: &SfuClient,
    path: Option<String>,
    png: Option<Vec<u8>>,
) -> Result<String, String> {
    let image = blocking(move || match (png, path) {
        (Some(png), _) => media::prepare_bytes(&png),
        (None, path) => media::prepare_file(&PathBuf::from(path.unwrap_or_default())),
    })
    .await?;
    client
        .upload_media(image.jpeg, media::UPLOAD_MIME, image.width, image.height)
        .await
        .map(|uploaded| uploaded.media_id)
        .map_err(friendly)
}

async fn upload_avatar(client: &SfuClient, path: String) -> Result<SelfProfile, String> {
    let image = blocking(move || media::prepare_avatar(&PathBuf::from(path))).await?;
    client
        .upload_avatar(image.jpeg, media::UPLOAD_MIME, image.width, image.height)
        .await
        .map_err(friendly)
}

/// Encerra a sessão no servidor. Devolve se ela não vale mais.
async fn end_session(server_url: String, token: Secret) -> bool {
    let Ok(client) = SfuClient::new(&server_url, Some(token)) else {
        return false;
    };
    match client.logout().await {
        Ok(()) => true,
        Err(error) if error.is_unauthorized() => true, // já tinha terminado
        Err(error) => {
            tracing::warn!(%error, "sessão não encerrada no servidor");
            false
        }
    }
}

async fn fetch_into_cache(
    client: &SfuClient,
    cache: MediaCache,
    media_id: &str,
    avatar: bool,
) -> Result<CachedMedia, String> {
    let (lookup, id) = (cache.clone(), media_id.to_owned());
    if let Some(hit) = blocking(move || lookup.get(&id)).await? {
        return Ok(hit);
    }
    let media = if avatar {
        client.download_avatar(media_id).await
    } else {
        client.download_media(media_id).await
    }
    .map_err(friendly)?;
    let id = media_id.to_owned();
    blocking(move || cache.insert(&id, &media)).await
}

/// Mensagem para a pessoa, sem jargão de protocolo.
fn friendly(error: ApiError) -> String {
    let ApiError::Status { code, .. } = &error else {
        return match error {
            ApiError::Transport(_) => "não foi possível falar com o servidor".into(),
            error => error.to_string(),
        };
    };
    match code.as_str() {
        "unauthorized" => "acesso recusado pelo servidor",
        "forbidden" => "você não tem permissão para isso",
        "revoked" => "seu acesso a este servidor foi revogado",
        // O tamanho já foi conferido antes do envio.
        "invalid_display_name" => "o nome tem caracteres não permitidos",
        "invalid_bio" => "a bio tem caracteres não permitidos",
        "cannot_revoke_admin" => "não é possível revogar um administrador",
        "request_not_found" => "este pedido de entrada não existe mais",
        "message_not_found" => "a mensagem não existe mais",
        "message_too_long" => "a mensagem é longa demais",
        "invalid_reply_to" => "a mensagem respondida não existe",
        "media_not_found" => "a imagem não está mais disponível",
        "media_too_large" => "a imagem é grande demais",
        _ => return error.to_string(),
    }
    .to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::voice_bridge::AudioSettings;

    /// Sem rede, sem som e com uma interface conectada.
    fn app(storage: Storage) -> (App, mpsc::Receiver<Frame>) {
        let (voice_tx, _) = mpsc::unbounded_channel();
        let settings = AudioSettings::from(&UserSettings::default());
        let engine = AudioEngine::start(AudioBackend::Null, settings, voice_tx.clone()).unwrap();
        let launcher = Launcher::installed(storage.root()).unwrap();
        let screens = Screens::new(launcher, mpsc::unbounded_channel().0);
        let mut app = App {
            cache: MediaCache::new(storage.media_cache_dir()),
            chat: storage.load_chat_state(),
            storage,
            version: Version::new(1, 0, 0),
            engine,
            voice_tx,
            hotkeys: None,
            tray: None,
            notifier: None,
            clients: HashMap::new(),
            network: None,
            account: None,
            epoch: 0,
            login: None,
            login_attempts: 0,
            browser: |_| Ok(()),
            connection: ConnectionState::LoggedOut,
            participants: Vec::new(),
            access_requests: 0,
            voice: LocalVoiceState::default(),
            screens,
            screen: LocalScreenState::default(),
            game_mode: None,
            game: GameStatus::default(),
            settings: UserSettings {
                update_repo: String::new(),
                ..UserSettings::default()
            },
            settings_dirty_at: None,
            devices: AudioDeviceList::default(),
            messages: Vec::new(),
            has_more: false,
            next_before_seq: None,
            update: UpdateInfo::default(),
            auto_update: true,
            unattended: false,
            installer: None,
            in_flight: InFlight::new(),
            peer_stats: Vec::new(),
            meter: ResourceMeter::new().unwrap(),
            last_tx: (Instant::now(), 0),
            ui_launched_at: None,
            tasks: JoinSet::new(),
            exit: None,
        };
        let (frames, events) = mpsc::channel(64);
        let client = Client {
            pid: 0,
            frames,
            focused: false,
        };
        app.clients.insert(1, client);
        (app, events)
    }

    #[tokio::test]
    async fn the_embedded_screen_closes_with_the_last_interface() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, _events) = app(Storage::at(dir.path().join("dados")).unwrap());
        app.clients.insert(
            2,
            Client {
                pid: 0,
                frames: mpsc::channel(64).0,
                focused: false,
            },
        );
        let voice = LocalVoiceState {
            in_voice: true,
            ..LocalVoiceState::default()
        };
        app.screens.sync(voice, true, &[], None);
        let person = |id: &str| {
            serde_json::from_value::<ParticipantState>(serde_json::json!({
                "user_id": id, "display_name": id, "bio": "", "avatar_id": null,
                "role": "user", "online": true, "in_voice": true, "muted": false,
                "deafened": false, "sfu_session_id": null, "track_name": null,
                "screen": {"session_id": "s", "started_at": 1},
            }))
            .unwrap()
        };
        for (id, adapter) in [("bia", Some(7)), ("caio", None)] {
            let access = Access {
                server_url: String::new(),
                token: String::new(),
            };
            app.screens.watch(access, &person(id), adapter).unwrap();
        }
        app.on_ipc(IpcInput::Disconnected { client: 1 });
        assert_eq!(app.screens.state().watching.len(), 2);
        app.on_ipc(IpcInput::Disconnected { client: 2 });
        let watching = app.screens.state().watching;
        assert_eq!(watching.len(), 1, "a janela separada continua");
        assert_eq!(watching[0].user_id, "caio");
    }

    #[tokio::test]
    async fn logging_out_clears_the_access_request_count() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, _events) = app(Storage::at(dir.path().join("dados")).unwrap());
        app.on_server_message(ServerWsMessage::AccessRequests { count: 2 });
        assert_eq!(app.snapshot().access_requests, 2);
        app.log_out();
        assert_eq!(app.snapshot().access_requests, 0);
    }

    #[tokio::test]
    async fn an_unattended_update_waits_for_the_call_to_end() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, _events) = app(Storage::at(dir.path().join("dados")).unwrap());
        let downloaded = || Ok(Some((Version::new(2, 0, 0), PathBuf::from("setup.exe"))));
        app.on_update_checked(Ok(Some(Version::new(2, 0, 0))));
        assert_eq!(app.update.phase, UpdatePhase::Downloading);

        app.voice.in_voice = true;
        app.on_update_downloaded(downloaded());
        assert_eq!(app.update.phase, UpdatePhase::Available);
        assert!(app.installer.is_none());

        // Sem rede, o estado recalculado é fora da chamada.
        app.refresh_voice_state();
        assert_eq!(app.update.phase, UpdatePhase::Downloading);

        // Pelo botão, a chamada não segura nada.
        app.update.phase = UpdatePhase::Available;
        app.voice.in_voice = true;
        app.apply_update();
        app.on_update_downloaded(downloaded());
        assert_eq!(app.update.phase, UpdatePhase::Restarting);
        assert!(app.installer.is_some());
    }
}
