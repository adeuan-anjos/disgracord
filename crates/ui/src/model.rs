//! Estado recebido do daemon e as regras de apresentação, sem desenho.

use std::collections::{HashMap, HashSet};

use disgracord_protocol::ipc::{
    AccountInfo, AudioDevice, AudioDeviceList, ConnectionState, DaemonDiagnostics, DaemonSnapshot,
    GameCores, GameStatus, LocalScreenState, LocalVoiceState, ScreenShareStatus, ScreenView,
    SpeakingLevel, UpdateInfo, UpdatePhase, UserSettings,
};
use disgracord_protocol::{
    AccessRequest, AdminUser, ChatMessage, MAX_BIO, MAX_DISPLAY_NAME, ParticipantState, Role,
};
use jiff::tz::TimeZone;
use jiff::{Timestamp, Zoned};

/// Mensagens da mesma pessoa neste intervalo ficam no mesmo grupo.
const GROUP_GAP_MS: i64 = 5 * 60 * 1000;
/// Passos do medidor do microfone: menos que isso não muda o desenho.
const LEVEL_STEPS: f32 = 24.0;
pub const MAX_MESSAGE_CHARS: usize = 4_000;

#[derive(Default)]
pub struct Model {
    pub account: Option<AccountInfo>,
    pub login_in_progress: bool,
    pub connection: ConnectionState,
    pub participants: Vec<ParticipantState>,
    pub voice: LocalVoiceState,
    pub screen: LocalScreenState,
    pub game: GameStatus,
    pub game_launch: bool,
    pub settings: UserSettings,
    pub devices: AudioDeviceList,
    pub last_read_seq: i64,
    pub update: UpdateInfo,
    pub diagnostics: Option<DaemonDiagnostics>,
    pub users: Option<Vec<AdminUser>>,
    /// Pedidos de entrada pendentes, mesmo com a lista ainda não carregada.
    pub access_requests: u32,
    /// Pendentes e aprovados que ainda não entraram.
    pub requests: Vec<AccessRequest>,
    /// Quem está falando agora.
    pub speaking: HashSet<String>,
    /// Nível do próprio microfone no teste, já em passos do medidor.
    pub mic_level: f32,
}

/// Os participantes, separados como na barra lateral.
pub struct People<'a> {
    pub in_voice: Vec<&'a ParticipantState>,
    /// Conectados, mas fora da voz.
    pub available: Vec<&'a ParticipantState>,
    pub offline: Vec<&'a ParticipantState>,
}

impl Model {
    /// Aplica tudo do snapshot menos as mensagens. Devolve se a conta mudou.
    pub fn apply_snapshot(&mut self, snapshot: &DaemonSnapshot) -> bool {
        let account_changed = self.user_id() != snapshot.account.as_ref().map(|a| &*a.user_id);
        self.account.clone_from(&snapshot.account);
        self.login_in_progress = snapshot.login_in_progress;
        self.connection = snapshot.connection.clone();
        self.participants.clone_from(&snapshot.participants);
        self.voice = snapshot.voice;
        self.screen = snapshot.screen.clone();
        self.game = snapshot.game.clone();
        self.game_launch = snapshot.game_launch;
        self.settings = snapshot.settings.clone();
        self.devices = snapshot.devices.clone();
        self.last_read_seq = snapshot.last_read_seq;
        self.update = snapshot.update.clone();
        self.access_requests = snapshot.access_requests;
        if account_changed {
            self.users = None;
            self.requests.clear();
        }
        if !self.voice.in_voice {
            self.speaking.clear();
        }
        account_changed
    }

    /// Devolve se algo visível mudou: chega cerca de 15 vezes por segundo.
    pub fn apply_levels(&mut self, levels: &[SpeakingLevel]) -> bool {
        let speaking: HashSet<String> = levels
            .iter()
            .filter(|l| l.speaking)
            .map(|l| l.user_id.clone())
            .collect();
        let own = self.user_id().unwrap_or_default();
        let level = levels
            .iter()
            // O medidor só aparece no teste: numa call, redesenharia à toa.
            .find(|l| self.voice.mic_test && l.user_id == own)
            .map_or(0.0, |l| meter_level(l.level));
        let changed = speaking != self.speaking || level != self.mic_level;
        self.speaking = speaking;
        self.mic_level = level;
        changed
    }

    pub fn set_voice(&mut self, voice: LocalVoiceState) {
        self.voice = voice;
        if !voice.in_voice && !voice.mic_test {
            self.speaking.clear();
            self.mic_level = 0.0;
        }
    }

    pub fn user_id(&self) -> Option<&str> {
        self.account.as_ref().map(|a| a.user_id.as_str())
    }

    pub fn is_own(&self, user_id: &str) -> bool {
        self.user_id() == Some(user_id)
    }

    pub fn is_watching(&self, user_id: &str) -> bool {
        self.screen.watching.iter().any(|w| w.user_id == user_id)
    }

    /// A tela mostrada dentro da janela: de quem é e, assim que existir, o nome da
    /// imagem.
    pub fn embedded(&self) -> Option<(&str, Option<&str>)> {
        self.screen.watching.iter().find_map(|w| match &w.view {
            ScreenView::Embedded { surface } => Some((&*w.user_id, surface.as_deref())),
            ScreenView::Window => None,
        })
    }

    /// A janela mostra o monitor em que pode estar: na captura, ela apareceria
    /// dentro de si mesma sem fim.
    pub fn mirrors_itself(&self) -> bool {
        self.screen.sharing_monitor && self.embedded().is_some_and(|(id, _)| self.is_own(id))
    }

    /// A própria tela só pode ser vista no computador que a compartilha. Já
    /// aberta, continua podendo ser fechada durante uma reconexão.
    pub fn can_watch(&self, person: &ParticipantState) -> bool {
        self.voice.in_voice
            && if self.is_own(&person.user_id) {
                matches!(self.screen.share, ScreenShareStatus::Live { .. })
                    || self.is_watching(&person.user_id)
            } else {
                person.screen.is_some()
            }
    }

    /// A conexão não comporta a tela desta pessoa.
    pub fn is_overloaded(&self, user_id: &str) -> bool {
        let mut watching = self.screen.watching.iter();
        watching.any(|w| w.user_id == user_id && w.overloaded)
    }

    pub fn is_admin(&self) -> bool {
        self.account.as_ref().is_some_and(|a| a.role == Role::Admin)
    }

    pub fn can_delete(&self, message: &ChatMessage) -> bool {
        message.deleted_at.is_none() && (self.is_own(&message.user_id) || self.is_admin())
    }

    /// Cada lista em ordem alfabética.
    pub fn people(&self) -> People<'_> {
        let mut all: Vec<_> = self.participants.iter().collect();
        all.sort_by_key(|p| p.display_name.to_lowercase());
        let (in_voice, others): (_, Vec<_>) = all.into_iter().partition(|p| p.in_voice);
        let (available, offline) = others.into_iter().partition(|p| p.online);
        People {
            in_voice,
            available,
            offline,
        }
    }

    pub fn person(&self, user_id: &str) -> Option<&ParticipantState> {
        self.participants.iter().find(|p| p.user_id == user_id)
    }

    pub fn display_name<'a>(&'a self, user_id: &'a str) -> &'a str {
        self.person(user_id).map_or(user_id, |p| &p.display_name)
    }

    /// O aviso de atualização só aparece quando há algo a fazer ou esperar.
    pub fn update_banner(&self) -> Option<(String, bool)> {
        let version = self.update.available_version.as_deref()?;
        Some(match &self.update.phase {
            UpdatePhase::Available => (format!("Versão {version} disponível."), true),
            UpdatePhase::Downloading | UpdatePhase::Restarting => {
                (format!("Atualizando para a versão {version}…"), false)
            }
            UpdatePhase::Failed { message } => (
                format!("A versão {version} não foi instalada: {message}."),
                true,
            ),
            UpdatePhase::Idle | UpdatePhase::Checking | UpdatePhase::UpToDate => return None,
        })
    }
}

/// Fração do medidor para um RMS linear: de -60 dB a 0 dB.
pub fn meter_level(rms: f32) -> f32 {
    if rms.is_nan() || rms <= 0.001 {
        return 0.0;
    }
    let fraction = (1.0 + rms.log10() / 3.0).clamp(0.0, 1.0);
    (fraction * LEVEL_STEPS).round() / LEVEL_STEPS
}

/// Nome do dispositivo em uso e se o alerta de Bluetooth deve aparecer.
pub fn device_label(devices: &[AudioDevice], selected: Option<&str>) -> (String, bool) {
    let device = match selected {
        Some(id) => devices.iter().find(|d| d.id == id),
        None => devices.iter().find(|d| d.is_default),
    };
    let handsfree = device.is_some_and(|d| d.is_likely_bluetooth_handsfree);
    let label = match (selected, device) {
        (Some(_), Some(device)) => device.name.clone(),
        (Some(_), None) => "Dispositivo desconectado".into(),
        (None, _) => "Padrão do Windows".into(),
    };
    (label, handsfree)
}

/// Uma linha sobre o jogo que está com a prioridade agora.
pub fn game_line(status: &GameStatus) -> Option<String> {
    if !status.available {
        return Some("Indisponível agora.".into());
    }
    let game = status.game.as_deref()?;
    let cores = match status.cores {
        GameCores::All => "",
        GameCores::VCache => " Núcleos com 3D V-Cache escolhidos pelo Disgraçord.",
        GameCores::VCacheByWindows => " O Windows já prefere os núcleos com 3D V-Cache.",
        GameCores::OthersMoved => {
            " O Windows não prefere os núcleos com 3D V-Cache; os outros programas saíram deles."
        }
        GameCores::Undecided => " Verificando os núcleos com 3D V-Cache.",
    };
    Some(format!("Ativo: {game}.{cores}"))
}

/// O servidor conta em unidades UTF-16.
pub fn valid_name(name: &str) -> bool {
    (1..=MAX_DISPLAY_NAME).contains(&name.trim().encode_utf16().count())
}

pub fn valid_bio(bio: &str) -> bool {
    bio.trim().encode_utf16().count() <= MAX_BIO
}

/// O endereço digitado, com `https://` se faltar. Só pega os enganos comuns: a
/// validação que vale é a do daemon.
pub fn server_url(text: &str) -> Option<String> {
    let text = text.trim();
    let url = if text.contains("://") {
        text.to_owned()
    } else {
        format!("https://{text}")
    };
    let (scheme, rest) = url.split_once("://")?;
    let authority = rest.split('/').next()?;
    let host = authority.split(':').next()?;
    let local = matches!(host, "localhost" | "127.0.0.1");
    let valid = !host.is_empty()
        && (local || host.contains('.'))
        && !rest.contains(|c: char| c.is_whitespace() || "@?#\\".contains(c))
        && (scheme == "https" || (scheme == "http" && local));
    valid.then_some(url)
}

pub fn local_time(ms: i64) -> Zoned {
    Timestamp::from_millisecond(ms)
        .unwrap_or_default()
        .to_zoned(TimeZone::system())
}

pub fn clock(ms: i64) -> String {
    local_time(ms).strftime("%H:%M").to_string()
}

/// "Hoje", "Ontem" ou a data, para `at` visto em `now`.
pub fn day_label(at: &Zoned, now: &Zoned) -> String {
    const MONTHS: [&str; 12] = [
        "janeiro",
        "fevereiro",
        "março",
        "abril",
        "maio",
        "junho",
        "julho",
        "agosto",
        "setembro",
        "outubro",
        "novembro",
        "dezembro",
    ];
    let (date, today) = (at.date(), now.date());
    if date == today {
        return "Hoje".into();
    }
    if today.yesterday().is_ok_and(|yesterday| yesterday == date) {
        return "Ontem".into();
    }
    let month = MONTHS[date.month() as usize - 1];
    if date.year() == today.year() {
        format!("{} de {month}", date.day())
    } else {
        format!("{} de {month} de {}", date.day(), date.year())
    }
}

pub fn same_day(a: &ChatMessage, b: &ChatMessage) -> bool {
    local_time(a.created_at).date() == local_time(b.created_at).date()
}

/// `next` continua o grupo de `previous`: sem repetir autor nem horário.
pub fn grouped(previous: &ChatMessage, next: &ChatMessage) -> bool {
    previous.user_id == next.user_id
        && next.created_at - previous.created_at < GROUP_GAP_MS
        && same_day(previous, next)
}

/// Uma linha para citações e para o aviso de resposta.
pub fn preview(message: &ChatMessage) -> String {
    if message.deleted_at.is_some() {
        "Mensagem apagada".into()
    } else if message.body.is_empty() {
        "Imagem".into()
    } else {
        message
            .body
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
    }
}

/// Uma linha curta com o que um desconhecido escreveu: sem quebras, sem
/// caracteres invisíveis ou que invertem o texto, e com no máximo `max` letras.
pub fn untrusted_line(text: &str, max: usize) -> String {
    let hidden = |c: &char| {
        (c.is_control() && !c.is_whitespace())
            || matches!(c, '\u{AD}' | '\u{61C}' | '\u{200B}'..='\u{200F}'
                | '\u{202A}'..='\u{202E}' | '\u{2060}'..='\u{206F}' | '\u{FEFF}')
    };
    let visible: String = text.chars().filter(|c| !hidden(c)).collect();
    let words = visible.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut chars = words.chars();
    let mut line: String = chars.by_ref().take(max).collect();
    if chars.next().is_some() {
        line.pop();
        line.push('…');
    }
    line
}

/// O número sobre o botão de administração, se houver pedidos.
pub fn counter_text(count: u32) -> Option<String> {
    match count {
        0 => None,
        1..=9 => Some(count.to_string()),
        _ => Some("9+".into()),
    }
}

/// Dica e nome de acessibilidade do botão de administração.
pub fn admin_label(count: u32) -> String {
    match count {
        0 => "Administração".into(),
        1 => "Administração, 1 pedido de entrada".into(),
        _ => format!("Administração, {count} pedidos de entrada"),
    }
}

pub fn capitalize(text: &str) -> String {
    let mut chars = text.chars();
    chars.next().map_or_else(String::new, |first| {
        first.to_uppercase().chain(chars).collect()
    })
}

/// Código virtual do Windows → nome aceito pelo daemon nos atalhos.
pub fn key_name(vk: u16) -> Option<String> {
    Some(match vk {
        0x30..=0x39 | 0x41..=0x5A => char::from(vk as u8).to_string(),
        0x60..=0x69 => format!("Num{}", vk - 0x60),
        0x70..=0x87 => format!("F{}", vk - 0x70 + 1),
        0x05 => "XButton1".into(),
        0x06 => "XButton2".into(),
        0x14 => "CapsLock".into(),
        0x13 => "Pause".into(),
        0x91 => "ScrollLock".into(),
        0x2D => "Insert".into(),
        0x2E => "Delete".into(),
        0x24 => "Home".into(),
        0x23 => "End".into(),
        0x21 => "PageUp".into(),
        0x22 => "PageDown".into(),
        _ => return None,
    })
}

/// Monta o atalho a partir das teclas pressionadas agora.
pub fn hotkey_from_keys(pressed: impl Fn(u16) -> bool) -> Option<String> {
    let key = (0x05..=0x91u16).find_map(|vk| key_name(vk).filter(|_| pressed(vk)))?;
    let mut text = String::new();
    for (vk, name) in [(0x11, "Ctrl+"), (0x12, "Alt+"), (0x10, "Shift+")] {
        if pressed(vk) {
            text.push_str(name);
        }
    }
    Some(text + &key)
}

/// Estado das mídias pedidas ao daemon.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Media {
    Loading,
    Ready(std::path::PathBuf),
    Failed,
}

pub type MediaMap = HashMap<String, Media>;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::tests::message;
    use disgracord_protocol::ScreenShare;
    use disgracord_protocol::ipc::WatchedScreen;
    use jiff::civil::date;

    #[test]
    fn names_and_urls_follow_the_server_rules() {
        assert!(valid_name(" Ana "));
        assert!(!valid_name("   "));
        assert!(valid_name(&"a".repeat(32)));
        assert!(!valid_name(&"a".repeat(33)));
        assert!(!valid_name(&"🎮".repeat(17)), "conta em UTF-16");
        assert!(valid_bio("") && valid_bio(&"a".repeat(190)));
        assert!(!valid_bio(&"a".repeat(191)));
        let url = |text| server_url(text);
        assert_eq!(url(" voz.example ").as_deref(), Some("https://voz.example"));
        assert!(url("https://voz.example:8443/sala").is_some());
        assert!(url("http://localhost:8787").is_some());
        for bad in ["", "voz", "http://voz.example", "https://ana@voz.example"] {
            assert_eq!(url(bad), None, "{bad}");
        }
    }

    #[test]
    fn messages_group_by_author_and_time() {
        let first = message(1);
        let mut second = message(2);
        assert!(grouped(&first, &second));
        second.created_at = first.created_at + GROUP_GAP_MS;
        assert!(!grouped(&first, &second));
        second.created_at = first.created_at + 1;
        second.user_id = "bia".into();
        assert!(!grouped(&first, &second));
    }

    #[test]
    fn previews_fit_in_one_line() {
        let mut m = message(1);
        m.body = "oi\n\n  tudo   bem?".into();
        assert_eq!(preview(&m), "oi tudo bem?");
        m.body.clear();
        m.media_id = Some("x".into());
        assert_eq!(preview(&m), "Imagem");
        m.mark_deleted(1);
        assert_eq!(preview(&m), "Mensagem apagada");
    }

    #[test]
    fn text_from_strangers_stays_in_one_short_line() {
        assert_eq!(untrusted_line(" Ana\n\tClara ", 40), "Ana Clara");
        assert_eq!(untrusted_line("a\u{202E}b\u{200B}c\0", 40), "abc");
        assert_eq!(untrusted_line("ação!", 5), "ação!");
        assert_eq!(untrusted_line(&"ã".repeat(9), 5), "ãããã…");
        assert_eq!(untrusted_line("\u{200B} \u{200B}", 5), "");
    }

    #[test]
    fn pending_requests_are_counted_on_the_admin_button() {
        assert_eq!(counter_text(0), None);
        assert_eq!(counter_text(9).as_deref(), Some("9"));
        assert_eq!(counter_text(10).as_deref(), Some("9+"));
        assert_eq!(admin_label(0), "Administração");
        assert_eq!(admin_label(1), "Administração, 1 pedido de entrada");
        assert_eq!(admin_label(12), "Administração, 12 pedidos de entrada");
    }

    #[test]
    fn days_are_named_relative_to_today() {
        let zoned = |y, m, d| {
            date(y, m, d)
                .at(12, 0, 0, 0)
                .to_zoned(TimeZone::UTC)
                .unwrap()
        };
        let now = zoned(2026, 1, 1);
        assert_eq!(day_label(&now, &now), "Hoje");
        assert_eq!(day_label(&zoned(2025, 12, 31), &now), "Ontem");
        assert_eq!(
            day_label(&zoned(2025, 12, 30), &now),
            "30 de dezembro de 2025"
        );
        assert_eq!(
            day_label(&zoned(2026, 3, 5), &zoned(2026, 4, 1)),
            "5 de março"
        );
    }

    #[test]
    fn levels_only_redraw_when_something_visible_changes() {
        let mut model = Model {
            account: Some(ana()),
            ..Model::default()
        };
        let level = |user: &str, level, speaking| SpeakingLevel {
            user_id: user.into(),
            level,
            speaking,
        };
        assert!(model.apply_levels(&[level("ana", 0.1, false), level("bia", 1.0, true)]));
        assert!(model.speaking.contains("bia"));
        assert!(!model.apply_levels(&[level("ana", 0.1001, false), level("bia", 1.0, true)]));
        assert!(model.apply_levels(&[level("ana", 0.1, false), level("bia", 0.0, false)]));
        assert!(
            !model.apply_levels(&[level("ana", 0.9, false)]),
            "numa call"
        );
        model.voice.mic_test = true;
        assert!(model.apply_levels(&[level("ana", 0.9, false)]));
        assert!(!model.apply_levels(&[level("ana", 0.9001, false)]));
        assert_eq!(meter_level(1.0), 1.0);
        assert_eq!(meter_level(0.0), 0.0);
        assert_eq!(meter_level(f32::NAN), 0.0);
    }

    fn ana() -> AccountInfo {
        AccountInfo {
            server_url: String::new(),
            user_id: "ana".into(),
            display_name: "Ana".into(),
            bio: String::new(),
            avatar_id: None,
            role: Role::User,
        }
    }

    fn person(id: &str, in_voice: bool, online: bool) -> ParticipantState {
        ParticipantState {
            user_id: id.into(),
            display_name: id.into(),
            bio: String::new(),
            avatar_id: None,
            role: Role::User,
            in_voice,
            online,
            muted: false,
            deafened: false,
            sfu_session_id: None,
            track_name: None,
            screen: None,
        }
    }

    #[test]
    fn the_own_screen_can_be_watched_only_where_it_is_shared() {
        let shared = |id: &str| {
            let mut person = person(id, true, true);
            person.screen = Some(ScreenShare {
                session_id: "t1".into(),
                started_at: 1,
            });
            person
        };
        let mut model = Model {
            account: Some(ana()),
            ..Model::default()
        };
        assert!(!model.can_watch(&shared("bia")), "fora da chamada");
        model.voice.in_voice = true;
        assert!(model.can_watch(&shared("bia")));
        assert!(!model.can_watch(&person("bia", true, true)));
        // Compartilhada de outro computador, ou ainda iniciando neste.
        assert!(!model.can_watch(&shared("ana")));
        model.screen.share = ScreenShareStatus::Starting { problem: None };
        assert!(!model.can_watch(&shared("ana")));
        model.screen.share = ScreenShareStatus::Live { fps: 60, kbps: 1 };
        assert!(model.can_watch(&shared("ana")));
        // Reconectando com a prévia aberta.
        model.screen.share = ScreenShareStatus::Starting { problem: None };
        model.screen.watching.push(WatchedScreen {
            user_id: "ana".into(),
            live: true,
            overloaded: false,
            view: ScreenView::Window,
        });
        assert!(model.can_watch(&shared("ana")));
    }

    #[test]
    fn only_the_own_monitor_inside_the_window_hides_it_from_capture() {
        let watched = |id: &str, view| WatchedScreen {
            user_id: id.into(),
            live: true,
            overloaded: false,
            view,
        };
        let inside = |name: Option<&str>| ScreenView::Embedded {
            surface: name.map(Into::into),
        };
        let mut model = Model {
            account: Some(ana()),
            ..Model::default()
        };
        model.screen.sharing_monitor = true;
        assert_eq!(model.embedded(), None);
        // Uma janela separada não ocupa o lugar.
        model.screen.watching = vec![watched("ana", ScreenView::Window)];
        assert_eq!(model.embedded(), None);
        assert!(!model.mirrors_itself());
        model.screen.watching.push(watched("bia", inside(None)));
        assert_eq!(model.embedded(), Some(("bia", None)));
        assert!(!model.mirrors_itself());
        model.screen.watching = vec![watched("ana", inside(Some("x")))];
        assert_eq!(model.embedded(), Some(("ana", Some("x"))));
        assert!(model.mirrors_itself());
        model.screen.sharing_monitor = false;
        assert!(!model.mirrors_itself(), "a fonte é uma janela");
    }

    #[test]
    fn people_are_split_by_voice_and_presence() {
        let model = Model {
            participants: vec![
                person("nando", false, false),
                person("Rafa", true, true),
                person("duda", false, true),
                person("bia", true, true),
            ],
            ..Model::default()
        };
        let people = model.people();
        let ids =
            |list: &[&ParticipantState]| list.iter().map(|p| p.user_id.clone()).collect::<Vec<_>>();
        assert_eq!(ids(&people.in_voice), ["bia", "Rafa"]);
        assert_eq!(ids(&people.available), ["duda"]);
        assert_eq!(ids(&people.offline), ["nando"]);
    }

    #[test]
    fn device_warning_follows_the_device_in_use() {
        let device = |id: &str, default, bluetooth| AudioDevice {
            id: id.into(),
            name: format!("Fone {id}"),
            is_default: default,
            is_likely_bluetooth_handsfree: bluetooth,
        };
        let devices = [device("a", false, false), device("b", true, true)];
        assert_eq!(device_label(&devices, Some("a")), ("Fone a".into(), false));
        assert_eq!(
            device_label(&devices, None),
            ("Padrão do Windows".into(), true)
        );
        assert_eq!(
            device_label(&devices, Some("sumiu")),
            ("Dispositivo desconectado".into(), false)
        );
    }

    #[test]
    fn update_can_be_applied_during_a_call() {
        let mut model = Model::default();
        assert_eq!(model.update_banner(), None);
        model.update.available_version = Some("2.0.0".into());
        model.update.phase = UpdatePhase::Available;
        model.voice.in_voice = true;
        assert!(model.update_banner().unwrap().1);
        model.update.phase = UpdatePhase::Downloading;
        assert!(!model.update_banner().unwrap().1);
    }

    #[test]
    fn hotkeys_use_the_daemon_names() {
        let down = |keys: &'static [u16]| move |vk| keys.contains(&vk);
        assert_eq!(hotkey_from_keys(down(&[0x78])).as_deref(), Some("F9"));
        assert_eq!(
            hotkey_from_keys(down(&[0x11, 0x10, 0x4D])).as_deref(),
            Some("Ctrl+Shift+M")
        );
        assert_eq!(hotkey_from_keys(down(&[0x05])).as_deref(), Some("XButton1"));
        assert_eq!(hotkey_from_keys(down(&[0x11])), None, "só modificador");
    }
}
