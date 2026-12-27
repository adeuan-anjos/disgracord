#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
//! `disgracord-daemon.exe`: inicialização, instância única e atualização.

use std::fs::File;
use std::process::{Command, ExitCode};
use std::sync::Mutex;
use std::time::Duration;

use anyhow::{Context, bail};
use disgracord_audio::platform::{ResourceMeter, disable_power_throttling};
use disgracord_daemon::app::{App, AppOptions, Exit, UI_EXE};
use disgracord_daemon::game_mode::launch;
use disgracord_daemon::ipc::{IpcError, IpcServer, pipe_name};
use disgracord_daemon::login::open_browser;
use disgracord_daemon::storage::Storage;
use disgracord_daemon::tray::TrayCommand;
use disgracord_daemon::updater::launch_installer;
use disgracord_daemon::voice_bridge::AudioBackend;
use tokio::sync::mpsc;
use tokio::time::sleep;
use tracing::Level;
use tracing_subscriber::EnvFilter;
use tracing_subscriber::filter::filter_fn;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;
use windows::Win32::System::Console::{
    ATTACH_PARENT_PROCESS, AttachConsole, GetStdHandle, STD_OUTPUT_HANDLE,
};
use windows::Win32::System::Threading::{GetCurrentProcess, HIGH_PRIORITY_CLASS, SetPriorityClass};

const USAGE: &str = "\
Uso: disgracord-daemon [opções]
  --no-tray          não mostra o ícone na bandeja nem avisos do Windows
  --null-audio       não abre microfone nem saída de som (só com --profile)
  --print-login-url  imprime o endereço de login em vez de abrir o navegador
                     (só com --profile)
  --print-stats      imprime RAM privada e CPU a cada segundo
  --seconds <N>      encerra sozinho após N segundos
  --game-launch-priority <on|off>
                     faz o Windows abrir os jogos protegidos com prioridade alta,
                     ou desfaz, e encerra (exige administrador)
  --profile <nome>   usa pasta de dados e pipe separados (testes)";

#[derive(Debug, Default, PartialEq, Eq)]
struct Args {
    no_tray: bool,
    null_audio: bool,
    print_login_url: bool,
    print_stats: bool,
    seconds: Option<u64>,
    profile: Option<String>,
    game_launch_priority: Option<bool>,
}

impl Args {
    fn parse(args: impl IntoIterator<Item = String>) -> anyhow::Result<Self> {
        let mut parsed = Self::default();
        let mut args = args.into_iter();
        while let Some(arg) = args.next() {
            let mut value = || args.next().with_context(|| format!("{arg} exige um valor"));
            match arg.as_str() {
                "--no-tray" => parsed.no_tray = true,
                "--null-audio" => parsed.null_audio = true,
                "--print-login-url" => parsed.print_login_url = true,
                "--print-stats" => parsed.print_stats = true,
                "--seconds" => parsed.seconds = Some(value()?.parse()?),
                "--game-launch-priority" => {
                    parsed.game_launch_priority = Some(match value()?.as_str() {
                        "on" => true,
                        "off" => false,
                        _ => bail!("--game-launch-priority aceita on ou off"),
                    });
                }
                "--profile" => {
                    let profile = value()?;
                    let valid = (1..=32).contains(&profile.len())
                        && profile
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b == b'-');
                    if !valid {
                        bail!("--profile aceita letras, números e hífen");
                    }
                    parsed.profile = Some(profile);
                }
                _ => bail!("opção desconhecida: {arg}\n{USAGE}"),
            }
        }
        if parsed.profile.is_none() && (parsed.null_audio || parsed.print_login_url) {
            bail!("--null-audio e --print-login-url exigem --profile");
        }
        Ok(parsed)
    }
}

fn main() -> ExitCode {
    attach_parent_console();
    let result = Args::parse(std::env::args().skip(1)).and_then(run);
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            tracing::error!(%error, "encerrado com erro");
            eprintln!("erro: {error:#}");
            ExitCode::FAILURE
        }
    }
}

/// O executável não abre console, mas usa o de quem o chamou em um terminal.
fn attach_parent_console() {
    // SAFETY: chamadas sem pré-condições; falhar só significa não ter console.
    unsafe {
        if GetStdHandle(STD_OUTPUT_HANDLE).is_ok_and(|h| h.is_invalid() || h.0.is_null()) {
            let _ = AttachConsole(ATTACH_PARENT_PROCESS);
        }
    }
}

/// Registra em `daemon.log`, recriado a cada início.
///
/// `RUST_LOG` controla o nível, mas dependências param em `INFO`: em `TRACE` o
/// `tungstenite` registra o header `Authorization`. O `str0m` para em `ERROR`,
/// porque seus avisos citam linhas do SDP e endereços.
fn init_logging(storage: &Storage) {
    let Ok(file) = File::create(storage.root().join("daemon.log")) else {
        return;
    };
    let requested = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new("warn,disgracord_net=info,disgracord_daemon=info"));
    let redact = filter_fn(|meta| {
        let target = meta.target();
        let limit = if target.starts_with("disgracord") {
            Level::TRACE
        } else if target.starts_with("str0m") {
            Level::ERROR
        } else {
            Level::INFO
        };
        *meta.level() <= limit
    });
    let output = tracing_subscriber::fmt::layer()
        .with_ansi(false)
        .with_writer(Mutex::new(file));
    let _ = tracing_subscriber::registry()
        .with(requested)
        .with(redact)
        .with(output)
        .try_init();
    std::panic::set_hook(Box::new(|info| {
        // Só o local: a mensagem de um panic pode conter dados.
        let location = info.location().map(ToString::to_string);
        tracing::error!(location, "panic");
    }));
}

fn run(args: Args) -> anyhow::Result<()> {
    if let Some(on) = args.game_launch_priority {
        return launch::set(on).context("o Windows não aceitou a mudança");
    }
    let storage = Storage::open(args.profile.as_deref())?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    runtime.block_on(run_async(args, storage))
}

async fn run_async(args: Args, storage: Storage) -> anyhow::Result<()> {
    let pipe = pipe_name(args.profile.as_deref())?;
    let server = match IpcServer::bind(&pipe) {
        Ok(server) => server,
        // Outro daemon já cuida de tudo: sair é o resultado esperado.
        Err(IpcError::AlreadyRunning) => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    // Depois da instância única, para não apagar o log de quem está rodando.
    init_logging(&storage);
    if let Err(error) = disable_power_throttling() {
        tracing::warn!(%error, "EcoQoS não pôde ser desativado");
    }
    // A voz usa pouca CPU, mas não pode esperar por um jogo em prioridade alta.
    // SAFETY: handle do próprio processo.
    if let Err(error) = unsafe { SetPriorityClass(GetCurrentProcess(), HIGH_PRIORITY_CLASS) } {
        tracing::warn!(%error, "prioridade da voz não ajustada");
    }

    tracing::info!(version = env!("CARGO_PKG_VERSION"), "daemon iniciado");

    let (command_sender, commands) = mpsc::unbounded_channel();
    if args.print_stats {
        tokio::spawn(print_stats(ResourceMeter::new()?));
    }
    if let Some(seconds) = args.seconds {
        let quit = command_sender.clone();
        tokio::spawn(async move {
            sleep(Duration::from_secs(seconds)).await;
            let _ = quit.send(TrayCommand::Quit);
        });
    }
    let exit = App::run(AppOptions {
        storage,
        server,
        tray: !args.no_tray,
        auto_update: args.profile.is_none(),
        game_mode: args.profile.is_none(),
        audio: if args.null_audio {
            AudioBackend::Null
        } else {
            AudioBackend::Wasapi
        },
        browser: if args.print_login_url {
            print_login_url
        } else {
            open_browser
        },
        commands,
        command_sender,
    })
    .await?;

    if let Exit::Install(installer) = exit {
        tracing::info!("instalando a atualização");
        if let Err(error) = launch_installer(&installer) {
            // Sem isto, o programa só sumiria da tela.
            let _ = Command::new(std::env::current_exe()?.with_file_name(UI_EXE)).spawn();
            return Err(error).context("o instalador não iniciou");
        }
    }
    Ok(())
}

/// Para testes, que fazem o papel do navegador.
fn print_login_url(url: &str) -> std::io::Result<()> {
    use std::io::Write;
    writeln!(std::io::stdout(), "{url}")
}

async fn print_stats(mut meter: ResourceMeter) {
    use std::io::Write;
    loop {
        sleep(Duration::from_secs(1)).await;
        if let Ok(usage) = meter.sample() {
            // `println!` entraria em panic se quem lê a saída já tiver fechado.
            let _ = writeln!(
                std::io::stdout(),
                "private_mb={:.2} cpu_ms_per_s={:.2}",
                usage.private_bytes as f64 / (1024.0 * 1024.0),
                usage.cpu_ms_per_s
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> anyhow::Result<Args> {
        Args::parse(args.iter().map(ToString::to_string))
    }

    #[test]
    fn arguments() {
        let args = parse(&["--no-tray", "--print-stats", "--seconds", "5"]).unwrap();
        assert!(args.no_tray && args.print_stats);
        assert_eq!(args.seconds, Some(5));
        let args = parse(&["--profile", "teste-1", "--no-tray"]).unwrap();
        assert_eq!(args.profile.as_deref(), Some("teste-1"));
        for bad in [
            &["--x"][..],
            &["--seconds"],
            &["--game-launch-priority", "x"],
            &["--seconds", "a"],
            &["--profile", r"..\x"],
        ] {
            assert!(parse(bad).is_err(), "{bad:?}");
        }
    }
}
