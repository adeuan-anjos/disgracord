//! Perfil e papel das contas.

use serde::{Deserialize, Serialize};

/// Limites do servidor, em unidades UTF-16.
pub const MAX_DISPLAY_NAME: usize = 32;
pub const MAX_BIO: usize = 190;

/// Decidido pelo servidor a cada requisição.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    Admin,
    #[default]
    User,
}

/// O próprio perfil, como em `GET /api/me`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SelfProfile {
    pub user_id: String,
    pub display_name: String,
    /// Pode ser vazia.
    pub bio: String,
    /// `None`: mostrar as iniciais.
    pub avatar_id: Option<String>,
    pub role: Role,
}

/// Item de `GET /api/admin/users`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdminUser {
    pub user_id: String,
    pub display_name: String,
    pub email: String,
    pub role: Role,
    pub avatar_id: Option<String>,
    /// Epoch em milissegundos.
    pub created_at: i64,
    pub revoked_at: Option<i64>,
    pub in_voice: bool,
}

/// Resposta de `GET /api/admin/users`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AdminUsersResponse {
    pub users: Vec<AdminUser>,
}

/// Item de `GET /api/admin/requests`: alguém que pediu para entrar. Nome e
/// e-mail vêm de um desconhecido.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccessRequest {
    pub email: String,
    pub name: String,
    /// Epoch em milissegundos.
    pub requested_at: i64,
    /// `Some`: aprovado, mas ainda não entrou.
    pub approved_at: Option<i64>,
}

/// Resposta de `GET /api/admin/requests`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AccessRequestsResponse {
    pub requests: Vec<AccessRequest>,
}
