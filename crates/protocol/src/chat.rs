//! Mensagens, mídia e administração (HTTP e WebSocket do Worker).

use serde::{Deserialize, Serialize};

/// Mensagem do chat. Se foi deletada, `body` vem vazio e a mídia nula.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatMessage {
    pub id: String,
    pub seq: i64,
    pub user_id: String,
    pub display_name: String,
    pub body: String,
    pub reply_to: Option<String>,
    pub media_id: Option<String>,
    pub media_width: Option<u32>,
    pub media_height: Option<u32>,
    pub media_mime: Option<String>,
    /// Epoch em milissegundos.
    pub created_at: i64,
    pub deleted_at: Option<i64>,
}

impl ChatMessage {
    /// Aplica o mesmo efeito que o servidor dá a uma mensagem deletada.
    pub fn mark_deleted(&mut self, at_ms: i64) {
        self.body.clear();
        self.media_id = None;
        self.media_width = None;
        self.media_height = None;
        self.media_mime = None;
        self.deleted_at.get_or_insert(at_ms);
    }
}

/// Resposta de `GET /api/messages`, da mensagem mais antiga para a mais nova.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MessagesPage {
    pub messages: Vec<ChatMessage>,
    pub has_more: bool,
    /// Cursor da página anterior (mais antiga).
    pub next_before_seq: Option<i64>,
}

/// Corpo de `POST /api/messages`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SendMessageRequest {
    pub body: String,
    pub reply_to: Option<String>,
    pub media_id: Option<String>,
}

/// Resposta de `POST /api/messages`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SendMessageResponse {
    pub message: ChatMessage,
}

/// Resposta de `POST /api/media`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UploadedMedia {
    pub media_id: String,
    pub width: u32,
    pub height: u32,
    pub mime: String,
    pub size_bytes: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdminUser {
    pub user_id: String,
    pub display_name: String,
    pub is_admin: bool,
    pub created_at: i64,
    pub revoked_at: Option<i64>,
    pub in_voice: bool,
}

/// Resposta de `GET /api/admin/users`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AdminUsersResponse {
    pub users: Vec<AdminUser>,
}
