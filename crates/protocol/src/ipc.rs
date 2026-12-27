//! Contrato entre o daemon e a interface pelo Named Pipe.
//!
//! Cada frame é um `u32` little-endian com o tamanho, seguido de JSON UTF-8. A
//! interface envia [`IpcHello`]; o daemon responde com [`IpcWelcome`] ou, se as
//! versões forem diferentes, com [`IpcVersionMismatch`] e fecha. Depois disso só
//! trafegam [`IpcCommand`] em um sentido e [`IpcEvent`] no outro.

use std::collections::BTreeMap;

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::{AccessRequest, AdminUser, ChatMessage, ParticipantState, Role};

pub const IPC_PROTOCOL_VERSION: u32 = 6;
/// Tamanho máximo do JSON de um frame.
pub const MAX_IPC_FRAME: usize = 4 * 1024 * 1024;
/// Maior PNG que cabe em `SendMessage::image_rgba_png` (vai em base64). Acima
/// disso a interface deve gravar um arquivo e usar `image_path`.
pub const MAX_INLINE_PNG: usize = 2_900_000;

#[derive(Debug, thiserror::Error)]
pub enum FrameError {
    #[error("frame de {0} bytes excede o limite do IPC")]
    TooLarge(usize),
    #[error("frame vazio")]
    Empty,
    #[error("JSON inválido no IPC: {0}")]
    Json(#[from] serde_json::Error),
}

/// Serializa com o prefixo de tamanho.
pub fn encode_frame<T: Serialize>(value: &T) -> Result<Vec<u8>, FrameError> {
    let mut frame = vec![0; 4];
    serde_json::to_writer(&mut frame, value)?;
    let len = frame.len() - 4;
    if len > MAX_IPC_FRAME {
        return Err(FrameError::TooLarge(len));
    }
    frame[..4].copy_from_slice(&(len as u32).to_le_bytes());
    Ok(frame)
}

/// Valida o prefixo antes de alocar qualquer coisa.
pub fn frame_len(prefix: [u8; 4]) -> Result<usize, FrameError> {
    match u32::from_le_bytes(prefix) as usize {
        0 => Err(FrameError::Empty),
        len if len > MAX_IPC_FRAME => Err(FrameError::TooLarge(len)),
        len => Ok(len),
    }
}

pub fn decode_frame<T: DeserializeOwned>(payload: &[u8]) -> Result<T, FrameError> {
    Ok(serde_json::from_slice(payload)?)
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct IpcHello {
    pub ipc_version: u32,
    pub client_pid: u32,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct IpcWelcome {
    pub ipc_version: u32,
    pub daemon_version: String,
    pub snapshot: DaemonSnapshot,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct IpcVersionMismatch {
    pub ipc_version: u32,
    pub daemon_version: String,
}

/// Interface → daemon.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "type", content = "data", rename_all = "snake_case")]
pub enum IpcCommand {
    /// Abre o navegador para entrar com o Google. Substitui um login em andamento.
    LoginWithGoogle {
        server_url: String,
    },
    CancelLogin,
    /// Encerra a sessão no servidor, apaga a credencial local e desconecta.
    Logout,
    UpdateProfile {
        display_name: String,
        bio: String,
    },
    SetAvatar {
        image_path: String,
    },
    RemoveAvatar,
    /// A resposta é um `MediaReady` ou `MediaError` com o mesmo id.
    FetchAvatar {
        avatar_id: String,
    },
    JoinVoice,
    LeaveVoice,
    SetMuted(bool),
    SetDeafened(bool),
    ToggleMuted,
    ToggleDeafened,
    SetNoiseSuppression(bool),
    SetInputGain(f32),
    SetVadThreshold(f32),
    /// `None` segue o dispositivo padrão do Windows.
    SetInputDevice(Option<String>),
    SetOutputDevice(Option<String>),
    RefreshDevices,
    SetUserVolume {
        user_id: String,
        volume: f32,
    },
    SetUserLocalMute {
        user_id: String,
        muted: bool,
    },
    /// Devolve o próprio microfone no fone. Enquanto ativo, a sala não ouve nada.
    SetMicTest(bool),
    SetHotkeys(HotkeySettings),
    SetMinimizeBehavior(MinimizeBehavior),
    SetNotificationsEnabled(bool),
    /// Com um jogo em primeiro plano, os outros programas cedem a vez.
    SetGamePriority(bool),
    /// A interface mudou a prioridade de abertura no Windows: ler de novo.
    RefreshGameLaunch,
    /// A janela ganhou ou perdeu o foco. Vale até a conexão fechar.
    SetWindowFocused(bool),
    LoadOlderMessages {
        before_seq: Option<i64>,
        limit: u32,
    },
    SendMessage {
        body: String,
        reply_to: Option<String>,
        image_path: Option<String>,
        /// Arquivo PNG colado com Ctrl+V, em base64 no JSON (ver [`MAX_INLINE_PNG`]).
        #[serde(default, with = "base64_bytes")]
        image_rgba_png: Option<Vec<u8>>,
    },
    DeleteMessage {
        id: String,
    },
    FetchMedia {
        media_id: String,
    },
    /// Enviado antes de a interface encerrar.
    SaveUiState(UiState),
    MarkChatRead {
        last_seq: i64,
    },
    /// A resposta é `AccessRequestsLoaded` seguido de `AdminUsersLoaded`.
    AdminListUsers,
    AdminRevokeUser {
        user_id: String,
    },
    AdminRestoreUser {
        user_id: String,
    },
    AdminApproveRequest {
        email: String,
    },
    /// Também desfaz a aprovação de quem ainda não entrou.
    AdminRefuseRequest {
        email: String,
    },
    /// A resposta é `ScreenSourcesLoaded` ou `ScreenSourcesFailed`.
    ListScreenSources,
    /// Exige estar na chamada. Substitui o compartilhamento em andamento.
    StartScreenShare {
        source_id: String,
    },
    StopScreenShare,
    /// Mostra a tela da pessoa. Exige estar na chamada.
    WatchScreen {
        user_id: String,
        /// Placa de vídeo da interface (o LUID), para mostrar a tela dentro dela
        /// no lugar da que estiver lá. `None` abre uma janela separada, ou leva
        /// para uma a tela que está na interface.
        adapter: Option<i64>,
    },
    StopWatching {
        user_id: String,
    },
    CheckForUpdate,
    ApplyUpdate,
    ShutdownDaemon,
}

/// Daemon → interface.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "type", content = "data", rename_all = "snake_case")]
pub enum IpcEvent {
    Snapshot(Box<DaemonSnapshot>),
    PresenceChanged(Vec<ParticipantState>),
    VoiceStateChanged(LocalVoiceState),
    /// Cerca de 15 vezes por segundo, só com áudio ativo.
    SpeakingLevels(Vec<SpeakingLevel>),
    /// Uma vez por segundo.
    Diagnostics(DaemonDiagnostics),
    MessagesLoaded {
        messages: Vec<ChatMessage>,
        has_more: bool,
        next_before_seq: Option<i64>,
        /// `true` para histórico mais antigo; `false` substitui a lista inteira.
        prepend: bool,
    },
    MessageReceived(ChatMessage),
    MessageDeleted {
        id: String,
    },
    /// Imagem do chat ou avatar disponível em disco.
    MediaReady {
        media_id: String,
        local_path: String,
        width: u32,
        height: u32,
    },
    MediaError {
        media_id: String,
        message: String,
    },
    DevicesUpdated(AudioDeviceList),
    AdminUsersLoaded(Vec<AdminUser>),
    /// Quantos pedidos de entrada esperam resposta.
    AccessRequestCount(u32),
    AccessRequestsLoaded(Vec<AccessRequest>),
    /// Só aqui, e não no snapshot: envelhece em segundos e pesa megabytes.
    ScreenSourcesLoaded(Vec<ScreenSource>),
    ScreenSourcesFailed {
        message: String,
    },
    ScreenStateChanged(LocalScreenState),
    GameChanged(GameStatus),
    UpdateStatus(UpdateInfo),
    Toast {
        level: ToastLevel,
        /// Uma segunda linha, se houver, detalha a primeira.
        message: String,
    },
    Error {
        message: String,
    },
    /// O ícone da bandeja foi clicado com a interface já aberta.
    FocusWindow,
}

/// Tudo que a interface precisa para desenhar a primeira tela.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct DaemonSnapshot {
    /// `None`: mostrar a tela de entrada.
    pub account: Option<AccountInfo>,
    /// Esperando a pessoa concluir o login no navegador.
    pub login_in_progress: bool,
    pub connection: ConnectionState,
    pub participants: Vec<ParticipantState>,
    pub voice: LocalVoiceState,
    #[serde(default)]
    pub screen: LocalScreenState,
    pub settings: UserSettings,
    pub devices: AudioDeviceList,
    /// Mensagens mais recentes, da mais antiga para a mais nova.
    pub messages: Vec<ChatMessage>,
    pub has_more: bool,
    pub next_before_seq: Option<i64>,
    pub unread_count: u32,
    pub last_read_seq: i64,
    pub ui_state: UiState,
    pub update: UpdateInfo,
    /// Pedidos de entrada pendentes; sempre zero para quem não é administrador.
    #[serde(default)]
    pub access_requests: u32,
    #[serde(default)]
    pub game: GameStatus,
    /// O Windows abre os jogos protegidos com prioridade alta.
    #[serde(default)]
    pub game_launch: bool,
}

/// O jogo que está com a prioridade. Só trafega neste computador.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GameStatus {
    /// O daemon consegue vigiar jogos.
    pub available: bool,
    /// Nome do executável, sem a extensão.
    pub game: Option<String>,
    pub cores: GameCores,
}

/// Em que núcleos o jogo roda.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GameCores {
    /// Todos alcançam o mesmo cache: não há o que escolher.
    #[default]
    All,
    /// O programa o levou para o CCD com 3D V-Cache.
    VCache,
    /// O Windows, com o driver da AMD, já prefere o CCD com 3D V-Cache.
    VCacheByWindows,
    /// O driver não age e o jogo é protegido: os outros programas saíram do caminho.
    OthersMoved,
    /// Há um CCD com 3D V-Cache, e ainda não se sabe se o jogo está nele.
    Undecided,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountInfo {
    pub server_url: String,
    pub user_id: String,
    pub display_name: String,
    pub bio: String,
    pub avatar_id: Option<String>,
    pub role: Role,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum ConnectionState {
    #[default]
    LoggedOut,
    Connecting,
    Connected,
    Reconnecting,
    /// O servidor recusou o acesso; não há novas tentativas.
    Rejected {
        reason: String,
    },
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocalVoiceState {
    pub in_voice: bool,
    /// A mídia está fluindo (ICE e DTLS de pé).
    pub connected: bool,
    pub muted: bool,
    pub deafened: bool,
    /// Há tecla de falar configurada: só transmite com ela pressionada.
    pub push_to_talk: bool,
    pub mic_test: bool,
}

/// Telas enviadas e recebidas por este computador.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocalScreenState {
    pub share: ScreenShareStatus,
    /// A fonte compartilhada é um monitor inteiro, e não uma janela.
    pub sharing_monitor: bool,
    pub watching: Vec<WatchedScreen>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum ScreenShareStatus {
    #[default]
    Stopped,
    /// Também durante uma reconexão. `problem` explica por que ainda não
    /// conectou.
    Starting {
        problem: Option<String>,
    },
    Live {
        fps: u32,
        kbps: u32,
    },
    /// Fica até a próxima tentativa ou até sair da chamada.
    Failed {
        message: String,
    },
}

impl ScreenShareStatus {
    pub fn is_active(&self) -> bool {
        matches!(self, Self::Starting { .. } | Self::Live { .. })
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WatchedScreen {
    pub user_id: String,
    /// Recebendo imagem; falso enquanto conecta.
    pub live: bool,
    /// A conexão deste computador não comporta o vídeo.
    pub overloaded: bool,
    pub view: ScreenView,
}

/// Onde uma tela assistida aparece.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ScreenView {
    /// Em uma janela do próprio processo de tela.
    #[default]
    Window,
    /// Dentro da interface. `surface` é o nome da imagem (ver
    /// [`surface`](crate::surface)), assim que existir.
    Embedded { surface: Option<String> },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScreenSourceKind {
    Monitor,
    Window,
}

/// Monitor ou janela que pode ser compartilhado.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScreenSource {
    pub id: String,
    pub kind: ScreenSourceKind,
    pub title: String,
    /// Nome do programa; vazio para monitores.
    pub app: String,
    pub width: u32,
    pub height: u32,
    pub primary: bool,
    /// Só há imagem depois de a janela ser restaurada.
    pub minimized: bool,
    /// JPEG em base64.
    pub thumbnail: Option<String>,
}

/// O título de uma janela é dado pessoal e não pode chegar a um log.
impl std::fmt::Debug for ScreenSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ScreenSource")
            .field("id", &self.id)
            .field("kind", &self.kind)
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SpeakingLevel {
    pub user_id: String,
    /// RMS de `0.0..=1.0`: do próprio microfone ou da voz recebida do
    /// participante, antes do volume escolhido para ele.
    pub level: f32,
    pub speaking: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct DaemonDiagnostics {
    pub private_mb: f32,
    pub cpu_ms_per_s: f32,
    pub ice_connected: bool,
    pub ws_connected: bool,
    pub tx_kbps: f32,
    pub rx_peers: u32,
    pub per_peer: Vec<PeerDiagnostics>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct PeerDiagnostics {
    pub user_id: String,
    pub jitter_ms: f32,
    pub buffer_ms: f32,
    pub packets_received: u64,
    pub packets_lost: u64,
    pub fec_recovered: u64,
    pub underruns: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AudioDeviceList {
    pub inputs: Vec<AudioDevice>,
    pub outputs: Vec<AudioDevice>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AudioDevice {
    pub id: String,
    pub name: String,
    pub is_default: bool,
    pub is_likely_bluetooth_handsfree: bool,
}

/// Identidade dos executáveis para o Windows (`AppUserModelID`). O
/// instalador põe a mesma nos atalhos.
pub const APP_ID: &str = "Disgracord.Desktop";

/// Repositório oficial, de onde as versões assinadas são baixadas por padrão.
pub const DEFAULT_UPDATE_REPO: &str = "adeuan-anjos/disgracord";

/// Preferências persistidas em `config.toml`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct UserSettings {
    /// Último servidor usado, para preencher a tela de entrada.
    pub last_server: Option<String>,
    pub input_device: Option<String>,
    pub output_device: Option<String>,
    pub noise_suppression: bool,
    /// `0.0..=2.0`
    pub input_gain: f32,
    /// `0.0..=1.0`
    pub vad_threshold: f32,
    /// `owner/repo` no GitHub; vazio desativa as atualizações.
    pub update_repo: String,
    /// Avisos do Windows para mensagens novas.
    pub notifications_enabled: bool,
    /// Dar ao jogo em primeiro plano a preferência sobre os outros programas.
    pub game_priority: bool,
    pub hotkeys: HotkeySettings,
    pub minimize_behavior: MinimizeBehavior,
    /// Volume por `user_id`, `0.0..=2.0`.
    pub user_volumes: BTreeMap<String, f32>,
    pub local_mutes: std::collections::BTreeSet<String>,
}

impl Default for UserSettings {
    fn default() -> Self {
        Self {
            last_server: None,
            input_device: None,
            output_device: None,
            noise_suppression: true,
            input_gain: 1.0,
            vad_threshold: 0.5,
            update_repo: DEFAULT_UPDATE_REPO.to_owned(),
            notifications_enabled: true,
            game_priority: true,
            hotkeys: HotkeySettings::default(),
            minimize_behavior: MinimizeBehavior::default(),
            user_volumes: BTreeMap::new(),
            local_mutes: Default::default(),
        }
    }
}

/// Atalhos no formato `F9`, `Ctrl+Shift+M` ou `XButton1`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct HotkeySettings {
    pub mute: Option<String>,
    pub deafen: Option<String>,
    pub ptt: Option<String>,
    /// Usa `RegisterHotKey`, que funciona sobre jogos elevados mas consome a tecla.
    pub use_register_hotkey_fallback: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct MinimizeBehavior {
    pub quit_delay_secs: u32,
    pub auto_close_on_fullscreen_game: bool,
}

impl Default for MinimizeBehavior {
    fn default() -> Self {
        Self {
            quit_delay_secs: 25,
            auto_close_on_fullscreen_game: true,
        }
    }
}

/// O que a interface precisa reencontrar ao ser reaberta.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct UiState {
    pub draft_text: String,
    pub reply_to: Option<String>,
    pub scroll_anchor_seq: Option<i64>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateInfo {
    pub current_version: String,
    pub available_version: Option<String>,
    pub phase: UpdatePhase,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum UpdatePhase {
    #[default]
    Idle,
    Checking,
    UpToDate,
    Available,
    Downloading,
    /// O instalador vai rodar e reabrir o programa; a interface deve fechar.
    Restarting,
    Failed {
        message: String,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToastLevel {
    Info,
    Success,
    Warning,
    Error,
}

/// Um array JSON de números gastaria quase quatro bytes por byte.
mod base64_bytes {
    use base64::Engine;
    use base64::engine::general_purpose::STANDARD;
    use serde::{Deserialize, Deserializer, Serialize, Serializer, de::Error};

    pub fn serialize<S: Serializer>(value: &Option<Vec<u8>>, s: S) -> Result<S::Ok, S::Error> {
        value.as_ref().map(|b| STANDARD.encode(b)).serialize(s)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Option<Vec<u8>>, D::Error> {
        Option::<String>::deserialize(d)?
            .map(|text| STANDARD.decode(text).map_err(D::Error::custom))
            .transpose()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_are_length_prefixed_and_bounded() {
        let frame = encode_frame(&IpcCommand::SetMuted(true)).unwrap();
        let len = frame_len(frame[..4].try_into().unwrap()).unwrap();
        assert_eq!(len, frame.len() - 4);
        assert_eq!(&frame[4..], br#"{"type":"set_muted","data":true}"#);

        assert!(matches!(frame_len([0; 4]), Err(FrameError::Empty)));
        assert!(matches!(frame_len([0xFF; 4]), Err(FrameError::TooLarge(_))));
        assert!(matches!(
            encode_frame(&"x".repeat(MAX_IPC_FRAME)),
            Err(FrameError::TooLarge(_))
        ));
    }

    #[test]
    fn largest_inline_png_fits_in_a_frame() {
        let command = IpcCommand::SendMessage {
            body: "\u{1}".repeat(4_000),
            reply_to: None,
            image_path: None,
            image_rgba_png: Some(vec![0xAB; MAX_INLINE_PNG]),
        };
        let frame = encode_frame(&command).unwrap();
        let IpcCommand::SendMessage { image_rgba_png, .. } = decode_frame(&frame[4..]).unwrap()
        else {
            panic!("variante errada")
        };
        assert_eq!(image_rgba_png.unwrap(), vec![0xAB; MAX_INLINE_PNG]);
    }

    #[test]
    fn snapshots_without_screen_still_load() {
        let mut json = serde_json::to_value(DaemonSnapshot::default()).unwrap();
        json.as_object_mut().unwrap().remove("screen");
        json["participants"] = serde_json::json!([{
            "user_id": "u_1", "display_name": "Ana", "bio": "", "avatar_id": null,
            "role": "user", "online": true, "in_voice": true, "muted": false,
            "deafened": false, "sfu_session_id": null, "track_name": null,
        }]);
        let snapshot: DaemonSnapshot = serde_json::from_value(json).unwrap();
        assert_eq!(snapshot.participants[0].screen, None);
        assert_eq!(snapshot.screen, LocalScreenState::default());
    }

    #[test]
    fn access_requests_travel_by_email() {
        let command = IpcCommand::AdminApproveRequest {
            email: "ana@example.com".into(),
        };
        assert_eq!(
            serde_json::to_value(&command).unwrap(),
            serde_json::json!({
                "type": "admin_approve_request", "data": {"email": "ana@example.com"},
            })
        );
        assert_eq!(
            serde_json::to_value(IpcEvent::AccessRequestCount(2)).unwrap(),
            serde_json::json!({"type": "access_request_count", "data": 2})
        );
        let mut json = serde_json::to_value(DaemonSnapshot::default()).unwrap();
        json.as_object_mut().unwrap().remove("access_requests");
        let snapshot: DaemonSnapshot = serde_json::from_value(json).unwrap();
        assert_eq!(snapshot.access_requests, 0);
    }

    #[test]
    fn older_settings_files_still_load() {
        let settings: UserSettings = serde_json::from_str(r#"{"input_gain":1.5}"#).unwrap();
        assert_eq!(settings.input_gain, 1.5);
        assert!(settings.noise_suppression);
        assert!(settings.notifications_enabled);
        assert!(settings.game_priority);
    }
}
