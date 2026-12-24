//! Subcomandos `share` e `watch`: ligam o motor à rede, sob o comando do daemon.
//!
//! O formato das linhas está em [`disgracord_protocol::helper`]. Nada aqui
//! registra a configuração recebida nem nomes de janelas.

use std::io::{BufRead, Write};
use std::pin::{Pin, pin};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use disgracord_net::screen::{
    self as net, BitrateConfig, BitrateController, PublisherEvent, ScreenPublisher, ScreenStats,
    ScreenViewer, ViewerEvent,
};
use disgracord_net::sfu_client::{Secret, SfuClient};
use disgracord_protocol::helper::{EndReason, HelperCommand, HelperEvent, ShareSetup, WatchSetup};
use disgracord_screen::{ScreenShare, ShareConfig, ShareEnd, Viewer, ViewerConfig, ViewerNotice};
use serde::Serialize;
use serde::de::DeserializeOwned;
use tokio::sync::mpsc;
use tokio::task::{JoinHandle, spawn_blocking};
use tokio::time::{MissedTickBehavior, interval, timeout};
use windows::Win32::Media::{timeBeginPeriod, timeEndPeriod};

const STATS_INTERVAL: Duration = Duration::from_secs(1);
/// Um driver travado não pode impedir o processo de sair.
const ENGINE_STOP_TIMEOUT: Duration = Duration::from_secs(2);

/// Vídeo contínuo que desfaz o aviso de conexão fraca.
const RECOVERED_AFTER: Duration = Duration::from_secs(5);
/// Um silêncio maior que isto interrompe a sequência.
const MAX_FRAME_GAP: Duration = Duration::from_millis(500);

/// Espera entre os pedidos de quadro-chave da prévia, que dobra a cada um.
const PREVIEW_KEYFRAME_WAIT: (Duration, Duration) =
    (Duration::from_secs(1), Duration::from_secs(30));
/// Sem pedidos por este tempo, a espera volta ao começo.
const PREVIEW_STEADY: Duration = Duration::from_secs(60);

type Commands = mpsc::UnboundedReceiver<HelperCommand>;

pub fn share() -> Result<()> {
    run(share_until_stopped)
}

pub fn watch() -> Result<()> {
    run(watch_until_stopped)
}

/// Lê a configuração, roda a sessão e informa o motivo do fim.
fn run<S: DeserializeOwned>(session: impl AsyncFnOnce(S, Commands) -> EndReason) -> Result<()> {
    disgracord_screen::disable_power_throttling();
    let mut line = String::new();
    std::io::stdin().lock().read_line(&mut line)?;
    // Sem o erro original, que citaria trechos da configuração.
    let setup = serde_json::from_str(&line)
        .ok()
        .context("configuração inválida na entrada padrão")?;
    drop(line);

    let _resolution = TimerResolution::enter();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let reason = runtime.block_on(session(setup, read_commands()));
    emit(&HelperEvent::Ended { reason });
    // Uma chamada presa ao driver não segura a saída.
    runtime.shutdown_background();
    Ok(())
}

/// Comandos do daemon; o canal fecha com a entrada. Em uma thread própria: uma
/// leitura pendente não impede o processo de terminar.
fn read_commands() -> Commands {
    let (sender, commands) = mpsc::unbounded_channel();
    std::thread::spawn(move || {
        for line in std::io::stdin().lock().lines().map_while(Result::ok) {
            if let Ok(command) = serde_json::from_str(&line)
                && sender.send(command).is_err()
            {
                break;
            }
        }
    });
    commands
}

fn emit(event: &impl Serialize) {
    let mut line = serde_json::to_vec(event).expect("só textos e números");
    line.push(b'\n');
    let mut stdout = std::io::stdout().lock();
    // Sem o daemon do outro lado, a entrada também fecha e encerra a sessão.
    let _ = stdout.write_all(&line).and_then(|()| stdout.flush());
}

/// Timers de 1 ms, de que o ritmo de envio dos pacotes depende.
struct TimerResolution;

impl TimerResolution {
    fn enter() -> Self {
        // SAFETY: sem ponteiros; desfeito no `Drop`.
        unsafe { timeBeginPeriod(1) };
        Self
    }
}

impl Drop for TimerResolution {
    fn drop(&mut self) {
        // SAFETY: pareado com `enter`.
        unsafe { timeEndPeriod(1) };
    }
}

async fn stopped(commands: &mut Commands) {
    while !matches!(commands.recv().await, Some(HelperCommand::Stop) | None) {}
}

/// Espera `stopping` sem perder comandos: `Ok` diz se foi pedida a troca para uma
/// janela, e `Err`, que é para parar.
async fn wait_unless_stopped(
    mut stopping: Pin<&mut impl Future<Output = ()>>,
    commands: &mut Commands,
) -> Result<bool, EndReason> {
    let mut to_window = false;
    loop {
        tokio::select! {
            () = &mut stopping => return Ok(to_window),
            command = commands.recv() => match command {
                Some(HelperCommand::Stop) | None => return Err(EndReason::Stopped),
                Some(HelperCommand::OpenWindow) => to_window = true,
                // Outra troca de sessão: a conexão seguinte já é com a mais nova.
                Some(_) => {}
            },
        }
    }
}

fn failed(message: impl Into<String>) -> EndReason {
    EndReason::Failed {
        message: message.into(),
    }
}

/// A rede desistiu, com este último erro.
fn gave_up(last: &str) -> EndReason {
    if last.contains("not_sharing") {
        EndReason::NotSharing
    } else {
        failed(describe(last))
    }
}

/// Erro da rede em palavras para a pessoa.
fn describe(error: &str) -> &str {
    if error.contains("servidor de vídeo") {
        error // UDP bloqueado ou H.264 recusado: já vem explicado
    } else if error.contains("not_in_voice") {
        "o servidor não encontrou você na chamada; saia da voz e entre de novo"
    } else if error.contains("servidor recusou") {
        "o servidor recusou a conexão de vídeo"
    } else if error.contains("transporte HTTP") {
        "não foi possível falar com o servidor"
    } else {
        "a conexão de vídeo não foi estabelecida; a rede ou um firewall pode estar bloqueando"
    }
}

fn emit_stats(stats: ScreenStats) {
    if stats.connected {
        tracing::debug!(?stats, "estatísticas da rede");
        emit(&HelperEvent::Stats {
            fps: stats.fps.round() as u32,
            kbps: stats.kbps,
        });
    }
}

type Opened = Result<(Viewer, std::sync::mpsc::Receiver<ViewerNotice>)>;

/// Abre dentro da interface, se `config` pedir; não dando, em uma janela.
fn open_viewer(config: ViewerConfig) -> Opened {
    if config.embed.is_some() {
        match Viewer::open(config.clone()) {
            Ok(opened) => return Ok(opened),
            Err(error) => not_embedded(&format!("{error:#}")),
        }
    }
    Viewer::open(ViewerConfig {
        embed: None,
        ..config
    })
}

fn not_embedded(reason: &str) {
    tracing::warn!(reason, "sem imagem dentro da interface; abrindo uma janela");
}

/// Avisos da janela para o laço da sessão.
fn window_notices(
    window: std::sync::mpsc::Receiver<ViewerNotice>,
) -> mpsc::UnboundedReceiver<ViewerNotice> {
    let (sender, notices) = mpsc::unbounded_channel();
    std::thread::spawn(move || {
        for notice in window {
            if sender.send(notice).is_err() {
                break;
            }
        }
    });
    notices
}

/// Um quadro-chave pedido pela prévia custa nitidez a quem assiste de verdade, e
/// uma janela que não consegue decodificar pediria outro a cada meio segundo.
#[derive(Default)]
struct KeyframePace {
    last: Option<Instant>,
    wait: Duration,
}

impl KeyframePace {
    fn allow(&mut self, now: Instant) -> bool {
        let since = self.last.map(|last| now.duration_since(last));
        if since.is_some_and(|since| since < self.wait) {
            return false;
        }
        let (first, longest) = PREVIEW_KEYFRAME_WAIT;
        self.wait = match since {
            Some(since) if since < PREVIEW_STEADY => (2 * self.wait).min(longest),
            _ => first,
        };
        self.last = Some(now);
        true
    }
}

/// A própria tela como os outros a veem: a prévia recebe os mesmos quadros que
/// vão para a rede.
#[derive(Default)]
struct Preview {
    /// Dividido com quem encaminha os quadros; vazio, nada é copiado.
    viewer: Arc<Mutex<Option<Viewer>>>,
    opening: Option<JoinHandle<Opened>>,
    notices: Option<mpsc::UnboundedReceiver<ViewerNotice>>,
    keyframes: KeyframePace,
    /// Dentro da interface, ou abrindo nela.
    embedded: bool,
}

impl Preview {
    fn open(&mut self, embed: Option<i64>) {
        if self.opening.is_some() || self.notices.is_some() {
            return;
        }
        let config = ViewerConfig {
            title: "Sua tela (prévia)".into(),
            // Compartilhando a tela inteira, ela apareceria dentro de si mesma.
            hide_from_capture: true,
            embed,
            ..Default::default()
        };
        self.embedded = embed.is_some();
        self.opening = Some(spawn_blocking(move || open_viewer(config)));
    }

    /// Da interface para uma janela.
    fn open_window(&mut self) {
        if self.embedded {
            drop(self.dismiss());
            self.open(None);
        }
    }

    /// Não espera a janela, que pode estar presa no driver.
    fn close(&mut self, problem: Option<String>) -> JoinHandle<()> {
        emit(&HelperEvent::Preview {
            open: false,
            surface: None,
            problem,
        });
        self.dismiss()
    }

    fn dismiss(&mut self) -> JoinHandle<()> {
        self.notices = None;
        let opening = self.opening.take();
        let viewer = self.viewer.lock().expect("lock").take();
        spawn_blocking(move || drop((opening, viewer)))
    }

    /// Cuida da janela e só volta quando ela precisa de um quadro-chave.
    /// Cancel-safe.
    async fn keyframe_needed(&mut self) {
        loop {
            if let Some(opening) = &mut self.opening {
                let opened = opening.await;
                self.opening = None;
                match opened {
                    Ok(Ok((viewer, window))) => {
                        let surface = viewer.surface().map(str::to_owned);
                        self.embedded = surface.is_some();
                        *self.viewer.lock().expect("lock") = Some(viewer);
                        self.notices = Some(window_notices(window));
                        emit(&HelperEvent::Preview {
                            open: true,
                            surface,
                            problem: None,
                        });
                        self.keyframes = KeyframePace::default();
                        self.keyframes.allow(Instant::now());
                        return;
                    }
                    Ok(Err(error)) => drop(self.close(Some(format!("{error:#}")))),
                    Err(_) => drop(self.close(Some("falha interna ao abrir a janela".into()))),
                }
            } else if let Some(notices) = &mut self.notices {
                match notices.recv().await {
                    Some(ViewerNotice::KeyframeNeeded) => {
                        if self.keyframes.allow(Instant::now()) {
                            return;
                        }
                    }
                    Some(ViewerNotice::Failed(message)) if self.embedded => {
                        not_embedded(&message);
                        self.open_window();
                    }
                    Some(ViewerNotice::Failed(message)) => drop(self.close(Some(message))),
                    Some(ViewerNotice::Closed) | None => drop(self.close(None)),
                }
            } else {
                std::future::pending::<()>().await;
            }
        }
    }
}

async fn share_until_stopped(setup: ShareSetup, mut commands: Commands) -> EndReason {
    let Ok(source) = setup.source_id.parse() else {
        return failed("a fonte escolhida não existe mais");
    };
    let client = match SfuClient::new(&setup.server_url, Some(Secret::new(setup.token))) {
        Ok(client) => client,
        Err(error) => return failed(error.to_string()),
    };
    let bitrate = BitrateConfig::default();
    let mut config = ShareConfig::new(source);
    // A rede começa abaixo do alvo e confirma este valor ao conectar.
    config.bitrate = BitrateController::new(bitrate).current();
    // Antes da rede: sem captura e encoder não há o que anunciar à sala.
    let starting = spawn_blocking(move || ScreenShare::start(config));
    let (share, frames) = tokio::select! {
        started = starting => match started {
            Ok(Ok(started)) => started,
            Ok(Err(error)) => return failed(format!("{error:#}")),
            Err(_) => return failed("falha interna na captura"),
        },
        () = stopped(&mut commands) => return EndReason::Stopped,
    };

    let mut publisher = ScreenPublisher::start(client, bitrate);
    let sender = publisher.frame_sender();
    let mut preview = Preview::default();
    let mirror = preview.viewer.clone();
    let mut forwarding = spawn_blocking(move || {
        // Um quadro recusado faz a própria rede pedir um quadro-chave.
        for frame in frames {
            let keyframe = frame.keyframe;
            let viewer = mirror.lock().expect("lock");
            let copy = viewer.as_ref().map(|viewer| (viewer, frame.data.clone()));
            sender.send(net::VideoFrame {
                data: frame.data,
                captured_at: frame.captured_at,
                keyframe,
            });
            if let Some((viewer, data)) = copy {
                // Depois de descartar um quadro, a captura só entrega a partir do
                // próximo quadro-chave: a falta, se houve, foi logo antes de um.
                viewer.push(data, keyframe, !keyframe);
            }
        }
    });

    let mut stats = interval(STATS_INTERVAL);
    stats.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut last_error = String::new();
    let mut connected = false;
    // `None`: o motor terminou, e o motivo está nele.
    let reason = loop {
        tokio::select! {
            command = commands.recv() => match command {
                Some(HelperCommand::OpenPreview { adapter }) => preview.open(adapter),
                Some(HelperCommand::OpenWindow) => preview.open_window(),
                Some(HelperCommand::ClosePreview) => drop(preview.close(None)),
                Some(HelperCommand::Refresh) => {}
                Some(HelperCommand::Stop) | None => break Some(EndReason::Stopped),
            },
            () = preview.keyframe_needed() => share.request_keyframe(),
            _ = &mut forwarding => break None,
            event = publisher.next_event() => match event {
                Some(PublisherEvent::Connected) => {
                    connected = true;
                    emit(&HelperEvent::Connected);
                }
                Some(PublisherEvent::KeyframeRequested) => share.request_keyframe(),
                Some(PublisherEvent::TargetBitrate(bitrate)) => share.set_bitrate(bitrate),
                Some(PublisherEvent::Disconnected(error)) => {
                    // Quem nunca conectou precisa saber por quê; uma queda no
                    // meio costuma se resolver sozinha.
                    let reason = (!connected).then(|| describe(&error).to_owned());
                    emit(&HelperEvent::Reconnecting { reason });
                    last_error = error;
                }
                None => break Some(gave_up(&last_error)),
            },
            _ = stats.tick() => emit_stats(publisher.stats()),
        }
    };
    let engine = spawn_blocking(move || share.stop());
    let window = preview.close(None);
    let (end, _, ()) = tokio::join!(
        timeout(ENGINE_STOP_TIMEOUT, engine),
        timeout(ENGINE_STOP_TIMEOUT, window),
        publisher.stop()
    );
    reason.unwrap_or_else(|| match end {
        Ok(Ok(ShareEnd::SourceClosed)) => EndReason::SourceClosed,
        Ok(Ok(ShareEnd::Failed(message))) => failed(message),
        _ => EndReason::Stopped,
    })
}

/// O aviso de que a conexão não comporta o vídeo. A rede só conta quando começa.
#[derive(Default)]
struct Struggle {
    active: bool,
    /// Início e último quadro da sequência sem perdas em andamento.
    steady: Option<(Instant, Instant)>,
}

impl Struggle {
    fn begin(&mut self) {
        self.steady = None;
        if !std::mem::replace(&mut self.active, true) {
            emit(&HelperEvent::Overloaded { active: true });
        }
    }

    fn frame(&mut self, now: Instant, contiguous: bool) {
        let since = self
            .steady
            .filter(|(_, last)| contiguous && now.duration_since(*last) <= MAX_FRAME_GAP)
            .map_or(now, |(since, _)| since);
        self.steady = Some((since, now));
    }

    /// Chamado periodicamente. `showing`: a janela está recebendo imagens novas.
    fn check(&mut self, now: Instant, showing: bool) {
        let recovered = self.steady.is_some_and(|(since, last)| {
            now.duration_since(last) <= MAX_FRAME_GAP && last - since >= RECOVERED_AFTER
        });
        if self.active && showing && recovered {
            self.active = false;
            emit(&HelperEvent::Overloaded { active: false });
        }
    }
}

async fn watch_until_stopped(setup: WatchSetup, mut commands: Commands) -> EndReason {
    let WatchSetup {
        server_url,
        token,
        user_id,
        display_name,
        adapter,
    } = setup;
    let client = match SfuClient::new(&server_url, Some(Secret::new(token))) {
        Ok(client) => client,
        Err(error) => return failed(error.to_string()),
    };
    let mut config = ViewerConfig {
        title: format!("Tela de {display_name}"),
        embed: adapter,
        ..Default::default()
    };
    let (mut viewer, mut notices) = match show(&config).await {
        Ok(shown) => shown,
        Err(reason) => return reason,
    };

    let mut network = ScreenViewer::start(client.clone(), user_id.clone());
    let mut stats = interval(STATS_INTERVAL);
    stats.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut last_error = String::new();
    let mut struggle = Struggle::default();
    let reason = loop {
        let mut to_window = false;
        tokio::select! {
            command = commands.recv() => match command {
                Some(HelperCommand::Refresh) => {
                    // Também apaga o aviso no daemon.
                    struggle = Struggle::default();
                    emit(&HelperEvent::Reconnecting { reason: None });
                    // Primeiro a antiga: a nova poderia ser trocada por ela no servidor.
                    let mut stopping = pin!(network.stop());
                    match wait_unless_stopped(stopping.as_mut(), &mut commands).await {
                        Ok(asked) => to_window = asked && viewer.surface().is_some(),
                        Err(reason) => {
                            // Um segundo aviso não caberia no prazo do daemon.
                            close(viewer, stopping).await;
                            return reason;
                        }
                    }
                    network = ScreenViewer::start(client.clone(), user_id.clone());
                }
                Some(HelperCommand::OpenWindow) => to_window = viewer.surface().is_some(),
                Some(HelperCommand::OpenPreview { .. } | HelperCommand::ClosePreview) => {}
                Some(HelperCommand::Stop) | None => break EndReason::Stopped,
            },
            notice = notices.recv() => match notice {
                Some(ViewerNotice::KeyframeNeeded) => network.request_keyframe(),
                Some(ViewerNotice::Failed(message)) if viewer.surface().is_some() => {
                    not_embedded(&message);
                    to_window = true;
                }
                Some(ViewerNotice::Failed(message)) => break failed(message),
                Some(ViewerNotice::Closed) | None => break EndReason::WindowClosed,
            },
            event = network.next_event() => match event {
                Some(ViewerEvent::Connected) => emit(&HelperEvent::Connected),
                Some(ViewerEvent::Struggling) => struggle.begin(),
                Some(ViewerEvent::Frame(frame)) => {
                    struggle.frame(Instant::now(), frame.contiguous);
                    viewer.push(frame.data, frame.keyframe, frame.contiguous);
                }
                Some(ViewerEvent::Disconnected(error)) => {
                    last_error = error;
                    struggle = Struggle::default();
                    emit(&HelperEvent::Reconnecting { reason: None });
                }
                None => break gave_up(&last_error),
            },
            _ = stats.tick() => {
                emit_stats(network.stats());
                if struggle.active {
                    struggle.check(Instant::now(), viewer.stats().fps > 0.0);
                }
            }
        }
        if to_window {
            // A conexão continua: a janela só precisa de um quadro-chave, que ela pede.
            config.embed = None;
            let shown = match show(&config).await {
                Ok(shown) => shown,
                Err(reason) => break reason,
            };
            let embedded = std::mem::replace(&mut viewer, shown.0);
            notices = shown.1;
            spawn_blocking(move || drop(embedded));
        }
    };
    close(viewer, network.stop()).await;
    reason
}

type Shown = (Viewer, mpsc::UnboundedReceiver<ViewerNotice>);

/// Abre a exibição e informa ao daemon onde ela está.
async fn show(config: &ViewerConfig) -> Result<Shown, EndReason> {
    let config = config.clone();
    match spawn_blocking(move || open_viewer(config)).await {
        Ok(Ok((viewer, window))) => {
            let surface = viewer.surface().map(str::to_owned);
            emit(&HelperEvent::View { surface });
            Ok((viewer, window_notices(window)))
        }
        Ok(Err(error)) => Err(failed(format!("{error:#}"))),
        Err(_) => Err(failed("falha interna ao abrir a janela")),
    }
}

/// A janela some na hora; o aviso ao servidor pode demorar.
async fn close(viewer: Viewer, network: impl Future<Output = ()>) {
    let closing = timeout(ENGINE_STOP_TIMEOUT, spawn_blocking(move || drop(viewer)));
    let _ = tokio::join!(closing, network);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_broken_preview_asks_for_fewer_and_fewer_keyframes() {
        let start = Instant::now();
        let mut pace = KeyframePace::default();
        // A janela insiste a cada meio segundo durante dois minutos.
        let mut asked: Vec<u64> = (0..240)
            .map(|n| n * 500)
            .filter(|&ms| pace.allow(start + Duration::from_millis(ms)))
            .map(|ms| ms / 1000)
            .collect();
        assert_eq!(asked, [0, 1, 3, 7, 15, 31, 61, 91]);
        // Depois de um tempo bom, volta a responder logo.
        asked = (200..203)
            .filter(|&s| pace.allow(start + Duration::from_secs(s)))
            .collect();
        assert_eq!(asked, [200, 201]);
    }

    #[tokio::test]
    async fn a_window_asked_for_while_the_session_changes_is_not_lost() {
        let (sender, mut commands) = mpsc::unbounded_channel();
        for (sent, expected) in [
            (vec![], Ok(false)),
            (
                vec![HelperCommand::OpenWindow, HelperCommand::Refresh],
                Ok(true),
            ),
            (
                vec![HelperCommand::OpenWindow, HelperCommand::Stop],
                Err(EndReason::Stopped),
            ),
        ] {
            for command in sent {
                sender.send(command).unwrap();
            }
            let stopping = pin!(tokio::time::sleep(Duration::from_millis(30)));
            assert_eq!(wait_unless_stopped(stopping, &mut commands).await, expected);
        }
    }

    #[test]
    fn a_weak_connection_warning_clears_only_after_steady_video() {
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        let mut struggle = Struggle::default();
        struggle.begin();
        // Uma perda aos 4 s recomeça a contagem.
        for ms in (0..9_000).step_by(100) {
            struggle.frame(at(ms), ms != 4_000);
            struggle.check(at(ms), true);
            assert!(struggle.active, "{ms}");
        }
        struggle.frame(at(9_000), true);
        struggle.check(at(9_000), false);
        assert!(struggle.active, "sem imagem na janela");
        struggle.check(at(9_000), true);
        assert!(!struggle.active);
    }
}
