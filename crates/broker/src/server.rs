//! Axum HTTP-over-UDS (and loopback TCP) server for `maestro-brokerd`.

use crate::store::{ExtendedBrokerError, ExtendedReserveRequest, PoolConfig, ReleaseMetrics, SqliteLeaseBroker};
use axum::extract::State;
use axum::http::StatusCode;
use axum::routing::{get, post};
use axum::{Json, Router};
use maestro_flow::store::LeaseBroker;
use serde::Deserialize;
use serde_json::{Value, json};
use std::net::SocketAddr;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use tokio::net::{TcpListener, UnixListener};
use tokio_util::sync::CancellationToken;

#[derive(Debug, Clone)]
pub struct BrokerServerConfig {
    pub db_path: PathBuf,
    pub socket_path: Option<PathBuf>,
    pub tcp_addr: Option<SocketAddr>,
    pub seed_phase_a: bool,
}

#[derive(Debug, Deserialize)]
struct HeartbeatBody {
    lease_id: String,
    lease_epoch: u64,
    #[serde(default)]
    ttl_secs: u64,
}

#[derive(Debug, Deserialize)]
struct ReleaseBody {
    lease_id: String,
    lease_epoch: u64,
    #[serde(default)]
    tokens_in: u64,
    #[serde(default)]
    tokens_out: u64,
    #[serde(default)]
    cost_usd: f64,
}

#[derive(Debug, Deserialize)]
struct VerifyBody {
    lease_id: String,
    lease_epoch: u64,
}

#[derive(Debug, Deserialize)]
struct Feedback429Body {
    pool: String,
    #[serde(default = "default_retry_after")]
    retry_after_secs: u64,
}

fn default_retry_after() -> u64 {
    60
}

fn err_response(e: ExtendedBrokerError) -> (StatusCode, Json<Value>) {
    let status = match &e {
        ExtendedBrokerError::Invalid { .. } => StatusCode::BAD_REQUEST,
        ExtendedBrokerError::UnknownPool { .. } | ExtendedBrokerError::UnknownLease { .. } => StatusCode::NOT_FOUND,
        ExtendedBrokerError::Storage { .. } => StatusCode::INTERNAL_SERVER_ERROR,
        _ => StatusCode::CONFLICT,
    };
    (status, Json(json!({ "ok": false, "code": e.code(), "reason": e.to_string() })))
}

async fn health(State(broker): State<SqliteLeaseBroker>) -> (StatusCode, Json<Value>) {
    match broker.status() {
        Ok(st) => (
            StatusCode::OK,
            Json(json!({
                "ok": true,
                "paused": st.paused,
                "draining": st.draining,
                "total_slots": st.total_slots,
                "active_leases": st.active_leases_count,
                "payg_api_usd": st.payg_api_usd,
            })),
        ),
        Err(e) => err_response(e),
    }
}

async fn status(State(broker): State<SqliteLeaseBroker>) -> (StatusCode, Json<Value>) {
    match broker.status() {
        Ok(st) => (StatusCode::OK, Json(serde_json::to_value(st).unwrap_or_else(|_| json!({"ok": false})))),
        Err(e) => err_response(e),
    }
}

async fn upsert_pool(
    State(broker): State<SqliteLeaseBroker>,
    Json(cfg): Json<PoolConfig>,
) -> (StatusCode, Json<Value>) {
    match broker.upsert_pool(&cfg) {
        Ok(()) => (StatusCode::OK, Json(json!({ "ok": true, "pool": cfg.pool }))),
        Err(e) => err_response(e),
    }
}

async fn reserve(
    State(broker): State<SqliteLeaseBroker>,
    Json(req): Json<ExtendedReserveRequest>,
) -> (StatusCode, Json<Value>) {
    match broker.reserve_ext(req) {
        Ok(grant) => (
            StatusCode::OK,
            Json(json!({
                "ok": true,
                "lease_id": grant.lease_id,
                "pool": grant.pool,
                "holder": grant.holder,
                "lease_epoch": grant.lease_epoch,
                "expires_at_unix_ms": grant.expires_at_unix_ms,
            })),
        ),
        Err(e) => err_response(e),
    }
}

async fn heartbeat(
    State(broker): State<SqliteLeaseBroker>,
    Json(body): Json<HeartbeatBody>,
) -> (StatusCode, Json<Value>) {
    match broker.heartbeat_ext(&body.lease_id, body.lease_epoch, body.ttl_secs) {
        Ok(grant) => (
            StatusCode::OK,
            Json(json!({
                "ok": true,
                "lease_id": grant.lease_id,
                "pool": grant.pool,
                "holder": grant.holder,
                "lease_epoch": grant.lease_epoch,
                "expires_at_unix_ms": grant.expires_at_unix_ms,
            })),
        ),
        Err(e) => err_response(e),
    }
}

async fn release(State(broker): State<SqliteLeaseBroker>, Json(body): Json<ReleaseBody>) -> (StatusCode, Json<Value>) {
    let metrics = ReleaseMetrics { tokens_in: body.tokens_in, tokens_out: body.tokens_out, cost_usd: body.cost_usd };
    match broker.release_ext(&body.lease_id, body.lease_epoch, metrics) {
        Ok(()) => (StatusCode::OK, Json(json!({ "ok": true, "lease_id": body.lease_id }))),
        Err(e) => err_response(e),
    }
}

async fn verify(State(broker): State<SqliteLeaseBroker>, Json(body): Json<VerifyBody>) -> (StatusCode, Json<Value>) {
    let active = broker.is_active(&body.lease_id, body.lease_epoch);
    (StatusCode::OK, Json(json!({ "ok": true, "active": active })))
}

async fn feedback_429(
    State(broker): State<SqliteLeaseBroker>,
    Json(body): Json<Feedback429Body>,
) -> (StatusCode, Json<Value>) {
    match broker.record_429(&body.pool, body.retry_after_secs) {
        Ok(ps) => (StatusCode::OK, Json(json!({ "ok": true, "pool": ps }))),
        Err(e) => err_response(e),
    }
}

async fn pause_swarm(State(broker): State<SqliteLeaseBroker>) -> (StatusCode, Json<Value>) {
    match broker.pause_swarm() {
        Ok(()) => (StatusCode::OK, Json(json!({ "ok": true, "paused": true }))),
        Err(e) => err_response(e),
    }
}

async fn resume_swarm(State(broker): State<SqliteLeaseBroker>) -> (StatusCode, Json<Value>) {
    match broker.resume_swarm() {
        Ok(()) => (StatusCode::OK, Json(json!({ "ok": true, "paused": false, "draining": false }))),
        Err(e) => err_response(e),
    }
}

async fn drain_wave(State(broker): State<SqliteLeaseBroker>) -> (StatusCode, Json<Value>) {
    match broker.drain_wave() {
        Ok(()) => (StatusCode::OK, Json(json!({ "ok": true, "draining": true }))),
        Err(e) => err_response(e),
    }
}

async fn kill_orphans(State(broker): State<SqliteLeaseBroker>) -> (StatusCode, Json<Value>) {
    match broker.kill_orphans() {
        Ok(res) => (StatusCode::OK, Json(json!({ "ok": true, "reaped": res }))),
        Err(e) => err_response(e),
    }
}

pub fn router(broker: SqliteLeaseBroker) -> Router {
    Router::new()
        .route("/v1/health", get(health))
        .route("/v1/status", get(status))
        .route("/v1/pools", post(upsert_pool))
        .route("/v1/reserve", post(reserve))
        .route("/v1/heartbeat", post(heartbeat))
        .route("/v1/release", post(release))
        .route("/v1/verify", post(verify))
        .route("/v1/feedback/429", post(feedback_429))
        .route("/v1/control/pause-swarm", post(pause_swarm))
        .route("/v1/control/resume-swarm", post(resume_swarm))
        .route("/v1/control/drain-wave", post(drain_wave))
        .route("/v1/control/kill-orphans", post(kill_orphans))
        .with_state(broker)
}

/// Serves `maestro-brokerd` over a Unix Domain Socket (mode `0600`).
pub async fn serve_unix(
    broker: SqliteLeaseBroker,
    socket_path: PathBuf,
    cancel: CancellationToken,
) -> anyhow::Result<()> {
    if let Some(parent) = socket_path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }
    if socket_path.exists() {
        let _ = std::fs::remove_file(&socket_path);
    }
    let listener = UnixListener::bind(&socket_path)?;
    std::fs::set_permissions(&socket_path, std::fs::Permissions::from_mode(0o600))?;
    let app = router(broker);
    axum::serve(listener, app).with_graceful_shutdown(cancel.cancelled_owned()).await?;
    let _ = std::fs::remove_file(&socket_path);
    Ok(())
}

/// Serves `maestro-brokerd` over TCP (loopback or tailnet address).
pub async fn serve_tcp(
    broker: SqliteLeaseBroker,
    addr: SocketAddr,
    cancel: CancellationToken,
) -> anyhow::Result<SocketAddr> {
    let listener = TcpListener::bind(addr).await?;
    let bound = listener.local_addr()?;
    let app = router(broker);
    axum::serve(listener, app).with_graceful_shutdown(cancel.cancelled_owned()).await?;
    Ok(bound)
}
