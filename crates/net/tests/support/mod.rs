//! Worker + SFU falsos, com HTTP, WebSocket e UDP de verdade. Também usado pelos
//! testes do daemon.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use disgracord_net::discover_local_ip;
use disgracord_protocol::*;
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use str0m::change::{SdpAnswer, SdpOffer, SdpPendingOffer};
use str0m::media::{Direction, MediaKind, Mid};
use str0m::net::{Protocol, Receive};
use str0m::rtp::RtpWrite;
use str0m::{Candidate, Event, Input, Output, Rtc};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream, UdpSocket};
use tokio::sync::{broadcast, mpsc, oneshot};
use tokio_tungstenite::tungstenite::Message;

/// (sessão publicadora, seq, timestamp, payload)
type Forwarded = (String, u64, u32, Arc<[u8]>);

enum SfuCommand {
    Subscribe(Vec<RemoteTrackSpec>, oneshot::Sender<Option<Value>>),
    Renegotiate(String, oneshot::Sender<bool>),
    Close(Vec<String>),
}

struct Session {
    user: String,
    commands: mpsc::UnboundedSender<SfuCommand>,
}

#[derive(Default)]
pub struct State {
    next_id: u64,
    sessions: HashMap<String, Session>,
    /// usuário → (sessão, track, mudo)
    pub voices: BTreeMap<String, (String, String, bool)>,
    sockets: HashMap<u64, (String, mpsc::UnboundedSender<String>)>,
    /// A primeira inscrição de todas recebe erro por track com HTTP 200.
    injected_error: bool,
    /// usuário → token do login que está na voz
    owners: HashMap<String, String>,
    /// Publicações e saídas da voz, por token.
    pub publishes: Vec<String>,
    pub leaves: Vec<String>,
    /// Simula um `voice_replaced` que se perdeu.
    pub lose_replaced: bool,
    /// Logins sem rede, sem que nenhuma conexão deles seja fechada.
    pub offline: HashSet<String>,
    /// usuário → sessão da tela que ele compartilha
    pub screens: HashMap<String, String>,
    pub overlaps: u32,
}

impl State {
    fn id(&mut self) -> u64 {
        self.next_id += 1;
        self.next_id
    }

    fn participants(&self) -> Vec<ParticipantState> {
        self.voices
            .iter()
            .map(|(user, (session, track, muted))| ParticipantState {
                user_id: user.clone(),
                display_name: user.clone(),
                bio: String::new(),
                avatar_id: None,
                role: Role::User,
                online: true,
                in_voice: true,
                muted: *muted,
                deafened: false,
                sfu_session_id: Some(session.clone()),
                track_name: Some(track.clone()),
                screen: self.screens.get(user).map(|id| ScreenShare {
                    session_id: id.clone(),
                    started_at: 1,
                }),
            })
            .collect()
    }

    fn broadcast(&self, message: &ServerWsMessage) {
        let text = serde_json::to_string(message).unwrap();
        for (_, tx) in self.sockets.values() {
            let _ = tx.send(text.clone());
        }
    }

    fn owns_voice(&self, login: &str) -> bool {
        self.owners.get(user_of(login)).is_none_or(|o| o == login)
    }

    fn send_error(&self, login: &str, code: &str) {
        let error = ServerWsMessage::Error {
            code: code.into(),
            message: String::new(),
        };
        let text = serde_json::to_string(&error).unwrap();
        for (_, tx) in self.sockets.values().filter(|(l, _)| l == login) {
            let _ = tx.send(text.clone());
        }
    }

    fn register(&mut self, login: &str, session: &str, track: &str, muted: bool) {
        let user = user_of(login);
        let previous = self.owners.insert(user.to_owned(), login.to_owned());
        if let Some(previous) = previous.filter(|p| p != login && !self.lose_replaced) {
            self.send_error(&previous, "voice_replaced");
        }
        let new = (session.to_owned(), track.to_owned(), muted);
        if let Some((old, track_name, _)) = self.voices.insert(user.to_owned(), new)
            && old != session
        {
            self.broadcast(&ServerWsMessage::TrackRemoved {
                user_id: user.to_owned(),
                session_id: old,
                track_name,
            });
        }
        self.broadcast(&ServerWsMessage::TrackPublished {
            track: TrackRef {
                user_id: user.to_owned(),
                display_name: user.to_owned(),
                session_id: session.to_owned(),
                track_name: track.to_owned(),
                muted,
                deafened: false,
            },
        });
        self.broadcast(&ServerWsMessage::PresenceSnapshot {
            participants: self.participants(),
        });
    }
}

/// O token é o nome do usuário; `ana+2` é outro login da mesma conta.
fn user_of(login: &str) -> &str {
    login.split('+').next().unwrap()
}

#[derive(Clone)]
pub struct Mock {
    pub state: Arc<Mutex<State>>,
    media: broadcast::Sender<Forwarded>,
}

impl Mock {
    pub async fn start() -> (Self, String) {
        let mock = Self {
            state: Arc::default(),
            media: broadcast::channel(1024).0,
        };
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = mock.clone();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                tokio::spawn(server.clone().serve(stream));
            }
        });
        (mock, url)
    }

    fn is_offline(&self, login: &str) -> bool {
        self.state.lock().unwrap().offline.contains(login)
    }

    async fn serve(self, mut stream: TcpStream) {
        let mut peek = [0; 16];
        let n = stream.peek(&mut peek).await.unwrap_or(0);
        if peek[..n].starts_with(b"GET /api/ws") {
            return self.serve_ws(stream).await;
        }
        let mut data = Vec::new();
        let (head, body) = loop {
            let mut chunk = [0; 4096];
            match stream.read(&mut chunk).await {
                Ok(n) if n > 0 => data.extend_from_slice(&chunk[..n]),
                _ => return,
            }
            let text = String::from_utf8_lossy(&data);
            let Some((head, body)) = text.split_once("\r\n\r\n") else {
                continue;
            };
            let length = header(head, "content-length").map_or(0, |v| v.parse().unwrap());
            if body.len() >= length {
                break (head.to_owned(), body.to_owned());
            }
        };
        let path = head.split(' ').nth(1).unwrap().to_owned();
        let user = header(&head, "authorization")
            .and_then(|v| v.strip_prefix("Bearer "))
            .unwrap_or_default();
        if self.is_offline(user) {
            return;
        }
        let (status, reply) = self.route(&path, user, &body).await;
        // Só o começo do login redireciona, como o Worker faz pelo navegador.
        let location = reply["location"]
            .as_str()
            .map_or(String::new(), |to| format!("location: {to}\r\n"));
        let reply = reply.to_string();
        let response = format!(
            "HTTP/1.1 {status} X\r\n{location}content-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{reply}",
            reply.len()
        );
        let _ = stream.write_all(response.as_bytes()).await;
    }

    /// O token de cada usuário é o próprio nome.
    async fn route(&self, path: &str, user: &str, body: &str) -> (u16, Value) {
        let session_of = |id: &str| {
            let state = self.state.lock().unwrap();
            let session = state.sessions.get(id)?;
            (session.user == user).then(|| session.commands.clone())
        };
        let not_owned = (403, json!({"error": "session_not_owned"}));
        let profile = |user: &str| {
            json!({"user_id": user, "display_name": user, "bio": "", "avatar_id": null,
                   "role": "user"})
        };
        match path {
            _ if user == "intruso" => (401, json!({"error": "unauthorized"})),
            _ if path.starts_with("/desktop/login?") => {
                let query = |name: &str| {
                    let (_, value) = path.split_once(&format!("{name}=")).unwrap();
                    value.split('&').next().unwrap().to_owned()
                };
                let (port, state) = (query("port"), query("state"));
                let to = format!("http://127.0.0.1:{port}/callback?code=c&state={state}");
                (302, json!({ "location": to }))
            }
            "/desktop/token" => (200, json!({"token": "ana", "user": profile("ana")})),
            "/api/me" => (200, profile(user_of(user))),
            "/health" => (
                200,
                json!({"ok": true, "protocol_version": PROTOCOL_VERSION}),
            ),
            "/api/sfu/publish" => {
                let req: PublishTrackRequest = serde_json::from_str(body).unwrap();
                let id = format!("sess{}", self.state.lock().unwrap().id());
                let (answer, commands) = self.spawn_session(id.clone(), user, &req.offer.sdp).await;
                let mut state = self.state.lock().unwrap();
                let user = user.to_owned();
                state.sessions.insert(
                    id.clone(),
                    Session {
                        user: user.clone(),
                        commands,
                    },
                );
                state.publishes.push(user.clone());
                state.register(&user, &id, &req.track_name, req.muted);
                let answer = json!({"type": "answer", "sdp": answer});
                (
                    200,
                    json!({"session_id": id, "track_name": req.track_name, "answer": answer}),
                )
            }
            "/api/sfu/subscribe" => {
                let req: SubscribeTracksRequest = serde_json::from_str(body).unwrap();
                let Some(commands) = session_of(&req.session_id) else {
                    return not_owned;
                };
                if !std::mem::replace(&mut self.state.lock().unwrap().injected_error, true) {
                    let failed: Vec<_> = req
                        .tracks
                        .iter()
                        .map(|_| {
                            json!({
                                "publisher_session_id": "", "track_name": "", "mid": null,
                                "error_code": "not_found_track_error", "error_description": null,
                            })
                        })
                        .collect();
                    return (
                        200,
                        json!({"requires_immediate_renegotiation": false, "offer": null, "tracks": failed}),
                    );
                }
                let (tx, rx) = oneshot::channel();
                let _ = commands.send(SfuCommand::Subscribe(req.tracks, tx));
                match rx.await.ok().flatten() {
                    Some(reply) => (200, reply),
                    None => self.overlap(),
                }
            }
            "/api/sfu/renegotiate" => {
                let req: RenegotiateRequest = serde_json::from_str(body).unwrap();
                let Some(commands) = session_of(&req.session_id) else {
                    return not_owned;
                };
                // Janela em que uma operação concorrente seria flagrada.
                tokio::time::sleep(Duration::from_millis(50)).await;
                let (tx, rx) = oneshot::channel();
                let _ = commands.send(SfuCommand::Renegotiate(req.answer.sdp, tx));
                match rx.await {
                    Ok(true) => (200, json!({"ok": true})),
                    _ => self.overlap(),
                }
            }
            "/api/sfu/tracks/close" => {
                let req: CloseTracksRequest = serde_json::from_str(body).unwrap();
                assert!(req.force);
                let Some(commands) = session_of(&req.session_id) else {
                    return not_owned;
                };
                let _ = commands.send(SfuCommand::Close(req.mids));
                (200, json!({"ok": true}))
            }
            _ => (404, json!({"error": "not_found"})),
        }
    }

    fn overlap(&self) -> (u16, Value) {
        self.state.lock().unwrap().overlaps += 1;
        (502, json!({"error": "sfu_upstream_error"}))
    }

    #[allow(clippy::result_large_err)] // assinatura imposta por accept_hdr_async
    async fn serve_ws(self, stream: TcpStream) {
        use tokio_tungstenite::tungstenite::handshake::server::{Request, Response};
        let mut user = String::new();
        let callback = |request: &Request, response: Response| {
            let value = request.headers()["authorization"].to_str().unwrap();
            user = value.strip_prefix("Bearer ").unwrap().to_owned();
            Ok(response)
        };
        let Ok(mut ws) = tokio_tungstenite::accept_hdr_async(stream, callback).await else {
            return;
        };
        if self.is_offline(&user) {
            return;
        }
        let (tx, mut rx) = mpsc::unbounded_channel();
        let id = {
            let mut state = self.state.lock().unwrap();
            let id = state.id();
            state.sockets.insert(id, (user.clone(), tx));
            id
        };
        loop {
            let message = tokio::select! {
                Some(text) = rx.recv() => {
                    if self.is_offline(&user) {
                        continue;
                    }
                    let _ = ws.send(Message::text(text)).await;
                    continue;
                }
                message = ws.next() => message,
            };
            let Some(Ok(Message::Text(text))) = message else {
                break;
            };
            if self.is_offline(&user) {
                continue;
            }
            let mut state = self.state.lock().unwrap();
            match serde_json::from_str(text.as_str()) {
                Ok(ClientWsMessage::Hello { .. }) => {
                    let welcome = ServerWsMessage::Welcome {
                        protocol_version: PROTOCOL_VERSION,
                        min_protocol_version: PROTOCOL_VERSION,
                        self_user_id: user_of(&user).to_owned(),
                        self_display_name: user_of(&user).to_owned(),
                        participants: state.participants(),
                    };
                    // Como o Worker: a presença chega antes do `Welcome`.
                    let presence = ServerWsMessage::PresenceSnapshot {
                        participants: state.participants(),
                    };
                    for message in [presence, welcome] {
                        let text = serde_json::to_string(&message).unwrap();
                        let _ = state.sockets[&id].1.send(text);
                    }
                }
                Ok(ClientWsMessage::VoiceState { muted, .. }) => {
                    if state.owns_voice(&user)
                        && let Some(voice) = state.voices.get_mut(user_of(&user))
                    {
                        voice.2 = muted;
                    }
                }
                Ok(ClientWsMessage::VoicePublished {
                    sfu_session_id,
                    track_name,
                    muted,
                    ..
                }) => {
                    if state.owns_voice(&user) {
                        state.register(&user, &sfu_session_id, &track_name, muted);
                    } else {
                        state.send_error(&user, "session_not_owned");
                    }
                }
                Ok(ClientWsMessage::VoiceLeave) => {
                    state.leaves.push(user.clone());
                    if state.owns_voice(&user)
                        && let Some((session_id, track_name, _)) =
                            state.voices.remove(user_of(&user))
                    {
                        state.owners.remove(user_of(&user));
                        state.broadcast(&ServerWsMessage::TrackRemoved {
                            user_id: user_of(&user).to_owned(),
                            session_id,
                            track_name,
                        });
                        state.broadcast(&ServerWsMessage::PresenceSnapshot {
                            participants: state.participants(),
                        });
                    }
                }
                Ok(ClientWsMessage::ChatSend { .. }) | Err(_) => {}
            }
        }
        self.state.lock().unwrap().sockets.remove(&id);
    }

    async fn spawn_session(
        &self,
        id: String,
        login: &str,
        offer: &str,
    ) -> (String, mpsc::UnboundedSender<SfuCommand>) {
        let socket = UdpSocket::bind((discover_local_ip().unwrap(), 0))
            .await
            .unwrap();
        let local = socket.local_addr().unwrap();
        let mut rtc = Rtc::builder()
            .set_rtp_mode(true)
            .set_ice_lite(true)
            .build(Instant::now());
        rtc.add_local_candidate(Candidate::host(local, "udp").unwrap());
        let offer = SdpOffer::from_sdp_string(offer).unwrap();
        let answer = rtc.sdp_api().accept_offer(offer).unwrap().to_sdp_string();
        let (commands, command_rx) = mpsc::unbounded_channel();
        let peer = SfuPeer {
            id,
            login: login.to_owned(),
            mock: self.clone(),
            rtc,
            socket,
            local,
            media: self.media.clone(),
            subscriptions: HashMap::new(),
            pending: None,
        };
        tokio::spawn(peer.run(command_rx, self.media.subscribe()));
        (answer, commands)
    }
}

fn header<'a>(head: &'a str, name: &str) -> Option<&'a str> {
    head.lines()
        .filter_map(|line| line.split_once(':'))
        .find(|(key, _)| key.eq_ignore_ascii_case(name))
        .map(|(_, value)| value.trim())
}

struct SfuPeer {
    id: String,
    login: String,
    mock: Mock,
    rtc: Rtc,
    socket: UdpSocket,
    local: SocketAddr,
    media: broadcast::Sender<Forwarded>,
    /// mid → sessão publicadora
    subscriptions: HashMap<Mid, String>,
    pending: Option<SdpPendingOffer>,
}

impl SfuPeer {
    async fn run(
        mut self,
        mut commands: mpsc::UnboundedReceiver<SfuCommand>,
        mut media: broadcast::Receiver<Forwarded>,
    ) {
        let mut buffer = vec![0; 2048];
        loop {
            let timeout = loop {
                match self.rtc.poll_output().unwrap() {
                    Output::Timeout(at) => break at,
                    Output::Transmit(t) => {
                        if !self.mock.is_offline(&self.login) {
                            let _ = self.socket.send_to(&t.contents, t.destination).await;
                        }
                    }
                    Output::Event(Event::RtpPacket(p)) => {
                        let packet = (self.id.clone(), *p.seq_no, p.header.timestamp, p.payload);
                        let _ = self.media.send(packet);
                    }
                    Output::Event(_) => {}
                }
            };
            if !self.rtc.is_alive() {
                return;
            }
            tokio::select! {
                () = tokio::time::sleep_until(timeout.into()) => {}
                received = self.socket.recv_from(&mut buffer) => {
                    if let Ok((n, source)) = received
                        && !self.mock.is_offline(&self.login)
                        && let Ok(r) = Receive::new(Protocol::Udp, source, self.local, &buffer[..n])
                    {
                        self.rtc.handle_input(Input::Receive(Instant::now(), r)).unwrap();
                        continue;
                    }
                }
                Some(command) = commands.recv() => self.command(command),
                Ok((publisher, seq, timestamp, payload)) = media.recv() => {
                    self.forward(&publisher, seq, timestamp, &payload);
                }
            }
            self.rtc
                .handle_input(Input::Timeout(Instant::now()))
                .unwrap();
        }
    }

    fn forward(&mut self, publisher: &str, seq: u64, timestamp: u32, payload: &Arc<[u8]>) {
        for (mid, source) in &self.subscriptions {
            if source != publisher {
                continue;
            }
            let Some(pt) = self
                .rtc
                .media(*mid)
                .and_then(|m| m.remote_pts().first().copied())
            else {
                continue;
            };
            if let Some(stream) = self.rtc.direct_api().stream_tx_by_mid(*mid, None) {
                stream.write_rtp(RtpWrite::new(
                    pt,
                    seq.into(),
                    timestamp,
                    Instant::now(),
                    payload.clone(),
                ));
            }
        }
    }

    fn command(&mut self, command: SfuCommand) {
        match command {
            SfuCommand::Subscribe(tracks, reply) => {
                if self.pending.is_some() {
                    let _ = reply.send(None);
                    return;
                }
                let mut api = self.rtc.sdp_api();
                let mut results = Vec::new();
                for track in tracks {
                    let mid =
                        api.add_media(MediaKind::Audio, Direction::SendOnly, None, None, None);
                    results.push(json!({
                        "publisher_session_id": track.publisher_session_id,
                        "track_name": track.track_name,
                        "mid": mid.to_string(), "error_code": null, "error_description": null,
                    }));
                    self.subscriptions.insert(mid, track.publisher_session_id);
                }
                let (offer, pending) = api.apply().unwrap();
                self.pending = Some(pending);
                let _ = reply.send(Some(json!({
                    "requires_immediate_renegotiation": true,
                    "offer": {"type": "offer", "sdp": offer.to_sdp_string()},
                    "tracks": results,
                })));
            }
            SfuCommand::Renegotiate(sdp, reply) => {
                let accepted = self.pending.take().is_some_and(|pending| {
                    let answer = SdpAnswer::from_sdp_string(&sdp).unwrap();
                    self.rtc.sdp_api().accept_answer(pending, answer).is_ok()
                });
                let _ = reply.send(accepted);
            }
            SfuCommand::Close(mids) => {
                self.subscriptions
                    .retain(|mid, _| !mids.contains(&mid.to_string()));
            }
        }
    }
}
