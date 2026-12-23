//! Named Pipe entre o daemon e a interface: servidor, cliente e instância única.

use std::fmt::Write as _;
use std::io;
use std::sync::Arc;
use std::time::Duration;

use disgracord_protocol::ipc::{
    FrameError, IPC_PROTOCOL_VERSION, IpcCommand, IpcEvent, IpcHello, IpcVersionMismatch,
    IpcWelcome, decode_frame, encode_frame, frame_len,
};
use serde::de::DeserializeOwned;
use sha2::{Digest, Sha256};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadHalf, WriteHalf, split};
use tokio::net::windows::named_pipe::{
    ClientOptions, NamedPipeClient, NamedPipeServer, ServerOptions,
};
use tokio::sync::mpsc;
use tokio::task::JoinSet;
use tokio::time::{sleep, timeout};
use windows::Win32::Foundation::{ERROR_ACCESS_DENIED, ERROR_PIPE_BUSY};

use crate::security::{UserOnlyDescriptor, current_user_sid, owner_sid};

const HELLO_TIMEOUT: Duration = Duration::from_secs(5);
const BUSY_RETRY: Duration = Duration::from_millis(50);
const BUSY_ATTEMPTS: u32 = 40;
const MAX_CLIENTS: usize = 8;
/// Eventos pendentes por cliente. Quem não os lê é desconectado.
const CLIENT_QUEUE: usize = 256;

#[derive(Debug, thiserror::Error)]
pub enum IpcError {
    #[error("o daemon não está em execução")]
    NotRunning,
    #[error("já existe um daemon em execução")]
    AlreadyRunning,
    #[error("o pipe pertence a outro usuário do Windows")]
    ForeignPipe,
    #[error("versões diferentes: daemon {daemon_version} usa IPC {ipc_version}")]
    VersionMismatch {
        ipc_version: u32,
        daemon_version: String,
    },
    #[error("a outra ponta não respondeu a tempo")]
    Timeout,
    #[error(transparent)]
    Frame(#[from] FrameError),
    #[error("falha no Named Pipe: {0}")]
    Io(#[from] io::Error),
    #[error("falha de segurança do Windows: {0}")]
    Windows(#[from] windows::core::Error),
}

/// Nome do pipe do usuário atual. `profile` separa instâncias de teste.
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

async fn read_frame<T: DeserializeOwned>(
    reader: &mut (impl AsyncRead + Unpin),
) -> Result<T, IpcError> {
    let mut prefix = [0; 4];
    reader.read_exact(&mut prefix).await?;
    let mut payload = vec![0; frame_len(prefix)?];
    reader.read_exact(&mut payload).await?;
    Ok(decode_frame(&payload)?)
}

/// Frame já serializado, compartilhado entre os clientes.
pub type Frame = Arc<[u8]>;

/// O que a aplicação recebe do servidor, na ordem em que acontece.
#[derive(Debug)]
pub enum IpcInput {
    /// Handshake aceito. O primeiro frame enviado deve ser o [`IpcWelcome`].
    Connected {
        client: u64,
        pid: u32,
        frames: mpsc::Sender<Frame>,
    },
    Command {
        client: u64,
        command: IpcCommand,
    },
    Disconnected {
        client: u64,
    },
}

/// Pipe reservado para este processo.
pub struct IpcServer {
    name: String,
    descriptor: UserOnlyDescriptor,
    next: NamedPipeServer,
}

impl IpcServer {
    /// Falha com [`IpcError::AlreadyRunning`] se outra instância tem o pipe.
    ///
    /// Precisa de um runtime tokio ativo.
    pub fn bind(name: &str) -> Result<Self, IpcError> {
        let descriptor = UserOnlyDescriptor::new(&current_user_sid()?)?;
        let next = create_instance(name, &descriptor, true).map_err(|error| {
            // `FILE_FLAG_FIRST_PIPE_INSTANCE` recusa um nome que já existe.
            if error.raw_os_error() == Some(ERROR_ACCESS_DENIED.0 as i32) {
                IpcError::AlreadyRunning
            } else {
                error.into()
            }
        })?;
        Ok(Self {
            name: name.to_owned(),
            descriptor,
            next,
        })
    }

    /// Atende clientes até a task ser abortada, o que fecha todos eles.
    pub async fn serve(mut self, inputs: mpsc::Sender<IpcInput>) {
        let mut clients = JoinSet::new();
        let mut next_id = 0;
        loop {
            let connected = self.next.connect().await;
            // A próxima instância é criada antes de atender: o nome nunca fica
            // livre para outro processo.
            let following = loop {
                while clients.try_join_next().is_some() {}
                match create_instance(&self.name, &self.descriptor, false) {
                    Ok(pipe) => break pipe,
                    Err(error) => {
                        tracing::warn!(%error, "sem instância livre do pipe");
                        sleep(Duration::from_secs(1)).await;
                    }
                }
            };
            let pipe = std::mem::replace(&mut self.next, following);
            match connected {
                Ok(()) => {
                    next_id += 1;
                    clients.spawn(serve_client(pipe, next_id, inputs.clone()));
                }
                Err(error) => tracing::debug!(%error, "conexão ao pipe falhou"),
            }
        }
    }
}

/// `CreateNamedPipeW` com `PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED`, modo byte
/// e acesso só para o usuário atual.
fn create_instance(
    name: &str,
    descriptor: &UserOnlyDescriptor,
    first: bool,
) -> io::Result<NamedPipeServer> {
    let mut attributes = descriptor.attributes();
    let mut options = ServerOptions::new();
    options
        .first_pipe_instance(first)
        .reject_remote_clients(true)
        .max_instances(MAX_CLIENTS);
    // SAFETY: `attributes` e o descritor vivem durante a chamada.
    unsafe { options.create_with_security_attributes_raw(name, (&raw mut attributes).cast::<_>()) }
}

async fn serve_client(pipe: NamedPipeServer, client: u64, inputs: mpsc::Sender<IpcInput>) {
    let (mut reader, mut writer) = split(pipe);
    let hello = match timeout(HELLO_TIMEOUT, read_frame::<IpcHello>(&mut reader)).await {
        Ok(Ok(hello)) => hello,
        _ => return,
    };
    if hello.ipc_version != IPC_PROTOCOL_VERSION {
        let reply = IpcVersionMismatch {
            ipc_version: IPC_PROTOCOL_VERSION,
            daemon_version: env!("CARGO_PKG_VERSION").to_owned(),
        };
        if let Ok(frame) = encode_frame(&reply) {
            let _ = timeout(HELLO_TIMEOUT, writer.write_all(&frame)).await;
            // Dá tempo de o cliente ler antes de o pipe fechar.
            let _ = timeout(HELLO_TIMEOUT, reader.read_u8()).await;
        }
        return;
    }

    let (frames, queue) = mpsc::channel(CLIENT_QUEUE);
    let connected = IpcInput::Connected {
        client,
        pid: hello.client_pid,
        frames,
    };
    if inputs.send(connected).await.is_err() {
        return;
    }
    // Laços inteiros no select: nenhuma leitura é cancelada no meio.
    let error = tokio::select! {
        error = read_commands(&mut reader, client, &inputs) => Some(error),
        () = write_frames(&mut writer, queue) => None,
    };
    if let Some(error) = error {
        tracing::debug!(%error, client, "cliente IPC desconectado");
    }
    let _ = inputs.send(IpcInput::Disconnected { client }).await;
}

async fn read_commands(
    reader: &mut ReadHalf<NamedPipeServer>,
    client: u64,
    inputs: &mpsc::Sender<IpcInput>,
) -> IpcError {
    loop {
        match read_frame::<IpcCommand>(reader).await {
            Ok(command) => {
                let input = IpcInput::Command { client, command };
                if inputs.send(input).await.is_err() {
                    return IpcError::NotRunning;
                }
            }
            Err(error) => return error,
        }
    }
}

async fn write_frames(writer: &mut (impl AsyncWrite + Unpin), mut queue: mpsc::Receiver<Frame>) {
    while let Some(frame) = queue.recv().await {
        if writer.write_all(&frame).await.is_err() {
            return;
        }
    }
}

/// Conexão da interface com o daemon.
pub struct IpcClient {
    pub reader: IpcReader,
    pub writer: IpcWriter,
}

pub struct IpcReader(ReadHalf<NamedPipeClient>);

impl IpcReader {
    /// Não é cancel-safe: mantenha a leitura em task ou laço próprio.
    pub async fn next(&mut self) -> Result<IpcEvent, IpcError> {
        read_frame(&mut self.0).await
    }
}

pub struct IpcWriter(WriteHalf<NamedPipeClient>);

impl IpcWriter {
    pub async fn send(&mut self, command: &IpcCommand) -> Result<(), IpcError> {
        self.0.write_all(&encode_frame(command)?).await?;
        Ok(())
    }
}

/// Conecta ao daemon do usuário e faz o handshake.
pub async fn connect_ipc_pipe(name: &str) -> Result<(IpcClient, IpcWelcome), IpcError> {
    let pipe = open_pipe(name).await?;
    // Outro usuário poderia ter criado o nome antes para capturar segredos.
    if owner_sid(&pipe)? != current_user_sid()? {
        return Err(IpcError::ForeignPipe);
    }
    let (mut reader, mut writer) = split(pipe);
    let hello = IpcHello {
        ipc_version: IPC_PROTOCOL_VERSION,
        client_pid: std::process::id(),
    };
    writer.write_all(&encode_frame(&hello)?).await?;
    let reply: serde_json::Value = timeout(HELLO_TIMEOUT, read_frame(&mut reader))
        .await
        .map_err(|_| IpcError::Timeout)??;
    // A versão é conferida antes de interpretar o resto, que pode ter mudado.
    let IpcVersionMismatch {
        ipc_version,
        daemon_version,
    } = IpcVersionMismatch::deserialize(&reply)?;
    if ipc_version != IPC_PROTOCOL_VERSION {
        return Err(IpcError::VersionMismatch {
            ipc_version,
            daemon_version,
        });
    }
    let welcome = serde_json::from_value(reply).map_err(FrameError::from)?;
    let client = IpcClient {
        reader: IpcReader(reader),
        writer: IpcWriter(writer),
    };
    Ok((client, welcome))
}

async fn open_pipe(name: &str) -> Result<NamedPipeClient, IpcError> {
    for _ in 0..BUSY_ATTEMPTS {
        match ClientOptions::new().open(name) {
            Ok(pipe) => return Ok(pipe),
            Err(error) if error.raw_os_error() == Some(ERROR_PIPE_BUSY.0 as i32) => {
                sleep(BUSY_RETRY).await;
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Err(IpcError::NotRunning);
            }
            Err(error) => return Err(error.into()),
        }
    }
    Err(IpcError::Timeout)
}

use serde::Deserialize as _;

impl From<serde_json::Error> for IpcError {
    fn from(error: serde_json::Error) -> Self {
        Self::Frame(error.into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use disgracord_protocol::ipc::DaemonSnapshot;

    fn unique_name(tag: &str) -> String {
        pipe_name(Some(&format!("test-{tag}-{}", std::process::id()))).unwrap()
    }

    /// DACL do pipe em SDDL.
    fn dacl(pipe: &NamedPipeClient) -> String {
        use std::os::windows::io::AsRawHandle;
        use windows::Win32::Foundation::{HANDLE, HLOCAL, LocalFree};
        use windows::Win32::Security::Authorization::*;
        use windows::Win32::Security::{DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR};
        use windows::core::PWSTR;
        let mut descriptor = PSECURITY_DESCRIPTOR::default();
        let mut text = PWSTR::null();
        // SAFETY: ponteiros válidos; a memória devolvida é liberada no fim.
        unsafe {
            GetSecurityInfo(
                HANDLE(pipe.as_raw_handle()),
                SE_KERNEL_OBJECT,
                DACL_SECURITY_INFORMATION,
                None,
                None,
                None,
                None,
                Some(&mut descriptor),
            )
            .ok()
            .unwrap();
            ConvertSecurityDescriptorToStringSecurityDescriptorW(
                descriptor,
                SDDL_REVISION_1,
                DACL_SECURITY_INFORMATION,
                &mut text,
                None,
            )
            .unwrap();
            let sddl = text.to_string().unwrap();
            LocalFree(Some(HLOCAL(text.as_ptr().cast())));
            LocalFree(Some(HLOCAL(descriptor.0)));
            sddl
        }
    }

    #[tokio::test]
    async fn only_the_current_user_is_in_the_acl_and_the_name_is_exclusive() {
        let name = unique_name("acl");
        let server = IpcServer::bind(&name).unwrap();
        assert!(matches!(
            IpcServer::bind(&name),
            Err(IpcError::AlreadyRunning)
        ));

        let client = open_pipe(&name).await.unwrap();
        let sid = current_user_sid().unwrap();
        assert_eq!(owner_sid(&client).unwrap(), sid);
        let sddl = dacl(&client);
        // Protegida contra herança, com uma única entrada: a do usuário.
        assert!(sddl.starts_with("D:P(A;;"), "{sddl}");
        assert!(sddl.ends_with(&format!(";;;{sid})")), "{sddl}");
        assert_eq!(sddl.matches('(').count(), 1, "{sddl}");

        drop((server, client));
        assert!(matches!(open_pipe(&name).await, Err(IpcError::NotRunning)));
        IpcServer::bind(&name).unwrap();
    }

    #[tokio::test]
    async fn handshake_commands_events_and_disconnect() {
        let name = unique_name("chat");
        let (tx, mut inputs) = mpsc::channel(8);
        let server = tokio::spawn(IpcServer::bind(&name).unwrap().serve(tx));

        let connect = tokio::spawn({
            let name = name.clone();
            async move { connect_ipc_pipe(&name).await.map_err(|e| e.to_string()) }
        });
        let Some(IpcInput::Connected { pid, frames, .. }) = inputs.recv().await else {
            panic!("esperava conexão")
        };
        assert_eq!(pid, std::process::id());
        let welcome = IpcWelcome {
            ipc_version: IPC_PROTOCOL_VERSION,
            daemon_version: "9.9.9".into(),
            snapshot: DaemonSnapshot::default(),
        };
        frames
            .send(encode_frame(&welcome).unwrap().into())
            .await
            .unwrap();
        let (mut client, welcome) = connect.await.unwrap().unwrap();
        assert_eq!(welcome.daemon_version, "9.9.9");

        client
            .writer
            .send(&IpcCommand::SetInputGain(1.5))
            .await
            .unwrap();
        assert!(matches!(
            inputs.recv().await,
            Some(IpcInput::Command { command: IpcCommand::SetInputGain(g), .. }) if g == 1.5
        ));
        let event = encode_frame(&IpcEvent::FocusWindow).unwrap();
        frames.send(event.into()).await.unwrap();
        assert!(matches!(
            client.reader.next().await,
            Ok(IpcEvent::FocusWindow)
        ));

        drop(client);
        assert!(matches!(
            inputs.recv().await,
            Some(IpcInput::Disconnected { .. })
        ));
        server.abort();
    }

    #[tokio::test]
    async fn incompatible_and_malformed_clients_are_refused() {
        let name = unique_name("bad");
        let (tx, mut inputs) = mpsc::channel(8);
        let server = tokio::spawn(IpcServer::bind(&name).unwrap().serve(tx));

        let mut old = open_pipe(&name).await.unwrap();
        let hello = IpcHello {
            ipc_version: 999,
            client_pid: 1,
        };
        old.write_all(&encode_frame(&hello).unwrap()).await.unwrap();
        let reply: IpcVersionMismatch = read_frame(&mut old).await.unwrap();
        assert_eq!(reply.ipc_version, IPC_PROTOCOL_VERSION);

        // Tamanho absurdo: fecha sem alocar.
        let mut hostile = open_pipe(&name).await.unwrap();
        hostile.write_all(&[0xFF; 8]).await.unwrap();
        assert!(hostile.read_u8().await.is_err());
        assert!(inputs.try_recv().is_err());
        server.abort();
    }
}
