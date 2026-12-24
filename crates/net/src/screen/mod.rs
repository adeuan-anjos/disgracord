//! Transporte de vídeo do compartilhamento de tela: H.264 pelo Cloudflare
//! Realtime SFU, em sessões próprias, separadas da voz.
//!
//! - [`ScreenPublisher`]: envia os quadros do encoder.
//! - [`ScreenViewer`]: recebe quadros completos e em ordem para o decoder.
//!
//! Cada um roda em uma task e se reconecta sozinho. Os métodos `next_event` são
//! cancel-safe, e [`FrameSender`] pode ser usado de uma thread de codificação.

use std::sync::Mutex;
use std::time::{Duration, Instant};

use disgracord_protocol::{
    RenegotiateRequest, ScreenPublishRequest, ScreenPublishResponse, ScreenStopRequest,
    ScreenWatchRequest, ScreenWatchResponse,
};
use reqwest::Method;
use str0m::RtcError;
use tokio::sync::{oneshot, watch};
use tokio::task::JoinHandle;
use tokio::time::timeout;

use crate::LocalIpError;
use crate::negotiation::backoff;
use crate::sfu_client::{ApiError, SfuClient, execute, send};

mod assembler;
mod bitrate;
mod keyframe;
mod publisher;
mod send_queue;
#[cfg(test)]
mod sim;
mod transport;
mod viewer;

pub use bitrate::{BitrateConfig, BitrateController};
pub use publisher::{FrameSender, ScreenPublisher};
pub use viewer::ScreenViewer;

use transport::Transport;

/// Uma unidade de acesso H.264 em Annex B. Quadros-chave trazem SPS e PPS.
#[derive(Clone, Debug)]
pub struct VideoFrame {
    pub data: Vec<u8>,
    pub captured_at: Instant,
    pub keyframe: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PublisherEvent {
    Connected,
    /// O encoder deve produzir um quadro-chave assim que possível.
    KeyframeRequested,
    /// Novo alvo do encoder, em bits por segundo.
    TargetBitrate(u32),
    /// Sessão perdida ou tentativa de conexão frustrada. Uma nova tentativa
    /// segue sozinha, a menos que `next_event` passe a devolver `None`.
    Disconnected(String),
}

/// Quadro completo, em Annex B. Depois de uma perda, nada é entregue até o
/// próximo quadro-chave, que chega com `contiguous = false`.
#[derive(Clone, Debug)]
pub struct ReceivedFrame {
    pub data: Vec<u8>,
    /// Relógio de 90 kHz, sem estouro. A base muda a cada conexão.
    pub rtp_time: u64,
    pub keyframe: bool,
    /// Falso quando faltam quadros entre este e o anterior.
    pub contiguous: bool,
    pub arrival: Instant,
}

#[derive(Clone, Debug)]
pub enum ViewerEvent {
    Connected,
    Frame(ReceivedFrame),
    /// A conexão de quem assiste não comporta o vídeo: os quadros-chave pedidos não
    /// bastam para firmá-lo. Uma vez por episódio; a recepção continua tentando.
    Struggling,
    /// Mesmo significado de [`PublisherEvent::Disconnected`].
    Disconnected(String),
}

/// Métricas do último meio segundo; os contadores acumulam desde o início.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct ScreenStats {
    pub connected: bool,
    /// Vídeo enviado ou recebido, com retransmissões.
    pub kbps: u32,
    pub fps: f32,
    /// Fração de pacotes perdidos antes da retransmissão, de 0 a 1.
    pub loss: f32,
    pub rtt: Option<Duration>,
    /// Alvo atual do encoder (só no envio).
    pub target_bitrate: Option<u32>,
    /// Capacidade de envio estimada pelo GCC (só no envio).
    pub estimated_bitrate: Option<u32>,
    /// Perfil anunciado ao SFU para o vídeo atual (só no envio).
    pub profile: Option<H264Profile>,
    pub dropped_frames: u64,
    /// Pedidos feitos ao encoder (envio) ou ao publicador (recepção).
    pub keyframe_requests: u64,
    pub reconnects: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum H264Profile {
    High,
    ConstrainedHigh,
    Main,
    ConstrainedBaseline,
    Baseline,
}

impl H264Profile {
    /// `profile_idc` e restrições, como em `profile-level-id`.
    fn id_prefix(self) -> u32 {
        match self {
            Self::High => 0x6400,
            Self::ConstrainedHigh => 0x640c,
            Self::Main => 0x4d00,
            Self::ConstrainedBaseline => 0x42e0,
            Self::Baseline => 0x4200,
        }
    }

    /// RFC 6184, tabela 5, sem os perfis que não usamos.
    fn from_idc(profile_idc: u8, constraints: u8) -> Option<Self> {
        Some(match profile_idc {
            0x64 if constraints & 0x0c == 0x0c => Self::ConstrainedHigh,
            0x64 => Self::High,
            0x42 if constraints & 0x40 != 0 => Self::ConstrainedBaseline,
            0x42 => Self::Baseline,
            0x4d if constraints & 0x80 != 0 => Self::ConstrainedBaseline,
            0x4d => Self::Main,
            _ => return None,
        })
    }
}

#[derive(Debug, thiserror::Error)]
enum ScreenError {
    #[error(transparent)]
    LocalIp(#[from] LocalIpError),
    #[error("socket UDP: {0}")]
    Socket(#[from] std::io::Error),
    #[error("WebRTC: {0}")]
    Rtc(#[from] RtcError),
    #[error(transparent)]
    Api(#[from] ApiError),
    // O conteúdo do SDP não entra no erro para não vazar em logs.
    #[error("SDP inválido recebido do SFU")]
    InvalidSdp,
    #[error("o servidor de vídeo não aceitou H.264, o único formato deste aplicativo")]
    H264NotNegotiated,
}

/// Recusa que pode ser só uma transição (a voz reconectando depois de uma
/// suspensão, o publicador trocando de sessão).
const REFUSED_LIMIT: Duration = Duration::from_secs(30);
/// `not_sharing` seguidos que confirmam o fim do compartilhamento.
const MAX_NOT_SHARING: u32 = 3;
/// Conexões criadas no servidor que nunca trocaram um pacote por UDP.
const MAX_UNREACHABLE: u32 = 3;
/// Uma conexão que durou isto zera o backoff.
const STABLE_AFTER: Duration = Duration::from_secs(10);
const STOP_TIMEOUT: Duration = Duration::from_secs(2);
/// Ao parar no meio de uma conexão, quanto esperar o servidor dizer qual sessão
/// criou.
const CONNECT_GRACE: Duration = Duration::from_millis(1_500);
/// O daemon mata o processo 5 s depois de pedir o fim.
const SHUTDOWN_LIMIT: Duration = Duration::from_secs(4);

impl SfuClient {
    async fn screen_publish(
        &self,
        req: &ScreenPublishRequest,
    ) -> Result<ScreenPublishResponse, ApiError> {
        send(
            self.authorized(Method::POST, "/api/screen/publish")
                .json(req),
        )
        .await
    }

    async fn screen_watch(
        &self,
        req: &ScreenWatchRequest,
    ) -> Result<ScreenWatchResponse, ApiError> {
        send(self.authorized(Method::POST, "/api/screen/watch").json(req)).await
    }

    async fn screen_renegotiate(&self, req: &RenegotiateRequest) -> Result<(), ApiError> {
        let request = self.authorized(Method::PUT, "/api/screen/renegotiate");
        execute(request.json(req)).await.map(drop)
    }

    /// Encerra um envio ou uma recepção. Melhor esforço, em até 2 s: o servidor
    /// também limpa quando a chamada termina.
    pub async fn screen_stop(&self, session_id: &str) {
        let request = self
            .authorized(Method::POST, "/api/screen/stop")
            .json(&ScreenStopRequest {
                session_id: session_id.to_owned(),
            });
        match timeout(STOP_TIMEOUT, execute(request)).await {
            Ok(Ok(_)) => {}
            Ok(Err(error)) => tracing::debug!(%error, "falha ao encerrar a sessão de tela"),
            Err(_) => tracing::debug!("tempo esgotado ao encerrar a sessão de tela"),
        }
    }
}

/// Como uma sessão conectada terminou.
enum End {
    Stopped,
    Lost(String),
}

/// O que difere entre enviar e receber.
trait Role {
    /// A sessão antiga precisa ser encerrada no servidor ao reconectar. Na
    /// publicação não: a nova substitui a anterior sem sumir da lista.
    const STOP_LOST_SESSION: bool;

    /// Registra a sessão em `opened` assim que o servidor a cria.
    async fn connect(
        &self,
        client: &SfuClient,
        opened: &OpenedSession,
    ) -> Result<Transport, ScreenError>;
    async fn run(&mut self, transport: &mut Transport, stop: &mut oneshot::Receiver<()>) -> End;
    fn disconnected(&mut self, reason: String);
}

/// Sessão desta tela que o servidor conhece, mesmo com a conexão incompleta.
#[derive(Default)]
struct OpenedSession(Mutex<Option<String>>);

impl OpenedSession {
    fn set(&self, session_id: &str) {
        *self.0.lock().expect("nunca envenena") = Some(session_id.to_owned());
    }

    fn take(&self) -> Option<String> {
        self.0.lock().expect("nunca envenena").take()
    }
}

/// Decide quando uma sequência de falhas deixa de ser passageira.
#[derive(Debug, Default)]
struct Patience {
    refused_since: Option<Instant>,
    not_sharing: u32,
    unreachable: u32,
    ever_connected: bool,
}

impl Patience {
    fn connected(&mut self) {
        *self = Self {
            ever_connected: true,
            ..Self::default()
        };
    }

    /// Verdadeiro quando não adianta tentar de novo.
    fn is_final(&mut self, error: &ScreenError, now: Instant) -> bool {
        let (status, code) = match error {
            ScreenError::H264NotNegotiated => return true,
            ScreenError::Api(ApiError::Status { status, code }) => (*status, code.as_str()),
            // Sem rede não há recusa nenhuma em curso.
            _ => (0, ""),
        };
        self.not_sharing = if code == "not_sharing" {
            self.not_sharing + 1
        } else {
            0
        };
        match status {
            401 => true,
            // `session_not_owned`: encerrada no servidor durante a negociação, por
            // exemplo porque quem compartilha trocou de sessão.
            403 if code != "session_not_owned" => true,
            403 | 404 | 409 => {
                let since = *self.refused_since.get_or_insert(now);
                self.not_sharing >= MAX_NOT_SHARING
                    || now.saturating_duration_since(since) >= REFUSED_LIMIT
            }
            _ => {
                self.refused_since = None;
                false
            }
        }
    }

    /// Uma sessão criada no servidor terminou sem nunca conectar.
    fn is_unreachable(&mut self) -> bool {
        self.refused_since = None;
        self.not_sharing = 0;
        self.unreachable += 1;
        !self.ever_connected && self.unreachable >= MAX_UNREACHABLE
    }
}

/// Mantém a sessão de pé até o pedido de parada ou uma recusa definitiva.
async fn supervise<R: Role>(role: R, client: SfuClient, stop: oneshot::Receiver<()>) {
    let opened = OpenedSession::default();
    // `role` termina aqui, e com ele os eventos: quem espera o fim não depende do
    // aviso ao servidor.
    keep_connected(role, &client, stop, &opened).await;
    if let Some(session_id) = opened.take() {
        client.screen_stop(&session_id).await;
    }
}

async fn keep_connected<R: Role>(
    mut role: R,
    client: &SfuClient,
    mut stop: oneshot::Receiver<()>,
    opened: &OpenedSession,
) {
    let mut attempt = 0;
    let mut patience = Patience::default();
    loop {
        let connected = {
            let connect = role.connect(client, opened);
            tokio::pin!(connect);
            tokio::select! {
                result = &mut connect => result,
                _ = &mut stop => {
                    // O servidor pode estar criando a sessão agora.
                    let _ = timeout(CONNECT_GRACE, connect).await;
                    return;
                }
            }
        };
        match connected {
            Ok(mut transport) => {
                let started = Instant::now();
                let end = role.run(&mut transport, &mut stop).await;
                let was_connected = transport.was_connected();
                transport.close().await;
                let End::Lost(mut reason) = end else {
                    return;
                };
                if started.elapsed() >= STABLE_AFTER && was_connected {
                    attempt = 0;
                }
                let give_up = if was_connected {
                    patience.connected();
                    false
                } else {
                    patience.is_unreachable()
                };
                if give_up {
                    reason = "não foi possível conectar ao servidor de vídeo; \
                        a rede pode estar bloqueando UDP"
                        .into();
                }
                tracing::warn!(reason, give_up, "sessão de tela perdida");
                role.disconnected(reason);
                if give_up {
                    return;
                }
            }
            Err(error) => {
                let give_up = patience.is_final(&error, Instant::now());
                tracing::warn!(%error, give_up, "falha ao abrir a sessão de tela");
                role.disconnected(error.to_string());
                if give_up {
                    return;
                }
            }
        }
        if R::STOP_LOST_SESSION
            && let Some(session_id) = opened.take()
        {
            let client = client.clone();
            tokio::spawn(async move { client.screen_stop(&session_id).await });
        }
        tokio::select! {
            () = tokio::time::sleep(backoff(attempt)) => {}
            _ = &mut stop => return,
        }
        attempt += 1;
    }
}

/// Task de uma sessão. Soltar este valor também encerra a sessão, sem esperar.
struct Handle {
    stop: oneshot::Sender<()>,
    task: JoinHandle<()>,
    stats: watch::Receiver<ScreenStats>,
}

impl Handle {
    async fn stop(self) {
        let _ = self.stop.send(());
        let abort = self.task.abort_handle();
        if timeout(SHUTDOWN_LIMIT, self.task).await.is_err() {
            abort.abort();
            tracing::warn!("a sessão de tela não encerrou a tempo");
        }
    }
}

/// Calcula kbps e fps entre dois relatórios do `str0m`.
#[derive(Debug, Default)]
struct RateMeter {
    last: Option<(Instant, u64)>,
    frames: u32,
}

impl RateMeter {
    fn frame(&mut self) {
        self.frames += 1;
    }

    /// `(kbps, fps)` desde o relatório anterior.
    fn report(&mut self, now: Instant, bytes: u64) -> (u32, f32) {
        let frames = std::mem::take(&mut self.frames);
        let Some((since, before)) = self.last.replace((now, bytes)) else {
            return (0, 0.0);
        };
        let seconds = now.saturating_duration_since(since).as_secs_f32();
        if seconds <= 0.0 {
            return (0, 0.0);
        }
        let kbits = bytes.saturating_sub(before) as f32 * 8.0 / 1_000.0;
        ((kbits / seconds) as u32, frames as f32 / seconds)
    }
}

#[cfg(test)]
mod tests {
    use str0m::Rtc;
    use str0m::media::Mid;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::sync::mpsc;

    use super::*;
    use crate::sfu_client::Secret;

    const _: () =
        assert!(CONNECT_GRACE.as_millis() + STOP_TIMEOUT.as_millis() < SHUTDOWN_LIMIT.as_millis());

    fn refusal(status: u16, code: &str) -> ScreenError {
        ScreenError::Api(ApiError::Status {
            status,
            code: code.to_owned(),
        })
    }

    #[test]
    fn only_lasting_refusals_are_final() {
        let start = Instant::now();
        let at = |seconds| start + Duration::from_secs(seconds);

        // Depois de uma suspensão a voz leva alguns segundos para voltar.
        let mut patience = Patience::default();
        for second in 0..30 {
            assert!(!patience.is_final(&refusal(409, "not_in_voice"), at(second)));
        }
        assert!(patience.is_final(&refusal(409, "not_in_voice"), at(30)));

        // Uma falha de outro tipo interrompe a sequência.
        assert!(!patience.is_final(&refusal(502, "sfu_upstream_error"), at(31)));
        assert!(!patience.is_final(&refusal(409, "not_in_voice"), at(60)));

        // Quem parou de compartilhar não faz o espectador esperar tanto.
        let mut patience = Patience::default();
        assert!(!patience.is_final(&refusal(404, "not_sharing"), at(0)));
        assert!(!patience.is_final(&refusal(404, "not_sharing"), at(1)));
        assert!(patience.is_final(&refusal(404, "not_sharing"), at(2)));

        assert!(Patience::default().is_final(&ScreenError::H264NotNegotiated, start));
    }

    #[test]
    fn blocked_udp_is_reported_only_if_it_never_worked() {
        let mut patience = Patience::default();
        assert!(!patience.is_unreachable() && !patience.is_unreachable());
        assert!(patience.is_unreachable());

        patience.connected();
        assert!((0..10).all(|_| !patience.is_unreachable()));
    }

    /// Publica uma vez, cai, e não consegue mais conectar.
    struct Unlucky {
        connects: std::sync::atomic::AtomicU32,
        lost: mpsc::UnboundedSender<()>,
    }

    impl Role for Unlucky {
        const STOP_LOST_SESSION: bool = false;

        async fn connect(
            &self,
            _: &SfuClient,
            opened: &OpenedSession,
        ) -> Result<Transport, ScreenError> {
            if self
                .connects
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                > 0
            {
                return Err(ScreenError::InvalidSdp);
            }
            opened.set("publicada");
            let (rtc, socket) = transport::open(Rtc::builder())?;
            Ok(Transport::new(rtc, socket, Mid::from("0"))?)
        }

        async fn run(&mut self, _: &mut Transport, _: &mut oneshot::Receiver<()>) -> End {
            End::Lost("queda".into())
        }

        fn disconnected(&mut self, _: String) {
            let _ = self.lost.send(());
        }
    }

    #[tokio::test]
    async fn stopping_while_reconnecting_tells_the_server() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = String::new();
            while !request.ends_with('}') {
                let mut chunk = [0; 1024];
                let n = stream.read(&mut chunk).await.unwrap();
                request.push_str(&String::from_utf8_lossy(&chunk[..n]));
            }
            let reply = b"HTTP/1.1 200 X\r\ncontent-length: 2\r\nconnection: close\r\n\r\n{}";
            stream.write_all(reply).await.unwrap();
            request
        });

        let (lost, mut lost_rx) = mpsc::unbounded_channel();
        let role = Unlucky {
            connects: 0.into(),
            lost,
        };
        let client = SfuClient::new(&url, Some(Secret::new("t"))).unwrap();
        let (stop, stop_rx) = oneshot::channel();
        let task = tokio::spawn(supervise(role, client, stop_rx));
        // Duas quedas: a espera do backoff vem depois de uma tentativa frustrada.
        lost_rx.recv().await.unwrap();
        lost_rx.recv().await.unwrap();
        stop.send(()).unwrap();
        timeout(SHUTDOWN_LIMIT, task).await.unwrap().unwrap();

        let request = timeout(SHUTDOWN_LIMIT, server).await.unwrap().unwrap();
        assert!(request.starts_with("POST /api/screen/stop "), "{request}");
        assert!(
            request.ends_with(r#"{"session_id":"publicada"}"#),
            "{request}"
        );
    }
}
