//! O executável real, controlado pelo Named Pipe como a interface fará.

mod harness;

use std::path::Path;
use std::sync::{Arc, Mutex};

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use disgracord_daemon::storage::{ChatState, Storage, protect};
use disgracord_protocol::ipc::{ConnectionState, IpcCommand, IpcEvent, UiState};
use disgracord_protocol::{AccessRequest, ChatMessage, PROTOCOL_VERSION, Role, ServerWsMessage};
use futures_util::{SinkExt, StreamExt};
use harness::{Daemon, send, until};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{broadcast, watch};
use tokio_tungstenite::tungstenite::Message;

const TOKEN: &str = "token-da-ana";
const CODE: &str = "codigo-de-uso-unico";
const MEDIA_ID: &str = "midia-de-teste-0001";
const AVATAR_ID: &str = "avatar-de-teste-0001";

fn error_text(event: IpcEvent) -> Option<String> {
    match event {
        IpcEvent::Error { message } => Some(message),
        _ => None,
    }
}

fn message(event: IpcEvent) -> Option<ChatMessage> {
    match event {
        IpcEvent::MessageReceived(message) => Some(message),
        _ => None,
    }
}

#[tokio::test]
async fn single_instance_settings_and_clean_shutdown() {
    let home = tempfile::tempdir().unwrap();
    let mut daemon = Daemon::start(home.path(), "basic", false);
    let (mut client, welcome) = daemon.connect().await;
    assert_eq!(welcome.snapshot.account, None);
    assert_eq!(welcome.snapshot.connection, ConnectionState::LoggedOut);

    // Uma segunda instância sai sem erro e sem atrapalhar a primeira.
    let profile = format!("it-basic-{}", std::process::id());
    let mut second = Daemon::command(home.path(), &profile).spawn().unwrap();
    let status = tokio::task::spawn_blocking(move || second.wait().unwrap())
        .await
        .unwrap();
    assert!(status.success());

    send(&mut client, IpcCommand::JoinVoice).await;
    assert!(
        until(&mut client, "erro sem conta", error_text)
            .await
            .contains("conta")
    );
    send(
        &mut client,
        IpcCommand::LoginWithGoogle {
            server_url: "http://voz.example".into(),
        },
    )
    .await;
    until(&mut client, "servidor sem https", error_text).await;

    send(&mut client, IpcCommand::SetInputGain(1.5)).await;
    send(&mut client, IpcCommand::SetWindowFocused(true)).await;
    send(&mut client, IpcCommand::SetNotificationsEnabled(false)).await;
    send(&mut client, IpcCommand::SetVadThreshold(f32::MAX)).await;
    send(
        &mut client,
        IpcCommand::SetUserVolume {
            user_id: "u_1".into(),
            volume: 0.25,
        },
    )
    .await;
    let diagnostics = until(&mut client, "diagnóstico a 1 Hz", |event| match event {
        IpcEvent::Diagnostics(d) => Some(d),
        _ => None,
    })
    .await;
    assert!(diagnostics.private_mb > 0.5 && !diagnostics.ws_connected);

    send(&mut client, IpcCommand::ShutdownDaemon).await;
    assert!(daemon.exit().await.success());

    let daemon = Daemon::start(home.path(), "basic", false);
    let settings = daemon.connect().await.1.snapshot.settings;
    assert_eq!((settings.input_gain, settings.vad_threshold), (1.5, 1.0));
    assert_eq!(settings.user_volumes["u_1"], 0.25);
    assert!(!settings.notifications_enabled);
}

fn png(width: u32, height: u32) -> Vec<u8> {
    let image = image::RgbImage::from_fn(width, height, |x, y| {
        image::Rgb([(x / 16) as u8, (y / 16) as u8, 40])
    });
    let mut out = std::io::Cursor::new(Vec::new());
    image.write_to(&mut out, image::ImageFormat::Png).unwrap();
    out.into_inner()
}

#[tokio::test]
async fn login_chat_image_and_session_survive_a_restart() {
    let (mock, url) = Mock::start().await;
    let home = tempfile::tempdir().unwrap();
    let mut daemon = Daemon::start(home.path(), "chat", false);
    let (mut client, _) = daemon.connect().await;

    // Um login cancelado fecha a porta, e o seguinte funciona.
    let server_url = url.clone();
    send(&mut client, IpcCommand::LoginWithGoogle { server_url }).await;
    let abandoned = daemon.login_url().await;
    send(&mut client, IpcCommand::CancelLogin).await;
    until(&mut client, "cancelar", |event| match event {
        IpcEvent::Snapshot(s) if !s.login_in_progress => Some(()),
        _ => None,
    })
    .await;
    assert!(reqwest::get(abandoned).await.is_err());
    let snapshot = daemon.sign_in(&mut client, &url).await;
    assert_eq!(snapshot.settings.last_server.as_ref(), Some(&url));
    let account = snapshot.account.unwrap();
    assert_eq!((&*account.display_name, account.role), ("Ana", Role::Admin));

    // Perfil: nome, bio e foto, com a foto de volta pelo cache.
    let edit = IpcCommand::UpdateProfile {
        display_name: " Ana Clara ".into(),
        bio: "oi".into(),
    };
    send(&mut client, edit).await;
    let photo = home.path().join("foto.png");
    std::fs::write(&photo, png(900, 600)).unwrap();
    let image_path = photo.to_string_lossy().into_owned();
    send(&mut client, IpcCommand::SetAvatar { image_path }).await;
    let account = until(&mut client, "perfil", |event| match event {
        IpcEvent::Snapshot(s) => s
            .account
            .filter(|a| a.avatar_id.is_some() && !a.bio.is_empty()),
        _ => None,
    })
    .await;
    assert_eq!((&*account.display_name, &*account.bio), ("Ana Clara", "oi"));
    let avatar_id = account.avatar_id.clone().unwrap();
    send(&mut client, IpcCommand::FetchAvatar { avatar_id }).await;
    let size = until(&mut client, "avatar", |event| match event {
        IpcEvent::MediaReady {
            media_id,
            width,
            height,
            ..
        } if media_id == AVATAR_ID => Some((width, height)),
        _ => None,
    })
    .await;
    assert_eq!(size, (512, 512));

    // Texto, resposta com imagem colada, e a imagem de volta pelo cache.
    send(
        &mut client,
        IpcCommand::SendMessage {
            body: "olá".into(),
            reply_to: None,
            image_path: None,
            image_rgba_png: None,
        },
    )
    .await;
    let first = until(&mut client, "mensagem", message).await;
    assert_eq!((&*first.body, &first.user_id), ("olá", &account.user_id));
    send(
        &mut client,
        IpcCommand::SendMessage {
            body: String::new(),
            reply_to: Some(first.id.clone()),
            image_path: None,
            image_rgba_png: Some(png(3000, 1500)),
        },
    )
    .await;
    let second = until(&mut client, "imagem", message).await;
    assert_eq!(second.reply_to.as_ref(), Some(&first.id));
    assert_eq!(
        (second.media_width, second.media_height),
        (Some(2560), Some(1280))
    );
    assert_eq!(second.media_mime.as_deref(), Some("image/jpeg"));
    let media_id = second.media_id.clone().unwrap();
    send(&mut client, IpcCommand::FetchMedia { media_id }).await;
    let (path, width) = until(&mut client, "mídia", |event| match event {
        IpcEvent::MediaReady {
            local_path, width, ..
        } => Some((local_path, width)),
        _ => None,
    })
    .await;
    assert_eq!(width, 2560);
    assert!(Path::new(&path).starts_with(home.path()));
    assert!(Path::new(&path).is_file());

    send(
        &mut client,
        IpcCommand::DeleteMessage {
            id: first.id.clone(),
        },
    )
    .await;
    let deleted = until(&mut client, "deleção", |event| match event {
        IpcEvent::MessageDeleted { id } => Some(id),
        _ => None,
    })
    .await;
    assert_eq!(deleted, first.id);

    send(&mut client, IpcCommand::AdminListUsers).await;
    let users = until(&mut client, "usuários", |event| match event {
        IpcEvent::AdminUsersLoaded(users) => Some(users),
        _ => None,
    })
    .await;
    assert_eq!(users[0].user_id, account.user_id);
    let older = IpcCommand::LoadOlderMessages {
        before_seq: Some(second.seq),
        limit: 1,
    };
    send(&mut client, older).await;
    let page = until(&mut client, "histórico", |event| match event {
        IpcEvent::MessagesLoaded {
            messages,
            prepend: true,
            ..
        } => Some(messages),
        _ => None,
    })
    .await;
    assert_eq!(page.len(), 1);
    assert!(page[0].seq == first.seq && page[0].deleted_at.is_some());

    let ui_state = UiState {
        draft_text: "rascunho".into(),
        reply_to: Some(second.id.clone()),
        scroll_anchor_seq: Some(second.seq),
    };
    send(&mut client, IpcCommand::SaveUiState(ui_state.clone())).await;
    send(&mut client, IpcCommand::ShutdownDaemon).await;
    assert!(daemon.exit().await.success());

    // O token só existe cifrado, e nada sensível foi para o log.
    let data = home
        .path()
        .join(format!("Disgracord-it-chat-{}", std::process::id()));
    let log = std::fs::read_to_string(data.join("daemon.log")).unwrap();
    for secret in [TOKEN, CODE, "Bearer", "verifier", "state="] {
        assert!(!log.contains(secret), "vazou {secret}: {log}");
    }
    assert!(data.join("credentials.dpapi").exists());

    // Reinicia já conectado, com rascunho e histórico.
    let mut daemon = Daemon::start(home.path(), "chat", false);
    let (mut client, welcome) = daemon.connect().await;
    assert_eq!(welcome.snapshot.account, Some(account));
    assert_eq!(welcome.snapshot.ui_state, ui_state);
    if welcome.snapshot.messages.is_empty() {
        let messages = until(&mut client, "histórico recente", |event| match event {
            IpcEvent::MessagesLoaded {
                messages,
                prepend: false,
                ..
            } => Some(messages),
            _ => None,
        })
        .await;
        assert!(messages.iter().any(|m| m.id == second.id));
    }

    send(&mut client, IpcCommand::Logout).await;
    let snapshot = until(&mut client, "sair", |event| match event {
        IpcEvent::Snapshot(s) if s.account.is_none() => Some(s),
        _ => None,
    })
    .await;
    assert!(snapshot.messages.is_empty() && snapshot.ui_state == UiState::default());
    assert!(!data.join("credentials.dpapi").exists());
    // Em segundo plano, para não prender quem sai.
    let mut logged_out = mock.logged_out.subscribe();
    let ended = logged_out.wait_for(|ended| *ended);
    tokio::time::timeout(std::time::Duration::from_secs(5), ended)
        .await
        .expect("a sessão não foi encerrada no servidor")
        .unwrap();
    send(&mut client, IpcCommand::ShutdownDaemon).await;
    assert!(daemon.exit().await.success());
}

#[tokio::test]
async fn access_requests_are_listed_approved_and_refused() {
    let (mock, url) = Mock::start().await;
    let request = |name: &str| AccessRequest {
        email: format!("{name}@example.com"),
        name: name.into(),
        requested_at: 1,
        approved_at: None,
    };
    mock.requests
        .lock()
        .unwrap()
        .extend([request("bia"), request("caio")]);
    let home = tempfile::tempdir().unwrap();
    let mut daemon = Daemon::start(home.path(), "requests", false);
    let (mut client, _) = daemon.connect().await;
    daemon.sign_in(&mut client, &url).await;
    let count = |wanted: u32| {
        move |event| match event {
            IpcEvent::AccessRequestCount(count) if count == wanted => Some(()),
            _ => None,
        }
    };
    let loaded = |event| match event {
        IpcEvent::AccessRequestsLoaded(requests) => Some(requests),
        _ => None,
    };
    let toast = |event| match event {
        IpcEvent::Toast { message, .. } => Some(message),
        _ => None,
    };
    mock.emit_requests();
    until(&mut client, "contador", count(2)).await;
    send(&mut client, IpcCommand::AdminListUsers).await;
    assert_eq!(until(&mut client, "pedidos", loaded).await.len(), 2);

    // Cada resposta avisa e traz a lista nova, sem outro pedido da interface.
    let email = request("bia").email;
    send(&mut client, IpcCommand::AdminApproveRequest { email }).await;
    let message = until(&mut client, "aprovar", toast).await;
    assert_eq!(message, "Acesso liberado");
    let requests = until(&mut client, "lista", loaded).await;
    assert_eq!(requests[0].approved_at, Some(2));

    let email = request("caio").email;
    let refuse = IpcCommand::AdminRefuseRequest { email };
    send(&mut client, refuse.clone()).await;
    let message = until(&mut client, "recusar", toast).await;
    assert_eq!(message, "Pedido recusado");
    assert_eq!(until(&mut client, "lista", loaded).await.len(), 1);

    send(&mut client, refuse).await;
    let message = until(&mut client, "pedido já respondido", error_text).await;
    assert!(message.contains("não existe mais"), "{message}");
    until(&mut client, "lista", loaded).await;
}

#[tokio::test]
async fn a_failed_login_is_still_explained_when_the_window_reopens() {
    let (_mock, url) = Mock::start().await;
    let home = tempfile::tempdir().unwrap();
    let mut daemon = Daemon::start(home.path(), "failed", false);
    let (mut client, _) = daemon.connect().await;
    let server_url = url.clone();
    send(&mut client, IpcCommand::LoginWithGoogle { server_url }).await;
    let login = reqwest::Url::parse(&daemon.login_url().await).unwrap();
    drop(client);

    let query = |name: &str| login.query_pairs().find(|(k, _)| k == name).unwrap().1;
    let (port, state) = (query("port"), query("state"));
    // Um cancelamento: as outras falhas abririam a interface.
    let back = format!("http://127.0.0.1:{port}/callback?error=access_denied&state={state}");
    reqwest::get(back).await.unwrap();

    let (mut client, welcome) = daemon.connect().await;
    let mut snapshot = welcome.snapshot;
    if snapshot.login_in_progress {
        snapshot = until(&mut client, "fim do login", |event| match event {
            IpcEvent::Snapshot(s) if !s.login_in_progress => Some(*s),
            _ => None,
        })
        .await;
    }
    let reason = "login cancelado".to_owned();
    assert_eq!(snapshot.connection, ConnectionState::Rejected { reason });
}

#[tokio::test]
async fn invite_era_account_leads_to_a_clean_sign_in_screen() {
    let home = tempfile::tempdir().unwrap();
    let folder = format!("Disgracord-it-old-{}", std::process::id());
    let storage = Storage::at(home.path().join(folder)).unwrap();
    let old = br#"{"server_url":"https://voz.example","user_id":"u_1","display_name":"Ana",
        "is_admin":true,"token":"antigo"}"#;
    let credentials = storage.root().join("credentials.dpapi");
    std::fs::write(&credentials, protect(old).unwrap()).unwrap();
    let chat = ChatState {
        ui: UiState {
            draft_text: "rascunho".into(),
            ..UiState::default()
        },
        last_read_seq: 9,
    };
    storage.save_chat_state(&chat).unwrap();

    let daemon = Daemon::start(home.path(), "old", false);
    let snapshot = daemon.connect().await.1.snapshot;
    assert_eq!(snapshot.account, None);
    assert_eq!(snapshot.connection, ConnectionState::LoggedOut);
    let server = snapshot.settings.last_server.as_deref();
    assert_eq!(server, Some("https://voz.example"));
    assert_eq!(
        (snapshot.ui_state, snapshot.last_read_seq),
        (UiState::default(), 0)
    );
    assert_eq!(storage.load_chat_state(), ChatState::default());
    assert!(!credentials.exists());
}

/// O mínimo do Worker: conta única, chat e uma mídia.
#[derive(Clone)]
struct Mock {
    messages: Arc<Mutex<Vec<ChatMessage>>>,
    media: Arc<Mutex<(Vec<u8>, u32, u32)>>,
    profile: Arc<Mutex<Value>>,
    avatar: Arc<Mutex<Vec<u8>>>,
    challenge: Arc<Mutex<String>>,
    requests: Arc<Mutex<Vec<AccessRequest>>>,
    logged_out: Arc<watch::Sender<bool>>,
    events: broadcast::Sender<String>,
}

impl Mock {
    async fn start() -> (Self, String) {
        let mock = Self {
            messages: Arc::default(),
            media: Arc::default(),
            profile: Arc::new(Mutex::new(json!({
                "user_id": "u_ana", "display_name": "Ana", "bio": "", "avatar_id": null,
                "role": "admin",
            }))),
            avatar: Arc::default(),
            challenge: Arc::default(),
            requests: Arc::default(),
            logged_out: Arc::default(),
            events: broadcast::channel(64).0,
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

    async fn serve(self, mut stream: TcpStream) {
        let mut peek = [0; 16];
        let n = stream.peek(&mut peek).await.unwrap_or(0);
        if peek[..n].starts_with(b"GET /api/ws") {
            return self.serve_ws(stream).await;
        }
        let mut data = Vec::new();
        let (head, body) = loop {
            let mut chunk = [0; 8192];
            match stream.read(&mut chunk).await {
                Ok(n) if n > 0 => data.extend_from_slice(&chunk[..n]),
                _ => return,
            }
            let Some(end) = data.windows(4).position(|w| w == b"\r\n\r\n") else {
                continue;
            };
            let head = String::from_utf8_lossy(&data[..end]).into_owned();
            let length = header(&head, "content-length").map_or(0, |v| v.parse().unwrap());
            if data.len() >= end + 4 + length {
                break (head, data[end + 4..].to_vec());
            }
        };
        let mut line = head.split(' ');
        let (method, path) = (line.next().unwrap(), line.next().unwrap());
        let (status, mime, reply) = if path.starts_with("/api/media/") {
            (200, "image/jpeg", self.media.lock().unwrap().0.clone())
        } else if path == format!("/api/avatars/{AVATAR_ID}") {
            (200, "image/jpeg", self.avatar.lock().unwrap().clone())
        } else {
            let (status, reply) = self.route(method, path, &head, body);
            (status, "application/json", reply.to_string().into_bytes())
        };
        let location = if path.starts_with("/desktop/login?") {
            format!("location: {}\r\n", self.browser_login(path))
        } else {
            String::new()
        };
        let response = format!(
            "HTTP/1.1 {status} X\r\n{location}content-type: {mime}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
            reply.len()
        );
        let _ = stream.write_all(response.as_bytes()).await;
        let _ = stream.write_all(&reply).await;
    }

    /// O Google aprovou: de volta ao daemon com o código.
    fn browser_login(&self, path: &str) -> String {
        let query = |name: &str| {
            let (_, value) = path.split_once(&format!("{name}=")).unwrap();
            value.split('&').next().unwrap().to_owned()
        };
        *self.challenge.lock().unwrap() = query("challenge");
        let (port, state) = (query("port"), query("state"));
        format!("http://127.0.0.1:{port}/callback?code={CODE}&state={state}")
    }

    fn route(&self, method: &str, path: &str, head: &str, body: Vec<u8>) -> (u16, Value) {
        let route = path.split('?').next().unwrap();
        match (method, route) {
            ("GET", "/health") => {
                return (
                    200,
                    json!({"ok": true, "protocol_version": PROTOCOL_VERSION}),
                );
            }
            ("GET", "/desktop/login") => return (302, json!({})),
            ("POST", "/desktop/token") => {
                let request: Value = serde_json::from_slice(&body).unwrap();
                let verifier = request["verifier"].as_str().unwrap();
                let proof = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier));
                return if request["code"] == CODE && proof == *self.challenge.lock().unwrap() {
                    let user = self.profile.lock().unwrap().clone();
                    (200, json!({"token": TOKEN, "user": user}))
                } else {
                    (400, json!({"error": "invalid_code"}))
                };
            }
            _ => {}
        }
        if header(head, "authorization") != Some(&format!("Bearer {TOKEN}")) {
            return (401, json!({"error": "unauthorized"}));
        }
        let mut profile = self.profile.lock().unwrap();
        let mut messages = self.messages.lock().unwrap();
        match (method, route) {
            ("GET", "/api/me") => (200, profile.clone()),
            ("PATCH", "/api/me") => {
                let change: Value = serde_json::from_slice(&body).unwrap();
                for field in ["display_name", "bio"] {
                    profile[field] = change[field].clone();
                }
                (200, profile.clone())
            }
            ("PUT", "/api/me/avatar") => {
                assert_eq!(header(head, "x-media-width"), Some("512"));
                *self.avatar.lock().unwrap() = body;
                profile["avatar_id"] = AVATAR_ID.into();
                (200, profile.clone())
            }
            ("POST", "/api/logout") => {
                self.logged_out.send_replace(true);
                (200, json!({"ok": true}))
            }
            ("GET", "/api/messages") => {
                let before = path.split("before_seq=").nth(1).map(|v| v.parse().unwrap());
                let page: Vec<_> = messages
                    .iter()
                    .filter(|m| before.is_none_or(|b: i64| m.seq < b))
                    .collect();
                (
                    200,
                    json!({"messages": page, "has_more": false, "next_before_seq": null}),
                )
            }
            ("POST", "/api/messages") => {
                let request: Value = serde_json::from_slice(&body).unwrap();
                let has_media = !request["media_id"].is_null();
                let (_, width, height) = *self.media.lock().unwrap();
                let seq = messages.len() as i64 + 1;
                let message: ChatMessage = serde_json::from_value(json!({
                    "id": format!("m_{seq}"), "seq": seq, "user_id": "u_ana",
                    "display_name": "Ana", "body": request["body"],
                    "reply_to": request["reply_to"], "media_id": request["media_id"],
                    "media_width": has_media.then_some(width),
                    "media_height": has_media.then_some(height),
                    "media_mime": has_media.then_some("image/jpeg"),
                    "created_at": 1, "deleted_at": null,
                }))
                .unwrap();
                messages.push(message.clone());
                self.emit(&ServerWsMessage::ChatMessage {
                    message: message.clone(),
                });
                (201, json!({ "message": message }))
            }
            ("DELETE", _) => {
                let id = route.strip_prefix("/api/messages/").unwrap();
                let found = messages.iter_mut().find(|m| m.id == id).unwrap();
                found.mark_deleted(2);
                self.emit(&ServerWsMessage::ChatMessageDeleted { id: id.into() });
                (200, json!({"ok": true}))
            }
            ("POST", "/api/media") => {
                let size = |name| header(head, name).unwrap().parse().unwrap();
                let (width, height): (u32, u32) = (size("x-media-width"), size("x-media-height"));
                let bytes = body.len();
                *self.media.lock().unwrap() = (body, width, height);
                (
                    201,
                    json!({"media_id": MEDIA_ID, "width": width, "height": height,
                           "mime": "image/jpeg", "size_bytes": bytes}),
                )
            }
            ("GET", "/api/admin/users") => (
                200,
                json!({"users": [{"user_id": "u_ana", "display_name": "Ana",
                       "email": "ana@example.com", "role": "admin", "avatar_id": null,
                       "created_at": 1, "revoked_at": null, "in_voice": false}]}),
            ),
            ("GET", "/api/admin/requests") => {
                (200, json!({"requests": *self.requests.lock().unwrap()}))
            }
            ("POST", "/api/admin/approve" | "/api/admin/refuse") => {
                let change: Value = serde_json::from_slice(&body).unwrap();
                let mut requests = self.requests.lock().unwrap();
                let Some(at) = requests.iter().position(|r| change["email"] == *r.email) else {
                    return (404, json!({"error": "request_not_found"}));
                };
                if route.ends_with("approve") {
                    requests[at].approved_at = Some(2);
                } else {
                    requests.remove(at);
                }
                (200, json!({"ok": true}))
            }
            _ => (404, json!({"error": "not_found"})),
        }
    }

    fn emit_requests(&self) {
        let count = self.requests.lock().unwrap().len() as u32;
        self.emit(&ServerWsMessage::AccessRequests { count });
    }

    fn emit(&self, message: &ServerWsMessage) {
        let _ = self.events.send(serde_json::to_string(message).unwrap());
    }

    async fn serve_ws(self, stream: TcpStream) {
        let mut events = self.events.subscribe();
        let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
        let welcome = ServerWsMessage::Welcome {
            protocol_version: PROTOCOL_VERSION,
            min_protocol_version: PROTOCOL_VERSION,
            self_user_id: "u_ana".into(),
            self_display_name: "Ana".into(),
            participants: Vec::new(),
        };
        let _ = ws
            .send(Message::text(serde_json::to_string(&welcome).unwrap()))
            .await;
        loop {
            tokio::select! {
                Ok(event) = events.recv() => {
                    let _ = ws.send(Message::text(event)).await;
                }
                incoming = ws.next() => {
                    if !matches!(incoming, Some(Ok(_))) {
                        return;
                    }
                }
            }
        }
    }
}

fn header<'a>(head: &'a str, name: &str) -> Option<&'a str> {
    head.lines()
        .filter_map(|line| line.split_once(':'))
        .find(|(key, _)| key.eq_ignore_ascii_case(name))
        .map(|(_, value)| value.trim())
}
