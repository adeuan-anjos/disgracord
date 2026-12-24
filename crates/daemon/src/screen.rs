//! Compartilhamento de tela: inicia e vigia os `disgracord-screen.exe`.
//!
//! Captura, vídeo e a conexão deles ficam em processos auxiliares, um por
//! papel; este módulo só guarda o estado e conversa com eles por linhas JSON
//! ([`helper`]). [`Screens`] é síncrono e nunca espera um processo: cada um
//! tem a própria task, que devolve [`Report`]s ao laço da aplicação.

use std::collections::{BTreeMap, HashMap};
use std::ffi::OsString;
use std::fs::{File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use disgracord_net::sfu_client::SfuClient;
use disgracord_protocol::helper::{
    self, EndReason, HelperCommand, HelperEvent, ShareSetup, SourceList, WatchSetup,
};
use disgracord_protocol::ipc::{
    LocalScreenState, LocalVoiceState, MAX_IPC_FRAME, ScreenShareStatus, ScreenSource, ScreenView,
    WatchedScreen,
};
use disgracord_protocol::{ParticipantState, ScreenShare};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio::time::{Instant, sleep_until, timeout};
use windows::Win32::Foundation::HANDLE;
use windows::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
    SetInformationJobObject,
};
use windows::Win32::System::Threading::CREATE_NO_WINDOW;
use windows::core::Owned;

pub const SCREEN_EXE: &str = "disgracord-screen.exe";
/// Telas abertas ao mesmo tempo, o mesmo limite do servidor.
const MAX_WATCHED: usize = 4;
/// Do pedido de parada até encerrar à força. Cobre, com folga, os cerca de 4 s
/// que a rede tem para fechar e avisar o servidor.
const STOP_TIMEOUT: Duration = Duration::from_millis(if cfg!(test) { 400 } else { 6_000 });
/// Quanto a presença tem para refletir o fim de um compartilhamento.
const GHOST_DELAY: Duration = Duration::from_millis(if cfg!(test) { 50 } else { 1_500 });
const MAX_GHOST_WAIT: Duration = Duration::from_secs(60);
/// Ao vivo aqui e ausente da sala por este tempo: o servidor expirou a tela.
const ABSENT_LIMIT: Duration = Duration::from_millis(if cfg!(test) { 150 } else { 5_000 });
/// Reinícios seguidos por ausência antes de desistir.
const MAX_REVIVALS: u32 = 2;
/// De volta à sala por este tempo, um reinício anterior não conta mais.
const REVIVED_AFTER: Duration = Duration::from_secs(60);
/// Da saída fechada até o processo sumir.
const EXIT_TIMEOUT: Duration = Duration::from_secs(1);
const LIST_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_LOG: u64 = 1024 * 1024;

const MAX_SOURCES: usize = 200;
const MAX_TITLE_CHARS: usize = 200;
/// Folga para o envelope do evento e as vírgulas.
const FRAME_BUDGET: usize = MAX_IPC_FRAME - 16 * 1024;

/// Como iniciar o processo auxiliar.
#[derive(Clone, Debug)]
pub struct Launcher {
    program: PathBuf,
    /// Antes do subcomando. Só os testes usam.
    args: Vec<OsString>,
    log: PathBuf,
}

impl Launcher {
    /// O executável ao lado deste; os logs dele vão para `data`.
    pub fn installed(data: &Path) -> io::Result<Self> {
        Ok(Self {
            program: std::env::current_exe()?.with_file_name(SCREEN_EXE),
            args: Vec::new(),
            log: data.join("screen.log"),
        })
    }

    fn spawn(&self, subcommand: &str) -> io::Result<Process> {
        let job = Job::new()?;
        let child = Command::new(&self.program)
            .args(&self.args)
            .arg(subcommand)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(open_log(&self.log).map_or_else(|_| Stdio::null(), Stdio::from))
            .creation_flags(CREATE_NO_WINDOW.0)
            .kill_on_drop(true)
            .spawn()?;
        job.assign(&child)?;
        Ok(Process { child, _job: job })
    }
}

/// Compartilhado pelos processos auxiliares; recomeça quando cresce demais.
fn open_log(path: &Path) -> io::Result<File> {
    if std::fs::metadata(path).is_ok_and(|m| m.len() > MAX_LOG) {
        let _ = std::fs::remove_file(path);
    }
    OpenOptions::new().create(true).append(true).open(path)
}

/// Soltar encerra o processo, mesmo que o daemon tenha caído.
struct Process {
    child: Child,
    _job: Job,
}

struct Job(Owned<HANDLE>);

// SAFETY: handles de job podem ser usados e fechados em qualquer thread.
unsafe impl Send for Job {}
// SAFETY: idem.
unsafe impl Sync for Job {}

impl Job {
    fn new() -> io::Result<Self> {
        let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        // SAFETY: handle novo, entregue a `Owned`; ponteiro e tamanho descrevem
        // `limits`, viva durante a chamada.
        unsafe {
            let job = Self(Owned::new(CreateJobObjectW(None, None)?));
            SetInformationJobObject(
                *job.0,
                JobObjectExtendedLimitInformation,
                (&raw const limits).cast(),
                size_of_val(&limits) as u32,
            )?;
            Ok(job)
        }
    }

    fn assign(&self, child: &Child) -> io::Result<()> {
        let Some(process) = child.raw_handle() else {
            return Ok(()); // já terminou
        };
        // SAFETY: os dois handles estão abertos.
        Ok(unsafe { AssignProcessToJobObject(*self.0, HANDLE(process)) }?)
    }
}

/// O que as tasks contam ao laço da aplicação.
#[derive(Debug)]
pub enum Report {
    Sources(Result<Vec<ScreenSource>, String>),
    Helper { id: u64, event: HelperReport },
}

#[derive(Debug)]
pub enum HelperReport {
    Event(HelperEvent),
    /// O processo já não existe.
    Exited(EndReason),
}

/// O que mostrar à pessoa depois de um [`Report`].
#[derive(Debug, PartialEq)]
pub enum Outcome {
    Sources(Result<Vec<ScreenSource>, String>),
    Info(String),
    Problem(String),
}

/// Conta usada pelos processos auxiliares. Sem `Debug`: contém o token.
#[derive(Clone)]
pub struct Access {
    pub server_url: String,
    pub token: String,
}

/// Soltar `commands` pede para o processo encerrar.
struct Helper {
    id: u64,
    commands: mpsc::UnboundedSender<HelperCommand>,
}

struct Share {
    helper: Helper,
    /// Para reiniciar com a mesma fonte.
    setup: ShareSetup,
    /// Desde quando está ao vivo aqui sem aparecer na sala.
    absent_since: Option<Instant>,
    revivals: u32,
    launched_at: Instant,
    /// Onde a própria tela aparece, desde o pedido.
    preview: Option<ScreenView>,
    /// Pedidos de fechar a prévia ainda sem resposta. Até lá, o que o processo
    /// conta é sobre uma prévia que já foi dispensada.
    closing_previews: u32,
}

impl Share {
    fn close_preview(&mut self) {
        if self.preview.take().is_some() {
            self.closing_previews += 1;
            let _ = self.helper.commands.send(HelperCommand::ClosePreview);
        }
    }
}

struct Watch {
    helper: Helper,
    setup: WatchSetup,
    /// Sessão de quem compartilha, segundo a presença.
    session_id: String,
    /// A sessão mudou e o processo ainda não se conectou à nova.
    moved: bool,
    live: bool,
    overloaded: bool,
    view: ScreenView,
}

impl Watch {
    fn embedded(&self) -> bool {
        self.view != ScreenView::Window
    }
}

fn requested_view(adapter: Option<i64>) -> ScreenView {
    match adapter {
        Some(_) => ScreenView::Embedded { surface: None },
        None => ScreenView::Window,
    }
}

/// O lugar que o processo informou: sem `surface`, uma janela. Já pedida em uma
/// janela, a imagem dentro da interface é um aviso atrasado.
fn reported_view(current: Option<&ScreenView>, surface: Option<String>) -> ScreenView {
    if surface.is_none() || current == Some(&ScreenView::Window) {
        ScreenView::Window
    } else {
        ScreenView::Embedded { surface }
    }
}

/// Compartilhamento que acabou aqui sem o servidor saber: o processo caiu, foi
/// morto, ou o único aviso dele se perdeu.
struct Ghost {
    session_id: String,
    due: Instant,
    wait: Duration,
}

/// A sessão de voz que a presença nos atribui, só enquanto é deste computador.
///
/// A mesma conta pode estar na voz em outro, e o aviso disso pode se perder;
/// o servidor não distingue os dois ao encerrar uma tela. Por isso uma sessão só
/// é aceita quando muda junto com uma conexão feita por aqui.
#[derive(Default)]
struct OwnVoice {
    connected: bool,
    /// Conectou, e a presença com a sessão nova ainda não chegou.
    changing: bool,
    session_id: Option<String>,
}

impl OwnVoice {
    fn update(&mut self, connected: bool, session_id: Option<&String>) {
        if connected && !self.connected {
            self.changing = true;
        }
        self.connected = connected;
        if self.changing && session_id.is_some() && session_id != self.session_id.as_ref() {
            self.session_id = session_id.cloned();
            self.changing = false;
        }
    }
}

/// Um novo processo só começa depois que o anterior do mesmo papel terminou:
/// os dois disputariam a mesma vaga no servidor.
#[derive(Clone, PartialEq, Eq, Hash)]
enum Lane {
    Share,
    Watch(String),
}

pub struct Screens {
    launcher: Launcher,
    reports: mpsc::UnboundedSender<Report>,
    in_voice: bool,
    own_id: Option<String>,
    own_voice: OwnVoice,
    ghost: Option<Ghost>,
    next_id: u64,
    share: Option<Share>,
    status: ScreenShareStatus,
    /// Por usuário.
    watches: BTreeMap<String, Watch>,
    lanes: HashMap<Lane, JoinHandle<()>>,
    listing: Option<JoinHandle<()>>,
}

impl Screens {
    pub fn new(launcher: Launcher, reports: mpsc::UnboundedSender<Report>) -> Self {
        Self {
            launcher,
            reports,
            in_voice: false,
            own_id: None,
            own_voice: OwnVoice::default(),
            ghost: None,
            next_id: 0,
            share: None,
            status: ScreenShareStatus::Stopped,
            watches: BTreeMap::new(),
            lanes: HashMap::new(),
            listing: None,
        }
    }

    /// A prévia da própria tela aparece em `watching` com o próprio usuário.
    pub fn state(&self) -> LocalScreenState {
        let preview = self.share.as_ref().and_then(|share| share.preview.clone());
        LocalScreenState {
            share: self.status.clone(),
            sharing_monitor: self
                .share
                .as_ref()
                .is_some_and(|share| share.setup.source_id.starts_with("monitor:")),
            watching: self
                .watches
                .iter()
                .map(|(user_id, watch)| WatchedScreen {
                    user_id: user_id.clone(),
                    live: watch.live,
                    overloaded: watch.overloaded,
                    view: watch.view.clone(),
                })
                .chain(
                    self.own_id
                        .iter()
                        .zip(preview)
                        .map(|(own, view)| WatchedScreen {
                            user_id: own.clone(),
                            live: true,
                            overloaded: false,
                            view,
                        }),
                )
                .collect(),
        }
    }

    /// Lista as fontes; o resultado chega como [`Report::Sources`].
    pub fn list(&mut self) {
        if self.listing.is_some() {
            return;
        }
        let (launcher, reports) = (self.launcher.clone(), self.reports.clone());
        self.listing = Some(tokio::spawn(async move {
            let _ = reports.send(Report::Sources(list_sources(launcher).await));
        }));
    }

    pub fn start_share(&mut self, access: Access, source_id: String) -> Result<(), &'static str> {
        if !self.in_voice {
            return Err("Entre na voz antes de compartilhar a tela");
        }
        self.share = None; // antes de criar o novo, que espera este terminar
        let setup = ShareSetup {
            server_url: access.server_url,
            token: access.token,
            source_id,
        };
        self.launch_share(setup, 0);
        Ok(())
    }

    fn launch_share(&mut self, setup: ShareSetup, revivals: u32) {
        let helper = self.launch(Lane::Share, "share", &setup);
        self.share = Some(Share {
            helper,
            setup,
            absent_since: None,
            revivals,
            launched_at: Instant::now(),
            preview: None,
            closing_previews: 0,
        });
        self.status = ScreenShareStatus::Starting { problem: None };
    }

    pub fn stop_share(&mut self) {
        self.share = None;
        self.status = ScreenShareStatus::Stopped;
    }

    /// `adapter` é a placa da interface, para mostrar a tela dentro dela, no lugar
    /// da que estiver lá. Sem ele, uma tela já aberta na interface vai para uma
    /// janela. Fora isso, repetir para quem já está sendo assistido é inofensivo.
    pub fn watch(
        &mut self,
        access: Access,
        person: &ParticipantState,
        adapter: Option<i64>,
    ) -> Result<(), &'static str> {
        if !self.in_voice {
            return Err("Entre na voz antes de assistir a uma tela");
        }
        if self.own_id.as_ref() == Some(&person.user_id) {
            return self.open_preview(adapter);
        }
        let Some(screen) = &person.screen else {
            return Err("Esta pessoa não está compartilhando a tela");
        };
        if let Some(watch) = self.watches.get_mut(&person.user_id) {
            if adapter.is_none() && watch.embedded() {
                watch.view = ScreenView::Window;
                watch.setup.adapter = None;
                let _ = watch.helper.commands.send(HelperCommand::OpenWindow);
            }
            return Ok(());
        }
        let replaced = |watch: &Watch| adapter.is_some() && watch.embedded();
        if self.watches.values().filter(|w| !replaced(w)).count() >= MAX_WATCHED {
            return Err("Feche uma das telas abertas antes de assistir a outra");
        }
        if adapter.is_some() {
            self.close_embedded();
        }
        let setup = WatchSetup {
            server_url: access.server_url,
            token: access.token,
            user_id: person.user_id.clone(),
            display_name: person.display_name.clone(),
            adapter,
        };
        self.start_watch(setup, screen.session_id.clone());
        Ok(())
    }

    /// Só do que este computador compartilha: a mesma conta pode estar
    /// compartilhando de outro.
    fn open_preview(&mut self, adapter: Option<i64>) -> Result<(), &'static str> {
        let Some(share) = &mut self.share else {
            return Err("Este computador não está compartilhando a tela");
        };
        if !matches!(self.status, ScreenShareStatus::Live { .. }) && share.preview.is_none() {
            return Err("A sua tela ainda está conectando");
        }
        let command = match &share.preview {
            None => HelperCommand::OpenPreview { adapter },
            Some(ScreenView::Embedded { .. }) if adapter.is_none() => HelperCommand::OpenWindow,
            Some(_) => return Ok(()),
        };
        share.preview = Some(requested_view(adapter));
        let _ = share.helper.commands.send(command);
        if adapter.is_some() {
            self.watches.retain(|_, watch| !watch.embedded());
        }
        Ok(())
    }

    /// Fecha a tela que aparece dentro da interface: outra vai entrar no lugar,
    /// ou não há mais interface.
    pub fn close_embedded(&mut self) {
        self.watches.retain(|_, watch| !watch.embedded());
        if let Some(share) = &mut self.share
            && matches!(share.preview, Some(ScreenView::Embedded { .. }))
        {
            share.close_preview();
        }
    }

    fn start_watch(&mut self, setup: WatchSetup, session_id: String) {
        let lane = Lane::Watch(setup.user_id.clone());
        let helper = self.launch(lane, "watch", &setup);
        let view = requested_view(setup.adapter);
        self.watches.insert(
            setup.user_id.clone(),
            Watch {
                helper,
                setup,
                session_id,
                moved: false,
                live: false,
                overloaded: false,
                view,
            },
        );
    }

    pub fn stop_watching(&mut self, user_id: &str) {
        if self.own_id.as_deref() != Some(user_id) {
            self.watches.remove(user_id);
        } else if let Some(share) = &mut self.share {
            share.close_preview();
        }
    }

    /// Ajusta tudo à chamada e à presença atuais. Fora da chamada nada roda, o
    /// que cobre também sair da conta e perder o acesso. `online`: a presença
    /// está sendo atualizada.
    pub fn sync(
        &mut self,
        voice: LocalVoiceState,
        online: bool,
        participants: &[ParticipantState],
        own_id: Option<&str>,
    ) {
        self.in_voice = voice.in_voice;
        if self.own_id.as_deref() != own_id {
            self.own_id = own_id.map(str::to_owned);
        }
        if !voice.in_voice {
            self.own_voice = OwnVoice::default();
            self.ghost = None;
            self.stop_share();
            self.watches.clear();
            return;
        }
        let own = participants
            .iter()
            .find(|p| Some(p.user_id.as_str()) == own_id);
        let voice_session = own.and_then(|p| p.sfu_session_id.as_ref());
        self.own_voice.update(voice.connected, voice_session);
        let ours = voice_session.is_some() && voice_session == self.own_voice.session_id.as_ref();
        let screen = own.and_then(|p| p.screen.as_ref());
        self.look_for_ghost(screen.filter(|_| ours));
        self.revive_share(online && ours, screen.is_some());
        self.watches.retain(|user_id, watch| {
            let person = participants.iter().find(|p| p.user_id == *user_id);
            let Some(screen) = person.and_then(|p| p.screen.as_ref()) else {
                return false;
            };
            if watch.session_id != screen.session_id {
                watch.session_id.clone_from(&screen.session_id);
                watch.moved = true;
                (watch.live, watch.overloaded) = (false, false);
                let _ = watch.helper.commands.send(HelperCommand::Refresh);
            }
            true
        });
    }

    /// O caso inverso do fantasma: sem o Worker por um tempo, o servidor expira a
    /// tela, mas o vídeo continua conectado ao SFU e o processo não percebe.
    /// `known`: a presença é atual e a voz nela é a deste computador.
    ///
    /// Não precisa de timer: ao vivo, há métricas a cada segundo.
    fn revive_share(&mut self, known: bool, visible: bool) {
        let live = matches!(self.status, ScreenShareStatus::Live { .. });
        let Some(share) = &mut self.share else {
            return;
        };
        if visible && share.launched_at.elapsed() >= REVIVED_AFTER {
            share.revivals = 0;
        }
        if !live || !known || visible {
            share.absent_since = None;
            return;
        }
        let since = *share.absent_since.get_or_insert_with(Instant::now);
        if since.elapsed() < ABSENT_LIMIT {
            return;
        }
        let Some(share) = self.share.take() else {
            return;
        };
        if share.revivals >= MAX_REVIVALS {
            tracing::error!("a sala não recebe a tela, mesmo depois de reiniciar");
            self.status = ScreenShareStatus::Failed {
                message: "a sala não estava recebendo a sua tela; compartilhe de novo".into(),
            };
            return;
        }
        tracing::warn!("a tela sumiu da sala; reiniciando o compartilhamento");
        let Share {
            helper,
            setup,
            revivals,
            ..
        } = share;
        drop(helper); // o novo espera este terminar
        self.launch_share(setup, revivals + 1);
    }

    fn look_for_ghost(&mut self, screen: Option<&ScreenShare>) {
        let Some(screen) = screen.filter(|_| self.share.is_none()) else {
            self.ghost = None;
            return;
        };
        if self.ghost.as_ref().map(|g| &g.session_id) != Some(&screen.session_id) {
            self.ghost = Some(Ghost {
                session_id: screen.session_id.clone(),
                due: Instant::now() + GHOST_DELAY,
                wait: 2 * GHOST_DELAY,
            });
        }
    }

    /// Quando chamar [`Self::stop_ghost`].
    pub fn ghost_due(&self) -> Option<Instant> {
        self.ghost.as_ref().map(|g| g.due)
    }

    /// Encerra no servidor o compartilhamento que sobrou, e tenta de novo até a
    /// presença deixar de mostrá-lo. O pedido cita a sessão: não alcança um
    /// compartilhamento iniciado depois.
    pub fn stop_ghost(&mut self, client: SfuClient) {
        let Some(ghost) = &mut self.ghost else {
            return;
        };
        let lane = self.lanes.get(&Lane::Share);
        if lane.is_some_and(|task| !task.is_finished()) {
            // O próprio processo ainda pode avisar.
            ghost.due = Instant::now() + GHOST_DELAY;
            return;
        }
        ghost.due = Instant::now() + ghost.wait;
        ghost.wait = (2 * ghost.wait).min(MAX_GHOST_WAIT);
        tracing::info!("encerrando no servidor um compartilhamento que já acabou");
        let session_id = ghost.session_id.clone();
        tokio::spawn(async move { client.screen_stop(&session_id).await });
    }

    pub fn on_report(&mut self, report: Report) -> Option<Outcome> {
        let (id, event) = match report {
            Report::Sources(result) => {
                self.listing = None;
                return Some(Outcome::Sources(result.map(fit_sources)));
            }
            Report::Helper { id, event } => (id, event),
        };
        if self
            .share
            .as_ref()
            .is_some_and(|share| share.helper.id == id)
        {
            return self.on_share(event);
        }
        // De um processo que já foi dispensado, não há o que fazer.
        let watched = self.watches.iter().find(|(_, w)| w.helper.id == id);
        let user_id = watched.map(|(user_id, _)| user_id.clone())?;
        self.on_watch(&user_id, event)
    }

    fn on_share(&mut self, event: HelperReport) -> Option<Outcome> {
        let reason = match event {
            HelperReport::Event(HelperEvent::Preview {
                open,
                surface,
                problem,
            }) => {
                let share = self.share.as_mut()?;
                if share.closing_previews > 0 {
                    share.closing_previews -= u32::from(!open);
                } else if open {
                    let current = share.preview.take();
                    share.preview = Some(reported_view(current.as_ref(), surface));
                } else {
                    share.preview = None;
                }
                return problem.map(|problem| {
                    Outcome::Problem(format!(
                        "Não foi possível mostrar a prévia da sua tela\n{problem}"
                    ))
                });
            }
            HelperReport::Event(event) => {
                self.status = match event {
                    HelperEvent::Connected => ScreenShareStatus::Live { fps: 0, kbps: 0 },
                    HelperEvent::Stats { fps, kbps } => ScreenShareStatus::Live { fps, kbps },
                    HelperEvent::Reconnecting { reason } => {
                        ScreenShareStatus::Starting { problem: reason }
                    }
                    HelperEvent::Overloaded { .. }
                    | HelperEvent::View { .. }
                    | HelperEvent::Preview { .. }
                    | HelperEvent::Ended { .. } => return None,
                };
                return None;
            }
            HelperReport::Exited(reason) => reason,
        };
        self.stop_share();
        match reason {
            EndReason::SourceClosed => Some(Outcome::Info(
                "O compartilhamento terminou\nA janela ou tela escolhida não existe mais.".into(),
            )),
            EndReason::Failed { message } => {
                // O motivo fica no estado, onde cabe inteiro.
                self.status = ScreenShareStatus::Failed { message };
                Some(Outcome::Problem("A tela não foi compartilhada".into()))
            }
            EndReason::Stopped | EndReason::WindowClosed | EndReason::NotSharing => None,
        }
    }

    fn on_watch(&mut self, user_id: &str, event: HelperReport) -> Option<Outcome> {
        let watch = self.watches.get_mut(user_id)?;
        let reason = match event {
            HelperReport::Event(event) => {
                match event {
                    HelperEvent::Connected => (watch.live, watch.moved) = (true, false),
                    HelperEvent::Reconnecting { .. } => {
                        (watch.live, watch.overloaded) = (false, false);
                    }
                    HelperEvent::Overloaded { active } => watch.overloaded = active,
                    HelperEvent::View { surface } => {
                        if surface.is_none() {
                            // Vale também se ele precisar ser reiniciado.
                            watch.setup.adapter = None;
                        }
                        watch.view = reported_view(Some(&watch.view), surface);
                    }
                    HelperEvent::Stats { .. }
                    | HelperEvent::Preview { .. }
                    | HelperEvent::Ended { .. } => {}
                }
                return None;
            }
            HelperReport::Exited(reason) => reason,
        };
        let watch = self.watches.remove(user_id)?;
        match reason {
            // Desistiu durante a troca de sessão: a nova já está na presença.
            EndReason::NotSharing | EndReason::Failed { .. } if watch.moved => {
                self.start_watch(watch.setup, watch.session_id);
                None
            }
            EndReason::Failed { message } => Some(Outcome::Problem(format!(
                "Não foi possível mostrar a tela de {}\n{message}",
                watch.setup.display_name
            ))),
            _ => None,
        }
    }

    fn launch(
        &mut self,
        lane: Lane,
        subcommand: &'static str,
        setup: &impl serde::Serialize,
    ) -> Helper {
        self.lanes.retain(|_, task| !task.is_finished());
        self.next_id += 1;
        let id = self.next_id;
        let (commands, command_rx) = mpsc::unbounded_channel();
        let setup = json_line(setup);
        let (launcher, reports) = (self.launcher.clone(), self.reports.clone());
        let previous = self.lanes.remove(&lane);
        let task = tokio::spawn(async move {
            if let Some(previous) = previous {
                let _ = previous.await;
            }
            let report = |event| {
                let _ = reports.send(Report::Helper { id, event });
            };
            let reason = if command_rx.is_closed() {
                EndReason::Stopped // dispensado enquanto esperava
            } else {
                run_helper(launcher, subcommand, setup, command_rx, &report)
                    .await
                    .unwrap_or_else(|error| {
                        tracing::error!(%error, subcommand, "processo de tela não iniciado");
                        failed_to_start(&error)
                    })
            };
            report(HelperReport::Exited(reason));
        });
        self.lanes.insert(lane, task);
        Helper { id, commands }
    }

    /// Encerra tudo e espera os processos saírem, no máximo o prazo de um.
    pub async fn shut_down(mut self) {
        self.sync(LocalVoiceState::default(), false, &[], None);
        if let Some(listing) = self.listing.take() {
            listing.abort();
        }
        for (_, task) in self.lanes.drain() {
            let _ = task.await;
        }
    }
}

fn json_line(value: &impl serde::Serialize) -> String {
    let mut line = serde_json::to_string(value).expect("só textos e números");
    line.push('\n');
    line
}

fn failed_to_start(error: &io::Error) -> EndReason {
    let message = if error.kind() == io::ErrorKind::NotFound {
        "o componente de compartilhamento de tela não foi encontrado; reinstale o Disgraçord"
    } else {
        "o componente de compartilhamento de tela não pôde ser iniciado"
    };
    EndReason::Failed {
        message: message.into(),
    }
}

/// `CreateProcess` pode demorar com um antivírus: fora do laço da aplicação.
async fn spawn(launcher: Launcher, subcommand: &'static str) -> io::Result<Process> {
    tokio::task::spawn_blocking(move || launcher.spawn(subcommand))
        .await
        .map_err(io::Error::other)?
}

/// Acompanha um processo do início ao fim. `commands` fechado pede a parada.
async fn run_helper(
    launcher: Launcher,
    subcommand: &'static str,
    setup: String,
    mut commands: mpsc::UnboundedReceiver<HelperCommand>,
    report: &impl Fn(HelperReport),
) -> io::Result<EndReason> {
    let mut process = spawn(launcher, subcommand).await?;
    let mut stdin = process.child.stdin.take();
    let stdout = process.child.stdout.take().expect("stdout com pipe");
    let mut lines = BufReader::new(stdout).lines();
    if let Some(stdin) = &mut stdin {
        // Se o processo já caiu, a leitura abaixo percebe.
        let _ = stdin.write_all(setup.as_bytes()).await;
    }
    drop(setup);

    let mut ended = None;
    let mut deadline = None;
    loop {
        tokio::select! {
            line = lines.next_line() => {
                let Ok(Some(line)) = line else { break };
                match serde_json::from_str(&line) {
                    Ok(HelperEvent::Ended { reason }) => {
                        ended = Some(reason);
                        deadline.get_or_insert_with(|| Instant::now() + STOP_TIMEOUT);
                    }
                    Ok(event) => report(HelperReport::Event(event)),
                    // Sem o conteúdo, que poderia citar uma janela.
                    Err(_) => tracing::debug!(subcommand, "linha desconhecida do processo de tela"),
                }
            }
            command = commands.recv(), if stdin.is_some() => {
                let line = json_line(&command.unwrap_or(HelperCommand::Stop));
                if let Some(stdin) = &mut stdin {
                    let _ = stdin.write_all(line.as_bytes()).await;
                }
                if command.is_none() {
                    stdin = None;
                    ended.get_or_insert(EndReason::Stopped);
                    deadline.get_or_insert_with(|| Instant::now() + STOP_TIMEOUT);
                }
            }
            () = sleep_until(deadline.unwrap_or_else(Instant::now)), if deadline.is_some() => {
                tracing::warn!(subcommand, "processo de tela encerrado à força");
                let _ = process.child.start_kill();
                break;
            }
        }
    }
    let status = timeout(EXIT_TIMEOUT, process.child.wait()).await;
    if status.is_err() {
        let _ = process.child.kill().await;
    }
    Ok(ended.unwrap_or_else(|| {
        let code = status.ok().and_then(Result::ok).and_then(|s| s.code());
        tracing::error!(subcommand, code, "processo de tela caiu");
        EndReason::Failed {
            message: "o componente de vídeo parou de funcionar; tente de novo".into(),
        }
    }))
}

async fn list_sources(launcher: Launcher) -> Result<Vec<ScreenSource>, String> {
    let list = async {
        let mut process = spawn(launcher, "list").await?;
        let mut output = Vec::new();
        let mut stdout = process.child.stdout.take().expect("stdout com pipe");
        stdout.read_to_end(&mut output).await?;
        Ok::<helper::SourceList, io::Error>(serde_json::from_slice::<SourceList>(&output)?)
    };
    match timeout(LIST_TIMEOUT, list).await {
        Ok(Ok(list)) => Ok(list.sources),
        Ok(Err(error)) if error.kind() == io::ErrorKind::NotFound => Err(
            "O componente de compartilhamento de tela não foi encontrado; reinstale o Disgraçord"
                .into(),
        ),
        Ok(Err(error)) => {
            // O erro do JSON cita só a posição e o tipo esperado.
            tracing::error!(kind = ?error.kind(), "fontes de tela não listadas");
            Err("Não foi possível listar as telas e janelas".into())
        }
        Err(_) => Err("O Windows demorou demais para listar as telas e janelas".into()),
    }
}

/// Faz a lista caber em um frame do IPC: as miniaturas que passarem do limite
/// ficam de fora, começando pelo fim.
fn fit_sources(mut sources: Vec<ScreenSource>) -> Vec<ScreenSource> {
    sources.truncate(MAX_SOURCES);
    let mut images = Vec::with_capacity(sources.len());
    let mut used = 0;
    for source in &mut sources {
        for text in [&mut source.title, &mut source.app] {
            if let Some((end, _)) = text.char_indices().nth(MAX_TITLE_CHARS) {
                text.truncate(end);
            }
        }
        images.push(source.thumbnail.take());
        used += json_line(source).len();
    }
    for (source, image) in sources.iter_mut().zip(images) {
        // Base64 não tem caracteres que o JSON precise escapar.
        let size = image.as_ref().map_or(0, String::len);
        if used + size <= FRAME_BUDGET {
            used += size;
            source.thumbnail = image;
        }
    }
    sources
}

#[cfg(test)]
mod tests {
    use std::io::{BufRead, Write};
    use std::os::windows::fs::OpenOptionsExt;

    use disgracord_protocol::Role;
    use disgracord_protocol::ipc::{IpcEvent, ScreenSourceKind, encode_frame};

    use super::*;

    const WAIT: Duration = Duration::from_secs(20);
    const IN_CALL: LocalVoiceState = LocalVoiceState {
        in_voice: true,
        connected: true,
        muted: false,
        deafened: false,
        push_to_talk: false,
        mic_test: false,
    };

    /// O próprio executável de testes, no papel do processo auxiliar: roda só
    /// `fake_helper`, e as linhas do libtest são ignoradas como desconhecidas.
    fn screens(dir: &Path) -> (Screens, mpsc::UnboundedReceiver<Report>) {
        let (reports, receiver) = mpsc::unbounded_channel();
        let launcher = Launcher {
            program: std::env::current_exe().unwrap(),
            args: ["--exact", "screen::tests::fake_helper", "--nocapture"]
                .into_iter()
                .chain(["--include-ignored", "--skip"])
                .map(Into::into)
                .collect(),
            log: dir.join("screen.log"),
        };
        let mut screens = Screens::new(launcher, reports);
        screens.sync(IN_CALL, true, &[], None);
        (screens, receiver)
    }

    /// Lê a configuração e se comporta como o nome da fonte ou da pessoa pede.
    #[test]
    #[ignore = "processo auxiliar dos outros testes"]
    fn fake_helper() {
        let mut lines = std::io::stdin().lock().lines().map_while(Result::ok);
        let Some(setup) = lines.next() else { return };
        let setup: serde_json::Value = serde_json::from_str(&setup).unwrap();
        assert_eq!(setup["token"], "segredo");
        let mode = setup["source_id"].as_str().or(setup["user_id"].as_str());
        // O endereço do servidor é a pasta do teste: um arquivo exclusivo, que o
        // Windows solta quando o processo morre, flagra dois ao mesmo tempo.
        let vacancy = OpenOptions::new()
            .create(true)
            .append(true)
            .share_mode(0)
            .open(Path::new(setup["server_url"].as_str().unwrap()).join("vaga"));
        // Fora da primeira linha do libtest, que não termina em quebra.
        println!();
        let say = |event: &HelperEvent| {
            print!("{}", json_line(event));
            std::io::stdout().flush().unwrap();
        };
        let end = |reason| say(&HelperEvent::Ended { reason });
        if vacancy.is_err() {
            return end(EndReason::Failed {
                message: "o processo anterior ainda existe".into(),
            });
        }
        if mode == Some("sem-encoder") {
            return end(EndReason::Failed {
                message: "sem encoder".into(),
            });
        }
        // A imagem dentro da interface leva o número da placa no nome.
        let surface = |adapter: Option<i64>| adapter.map(|adapter| format!("imagem-{adapter}"));
        if setup["user_id"].is_string() {
            let surface = surface(setup["adapter"].as_i64());
            // Como em uma placa sem decoder.
            let surface = surface.filter(|_| mode != Some("sem-placa"));
            say(&HelperEvent::View { surface });
        }
        say(&HelperEvent::Connected);
        match mode.unwrap() {
            "cai" => std::process::exit(3),
            "trava" => std::thread::sleep(WAIT),
            _ => {}
        }
        say(&HelperEvent::Stats {
            fps: 60,
            kbps: 8_000,
        });
        let preview = |open, surface, problem| {
            say(&HelperEvent::Preview {
                open,
                surface,
                problem,
            });
        };
        let received = Path::new(setup["server_url"].as_str().unwrap()).join("comandos");
        for line in lines {
            let mut log = OpenOptions::new().create(true).append(true).open(&received);
            writeln!(log.as_mut().unwrap(), "{line}").unwrap();
            match serde_json::from_str(&line).unwrap() {
                HelperCommand::Stop => return end(EndReason::Stopped),
                // Desiste, como se o servidor ainda não tivesse a sessão nova.
                HelperCommand::Refresh => return end(EndReason::NotSharing),
                HelperCommand::OpenPreview { .. } if mode == Some("sem-janela") => {
                    preview(false, None, Some("sem janela".into()));
                }
                HelperCommand::OpenPreview { adapter } => {
                    preview(true, surface(adapter), None);
                    if mode == Some("fecha-janela") {
                        preview(false, None, None);
                    }
                }
                HelperCommand::ClosePreview => preview(false, None, None),
                HelperCommand::OpenWindow if setup["user_id"].is_string() => {
                    say(&HelperEvent::View { surface: None });
                }
                HelperCommand::OpenWindow => preview(true, None, None),
            }
        }
    }

    fn access(dir: &Path) -> Access {
        Access {
            server_url: dir.to_string_lossy().into_owned(),
            token: "segredo".into(),
        }
    }

    fn person(user_id: &str, session: Option<&str>) -> ParticipantState {
        ParticipantState {
            user_id: user_id.into(),
            display_name: "Bia".into(),
            bio: String::new(),
            avatar_id: None,
            role: Role::User,
            online: true,
            in_voice: true,
            muted: false,
            deafened: false,
            sfu_session_id: None,
            track_name: None,
            screen: session.map(|id| ScreenShare {
                session_id: id.into(),
                started_at: 1,
            }),
        }
    }

    /// Aplica relatos até o estado satisfazer `done`; devolve o que houver a
    /// mostrar.
    async fn until(
        screens: &mut Screens,
        reports: &mut mpsc::UnboundedReceiver<Report>,
        done: impl Fn(&LocalScreenState) -> bool,
    ) -> Vec<Outcome> {
        let mut outcomes = Vec::new();
        let wait = async {
            while !done(&screens.state()) {
                outcomes.extend(screens.on_report(reports.recv().await.unwrap()));
            }
        };
        let finished = timeout(WAIT, wait).await;
        assert!(finished.is_ok(), "parou em {:?}", screens.state());
        outcomes
    }

    fn live(state: &LocalScreenState) -> bool {
        state.share
            == ScreenShareStatus::Live {
                fps: 60,
                kbps: 8_000,
            }
    }

    #[tokio::test]
    async fn sharing_starts_reports_failures_and_ends_with_the_call() {
        let dir = tempfile::tempdir().unwrap();
        let (mut screens, mut reports) = screens(dir.path());
        let failed = |s: &LocalScreenState| matches!(s.share, ScreenShareStatus::Failed { .. });

        screens
            .start_share(access(dir.path()), "sem-encoder".into())
            .unwrap();
        let starting = ScreenShareStatus::Starting { problem: None };
        assert_eq!(screens.state().share, starting);
        let outcomes = until(&mut screens, &mut reports, failed).await;
        assert!(
            matches!(&outcomes[..], [Outcome::Problem(_)]),
            "{outcomes:?}"
        );
        assert_eq!(
            screens.state().share,
            ScreenShareStatus::Failed {
                message: "sem encoder".into()
            }
        );

        screens
            .start_share(access(dir.path()), "cai".into())
            .unwrap();
        until(&mut screens, &mut reports, failed).await;

        // Trocar de fonte espera o processo anterior, mesmo que ele trave.
        screens
            .start_share(access(dir.path()), "trava".into())
            .unwrap();
        until(&mut screens, &mut reports, |s| {
            matches!(s.share, ScreenShareStatus::Live { .. })
        })
        .await;
        screens
            .start_share(access(dir.path()), "monitor:DISPLAY1".into())
            .unwrap();
        until(&mut screens, &mut reports, live).await;

        // Sair da chamada para tudo na hora, sem esperar o processo.
        screens.sync(LocalVoiceState::default(), false, &[], None);
        assert_eq!(screens.state(), LocalScreenState::default());
        assert!(screens.start_share(access(dir.path()), "x".into()).is_err());
        timeout(WAIT, screens.shut_down()).await.unwrap();
    }

    #[tokio::test]
    async fn watching_follows_the_publisher() {
        let dir = tempfile::tempdir().unwrap();
        let (mut screens, mut reports) = screens(dir.path());
        assert!(
            screens
                .watch(access(dir.path()), &person("bia", None), None)
                .is_err()
        );
        screens
            .watch(access(dir.path()), &person("bia", Some("s1")), None)
            .unwrap();
        let watching = |s: &LocalScreenState| s.watching.iter().any(|w| w.live);
        until(&mut screens, &mut reports, watching).await;

        // O publicador trocou de sessão: volta sozinho, mesmo se o processo
        // tiver desistido no meio.
        screens.sync(IN_CALL, true, &[person("bia", Some("s2"))], None);
        assert!(!watching(&screens.state()));
        let before = screens.next_id;
        let outcomes = until(&mut screens, &mut reports, watching).await;
        assert!(outcomes.is_empty(), "{outcomes:?}");
        assert_eq!(screens.next_id, before + 1);

        // Parou de compartilhar: a janela fecha.
        screens.sync(IN_CALL, true, &[person("bia", None)], None);
        assert_eq!(screens.state(), LocalScreenState::default());
        timeout(WAIT, screens.shut_down()).await.unwrap();
    }

    #[tokio::test]
    async fn the_own_screen_is_previewed_only_while_shared_from_here() {
        let dir = tempfile::tempdir().unwrap();
        let (mut screens, mut reports) = screens(dir.path());
        // A conta compartilha, mas de outro computador.
        let [me] = own("outro", Some("t0"));
        screens.sync(IN_CALL, true, std::slice::from_ref(&me), Some("ana"));
        assert!(screens.watch(access(dir.path()), &me, None).is_err());

        let open = |s: &LocalScreenState| s.watching.iter().any(|w| w.user_id == "ana" && w.live);
        let closed = |s: &LocalScreenState| s.watching.is_empty();
        let share = |screens: &mut Screens, source: &str| {
            screens
                .start_share(access(dir.path()), source.into())
                .unwrap();
            assert!(
                screens.watch(access(dir.path()), &me, None).is_err(),
                "iniciando"
            );
        };
        share(&mut screens, "tela");
        until(&mut screens, &mut reports, live).await;
        screens.watch(access(dir.path()), &me, None).unwrap();
        until(&mut screens, &mut reports, open).await;
        screens.stop_watching("ana");
        until(&mut screens, &mut reports, closed).await;
        assert!(live(&screens.state()), "o compartilhamento continua");

        // Junto com o compartilhamento, a prévia acaba.
        screens.watch(access(dir.path()), &me, None).unwrap();
        until(&mut screens, &mut reports, open).await;
        screens.stop_share();
        assert_eq!(screens.state(), LocalScreenState::default());

        // Trocar de fonte também a fecha.
        share(&mut screens, "tela");
        until(&mut screens, &mut reports, live).await;
        screens.watch(access(dir.path()), &me, None).unwrap();
        until(&mut screens, &mut reports, open).await;
        share(&mut screens, "fecha-janela");
        assert!(closed(&screens.state()));

        // Fechada pela própria janela, sem pedido daqui.
        until(&mut screens, &mut reports, live).await;
        screens.watch(access(dir.path()), &me, None).unwrap();
        until(&mut screens, &mut reports, open).await;
        until(&mut screens, &mut reports, closed).await;
        assert!(live(&screens.state()));

        share(&mut screens, "sem-janela");
        until(&mut screens, &mut reports, live).await;
        screens.watch(access(dir.path()), &me, None).unwrap();
        let outcome = screens.on_report(reports.recv().await.unwrap());
        assert!(matches!(outcome, Some(Outcome::Problem(_))), "{outcome:?}");
        assert!(live(&screens.state()));
        timeout(WAIT, screens.shut_down()).await.unwrap();
    }

    #[tokio::test]
    async fn at_most_four_screens_are_watched_besides_the_preview() {
        let dir = tempfile::tempdir().unwrap();
        let (mut screens, mut reports) = screens(dir.path());
        let [me] = own("v1", Some("t1"));
        screens.sync(IN_CALL, true, std::slice::from_ref(&me), Some("ana"));
        screens
            .start_share(access(dir.path()), "tela".into())
            .unwrap();
        until(&mut screens, &mut reports, live).await;
        screens.watch(access(dir.path()), &me, None).unwrap();
        until(&mut screens, &mut reports, |s| !s.watching.is_empty()).await;
        // Sem ceder às tasks daqui em diante, nenhum outro processo chega a iniciar.
        for user in ["a", "b", "c", "d", "a"] {
            screens
                .watch(access(dir.path()), &person(user, Some("s")), None)
                .unwrap();
        }
        assert_eq!(screens.state().watching.len(), 5);
        screens.watch(access(dir.path()), &me, None).unwrap();
        for adapter in [None, Some(7)] {
            let result = screens.watch(access(dir.path()), &person("e", Some("s")), adapter);
            assert!(result.is_err());
        }
        assert_eq!(screens.state().watching.len(), 5, "nada foi fechado");
        // Dentro da interface, a quarta dá lugar a outra.
        screens.stop_watching("d");
        for user in ["d", "e"] {
            screens
                .watch(access(dir.path()), &person(user, Some("s")), Some(7))
                .unwrap();
        }
        assert_eq!(embedded(&screens.state()), [("e", None)]);
        assert_eq!(screens.state().watching.len(), 5);
        screens.shut_down().await;
    }

    /// Quem aparece dentro da interface, e a imagem.
    fn embedded(state: &LocalScreenState) -> Vec<(&str, Option<&str>)> {
        let shown = state.watching.iter().filter_map(|w| match &w.view {
            ScreenView::Embedded { surface } => Some((w.user_id.as_str(), surface.as_deref())),
            ScreenView::Window => None,
        });
        shown.collect()
    }

    /// Espera o processo falso receber `command`.
    async fn received(access: &Access, command: HelperCommand) {
        let path = Path::new(&access.server_url).join("comandos");
        let line = json_line(&command);
        let wait = async {
            while !std::fs::read_to_string(&path).is_ok_and(|log| log.contains(&line)) {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        };
        let arrived = timeout(Duration::from_secs(5), wait).await;
        assert!(arrived.is_ok(), "{command:?} não chegou");
    }

    #[tokio::test]
    async fn one_screen_at_a_time_is_shown_inside_the_interface() {
        const ADAPTER: Option<i64> = Some(7);
        let dir = tempfile::tempdir().unwrap();
        // Cada processo falso usa a pasta dele com exclusividade.
        let [ana, bia, caio] = ["ana", "bia", "caio"].map(|name| {
            let path = dir.path().join(name);
            std::fs::create_dir(&path).unwrap();
            access(&path)
        });
        let (mut screens, mut reports) = screens(dir.path());
        let [me] = own("v1", Some("t1"));
        let room = [me, person("bia", Some("s1")), person("caio", Some("s1"))];
        screens.sync(IN_CALL, true, &room, Some("ana"));
        let [me, b, c] = &room;
        let shows = |user: &'static str| {
            move |s: &LocalScreenState| embedded(s) == [(user, Some("imagem-7"))]
        };

        screens.watch(bia.clone(), b, ADAPTER).unwrap();
        assert_eq!(embedded(&screens.state()), [("bia", None)], "abrindo");
        until(&mut screens, &mut reports, shows("bia")).await;

        // Outra pessoa toma o lugar; a primeira deixa de ser assistida.
        screens.watch(caio.clone(), c, ADAPTER).unwrap();
        assert_eq!(embedded(&screens.state()), [("caio", None)]);
        assert_eq!(screens.state().watching.len(), 1);
        until(&mut screens, &mut reports, shows("caio")).await;

        // Para uma janela, no mesmo processo, e vale também se ele reiniciar.
        let before = screens.next_id;
        screens.watch(caio.clone(), c, None).unwrap();
        assert!(embedded(&screens.state()).is_empty());
        assert_eq!(screens.state().watching.len(), 1);
        assert_eq!(screens.next_id, before);
        assert_eq!(screens.watches["caio"].setup.adapter, None);
        received(&caio, HelperCommand::OpenWindow).await;
        // Um aviso atrasado não a traz de volta.
        screens.on_report(Report::Helper {
            id: screens.watches["caio"].helper.id,
            event: HelperReport::Event(HelperEvent::View {
                surface: Some("imagem-7".into()),
            }),
        });
        assert!(embedded(&screens.state()).is_empty());

        // A prévia da própria tela disputa o mesmo lugar, e a janela não.
        screens
            .start_share(ana.clone(), "monitor:DISPLAY1".into())
            .unwrap();
        assert!(screens.state().sharing_monitor);
        until(&mut screens, &mut reports, live).await;
        screens.watch(bia.clone(), b, ADAPTER).unwrap();
        until(&mut screens, &mut reports, shows("bia")).await;
        screens.watch(ana.clone(), me, ADAPTER).unwrap();
        // Sem um instante vazio, em que a interface mostraria as mensagens.
        assert_eq!(embedded(&screens.state()), [("ana", None)]);
        until(&mut screens, &mut reports, shows("ana")).await;
        assert_eq!(screens.watches.keys().collect::<Vec<_>>(), ["caio"]);

        // A interface fechou: só a janela e o compartilhamento continuam.
        screens.close_embedded();
        assert_eq!(screens.state().watching.len(), 1);
        assert!(live(&screens.state()));

        // Reaberta antes de o processo responder: a resposta é sobre a anterior.
        screens.watch(ana.clone(), me, ADAPTER).unwrap();
        while !shows("ana")(&screens.state()) {
            let report = timeout(WAIT, reports.recv()).await.unwrap().unwrap();
            screens.on_report(report);
            assert_eq!(embedded(&screens.state()).len(), 1);
        }
        screens.watch(ana.clone(), me, None).unwrap();
        assert!(embedded(&screens.state()).is_empty());
        received(&ana, HelperCommand::OpenWindow).await;
        screens.close_embedded();
        assert_eq!(screens.state().watching.len(), 2);
        timeout(WAIT, screens.shut_down()).await.unwrap();
    }

    #[tokio::test]
    async fn a_screen_that_cannot_be_embedded_opens_a_window() {
        let dir = tempfile::tempdir().unwrap();
        let (mut screens, mut reports) = screens(dir.path());
        let person = person("sem-placa", Some("s"));
        screens.watch(access(dir.path()), &person, Some(7)).unwrap();
        assert_eq!(embedded(&screens.state()), [("sem-placa", None)]);
        until(&mut screens, &mut reports, |s| embedded(s).is_empty()).await;
        assert_eq!(screens.state().watching.len(), 1);
        assert_eq!(screens.watches["sem-placa"].setup.adapter, None);
        timeout(WAIT, screens.shut_down()).await.unwrap();
    }

    /// Servidor que só anota as sessões que pedem para encerrar.
    async fn stop_server() -> (SfuClient, mpsc::UnboundedReceiver<String>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let (sender, stopped) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let mut request = Vec::new();
                while !request.ends_with(b"}") {
                    if stream.read_buf(&mut request).await.unwrap_or(0) == 0 {
                        break;
                    }
                }
                let request = String::from_utf8(request).unwrap();
                assert!(request.starts_with("POST /api/screen/stop"));
                let body = request.split_once("\r\n\r\n").unwrap().1;
                let body: serde_json::Value = serde_json::from_str(body).unwrap();
                let _ = sender.send(body["session_id"].as_str().unwrap().to_owned());
                // Sem resposta: o pedido falha.
            }
        });
        let token = disgracord_net::sfu_client::Secret::new("segredo");
        (SfuClient::new(&url, Some(token)).unwrap(), stopped)
    }

    fn own(voice: &str, screen: Option<&str>) -> [ParticipantState; 1] {
        let mut own = person("ana", screen);
        own.sfu_session_id = Some(voice.into());
        [own]
    }

    #[tokio::test]
    async fn a_share_whose_process_died_is_stopped_on_the_server() {
        let dir = tempfile::tempdir().unwrap();
        let (mut screens, mut reports) = screens(dir.path());
        let (client, mut stopped) = stop_server().await;
        let sync = |screens: &mut Screens, voice, screen| {
            screens.sync(IN_CALL, true, &own(voice, screen), Some("ana"));
        };
        sync(&mut screens, "v1", None);
        screens
            .start_share(access(dir.path()), "cai".into())
            .unwrap();
        // Enquanto há compartilhamento, a sessão na presença é legítima.
        sync(&mut screens, "v1", Some("t1"));
        assert!(screens.ghost_due().is_none());
        until(&mut screens, &mut reports, |s| {
            matches!(s.share, ScreenShareStatus::Failed { .. })
        })
        .await;

        // Um pedido perdido é repetido enquanto a sala mostrar a tela.
        for _ in 0..2 {
            sync(&mut screens, "v1", Some("t1"));
            while stopped.is_empty() {
                sleep_until(screens.ghost_due().unwrap()).await;
                screens.stop_ghost(client.clone());
                tokio::time::sleep(GHOST_DELAY / 2).await;
            }
            assert_eq!(stopped.recv().await.unwrap(), "t1");
        }

        // Recomeçou, e a presença ainda é a antiga: nada a encerrar.
        screens
            .start_share(access(dir.path()), "tela".into())
            .unwrap();
        sync(&mut screens, "v1", Some("t1"));
        assert!(screens.ghost_due().is_none());
        screens.stop_share();

        // A voz passou para outro computador, que compartilha a tela dele.
        sync(&mut screens, "outro", Some("t2"));
        assert!(screens.ghost_due().is_none());
        // Já uma reconexão nossa troca a sessão de voz e a tela continua nossa.
        let connecting = LocalVoiceState {
            connected: false,
            ..IN_CALL
        };
        screens.sync(connecting, true, &own("v1", Some("t1")), Some("ana"));
        sync(&mut screens, "v2", Some("t1"));
        assert!(screens.ghost_due().is_some());
        timeout(WAIT, screens.shut_down()).await.unwrap();
    }

    #[tokio::test]
    async fn a_share_the_room_lost_is_restarted_a_few_times() {
        let dir = tempfile::tempdir().unwrap();
        let (mut screens, mut reports) = screens(dir.path());
        let sync = |screens: &mut Screens, online, voice, screen| {
            screens.sync(IN_CALL, online, &own(voice, screen), Some("ana"));
        };
        let absent = async |screens: &mut Screens, online, voice| {
            sync(screens, online, voice, None);
            tokio::time::sleep(ABSENT_LIMIT).await;
            sync(screens, online, voice, None);
        };
        sync(&mut screens, true, "v1", None);
        screens
            .start_share(access(dir.path()), "tela".into())
            .unwrap();
        // Ainda iniciando: é cedo para aparecer na sala.
        absent(&mut screens, true, "v1").await;
        until(&mut screens, &mut reports, live).await;

        // Presença parada, voz de outro computador ou uma falta breve não contam.
        absent(&mut screens, false, "v1").await;
        absent(&mut screens, true, "outro").await;
        sync(&mut screens, true, "v1", None);
        sync(&mut screens, true, "v1", Some("t1"));
        sync(&mut screens, true, "v1", None);
        assert!(live(&screens.state()));

        for _ in 0..MAX_REVIVALS {
            let before = screens.next_id;
            absent(&mut screens, true, "v1").await;
            assert_eq!(screens.next_id, before + 1);
            let share = screens.share.as_ref().unwrap();
            assert_eq!(share.setup.source_id, "tela");
            until(&mut screens, &mut reports, live).await;
        }
        absent(&mut screens, true, "v1").await;
        assert!(matches!(
            screens.state().share,
            ScreenShareStatus::Failed { .. }
        ));
        timeout(WAIT, screens.shut_down()).await.unwrap();
    }

    #[test]
    fn thumbnails_that_do_not_fit_are_dropped() {
        let source = |index: usize| ScreenSource {
            id: format!("window:{index}"),
            kind: ScreenSourceKind::Window,
            title: "\u{1}".repeat(30_000),
            app: "Programa".into(),
            width: 1920,
            height: 1080,
            primary: false,
            minimized: false,
            thumbnail: Some("A".repeat(60_000)),
        };
        let sources = fit_sources((0..MAX_SOURCES + 5).map(source).collect());
        assert_eq!(sources.len(), MAX_SOURCES);
        assert!(sources[0].thumbnail.is_some());
        assert!(sources[MAX_SOURCES - 1].thumbnail.is_none());
        encode_frame(&IpcEvent::ScreenSourcesLoaded(sources)).unwrap();
    }
}
