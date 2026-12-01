//! Axum HTTP-over-UDS (and loopback/authenticated TCP) server for `maestro-brokerd`.

use crate::store::{ExtendedBrokerError, ExtendedReserveRequest, PoolConfig, ReleaseMetrics, SqliteLeaseBroker};
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::routing::{get, post};
use axum::{Json, Router};
use maestro_flow::store::LeaseBroker;
use serde::Deserialize;
use serde_json::{Value, json};
use std::net::SocketAddr;
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::os::unix::net::UnixStream as StdUnixStream;
use std::path::PathBuf;
use std::sync::Arc;
use tokio::net::{TcpListener, UnixListener};
use tokio_util::sync::CancellationToken;

#[derive(Debug, Clone)]
pub struct BrokerServerConfig {
    pub db_path: PathBuf,
    pub socket_path: Option<PathBuf>,
    pub tcp_addr: Option<SocketAddr>,
    pub auth_token: Option<String>,
    pub seed_phase_a: bool,
    pub phase_a_lock: bool,
}

#[derive(Clone)]
struct AppState {
    broker: SqliteLeaseBroker,
    auth_token: Option<Arc<String>>,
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

fn check_auth(state: &AppState, headers: &HeaderMap) -> Result<(), (StatusCode, Json<Value>)> {
    let Some(expected) = state.auth_token.as_deref() else {
        return Ok(());
    };
    let provided = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "));
    let ok = provided.is_some_and(|p| constant_time_eq(p.as_bytes(), expected.as_bytes()));
    if ok {
        Ok(())
    } else {
        Err((
            StatusCode::UNAUTHORIZED,
            Json(json!({ "ok": false, "code": "unauthorized", "reason": "missing or invalid Bearer auth token" })),
        ))
    }
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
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

async fn run_blocking<T, F>(f: F) -> Result<T, ExtendedBrokerError>
where
    T: Send + 'static,
    F: FnOnce() -> Result<T, ExtendedBrokerError> + Send + 'static,
{
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|e| ExtendedBrokerError::Storage { detail: format!("blocking task join error: {e}") })?
}

async fn health(State(st): State<AppState>) -> (StatusCode, Json<Value>) {
    let broker = st.broker.clone();
    match run_blocking(move || broker.status()).await {
        Ok(s) => (
            StatusCode::OK,
            Json(json!({
                "ok": true,
                "paused": s.paused,
                "draining": s.draining,
                "phase_a_lock": s.phase_a_lock,
                "total_slots": s.total_slots,
                "active_leases": s.active_leases_count,
                "payg_api_usd": s.payg_api_usd,
            })),
        ),
        Err(e) => err_response(e),
    }
}

async fn status(State(st): State<AppState>, headers: HeaderMap) -> (StatusCode, Json<Value>) {
    if let Err(r) = check_auth(&st, &headers) {
        return r;
    }
    let broker = st.broker.clone();
    match run_blocking(move || broker.status()).await {
        Ok(s) => (StatusCode::OK, Json(serde_json::to_value(s).unwrap_or_else(|_| json!({"ok": false})))),
        Err(e) => err_response(e),
    }
}

async fn upsert_pool(
    State(st): State<AppState>,
    headers: HeaderMap,
    Json(cfg): Json<PoolConfig>,
) -> (StatusCode, Json<Value>) {
    if let Err(r) = check_auth(&st, &headers) {
        return r;
    }
    let broker = st.broker.clone();
    let pool_name = cfg.pool.clone();
    match run_blocking(move || broker.upsert_pool(&cfg)).await {
        Ok(()) => (StatusCode::OK, Json(json!({ "ok": true, "pool": pool_name }))),
        Err(e) => err_response(e),
    }
}

async fn reserve(
    State(st): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<ExtendedReserveRequest>,
) -> (StatusCode, Json<Value>) {
    if let Err(r) = check_auth(&st, &headers) {
        return r;
    }
    let broker = st.broker.clone();
    match run_blocking(move || broker.reserve_ext(req)).await {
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
    State(st): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<HeartbeatBody>,
) -> (StatusCode, Json<Value>) {
    if let Err(r) = check_auth(&st, &headers) {
        return r;
    }
    let broker = st.broker.clone();
    match run_blocking(move || broker.heartbeat_ext(&body.lease_id, body.lease_epoch, body.ttl_secs)).await {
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

async fn release(
    State(st): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<ReleaseBody>,
) -> (StatusCode, Json<Value>) {
    if let Err(r) = check_auth(&st, &headers) {
        return r;
    }
    let broker = st.broker.clone();
    let lease_id = body.lease_id.clone();
    let metrics = ReleaseMetrics { tokens_in: body.tokens_in, tokens_out: body.tokens_out, cost_usd: body.cost_usd };
    match run_blocking(move || broker.release_ext(&body.lease_id, body.lease_epoch, metrics)).await {
        Ok(()) => (StatusCode::OK, Json(json!({ "ok": true, "lease_id": lease_id }))),
        Err(e) => err_response(e),
    }
}

async fn verify(
    State(st): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<VerifyBody>,
) -> (StatusCode, Json<Value>) {
    if let Err(r) = check_auth(&st, &headers) {
        return r;
    }
    let broker = st.broker.clone();
    match run_blocking(move || Ok(broker.is_active(&body.lease_id, body.lease_epoch))).await {
        Ok(active) => (StatusCode::OK, Json(json!({ "ok": true, "active": active }))),
        Err(e) => err_response(e),
    }
}

async fn feedback_429(
    State(st): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<Feedback429Body>,
) -> (StatusCode, Json<Value>) {
    if let Err(r) = check_auth(&st, &headers) {
        return r;
    }
    let broker = st.broker.clone();
    match run_blocking(move || broker.record_429(&body.pool, body.retry_after_secs)).await {
        Ok(ps) => (StatusCode::OK, Json(json!({ "ok": true, "pool": ps }))),
        Err(e) => err_response(e),
    }
}

async fn pause_swarm(State(st): State<AppState>, headers: HeaderMap) -> (StatusCode, Json<Value>) {
    if let Err(r) = check_auth(&st, &headers) {
        return r;
    }
    let broker = st.broker.clone();
    match run_blocking(move || broker.pause_swarm()).await {
        Ok(()) => (StatusCode::OK, Json(json!({ "ok": true, "paused": true }))),
        Err(e) => err_response(e),
    }
}

async fn resume_swarm(State(st): State<AppState>, headers: HeaderMap) -> (StatusCode, Json<Value>) {
    if let Err(r) = check_auth(&st, &headers) {
        return r;
    }
    let broker = st.broker.clone();
    match run_blocking(move || broker.resume_swarm()).await {
        Ok(()) => (StatusCode::OK, Json(json!({ "ok": true, "paused": false, "draining": false }))),
        Err(e) => err_response(e),
    }
}

async fn drain_wave(State(st): State<AppState>, headers: HeaderMap) -> (StatusCode, Json<Value>) {
    if let Err(r) = check_auth(&st, &headers) {
        return r;
    }
    let broker = st.broker.clone();
    match run_blocking(move || broker.drain_wave()).await {
        Ok(()) => (StatusCode::OK, Json(json!({ "ok": true, "draining": true }))),
        Err(e) => err_response(e),
    }
}

async fn kill_orphans(State(st): State<AppState>, headers: HeaderMap) -> (StatusCode, Json<Value>) {
    if let Err(r) = check_auth(&st, &headers) {
        return r;
    }
    let broker = st.broker.clone();
    match run_blocking(move || broker.kill_orphans()).await {
        Ok(res) => (StatusCode::OK, Json(json!({ "ok": true, "reaped": res }))),
        Err(e) => err_response(e),
    }
}

pub fn router(broker: SqliteLeaseBroker) -> Router {
    router_with_auth(broker, None)
}

pub fn router_with_auth(broker: SqliteLeaseBroker, auth_token: Option<String>) -> Router {
    let state = AppState { broker, auth_token: auth_token.map(Arc::new) };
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
        .with_state(state)
}

/// Serves `maestro-brokerd` over a Unix Domain Socket (owner-only `0600` socket inside `0700` dir).
/// Refuses to delete non-socket paths (e.g. a DB file) or replace an actively listening daemon.
pub async fn serve_unix(
    broker: SqliteLeaseBroker,
    socket_path: PathBuf,
    cancel: CancellationToken,
) -> anyhow::Result<()> {
    if let Some(parent) = socket_path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
        let _ = std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700));
    }
    if let Ok(meta) = std::fs::symlink_metadata(&socket_path) {
        if !meta.file_type().is_socket() {
            anyhow::bail!(
                "refusing to remove non-socket path {} (must point to a Unix domain socket)",
                socket_path.display()
            );
        }
        if StdUnixStream::connect(&socket_path).is_ok() {
            anyhow::bail!("another maestro-brokerd is already listening on {}", socket_path.display());
        }
        std::fs::remove_file(&socket_path)?;
    }
    let listener = UnixListener::bind(&socket_path)?;
    std::fs::set_permissions(&socket_path, std::fs::Permissions::from_mode(0o600))?;
    let app = router(broker);
    axum::serve(listener, app).with_graceful_shutdown(cancel.cancelled_owned()).await?;
    let _ = std::fs::remove_file(&socket_path);
    Ok(())
}

/// Serves `maestro-brokerd` over TCP. Refuses non-loopback binds unless `auth_token` is provided.
pub async fn serve_tcp(
    broker: SqliteLeaseBroker,
    addr: SocketAddr,
    auth_token: Option<String>,
    cancel: CancellationToken,
) -> anyhow::Result<SocketAddr> {
    let token = auth_token.filter(|t| !t.trim().is_empty());
    if !addr.ip().is_loopback() && token.is_none() {
        anyhow::bail!("refusing unauthenticated non-loopback TCP bind on {addr}: provide --auth-token");
    }
    let listener = TcpListener::bind(addr).await?;
    let bound = listener.local_addr()?;
    let app = router_with_auth(broker, token);
    axum::serve(listener, app).with_graceful_shutdown(cancel.cancelled_owned()).await?;
    Ok(bound)
}
