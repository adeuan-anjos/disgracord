//! Transporte de vídeo do compartilhamento de tela: H.264 pelo Cloudflare
//! Realtime SFU, em sessões próprias, separadas da voz.
//!
//! - [`ScreenPublisher`]: envia os quadros do encoder.
//! - [`ScreenViewer`]: recebe quadros completos e em ordem para o decoder.
//!
//! Cada um roda em uma task e se reconecta sozinho. Os métodos `next_event` são
//! cancel-safe, e [`FrameSender`] pode ser usado de uma thread de codificação.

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
    #[error("o SFU não aceitou H.264")]
    H264NotNegotiated,
}

/// Recusas seguidas antes de desistir de algo que pode ser só uma transição (a
/// voz reconectando, o publicador trocando de sessão).
const MAX_REFUSALS: u32 = 3;
/// Uma conexão que durou isto zera o backoff.
const STABLE_AFTER: Duration = Duration::from_secs(10);
const STOP_TIMEOUT: Duration = Duration::from_secs(3);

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

    /// Melhor esforço: o servidor também limpa quando a chamada termina.
    pub async fn screen_stop(&self, session_id: String) {
        let request = self
            .authorized(Method::POST, "/api/screen/stop")
            .json(&ScreenStopRequest { session_id });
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

    async fn connect(&self, client: &SfuClient) -> Result<Transport, ScreenError>;
    async fn run(&mut self, transport: &mut Transport, stop: &mut oneshot::Receiver<()>) -> End;
    fn disconnected(&mut self, reason: String);
}

/// Mantém a sessão de pé até o pedido de parada ou uma recusa definitiva.
async fn supervise<R: Role>(mut role: R, client: SfuClient, mut stop: oneshot::Receiver<()>) {
    let mut attempt = 0;
    let mut refusals = 0;
    loop {
        let connected = {
            let connect = role.connect(&client);
            tokio::pin!(connect);
            tokio::select! {
                result = &mut connect => result,
                _ = &mut stop => {
                    // O servidor pode já ter criado a sessão: espera para encerrá-la.
                    if let Ok(Ok(transport)) = timeout(STOP_TIMEOUT, connect).await {
                        let session_id = transport.session_id.clone();
                        transport.close().await;
                        client.screen_stop(session_id).await;
                    }
                    return;
                }
            }
        };
        match connected {
            Ok(mut transport) => {
                refusals = 0;
                let started = Instant::now();
                let end = role.run(&mut transport, &mut stop).await;
                let session_id = transport.session_id.clone();
                transport.close().await;
                let reason = match end {
                    End::Stopped => {
                        client.screen_stop(session_id).await;
                        return;
                    }
                    End::Lost(reason) => reason,
                };
                if R::STOP_LOST_SESSION {
                    let client = client.clone();
                    tokio::spawn(async move { client.screen_stop(session_id).await });
                }
                if started.elapsed() >= STABLE_AFTER {
                    attempt = 0;
                }
                tracing::warn!(reason, "sessão de tela perdida; reconectando");
                role.disconnected(reason);
            }
            Err(error) => {
                let give_up = match &error {
                    ScreenError::Api(ApiError::Status { status, code }) => match status {
                        // Encerrada no servidor durante a negociação, por exemplo
                        // porque quem compartilha trocou de sessão.
                        403 if code == "session_not_owned" => {
                            refusals += 1;
                            refusals >= MAX_REFUSALS
                        }
                        401 | 403 => true,
                        404 | 409 => {
                            refusals += 1;
                            refusals >= MAX_REFUSALS
                        }
                        _ => false,
                    },
                    _ => false,
                };
                tracing::warn!(%error, give_up, "falha ao abrir a sessão de tela");
                role.disconnected(error.to_string());
                if give_up {
                    return;
                }
            }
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
        // Cobre a espera por uma conexão em andamento e o aviso ao servidor.
        if timeout(3 * STOP_TIMEOUT, self.task).await.is_err() {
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
