//! Cliente do Named Pipe do daemon, numa thread própria.
//!
//! A interface recebe [`Link`] por um canal e envia comandos por [`Daemon`].
//! O nome do pipe, o framing e o handshake são os de `crates/daemon/src/ipc.rs`.

use std::fmt::Write as _;
use std::io;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::os::windows::process::CommandExt;
use std::process::Command;
use std::time::Duration;

use disgracord_protocol::ipc::{
    FrameError, IPC_PROTOCOL_VERSION, IpcCommand, IpcEvent, IpcHello, IpcVersionMismatch,
    IpcWelcome, decode_frame, encode_frame, frame_len,
};
use serde::de::DeserializeOwned;
use sha2::{Digest, Sha256};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt, ReadHalf, split};
use tokio::net::windows::named_pipe::{ClientOptions, NamedPipeClient};
use tokio::sync::{mpsc, oneshot};
use tokio::time::{Instant, sleep, timeout_at};
use windows::Win32::Foundation::{ERROR_CANCELLED, ERROR_PIPE_BUSY, HANDLE, HLOCAL, LocalFree};
use windows::Win32::Security::Authorization::{
    ConvertSidToStringSidW, GetSecurityInfo, SE_KERNEL_OBJECT,
};
use windows::Win32::Security::{
    GetTokenInformation, OWNER_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID, TOKEN_QUERY,
    TOKEN_USER, TokenUser,
};
use windows::Win32::Storage::FileSystem::FlushFileBuffers;
use windows::Win32::System::Threading::{
    CREATE_NO_WINDOW, GetCurrentProcess, GetExitCodeProcess, INFINITE, OpenProcessToken,
    WaitForSingleObject,
};
use windows::Win32::UI::Shell::{
    SEE_MASK_NOASYNC, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW, ShellExecuteExW,
};
use windows::Win32::UI::WindowsAndMessaging::SW_HIDE;
use windows::core::{HSTRING, Owned, PCWSTR, PWSTR, w};

const DAEMON_EXE: &str = "disgracord-daemon.exe";
const HELLO_TIMEOUT: Duration = Duration::from_secs(5);
const RETRY: Duration = Duration::from_millis(100);
/// Folga para o daemon tratar o último comando antes de o pipe fechar.
const SETTLE: Duration = Duration::from_millis(50);
/// Quanto esperar o daemon abrir o pipe antes de avisar a pessoa.
const START_TIMEOUT: Duration = Duration::from_secs(3);

#[derive(Debug, thiserror::Error)]
pub enum IpcError {
    #[error("o serviço do Disgraçord não está em execução")]
    NotRunning,
    #[error("o canal do serviço pertence a outro usuário do Windows")]
    ForeignPipe,
    #[error("a interface e o serviço ({0}) são de versões diferentes; reabra o Disgraçord")]
    VersionMismatch(String),
    #[error("o serviço não respondeu a tempo")]
    Timeout,
    #[error(transparent)]
    Frame(#[from] FrameError),
    #[error("falha na conexão com o serviço: {0}")]
    Io(#[from] io::Error),
    #[error("falha de segurança do Windows: {0}")]
    Windows(#[from] windows::core::Error),
}

/// O que a thread do pipe conta para a interface.
#[derive(Debug)]
pub enum Link {
    Connected(Box<IpcWelcome>),
    Event(Box<IpcEvent>),
    /// Sem daemon. As tentativas continuam.
    Offline(String),
}

enum Request {
    Command(Box<IpcCommand>),
    /// Responde quando o daemon tiver lido tudo o que foi enviado antes.
    Flush(oneshot::Sender<()>),
    StartDaemon,
}

/// Envio de comandos ao daemon. Sem conexão, eles são descartados.
#[derive(Clone)]
pub struct Daemon(mpsc::UnboundedSender<Request>);

impl Daemon {
    /// Inicia a thread do pipe. `profile` separa instâncias de teste.
    pub fn start(profile: Option<String>) -> io::Result<(Self, async_channel::Receiver<Link>)> {
        let (tx, requests) = mpsc::unbounded_channel();
        let (links, link_rx) = async_channel::unbounded();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        std::thread::Builder::new()
            .name("ipc".into())
            .spawn(move || {
                let worker = Worker {
                    profile,
                    links,
                    requests,
                };
                runtime.block_on(worker.run());
                // Um `FlushFileBuffers` preso não segura a saída.
                runtime.shutdown_background();
            })?;
        Ok((Self(tx), link_rx))
    }

    pub fn send(&self, command: IpcCommand) {
        let _ = self.0.send(Request::Command(Box::new(command)));
    }

    /// Sem daemon: os comandos enviados ficam para o teste conferir.
    #[cfg(test)]
    pub fn recorded() -> (Self, impl FnMut() -> Vec<IpcCommand>) {
        let (sender, mut requests) = mpsc::unbounded_channel();
        let sent = move || {
            std::iter::from_fn(|| requests.try_recv().ok())
                .filter_map(|request| match request {
                    Request::Command(command) => Some(*command),
                    _ => None,
                })
                .collect()
        };
        (Self(sender), sent)
    }

    pub fn start_daemon(&self) {
        let _ = self.0.send(Request::StartDaemon);
    }

    /// Termina quando o daemon leu os comandos já enviados. Fechar o pipe antes
    /// disso poderia perder o último deles.
    pub fn flush(&self) -> impl Future<Output = ()> + use<> {
        let (done, wait) = oneshot::channel();
        let _ = self.0.send(Request::Flush(done));
        async move {
            let _ = wait.await;
        }
    }
}

struct Worker {
    profile: Option<String>,
    links: async_channel::Sender<Link>,
    requests: mpsc::UnboundedReceiver<Request>,
}

/// A interface encerrou.
struct Closed;

impl Worker {
    async fn run(mut self) {
        let name = match pipe_name(self.profile.as_deref()) {
            Ok(name) => name,
            Err(error) => {
                let _ = self.links.send(Link::Offline(error.to_string())).await;
                return;
            }
        };
        // Só a abertura da interface inicia o daemon sozinha. Se ele encerrar
        // depois, foi porque a pessoa pediu na bandeja.
        let mut start = true;
        let mut deadline = Instant::now() + START_TIMEOUT;
        let mut reported = false;
        loop {
            let error = match connect(&name).await {
                Ok((pipe, welcome)) => {
                    if self.links.send(Link::Connected(welcome)).await.is_err() {
                        return;
                    }
                    if let Err(Closed) = self.serve(pipe).await {
                        return;
                    }
                    start = false;
                    reported = true;
                    let link = Link::Offline("O serviço do Disgraçord foi encerrado.".into());
                    let _ = self.links.send(link).await;
                    continue;
                }
                Err(IpcError::NotRunning) if start => {
                    start = false;
                    deadline = Instant::now() + START_TIMEOUT;
                    reported = false;
                    match spawn_daemon(self.profile.as_deref()) {
                        Ok(()) => IpcError::NotRunning.to_string(),
                        Err(error) => {
                            deadline = Instant::now();
                            format!("Não foi possível iniciar {DAEMON_EXE}: {error}")
                        }
                    }
                }
                Err(error) => error.to_string(),
            };
            if !reported && Instant::now() >= deadline {
                reported = true;
                let _ = self.links.send(Link::Offline(error)).await;
            }
            let wait = if reported { RETRY * 10 } else { RETRY };
            match self.pause(wait).await {
                Ok(asked) => start |= asked,
                Err(Closed) => return,
            }
        }
    }

    /// Espera sem conexão. Devolve se a pessoa pediu para iniciar o daemon.
    async fn pause(&mut self, wait: Duration) -> Result<bool, Closed> {
        let until = Instant::now() + wait;
        loop {
            match timeout_at(until, self.requests.recv()).await {
                Err(_) => return Ok(false),
                Ok(None) => return Err(Closed),
                Ok(Some(Request::StartDaemon)) => return Ok(true),
                Ok(Some(Request::Flush(done))) => {
                    let _ = done.send(());
                }
                Ok(Some(Request::Command(_))) => {}
            }
        }
    }

    /// Atende até o daemon desconectar.
    async fn serve(&mut self, pipe: NamedPipeClient) -> Result<(), Closed> {
        // Só o número: o handle vive em `reader`/`writer` até o fim da função.
        let raw = pipe.as_raw_handle() as usize;
        let (reader, mut writer) = split(pipe);
        // Task própria: a leitura de um frame não pode ser cancelada no meio.
        let mut events = tokio::spawn(read_events(reader, self.links.clone()));
        loop {
            let request = tokio::select! {
                _ = &mut events => break,
                request = self.requests.recv() => request,
            };
            match request {
                None => {
                    events.abort();
                    return Err(Closed);
                }
                Some(Request::StartDaemon) => {}
                Some(Request::Flush(done)) => {
                    let _ = tokio::task::spawn_blocking(move || {
                        // SAFETY: esta função espera a chamada terminar antes
                        // de soltar o pipe.
                        unsafe { FlushFileBuffers(HANDLE(raw as *mut _)) }
                    })
                    .await;
                    // Os bytes já estão no daemon; falta ele tratá-los antes de
                    // notar que o pipe fechou.
                    sleep(SETTLE).await;
                    let _ = done.send(());
                }
                Some(Request::Command(command)) => match encode_frame(&*command) {
                    Ok(frame) => {
                        if writer.write_all(&frame).await.is_err() {
                            events.abort();
                            break;
                        }
                    }
                    Err(error) => {
                        let event = IpcEvent::Error {
                            message: error.to_string(),
                        };
                        let _ = self.links.send(Link::Event(Box::new(event))).await;
                    }
                },
            }
        }
        Ok(())
    }
}

async fn read_events(mut reader: ReadHalf<NamedPipeClient>, links: async_channel::Sender<Link>) {
    while let Ok(event) = read_frame::<IpcEvent>(&mut reader).await {
        if links.send(Link::Event(Box::new(event))).await.is_err() {
            return;
        }
    }
}

async fn read_frame<T: DeserializeOwned>(
    reader: &mut (impl AsyncRead + Unpin),
) -> Result<T, IpcError> {
    let mut prefix = [0; 4];
    reader.read_exact(&mut prefix).await?;
    let mut payload = vec![0; frame_len(prefix)?];
    reader.read_exact(&mut payload).await?;
    Ok(decode_frame(&payload)?)
}

async fn connect(name: &str) -> Result<(NamedPipeClient, Box<IpcWelcome>), IpcError> {
    let deadline = Instant::now() + HELLO_TIMEOUT;
    let mut pipe = loop {
        match ClientOptions::new().open(name) {
            Ok(pipe) => break pipe,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Err(IpcError::NotRunning);
            }
            Err(error)
                if error.raw_os_error() == Some(ERROR_PIPE_BUSY.0 as i32)
                    && Instant::now() < deadline =>
            {
                sleep(RETRY).await;
            }
            Err(error) => return Err(error.into()),
        }
    };
    // Outro usuário poderia ter criado o nome antes para capturar segredos.
    if owner_sid(&pipe)? != current_user_sid()? {
        return Err(IpcError::ForeignPipe);
    }
    let hello = IpcHello {
        ipc_version: IPC_PROTOCOL_VERSION,
        client_pid: std::process::id(),
    };
    pipe.write_all(&encode_frame(&hello)?).await?;
    let reply: serde_json::Value = timeout_at(deadline, read_frame(&mut pipe))
        .await
        .map_err(|_| IpcError::Timeout)??;
    // A versão é conferida antes do resto, que pode ter mudado de forma.
    let version: IpcVersionMismatch =
        serde_json::from_value(reply.clone()).map_err(FrameError::from)?;
    if version.ipc_version != IPC_PROTOCOL_VERSION {
        return Err(IpcError::VersionMismatch(version.daemon_version));
    }
    let welcome = serde_json::from_value(reply).map_err(FrameError::from)?;
    Ok((pipe, welcome))
}

fn spawn_daemon(profile: Option<&str>) -> io::Result<()> {
    let exe = std::env::current_exe()?.with_file_name(DAEMON_EXE);
    let mut command = Command::new(exe);
    if let Some(profile) = profile {
        command.args(["--no-tray", "--profile", profile]);
    }
    command.creation_flags(CREATE_NO_WINDOW.0).spawn()?;
    Ok(())
}

/// Pede ao Windows para abrir os jogos protegidos com prioridade alta, ou desfaz.
/// Mostra o pedido de administrador e espera; `Ok(false)` se a pessoa recusou.
pub fn set_game_launch(on: bool) -> io::Result<bool> {
    let exe = HSTRING::from(
        std::env::current_exe()?
            .with_file_name(DAEMON_EXE)
            .as_path(),
    );
    let arguments = HSTRING::from(format!(
        "--game-launch-priority {}",
        if on { "on" } else { "off" }
    ));
    let mut info = SHELLEXECUTEINFOW {
        cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC,
        lpVerb: w!("runas"),
        lpFile: PCWSTR(exe.as_ptr()),
        lpParameters: PCWSTR(arguments.as_ptr()),
        nShow: SW_HIDE.0,
        ..Default::default()
    };
    let mut code = 1;
    // SAFETY: as strings vivem durante a chamada, e `Owned` fecha o processo.
    unsafe {
        if let Err(error) = ShellExecuteExW(&mut info) {
            if error.code() == ERROR_CANCELLED.to_hresult() {
                return Ok(false);
            }
            return Err(error.into());
        }
        let process = Owned::new(info.hProcess);
        WaitForSingleObject(*process, INFINITE);
        GetExitCodeProcess(*process, &mut code)?;
    }
    if code != 0 {
        return Err(io::Error::other("o Windows não aceitou a mudança"));
    }
    Ok(true)
}

/// Nome do pipe do usuário atual, como em `crates/daemon/src/ipc.rs`.
pub fn pipe_name(profile: Option<&str>) -> Result<String, IpcError> {
    let hash = Sha256::digest(current_user_sid()?.as_bytes());
    let mut name = r"\\.\pipe\disgracord-v1-".to_owned();
    for byte in &hash[..8] {
        let _ = write!(name, "{byte:02x}");
    }
    if let Some(profile) = profile {
        let _ = write!(name, "-{profile}");
    }
    Ok(name)
}

fn current_user_sid() -> windows::core::Result<String> {
    let mut raw = HANDLE::default();
    // SAFETY: `raw` é válido para escrita; a posse do handle passa a `token`.
    let token = unsafe {
        OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut raw)?;
        OwnedHandle::from_raw_handle(raw.0)
    };
    let mut len = 0;
    // `u64` garante o alinhamento de `TOKEN_USER`; SID + struct têm < 100 bytes.
    let mut buffer = [0u64; 32];
    // SAFETY: o buffer tem o tamanho informado e o alinhamento exigido, e o SID
    // apontado por `TOKEN_USER` fica dentro dele.
    unsafe {
        GetTokenInformation(
            HANDLE(token.as_raw_handle()),
            TokenUser,
            Some(buffer.as_mut_ptr().cast()),
            size_of_val(&buffer) as u32,
            &mut len,
        )?;
        sid_to_string((*buffer.as_ptr().cast::<TOKEN_USER>()).User.Sid)
    }
}

/// SID do dono de um objeto do kernel (aqui, a outra ponta do pipe).
fn owner_sid(object: &impl AsRawHandle) -> windows::core::Result<String> {
    let mut owner = PSID::default();
    let mut descriptor = PSECURITY_DESCRIPTOR::default();
    // SAFETY: handle válido durante a chamada; `owner` aponta para dentro de
    // `descriptor`, liberado só depois da conversão.
    unsafe {
        GetSecurityInfo(
            HANDLE(object.as_raw_handle()),
            SE_KERNEL_OBJECT,
            OWNER_SECURITY_INFORMATION,
            Some(&mut owner),
            None,
            None,
            None,
            Some(&mut descriptor),
        )
        .ok()?;
        let sid = sid_to_string(owner);
        LocalFree(Some(HLOCAL(descriptor.0)));
        sid
    }
}

/// # Safety
/// `sid` deve apontar para um SID válido.
unsafe fn sid_to_string(sid: PSID) -> windows::core::Result<String> {
    let mut text = PWSTR::null();
    // SAFETY: garantido por quem chama; o texto é liberado com `LocalFree`.
    unsafe {
        ConvertSidToStringSidW(sid, &mut text)?;
        let owned = String::from_utf16_lossy(text.as_wide());
        LocalFree(Some(HLOCAL(text.as_ptr().cast())));
        Ok(owned)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use disgracord_protocol::ipc::{DaemonSnapshot, UiState};

    #[test]
    fn pipe_name_has_the_daemon_format() {
        let name = pipe_name(None).unwrap();
        let hash = name.strip_prefix(r"\\.\pipe\disgracord-v1-").unwrap();
        assert_eq!(hash.len(), 16);
        assert_eq!(pipe_name(Some("x")).unwrap(), format!("{name}-x"));
    }

    /// Um daemon de mentira, já com a interface conectada.
    async fn connected(
        name: &str,
    ) -> (
        tokio::net::windows::named_pipe::NamedPipeServer,
        Daemon,
        async_channel::Receiver<Link>,
    ) {
        use tokio::net::windows::named_pipe::ServerOptions;
        let profile = format!("ui-test-{name}-{}", std::process::id());
        let name = pipe_name(Some(&profile)).unwrap();
        let mut server = ServerOptions::new().create(&name).unwrap();
        let (daemon, links) = Daemon::start(Some(profile)).unwrap();

        server.connect().await.unwrap();
        let hello: IpcHello = read_frame(&mut server).await.unwrap();
        assert_eq!(hello.client_pid, std::process::id());
        let welcome = IpcWelcome {
            ipc_version: IPC_PROTOCOL_VERSION,
            daemon_version: "1.2.3".into(),
            snapshot: DaemonSnapshot::default(),
        };
        let frame = encode_frame(&welcome).unwrap();
        server.write_all(&frame).await.unwrap();
        assert!(matches!(
            links.recv().await,
            Ok(Link::Connected(w)) if w.daemon_version == "1.2.3"
        ));
        (server, daemon, links)
    }

    /// O rascunho chega ao daemon mesmo com a janela já encerrada.
    #[tokio::test]
    async fn the_last_command_survives_the_exit() {
        let (mut server, daemon, links) = connected("exit").await;
        daemon.send(IpcCommand::SaveUiState(UiState {
            draft_text: "rascunho".into(),
            ..UiState::default()
        }));
        daemon.flush().await;
        drop(daemon);
        // O canal fecha quando a thread do pipe termina.
        assert!(links.recv().await.is_err());

        let command: IpcCommand = read_frame(&mut server).await.unwrap();
        assert!(matches!(
            command,
            IpcCommand::SaveUiState(state) if state.draft_text == "rascunho"
        ));
    }

    #[tokio::test]
    async fn a_daemon_that_quits_is_reported() {
        let (server, daemon, links) = connected("quit").await;
        drop(server);
        assert!(matches!(links.recv().await, Ok(Link::Offline(_))));
        drop(daemon);
    }
}
