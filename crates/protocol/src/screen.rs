//! Compartilhamento de tela: rotas `/api/screen/*` e estado público.
//!
//! `PUT /api/screen/renegotiate` usa o mesmo corpo da voz,
//! [`RenegotiateRequest`](crate::RenegotiateRequest).

use serde::{Deserialize, Serialize};

use crate::SessionDescription;

/// Nome da track de vídeo na sessão de quem compartilha.
pub const SCREEN_TRACK_NAME: &str = "screen";

/// Compartilhamento em andamento de um participante.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScreenShare {
    pub session_id: String,
    /// Epoch em milissegundos.
    pub started_at: u64,
}

/// `POST /api/screen/publish`
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ScreenPublishRequest {
    pub mid: String,
    pub offer: SessionDescription,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ScreenPublishResponse {
    pub session_id: String,
    pub track_name: String,
    pub answer: SessionDescription,
}

/// `POST /api/screen/watch`
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ScreenWatchRequest {
    pub user_id: String,
}

/// O SFU faz a oferta; a resposta segue por `PUT /api/screen/renegotiate`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ScreenWatchResponse {
    pub session_id: String,
    pub publisher_session_id: String,
    pub offer: SessionDescription,
}

/// `POST /api/screen/stop`
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ScreenStopRequest {
    pub session_id: String,
}
