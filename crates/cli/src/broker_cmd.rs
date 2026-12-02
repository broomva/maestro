//! `maestro broker` CLI subcommands (Wave 3, `BRO-4286`).

use anyhow::{Result, bail};
use clap::Subcommand;
use serde_json::{Value, json};

#[derive(Subcommand)]
pub enum BrokerCommand {
    /// Inspect live broker status, pool capacities, active leases, and spend telemetry.
    Status,
    /// Atomically reserve a slot lease (explicit --pool OR vendor-normalized tier failover).
    Reserve {
        #[arg(long)]
        pool: Option<String>,
        #[arg(long = "min-tier")]
        min_tier: Option<String>,
        #[arg(long = "exclude-vendor")]
        exclude_vendors: Vec<String>,
        #[arg(long)]
        holder: String,
        #[arg(long = "ttl-secs", default_value_t = 90)]
        ttl_secs: u64,
        #[arg(long = "worker-pgid")]
        worker_pgid: Option<u32>,
        #[arg(long = "worker-host")]
        worker_host: Option<String>,
        #[arg(long = "est-cost-usd", default_value_t = 0.0)]
        est_cost_usd: f64,
    },
    /// Renew an active lease and advance its monotonic lease_epoch.
    Heartbeat {
        #[arg(long = "lease-id")]
        lease_id: String,
        #[arg(long = "lease-epoch")]
        lease_epoch: u64,
        #[arg(long = "ttl-secs", default_value_t = 90)]
        ttl_secs: u64,
    },
    /// Release an active lease and record token/USD usage telemetry.
    Release {
        #[arg(long = "lease-id")]
        lease_id: String,
        #[arg(long = "lease-epoch")]
        lease_epoch: u64,
        #[arg(long = "tokens-in", default_value_t = 0)]
        tokens_in: u64,
        #[arg(long = "tokens-out", default_value_t = 0)]
        tokens_out: u64,
        #[arg(long = "cost-usd", default_value_t = 0.0)]
        cost_usd: f64,
    },
    /// Verify whether (lease_id, lease_epoch) is still active and unrevoked.
    Verify {
        #[arg(long = "lease-id")]
        lease_id: String,
        #[arg(long = "lease-epoch")]
        lease_epoch: u64,
    },
    /// Record an upstream 429 rate-limit feedback event (AIMD decrease + cooldown).
    #[command(name = "feedback-429")]
    Feedback429 {
        #[arg(long)]
        pool: String,
        #[arg(long = "retry-after-secs", default_value_t = 60)]
        retry_after_secs: u64,
    },
    /// War-Room control: halt all new slot admissions immediately.
    #[command(name = "pause-swarm")]
    PauseSwarm,
    /// War-Room control: resume slot admissions after pause or drain.
    #[command(name = "resume-swarm")]
    ResumeSwarm,
    /// War-Room control: stop admitting new work while active leases drain cleanly.
    #[command(name = "drain-wave")]
    DrainWave,
    /// War-Room control: reap expired or dead-PGID orphan leases immediately.
    #[command(name = "kill-orphans")]
    KillOrphans,
}

pub fn run(as_json: bool, url: Option<&str>, cmd: &BrokerCommand) -> Result<()> {
    let broker_url = url
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(maestro_broker::client::default_broker_url);

    let (method, path, body): (&str, &str, Option<Value>) = match cmd {
        BrokerCommand::Status => ("GET", "/v1/status", None),
        BrokerCommand::Reserve {
            pool,
            min_tier,
            exclude_vendors,
            holder,
            ttl_secs,
            worker_pgid,
            worker_host,
            est_cost_usd,
        } => (
            "POST",
            "/v1/reserve",
            Some(json!({
                "pool": pool,
                "min_tier": min_tier,
                "exclude_vendors": exclude_vendors,
                "holder": holder,
                "ttl_secs": ttl_secs,
                "worker_pgid": worker_pgid,
                "worker_host": worker_host,
                "est_cost_usd": est_cost_usd,
            })),
        ),
        BrokerCommand::Heartbeat { lease_id, lease_epoch, ttl_secs } => (
            "POST",
            "/v1/heartbeat",
            Some(json!({ "lease_id": lease_id, "lease_epoch": lease_epoch, "ttl_secs": ttl_secs })),
        ),
        BrokerCommand::Release { lease_id, lease_epoch, tokens_in, tokens_out, cost_usd } => (
            "POST",
            "/v1/release",
            Some(json!({
                "lease_id": lease_id,
                "lease_epoch": lease_epoch,
                "tokens_in": tokens_in,
                "tokens_out": tokens_out,
                "cost_usd": cost_usd,
            })),
        ),
        BrokerCommand::Verify { lease_id, lease_epoch } => {
            ("POST", "/v1/verify", Some(json!({ "lease_id": lease_id, "lease_epoch": lease_epoch })))
        }
        BrokerCommand::Feedback429 { pool, retry_after_secs } => {
            ("POST", "/v1/feedback/429", Some(json!({ "pool": pool, "retry_after_secs": retry_after_secs })))
        }
        BrokerCommand::PauseSwarm => ("POST", "/v1/control/pause-swarm", None),
        BrokerCommand::ResumeSwarm => ("POST", "/v1/control/resume-swarm", None),
        BrokerCommand::DrainWave => ("POST", "/v1/control/drain-wave", None),
        BrokerCommand::KillOrphans => ("POST", "/v1/control/kill-orphans", None),
    };

    let (status, val) = maestro_broker::client::request_json(&broker_url, method, path, body.as_ref())
        .map_err(|e| anyhow::anyhow!(e))?;
    if as_json {
        println!("{}", serde_json::to_string_pretty(&val)?);
    } else {
        println!("{}", serde_json::to_string(&val)?);
    }
    if !(200..300).contains(&status) || val.get("ok") == Some(&Value::Bool(false)) {
        let code = val.get("code").and_then(Value::as_str).unwrap_or("broker_refused");
        let reason = val.get("reason").and_then(Value::as_str).unwrap_or("broker request failed");
        bail!("{code}: {reason}");
    }
    Ok(())
}
