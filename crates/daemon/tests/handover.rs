//! Troca de versão com processos reais: confirmação e rollback automático.

use std::ffi::OsString;
use std::path::Path;
use std::time::Duration;

use disgracord_daemon::ipc::{IpcError, connect_ipc_pipe, pipe_name};
use disgracord_daemon::updater::{CurrentVersion, VersionStore, hand_over};
use disgracord_protocol::ipc::{IpcCommand, UpdatePhase};
use semver::Version;
use tokio::time::{Instant, sleep};

/// Conecta ao daemon em execução, lê a fase da atualização e o encerra.
async fn phase_then_stop(pipe: &str) -> UpdatePhase {
    let deadline = Instant::now() + Duration::from_secs(15);
    let (mut client, welcome) = loop {
        match connect_ipc_pipe(pipe).await {
            Ok(connected) => break connected,
            Err(error) if Instant::now() > deadline => panic!("sem daemon: {error}"),
            Err(_) => sleep(Duration::from_millis(50)).await,
        }
    };
    client
        .writer
        .send(&IpcCommand::ShutdownDaemon)
        .await
        .unwrap();
    while client.reader.next().await.is_ok() {}
    while !matches!(connect_ipc_pipe(pipe).await, Err(IpcError::NotRunning)) {
        assert!(Instant::now() < deadline, "o daemon não encerrou");
        sleep(Duration::from_millis(50)).await;
    }
    welcome.snapshot.update.phase
}

/// Um teste só: `LOCALAPPDATA` vale para o processo inteiro.
#[test]
fn healthy_version_is_confirmed_and_a_wrong_one_is_rolled_back() {
    let home = tempfile::tempdir().unwrap();
    // SAFETY: nenhuma outra thread deste processo lê o ambiente ainda.
    unsafe { std::env::set_var("LOCALAPPDATA", home.path()) };
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(scenario(home.path()));
}

async fn scenario(home: &Path) {
    let exe = Path::new(env!("CARGO_BIN_EXE_disgracord-daemon"));
    let profile = format!("it-swap-{}", std::process::id());
    let pipe = pipe_name(Some(&profile)).unwrap();
    let root = home.join(format!("Disgracord-{profile}"));
    let args: Vec<OsString> = vec!["--no-tray".into(), "--profile".into(), profile.into()];
    let store = VersionStore::new(&root);
    let real: Version = env!("CARGO_PKG_VERSION").parse().unwrap();
    let (older, newer) = (Version::new(0, 0, 1), Version::new(99, 0, 0));
    for version in [&real, &newer] {
        let target = store.daemon_exe(version);
        std::fs::create_dir_all(target.parent().unwrap()).unwrap();
        std::fs::copy(exe, target).unwrap();
    }

    // O executável responde com a versão esperada: confirmado.
    let healthy = hand_over(&store, &real, &older, &pipe, exe, &args).await;
    assert!(healthy.unwrap());
    let expected = CurrentVersion {
        active: real.clone(),
        previous: older,
        pending_verify: false,
    };
    assert_eq!(store.current(), Some(expected));
    assert_eq!(phase_then_stop(&pipe).await, UpdatePhase::Idle);

    // "99.0.0" responde como outra versão: em 10 s volta sozinho ao anterior.
    std::fs::create_dir_all(store.daemon_exe(&newer).parent().unwrap()).unwrap();
    std::fs::copy(exe, store.daemon_exe(&newer)).unwrap();
    let started = Instant::now();
    let healthy = hand_over(&store, &newer, &real, &pipe, exe, &args).await;
    assert!(!healthy.unwrap());
    assert!(started.elapsed() < Duration::from_secs(15));
    let current = store.current().unwrap();
    assert_eq!((current.active, current.pending_verify), (real, false));
    assert!(matches!(
        phase_then_stop(&pipe).await,
        UpdatePhase::Failed { .. }
    ));
}
