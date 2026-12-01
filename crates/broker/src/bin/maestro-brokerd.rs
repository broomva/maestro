//! `maestro-brokerd` — SQLite-WAL atomic quota & slot lease broker daemon (Wave 3, BRO-4286).

use anyhow::Result;
use clap::Parser;
use maestro_broker::{SqliteLeaseBroker, serve_tcp, serve_unix};
use std::net::SocketAddr;
use std::path::PathBuf;
use tokio_util::sync::CancellationToken;

#[derive(Debug, Parser)]
#[command(name = "maestro-brokerd", about = "SQLite-WAL atomic slot and quota lease broker for Maestro swarms")]
struct Args {
    /// SQLite-WAL database file path.
    #[arg(long, default_value = "~/.broomva/state/broker.db")]
    db: String,
    /// Unix domain socket path to listen on (`none` to disable).
    #[arg(long, default_value = "~/.broomva/state/broker.sock")]
    socket: String,
    /// Optional TCP bind address (e.g. `127.0.0.1:4190`).
    #[arg(long)]
    tcp: Option<SocketAddr>,
    /// Seed default Phase A 20-slot pools (Mac 6 + NUC 2 + VPS 2 + gcp-1 5 + gcp-2 5, payg_api $0.00) if DB is empty.
    #[arg(long, default_value_t = true)]
    seed_phase_a: bool,
}

fn expand_tilde(raw: &str) -> PathBuf {
    if let Some(rest) = raw.strip_prefix("~/")
        && let Ok(home) = std::env::var("HOME")
    {
        return PathBuf::from(home).join(rest);
    }
    PathBuf::from(raw)
}

#[tokio::main]
async fn main() -> Result<()> {
    let args = Args::parse();
    let db_path = expand_tilde(&args.db);
    let broker = SqliteLeaseBroker::open(&db_path)?;
    if args.seed_phase_a {
        broker.seed_phase_a_if_empty()?;
    }

    let cancel = CancellationToken::new();
    let sig_cancel = cancel.clone();
    tokio::spawn(async move {
        let _ = tokio::signal::ctrl_c().await;
        sig_cancel.cancel();
    });

    let use_socket = args.socket.trim() != "none" && !args.socket.trim().is_empty();
    match (use_socket, args.tcp) {
        (true, Some(tcp)) => {
            let sock = expand_tilde(&args.socket);
            let b1 = broker.clone();
            let c1 = cancel.clone();
            let c2 = cancel.clone();
            tokio::try_join!(async move { serve_unix(b1, sock, c1).await }, async move {
                serve_tcp(broker, tcp, c2).await.map(|_| ())
            },)?;
        }
        (true, None) => {
            let sock = expand_tilde(&args.socket);
            serve_unix(broker, sock, cancel).await?;
        }
        (false, Some(tcp)) => {
            serve_tcp(broker, tcp, cancel).await?;
        }
        (false, None) => {
            anyhow::bail!("at least one of --socket or --tcp must be enabled");
        }
    }
    Ok(())
}
