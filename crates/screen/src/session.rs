//! Subcomandos `share` e `watch`: ligam o motor à rede, sob o comando do daemon.
//!
//! O formato das linhas está em [`disgracord_protocol::helper`]. Nada aqui
//! registra a configuração recebida nem nomes de janelas.

use std::io::{BufRead, Write};
use std::pin::pin;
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
use tokio::task::spawn_blocking;
use tokio::time::{MissedTickBehavior, interval, timeout};
use windows::Win32::Media::{timeBeginPeriod, timeEndPeriod};

const STATS_INTERVAL: Duration = Duration::from_secs(1);
/// Um driver travado não pode impedir o processo de sair.
const ENGINE_STOP_TIMEOUT: Duration = Duration::from_secs(2);

/// Vídeo contínuo que desfaz o aviso de conexão fraca.
const RECOVERED_AFTER: Duration = Duration::from_secs(5);
/// Um silêncio maior que isto interrompe a sequência.
const MAX_FRAME_GAP: Duration = Duration::from_millis(500);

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
    while let Some(HelperCommand::Refresh) = commands.recv().await {}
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
    let mut forwarding = spawn_blocking(move || {
        // Um quadro recusado faz a própria rede pedir um quadro-chave.
        for frame in frames {
            sender.send(net::VideoFrame {
                data: frame.data,
                captured_at: frame.captured_at,
                keyframe: frame.keyframe,
            });
        }
    });

    let mut stats = interval(STATS_INTERVAL);
    stats.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut last_error = String::new();
    let mut connected = false;
    // `None`: o motor terminou, e o motivo está nele.
    let reason = loop {
        tokio::select! {
            () = stopped(&mut commands) => break Some(EndReason::Stopped),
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
    let (end, ()) = tokio::join!(timeout(ENGINE_STOP_TIMEOUT, engine), publisher.stop());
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
    } = setup;
    let client = match SfuClient::new(&server_url, Some(Secret::new(token))) {
        Ok(client) => client,
        Err(error) => return failed(error.to_string()),
    };
    let config = ViewerConfig {
        name: display_name,
        adapter: None,
    };
    let (viewer, window) = match spawn_blocking(move || Viewer::open(config)).await {
        Ok(Ok(opened)) => opened,
        Ok(Err(error)) => return failed(format!("{error:#}")),
        Err(_) => return failed("falha interna ao abrir a janela"),
    };
    let (notice_tx, mut notices) = mpsc::unbounded_channel();
    std::thread::spawn(move || {
        for notice in window {
            if notice_tx.send(notice).is_err() {
                break;
            }
        }
    });

    let mut network = ScreenViewer::start(client.clone(), user_id.clone());
    let mut stats = interval(STATS_INTERVAL);
    stats.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut last_error = String::new();
    let mut struggle = Struggle::default();
    let reason = loop {
        tokio::select! {
            command = commands.recv() => match command {
                Some(HelperCommand::Refresh) => {
                    // Também apaga o aviso no daemon.
                    struggle = Struggle::default();
                    emit(&HelperEvent::Reconnecting { reason: None });
                    // Primeiro a antiga: a nova poderia ser trocada por ela no servidor.
                    let mut stopping = pin!(network.stop());
                    let stop = tokio::select! {
                        () = &mut stopping => false,
                        () = stopped(&mut commands) => true,
                    };
                    if stop {
                        // Um segundo aviso não caberia no prazo do daemon.
                        close(viewer, stopping).await;
                        return EndReason::Stopped;
                    }
                    network = ScreenViewer::start(client.clone(), user_id.clone());
                }
                Some(HelperCommand::Stop) | None => break EndReason::Stopped,
            },
            notice = notices.recv() => match notice {
                Some(ViewerNotice::KeyframeNeeded) => network.request_keyframe(),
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
    };
    close(viewer, network.stop()).await;
    reason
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
