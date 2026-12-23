//! `disgracord-probe`: valida o caminho `str0m` ↔ Cloudflare Realtime SFU (Fase 0a).

use std::time::Duration;

use anyhow::{Context, Result, bail};
use clap::{Args, Parser, Subcommand};
use disgracord_net::sfu_client::{Credentials, Secret, SfuClient};
use disgracord_net::voice_client::{self, VoiceCommand, VoiceStatus, WsState};
use disgracord_protocol::PROTOCOL_VERSION;
use tokio::sync::{mpsc, watch};
use tokio::time::{Instant, MissedTickBehavior, interval_at, sleep_until};
use tracing::Level;
use tracing_subscriber::EnvFilter;
use tracing_subscriber::filter::filter_fn;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;

const REPORT_INTERVAL: Duration = Duration::from_secs(2);

#[derive(Parser)]
#[command(version, about = "Prova de fogo WebRTC do Disgraçord")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Args)]
struct Server {
    /// URL do Worker (https, ou http em localhost)
    #[arg(long, env = "DISGRACORD_SERVER")]
    server: String,
}

#[derive(Args)]
struct Auth {
    #[command(flatten)]
    server: Server,
    /// Prefira a variável de ambiente: argumentos ficam no histórico do shell
    #[arg(long, env = "DISGRACORD_TOKEN", hide_env_values = true)]
    token: String,
}

#[derive(Subcommand)]
enum Command {
    /// Cria o primeiro admin e imprime `user_id` e `token`
    Bootstrap {
        #[command(flatten)]
        server: Server,
        #[arg(long, env = "DISGRACORD_BOOTSTRAP_SECRET", hide_env_values = true)]
        secret: String,
        #[arg(long)]
        name: String,
    },
    /// Gera um convite de uso único (admin)
    Invite {
        #[command(flatten)]
        auth: Auth,
        #[arg(long, default_value_t = 86_400)]
        ttl_seconds: u64,
    },
    /// Resgata um convite e imprime `user_id` e `token`
    Redeem {
        #[command(flatten)]
        server: Server,
        #[arg(long)]
        code: String,
        #[arg(long)]
        name: String,
    },
    /// Entra na sala de voz e reporta métricas a cada 2 segundos
    Join(JoinArgs),
}

/// Os tempos são contados em segundos desde o início.
#[derive(Args)]
struct JoinArgs {
    #[command(flatten)]
    auth: Auth,
    #[arg(long)]
    start_muted: bool,
    #[arg(long, value_name = "SECS")]
    mute_at: Option<u64>,
    #[arg(long, value_name = "SECS")]
    unmute_at: Option<u64>,
    /// Derruba só o WebSocket; o áudio deve continuar
    #[arg(long, value_name = "SECS")]
    drop_ws_at: Option<u64>,
    /// Destrói e recria a sessão SFU
    #[arg(long, value_name = "SECS")]
    reconnect_sfu_at: Option<u64>,
    /// Sem isto, roda até Ctrl+C
    #[arg(long, value_name = "SECS")]
    duration: Option<u64>,
}

#[tokio::main]
async fn main() -> Result<()> {
    init_logging();

    match Cli::parse().command {
        Command::Bootstrap {
            server,
            secret,
            name,
        } => {
            let client = SfuClient::new(&server.server, None)?;
            print_credentials(&client.bootstrap(&Secret::new(secret), &name).await?);
        }
        Command::Invite { auth, ttl_seconds } => {
            let invite = auth.client()?.create_invite(ttl_seconds).await?;
            println!("code={}", invite.code.expose());
            println!("expires_at={}", invite.expires_at);
        }
        Command::Redeem { server, code, name } => {
            let client = SfuClient::new(&server.server, None)?;
            print_credentials(&client.redeem_invite(&Secret::new(code), &name).await?);
        }
        Command::Join(args) => join(args).await?,
    }
    Ok(())
}

/// `RUST_LOG` controla o nível, mas dependências param em `INFO`: em `TRACE` o
/// `tungstenite`, por exemplo, registra o handshake com o header `Authorization`.
fn init_logging() {
    let requested = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new("warn,disgracord_net=info"));
    let redact =
        filter_fn(|meta| *meta.level() <= Level::INFO || meta.target().starts_with("disgracord"));
    tracing_subscriber::registry()
        .with(requested)
        .with(redact)
        .with(tracing_subscriber::fmt::layer().with_writer(std::io::stderr))
        .init();
}

impl Auth {
    fn client(self) -> Result<SfuClient> {
        Ok(SfuClient::new(
            &self.server.server,
            Some(Secret::new(self.token)),
        )?)
    }
}

fn print_credentials(credentials: &Credentials) {
    println!("user_id={}", credentials.user_id);
    println!("token={}", credentials.token.expose());
}

/// Ações agendadas, em ordem cronológica.
fn schedule(args: &JoinArgs) -> Vec<(Duration, VoiceCommand)> {
    let mut actions: Vec<_> = [
        (args.mute_at, VoiceCommand::SetMuted(true)),
        (args.unmute_at, VoiceCommand::SetMuted(false)),
        (args.drop_ws_at, VoiceCommand::DropWebSocket),
        (args.reconnect_sfu_at, VoiceCommand::ReconnectSfu),
        (args.duration, VoiceCommand::Leave),
    ]
    .into_iter()
    .filter_map(|(at, command)| Some((Duration::from_secs(at?), command)))
    .collect();
    actions.sort_by_key(|(at, _)| *at);
    actions
}

async fn join(args: JoinArgs) -> Result<()> {
    let actions = schedule(&args);
    let client = args.auth.client()?;
    let health = client.health().await.context("servidor inacessível")?;
    if !health.ok || health.protocol_version != PROTOCOL_VERSION {
        tracing::warn!(
            servidor = health.protocol_version,
            cliente = PROTOCOL_VERSION,
            "versões de protocolo diferentes"
        );
    }

    let (commands, command_rx) = mpsc::channel(8);
    let (status_tx, status) = watch::channel(VoiceStatus::default());
    let mut voice = tokio::spawn(voice_client::run(
        client,
        args.start_muted,
        command_rx,
        status_tx,
    ));

    let start = Instant::now();
    let mut actions = actions.into_iter().peekable();
    let mut report = interval_at(start + REPORT_INTERVAL, REPORT_INTERVAL);
    report.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let mut ever_connected = false;

    let result = loop {
        let next_action = actions.peek().map(|(at, _)| start + *at);
        tokio::select! {
            result = &mut voice => break result,
            _ = report.tick() => {
                let status = status.borrow().clone();
                ever_connected |= status.stats.ice_connected;
                print_status(start.elapsed(), &status);
            }
            () = sleep_until(next_action.unwrap_or(start)), if next_action.is_some() => {
                if let Some((_, command)) = actions.next() {
                    println!("[{:>6.1}s] ação: {command:?}", start.elapsed().as_secs_f32());
                    // Se a chamada já terminou, o select acima devolve o motivo.
                    let _ = commands.send(command).await;
                }
            }
            signal = tokio::signal::ctrl_c() => {
                signal.context("não foi possível escutar Ctrl+C")?;
                let _ = commands.send(VoiceCommand::Leave).await;
            }
        }
    };
    let status = status.borrow().clone();
    print_status(start.elapsed(), &status);
    result.context("a task de voz falhou")??;

    // Só há envio depois de ICE + DTLS, então isto cobre execuções curtas.
    if !ever_connected && status.stats.tx_packets == 0 {
        bail!("a sessão WebRTC nunca conectou");
    }
    Ok(())
}

fn print_status(elapsed: Duration, status: &VoiceStatus) {
    let s = &status.stats;
    let ws = match status.ws_state {
        WsState::Connecting => "connecting",
        WsState::Connected => "connected",
        WsState::Reconnecting => "reconnecting",
    };
    println!(
        "[{:>6.1}s] ice={} muted={} tx_pkt={} tx_dtx={} rx_pkt={} rx_peers={} seq_gaps={} lost={} \
         late={} dtx_jumps={} reneg={} sfu_reconn={} ws_state={ws} ws_reconn={} rx_by_mid={:?}",
        elapsed.as_secs_f32(),
        if s.ice_connected { "up" } else { "down" },
        status.muted,
        s.tx_packets,
        s.tx_dtx_packets,
        s.rx_packets,
        status.rx_peers,
        s.seq_gaps,
        s.lost_packets,
        s.late_packets,
        s.dtx_jumps,
        s.renegotiations,
        s.sfu_reconnects,
        s.ws_reconnects,
        s.rx_by_mid,
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_is_valid_and_actions_are_sorted() {
        let cli = Cli::parse_from([
            "disgracord-probe",
            "join",
            "--server",
            "https://voz.example",
            "--token",
            "t",
            "--duration",
            "60",
            "--mute-at",
            "30",
            "--drop-ws-at",
            "10",
        ]);
        let Command::Join(args) = cli.command else {
            panic!("subcomando errado")
        };
        let order: Vec<_> = schedule(&args).into_iter().map(|(_, c)| c).collect();
        assert_eq!(
            order,
            [
                VoiceCommand::DropWebSocket,
                VoiceCommand::SetMuted(true),
                VoiceCommand::Leave
            ]
        );
    }
}
