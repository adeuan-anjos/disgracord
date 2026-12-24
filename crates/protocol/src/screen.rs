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

/// Conversa entre o daemon e o `disgracord-screen.exe`.
///
/// Tudo trafega em linhas JSON: a primeira da stdin é a configuração
/// ([`ShareSetup`](helper::ShareSetup) ou [`WatchSetup`](helper::WatchSetup),
/// conforme o subcomando), as seguintes são
/// [`HelperCommand`](helper::HelperCommand); a stdout só tem
/// [`HelperEvent`](helper::HelperEvent). O token nunca passa pela linha de
/// comando nem pelo ambiente, que outros processos conseguem ler.
pub mod helper {
    use serde::{Deserialize, Serialize};

    /// Sem `Debug`, para o token não chegar a um log.
    #[derive(Clone, Serialize, Deserialize)]
    pub struct ShareSetup {
        pub server_url: String,
        pub token: String,
        pub source_id: String,
    }

    /// Sem `Debug`, para o token não chegar a um log.
    #[derive(Clone, Serialize, Deserialize)]
    pub struct WatchSetup {
        pub server_url: String,
        pub token: String,
        pub user_id: String,
        /// Para o título da janela.
        pub display_name: String,
        /// Placa de vídeo da interface, para mostrar a tela dentro dela. `None`
        /// abre uma janela.
        pub adapter: Option<i64>,
    }

    /// O fim da stdin equivale a `Stop`.
    #[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(rename_all = "snake_case")]
    pub enum HelperCommand {
        Stop,
        /// Só em `watch`: quem compartilha trocou de sessão.
        Refresh,
        /// Só em `share`, como o seguinte: mostra a própria tela, sem usar a rede.
        /// `adapter` é como em `WatchSetup`.
        OpenPreview {
            adapter: Option<i64>,
        },
        ClosePreview,
        /// Leva para uma janela a tela mostrada dentro da interface.
        OpenWindow,
    }

    #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(tag = "event", rename_all = "snake_case")]
    pub enum HelperEvent {
        Connected,
        /// Sem conexão; uma nova tentativa segue sozinha. `reason`, quando há, já
        /// serve para mostrar à pessoa.
        Reconnecting {
            reason: Option<String>,
        },
        /// Só em `watch`: a conexão não comporta (ou voltou a comportar) o vídeo.
        Overloaded {
            active: bool,
        },
        /// Só em `watch`: a tela vai aparecer dentro da interface, na imagem com este
        /// nome (ver [`surface`](crate::surface)), ou em uma janela.
        View {
            surface: Option<String>,
        },
        /// Só em `share`: a prévia abriu, com `surface` como em `View`, ou fechou
        /// por qualquer motivo. `problem`, quando há, já serve para mostrar à pessoa.
        Preview {
            open: bool,
            surface: Option<String>,
            problem: Option<String>,
        },
        /// Uma vez por segundo enquanto conectado.
        Stats {
            fps: u32,
            kbps: u32,
        },
        /// O último evento.
        Ended {
            reason: EndReason,
        },
    }

    #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(tag = "kind", rename_all = "snake_case")]
    pub enum EndReason {
        Stopped,
        /// A janela compartilhada foi fechada ou o monitor foi desconectado.
        SourceClosed,
        /// Quem assistia fechou a janela.
        WindowClosed,
        /// A pessoa parou de compartilhar.
        NotSharing,
        /// `message` já serve para mostrar à pessoa.
        Failed {
            message: String,
        },
    }

    /// Saída de `disgracord-screen list`; os demais campos são ignorados.
    #[derive(Clone, Serialize, Deserialize)]
    pub struct SourceList {
        pub sources: Vec<crate::ipc::ScreenSource>,
    }
}
