//! WebSocket de presença em task própria.
//!
//! A reconexão acontece aqui, sem tocar no laço UDP: a queda do socket (por
//! exemplo, num deploy do Worker) não interrompe a voz.

use std::time::Duration;

use disgracord_protocol::{ClientWsMessage, PROTOCOL_VERSION, ServerWsMessage};
use futures_util::{SinkExt, StreamExt};
use tokio::net::TcpStream;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio::time::{Instant, MissedTickBehavior, interval_at, sleep, timeout};
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::{HeaderValue, header::AUTHORIZATION};
use tokio_tungstenite::tungstenite::{Error as WsError, Message};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async};

use crate::negotiation::backoff;
use crate::sfu_client::Secret;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const PING_INTERVAL: Duration = Duration::from_secs(20);
/// Mais de dois pings sem nenhuma resposta: conexão morta.
const IDLE_TIMEOUT: Duration = Duration::from_secs(50);
/// Com a voz parada pela queda da rede, a pessoa está esperando: por um tempo,
/// as tentativas ficam mais próximas.
const HURRY_DELAY: Duration = Duration::from_secs(2);
const HURRY: Duration = Duration::from_secs(120);
const CLOSE_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Debug)]
pub enum WsEvent {
    /// Socket aberto e `Hello` enviado.
    Connected,
    Message(ServerWsMessage),
    /// Caiu; a task já está tentando reconectar.
    Disconnected,
    /// Não adianta insistir (token inválido, acesso revogado, versão antiga).
    Fatal(String),
}

#[derive(Debug)]
enum WsCommand {
    Send(ClientWsMessage),
    Drop,
    Reconnect,
    Shutdown,
}

#[derive(Debug)]
pub struct Signaling {
    commands: mpsc::UnboundedSender<WsCommand>,
    events: mpsc::UnboundedReceiver<WsEvent>,
    task: JoinHandle<()>,
}

impl Signaling {
    pub fn spawn(url: String, token: Secret) -> Self {
        let (commands, command_rx) = mpsc::unbounded_channel();
        let (event_tx, events) = mpsc::unbounded_channel();
        let task = tokio::spawn(run(url, token, command_rx, event_tx));
        Self {
            commands,
            events,
            task,
        }
    }

    /// Descartada se o socket estiver fora: o estado é reenviado ao reconectar.
    pub fn send(&self, message: ClientWsMessage) {
        let _ = self.commands.send(WsCommand::Send(message));
    }

    /// Derruba o TCP sem handshake de close, simulando queda de rede.
    pub fn drop_connection(&self) {
        let _ = self.commands.send(WsCommand::Drop);
    }

    /// Troca o socket sem esperar que ele perceba a queda da rede. A primeira
    /// tentativa é imediata.
    pub fn reconnect_now(&self) {
        let _ = self.commands.send(WsCommand::Reconnect);
    }

    /// Cancel-safe. `None` depois que a task encerra.
    pub async fn next_event(&mut self) -> Option<WsEvent> {
        self.events.recv().await
    }

    /// Entrega o que já foi enfileirado, fecha o socket e espera a task.
    pub async fn shutdown(mut self) {
        let _ = self.commands.send(WsCommand::Shutdown);
        if timeout(CLOSE_TIMEOUT * 2, &mut self.task).await.is_err() {
            self.task.abort();
        }
    }
}

type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;

enum Ended {
    Lost,
    Replaced,
    Fatal(String),
    Shutdown,
}

async fn run(
    url: String,
    token: Secret,
    mut commands: mpsc::UnboundedReceiver<WsCommand>,
    events: mpsc::UnboundedSender<WsEvent>,
) {
    let mut attempt = 0;
    let mut hurry_until = Instant::now();
    loop {
        let connected = tokio::select! {
            result = connect(&url, &token) => result,
            () = wait_shutdown(&mut commands) => return,
        };
        let ended = match connected {
            Ok(socket) => {
                let _ = events.send(WsEvent::Connected);
                let started = Instant::now();
                let ended = serve(socket, &mut commands, &events).await;
                // Só zera o backoff se a conexão durou; evita martelar o servidor.
                if started.elapsed() > PING_INTERVAL {
                    attempt = 0;
                }
                let _ = events.send(WsEvent::Disconnected);
                ended
            }
            Err(ended) => ended,
        };
        match ended {
            Ended::Shutdown => return,
            Ended::Fatal(reason) => {
                let _ = events.send(WsEvent::Fatal(reason));
                return;
            }
            Ended::Replaced => {
                attempt = 0;
                hurry_until = Instant::now() + HURRY;
                continue;
            }
            Ended::Lost => {}
        }
        let mut delay = backoff(attempt);
        if Instant::now() < hurry_until {
            delay = delay.min(HURRY_DELAY);
        }
        attempt += 1;
        tracing::info!(
            delay_ms = delay.as_millis() as u64,
            "reconectando WebSocket"
        );
        tokio::select! {
            () = sleep(delay) => {}
            () = wait_shutdown(&mut commands) => return,
        }
    }
}

/// Descarta comandos enquanto offline; retorna quando for para encerrar.
async fn wait_shutdown(commands: &mut mpsc::UnboundedReceiver<WsCommand>) {
    while !matches!(commands.recv().await, None | Some(WsCommand::Shutdown)) {}
}

async fn connect(url: &str, token: &Secret) -> Result<Socket, Ended> {
    let mut request = url
        .into_client_request()
        .map_err(|_| Ended::Fatal("URL de WebSocket inválida".into()))?;
    let mut value = HeaderValue::from_str(&format!("Bearer {}", token.expose()))
        .map_err(|_| Ended::Fatal("token com caracteres inválidos".into()))?;
    value.set_sensitive(true);
    request.headers_mut().insert(AUTHORIZATION, value);

    let mut socket = match timeout(CONNECT_TIMEOUT, connect_async(request)).await {
        Ok(Ok((socket, _))) => socket,
        Ok(Err(WsError::Http(response))) => {
            let status = response.status().as_u16();
            // O Worker só recusa a conta com 401; um 403 viria da borda ou de um
            // proxy, e pode passar.
            if status == 401 {
                return Err(Ended::Fatal(
                    "sua sessão terminou; saia da conta e entre de novo".into(),
                ));
            }
            tracing::warn!(status, "upgrade WebSocket recusado");
            return Err(Ended::Lost);
        }
        Ok(Err(error)) => {
            tracing::warn!(%error, "falha ao conectar WebSocket");
            return Err(Ended::Lost);
        }
        Err(_) => {
            tracing::warn!("tempo esgotado ao conectar WebSocket");
            return Err(Ended::Lost);
        }
    };
    let hello = ClientWsMessage::Hello {
        protocol_version: PROTOCOL_VERSION,
        client_version: env!("CARGO_PKG_VERSION").to_owned(),
    };
    send_json(&mut socket, &hello).await?;
    Ok(socket)
}

async fn send_json(socket: &mut Socket, message: &ClientWsMessage) -> Result<(), Ended> {
    let json = serde_json::to_string(message).expect("mensagens do protocolo são serializáveis");
    send_text(socket, json).await
}

async fn send_text(socket: &mut Socket, text: String) -> Result<(), Ended> {
    match timeout(CONNECT_TIMEOUT, socket.send(Message::text(text))).await {
        Ok(Ok(())) => Ok(()),
        _ => Err(Ended::Lost),
    }
}

async fn serve(
    mut socket: Socket,
    commands: &mut mpsc::UnboundedReceiver<WsCommand>,
    events: &mpsc::UnboundedSender<WsEvent>,
) -> Ended {
    let mut ping = interval_at(Instant::now() + PING_INTERVAL, PING_INTERVAL);
    ping.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut last_rx = Instant::now();

    loop {
        let sent = tokio::select! {
            command = commands.recv() => match command {
                Some(WsCommand::Send(message)) => send_json(&mut socket, &message).await,
                Some(WsCommand::Drop) => return Ended::Lost,
                Some(WsCommand::Reconnect) => return Ended::Replaced,
                Some(WsCommand::Shutdown) | None => {
                    let _ = timeout(CLOSE_TIMEOUT, socket.close(None)).await;
                    return Ended::Shutdown;
                }
            },
            _ = ping.tick() => {
                if last_rx.elapsed() > IDLE_TIMEOUT {
                    tracing::warn!("WebSocket sem resposta");
                    return Ended::Lost;
                }
                // Texto, não frame de ping: o Durable Object responde hibernado.
                send_text(&mut socket, "ping".to_owned()).await
            }
            incoming = socket.next() => {
                last_rx = Instant::now();
                match incoming {
                    Some(Ok(message)) => match handle_incoming(message) {
                        Ok(Some(message)) => {
                            let _ = events.send(WsEvent::Message(message));
                            Ok(())
                        }
                        Ok(None) => Ok(()),
                        Err(ended) => Err(ended),
                    },
                    Some(Err(error)) => {
                        tracing::warn!(%error, "WebSocket caiu");
                        Err(Ended::Lost)
                    }
                    None => Err(Ended::Lost),
                }
            }
        };
        if let Err(ended) = sent {
            return ended;
        }
    }
}

fn handle_incoming(message: Message) -> Result<Option<ServerWsMessage>, Ended> {
    match message {
        Message::Text(text) if text.as_str() == "pong" => Ok(None),
        Message::Text(text) => match serde_json::from_str(text.as_str()) {
            Ok(ServerWsMessage::Error { code, message })
                if matches!(code.as_str(), "revoked" | "protocol_outdated") =>
            {
                Err(Ended::Fatal(message))
            }
            Ok(ServerWsMessage::Welcome {
                min_protocol_version,
                ..
            }) if min_protocol_version > PROTOCOL_VERSION => Err(Ended::Fatal(format!(
                "servidor exige protocolo {min_protocol_version}; este cliente usa {PROTOCOL_VERSION}"
            ))),
            Ok(message) => Ok(Some(message)),
            Err(_) => {
                tracing::debug!("mensagem WebSocket desconhecida ignorada");
                Ok(None)
            }
        },
        Message::Close(frame) => match frame.map(|f| u16::from(f.code)) {
            Some(4003) => Err(Ended::Fatal("seu acesso foi revogado".into())),
            Some(4000) => Err(Ended::Fatal("versão de protocolo não aceita".into())),
            _ => Err(Ended::Lost),
        },
        _ => Ok(None),
    }
}
