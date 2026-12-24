//! Inicia o executável real com dados isolados e conversa pelo Named Pipe.

use std::ffi::OsString;
use std::io::{BufRead as _, BufReader};
use std::path::Path;
use std::process::{Child, ChildStdout, Command, ExitStatus, Stdio};
use std::time::Duration;

use disgracord_daemon::ipc::{IpcClient, connect_ipc_pipe, pipe_name};
use disgracord_protocol::ipc::{ConnectionState, DaemonSnapshot, IpcCommand, IpcEvent, IpcWelcome};
use tokio::time::{Instant, sleep, timeout};

const WAIT: Duration = Duration::from_secs(15);

pub fn daemon_exe() -> OsString {
    std::env::var_os("DISGRACORD_DAEMON_EXE")
        .unwrap_or_else(|| env!("CARGO_BIN_EXE_disgracord-daemon").into())
}

pub struct Daemon {
    pub child: Child,
    pub pipe: String,
    stdout: Option<BufReader<ChildStdout>>,
}

impl Daemon {
    /// Os dados ficam em `home`, sem tocar nos do usuário, e nenhum som toca.
    pub fn command(home: &Path, profile: &str) -> Command {
        let mut command = Self::command_with_devices(home, profile);
        command.arg("--null-audio");
        command
    }

    fn command_with_devices(home: &Path, profile: &str) -> Command {
        // Uma cópia em `home`, se o teste a fez para pôr outros executáveis ao lado.
        let copy = home.join("disgracord-daemon.exe");
        let mut command = Command::new(if copy.exists() {
            copy.into()
        } else {
            daemon_exe()
        });
        command
            .args(["--no-tray", "--print-login-url", "--profile", profile])
            .env("LOCALAPPDATA", home);
        command
    }

    /// Com `devices`, abre o microfone e a saída reais.
    pub fn start(home: &Path, tag: &str, devices: bool) -> Self {
        let profile = format!("it-{tag}-{}", std::process::id());
        let mut command = if devices {
            Self::command_with_devices(home, &profile)
        } else {
            Self::command(home, &profile)
        };
        let mut child = command.stdout(Stdio::piped()).spawn().unwrap();
        Self {
            stdout: child.stdout.take().map(BufReader::new),
            child,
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

    /// O endereço que o daemon abriria no navegador.
    pub async fn login_url(&mut self) -> String {
        let mut stdout = self.stdout.take().unwrap();
        let (stdout, line) = tokio::task::spawn_blocking(move || {
            let mut line = String::new();
            stdout.read_line(&mut line).unwrap();
            (stdout, line)
        })
        .await
        .unwrap();
        self.stdout = Some(stdout);
        line.trim().to_owned()
    }

    /// Entra pelo caminho inteiro, com o teste no papel do navegador.
    pub async fn sign_in(&mut self, client: &mut IpcClient, server: &str) -> DaemonSnapshot {
        let server_url = server.to_owned();
        send(client, IpcCommand::LoginWithGoogle { server_url }).await;
        let page = reqwest::get(self.login_url().await).await.unwrap();
        assert!(page.text().await.unwrap().contains("Login concluído"));
        until(client, "conectar", |event| match event {
            IpcEvent::Snapshot(s) if s.connection == ConnectionState::Connected => Some(*s),
            _ => None,
        })
        .await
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
