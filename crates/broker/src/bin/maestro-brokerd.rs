//! `maestro-brokerd` — SQLite-WAL atomic quota & slot lease broker daemon (Wave 3, BRO-4286).

use anyhow::Result;
use clap::Parser;
use maestro_broker::store::default_local_host;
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
    /// Optional TCP bind address (loopback allowed without auth; non-loopback requires --auth-token).
    #[arg(long)]
    tcp: Option<SocketAddr>,
    /// Bearer token required on HTTP routes when binding a TCP listener.
    #[arg(long, env = "MAESTRO_BROKER_TOKEN")]
    auth_token: Option<String>,
    /// Logical host name for this broker instance (used to scope local PGID orphan reaping).
    #[arg(long)]
    host: Option<String>,
    /// Seed default Phase A 20-slot pools if DB is empty (enabled by default; pass --no-seed-phase-a to disable).
    #[arg(long = "seed-phase-a", default_value_t = false)]
    seed_phase_a: bool,
    /// Disable automatic Phase A 20-slot seeding when DB is empty.
    #[arg(long = "no-seed-phase-a", conflicts_with = "seed_phase_a", default_value_t = false)]
    no_seed_phase_a: bool,
    /// Unlock Phase B `payg_api` pools (default: Phase A `$0.00` lock is startup-immutable).
    #[arg(long = "allow-payg-phase-b", default_value_t = false)]
    allow_payg_phase_b: bool,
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
    let phase_a_lock = !args.allow_payg_phase_b;
    let host = args.host.unwrap_or_else(default_local_host);
    let broker = SqliteLeaseBroker::open_with_options(&db_path, phase_a_lock, host)?;
    let _ = args.seed_phase_a;
    if !args.no_seed_phase_a {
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
            let tok = args.auth_token.clone();
            tokio::try_join!(async move { serve_unix(b1, sock, c1).await }, async move {
                serve_tcp(broker, tcp, tok, c2).await.map(|_| ())
            },)?;
        }
        (true, None) => {
            let sock = expand_tilde(&args.socket);
            serve_unix(broker, sock, cancel).await?;
        }
        (false, Some(tcp)) => {
            serve_tcp(broker, tcp, args.auth_token, cancel).await?;
        }
        (false, None) => {
            anyhow::bail!("at least one of --socket or --tcp must be enabled");
        }
    }
    Ok(())
}
