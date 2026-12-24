//! Login com Google pelo navegador do sistema (RFC 8252, com PKCE).
//!
//! O navegador volta para um listener que só existe durante o login e só ouve
//! em `127.0.0.1`. Código, verificador e token nunca entram em logs ou erros.

use std::io;
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use disgracord_net::sfu_client::{ApiError, DesktopSession, Secret, SfuClient};
use disgracord_protocol::PROTOCOL_VERSION;
use reqwest::Url;
use sha2::{Digest as _, Sha256};
use subtle::ConstantTimeEq as _;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinSet;
use tokio::time::{sleep, timeout};
use windows::Win32::System::Com::{
    COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, CoInitializeEx, CoUninitialize,
};
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
use windows::core::{HSTRING, PCWSTR, w};

/// Quanto a pessoa tem para concluir no navegador.
const LOGIN_TIMEOUT: Duration = Duration::from_secs(5 * 60);
const CONNECTION_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_REQUEST: usize = 8 * 1024;
/// Navegadores abrem conexões de reserva; mais que isto não é um navegador.
const MAX_CONNECTIONS: usize = 16;

#[derive(Debug, thiserror::Error)]
pub enum LoginError {
    #[error(transparent)]
    Api(#[from] ApiError),
    #[error("o servidor usa outra versão do Disgraçord; atualize o programa ou o servidor")]
    IncompatibleServer,
    #[error("não foi possível abrir o navegador")]
    Browser,
    #[error("não foi possível preparar o login neste computador: {0}")]
    Local(#[from] io::Error),
    #[error("o tempo para concluir o login acabou; tente de novo")]
    TimedOut,
    #[error("login cancelado")]
    Cancelled,
    #[error("seu acesso a este servidor foi revogado")]
    Revoked,
    #[error("este e-mail não tem acesso a este servidor; peça a um administrador para liberá-lo")]
    NotAllowed,
    #[error("seu pedido de entrada foi enviado; quando um administrador aprovar, entre de novo")]
    ApprovalPending,
    #[error("o login não foi concluído; tente de novo")]
    Failed,
}

/// Como o endereço de login chega à pessoa.
pub type Browser = fn(&str) -> io::Result<()>;

/// O login inteiro. Descartar o future fecha a porta.
pub async fn sign_in(client: SfuClient, browser: Browser) -> Result<DesktopSession, LoginError> {
    // Antes do navegador: um endereço errado é avisado aqui, e não lá.
    let health = client.health().await?;
    if health.protocol_version != PROTOCOL_VERSION {
        return Err(LoginError::IncompatibleServer);
    }
    let loopback = Loopback::bind().await?;
    let url = client.login_url(
        loopback.port()?,
        &loopback.state,
        &challenge(&loopback.verifier),
    );
    tokio::task::spawn_blocking(move || browser(&url))
        .await
        .map_err(|_| LoginError::Browser)?
        .map_err(|_| LoginError::Browser)?;
    let (code, verifier) = timeout(LOGIN_TIMEOUT, loopback.wait())
        .await
        .map_err(|_| LoginError::TimedOut)??;
    client
        .redeem_login(&code, &verifier)
        .await
        .map_err(|error| match &error {
            ApiError::Status { code, .. } if code == "revoked" => LoginError::Revoked,
            ApiError::Status { code, .. } if code == "invalid_code" => LoginError::Failed,
            _ => error.into(),
        })
}

/// A volta do navegador.
struct Loopback {
    listener: TcpListener,
    state: String,
    verifier: Secret,
}

impl Loopback {
    async fn bind() -> io::Result<Self> {
        Ok(Self {
            listener: TcpListener::bind(("127.0.0.1", 0)).await?,
            state: random_token()?,
            verifier: Secret::new(random_token()?),
        })
    }

    fn port(&self) -> io::Result<u16> {
        Ok(self.listener.local_addr()?.port())
    }

    /// Espera o callback com o `state` certo e devolve código e verificador.
    async fn wait(self) -> Result<(Secret, Secret), LoginError> {
        // Em paralelo: uma conexão aberta e muda não pode segurar o callback.
        let mut connections = JoinSet::new();
        loop {
            tokio::select! {
                accepted = self.listener.accept(), if connections.len() < MAX_CONNECTIONS => {
                    match accepted {
                        Ok((stream, _)) => {
                            connections.spawn(answer(stream, self.state.clone()));
                        }
                        // Costuma ser só daquela conexão. A pausa evita um laço
                        // cheio se não for.
                        Err(_) => sleep(Duration::from_millis(100)).await,
                    }
                }
                Some(done) = connections.join_next() => {
                    if let Ok(Some(outcome)) = done {
                        return outcome.map(|code| (code, self.verifier));
                    }
                }
            }
        }
    }
}

/// Atende uma requisição. `None` se não era o callback deste login.
async fn answer(mut stream: TcpStream, state: String) -> Option<Result<Secret, LoginError>> {
    let head = timeout(CONNECTION_TIMEOUT, read_head(&mut stream))
        .await
        .ok()??;
    let outcome = parse_callback(&head, &state);
    let (status, text) = match &outcome {
        Some(Ok(_)) => ("200 OK", "Login concluído. Volte ao Disgraçord."),
        Some(Err(LoginError::ApprovalPending)) => (
            "200 OK",
            "Pedido de entrada enviado. Quando um administrador aprovar, entre de novo pelo Disgraçord.",
        ),
        Some(Err(_)) => (
            "200 OK",
            "O login não foi concluído. Volte ao Disgraçord para tentar de novo.",
        ),
        None => ("404 Not Found", "Página não encontrada."),
    };
    // Sem a página, o login vale do mesmo jeito.
    let _ = timeout(CONNECTION_TIMEOUT, async {
        stream.write_all(page(status, text).as_bytes()).await?;
        stream.shutdown().await
    })
    .await;
    outcome
}

/// Lê até o fim dos cabeçalhos, com teto de tamanho.
async fn read_head(stream: &mut TcpStream) -> Option<String> {
    let mut data = Vec::new();
    let mut chunk = [0; 1024];
    while !data.windows(4).any(|w| w == b"\r\n\r\n") {
        let read = stream.read(&mut chunk).await.ok()?;
        if read == 0 || data.len() + read > MAX_REQUEST {
            return None;
        }
        data.extend_from_slice(&chunk[..read]);
    }
    String::from_utf8(data).ok()
}

fn parse_callback(head: &str, state: &str) -> Option<Result<Secret, LoginError>> {
    let mut line = head.lines().next()?.split(' ');
    let (method, target) = (line.next()?, line.next()?);
    if method != "GET" || !target.starts_with("/callback?") {
        return None;
    }
    let url = Url::parse(&format!("http://127.0.0.1{target}")).ok()?;
    let query = |name: &str| {
        url.query_pairs()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.into_owned())
    };
    // Tempo constante: a resposta não ajuda a adivinhar o `state`.
    if !bool::from(query("state")?.as_bytes().ct_eq(state.as_bytes())) {
        return None;
    }
    Some(match (query("error").as_deref(), query("code")) {
        (None, Some(code)) if !code.is_empty() => Ok(Secret::new(code)),
        (Some("access_denied"), _) => Err(LoginError::Cancelled),
        (Some("revoked"), _) => Err(LoginError::Revoked),
        (Some("not_allowed"), _) => Err(LoginError::NotAllowed),
        (Some("approval_pending"), _) => Err(LoginError::ApprovalPending),
        _ => Err(LoginError::Failed),
    })
}

fn page(status: &str, text: &str) -> String {
    let body = format!(
        "<!doctype html><html lang=\"pt-BR\"><meta charset=\"utf-8\"><title>Disgraçord</title>\
         <style>body{{margin:0;min-height:100vh;display:grid;place-items:center;\
         background:#141414;color:#f5f5f5;font:16px system-ui}}</style><p>{text}</p></html>"
    );
    format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\n\
         Cache-Control: no-store\r\nReferrer-Policy: no-referrer\r\n\
         Content-Security-Policy: default-src 'none'; style-src 'unsafe-inline'\r\n\
         Connection: close\r\n\r\n{body}",
        body.len()
    )
}

/// 32 bytes aleatórios em 43 caracteres.
fn random_token() -> io::Result<String> {
    let mut bytes = [0; 32];
    getrandom::fill(&mut bytes).map_err(io::Error::other)?;
    Ok(URL_SAFE_NO_PAD.encode(bytes))
}

/// `code_challenge` do método S256.
fn challenge(verifier: &Secret) -> String {
    URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.expose()))
}

/// O `ShellExecuteW` também abriria programas: só passa endereço web.
fn is_web_url(url: &str) -> bool {
    Url::parse(url).is_ok_and(|url| match url.scheme() {
        "https" => url.has_host(),
        "http" => matches!(url.host_str(), Some("localhost" | "127.0.0.1")),
        _ => false,
    })
}

/// Abre no navegador padrão. Pode demorar: chame fora do runtime.
pub fn open_browser(url: &str) -> io::Result<()> {
    if !is_web_url(url) {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let url = HSTRING::from(url);
    // SAFETY: os textos vivem durante a chamada, e o COM só é encerrado se esta
    // thread o iniciou.
    let result = unsafe {
        let com = CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE);
        let result = ShellExecuteW(
            None,
            w!("open"),
            &url,
            PCWSTR::null(),
            PCWSTR::null(),
            SW_SHOWNORMAL,
        );
        if com.is_ok() {
            CoUninitialize();
        }
        result
    };
    // Até 32 são códigos de erro.
    if result.0 as usize > 32 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn get(port: u16, target: &str) -> String {
        let mut stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        let request = format!("GET {target} HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n");
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut reply = String::new();
        stream.read_to_string(&mut reply).await.unwrap();
        reply
    }

    #[test]
    fn pkce_matches_rfc_7636() {
        let verifier = Secret::new("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk");
        assert_eq!(
            challenge(&verifier),
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        );
        assert_eq!(random_token().unwrap().len(), 43);
    }

    #[tokio::test]
    async fn only_the_right_state_finishes_the_login() {
        let loopback = Loopback::bind().await.unwrap();
        let (port, state) = (loopback.port().unwrap(), loopback.state.clone());
        let wait = tokio::spawn(loopback.wait());
        // Conexão de reserva do navegador, que nunca envia nada.
        let _idle = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        for wrong in [
            "/favicon.ico".to_owned(),
            "/callback?code=abc".to_owned(),
            format!("/callback?code=abc&state={}", "x".repeat(43)),
            format!("/outra?code=abc&state={state}"),
        ] {
            assert!(get(port, &wrong).await.starts_with("HTTP/1.1 404"));
        }
        let reply = get(port, &format!("/callback?code=a%2Db&state={state}")).await;
        assert!(reply.contains("Login concluído"));
        assert_eq!(wait.await.unwrap().unwrap().0.expose(), "a-b");
    }

    #[test]
    fn errors_from_the_browser_are_told_apart() {
        for (code, expected) in [
            ("revoked", "revogado"),
            ("not_allowed", "este e-mail não tem acesso"),
            ("approval_pending", "pedido de entrada foi enviado"),
            ("access_denied", "cancelado"),
            ("outro", "não foi concluído"),
        ] {
            let head = format!("GET /callback?error={code}&state=s HTTP/1.1\r\n\r\n");
            let error = parse_callback(&head, "s").unwrap().unwrap_err();
            assert!(error.to_string().contains(expected), "{error}");
        }
    }

    #[tokio::test]
    async fn cancelling_frees_the_port() {
        let loopback = Loopback::bind().await.unwrap();
        let port = loopback.port().unwrap();
        let wait = tokio::spawn(loopback.wait());
        assert!(get(port, "/").await.starts_with("HTTP/1.1 404"));
        wait.abort();
        assert!(wait.await.unwrap_err().is_cancelled());
        TcpListener::bind(("127.0.0.1", port)).await.unwrap();
    }

    #[test]
    fn only_web_addresses_reach_the_shell() {
        assert!(is_web_url("https://voz.example/desktop/login?port=1"));
        assert!(is_web_url("http://localhost:8787/x"));
        for bad in [
            "http://voz.example",
            "file:///C:/Windows/x.exe",
            "calc.exe",
            "ms-settings:",
        ] {
            assert!(!is_web_url(bad), "{bad}");
        }
    }
}
