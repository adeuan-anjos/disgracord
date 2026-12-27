//! Prioridade para o jogo em primeiro plano.
//!
//! O jogo é a janela em foco que o próprio Windows registrou como jogo, ou que
//! usa a tela cheia exclusiva do Direct3D. Enquanto ele roda, os outros programas
//! da pessoa cedem processador, placa de vídeo e memória. O jogo também sobe, mas só
//! se não tiver anti-cheat; um protegido é o Windows que abre já com prioridade alta
//! ([`launch`]).
//!
//! Em um Ryzen com V-Cache em só um CCD, o Windows com o driver da AMD já costuma
//! levar o jogo para lá. Quando não levam, este módulo leva o jogo, se ele não
//! tiver anti-cheat, e manda os outros programas para o outro CCD.
//!
//! O que muda fica anotado em disco antes de mudar, e a anotação só sai depois de
//! confirmado que voltou: após uma queda, o próximo início desfaz.

mod cpu;
pub mod launch;
mod process;

use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::channel;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use disgracord_protocol::ipc::{GameCores, GameStatus};
use tokio::sync::mpsc::UnboundedSender;
use windows::Win32::Foundation::{ERROR_SUCCESS, HWND, LPARAM, WPARAM};
use windows::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, KEY_READ, RRF_RT_REG_SZ, RegEnumKeyExW, RegGetValueW, RegOpenKeyExW,
};
use windows::Win32::System::SystemInformation::GetSystemWindowsDirectoryW;
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Accessibility::{HWINEVENTHOOK, SetWinEventHook, UnhookWinEvent};
use windows::Win32::UI::Shell::{
    QUNS_BUSY, QUNS_RUNNING_D3D_FULL_SCREEN, SHQueryUserNotificationState,
};
use windows::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, EVENT_SYSTEM_FOREGROUND, GetForegroundWindow, GetMessageW,
    GetWindowThreadProcessId, KillTimer, MSG, PM_NOREMOVE, PeekMessageW, PostThreadMessageW,
    SetTimer, WINEVENT_OUTOFCONTEXT, WINEVENT_SKIPOWNPROCESS, WM_APP, WM_TIMER,
};
use windows::core::{Owned, PWSTR, w};

use self::cpu::SplitCache;
use self::process::{Changed, Entry, Process};
use crate::storage::write_atomic;

/// O foco mudou, ou a preferência.
const WM_CHECK: u32 = WM_APP + 1;
const TICK: Duration = Duration::from_secs(5);
/// Quantas vezes conferir de novo uma janela recém-aberta: o Windows leva alguns
/// segundos para registrar um jogo novo.
const RECHECKS: u32 = 6;
/// Tempo fora do jogo, em um Alt+Tab, até devolver tudo.
const AWAY: Duration = Duration::from_secs(10);
/// Quantas conferências seguidas sem o driver da AMD agir até agirmos: a troca de
/// preferência dele não é instantânea.
const STEERING_TICKS: u32 = 3;
/// Conferências até subir o jogo: um anti-cheat pode abrir depois dele.
const RAISE_TICKS: u32 = 3;
/// Novas tentativas de devolver o que falhou, antes de deixar para o próximo início.
const RESTORE_RETRIES: u32 = 12;

const JOURNAL: &str = "game-mode.json";

/// Processos de anti-cheat: com um deles rodando, o jogo não é aberto para ajuste.
const ANTI_CHEATS: [&str; 7] = [
    "beservice",
    "vgc",
    "vgtray",
    "easyanticheat",
    "eaanticheat",
    "faceit",
    "gameguard",
];
/// Jogos com anti-cheat, pelo executável: reconhecidos mesmo sem o registro do
/// Windows, e nunca abertos para ajuste.
const PROTECTED_GAMES: [&str; 10] = [
    "tslgame.exe",
    "league of legends.exe",
    "valorant-win64-shipping.exe",
    "cod.exe",
    "cs2.exe",
    "fortniteclient-win64-shipping.exe",
    "r5apex.exe",
    "r5apex_dx12.exe",
    "rainbowsix.exe",
    "rainbowsix_dx11.exe",
];
/// Registrados pelo Windows como jogo, mas são só a janela de entrada.
const LAUNCHERS: [&str; 3] = ["leagueclient", "riotclient", "execpubg"];
/// Voz, transmissão, áudio, entrada e sobreposições: precisam do mesmo ritmo do
/// jogo. Comparado com o começo do nome.
const KEPT: [&str; 26] = [
    "disgracord",
    "discord",
    "ts3client",
    "teamspeak",
    "mumble",
    "obs32",
    "obs64",
    "streamlabs",
    "voicemeeter",
    "audiodg",
    "steam.exe",
    "gameoverlayui",
    "nvcontainer",
    "nvidia",
    "nvsphelper",
    "radeonsoftware",
    "amdrsserv",
    "rtss",
    "msiafterburner",
    "lghub",
    "razer",
    "icue",
    "steelseries",
    "riotclient",
    "leagueclient",
    "epicgameslauncher",
];

fn starts_with_any(name: &str, prefixes: &[&str]) -> bool {
    prefixes.iter().any(|prefix| name.starts_with(prefix))
}

/// Vigia o jogo em uma thread própria. Parar, ou soltar, desfaz tudo.
pub struct GameMode {
    enabled: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    thread_id: u32,
    thread: Option<JoinHandle<()>>,
}

impl GameMode {
    /// `root` guarda as anotações. Cada mudança de estado vai para `events`.
    pub fn start(
        root: &Path,
        enabled: bool,
        events: UnboundedSender<GameStatus>,
    ) -> std::io::Result<Self> {
        let journal = root.join(JOURNAL);
        let enabled = Arc::new(AtomicBool::new(enabled));
        let stop = Arc::new(AtomicBool::new(false));
        let shared = (Arc::clone(&enabled), Arc::clone(&stop));
        let (ready_tx, ready) = channel();
        let thread = thread::Builder::new()
            .name("game-mode".into())
            .spawn(move || {
                let (enabled, stop) = shared;
                let hook = match Hook::install() {
                    Ok(hook) => hook,
                    Err(error) => {
                        let _ = ready_tx.send(Err(error));
                        return;
                    }
                };
                // SAFETY: consulta sem argumentos.
                let _ = ready_tx.send(Ok(unsafe { GetCurrentThreadId() }));
                Watcher::new(journal, enabled, stop, events).run();
                drop(hook);
            })?;
        let thread_id = ready.recv().map_err(std::io::Error::other)??;
        Ok(Self {
            enabled,
            stop,
            thread_id,
            thread: Some(thread),
        })
    }

    pub fn set_enabled(&self, enabled: bool) {
        self.enabled.store(enabled, Ordering::Relaxed);
        self.post(WM_CHECK);
    }

    fn post(&self, message: u32) -> bool {
        // SAFETY: a fila existe desde `start`; sem a thread, a chamada só falha.
        unsafe { PostThreadMessageW(self.thread_id, message, WPARAM(0), LPARAM(0)) }.is_ok()
    }
}

impl Drop for GameMode {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        let Some(thread) = self.thread.take() else {
            return;
        };
        // Com a fila cheia o aviso é recusado, mas a thread a esvazia e vê `stop`.
        while !self.post(WM_CHECK) && !thread.is_finished() {
            thread::sleep(Duration::from_millis(10));
        }
        let _ = thread.join();
    }
}

thread_local! {
    static THREAD: Cell<u32> = const { Cell::new(0) };
}

unsafe extern "system" fn foreground_changed(
    _: HWINEVENTHOOK,
    _: u32,
    _: HWND,
    _: i32,
    _: i32,
    _: u32,
    _: u32,
) {
    // SAFETY: roda na thread do laço; tratar depois evita trabalho dentro do aviso.
    let _ = unsafe { PostThreadMessageW(THREAD.get(), WM_CHECK, WPARAM(0), LPARAM(0)) };
}

/// Aviso de troca de janela. Roda fora do contexto: nada é carregado em outros
/// processos.
struct Hook(HWINEVENTHOOK);

impl Hook {
    /// Vale para a thread atual, que precisa ter um laço de mensagens.
    fn install() -> std::io::Result<Self> {
        let mut message = MSG::default();
        // SAFETY: `PeekMessageW` cria a fila antes de alguém postar nela; a rotina
        // do aviso é `'static`.
        unsafe {
            let _ = PeekMessageW(&mut message, None, 0, 0, PM_NOREMOVE);
            THREAD.set(GetCurrentThreadId());
            let hook = SetWinEventHook(
                EVENT_SYSTEM_FOREGROUND,
                EVENT_SYSTEM_FOREGROUND,
                None,
                Some(foreground_changed),
                0,
                0,
                WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS,
            );
            if hook.is_invalid() {
                return Err(std::io::Error::other("sem avisos de troca de janela"));
            }
            Ok(Self(hook))
        }
    }
}

impl Drop for Hook {
    fn drop(&mut self) {
        // SAFETY: instalado em `install`, nesta mesma thread.
        let _ = unsafe { UnhookWinEvent(self.0) };
    }
}

struct Watcher {
    journal: PathBuf,
    enabled: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    events: UnboundedSender<GameStatus>,
    split: Option<SplitCache>,
    timer: usize,
    rechecks: u32,
    session: Option<Session>,
    /// O que ainda não voltou ao normal, e quantas tentativas restam.
    pending: Vec<Changed>,
    retries: u32,
    status: GameStatus,
}

impl Watcher {
    fn new(
        journal: PathBuf,
        enabled: Arc<AtomicBool>,
        stop: Arc<AtomicBool>,
        events: UnboundedSender<GameStatus>,
    ) -> Self {
        Self {
            journal,
            enabled,
            stop,
            events,
            split: SplitCache::detect(),
            timer: 0,
            rechecks: 0,
            session: None,
            pending: Vec::new(),
            retries: RESTORE_RETRIES,
            status: idle_status(),
        }
    }

    fn run(mut self) {
        match load_journal(&self.journal) {
            Ok(changed) => self.restore(changed),
            Err(error) => {
                // Gravar por cima perderia o que falta devolver.
                tracing::error!(%error, "anotação de prioridades ilegível; nada será mudado");
                let _ = self.events.send(GameStatus::default()); // indisponível
                return;
            }
        }
        self.check(true);
        let mut message = MSG::default();
        // SAFETY: laço de mensagens padrão desta thread.
        while !self.stop.load(Ordering::Relaxed)
            && unsafe { GetMessageW(&mut message, None, 0, 0) }.0 > 0
        {
            match message.message {
                WM_CHECK => self.check(true),
                WM_TIMER if message.wParam.0 == self.timer => self.check(false),
                _ => {
                    // SAFETY: mensagem recebida acima.
                    unsafe { DispatchMessageW(&message) };
                }
            }
        }
        self.finish();
    }

    /// `changed`: o foco ou a preferência mudou; senão, é o relógio.
    fn check(&mut self, changed: bool) {
        // Durante um jogo, o que falta devolver espera: a anotação é dos dois.
        if self.session.is_none() && !self.pending.is_empty() && self.retries > 0 && !changed {
            self.retries -= 1;
            let pending = std::mem::take(&mut self.pending);
            self.restore(pending);
        }
        self.rechecks = if changed {
            RECHECKS
        } else {
            self.rechecks.saturating_sub(1)
        };
        let enabled = self.enabled.load(Ordering::Relaxed);
        let front = enabled.then(game_in_front).flatten();
        if !enabled {
            self.finish();
            self.rechecks = 0;
        }
        if let Some(session) = &mut self.session {
            if front.as_ref().is_some_and(|game| game.is(&session.game)) {
                if session.left_at.take().is_some() {
                    session.unsteered = 0;
                }
            } else {
                let left_at = *session.left_at.get_or_insert_with(Instant::now);
                session.unsteered = 0;
                if front.is_some() || !session.game.running() || left_at.elapsed() >= AWAY {
                    self.finish();
                }
            }
        }
        if let Some(game) = front
            && self.session.is_none()
        {
            tracing::info!("jogo em primeiro plano; o resto cede prioridade");
            self.session = Some(Session::new(game, registered_games()));
        }
        if let Some(session) = &mut self.session {
            if (!changed || session.is_new())
                && let Some(entries) = process::list()
            {
                let steered = self.split.as_ref().and_then(SplitCache::steered_by_windows);
                let split = self.split.as_ref().map(|split| (split, steered));
                session.tick(&entries, split, &self.journal, &self.pending);
            }
            let status = session.status(self.split.is_some());
            self.report(status);
        }

        let waiting = self.rechecks > 0
            // Algo em tela cheia que ainda não se sabe se é jogo.
            || (enabled && self.session.is_none() && is_fullscreen())
            || (!self.pending.is_empty() && self.retries > 0);
        if !self.set_timer(self.session.is_some() || waiting) {
            // Sem o relógio, ninguém devolveria as prioridades.
            tracing::error!("sem temporizador; prioridade para jogos suspensa");
            self.finish();
            self.report(GameStatus::default()); // indisponível
        }
    }

    fn set_timer(&mut self, on: bool) -> bool {
        // SAFETY: timer desta thread, sem janela nem rotina.
        unsafe {
            if on && self.timer == 0 {
                self.timer = SetTimer(None, 0, TICK.as_millis() as u32, None);
            } else if !on && self.timer != 0 {
                let _ = KillTimer(None, self.timer);
                self.timer = 0;
            }
        }
        !on || self.timer != 0
    }

    fn finish(&mut self) {
        if let Some(session) = self.session.take() {
            // A sessão não toca em quem está pendente: não há repetidos.
            let mut changed = std::mem::take(&mut self.pending);
            changed.extend(session.changed.into_values());
            self.retries = RESTORE_RETRIES;
            self.restore(changed);
        }
        self.report(idle_status());
    }

    fn restore(&mut self, changed: Vec<Changed>) {
        self.pending = restore_all(changed, process::list);
        if self.pending.is_empty() {
            let _ = std::fs::remove_file(&self.journal);
        } else {
            tracing::warn!(count = self.pending.len(), "prioridades ainda por devolver");
            save_journal(&self.journal, self.pending.iter());
        }
    }

    fn report(&mut self, status: GameStatus) {
        if status != self.status {
            self.status = status.clone();
            let _ = self.events.send(status);
        }
    }
}

fn idle_status() -> GameStatus {
    GameStatus {
        available: true,
        ..GameStatus::default()
    }
}

fn load_journal(journal: &Path) -> std::io::Result<Vec<Changed>> {
    match std::fs::read(journal) {
        Ok(json) => Ok(serde_json::from_slice(&json)?),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(error) => Err(error),
    }
}

/// Sem a anotação em disco, nada pode mudar.
fn save_journal<'a>(journal: &Path, changed: impl Iterator<Item = &'a Changed>) -> bool {
    let changed: Vec<_> = changed.collect();
    let saved = serde_json::to_vec(&changed)
        .map_err(std::io::Error::other)
        .and_then(|json| write_atomic(journal, &json));
    if let Err(error) = &saved {
        tracing::warn!(%error, "prioridades não anotadas");
    }
    saved.is_ok()
}

/// Devolve tudo, também a quem nasceu de um processo rebaixado e herdou a
/// prioridade. O resultado é o que ainda falta.
fn restore_all(changed: Vec<Changed>, list: impl Fn() -> Option<Vec<Entry>>) -> Vec<Changed> {
    let mut pending = changed;
    if pending.is_empty() {
        return pending;
    }
    let mut family: HashMap<u32, Changed> = pending.iter().map(|c| (c.pid, c.clone())).collect();
    // A segunda passada pega os que nasceram durante a primeira.
    for _ in 0..2 {
        let entries = list();
        for (entry, process, created) in by_age(entries.as_deref().unwrap_or_default(), |e| {
            !family.contains_key(&e.pid) && !is_protected(&e.name)
        }) {
            // Em ordem de criação, o neto encontra o filho já na família.
            let parent = family.get(&entry.parent);
            if parent.is_some_and(|parent| parent.passed_on_to(created))
                && let Some(born_low) = Changed::inherited(&process, entry.pid)
            {
                family.insert(entry.pid, born_low.clone());
                pending.push(born_low);
            }
        }
        for changed in &mut pending {
            changed.restore();
        }
        // Sem a lista, os filhos ficariam para trás: todos esperam a próxima vez.
        if entries.is_some() {
            pending.retain_mut(|changed| !changed.restore());
        }
    }
    pending
}

/// Os processos que `keep` aceita, abertos só para consulta, do mais antigo para o
/// mais novo.
fn by_age(entries: &[Entry], keep: impl Fn(&Entry) -> bool) -> Vec<(&Entry, Process, u64)> {
    let mut found: Vec<_> = entries
        .iter()
        .filter(|entry| keep(entry))
        .filter_map(|entry| {
            let process = Process::query(entry.pid)?;
            let created = process.created()?;
            // O PID pode ter passado a outro desde a lista. Com o handle aberto, não
            // passa mais: o nome que vale é este.
            let path = lower_path(&process.path()?);
            path.ends_with(&entry.name)
                .then_some((entry, process, created))
        })
        .collect();
    found.sort_by_key(|&(_, _, created)| created);
    found
}

/// O jogo com a janela em foco.
#[derive(Clone, Debug)]
struct Game {
    pid: u32,
    created: u64,
    path: PathBuf,
}

impl Game {
    fn name(&self) -> String {
        let name = self.path.file_stem().unwrap_or_default();
        name.to_string_lossy().into_owned()
    }

    /// O executável em minúsculas.
    fn file(&self) -> String {
        lower(&self.path.file_name().unwrap_or_default().to_string_lossy())
    }

    fn is(&self, other: &Self) -> bool {
        (self.pid, self.created) == (other.pid, other.created)
    }

    fn running(&self) -> bool {
        !matches!(Process::find(self.pid, self.created), Ok(None))
    }
}

fn game_in_front() -> Option<Game> {
    let mut pid = 0;
    // SAFETY: consultas que toleram janelas já fechadas.
    unsafe { GetWindowThreadProcessId(GetForegroundWindow(), Some(&mut pid)) };
    if pid == 0 {
        return None;
    }
    let process = Process::query(pid)?;
    let game = Game {
        pid,
        created: process.created()?,
        path: process.path()?,
    };
    let name = game.file();
    if starts_with_any(&name, &LAUNCHERS) || starts_with_any(&name, &KEPT) {
        return None;
    }
    let known = PROTECTED_GAMES.contains(&name.as_str());
    (known || is_exclusive_fullscreen() || registered_games().contains(&lower_path(&game.path)))
        .then_some(game)
}

fn is_exclusive_fullscreen() -> bool {
    // SAFETY: consulta sem argumentos.
    unsafe { SHQueryUserNotificationState() }.is_ok_and(|s| s == QUNS_RUNNING_D3D_FULL_SCREEN)
}

/// Inclui um vídeo ou apresentação: não basta para dizer que é um jogo.
fn is_fullscreen() -> bool {
    // SAFETY: consulta sem argumentos.
    unsafe { SHQueryUserNotificationState() }
        .is_ok_and(|s| s == QUNS_RUNNING_D3D_FULL_SCREEN || s == QUNS_BUSY)
}

fn lower(text: &str) -> String {
    text.to_lowercase()
}

fn lower_path(path: &Path) -> String {
    lower(&path.to_string_lossy())
}

/// Os executáveis que o Windows (Modo de Jogo e Game Bar) reconheceu como jogos, em
/// minúsculas.
fn registered_games() -> HashSet<String> {
    let mut key = HKEY::default();
    // SAFETY: ponteiros válidos; a chave é fechada por `Owned`.
    let children = unsafe {
        let path = w!(r"System\GameConfigStore\Children");
        let result = RegOpenKeyExW(HKEY_CURRENT_USER, path, None, KEY_READ, &mut key);
        (result == ERROR_SUCCESS).then(|| Owned::new(key))
    };
    let mut index = 0;
    std::iter::from_fn(move || {
        let children = children.as_ref()?;
        let mut name = [0u16; 256];
        let mut length = name.len() as u32;
        // SAFETY: `length` é a capacidade de `name`.
        let result = unsafe {
            let name = Some(PWSTR(name.as_mut_ptr()));
            RegEnumKeyExW(**children, index, name, &mut length, None, None, None, None)
        };
        index += 1;
        if result != ERROR_SUCCESS {
            return None;
        }
        let mut path = [0u16; 1024];
        let mut bytes = size_of_val(&path) as u32;
        // SAFETY: `name` termina em zero, e `bytes` é o tamanho de `path`.
        let result = unsafe {
            RegGetValueW(
                **children,
                windows::core::PCWSTR(name.as_ptr()),
                w!("MatchedExeFullPath"),
                RRF_RT_REG_SZ,
                None,
                Some(path.as_mut_ptr().cast()),
                Some(&mut bytes),
            )
        };
        let length = path.iter().position(|&c| c == 0).unwrap_or(0);
        // Sem o valor, a entrada é de um jogo que nunca rodou aqui.
        Some((result == ERROR_SUCCESS).then(|| lower(&String::from_utf16_lossy(&path[..length]))))
    })
    .flatten()
    .collect()
}

/// Um jogo ou anti-cheat que nunca é aberto, nem para consulta.
fn is_protected(name: &str) -> bool {
    PROTECTED_GAMES.contains(&name) || starts_with_any(name, &ANTI_CHEATS)
}

/// Na dúvida, sim: um anti-cheat aberto vale para qualquer jogo.
fn has_anti_cheat(game: &str, entries: &[Entry]) -> bool {
    is_protected(game) || entries.iter().any(|e| is_protected(&e.name))
}

/// A pasta do jogo inteiro: os ajudantes dele não são segundo plano.
fn install_dir(exe: &Path) -> PathBuf {
    let mut dir = exe.parent().unwrap_or(exe);
    for folder in exe.ancestors() {
        let common = folder.parent().and_then(Path::file_name);
        if common.is_some_and(|name| name.eq_ignore_ascii_case("common")) {
            dir = folder;
        }
    }
    dir.to_path_buf()
}

fn is_inside(path: &Path, folder: &Path) -> bool {
    Path::new(&lower_path(path)).starts_with(lower_path(folder))
}

/// O jogo e quem o abriu. Nenhum deles é sequer aberto para consulta.
fn family(game: u32, entries: &[Entry]) -> HashSet<u32> {
    let parents: HashMap<u32, u32> = entries.iter().map(|e| (e.pid, e.parent)).collect();
    let mut family = HashSet::from([game]);
    let mut pid = game;
    while let Some(&parent) = parents.get(&pid)
        && family.insert(parent)
    {
        pid = parent;
    }
    family
}

fn windows_dir() -> Option<PathBuf> {
    let mut path = [0u16; 260];
    // SAFETY: a fatia leva o próprio tamanho.
    let length = unsafe { GetSystemWindowsDirectoryW(Some(&mut path)) } as usize;
    (1..path.len())
        .contains(&length)
        .then(|| String::from_utf16_lossy(&path[..length]).into())
}

/// O que `Session::background` encontrou.
#[derive(Default)]
struct Background {
    /// Devem ceder a vez.
    plan: Vec<Changed>,
    /// Herdaram a prioridade baixa de quem os criou, mas não são segundo plano.
    born_low: Vec<Changed>,
}

/// O que foi mudado enquanto um jogo está em primeiro plano.
struct Session {
    game: Game,
    /// Outros jogos do Windows: um deles em segundo plano também não é ajustado.
    games: HashSet<String>,
    left_at: Option<Instant>,
    ticks: u32,
    /// Já se tentou subir o jogo.
    raised: bool,
    changed: HashMap<u32, Changed>,
    /// `(pid, criação)` dos já examinados.
    seen: HashSet<(u32, u64)>,
    /// O Windows prefere o CCD com V-Cache.
    steered: bool,
    /// Conferências seguidas em que não preferiu.
    unsteered: u32,
}

impl Session {
    fn new(game: Game, games: HashSet<String>) -> Self {
        Self {
            game,
            games,
            left_at: None,
            ticks: 0,
            raised: false,
            changed: HashMap::new(),
            seen: HashSet::new(),
            steered: false,
            unsteered: 0,
        }
    }

    fn is_new(&self) -> bool {
        self.ticks == 0
    }

    /// `pending` são os que faltam devolver de antes: continuam na anotação.
    fn tick(
        &mut self,
        entries: &[Entry],
        split: Option<(&SplitCache, Option<bool>)>,
        journal: &Path,
        pending: &[Changed],
    ) {
        self.ticks = self.ticks.saturating_add(1);
        let Background {
            plan: mut new,
            born_low,
        } = self.background(entries, pending);
        for changed in &mut new {
            changed.mark();
            self.changed.insert(changed.pid, changed.clone());
        }
        let saved = new.is_empty() || self.save(journal, pending);
        for changed in &new {
            if !saved {
                self.seen.remove(&(changed.pid, changed.created)); // tenta de novo depois
            }
            if !saved || !changed.lower() {
                self.changed.remove(&changed.pid);
            }
        }
        // Só depois de anotar os filhos deles: normais, não levariam mais até lá.
        for mut changed in born_low {
            if saved {
                changed.restore();
            } else {
                self.seen.remove(&(changed.pid, changed.created));
            }
        }
        if let Some((split, steered)) = split {
            self.steer(entries, split, steered, journal, pending);
        }
        if !self.raised && self.ticks >= RAISE_TICKS {
            self.raise_game(entries, journal, pending);
        }
    }

    fn raise_game(&mut self, entries: &[Entry], journal: &Path, pending: &[Changed]) {
        let (pid, created) = (self.game.pid, self.game.created);
        if has_anti_cheat(&self.game.file(), entries)
            || pending.iter().any(|c| (c.pid, c.created) == (pid, created))
        {
            return;
        }
        let before = self.changed.get(&pid).cloned();
        let mut game = before.unwrap_or_else(|| Changed::untouched(pid, created));
        let previous = self.changed.insert(pid, {
            game.plan_raise();
            game.clone()
        });
        if self.save(journal, pending) {
            game.raise();
            self.raised = true;
        } else if let Some(previous) = previous {
            self.changed.insert(pid, previous);
        } else {
            self.changed.remove(&pid);
        }
    }

    /// Só age quando o driver da AMD não age: mandar trabalho a um CCD estacionado o
    /// acordaria, e o jogo poderia ir junto.
    fn steer(
        &mut self,
        entries: &[Entry],
        split: &SplitCache,
        steered: Option<bool>,
        journal: &Path,
        pending: &[Changed],
    ) {
        // Fora do jogo, a preferência do Windows é outra e não diz nada.
        if self.left_at.is_some() {
            self.unsteered = 0;
            return;
        }
        let Some(steered) = steered else { return };
        self.steered = steered;
        if steered {
            self.unsteered = 0;
            for (pid, changed) in &mut self.changed {
                // O jogo que levamos fica: é para onde o Windows também aponta.
                if *pid != self.game.pid && changed.sets.is_some() {
                    changed.unplace();
                }
            }
            return;
        }
        self.unsteered = self.unsteered.saturating_add(1);
        if self.unsteered < STEERING_TICKS {
            return;
        }
        let mut placing = Vec::new();
        if !has_anti_cheat(&self.game.file(), entries) {
            let (pid, created) = (self.game.pid, self.game.created);
            let game = self.changed.entry(pid);
            let game = game.or_insert_with(|| Changed::untouched(pid, created));
            if game.is_free() {
                game.sets = Some(split.cache.clone());
                placing.push(pid);
            }
        }
        for (pid, changed) in &mut self.changed {
            if *pid != self.game.pid && changed.is_free() {
                changed.sets = Some(split.other.clone());
                placing.push(*pid);
            }
        }
        let saved = placing.is_empty() || self.save(journal, pending);
        for pid in placing {
            if let Some(changed) = self.changed.get_mut(&pid)
                && !(saved && changed.place())
            {
                changed.sets = None;
            }
        }
    }

    /// Examina os processos novos, sem mudar nada. Os `pending` ficam de fora até
    /// voltarem ao normal.
    fn background(&mut self, entries: &[Entry], pending: &[Changed]) -> Background {
        let (Some(own), Some(windows)) = (process::session_of(std::process::id()), windows_dir())
        else {
            return Background::default();
        };
        let family = family(self.game.pid, entries);
        let game_dir = install_dir(&self.game.path);
        let candidates = by_age(entries, |entry| {
            !family.contains(&entry.pid)
                && !is_protected(&entry.name)
                && process::session_of(entry.pid) == Some(own)
        });
        let current: HashSet<_> = candidates.iter().map(|(e, _, c)| (e.pid, *c)).collect();
        self.seen.retain(|seen| current.contains(seen));

        let mut plan: Vec<Changed> = Vec::new();
        let mut born_low: Vec<Changed> = Vec::new();
        for (entry, process, created) in candidates {
            let known = |c: &Changed| (c.pid, c.created) == (entry.pid, created);
            if self.seen.contains(&(entry.pid, created))
                || self.changed.get(&entry.pid).is_some_and(known)
                || pending.iter().any(known)
            {
                continue;
            }
            let Some(path) = process.path() else {
                continue; // tenta de novo na próxima volta
            };
            self.seen.insert((entry.pid, created));
            let mut parents = (plan.iter().chain(&born_low).chain(pending))
                .chain(self.changed.get(&entry.parent))
                .filter(|parent| parent.pid == entry.parent);
            let of_lowered = parents.any(|parent| parent.passed_on_to(created));
            let kept = starts_with_any(&entry.name, &KEPT)
                // O Windows cuida do que é dele (janelas, menu Iniciar, som).
                || is_inside(&path, &windows)
                || is_inside(&path, &game_dir)
                || self.games.contains(&lower_path(&path));
            if !kept {
                plan.extend(Changed::plan(&process, entry.pid, of_lowered));
            } else if of_lowered {
                born_low.extend(Changed::inherited(&process, entry.pid));
            }
        }
        Background { plan, born_low }
    }

    fn save(&self, journal: &Path, pending: &[Changed]) -> bool {
        save_journal(journal, self.changed.values().chain(pending))
    }

    fn status(&self, split: bool) -> GameStatus {
        let placed = |pid: &u32| self.changed.get(pid).is_some_and(|c| c.sets.is_some());
        let cores = if !split {
            GameCores::All
        } else if placed(&self.game.pid) {
            GameCores::VCache
        } else if self.steered {
            GameCores::VCacheByWindows
        } else if self.changed.keys().any(placed) {
            GameCores::OthersMoved
        } else {
            GameCores::Undecided
        };
        GameStatus {
            available: true,
            game: Some(self.game.name()),
            cores,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::process::{Child, Command, Stdio};

    use super::*;

    fn entry(pid: u32, parent: u32, name: &str) -> Entry {
        Entry {
            pid,
            parent,
            name: name.into(),
        }
    }

    #[test]
    fn protected_games_are_recognized() {
        assert!(has_anti_cheat("tslgame.exe", &[]));
        assert!(has_anti_cheat("league of legends.exe", &[]));
        assert!(!has_anti_cheat("gtaiv.exe", &[entry(1, 0, "code.exe")]));
        assert!(has_anti_cheat("outro.exe", &[entry(1, 0, "beservice.exe")]));
    }

    #[test]
    fn the_whole_game_folder_is_the_game() {
        let pubg = r"D:\SteamLibrary\steamapps\common\PUBG\TslGame\Binaries\Win64\TslGame.exe";
        let dir = install_dir(Path::new(pubg));
        assert_eq!(dir, Path::new(r"D:\SteamLibrary\steamapps\common\PUBG"));
        assert!(is_inside(
            Path::new(r"d:\steamlibrary\STEAMAPPS\common\pubg\x.exe"),
            &dir
        ));
        assert!(!is_inside(
            Path::new(r"D:\SteamLibrary\steamapps\common\PUBG 2\x.exe"),
            &dir
        ));
        let other = install_dir(Path::new(r"C:\Jogos\Um\jogo.exe"));
        assert_eq!(other, Path::new(r"C:\Jogos\Um"));
    }

    #[test]
    fn the_family_survives_a_cycle() {
        let entries = [
            entry(3, 2, "jogo"),
            entry(2, 1, "lançador"),
            entry(1, 3, "x"),
            entry(9, 1, "y"),
        ];
        assert_eq!(family(3, &entries), HashSet::from([3, 2, 1]));
    }

    /// Só os processos criados aqui entram na lista: o teste não toca nos da pessoa.
    struct Sandbox {
        dir: tempfile::TempDir,
        children: Vec<Child>,
        entries: Vec<Entry>,
    }

    impl Sandbox {
        fn new() -> Self {
            Self {
                dir: tempfile::tempdir().unwrap(),
                children: Vec::new(),
                entries: Vec::new(),
            }
        }

        fn spawn(&mut self, folder: &str, name: &str) -> u32 {
            self.spawn_at(folder, name, NORMAL)
        }

        fn spawn_at(&mut self, folder: &str, name: &str, class: u32) -> u32 {
            use std::os::windows::process::CommandExt as _;
            let folder = self.dir.path().join(folder);
            std::fs::create_dir_all(&folder).unwrap();
            let exe = folder.join(name);
            let system = std::env::var_os("SystemRoot").unwrap();
            std::fs::copy(Path::new(&system).join(r"System32\cmd.exe"), &exe).unwrap();
            let child = Command::new(exe)
                .args(["/d", "/q", "/k"])
                .creation_flags(0x0800_0000 | class) // sem janela
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .spawn()
                .unwrap();
            let pid = child.id();
            self.children.push(child);
            // Sem o pai: o deste processo de teste seria da família do jogo.
            self.entries.push(entry(pid, 0, name));
            pid
        }

        fn journal(&self) -> PathBuf {
            self.dir.path().join(JOURNAL)
        }

        fn game(&self, pid: u32) -> Game {
            let process = Process::query(pid).unwrap();
            Game {
                pid,
                created: process.created().unwrap(),
                path: process.path().unwrap(),
            }
        }
    }

    impl Drop for Sandbox {
        fn drop(&mut self) {
            for child in &mut self.children {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
    }

    fn priority(pid: u32) -> u32 {
        Process::query(pid).unwrap().priority()
    }

    fn sets(pid: u32) -> Vec<u32> {
        Process::query(pid).unwrap().cpu_sets().unwrap()
    }

    const NORMAL: u32 = 0x20;
    const BELOW: u32 = 0x4000;
    const HIGH: u32 = 0x80;

    fn split() -> SplitCache {
        let [cache, other] = cpu::two_ids();
        SplitCache {
            cache: vec![cache],
            other: vec![other],
        }
    }

    fn end(session: Session, sandbox: &Sandbox) {
        let changed = session.changed.into_values().collect();
        assert_eq!(restore_all(changed, || Some(sandbox.entries.clone())), []);
    }

    #[test]
    fn only_the_background_gives_way_and_everything_comes_back() {
        let mut sandbox = Sandbox::new();
        let game = sandbox.spawn("jogo", "jogo-de-teste.exe");
        let helper = sandbox.spawn("jogo", "ajudante.exe");
        let voice = sandbox.spawn("outro", "discord.exe");
        let browser = sandbox.spawn("outro", "navegador.exe");
        let other_game = sandbox.spawn("outro-jogo", "registrado.exe");
        let journal = sandbox.journal();

        let games = HashSet::from([lower_path(&sandbox.game(other_game).path)]);
        let mut session = Session::new(sandbox.game(game), games);
        session.tick(&sandbox.entries, None, &journal, &[]);
        assert_eq!(priority(browser), BELOW);
        for kept in [game, helper, voice, other_game] {
            assert_eq!(priority(kept), NORMAL);
        }
        assert_eq!(load_journal(&journal).unwrap().len(), 1);

        let late = sandbox.spawn("outro", "atrasado.exe");
        session.tick(&sandbox.entries, None, &journal, &[]);
        assert_eq!(priority(late), BELOW);
        end(session, &sandbox);
        for pid in [game, browser, late] {
            assert_eq!(priority(pid), NORMAL);
        }
    }

    #[test]
    fn the_ccd_is_chosen_only_when_windows_does_not() {
        let mut sandbox = Sandbox::new();
        let game = sandbox.spawn("jogo", "jogo-de-teste.exe");
        let browser = sandbox.spawn("outro", "navegador.exe");
        let (journal, split) = (sandbox.journal(), split());
        let mut session = Session::new(sandbox.game(game), HashSet::new());
        let tick = |session: &mut Session, steered| {
            session.tick(&sandbox.entries, Some((&split, steered)), &journal, &[]);
        };
        for steered in [Some(true), None, Some(false), Some(false)] {
            tick(&mut session, steered);
            assert!(sets(game).is_empty() && sets(browser).is_empty());
        }
        // Um Alt+Tab recomeça a contagem.
        session.left_at = Some(Instant::now());
        tick(&mut session, Some(false));
        session.left_at = None;
        tick(&mut session, Some(false));
        tick(&mut session, Some(false));
        assert!(sets(game).is_empty());
        tick(&mut session, Some(false));
        assert_eq!(
            (sets(game), sets(browser)),
            (split.cache.clone(), split.other.clone())
        );
        assert_eq!(session.status(true).cores, GameCores::VCache);

        // O driver acordou: o segundo plano fica livre.
        tick(&mut session, Some(true));
        assert!(sets(browser).is_empty());
        end(session, &sandbox);
        assert!(sets(game).is_empty());
    }

    #[test]
    fn a_protected_game_is_never_adjusted() {
        let mut sandbox = Sandbox::new();
        let game = sandbox.spawn("jogo", "tslgame.exe");
        let browser = sandbox.spawn("outro", "navegador.exe");
        let (journal, split) = (sandbox.journal(), split());
        let mut session = Session::new(sandbox.game(game), HashSet::new());
        for _ in 0..STEERING_TICKS {
            session.tick(&sandbox.entries, Some((&split, Some(false))), &journal, &[]);
        }
        assert!(!session.changed.contains_key(&game));
        assert_eq!(priority(game), NORMAL);
        assert!(sets(game).is_empty());
        assert_eq!(sets(browser), split.other);
        assert_eq!(session.status(true).cores, GameCores::OthersMoved);
        end(session, &sandbox);
        assert!(sets(browser).is_empty());
    }

    #[test]
    fn a_crash_is_undone_on_the_next_start() {
        let mut sandbox = Sandbox::new();
        let game = sandbox.spawn("jogo", "jogo-de-teste.exe");
        let browser = sandbox.spawn("outro", "navegador.exe");
        let (journal, split) = (sandbox.journal(), split());
        let mut session = Session::new(sandbox.game(game), HashSet::new());
        for _ in 0..STEERING_TICKS {
            session.tick(&sandbox.entries, Some((&split, Some(false))), &journal, &[]);
        }
        assert_eq!(
            (priority(browser), sets(game)),
            (BELOW, split.cache.clone())
        );
        drop(session); // caiu: ninguém devolveu nada

        let changed = load_journal(&journal).unwrap();
        assert_eq!(restore_all(changed, || Some(sandbox.entries.clone())), []);
        assert_eq!(priority(browser), NORMAL);
        assert!(sets(game).is_empty() && sets(browser).is_empty());
    }

    #[test]
    fn without_a_journal_nothing_changes_and_it_tries_again() {
        let mut sandbox = Sandbox::new();
        let game = sandbox.spawn("jogo", "jogo-de-teste.exe");
        let browser = sandbox.spawn("outro", "navegador.exe");
        let mut session = Session::new(sandbox.game(game), HashSet::new());
        let impossible = sandbox.dir.path().join("não existe").join(JOURNAL);
        session.tick(&sandbox.entries, None, &impossible, &[]);
        assert_eq!(priority(browser), NORMAL);
        assert!(session.changed.is_empty());
        session.tick(&sandbox.entries, None, &sandbox.journal(), &[]);
        assert_eq!(priority(browser), BELOW);
        end(session, &sandbox);
    }

    #[test]
    fn an_unprotected_game_goes_up_and_comes_back() {
        let mut sandbox = Sandbox::new();
        let game = sandbox.spawn("jogo", "jogo-de-teste.exe");
        let journal = sandbox.journal();
        let mut session = Session::new(sandbox.game(game), HashSet::new());
        for _ in 1..RAISE_TICKS {
            session.tick(&sandbox.entries, None, &journal, &[]);
            assert_eq!(priority(game), NORMAL);
        }
        // Sem anotar, não sobe; com um anti-cheat aberto, também não.
        let impossible = sandbox.dir.path().join("não existe").join(JOURNAL);
        session.tick(&sandbox.entries, None, &impossible, &[]);
        let mut guarded = sandbox.entries.clone();
        guarded.push(entry(1, 0, "beservice.exe"));
        session.tick(&guarded, None, &journal, &[]);
        assert_eq!(priority(game), NORMAL);

        session.tick(&sandbox.entries, None, &journal, &[]);
        assert_eq!(priority(game), HIGH);
        // A anotação basta para desfazer depois de uma queda.
        let saved = load_journal(&journal).unwrap();
        assert_eq!(restore_all(saved, || Some(sandbox.entries.clone())), []);
        assert_eq!(priority(game), NORMAL);
    }

    /// Uma partida começa com algo da anterior por devolver.
    #[test]
    fn pending_changes_survive_the_next_game() {
        let mut sandbox = Sandbox::new();
        let game = sandbox.spawn("jogo", "jogo-de-teste.exe");
        let old = sandbox.spawn("outro", "antigo.exe");
        let journal = sandbox.journal();
        let mut first = Session::new(sandbox.game(game), HashSet::new());
        first.tick(&sandbox.entries, None, &journal, &[]);
        // Sem a lista de processos, a devolução acontece, mas ainda não se conclui.
        let pending = restore_all(first.changed.into_values().collect(), || None);
        assert_eq!(priority(old), NORMAL);
        assert_eq!(pending.len(), 1);

        let new = sandbox.spawn("outro", "novo.exe");
        let mut second = Session::new(sandbox.game(game), HashSet::new());
        second.tick(&sandbox.entries, None, &journal, &pending);
        assert_eq!((priority(old), priority(new)), (NORMAL, BELOW));
        // Uma queda agora ainda desfaz os dois.
        let saved = load_journal(&journal).unwrap();
        assert_eq!(saved.len(), 2);
        assert_eq!(restore_all(saved, || Some(sandbox.entries.clone())), []);
        assert_eq!(priority(new), NORMAL);
    }

    /// Pai e filho já existiam, e o filho já era baixo por escolha própria.
    #[test]
    fn a_child_that_was_already_low_stays_low() {
        let mut sandbox = Sandbox::new();
        let game = sandbox.spawn("jogo", "jogo-de-teste.exe");
        let parent = sandbox.spawn("outro", "pai.exe");
        let child = sandbox.spawn_at("outro", "filho.exe", BELOW);
        sandbox.entries.last_mut().unwrap().parent = parent;
        let mut session = Session::new(sandbox.game(game), HashSet::new());
        session.tick(&sandbox.entries, None, &sandbox.journal(), &[]);
        assert_eq!(priority(parent), BELOW);
        end(session, &sandbox);
        assert_eq!((priority(parent), priority(child)), (NORMAL, BELOW));
    }

    /// Nascido baixo durante o jogo, com um excluído no meio do caminho.
    #[test]
    fn descendants_born_during_the_game_are_found() {
        let mut sandbox = Sandbox::new();
        let game = sandbox.spawn("jogo", "jogo-de-teste.exe");
        let parent = sandbox.spawn("outro", "pai.exe");
        let journal = sandbox.journal();
        let mut session = Session::new(sandbox.game(game), HashSet::new());
        session.tick(&sandbox.entries, None, &journal, &[]);
        let kept = sandbox.spawn_at("outro", "discord.exe", BELOW);
        sandbox.entries.last_mut().unwrap().parent = parent;
        let grandchild = sandbox.spawn_at("outro", "neto.exe", BELOW);
        sandbox.entries.last_mut().unwrap().parent = kept;
        // Sem conseguir anotar, a cadeia fica como está até a próxima volta.
        let impossible = sandbox.dir.path().join("não existe").join(JOURNAL);
        session.tick(&sandbox.entries, None, &impossible, &[]);
        assert_eq!(priority(kept), BELOW);
        session.tick(&sandbox.entries, None, &journal, &[]);
        assert_eq!((priority(kept), priority(grandchild)), (NORMAL, BELOW));
        end(session, &sandbox);
        assert_eq!(priority(grandchild), NORMAL);
    }

    /// Desligado: a thread vive e termina sem mudar nada.
    #[test]
    fn starts_and_stops() {
        let dir = tempfile::tempdir().unwrap();
        let (events, _status) = tokio::sync::mpsc::unbounded_channel();
        let game_mode = GameMode::start(dir.path(), false, events).unwrap();
        game_mode.set_enabled(false);
        drop(game_mode);
        assert!(!dir.path().join(JOURNAL).exists());
    }

    #[test]
    fn an_unreadable_journal_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let journal = dir.path().join(JOURNAL);
        assert_eq!(load_journal(&journal).unwrap(), []);
        std::fs::write(&journal, "{").unwrap();
        assert!(load_journal(&journal).is_err());
    }

    /// Mostra o que aconteceria agora, sem mudar nada. Rode com um jogo em foco:
    /// `cargo test -p disgracord-daemon --lib dry_run -- --ignored --nocapture`
    #[test]
    #[ignore = "depende do que está aberto no computador"]
    fn dry_run() {
        let split = SplitCache::detect();
        println!("V-Cache: {split:?}");
        println!("registrados: {}", registered_games().len());
        println!("em foco: {:?}", game_in_front());
        let entries = process::list().unwrap();
        let games = registered_games();
        for entry in &entries {
            let Some(game) = Process::query(entry.pid).and_then(|p| {
                Some(Game {
                    pid: entry.pid,
                    created: p.created()?,
                    path: p.path()?,
                })
            }) else {
                continue;
            };
            if !games.contains(&lower_path(&game.path)) {
                continue;
            }
            let protected = has_anti_cheat(&game.file(), &entries);
            println!("{} ({}), protegido: {protected}", game.name(), game.pid);
            let mut session = Session::new(game, games.clone());
            let start = Instant::now();
            let plan = session.background(&entries, &[]).plan;
            let mut names: Vec<_> = plan
                .iter()
                .filter_map(|p| entries.iter().find(|e| e.pid == p.pid))
                .map(|e| e.name.as_str())
                .collect();
            let on_gpu = plan.iter().filter(|p| p.uses_gpu()).count();
            println!("com GPU: {on_gpu}");
            names.sort_unstable();
            names.dedup();
            println!(
                "cederiam {} processos em {:?}: {names:?}",
                plan.len(),
                start.elapsed()
            );
        }
        if let Some(split) = split {
            println!(
                "Windows já prefere o V-Cache: {:?}",
                split.steered_by_windows()
            );
        }
    }
}
