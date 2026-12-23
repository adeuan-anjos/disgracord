//! Inicia o executável real com dados isolados e conversa pelo Named Pipe.

use std::path::Path;
use std::process::{Child, Command, ExitStatus};
use std::time::Duration;

use disgracord_daemon::ipc::{IpcClient, connect_ipc_pipe, pipe_name};
use disgracord_protocol::ipc::{IpcCommand, IpcEvent, IpcWelcome};
use tokio::time::{Instant, sleep, timeout};

const WAIT: Duration = Duration::from_secs(15);

pub struct Daemon {
    pub child: Child,
    pub pipe: String,
}

impl Daemon {
    /// Os dados ficam em `home`, sem tocar nos do usuário.
    pub fn command(home: &Path, profile: &str) -> Command {
        let mut command = Command::new(
            std::env::var_os("DISGRACORD_DAEMON_EXE")
                .unwrap_or_else(|| env!("CARGO_BIN_EXE_disgracord-daemon").into()),
        );
        command
            .args(["--no-tray", "--profile", profile])
            .env("LOCALAPPDATA", home);
        command
    }

    pub fn start(home: &Path, tag: &str) -> Self {
        let profile = format!("it-{tag}-{}", std::process::id());
        Self {
            child: Self::command(home, &profile).spawn().unwrap(),
            pipe: pipe_name(Some(&profile)).unwrap(),
        }
    }

    pub async fn connect(&self) -> (IpcClient, IpcWelcome) {
        let deadline = Instant::now() + WAIT;
        loop {
            match connect_ipc_pipe(&self.pipe).await {
                Ok(connected) => return connected,
                Err(error) if Instant::now() > deadline => panic!("sem conexão: {error}"),
                Err(_) => sleep(Duration::from_millis(50)).await,
            }
        }
    }

    pub async fn exit(&mut self) -> ExitStatus {
        let deadline = Instant::now() + WAIT;
        while Instant::now() < deadline {
            if let Some(status) = self.child.try_wait().unwrap() {
                return status;
            }
            sleep(Duration::from_millis(50)).await;
        }
        panic!("o daemon não encerrou");
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

pub async fn send(client: &mut IpcClient, command: IpcCommand) {
    client.writer.send(&command).await.unwrap();
}

/// Lê eventos até `pick` aceitar um.
pub async fn until<T>(
    client: &mut IpcClient,
    what: &str,
    pick: impl Fn(IpcEvent) -> Option<T>,
) -> T {
    let wait = async {
        loop {
            let event = client.reader.next().await.unwrap();
            if let IpcEvent::Error { message } | IpcEvent::MediaError { message, .. } = &event {
                eprintln!("erro do daemon: {message}");
            }
            if let Some(value) = pick(event) {
                return value;
            }
        }
    };
    timeout(WAIT, wait)
        .await
        .unwrap_or_else(|_| panic!("não ocorreu: {what}"))
}
