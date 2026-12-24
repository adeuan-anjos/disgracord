//! `disgracord-screen.exe`: compartilhar e assistir, a pedido do daemon, e
//! ferramentas para listar fontes, medir e testar.

mod session;

use anyhow::{Context, Result};
use clap::{Args, Parser, Subcommand};
use disgracord_screen::bench::{self, BenchConfig, Synthetic};
use disgracord_screen::{DEFAULT_BITRATE, ShareConfig, SourceId};
use serde_json::json;
use tracing::Level;
use tracing_subscriber::EnvFilter;
use tracing_subscriber::filter::filter_fn;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;

#[derive(Parser)]
#[command(about = "Compartilhamento de tela do Disgraçord")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Lista monitores, janelas e placas de vídeo em JSON.
    List,
    /// Compartilha uma tela ou janela. Configuração e comandos vêm do daemon pela
    /// entrada padrão.
    Share,
    /// Mostra a tela de uma pessoa em uma janela, do mesmo jeito.
    Watch,
    /// Mede captura, codificação e decodificação, sem mostrar nada.
    Bench(TestArgs),
    /// O mesmo que `bench`, exibindo o resultado na janela de quem assiste.
    Loopback(TestArgs),
    /// Janela animada de teste (aberta por `--synthetic`).
    #[command(hide = true)]
    Synthetic {
        #[arg(long)]
        adapter: Option<u32>,
        #[arg(long, default_value_t = 0)]
        load: u32,
        #[arg(long, default_value_t = 0)]
        source_fps: u32,
    },
}

#[derive(Args)]
struct TestArgs {
    /// Identificador mostrado por `list`.
    #[arg(long, required_unless_present = "synthetic")]
    source: Option<SourceId>,
    /// Usa uma janela animada própria como fonte.
    #[arg(long, conflicts_with = "source")]
    synthetic: bool,
    /// Com `--synthetic`: iterações por pixel para ocupar a GPU.
    #[arg(long, default_value_t = 0)]
    load: u32,
    /// Com `--synthetic`: quadros por segundo do conteúdo, como um jogo lento (0 = máximo).
    #[arg(long, default_value_t = 0)]
    source_fps: u32,
    /// Índice da placa de vídeo; sem isto, a do monitor da fonte.
    #[arg(long)]
    adapter: Option<u32>,
    #[arg(long, default_value_t = 20, value_parser = clap::value_parser!(u32).range(1..))]
    seconds: u32,
    #[arg(long, default_value_t = DEFAULT_BITRATE)]
    bitrate: u32,
    /// Muda para esta taxa na metade do teste.
    #[arg(long)]
    bitrate_step: Option<u32>,
    /// Segundos entre pedidos de quadro-chave (0 = nenhum).
    #[arg(long, default_value_t = 5)]
    keyframe_every: u32,
    /// Com `loopback`: perde um quadro a cada tantos, para ver a recuperação.
    #[arg(long, default_value_t = 0)]
    lose_every: u32,
    /// Captura em HDR mesmo num monitor SDR.
    #[arg(long)]
    force_hdr: bool,
}

fn main() -> Result<()> {
    let command = Cli::parse().command;
    init_logging(matches!(command, Command::Share | Command::Watch));
    disgracord_screen::enable_dpi_awareness();
    match command {
        Command::Share => session::share(),
        Command::Watch => session::watch(),
        Command::List => {
            let output = json!({
                "sources": disgracord_screen::list_sources()?,
                "adapters": disgracord_screen::adapters()?,
            });
            println!("{output}");
            // Não espera threads de miniatura presas em janelas travadas.
            std::process::exit(0);
        }
        Command::Bench(args) => test(&args, false),
        Command::Loopback(args) => test(&args, true),
        Command::Synthetic {
            adapter,
            load,
            source_fps,
        } => disgracord_screen::run_synthetic(adapter, load, source_fps),
    }
}

/// Pela saída de erro, que o daemon guarda em `screen.log`.
///
/// Os mesmos limites do daemon: o `str0m` cita endereços e linhas do SDP nos
/// avisos, e a mensagem de um panic pode conter dados.
fn init_logging(helper: bool) {
    let requested = EnvFilter::try_from_default_env().unwrap_or_else(|_| {
        EnvFilter::new(if helper {
            "warn,disgracord_net=info,disgracord_screen=info"
        } else {
            "error"
        })
    });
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
    tracing_subscriber::registry()
        .with(requested)
        .with(redact)
        .with(
            tracing_subscriber::fmt::layer()
                .with_ansi(!helper)
                .with_writer(std::io::stderr),
        )
        .init();
    if helper {
        std::panic::set_hook(Box::new(|info| {
            let location = info.location().map(ToString::to_string);
            tracing::error!(location, "panic");
        }));
    }
}

fn test(args: &TestArgs, show: bool) -> Result<()> {
    disgracord_screen::disable_power_throttling();
    let synthetic = args
        .synthetic
        .then(|| Synthetic::spawn(args.adapter, args.load, args.source_fps))
        .transpose()?;
    let source = synthetic
        .as_ref()
        .map(|window| window.id)
        .or(args.source)
        .context("informe --source ou --synthetic")?;
    let mut share = ShareConfig::new(source);
    share.adapter = args.adapter;
    share.bitrate = args.bitrate;
    share.force_hdr = args.force_hdr;
    let report = bench::run(&BenchConfig {
        share,
        seconds: args.seconds,
        keyframe_every: args.keyframe_every,
        bitrate_step: args.bitrate_step,
        lose_every: args.lose_every,
        show,
    })?;
    println!("{}", serde_json::to_string_pretty(&report)?);
    Ok(())
}
