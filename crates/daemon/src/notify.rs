//! Avisos do Windows para mensagens novas.
//!
//! Saem do daemon porque a interface se encerra quando minimizada. As chamadas
//! ao Windows são síncronas e ficam em uma thread própria, longe do laço que
//! também atende a rede. Há no máximo um aviso: cada um substitui o anterior.

use std::io;
use std::path::Path;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::thread::{self, JoinHandle};

use disgracord_protocol::ChatMessage;
use disgracord_protocol::ipc::APP_ID;
use tokio::sync::mpsc::UnboundedSender;
use windows::Data::Xml::Dom::XmlDocument;
use windows::Foundation::TypedEventHandler;
use windows::UI::Notifications::{ToastNotification, ToastNotificationManager};
use windows::Win32::System::Registry::{HKEY_CURRENT_USER, REG_SZ, RegSetKeyValueW};
use windows::Win32::UI::Shell::SetCurrentProcessExplicitAppUserModelID;
use windows::core::HSTRING;

use crate::storage::write_atomic;
use crate::tray::{BRAND_PNG, TrayCommand};

const APP_NAME: &str = "Disgraçord";
const TAG: &str = "chat";
const GROUP: &str = "disgracord";
/// O Windows recusa avisos com mais de 5 KB e só mostra umas quatro linhas.
const TITLE_LIMIT: usize = 80;
const BODY_LIMIT: usize = 240;

/// O que um aviso mostra.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Notice {
    message_id: String,
    title: String,
    body: String,
}

impl Notice {
    /// `None` se a mensagem não merece aviso.
    pub fn new(
        message: &ChatMessage,
        own_user_id: &str,
        enabled: bool,
        window_focused: bool,
    ) -> Option<Self> {
        if !enabled
            || window_focused
            || message.user_id == own_user_id
            || message.deleted_at.is_some()
        {
            return None;
        }
        let or = |text: String, empty: &str| {
            if text.is_empty() {
                empty.to_owned()
            } else {
                text
            }
        };
        let text = clean(&message.body, BODY_LIMIT);
        let body = match (message.media_id.is_some(), text.is_empty()) {
            (true, true) => "Enviou uma imagem".to_owned(),
            (true, false) => format!("Imagem: {text}"),
            (false, _) => or(text, "Nova mensagem"),
        };
        Some(Self {
            message_id: message.id.clone(),
            title: or(clean(&message.display_name, TITLE_LIMIT), APP_NAME),
            body,
        })
    }

    fn xml(&self) -> String {
        format!(
            r#"<toast><visual><binding template="ToastGeneric"><text>{}</text><text>{}</text></binding></visual></toast>"#,
            escape(&self.title),
            escape(&self.body)
        )
    }
}

/// Em uma linha, sem o que o XML recusa e com até `limit` caracteres.
fn clean(text: &str, limit: usize) -> String {
    let words: Vec<&str> = text.split_whitespace().collect();
    let line = words.join(" ");
    let mut chars = line
        .chars()
        .filter(|c| !c.is_control() && !matches!(c, '\u{fffe}' | '\u{ffff}'));
    let mut short: String = chars.by_ref().take(limit).collect();
    if chars.next().is_some() {
        short.push('…');
    }
    short
}

fn escape(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' => escaped.push_str("&quot;"),
            '\'' => escaped.push_str("&apos;"),
            c => escaped.push(c),
        }
    }
    escaped
}

enum Request {
    Show(Notice),
    Clear,
    /// Só tira o aviso se ele for desta mensagem.
    Remove(String),
}

/// Ao ser descartado, tira o aviso: sem o daemon, clicar não abriria nada.
pub struct Notifier {
    requests: Option<Sender<Request>>,
    thread: Option<JoinHandle<()>>,
}

impl Notifier {
    /// `data_dir` guarda o ícone. Um clique envia [`TrayCommand::OpenUi`].
    pub fn start(data_dir: &Path, commands: UnboundedSender<TrayCommand>) -> io::Result<Self> {
        let icon = data_dir.join("notify-icon.png");
        let (requests, receiver) = channel();
        let thread = thread::Builder::new()
            .name("notify".into())
            .spawn(move || run(&icon, &receiver, &commands))?;
        Ok(Self {
            requests: Some(requests),
            thread: Some(thread),
        })
    }

    pub fn show(&self, notice: Notice) {
        self.send(Request::Show(notice));
    }

    pub fn clear(&self) {
        self.send(Request::Clear);
    }

    pub fn remove(&self, message_id: &str) {
        self.send(Request::Remove(message_id.to_owned()));
    }

    fn send(&self, request: Request) {
        if let Some(requests) = &self.requests {
            let _ = requests.send(request);
        }
    }
}

impl Drop for Notifier {
    fn drop(&mut self) {
        self.requests = None;
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn run(icon: &Path, requests: &Receiver<Request>, commands: &UnboundedSender<TrayCommand>) {
    if let Err(error) = register(icon) {
        tracing::warn!(%error, "identidade dos avisos não registrada");
    }
    // Um daemon morto à força pode ter deixado o dele.
    clear();
    // O clique só chega enquanto o objeto do aviso existir.
    let mut shown: Option<(String, ToastNotification)> = None;
    while let Ok(request) = requests.recv() {
        match request {
            Request::Show(notice) => match show(&notice, commands) {
                Ok(toast) => shown = Some((notice.message_id, toast)),
                Err(error) => tracing::warn!(%error, "aviso não mostrado"),
            },
            Request::Clear if shown.take().is_some() => clear(),
            Request::Remove(id) if shown.as_ref().is_some_and(|(shown, _)| *shown == id) => {
                shown = None;
                clear();
            }
            Request::Clear | Request::Remove(_) => {}
        }
    }
    if shown.is_some() {
        clear();
    }
}

/// Dá ao aviso o nome e o ícone do programa, mesmo sem o instalador.
fn register(icon: &Path) -> anyhow::Result<()> {
    // SAFETY: a string vive durante a chamada.
    unsafe { SetCurrentProcessExplicitAppUserModelID(&HSTRING::from(APP_ID)) }?;
    set_class_value("DisplayName", &HSTRING::from(APP_NAME))?;
    write_atomic(icon, BRAND_PNG)?;
    let icon = std::path::absolute(icon)?;
    set_class_value("IconUri", &HSTRING::from(icon.as_path()))?;
    Ok(())
}

fn set_class_value(name: &str, value: &HSTRING) -> windows::core::Result<()> {
    let key = HSTRING::from(format!(r"Software\Classes\AppUserModelId\{APP_ID}"));
    // `REG_SZ` inclui o zero final, que toda `HSTRING` tem.
    let bytes = (value.len() + 1) * size_of::<u16>();
    // SAFETY: `value` tem `bytes` legíveis e vive durante a chamada.
    unsafe {
        RegSetKeyValueW(
            HKEY_CURRENT_USER,
            &key,
            &HSTRING::from(name),
            REG_SZ.0,
            Some(value.as_ptr().cast()),
            bytes as u32,
        )
    }
    .ok()
}

fn build(
    notice: &Notice,
    commands: &UnboundedSender<TrayCommand>,
) -> windows::core::Result<ToastNotification> {
    let xml = XmlDocument::new()?;
    xml.LoadXml(&HSTRING::from(notice.xml()))?;
    let toast = ToastNotification::CreateToastNotification(&xml)?;
    toast.SetTag(&HSTRING::from(TAG))?;
    toast.SetGroup(&HSTRING::from(GROUP))?;
    let commands = commands.clone();
    toast.Activated(&TypedEventHandler::new(move |_, _| {
        let _ = commands.send(TrayCommand::OpenUi);
        Ok(())
    }))?;
    Ok(toast)
}

fn show(
    notice: &Notice,
    commands: &UnboundedSender<TrayCommand>,
) -> windows::core::Result<ToastNotification> {
    let toast = build(notice, commands)?;
    ToastNotificationManager::CreateToastNotifierWithId(&HSTRING::from(APP_ID))?.Show(&toast)?;
    Ok(toast)
}

/// Tira os avisos da tela e da Central de Notificações.
fn clear() {
    let cleared = ToastNotificationManager::History().and_then(|history| {
        history.RemoveGroupWithId(&HSTRING::from(GROUP), &HSTRING::from(APP_ID))
    });
    if let Err(error) = cleared {
        tracing::debug!(%error, "avisos não removidos");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn message(body: &str) -> ChatMessage {
        ChatMessage {
            id: "m_1".into(),
            seq: 1,
            user_id: "u_caio".into(),
            display_name: "Caio".into(),
            body: body.into(),
            reply_to: None,
            media_id: None,
            media_width: None,
            media_height: None,
            media_mime: None,
            created_at: 1,
            deleted_at: None,
        }
    }

    fn notice(message: &ChatMessage) -> Notice {
        Notice::new(message, "u_ana", true, false).unwrap()
    }

    #[test]
    fn shows_who_wrote_and_what() {
        let shown = notice(&message("Bora\r\n  jogar?"));
        assert_eq!((&*shown.title, &*shown.body), ("Caio", "Bora jogar?"));

        let image = |body| ChatMessage {
            media_id: Some("x".into()),
            ..message(body)
        };
        assert_eq!(notice(&image(" ")).body, "Enviou uma imagem");
        assert_eq!(notice(&image("o mapa")).body, "Imagem: o mapa");

        // Nada fica em branco.
        let blank = notice(&ChatMessage {
            display_name: "\u{1}".into(),
            ..message("")
        });
        assert_eq!((&*blank.title, &*blank.body), (APP_NAME, "Nova mensagem"));
    }

    #[test]
    fn stays_quiet_when_it_should() {
        let text = message("oi");
        assert!(Notice::new(&text, "u_ana", true, false).is_some());
        assert_eq!(Notice::new(&text, "u_ana", false, false), None);
        assert_eq!(Notice::new(&text, "u_ana", true, true), None);
        assert_eq!(Notice::new(&text, "u_caio", true, false), None);
        let mut deleted = text;
        deleted.mark_deleted(2);
        assert_eq!(Notice::new(&deleted, "u_ana", true, false), None);
    }

    #[test]
    fn text_is_bounded_and_without_control_characters() {
        let long = notice(&ChatMessage {
            display_name: "ã".repeat(500),
            ..message(&"é".repeat(4_000))
        });
        assert_eq!(long.title.chars().count(), TITLE_LIMIT + 1);
        assert_eq!(long.body.chars().count(), BODY_LIMIT + 1);
        assert!(long.title.ends_with('…') && long.body.ends_with('…'));
        assert_eq!(clean(&"a".repeat(BODY_LIMIT), BODY_LIMIT).len(), BODY_LIMIT);
        assert_eq!(clean("a\u{1}b\u{ffff}c", BODY_LIMIT), "abc");
    }

    /// O leitor de XML do próprio Windows devolve o texto original.
    #[test]
    fn markup_in_a_message_is_only_text() {
        let body = r#"</text><action/> <b>"R&D"</b> 'ok' 🎮"#;
        let shown = notice(&ChatMessage {
            display_name: "<Caio> & cia".into(),
            ..message(body)
        });
        assert!(shown.xml().contains("&lt;Caio&gt; &amp; cia"));
        assert!(shown.xml().contains("&quot;R&amp;D&quot;"));
        assert!(shown.xml().contains("&apos;ok&apos;"));

        let xml = XmlDocument::new().unwrap();
        xml.LoadXml(&HSTRING::from(shown.xml())).unwrap();
        let texts = xml.GetElementsByTagName(&HSTRING::from("text")).unwrap();
        assert_eq!(texts.Length().unwrap(), 2);
        let text = |i| texts.Item(i).unwrap().InnerText().unwrap().to_string();
        assert_eq!((text(0), text(1)), ("<Caio> & cia".into(), body.into()));
    }

    /// Passa pela Central de Notificações de verdade, sem aparecer na tela.
    /// Altera o registro do usuário: só roda a pedido, com `--ignored`.
    #[test]
    #[ignore = "usa a Central de Notificações do usuário"]
    fn windows_accepts_replaces_and_clears_the_toast() {
        let dir = tempfile::tempdir().unwrap();
        register(&dir.path().join("icon.png")).unwrap();
        clear();
        let count = || {
            // A central é atualizada depois de `Show` retornar.
            thread::sleep(std::time::Duration::from_secs(1));
            let history = ToastNotificationManager::History().unwrap();
            let toasts = history.GetHistoryWithId(&HSTRING::from(APP_ID)).unwrap();
            toasts.Size().unwrap()
        };
        let (commands, _receiver) = tokio::sync::mpsc::unbounded_channel();
        let notifier =
            ToastNotificationManager::CreateToastNotifierWithId(&HSTRING::from(APP_ID)).unwrap();
        for body in ["um", "dois"] {
            let toast = build(&notice(&message(body)), &commands).unwrap();
            toast.SetSuppressPopup(true).unwrap();
            notifier.Show(&toast).unwrap();
            assert_eq!(count(), 1);
        }
        clear();
        assert_eq!(count(), 0);
    }
}
