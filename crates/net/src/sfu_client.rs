//! Cliente HTTP do Worker Disgraçord.
//!
//! Token, código de login e SDP nunca entram em logs, `Debug` ou erros.

use std::fmt;
use std::time::Duration;

use disgracord_protocol::{
    AccessRequest, AccessRequestsResponse, AdminUser, AdminUsersResponse, ChatMessage,
    CloseTracksRequest, MessagesPage, PublishTrackRequest, PublishTrackResponse,
    RenegotiateRequest, SelfProfile, SendMessageRequest, SendMessageResponse,
    SubscribeTracksRequest, SubscribeTracksResponse, UploadedMedia,
};
use reqwest::header::{CONTENT_LENGTH, CONTENT_TYPE};
use reqwest::{Method, RequestBuilder, Url, redirect};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);
/// Uma imagem de 8 MiB em conexão lenta passa fácil de 15 s.
const MEDIA_TIMEOUT: Duration = Duration::from_secs(120);
/// Mesmo limite do Worker.
pub const MAX_MEDIA_BYTES: usize = 8 * 1024 * 1024;
pub const MAX_AVATAR_BYTES: usize = 1024 * 1024;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

/// Texto sensível cujo `Debug` é censurado.
#[derive(Clone, Deserialize)]
#[serde(transparent)]
pub struct Secret(String);

impl Secret {
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    /// Acesso explícito ao valor; use apenas para enviá-lo ou exibi-lo a pedido.
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Secret(***)")
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ApiError {
    #[error("URL do servidor inválida: {0}")]
    InvalidServer(&'static str),
    #[error("falha de transporte HTTP: {0}")]
    Transport(#[source] reqwest::Error),
    #[error("servidor recusou ({status}): {code}")]
    Status { status: u16, code: String },
    #[error("resposta inesperada do servidor: {0}")]
    Decode(#[source] reqwest::Error),
    #[error("a mídia passa do limite de 8 MiB")]
    MediaTooLarge,
}

impl ApiError {
    /// O servidor respondeu e recusou (diferente de rede fora do ar).
    pub fn is_rejection(&self) -> bool {
        matches!(self, Self::Status { .. })
    }

    pub fn is_unauthorized(&self) -> bool {
        matches!(self, Self::Status { status: 401, .. })
    }
}

#[derive(Clone, Debug, Deserialize)]
pub struct Health {
    pub ok: bool,
    pub protocol_version: u32,
}

/// Sessão criada por `POST /desktop/token`.
#[derive(Clone, Debug, Deserialize)]
pub struct DesktopSession {
    pub token: Secret,
    pub user: SelfProfile,
}

/// Bytes de uma mídia, ainda não validados.
#[derive(Clone, Debug)]
pub struct DownloadedMedia {
    pub bytes: Vec<u8>,
    pub mime: String,
}

#[derive(Serialize)]
struct UserBody<'a> {
    user_id: &'a str,
}

#[derive(Serialize)]
struct EmailBody<'a> {
    email: &'a str,
}

#[derive(Serialize)]
struct ProfileBody<'a> {
    display_name: &'a str,
    bio: &'a str,
}

#[derive(Serialize)]
struct TokenBody<'a> {
    code: &'a str,
    verifier: &'a str,
}

#[derive(Deserialize)]
struct ErrorBody {
    error: String,
    code: Option<String>,
}

#[derive(Clone, Debug)]
pub struct SfuClient {
    http: reqwest::Client,
    server: Url,
    token: Option<Secret>,
}

impl SfuClient {
    /// `token` só é dispensável para `health` e para o login.
    pub fn new(server: &str, token: Option<Secret>) -> Result<Self, ApiError> {
        let http = reqwest::Client::builder()
            .timeout(REQUEST_TIMEOUT)
            .connect_timeout(CONNECT_TIMEOUT)
            // Um redirect poderia reenviar o código de login a outro host.
            .redirect(redirect::Policy::none())
            .build()
            .map_err(ApiError::Transport)?;
        Ok(Self {
            http,
            server: parse_server(server)?,
            token,
        })
    }

    pub fn token(&self) -> Option<&Secret> {
        self.token.as_ref()
    }

    pub fn websocket_url(&self) -> String {
        let mut url = self.endpoint("/api/ws");
        let scheme = if url.scheme() == "https" { "wss" } else { "ws" };
        url.set_scheme(scheme)
            .expect("http(s) → ws(s) é sempre uma troca válida");
        url.into()
    }

    pub async fn health(&self) -> Result<Health, ApiError> {
        send(self.request(Method::GET, "/health")).await
    }

    /// Página que inicia o login no navegador (RFC 8252).
    pub fn login_url(&self, port: u16, state: &str, challenge: &str) -> String {
        let mut url = self.endpoint("/desktop/login");
        url.query_pairs_mut()
            .append_pair("port", &port.to_string())
            .append_pair("state", state)
            .append_pair("challenge", challenge);
        url.into()
    }

    /// Troca o código de uso único pela sessão.
    pub async fn redeem_login(
        &self,
        code: &Secret,
        verifier: &Secret,
    ) -> Result<DesktopSession, ApiError> {
        let body = TokenBody {
            code: code.expose(),
            verifier: verifier.expose(),
        };
        send(self.request(Method::POST, "/desktop/token").json(&body)).await
    }

    pub async fn logout(&self) -> Result<(), ApiError> {
        execute(self.authorized(Method::POST, "/api/logout"))
            .await
            .map(drop)
    }

    pub async fn profile(&self) -> Result<SelfProfile, ApiError> {
        send(self.authorized(Method::GET, "/api/me")).await
    }

    pub async fn update_profile(
        &self,
        display_name: &str,
        bio: &str,
    ) -> Result<SelfProfile, ApiError> {
        let body = ProfileBody { display_name, bio };
        send(self.authorized(Method::PATCH, "/api/me").json(&body)).await
    }

    pub async fn upload_avatar(
        &self,
        bytes: Vec<u8>,
        mime: &str,
        width: u32,
        height: u32,
    ) -> Result<SelfProfile, ApiError> {
        let request = self.authorized(Method::PUT, "/api/me/avatar");
        send(with_image(request, bytes, mime, width, height)).await
    }

    pub async fn delete_avatar(&self) -> Result<SelfProfile, ApiError> {
        send(self.authorized(Method::DELETE, "/api/me/avatar")).await
    }

    pub async fn download_avatar(&self, avatar_id: &str) -> Result<DownloadedMedia, ApiError> {
        self.download("/api/avatars", avatar_id).await
    }

    pub async fn publish_track(
        &self,
        req: PublishTrackRequest,
    ) -> Result<PublishTrackResponse, ApiError> {
        send(self.authorized(Method::POST, "/api/sfu/publish").json(&req)).await
    }

    /// HTTP 200 não garante sucesso: confira `error_code` de cada track.
    pub async fn subscribe_tracks(
        &self,
        req: SubscribeTracksRequest,
    ) -> Result<SubscribeTracksResponse, ApiError> {
        send(
            self.authorized(Method::POST, "/api/sfu/subscribe")
                .json(&req),
        )
        .await
    }

    pub async fn renegotiate(&self, req: &RenegotiateRequest) -> Result<(), ApiError> {
        let request = self.authorized(Method::PUT, "/api/sfu/renegotiate");
        execute(request.json(req)).await.map(drop)
    }

    pub async fn close_tracks(&self, req: CloseTracksRequest) -> Result<(), ApiError> {
        let request = self.authorized(Method::PUT, "/api/sfu/tracks/close");
        execute(request.json(&req)).await.map(drop)
    }

    /// Página do histórico; sem `before_seq`, a mais recente.
    pub async fn list_messages(
        &self,
        before_seq: Option<i64>,
        limit: u32,
    ) -> Result<MessagesPage, ApiError> {
        let mut request = self
            .authorized(Method::GET, "/api/messages")
            .query(&[("limit", limit)]);
        if let Some(before) = before_seq {
            request = request.query(&[("before_seq", before)]);
        }
        send(request).await
    }

    pub async fn send_message(&self, body: &SendMessageRequest) -> Result<ChatMessage, ApiError> {
        let request = self.authorized(Method::POST, "/api/messages").json(body);
        send::<SendMessageResponse>(request)
            .await
            .map(|r| r.message)
    }

    pub async fn delete_message(&self, id: &str) -> Result<(), ApiError> {
        execute(self.authorized_item(Method::DELETE, "/api/messages", id))
            .await
            .map(drop)
    }

    pub async fn upload_media(
        &self,
        bytes: Vec<u8>,
        mime: &str,
        width: u32,
        height: u32,
    ) -> Result<UploadedMedia, ApiError> {
        if bytes.len() > MAX_MEDIA_BYTES {
            return Err(ApiError::MediaTooLarge);
        }
        let request = self.authorized(Method::POST, "/api/media");
        send(with_image(request, bytes, mime, width, height)).await
    }

    pub async fn download_media(&self, media_id: &str) -> Result<DownloadedMedia, ApiError> {
        self.download("/api/media", media_id).await
    }

    async fn download(&self, path: &str, id: &str) -> Result<DownloadedMedia, ApiError> {
        let request = self
            .authorized_item(Method::GET, path, id)
            .timeout(MEDIA_TIMEOUT);
        let mut response = execute(request).await?;
        let header = |name| response.headers().get(name)?.to_str().ok();
        let mime = header(CONTENT_TYPE).unwrap_or_default().to_owned();
        if header(CONTENT_LENGTH)
            .and_then(|v| v.parse::<usize>().ok())
            .is_some_and(|len| len > MAX_MEDIA_BYTES)
        {
            return Err(ApiError::MediaTooLarge);
        }
        let mut bytes = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(ApiError::Transport)? {
            if bytes.len() + chunk.len() > MAX_MEDIA_BYTES {
                return Err(ApiError::MediaTooLarge);
            }
            bytes.extend_from_slice(&chunk);
        }
        Ok(DownloadedMedia { bytes, mime })
    }

    pub async fn list_admin_users(&self) -> Result<Vec<AdminUser>, ApiError> {
        send::<AdminUsersResponse>(self.authorized(Method::GET, "/api/admin/users"))
            .await
            .map(|r| r.users)
    }

    pub async fn revoke_user(&self, user_id: &str) -> Result<(), ApiError> {
        let request = self.authorized(Method::POST, "/api/admin/revoke");
        execute(request.json(&UserBody { user_id })).await.map(drop)
    }

    /// Devolve o acesso a quem foi revogado.
    pub async fn restore_user(&self, user_id: &str) -> Result<(), ApiError> {
        let request = self.authorized(Method::POST, "/api/admin/restore");
        execute(request.json(&UserBody { user_id })).await.map(drop)
    }

    /// Pendentes e aprovados que ainda não entraram, dos mais antigos aos mais novos.
    pub async fn list_access_requests(&self) -> Result<Vec<AccessRequest>, ApiError> {
        let request = self.authorized(Method::GET, "/api/admin/requests");
        match send::<AccessRequestsResponse>(request).await {
            Ok(response) => Ok(response.requests),
            // Um servidor anterior aos pedidos: a lista de membros ainda vale.
            Err(ApiError::Status { status: 404, .. }) => Ok(Vec::new()),
            Err(error) => Err(error),
        }
    }

    pub async fn approve_request(&self, email: &str) -> Result<(), ApiError> {
        let request = self.authorized(Method::POST, "/api/admin/approve");
        execute(request.json(&EmailBody { email })).await.map(drop)
    }

    /// Apaga o pedido, ou a aprovação de quem ainda não entrou.
    pub async fn refuse_request(&self, email: &str) -> Result<(), ApiError> {
        let request = self.authorized(Method::POST, "/api/admin/refuse");
        execute(request.json(&EmailBody { email })).await.map(drop)
    }

    fn endpoint(&self, path: &str) -> Url {
        let mut url = self.server.clone();
        url.set_path(&format!(
            "{}{path}",
            self.server.path().trim_end_matches('/')
        ));
        url
    }

    fn request(&self, method: Method, path: &str) -> RequestBuilder {
        self.http.request(method, self.endpoint(path))
    }

    pub(crate) fn authorized(&self, method: Method, path: &str) -> RequestBuilder {
        self.authorize(self.request(method, path))
    }

    /// `path/<id>`, com o id escapado para não alcançar outra rota.
    fn authorized_item(&self, method: Method, path: &str, id: &str) -> RequestBuilder {
        let mut url = self.endpoint(path);
        url.path_segments_mut()
            .expect("URL http(s) sempre tem caminho")
            .push(id);
        self.authorize(self.http.request(method, url))
    }

    fn authorize(&self, request: RequestBuilder) -> RequestBuilder {
        match &self.token {
            Some(token) => request.bearer_auth(token.expose()),
            None => request,
        }
    }
}

fn with_image(
    request: RequestBuilder,
    bytes: Vec<u8>,
    mime: &str,
    width: u32,
    height: u32,
) -> RequestBuilder {
    request
        .timeout(MEDIA_TIMEOUT)
        .header(CONTENT_TYPE, mime)
        .header("X-Media-Width", width)
        .header("X-Media-Height", height)
        .body(bytes)
}

fn parse_server(server: &str) -> Result<Url, ApiError> {
    let url = Url::parse(server).map_err(|_| ApiError::InvalidServer("não é uma URL absoluta"))?;
    let is_local = matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"));
    match url.scheme() {
        "https" => {}
        "http" if is_local => {}
        "http" => {
            return Err(ApiError::InvalidServer(
                "http só é aceito em localhost; use https",
            ));
        }
        _ => return Err(ApiError::InvalidServer("o esquema deve ser https")),
    }
    if !url.username().is_empty() || url.password().is_some() || url.query().is_some() {
        return Err(ApiError::InvalidServer(
            "não inclua credenciais nem query string",
        ));
    }
    Ok(url)
}

pub(crate) async fn execute(request: RequestBuilder) -> Result<reqwest::Response, ApiError> {
    let response = request.send().await.map_err(ApiError::Transport)?;
    let status = response.status();
    if status.is_success() {
        return Ok(response);
    }
    // O campo `detail` é ignorado de propósito: pode ecoar trechos do SDP.
    let code = match response.json::<ErrorBody>().await {
        Ok(ErrorBody {
            error,
            code: Some(code),
        }) => format!("{error}/{code}"),
        Ok(ErrorBody { error, code: None }) => error,
        Err(_) => "sem_detalhes".to_owned(),
    };
    Err(ApiError::Status {
        status: status.as_u16(),
        code,
    })
}

pub(crate) async fn send<T: DeserializeOwned>(request: RequestBuilder) -> Result<T, ApiError> {
    execute(request)
        .await?
        .json()
        .await
        .map_err(ApiError::Decode)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_never_reveals_the_token() {
        let client =
            SfuClient::new("https://voz.example", Some(Secret::new("valor-sensivel"))).unwrap();
        assert!(!format!("{client:?}").contains("valor-sensivel"));
    }

    #[test]
    fn builds_urls_from_any_base() {
        let url = |s| SfuClient::new(s, None).unwrap().websocket_url();
        assert_eq!(url("https://voz.example"), "wss://voz.example/api/ws");
        assert_eq!(
            url("https://voz.example/base/"),
            "wss://voz.example/base/api/ws"
        );
        assert_eq!(url("http://localhost:8787"), "ws://localhost:8787/api/ws");
        let client = SfuClient::new("https://voz.example/base", None).unwrap();
        assert_eq!(
            client.login_url(5000, "s", "c"),
            "https://voz.example/base/desktop/login?port=5000&state=s&challenge=c"
        );
    }

    #[test]
    fn item_ids_cannot_reach_other_routes() {
        let client = SfuClient::new("https://voz.example/base", None).unwrap();
        let path = |id| {
            let request = client.authorized_item(Method::DELETE, "/api/messages", id);
            request.build().unwrap().url().path().to_owned()
        };
        assert_eq!(path("m_1-a"), "/base/api/messages/m_1-a");
        assert_eq!(
            path("../admin?x#y"),
            "/base/api/messages/..%2Fadmin%3Fx%23y"
        );
        assert_eq!(path(".."), "/base/api/messages");
    }

    #[test]
    fn refuses_to_send_tokens_in_the_clear() {
        for bad in [
            "http://voz.example",
            "ftp://voz.example",
            "voz.example",
            "https://a:b@c.example",
        ] {
            assert!(SfuClient::new(bad, None).is_err(), "{bad}");
        }
    }
}
