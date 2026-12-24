//! O executável em uma chamada, com SFU falso e sem abrir o áudio.
//!
//! Para medir com os dispositivos reais (toca som), rode com `--ignored`.
//! `DISGRACORD_CALL_SECONDS` alonga a medição e
//! `DISGRACORD_DAEMON_EXE` troca o executável (ex.: o de release).

mod harness;
#[path = "../../net/tests/support/mod.rs"]
mod support;

use std::sync::Arc;
use std::time::Duration;

use disgracord_audio::FRAME_SAMPLES;
use disgracord_audio::codec::{DEFAULT_BITRATE, MAX_PACKET_BYTES, VoiceEncoder};
use disgracord_daemon::screen::SCREEN_EXE;
use disgracord_net::EncodedAudioFrame;
use disgracord_net::sfu_client::{Secret, SfuClient};
use disgracord_net::voice_client::{self, AudioPorts, ClientOptions, VoiceCommand, VoiceStatus};
use disgracord_protocol::helper::HelperEvent;
use disgracord_protocol::ipc::{
    DaemonDiagnostics, IpcCommand, IpcEvent, LocalScreenState, ScreenShareStatus,
};
use harness::{Daemon, daemon_exe, send, until};
use support::Mock;
use tokio::sync::{mpsc, watch};
use tokio::time::{MissedTickBehavior, interval};

/// Participante que fala sem parar, baixo, e conta o que ouve.
struct Friend {
    commands: mpsc::Sender<VoiceCommand>,
    status: watch::Receiver<VoiceStatus>,
}

impl Friend {
    fn join(url: &str, name: &str) -> Self {
        let client = SfuClient::new(url, Some(Secret::new(name))).unwrap();
        let (commands, command_rx) = mpsc::channel(8);
        let (status_tx, status) = watch::channel(VoiceStatus::default());
        let (audio, outgoing) = mpsc::channel(8);
        let options = ClientOptions {
            join_voice: true,
            audio: Some(AudioPorts {
                outgoing,
                incoming: Arc::new(|_| {}),
            }),
            ..ClientOptions::default()
        };
        tokio::spawn(voice_client::run_with(
            client, options, command_rx, status_tx,
        ));
        tokio::spawn(async move {
            let mut encoder = VoiceEncoder::new(DEFAULT_BITRATE).unwrap();
            let mut tick = interval(Duration::from_millis(20));
            tick.set_missed_tick_behavior(MissedTickBehavior::Burst);
            for frame in 0u32.. {
                tick.tick().await;
                // -50 dBFS: conta como fala, mas mal se ouve em quem roda o teste.
                let pcm: [f32; FRAME_SAMPLES] = std::array::from_fn(|i| {
                    let t = (frame % 50 * 960 + i as u32) as f32 / 48_000.0;
                    0.004 * (std::f32::consts::TAU * 200.0 * t).sin()
                });
                let mut packet = [0; MAX_PACKET_BYTES];
                if let Some(payload) = encoder.encode(&pcm, &mut packet).unwrap() {
                    let frame = EncodedAudioFrame {
                        payload: payload.to_vec(),
                        timestamp: frame.wrapping_mul(FRAME_SAMPLES as u32),
                        is_dtx: false,
                    };
                    if audio.send(frame).await.is_err() {
                        return;
                    }
                }
            }
        });
        Self { commands, status }
    }
}

fn diagnostics(event: IpcEvent) -> Option<DaemonDiagnostics> {
    match event {
        IpcEvent::Diagnostics(d) => Some(d),
        _ => None,
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn call_with_two_friends() {
    call("voice", false).await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "abre o microfone e toca som na saída padrão"]
async fn call_on_the_real_devices() {
    call("voice-real", true).await;
}

async fn call(tag: &str, devices: bool) {
    let (mock, url) = Mock::start().await;
    let mut friends = [Friend::join(&url, "bia"), Friend::join(&url, "caio")];
    let home = tempfile::tempdir().unwrap();
    let mut daemon = Daemon::start(home.path(), tag, devices);
    let (mut client, _) = daemon.connect().await;

    daemon.sign_in(&mut client, &url).await;
    // Online, mas fora da voz até alguém pedir.
    assert!(!mock.state.lock().unwrap().voices.contains_key("ana"));

    send(&mut client, IpcCommand::SetMuted(true)).await;
    send(&mut client, IpcCommand::JoinVoice).await;
    let heard = until(&mut client, "ouvir os dois", |event| {
        diagnostics(event).filter(|d| {
            d.ice_connected
                && d.rx_peers == 2
                && d.per_peer.len() == 2
                && d.per_peer.iter().all(|p| p.packets_received > 50)
        })
    })
    .await;
    assert!(heard.tx_kbps < 10.0, "mudo só envia DTX: {heard:?}");
    assert!(mock.state.lock().unwrap().voices["ana"].2, "mudo na sala");
    for friend in &mut friends {
        let hears = friend.status.wait_for(|s| s.rx_peers == 2);
        tokio::time::timeout(Duration::from_secs(10), hears)
            .await
            .expect("o amigo não recebeu o daemon")
            .unwrap();
    }

    send(&mut client, IpcCommand::ToggleMuted).await;
    let unmuted = until(&mut client, "desmutar", |event| match event {
        IpcEvent::VoiceStateChanged(v) => Some(v),
        _ => None,
    })
    .await;
    assert!(unmuted.in_voice && unmuted.connected && !unmuted.muted);

    let seconds = std::env::var("DISGRACORD_CALL_SECONDS")
        .map_or(3, |s| s.parse::<u32>().expect("número de segundos"));
    let (mut ram, mut cpu) = (0f32, Vec::new());
    for _ in 0..seconds {
        let sample = until(&mut client, "diagnóstico", diagnostics).await;
        ram = ram.max(sample.private_mb);
        cpu.push(sample.cpu_ms_per_s);
        println!("{sample:?}");
    }
    let levels = until(&mut client, "níveis", |event| match event {
        IpcEvent::SpeakingLevels(levels) => Some(levels),
        _ => None,
    })
    .await;
    let mut ids: Vec<_> = levels.iter().map(|l| l.user_id.as_str()).collect();
    ids.sort_unstable();
    assert_eq!(ids, ["ana", "bia", "caio"]);
    // Sem saída de áudio ninguém é mixado. Com ela, vale o RMS da voz a -50 dBFS.
    for peer in levels.iter().filter(|l| l.user_id != "ana" && l.speaking) {
        assert!(peer.level > 0.0 && peer.level < 0.1, "{peer:?}");
    }
    println!(
        "em chamada: pico de {ram:.1} MB privados, {:.1} ms/s de CPU; níveis {levels:?}",
        cpu.iter().sum::<f32>() / cpu.len() as f32
    );

    // Quem sai deixa de ser mixado.
    friends[0].commands.send(VoiceCommand::Leave).await.unwrap();
    until(&mut client, "bia sair", |event| {
        diagnostics(event).filter(|d| d.per_peer.len() == 1 && d.per_peer[0].user_id == "caio")
    })
    .await;

    send(&mut client, IpcCommand::LeaveVoice).await;
    until(&mut client, "sair da voz", |event| match event {
        IpcEvent::VoiceStateChanged(v) if !v.in_voice && !v.connected => Some(()),
        _ => None,
    })
    .await;
    send(&mut client, IpcCommand::JoinVoice).await;
    until(&mut client, "voltar", |event| {
        diagnostics(event).filter(|d| d.ice_connected && d.rx_peers == 1)
    })
    .await;
    // Encerrar no meio da chamada também avisa a sala.
    send(&mut client, IpcCommand::ShutdownDaemon).await;
    assert!(daemon.exit().await.success());
    assert!(!mock.state.lock().unwrap().voices.contains_key("ana"));
    assert_eq!(mock.state.lock().unwrap().overlaps, 0);

    let data = std::fs::read_dir(home.path()).unwrap().next().unwrap();
    let log = std::fs::read_to_string(data.unwrap().path().join("daemon.log")).unwrap();
    let ip = disgracord_net::discover_local_ip().unwrap().to_string();
    for leak in ["a=ice", "a=candidate", "fingerprint", ip.as_str()] {
        assert!(!log.contains(leak), "vazou {leak}: {log}");
    }
}

/// Este executável, copiado como `disgracord-screen.exe`, no papel dele: o
/// daemon passa `share` ou `watch`, que o libtest trata como filtro e que só
/// este nome contém.
#[test]
fn fake_share_and_watch_helper() {
    use std::io::Write as _;
    let exe = std::env::current_exe().unwrap();
    if exe.file_name() != Some(SCREEN_EXE.as_ref()) {
        return;
    }
    // Direto na saída: `println!` seria capturado pelo libtest.
    let connected = serde_json::to_string(&HelperEvent::Connected).unwrap();
    writeln!(std::io::stdout(), "\n{connected}").unwrap();
    let lines: Vec<_> = std::io::stdin().lines().map_while(Result::ok).collect();
    assert_eq!(lines.last().unwrap(), "\"stop\"");
    let mark = exe.with_file_name(format!("stopped-{}", std::process::id()));
    std::fs::write(mark, "").unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn screens_stop_when_the_call_ends_here() {
    let (mock, url) = Mock::start().await;
    let shared = ("bia".to_owned(), "tela-1".to_owned());
    mock.state.lock().unwrap().screens.extend([shared]);
    let _bia = Friend::join(&url, "bia");
    let home = tempfile::tempdir().unwrap();
    let copy = |from: &std::path::Path, name: &str| {
        std::fs::copy(from, home.path().join(name)).unwrap();
    };
    copy(daemon_exe().as_ref(), "disgracord-daemon.exe");
    copy(&std::env::current_exe().unwrap(), SCREEN_EXE);
    let mut daemon = Daemon::start(home.path(), "screens", false);
    let (mut client, _) = daemon.connect().await;
    daemon.sign_in(&mut client, &url).await;

    let screen = |event| match event {
        IpcEvent::ScreenStateChanged(screen) => Some(screen),
        _ => None,
    };
    // Primeiro sai da voz; depois, a mesma conta entra em outro computador.
    for replaced in [false, true] {
        send(&mut client, IpcCommand::JoinVoice).await;
        until(&mut client, "voz com a bia", |event| {
            diagnostics(event).filter(|d| d.ice_connected && d.rx_peers == 1)
        })
        .await;
        let source_id = "monitor:DISPLAY1".into();
        send(&mut client, IpcCommand::StartScreenShare { source_id }).await;
        let user_id = "bia".into();
        let watch = IpcCommand::WatchScreen {
            user_id,
            adapter: None,
        };
        send(&mut client, watch).await;
        until(&mut client, "telas ao vivo", |event| {
            screen(event).filter(|s| {
                matches!(s.share, ScreenShareStatus::Live { .. })
                    && s.watching.iter().any(|w| w.live)
            })
        })
        .await;

        let _other = if replaced {
            Some(Friend::join(&url, "ana+2"))
        } else {
            send(&mut client, IpcCommand::LeaveVoice).await;
            None
        };
        until(&mut client, "telas encerradas", |event| {
            screen(event).filter(|s| *s == LocalScreenState::default())
        })
        .await;
    }
    send(&mut client, IpcCommand::ShutdownDaemon).await;
    assert!(daemon.exit().await.success());
    let stopped = std::fs::read_dir(home.path())
        .unwrap()
        .filter_map(|file| file.unwrap().file_name().into_string().ok())
        .filter(|name| name.starts_with("stopped-"))
        .count();
    assert_eq!(stopped, 4, "algum processo não recebeu o pedido de parada");
}
