//! Prioridade para o jogo em primeiro plano.
//!
//! O jogo é a janela em foco que o próprio Windows registrou como jogo, ou que
//! usa a tela cheia exclusiva do Direct3D. Enquanto ele roda, os outros programas
//! da pessoa cedem processador, placa de vídeo e memória: é o resto que desce, e
//! não o jogo que sobe. Assim o efeito é o mesmo sem mexer em um processo que o
//! anti-cheat protege.
//!
//! Em um Ryzen com V-Cache em só um CCD, um jogo sem anti-cheat é levado para lá.
//! Com anti-cheat, quem escolhe os núcleos é o Windows com o driver da AMD; se
//! eles não o fizerem, os outros programas vão para o outro CCD.
//!
//! O que muda fica anotado em disco antes de mudar: depois de uma queda, o
//! próximo início desfaz.

mod cpu;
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
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Accessibility::{HWINEVENTHOOK, SetWinEventHook, UnhookWinEvent};
use windows::Win32::UI::Shell::{QUNS_RUNNING_D3D_FULL_SCREEN, SHQueryUserNotificationState};
use windows::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, EVENT_SYSTEM_FOREGROUND, GetForegroundWindow, GetMessageW,
    GetWindowThreadProcessId, KillTimer, MSG, PM_NOREMOVE, PeekMessageW, PostThreadMessageW,
    SetTimer, WINEVENT_OUTOFCONTEXT, WINEVENT_SKIPOWNPROCESS, WM_APP, WM_QUIT, WM_TIMER,
};
use windows::core::{Owned, PWSTR, w};

use self::cpu::SplitCache;
use self::process::{Entry, Lowered, Process};
use crate::storage::write_atomic;

/// O foco mudou, ou a preferência.
const WM_CHECK: u32 = WM_APP + 1;
const TICK: Duration = Duration::from_secs(5);
/// Quantas vezes conferir de novo uma janela recém-aberta: o Windows leva alguns
/// segundos para registrar um jogo novo.
const RECHECKS: u32 = 6;
/// Tempo fora do jogo, em um Alt+Tab, até devolver tudo.
const AWAY: Duration = Duration::from_secs(10);
/// A troca de preferência do driver da AMD não é instantânea.
const STEERING_TICKS: u32 = 3;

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
/// Jogos protegidos, mesmo que o anti-cheat não apareça na lista de processos.
const PROTECTED_GAMES: [&str; 8] = [
    "tslgame",
    "league of legends",
    "valorant",
    "cod",
    "fortniteclient",
    "r5apex",
    "cs2",
    "rainbowsix",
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
        let shared = Arc::clone(&enabled);
        let (ready_tx, ready) = channel();
        let thread = thread::Builder::new()
            .name("game-mode".into())
            .spawn(move || {
                let mut message = MSG::default();
                // SAFETY: cria a fila de mensagens antes de alguém postar nela.
                let id = unsafe {
                    let _ = PeekMessageW(&mut message, None, 0, 0, PM_NOREMOVE);
                    GetCurrentThreadId()
                };
                let _ = ready_tx.send(id);
                Watcher::new(journal, shared, events).run();
            })?;
        let thread_id = ready.recv().map_err(std::io::Error::other)?;
        Ok(Self {
            enabled,
            thread_id,
            thread: Some(thread),
        })
    }

    pub fn set_enabled(&self, enabled: bool) {
        self.enabled.store(enabled, Ordering::Relaxed);
        self.post(WM_CHECK);
    }

    fn post(&self, message: u32) {
        // SAFETY: a fila existe desde `start`; sem a thread, a chamada só falha.
        let _ = unsafe { PostThreadMessageW(self.thread_id, message, WPARAM(0), LPARAM(0)) };
    }
}

impl Drop for GameMode {
    fn drop(&mut self) {
        self.post(WM_QUIT);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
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

struct Watcher {
    journal: PathBuf,
    enabled: Arc<AtomicBool>,
    events: UnboundedSender<GameStatus>,
    split: Option<SplitCache>,
    timer: usize,
    rechecks: u32,
    session: Option<Session>,
    status: GameStatus,
}

impl Watcher {
    fn new(
        journal: PathBuf,
        enabled: Arc<AtomicBool>,
        events: UnboundedSender<GameStatus>,
    ) -> Self {
        Self {
            journal,
            enabled,
            events,
            split: SplitCache::detect(),
            timer: 0,
            rechecks: 0,
            session: None,
            status: GameStatus::default(),
        }
    }

    fn run(mut self) {
        undo_journal(&self.journal, self.split.as_ref());
        // SAFETY: laço de mensagens padrão desta thread. O aviso roda fora do
        // contexto: nada é carregado em outros processos.
        unsafe {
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
                tracing::error!("sem avisos de troca de janela; prioridade para jogos desligada");
                return;
            }
            self.check(true);
            let mut message = MSG::default();
            while GetMessageW(&mut message, None, 0, 0).0 > 0 {
                match message.message {
                    WM_CHECK => self.check(true),
                    WM_TIMER => self.check(false),
                    _ => {
                        DispatchMessageW(&message);
                    }
                }
            }
            let _ = UnhookWinEvent(hook);
        }
        self.finish();
    }

    /// `changed`: o foco ou a preferência mudou; senão, é o relógio.
    fn check(&mut self, changed: bool) {
        if changed {
            self.rechecks = RECHECKS;
        }
        let game = self.enabled.load(Ordering::Relaxed).then(game_in_front);
        let front = match game {
            None => {
                self.finish();
                self.rechecks = 0;
                None
            }
            Some(front) => front,
        };
        if let Some(session) = &mut self.session {
            if front
                .as_ref()
                .is_some_and(|game| game.pid == session.game.pid)
            {
                session.left_at = None;
            } else {
                let left_at = *session.left_at.get_or_insert_with(Instant::now);
                if front.is_some() || !session.game.running() || left_at.elapsed() >= AWAY {
                    self.finish();
                }
            }
        }
        if let Some(game) = front
            && self.session.is_none()
        {
            tracing::info!("jogo em primeiro plano; o resto cede prioridade");
            self.session = Some(Session::new(game));
        }
        if let Some(session) = &mut self.session {
            if !changed || session.ticks == 0 {
                session.tick(&process::list(), self.split.as_ref(), &self.journal);
            }
            let status = session.status(self.split.is_some());
            self.report(status);
        }

        self.rechecks = self.rechecks.saturating_sub(u32::from(!changed));
        self.set_timer(self.session.is_some() || self.rechecks > 0);
    }

    fn set_timer(&mut self, on: bool) {
        // SAFETY: timer desta thread, sem janela nem rotina.
        unsafe {
            if on && self.timer == 0 {
                self.timer = SetTimer(None, 0, TICK.as_millis() as u32, None);
            } else if !on && self.timer != 0 {
                let _ = KillTimer(None, self.timer);
                self.timer = 0;
            }
        }
    }

    fn finish(&mut self) {
        if let Some(session) = self.session.take() {
            session.end(process::list, self.split.as_ref(), &self.journal);
            tracing::info!("prioridades devolvidas");
        }
        self.report(GameStatus::default());
    }

    fn report(&mut self, status: GameStatus) {
        if status != self.status {
            self.status = status.clone();
            let _ = self.events.send(status);
        }
    }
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
        self.path
            .file_stem()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default()
    }

    fn running(&self) -> bool {
        Process::query(self.pid).is_some_and(|p| p.created() == Some(self.created))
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
    let name = lower(&game.path.file_name()?.to_string_lossy());
    if starts_with_any(&name, &LAUNCHERS) || starts_with_any(&name, &KEPT) {
        return None;
    }
    (is_exclusive_fullscreen() || is_registered_game(&game.path)).then_some(game)
}

fn is_exclusive_fullscreen() -> bool {
    // SAFETY: consulta sem argumentos.
    unsafe { SHQueryUserNotificationState() }.is_ok_and(|s| s == QUNS_RUNNING_D3D_FULL_SCREEN)
}

fn lower(text: &str) -> String {
    text.to_lowercase()
}

fn is_registered_game(path: &Path) -> bool {
    let path = lower(&path.to_string_lossy());
    registered_games().any(|game| lower(&game) == path)
}

/// Os executáveis que o Windows (Modo de Jogo e Game Bar) reconheceu como jogos.
fn registered_games() -> impl Iterator<Item = String> {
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
        Some((result == ERROR_SUCCESS).then(|| String::from_utf16_lossy(&path[..length])))
    })
    .flatten()
}

fn has_anti_cheat(game: &str, entries: &[Entry]) -> bool {
    starts_with_any(&lower(game), &PROTECTED_GAMES)
        || entries
            .iter()
            .any(|e| starts_with_any(&e.name, &ANTI_CHEATS))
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
    Path::new(&lower(&path.to_string_lossy())).starts_with(lower(&folder.to_string_lossy()))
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

/// O que foi mudado enquanto um jogo está em primeiro plano.
struct Session {
    game: Game,
    protected: bool,
    left_at: Option<Instant>,
    ticks: u32,
    lowered: HashMap<u32, Lowered>,
    /// Já examinados, com quem os criou: um PID reaproveitado muda o par.
    seen: HashSet<(u32, u32, String)>,
    /// O jogo recebeu os núcleos com V-Cache daqui.
    placed: bool,
    steered: bool,
    /// O segundo plano está no outro CCD.
    moved: bool,
}

impl Session {
    fn new(game: Game) -> Self {
        Self {
            game,
            protected: true,
            left_at: None,
            ticks: 0,
            lowered: HashMap::new(),
            seen: HashSet::new(),
            placed: false,
            steered: false,
            moved: false,
        }
    }

    fn tick(&mut self, entries: &[Entry], split: Option<&SplitCache>, journal: &Path) {
        if self.ticks == 0 {
            self.protected = has_anti_cheat(&self.game.name(), entries);
            if !self.protected
                && let Some(split) = split
                && let Some(process) = Process::place(self.game.pid)
                && process.created() == Some(self.game.created)
                && process.cpu_sets().is_empty()
            {
                self.placed = process.set_cpu_sets(&split.cache);
            }
        }
        self.ticks = self.ticks.saturating_add(1);

        let new = self.background(entries);
        if let Some(split) = split {
            self.steered = split.steered_by_windows();
            // Mandar trabalho a um CCD estacionado o acordaria, e o jogo poderia
            // ir junto: só vale quando ninguém está cuidando disso.
            self.moved = !self.steered && self.ticks >= STEERING_TICKS;
        }
        for process in &new {
            self.lowered.insert(process.pid, process.clone());
        }
        let mut placing = Vec::new();
        for process in self.lowered.values_mut() {
            if process.moved != self.moved {
                process.moved = self.moved;
                placing.push(process.clone());
            }
        }
        if (!new.is_empty() || !placing.is_empty()) && !self.save(journal) {
            return;
        }
        new.iter().for_each(Lowered::lower);
        if let Some(split) = split {
            for process in placing {
                process.place(&split.other, process.moved);
            }
        }
    }

    /// Processos ainda não examinados que devem ceder a vez.
    fn background(&mut self, entries: &[Entry]) -> Vec<Lowered> {
        let own = session_of_this_process();
        let family = family(self.game.pid, entries);
        let game_dir = install_dir(&self.game.path);
        let windows = std::env::var_os("SystemRoot").map(PathBuf::from);
        let key = |e: &Entry| (e.pid, e.parent, e.name.clone());
        let current: HashSet<_> = entries.iter().map(key).collect();
        self.seen.retain(|seen| current.contains(seen));

        let mut found = Vec::new();
        for entry in entries {
            if !self.seen.insert(key(entry))
                || family.contains(&entry.pid)
                || starts_with_any(&entry.name, &KEPT)
                || starts_with_any(&entry.name, &ANTI_CHEATS)
                || starts_with_any(&entry.name, &PROTECTED_GAMES)
                || own.is_none()
                || process::session_of(entry.pid) != own
            {
                continue;
            }
            let Some(path) = Process::query(entry.pid).and_then(|p| p.path()) else {
                continue;
            };
            // O Windows cuida do que é dele (janelas, menu Iniciar, som).
            if windows.as_ref().is_none_or(|dir| is_inside(&path, dir))
                || is_inside(&path, &game_dir)
            {
                continue;
            }
            found.extend(Lowered::plan(entry.pid, self.lowered.get(&entry.parent)));
        }
        found
    }

    /// Sem a anotação em disco, nada muda.
    fn save(&self, journal: &Path) -> bool {
        let lowered: Vec<_> = self.lowered.values().collect();
        let saved = serde_json::to_vec(&lowered)
            .map_err(std::io::Error::other)
            .and_then(|json| write_atomic(journal, &json));
        if let Err(error) = &saved {
            tracing::warn!(%error, "sem anotar as prioridades, nada muda");
        }
        saved.is_ok()
    }

    fn end(mut self, list: impl Fn() -> Vec<Entry>, split: Option<&SplitCache>, journal: &Path) {
        let other = split.map(|split| split.other.as_slice());
        if self.placed
            && let Some(split) = split
            && let Some(process) = Process::place(self.game.pid)
            && process.created() == Some(self.game.created)
            && process.cpu_sets() == split.cache
        {
            process.set_cpu_sets(&[]);
        }
        // Quem nasceu depois da última volta herdou a prioridade baixa do pai. A
        // segunda passada pega os que nasceram durante a primeira.
        for _ in 0..2 {
            for process in self.background(&list()) {
                self.lowered.insert(process.pid, process);
            }
            for process in self.lowered.values() {
                process.restore(other);
            }
        }
        let _ = std::fs::remove_file(journal);
    }

    fn status(&self, split: bool) -> GameStatus {
        let cores = if !split {
            GameCores::All
        } else if self.placed {
            GameCores::VCache
        } else if self.steered {
            GameCores::VCacheByWindows
        } else {
            GameCores::Undecided
        };
        GameStatus {
            game: Some(self.game.name()),
            cores,
        }
    }
}

fn session_of_this_process() -> Option<u32> {
    process::session_of(std::process::id())
}

/// Desfaz o que um daemon encerrado à força deixou para trás.
fn undo_journal(journal: &Path, split: Option<&SplitCache>) {
    let Ok(json) = std::fs::read(journal) else {
        return;
    };
    match serde_json::from_slice::<Vec<Lowered>>(&json) {
        Ok(lowered) => {
            let other = split.map(|split| split.other.as_slice());
            for process in &lowered {
                process.restore(other);
            }
            tracing::info!(count = lowered.len(), "prioridades de antes devolvidas");
        }
        Err(error) => tracing::warn!(%error, "anotação de prioridades ilegível"),
    }
    let _ = std::fs::remove_file(journal);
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
        assert!(has_anti_cheat("TslGame", &[]));
        assert!(has_anti_cheat("League of Legends", &[]));
        assert!(!has_anti_cheat("GTAIV", &[entry(1, 0, "explorer.exe")]));
        assert!(has_anti_cheat("outro", &[entry(1, 0, "beservice.exe")]));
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
            use std::os::windows::process::CommandExt as _;
            let folder = self.dir.path().join(folder);
            std::fs::create_dir_all(&folder).unwrap();
            let exe = folder.join(name);
            let system = std::env::var_os("SystemRoot").unwrap();
            std::fs::copy(Path::new(&system).join(r"System32\cmd.exe"), &exe).unwrap();
            let child = Command::new(exe)
                .args(["/d", "/q", "/k"])
                .creation_flags(0x0800_0000 | NORMAL) // sem janela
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

    const NORMAL: u32 = 0x20;
    const BELOW: u32 = 0x4000;

    fn split() -> SplitCache {
        SplitCache {
            cache: vec![256],
            other: vec![257],
        }
    }

    #[test]
    fn only_the_background_gives_way_and_everything_comes_back() {
        let mut sandbox = Sandbox::new();
        let game = sandbox.spawn("jogo", "jogo-de-teste.exe");
        let helper = sandbox.spawn("jogo", "ajudante.exe");
        let voice = sandbox.spawn("outro", "discord.exe");
        let browser = sandbox.spawn("outro", "navegador.exe");
        let (journal, split) = (sandbox.journal(), split());

        let mut session = Session::new(sandbox.game(game));
        session.tick(&sandbox.entries, Some(&split), &journal);
        assert_eq!(priority(browser), BELOW);
        for kept in [game, helper, voice] {
            assert_eq!(priority(kept), NORMAL);
        }
        assert!(journal.exists());
        // Sem anti-cheat, o jogo vai para os núcleos com V-Cache.
        assert_eq!(Process::query(game).unwrap().cpu_sets(), split.cache);

        let late = sandbox.spawn("outro", "atrasado.exe");
        session.tick(&sandbox.entries, Some(&split), &journal);
        assert_eq!(priority(late), BELOW);

        let entries = sandbox.entries.clone();
        session.end(|| entries.clone(), Some(&split), &journal);
        for pid in [game, browser, late] {
            assert_eq!(priority(pid), NORMAL);
            assert!(Process::query(pid).unwrap().cpu_sets().is_empty());
        }
        assert!(!journal.exists());
    }

    #[test]
    fn a_protected_game_is_never_adjusted() {
        let mut sandbox = Sandbox::new();
        let game = sandbox.spawn("jogo", "TslGame.exe");
        let journal = sandbox.journal();
        let mut session = Session::new(sandbox.game(game));
        session.tick(&sandbox.entries, Some(&split()), &journal);
        assert!(session.protected && !session.placed);
        assert!(Process::query(game).unwrap().cpu_sets().is_empty());
        session.end(Vec::new, Some(&split()), &journal);
    }

    #[test]
    fn a_crash_is_undone_on_the_next_start() {
        let mut sandbox = Sandbox::new();
        let game = sandbox.spawn("jogo", "jogo-de-teste.exe");
        let browser = sandbox.spawn("outro", "navegador.exe");
        let journal = sandbox.journal();
        let mut session = Session::new(sandbox.game(game));
        session.tick(&sandbox.entries, None, &journal);
        assert_eq!(priority(browser), BELOW);
        drop(session); // caiu: ninguém chamou `end`

        undo_journal(&journal, None);
        assert_eq!(priority(browser), NORMAL);
        assert!(!journal.exists());
    }

    /// Mostra o que aconteceria agora, sem mudar nada. Rode com um jogo em foco:
    /// `cargo test -p disgracord-daemon --lib dry_run -- --ignored --nocapture`
    #[test]
    #[ignore = "depende do que está aberto no computador"]
    fn dry_run() {
        let split = SplitCache::detect();
        println!("V-Cache: {split:?}");
        println!("registrados: {}", registered_games().count());
        println!("em foco: {:?}", game_in_front());
        let entries = process::list();
        let games: Vec<_> = registered_games().map(|g| lower(&g)).collect();
        // O maior é o jogo; os outros com o mesmo nome são inicializadores.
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
            if !games.contains(&lower(&game.path.to_string_lossy())) {
                continue;
            }
            println!(
                "{} ({}), protegido: {}",
                game.name(),
                game.pid,
                has_anti_cheat(&game.name(), &entries)
            );
            let mut session = Session::new(game);
            let start = Instant::now();
            let plan = session.background(&entries);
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
                "Windows já prefere o V-Cache: {}",
                split.steered_by_windows()
            );
        }
    }
}
