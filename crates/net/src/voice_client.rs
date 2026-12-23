//! Conexão completa com a sala: presença sempre ativa e mídia sob demanda, com
//! reconexões independentes.

use std::collections::BTreeMap;
use std::future::{Future, pending};
use std::pin::Pin;
use std::time::{Duration, Instant};

use disgracord_protocol::{ClientWsMessage, RemoteTrackSpec, ServerWsMessage};
use tokio::sync::{mpsc, watch};
use tokio::time::{MissedTickBehavior, interval, sleep};

use crate::negotiation::backoff;
use crate::rtc_session::{
    AudioSource, RtcSession, SessionError, SessionEvent, SessionWake, TRACK_NAME,
};
use crate::sfu_client::SfuClient;
use crate::signaling::{Signaling, WsEvent};
use crate::{EncodedAudioFrame, IncomingRtp, IncomingSink, SessionStats};

const STATUS_INTERVAL: Duration = Duration::from_millis(200);
/// Sessão que durou isso é considerada estável e zera o backoff.
const STABLE_SESSION: Duration = Duration::from_secs(30);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VoiceCommand {
    SetMuted(bool),
    SetVoiceState {
        muted: bool,
        deafened: bool,
    },
    /// Publica o microfone e passa a ouvir a sala.
    JoinVoice,
    /// Sai da voz e continua online no chat.
    LeaveVoice,
    /// Diagnóstico: derruba só o WebSocket.
    DropWebSocket,
    /// Destrói a sessão SFU, republica e reinscreve.
    ReconnectSfu,
    /// Encerra tudo.
    Leave,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum WsState {
    #[default]
    Connecting,
    Connected,
    Reconnecting,
}

#[derive(Clone, Debug, Default)]
pub struct VoiceStatus {
    pub stats: SessionStats,
    pub ws_state: WsState,
    pub in_voice: bool,
    pub muted: bool,
    pub deafened: bool,
    /// Peers cujo áudio chegou nos últimos segundos.
    pub rx_peers: usize,
}

#[derive(Debug, thiserror::Error)]
pub enum VoiceError {
    #[error("cliente sem token de acesso")]
    MissingToken,
    #[error("sinalização encerrada: {0}")]
    Signaling(String),
    #[error("token recusado pelo servidor")]
    Unauthorized,
}

/// Ligação com a engine de áudio.
pub struct AudioPorts {
    pub outgoing: mpsc::Receiver<EncodedAudioFrame>,
    pub incoming: IncomingSink,
}

#[derive(Default)]
pub struct ClientOptions {
    /// Já entra na voz, sem esperar [`VoiceCommand::JoinVoice`].
    pub join_voice: bool,
    pub muted: bool,
    pub deafened: bool,
    /// Sem portas de áudio, envia silêncio sintético e descarta o que recebe.
    pub audio: Option<AudioPorts>,
    /// Recebe uma cópia de toda mensagem do servidor.
    pub messages: Option<mpsc::UnboundedSender<ServerWsMessage>>,
}

type Connecting = Pin<Box<dyn Future<Output = Result<Box<RtcSession>, SessionError>> + Send>>;

struct VoiceClient {
    client: SfuClient,
    signaling: Signaling,
    status: VoiceStatus,
    had_ws: bool,
    self_user_id: Option<String>,
    /// Última track conhecida de cada participante. Mantida durante quedas do WS.
    remote: BTreeMap<String, RemoteTrackSpec>,
    session: Option<Box<RtcSession>>,
    connecting: Option<Connecting>,
    connected_at: Option<Instant>,
    had_session: bool,
    attempt: u32,
    audio: Option<AudioPorts>,
    messages: Option<mpsc::UnboundedSender<ServerWsMessage>>,
}

/// Entra na voz com áudio sintético; ver [`run_with`].
pub async fn run(
    client: SfuClient,
    muted: bool,
    commands: mpsc::Receiver<VoiceCommand>,
    status: watch::Sender<VoiceStatus>,
) -> Result<(), VoiceError> {
    let options = ClientOptions {
        join_voice: true,
        muted,
        ..ClientOptions::default()
    };
    run_with(client, options, commands, status).await
}

/// Conecta à sala e permanece até `Leave`, o fechamento de `commands` ou erro fatal.
pub async fn run_with(
    client: SfuClient,
    options: ClientOptions,
    mut commands: mpsc::Receiver<VoiceCommand>,
    status: watch::Sender<VoiceStatus>,
) -> Result<(), VoiceError> {
    let token = client.token().cloned().ok_or(VoiceError::MissingToken)?;
    let mut voice = VoiceClient {
        signaling: Signaling::spawn(client.websocket_url(), token),
        client,
        status: VoiceStatus {
            in_voice: options.join_voice,
            muted: options.muted,
            deafened: options.deafened,
            ..VoiceStatus::default()
        },
        had_ws: false,
        self_user_id: None,
        remote: BTreeMap::new(),
        session: None,
        connecting: None,
        connected_at: None,
        had_session: false,
        attempt: 0,
        audio: options.audio,
        messages: options.messages,
    };
    if options.join_voice {
        voice.start_connecting(Duration::ZERO);
    }
    let result = voice.drive(&mut commands, &status).await;
    voice.leave().await;
    status.send_replace(voice_status_after_leave(&status));
    result
}

fn voice_status_after_leave(status: &watch::Sender<VoiceStatus>) -> VoiceStatus {
    let mut last = status.borrow().clone();
    last.in_voice = false;
    last.stats.ice_connected = false;
    last.rx_peers = 0;
    last
}

enum Step {
    Command(Option<VoiceCommand>),
    Ws(Option<WsEvent>),
    Session(SessionWake),
    Connected(Result<Box<RtcSession>, SessionError>),
    Audio(EncodedAudioFrame),
    Publish,
}

impl VoiceClient {
    async fn drive(
        &mut self,
        commands: &mut mpsc::Receiver<VoiceCommand>,
        status: &watch::Sender<VoiceStatus>,
    ) -> Result<(), VoiceError> {
        let mut status_tick = interval(STATUS_INTERVAL);
        status_tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
        loop {
            // Só esperas cancel-safe aqui; o trabalho acontece fora do select.
            let step = tokio::select! {
                command = commands.recv() => Step::Command(command),
                event = self.signaling.next_event() => Step::Ws(event),
                wake = wait_session(&mut self.session) => Step::Session(wake),
                result = wait_connecting(&mut self.connecting) => Step::Connected(result),
                frame = wait_audio(&mut self.audio) => Step::Audio(frame),
                // Fora da voz só o que muda é publicado: zero wakeups ociosos.
                _ = status_tick.tick(), if self.status.in_voice => Step::Publish,
            };
            let publish_now = matches!(step, Step::Command(_) | Step::Ws(_));
            match step {
                Step::Command(Some(VoiceCommand::Leave) | None) => {
                    status.send_replace(self.snapshot());
                    return Ok(());
                }
                Step::Command(Some(command)) => self.handle_command(command).await,
                Step::Ws(Some(event)) => self.handle_ws(event).await?,
                Step::Ws(None) => {
                    return Err(VoiceError::Signaling("task encerrada".into()));
                }
                Step::Session(wake) => self.handle_wake(wake).await,
                Step::Connected(result) => self.handle_connected(result)?,
                Step::Audio(frame) => self.send_audio(&frame).await,
                Step::Publish => {
                    status.send_replace(self.snapshot());
                }
            }
            if publish_now {
                status.send_replace(self.snapshot());
            }
        }
    }

    fn snapshot(&self) -> VoiceStatus {
        VoiceStatus {
            rx_peers: self.session.as_ref().map_or(0, |s| s.active_peers()),
            ..self.status.clone()
        }
    }

    async fn handle_command(&mut self, command: VoiceCommand) {
        match command {
            VoiceCommand::SetMuted(muted) => self.set_voice_state(muted, self.status.deafened),
            VoiceCommand::SetVoiceState { muted, deafened } => {
                self.set_voice_state(muted, deafened);
            }
            VoiceCommand::JoinVoice => {
                if !self.status.in_voice {
                    self.status.in_voice = true;
                    self.attempt = 0;
                    self.start_connecting(Duration::ZERO);
                }
            }
            VoiceCommand::LeaveVoice => {
                if self.status.in_voice {
                    self.status.in_voice = false;
                    // Se o WebSocket estiver fora, o próximo `Welcome` resolve.
                    self.signaling.send(ClientWsMessage::VoiceLeave);
                    self.connecting = None;
                    self.destroy_session().await;
                }
            }
            VoiceCommand::DropWebSocket => self.signaling.drop_connection(),
            VoiceCommand::ReconnectSfu => {
                if self.status.in_voice {
                    self.destroy_session().await;
                    self.start_connecting(Duration::ZERO);
                }
            }
            VoiceCommand::Leave => {}
        }
    }

    fn set_voice_state(&mut self, muted: bool, deafened: bool) {
        self.status.muted = muted;
        self.status.deafened = deafened;
        if let Some(session) = &mut self.session {
            session.set_speaking(!muted);
        }
        if self.status.in_voice {
            self.signaling
                .send(ClientWsMessage::VoiceState { muted, deafened });
        }
    }

    async fn send_audio(&mut self, frame: &EncodedAudioFrame) {
        let Some(session) = &mut self.session else {
            return;
        };
        if let Err(error) = session.send_audio(frame, &mut self.status.stats).await {
            tracing::warn!(%error, "falha ao enviar áudio; recriando sessão SFU");
            self.destroy_session().await;
            self.schedule_retry();
        }
    }

    /// Entrega à engine o que chegou, já com o autor de cada pacote.
    fn deliver_audio(&mut self) {
        let (Some(session), Some(audio)) = (&mut self.session, &self.audio) else {
            return;
        };
        for packet in session.take_received() {
            let mid = packet.mid.to_string();
            // Consulta o estado atual da inscrição: um `mid` nunca fica
            // associado a quem já saiu ou trocou de sessão.
            let Some((session_id, track_name)) = session.track_of_mid(&mid) else {
                continue;
            };
            let author = self.remote.iter().find(|(_, spec)| {
                spec.publisher_session_id == session_id && spec.track_name == track_name
            });
            if let Some((user_id, _)) = author {
                (audio.incoming)(IncomingRtp {
                    user_id: user_id.clone(),
                    mid,
                    seq: packet.seq,
                    timestamp: packet.timestamp,
                    payload: packet.payload,
                    arrival: packet.arrival,
                });
            }
        }
    }

    async fn handle_ws(&mut self, event: WsEvent) -> Result<(), VoiceError> {
        match event {
            WsEvent::Connected => {
                if self.had_ws {
                    self.status.stats.ws_reconnects += 1;
                }
                self.had_ws = true;
                self.status.ws_state = WsState::Connected;
                self.announce();
            }
            WsEvent::Disconnected => self.status.ws_state = WsState::Reconnecting,
            WsEvent::Fatal(reason) => return Err(VoiceError::Signaling(reason)),
            WsEvent::Message(message) => {
                if let Some(messages) = &self.messages {
                    let _ = messages.send(message.clone());
                }
                // O servidor esqueceu a sessão (WebSocket fora por tempo demais).
                let lost = matches!(&message, ServerWsMessage::Error { code, .. }
                    if code == "session_not_owned");
                self.handle_message(message);
                if lost && self.session.is_some() {
                    self.destroy_session().await;
                    self.schedule_retry();
                }
            }
        }
        Ok(())
    }

    fn handle_message(&mut self, message: ServerWsMessage) {
        let participants = match message {
            ServerWsMessage::Welcome {
                self_user_id,
                participants,
                ..
            } => {
                self.self_user_id = Some(self_user_id);
                participants
            }
            ServerWsMessage::PresenceSnapshot { participants } => participants,
            ServerWsMessage::TrackPublished { track } => {
                let spec = RemoteTrackSpec {
                    publisher_session_id: track.session_id,
                    track_name: track.track_name,
                };
                self.remote.insert(track.user_id, spec.clone());
                self.sync_remote();
                if let Some(session) = &mut self.session {
                    session.retry_track_now(&spec);
                }
                return;
            }
            ServerWsMessage::TrackRemoved {
                user_id,
                session_id,
                track_name,
            } => {
                // Pode se referir a uma sessão já substituída.
                if self.remote.get(&user_id).is_some_and(|spec| {
                    spec.publisher_session_id == session_id && spec.track_name == track_name
                }) {
                    self.remote.remove(&user_id);
                    self.sync_remote();
                }
                return;
            }
            ServerWsMessage::Error { code, message } => {
                tracing::warn!(code, message, "erro do servidor");
                return;
            }
            ServerWsMessage::ChatMessage { .. }
            | ServerWsMessage::ChatMessageDeleted { .. }
            | ServerWsMessage::Unknown => return,
        };
        // Sobra de uma saída offline, de uma publicação cancelada no meio ou de um
        // processo que caiu: sem isto a sala nos veria na voz para sempre.
        if !self.status.in_voice
            && participants
                .iter()
                .any(|p| p.in_voice && Some(&p.user_id) == self.self_user_id.as_ref())
        {
            self.signaling.send(ClientWsMessage::VoiceLeave);
        }
        self.remote = participants
            .into_iter()
            .filter(|p| p.in_voice)
            .filter_map(|p| {
                let spec = RemoteTrackSpec {
                    publisher_session_id: p.sfu_session_id?,
                    track_name: p.track_name?,
                };
                Some((p.user_id, spec))
            })
            .collect();
        self.sync_remote();
    }

    fn sync_remote(&mut self) {
        // Sem `Welcome` não dá para saber qual das tracks é a nossa.
        let (Some(session), Some(self_id)) = (&mut self.session, &self.self_user_id) else {
            return;
        };
        let wanted: Vec<RemoteTrackSpec> = self
            .remote
            .iter()
            .filter(|(user_id, _)| *user_id != self_id)
            .map(|(_, spec)| spec.clone())
            .collect();
        session.set_remote_tracks(&wanted);
    }

    /// Informa sessão e mute atuais. Também recupera o registro no servidor se
    /// ele tiver expirado enquanto o WebSocket estava fora.
    fn announce(&self) {
        if let Some(session) = self.session.as_ref().filter(|s| s.is_connected()) {
            self.signaling.send(ClientWsMessage::VoicePublished {
                sfu_session_id: session.session_id().to_owned(),
                track_name: TRACK_NAME.to_owned(),
                muted: self.status.muted,
                deafened: self.status.deafened,
            });
        }
    }

    async fn handle_wake(&mut self, wake: SessionWake) {
        let Some(session) = &mut self.session else {
            return;
        };
        let event = session.process(wake, &mut self.status.stats).await;
        self.deliver_audio();
        match event {
            None => {}
            Some(SessionEvent::Connected) => {
                tracing::info!("sessão SFU conectada");
                self.connected_at = Some(Instant::now());
                self.announce();
            }
            Some(SessionEvent::NeedsReconnect(reason)) => {
                tracing::warn!(reason, "recriando sessão SFU");
                self.destroy_session().await;
                self.schedule_retry();
            }
        }
    }

    fn handle_connected(
        &mut self,
        result: Result<Box<RtcSession>, SessionError>,
    ) -> Result<(), VoiceError> {
        self.connecting = None;
        match result {
            Ok(mut session) => {
                if self.had_session {
                    self.status.stats.sfu_reconnects += 1;
                }
                self.had_session = true;
                // O mute pode ter mudado durante a publicação.
                session.set_speaking(!self.status.muted);
                self.session = Some(session);
                self.sync_remote();
            }
            Err(SessionError::Api(error)) if error.is_unauthorized() => {
                return Err(VoiceError::Unauthorized);
            }
            Err(error) => {
                tracing::warn!(%error, "falha ao criar sessão SFU");
                self.schedule_retry();
            }
        }
        Ok(())
    }

    fn schedule_retry(&mut self) {
        if self
            .connected_at
            .take()
            .is_some_and(|t| t.elapsed() > STABLE_SESSION)
        {
            self.attempt = 0;
        }
        let delay = backoff(self.attempt);
        self.attempt += 1;
        self.start_connecting(delay);
    }

    /// Substitui qualquer tentativa anterior ainda em andamento.
    fn start_connecting(&mut self, delay: Duration) {
        let client = self.client.clone();
        let (muted, deafened) = (self.status.muted, self.status.deafened);
        let source = if self.audio.is_some() {
            AudioSource::External
        } else {
            AudioSource::Synthetic
        };
        self.connecting = Some(Box::pin(async move {
            sleep(delay).await;
            RtcSession::connect(client, muted, deafened, source)
                .await
                .map(Box::new)
        }));
    }

    async fn destroy_session(&mut self) {
        if let Some(session) = self.session.take() {
            session.close(&mut self.status.stats).await;
        }
        // Os `mid` só têm sentido dentro de uma sessão.
        self.status.stats.rx_by_mid.clear();
    }

    async fn leave(mut self) {
        if self.status.in_voice {
            self.signaling.send(ClientWsMessage::VoiceLeave);
        }
        self.destroy_session().await;
        self.signaling.shutdown().await;
    }
}

async fn wait_audio(audio: &mut Option<AudioPorts>) -> EncodedAudioFrame {
    if let Some(audio) = audio
        && let Some(frame) = audio.outgoing.recv().await
    {
        return frame;
    }
    // Sem engine, ou ela encerrou: a sessão mantém a track viva sozinha.
    pending().await
}

async fn wait_session(session: &mut Option<Box<RtcSession>>) -> SessionWake {
    match session {
        Some(session) => session.wait().await,
        None => pending().await,
    }
}

async fn wait_connecting(
    connecting: &mut Option<Connecting>,
) -> Result<Box<RtcSession>, SessionError> {
    match connecting {
        Some(connecting) => connecting.await,
        None => pending().await,
    }
}
