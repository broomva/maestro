//! SQLite-WAL persistent atomic lease broker (`SqliteLeaseBroker`).

use maestro_flow::kernel::vendor_of;
use maestro_flow::store::{BrokerError, LeaseBroker, LeaseGrant, LeaseRequest};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};
use thiserror::Error;

/// Default lease TTL in seconds (Spec §5: 90 s TTL + monotonic `lease_epoch` revocation).
pub const DEFAULT_LEASE_TTL_SECS: u64 = 90;
/// Maximum allowed lease TTL in seconds.
pub const MAX_LEASE_TTL_SECS: u64 = 3600;
/// Hard serialized byte ceiling on `BrokerStatus` JSON (`<= 65,536 B`).
pub const MAX_STATUS_JSON_BYTES: usize = 65_536;
/// Number of consecutive clean releases (after cooldown expires) required to increment `aimd_cap`
/// by +1 up to `base_cap`.
const AIMD_RECOVERY_STREAK: u64 = 5;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BillingClass {
    SubscriptionOrIncluded,
    PaygApi,
}

impl BillingClass {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::SubscriptionOrIncluded => "subscription_or_included",
            Self::PaygApi => "payg_api",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "subscription_or_included" | "subscription" | "included" => Some(Self::SubscriptionOrIncluded),
            "payg_api" | "payg" => Some(Self::PaygApi),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PoolConfig {
    pub pool: String,
    pub vendor: String,
    pub tier: String,
    pub billing_class: BillingClass,
    pub cap: usize,
    /// Hard monthly USD ceiling for this pool (`0.0` for Phase A `payg_api` pools).
    pub monthly_usd_cap: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExtendedReserveRequest {
    /// Explicit target pool name; if `None`, performs vendor-normalized tier-preserving failover.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pool: Option<String>,
    /// Minimum capability tier (`T0`..`T3`) required when selecting via failover.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_tier: Option<String>,
    /// Canonical vendor names excluded from failover (e.g. for cross-vendor P20 reviews).
    #[serde(default)]
    pub exclude_vendors: Vec<String>,
    pub holder: String,
    #[serde(default = "default_ttl")]
    pub ttl_secs: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worker_pgid: Option<u32>,
    /// Hostname on which `worker_pgid` lives. `kill_orphans` ONLY checks OS PGID liveness when
    /// `worker_host == broker.local_host` so remote-host workers are never falsely reaped.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worker_host: Option<String>,
    #[serde(default)]
    pub est_cost_usd: f64,
}

fn default_ttl() -> u64 {
    DEFAULT_LEASE_TTL_SECS
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ReleaseMetrics {
    #[serde(default)]
    pub tokens_in: u64,
    #[serde(default)]
    pub tokens_out: u64,
    #[serde(default)]
    pub cost_usd: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PoolStatus {
    pub pool: String,
    pub vendor: String,
    pub tier: String,
    pub billing_class: BillingClass,
    pub base_cap: usize,
    pub aimd_cap: usize,
    pub active_leases: usize,
    pub cooldown_remaining_ms: u64,
    pub monthly_usd_cap: f64,
    pub spent_usd: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ActiveLeaseSummary {
    pub lease_id: String,
    pub pool: String,
    pub holder: String,
    pub lease_epoch: u64,
    pub expires_at_unix_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub worker_pgid: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub worker_host: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BrokerStatus {
    pub ok: bool,
    pub paused: bool,
    pub draining: bool,
    pub phase_a_lock: bool,
    pub local_host: String,
    pub total_slots: usize,
    pub active_leases_count: usize,
    pub total_reaped: u64,
    pub total_tokens_in: u64,
    pub total_tokens_out: u64,
    pub subscription_usd: f64,
    pub payg_api_usd: f64,
    pub pools: Vec<PoolStatus>,
    pub active_leases: Vec<ActiveLeaseSummary>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub active_leases_truncated: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KillOrphansResult {
    pub reaped_lease_ids: Vec<String>,
    pub reaped_pgids: Vec<u32>,
}

#[derive(Debug, Error)]
pub enum ExtendedBrokerError {
    #[error("swarm is paused; new admissions are halted")]
    SwarmPaused,
    #[error("wave is draining; new admissions are halted until active leases complete")]
    WaveDraining,
    #[error("unknown pool {pool:?}")]
    UnknownPool { pool: String },
    #[error("pool {pool:?} is full ({active}/{cap})")]
    PoolFull { pool: String, active: usize, cap: usize },
    #[error("pool {pool:?} is in 429 cooldown ({remaining_ms} ms remaining)")]
    Cooldown { pool: String, remaining_ms: u64 },
    #[error("pool {pool:?} monthly USD cap exhausted (billing_class={billing_class}, spent={spent:.4}, cap={cap:.4})")]
    BudgetExhausted { pool: String, billing_class: String, spent: f64, cap: f64 },
    #[error("no eligible pool satisfies min_tier={min_tier:?} exclude_vendors={exclude_vendors:?}")]
    NoEligiblePool { min_tier: String, exclude_vendors: Vec<String> },
    #[error("lease {lease_id:?} not found")]
    UnknownLease { lease_id: String },
    #[error("lease {lease_id:?} revoked or expired")]
    LeaseRevoked { lease_id: String },
    #[error("lease {lease_id:?} stale epoch {provided} (expected {current})")]
    StaleEpoch { lease_id: String, provided: u64, current: u64 },
    #[error("invalid argument: {detail}")]
    Invalid { detail: String },
    #[error("storage error: {detail}")]
    Storage { detail: String },
}

impl ExtendedBrokerError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::SwarmPaused => "swarm_paused",
            Self::WaveDraining => "wave_draining",
            Self::UnknownPool { .. } => "unknown_pool",
            Self::PoolFull { .. } => "pool_full",
            Self::Cooldown { .. } => "pool_cooldown",
            Self::BudgetExhausted { .. } => "budget_exhausted",
            Self::NoEligiblePool { .. } => "no_eligible_pool",
            Self::UnknownLease { .. } => "unknown_lease",
            Self::LeaseRevoked { .. } => "lease_revoked",
            Self::StaleEpoch { .. } => "stale_epoch",
            Self::Invalid { .. } => "invalid_request",
            Self::Storage { .. } => "storage_error",
        }
    }

    pub fn into_broker_error(self) -> BrokerError {
        match self {
            Self::PoolFull { pool, cap, .. } => BrokerError::PoolExhausted { pool, limit: cap },
            Self::UnknownLease { lease_id } => BrokerError::UnknownLease { lease_id },
            Self::LeaseRevoked { lease_id } => BrokerError::LeaseRevoked { lease_id, epoch: 0 },
            Self::StaleEpoch { lease_id, provided, .. } => BrokerError::LeaseRevoked { lease_id, epoch: provided },
            other => BrokerError::InvalidRequest { detail: format!("{}: {}", other.code(), other) },
        }
    }
}

fn canonical_vendor(raw: &str) -> String {
    vendor_of(raw).map(str::to_string).unwrap_or_else(|| raw.trim().to_ascii_lowercase())
}

/// Phase A 20-slot pool specification (Spec §7 Wave 3: Mac 6 + NUC 2 + VPS 2 + gcp-1 5 + gcp-2 5 =
/// 20 subscription/included slots, plus a `payg_api` overflow pool strictly capped at `$0.00`).
pub fn default_phase_a_pools() -> Vec<PoolConfig> {
    vec![
        PoolConfig {
            pool: "mac".into(),
            vendor: "anthropic".into(),
            tier: "T3".into(),
            billing_class: BillingClass::SubscriptionOrIncluded,
            cap: 6,
            monthly_usd_cap: 0.0,
        },
        PoolConfig {
            pool: "nuc".into(),
            vendor: "openai".into(),
            tier: "T3".into(),
            billing_class: BillingClass::SubscriptionOrIncluded,
            cap: 2,
            monthly_usd_cap: 0.0,
        },
        PoolConfig {
            pool: "vps".into(),
            vendor: "anthropic".into(),
            tier: "T2".into(),
            billing_class: BillingClass::SubscriptionOrIncluded,
            cap: 2,
            monthly_usd_cap: 0.0,
        },
        PoolConfig {
            pool: "gcp-1".into(),
            vendor: "google".into(),
            tier: "T3".into(),
            billing_class: BillingClass::SubscriptionOrIncluded,
            cap: 5,
            monthly_usd_cap: 0.0,
        },
        PoolConfig {
            pool: "gcp-2".into(),
            vendor: "google".into(),
            tier: "T3".into(),
            billing_class: BillingClass::SubscriptionOrIncluded,
            cap: 5,
            monthly_usd_cap: 0.0,
        },
        PoolConfig {
            pool: "payg-overflow".into(),
            vendor: "anthropic".into(),
            tier: "T3".into(),
            billing_class: BillingClass::PaygApi,
            cap: 16,
            monthly_usd_cap: 0.0,
        },
    ]
}

fn tier_rank(t: &str) -> Option<u8> {
    match t.trim().to_ascii_uppercase().as_str() {
        "T0" => Some(0),
        "T1" => Some(1),
        "T2" => Some(2),
        "T3" => Some(3),
        _ => None,
    }
}

fn system_now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

pub fn default_local_host() -> String {
    if let Ok(h) = std::env::var("MAESTRO_BROKER_HOST")
        && !h.trim().is_empty()
    {
        return h.trim().to_string();
    }
    if let Ok(h) = std::env::var("HOSTNAME")
        && !h.trim().is_empty()
    {
        return h.trim().to_string();
    }
    "local".to_string()
}

#[derive(Clone)]
pub struct SqliteLeaseBroker {
    db_path: PathBuf,
    phase_a_lock: bool,
    local_host: String,
    conn: Arc<Mutex<Connection>>,
    now_override_ms: Arc<Mutex<Option<u64>>>,
}

impl SqliteLeaseBroker {
    /// Opens or creates the SQLite-WAL broker database with `phase_a_lock = true` (immutable
    /// `$0.00` `payg_api` lock) and default local hostname.
    pub fn open(db_path: impl AsRef<Path>) -> Result<Self, ExtendedBrokerError> {
        Self::open_with_options(db_path, true, default_local_host())
    }

    /// Opens or creates the SQLite-WAL broker database with explicit startup-only `phase_a_lock`
    /// and `local_host` (used to scope local PGID reaping in `kill_orphans`).
    pub fn open_with_options(
        db_path: impl AsRef<Path>,
        phase_a_lock: bool,
        local_host: String,
    ) -> Result<Self, ExtendedBrokerError> {
        let db_path = db_path.as_ref().to_path_buf();
        if let Some(parent) = db_path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent).map_err(|e| ExtendedBrokerError::Storage { detail: e.to_string() })?;
        }
        let conn = Connection::open(&db_path).map_err(|e| ExtendedBrokerError::Storage { detail: e.to_string() })?;
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = NORMAL;
             PRAGMA busy_timeout = 5000;
             PRAGMA foreign_keys = ON;
             CREATE TABLE IF NOT EXISTS pools (
                 pool TEXT PRIMARY KEY,
                 vendor TEXT NOT NULL,
                 tier TEXT NOT NULL,
                 billing_class TEXT NOT NULL,
                 base_cap INTEGER NOT NULL,
                 aimd_cap INTEGER NOT NULL,
                 clean_streak INTEGER NOT NULL DEFAULT 0,
                 monthly_usd_cap REAL NOT NULL DEFAULT 0.0,
                 spent_usd REAL NOT NULL DEFAULT 0.0,
                 cooldown_until_ms INTEGER NOT NULL DEFAULT 0
             );
             CREATE TABLE IF NOT EXISTS leases (
                 lease_id TEXT PRIMARY KEY,
                 pool TEXT NOT NULL REFERENCES pools(pool),
                 holder TEXT NOT NULL,
                 worker_pgid INTEGER,
                 worker_host TEXT,
                 lease_epoch INTEGER NOT NULL,
                 expires_at_ms INTEGER NOT NULL,
                 revoked INTEGER NOT NULL DEFAULT 0,
                 created_at_ms INTEGER NOT NULL,
                 est_cost_usd REAL NOT NULL DEFAULT 0.0,
                 tokens_in INTEGER NOT NULL DEFAULT 0,
                 tokens_out INTEGER NOT NULL DEFAULT 0,
                 cost_usd REAL NOT NULL DEFAULT 0.0
             );
             CREATE INDEX IF NOT EXISTS idx_leases_pool_active ON leases(pool, revoked, expires_at_ms);
             CREATE TABLE IF NOT EXISTS broker_state (
                 k TEXT PRIMARY KEY,
                 v TEXT NOT NULL
             );
             CREATE TABLE IF NOT EXISTS audit_events (
                 id INTEGER PRIMARY KEY AUTOINCREMENT,
                 at_ms INTEGER NOT NULL,
                 kind TEXT NOT NULL,
                 pool TEXT,
                 lease_id TEXT,
                 detail TEXT NOT NULL
             );
             INSERT OR IGNORE INTO broker_state(k, v) VALUES ('next_epoch', '1');
             INSERT OR IGNORE INTO broker_state(k, v) VALUES ('next_id', '1');
             INSERT OR IGNORE INTO broker_state(k, v) VALUES ('paused', '0');
             INSERT OR IGNORE INTO broker_state(k, v) VALUES ('draining', '0');
             INSERT OR IGNORE INTO broker_state(k, v) VALUES ('total_reaped', '0');",
        )
        .map_err(|e| ExtendedBrokerError::Storage { detail: e.to_string() })?;

        // Idempotent schema migration for DBs created before worker_host / est_cost_usd columns existed.
        let _ = conn.execute("ALTER TABLE leases ADD COLUMN worker_host TEXT", []);
        let _ = conn.execute("ALTER TABLE leases ADD COLUMN est_cost_usd REAL NOT NULL DEFAULT 0.0", []);

        Ok(Self {
            db_path,
            phase_a_lock,
            local_host,
            conn: Arc::new(Mutex::new(conn)),
            now_override_ms: Arc::new(Mutex::new(None)),
        })
    }

    pub fn db_path(&self) -> &Path {
        &self.db_path
    }

    pub fn local_host(&self) -> &str {
        &self.local_host
    }

    pub fn phase_a_lock(&self) -> bool {
        self.phase_a_lock
    }

    /// Overrides the wall clock in tests for deterministic TTL / cooldown verification.
    pub fn set_now_ms(&self, now_ms: Option<u64>) {
        if let Ok(mut g) = self.now_override_ms.lock() {
            *g = now_ms;
        }
    }

    fn now_ms(&self) -> u64 {
        self.now_override_ms.lock().ok().and_then(|g| *g).unwrap_or_else(system_now_ms)
    }

    /// Upserts a pool configuration atomically (preserves `spent_usd` if pool already exists).
    /// When `phase_a_lock == true`, mechanically refuses raising any `payg_api` cap above `$0.00`
    /// or reclassifying an existing `payg_api` pool to `subscription_or_included`.
    pub fn upsert_pool(&self, cfg: &PoolConfig) -> Result<(), ExtendedBrokerError> {
        let pool_name = cfg.pool.trim();
        if pool_name.is_empty() {
            return Err(ExtendedBrokerError::Invalid { detail: "pool name cannot be empty".into() });
        }
        if tier_rank(&cfg.tier).is_none() {
            return Err(ExtendedBrokerError::Invalid { detail: format!("invalid tier {:?}", cfg.tier) });
        }
        if !cfg.monthly_usd_cap.is_finite() || cfg.monthly_usd_cap < 0.0 {
            return Err(ExtendedBrokerError::Invalid { detail: "monthly_usd_cap must be finite >= 0".into() });
        }
        if self.phase_a_lock && cfg.billing_class == BillingClass::PaygApi && cfg.monthly_usd_cap > 0.0 {
            return Err(ExtendedBrokerError::BudgetExhausted {
                pool: pool_name.to_string(),
                billing_class: cfg.billing_class.as_str().to_string(),
                spent: 0.0,
                cap: 0.0,
            });
        }
        let vendor = canonical_vendor(&cfg.vendor);
        let phase_a_lock = self.phase_a_lock;
        self.with_immediate_tx(|conn, _now| {
            let existing_billing: Option<String> = conn
                .query_row("SELECT billing_class FROM pools WHERE pool = ?1", params![pool_name], |r| r.get(0))
                .optional()
                .map_err(|e| ExtendedBrokerError::Storage { detail: e.to_string() })?;
            if phase_a_lock
                && let Some(prev_raw) = existing_billing
                && BillingClass::parse(&prev_raw) != Some(cfg.billing_class)
            {
                return Err(ExtendedBrokerError::Invalid {
                    detail: format!(
                        "phase_a_lock forbids changing pool {pool_name:?} billing_class from {prev_raw:?} to {:?}",
                        cfg.billing_class.as_str()
                    ),
                });
            }
            conn.execute(
                "INSERT INTO pools(pool, vendor, tier, billing_class, base_cap, aimd_cap, monthly_usd_cap)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?5, ?6)
                 ON CONFLICT(pool) DO UPDATE SET
                   vendor = excluded.vendor,
                   tier = excluded.tier,
                   billing_class = excluded.billing_class,
                   base_cap = excluded.base_cap,
                   aimd_cap = MIN(pools.aimd_cap, excluded.base_cap),
                   monthly_usd_cap = excluded.monthly_usd_cap",
                params![
                    pool_name,
                    vendor,
                    cfg.tier.trim().to_ascii_uppercase(),
                    cfg.billing_class.as_str(),
                    cfg.cap as i64,
                    cfg.monthly_usd_cap,
                ],
            )
            .map_err(|e| ExtendedBrokerError::Storage { detail: e.to_string() })?;
            Ok(())
        })
    }

    /// Seeds the default Phase A 20-slot pool layout if no pools exist yet.
    pub fn seed_phase_a_if_empty(&self) -> Result<(), ExtendedBrokerError> {
        let count: i64 = {
            let conn =
                self.conn.lock().map_err(|_| ExtendedBrokerError::Storage { detail: "mutex poisoned".into() })?;
            conn.query_row("SELECT COUNT(*) FROM pools", [], |r| r.get(0))
                .map_err(|e| ExtendedBrokerError::Storage { detail: e.to_string() })?
        };
        if count == 0 {
            for p in default_phase_a_pools() {
                self.upsert_pool(&p)?;
            }
        }
        Ok(())
    }

    fn with_immediate_tx<T>(
        &self,
        f: impl FnOnce(&Connection, u64) -> Result<T, ExtendedBrokerError>,
    ) -> Result<T, ExtendedBrokerError> {
        let conn = self.conn.lock().map_err(|_| ExtendedBrokerError::Storage { detail: "mutex poisoned".into() })?;
        conn.execute_batch("BEGIN IMMEDIATE").map_err(|e| ExtendedBrokerError::Storage { detail: e.to_string() })?;
        // Read wall clock AFTER acquiring mutex + BEGIN IMMEDIATE so `now` is never stale after busy_timeout waits.
        let now = self.now_ms();
        match f(&conn, now) {
            Ok(v) => {
                if let Err(e) = conn.execute_batch("COMMIT") {
                    let _ = conn.execute_batch("ROLLBACK");
                    return Err(ExtendedBrokerError::Storage { detail: e.to_string() });
                }
                Ok(v)
            }
            Err(e) => {
                let _ = conn.execute_batch("ROLLBACK");
                Err(e)
            }
        }
    }

    fn reap_expired_in_tx(conn: &Connection, now: u64) -> Result<Vec<(String, Option<u32>)>, ExtendedBrokerError> {
        let mut stmt = conn
            .prepare("SELECT lease_id, worker_pgid FROM leases WHERE revoked = 0 AND expires_at_ms <= ?1")
            .map_err(|e| ExtendedBrokerError::Storage { detail: e.to_string() })?;
        let rows = stmt
            .query_map(params![now as i64], |r| {
                let id: String = r.get(0)?;
                let pgid: Option<i64> = r.get(1)?;
                Ok((id, pgid.and_then(|p| u32::try_from(p).ok())))
            })
            .map_err(|e| ExtendedBrokerError::Storage { detail: e.to_string() })?;
        let mut reaped = Vec::new();
        for row in rows {
            reaped.push(row.map_err(|e| ExtendedBrokerError::Storage { detail: e.to_string() })?);
        }
        drop(stmt);
        if !reaped.is_empty() {
            conn.execute(
                "UPDATE leases SET revoked = 1 WHERE revoked = 0 AND expires_at_ms <= ?1",
                params![now as i64],
            )
            .map_err(|e| ExtendedBrokerError::Storage { detail: e.to_string() })?;
            let prev: u64 = Self::get_state_u64(conn, "total_reaped")?;
            Self::set_state_u64(conn, "total_reaped", prev.saturating_add(reaped.len() as u64))?;
        }
        Ok(reaped)
    }

    fn get_state_u64(conn: &Connection, key: &str) -> Result<u64, ExtendedBrokerError> {
        let raw: Option<String> = conn
            .query_row("SELECT v FROM broker_state WHERE k = ?1", params![key], |r| r.get(0))
            .optional()
            .map_err(|e| ExtendedBrokerError::Storage { detail: e.to_string() })?;
        Ok(raw.and_then(|s| s.parse::<u64>().ok()).unwrap_or(0))
    }

    fn set_state_u64(conn: &Connection, key: &str, val: u64) -> Result<(), ExtendedBrokerError> {
        conn.execute(
            "INSERT INTO broker_state(k, v) VALUES (?1, ?2) ON CONFLICT(k) DO UPDATE SET v = excluded.v",
            params![key, val.to_string()],
        )
        .map_err(|e| ExtendedBrokerError::Storage { detail: e.to_string() })?;
        Ok(())
    }

    fn record_audit(
        conn: &Connection,
        now: u64,
        kind: &str,
        pool: Option<&str>,
        lease_id: Option<&str>,
        detail: &str,
    ) -> Result<(), ExtendedBrokerError> {
        conn.execute(
            "INSERT INTO audit_events(at_ms, kind, pool, lease_id, detail) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![now as i64, kind, pool, lease_id, detail],
        )
        .map_err(|e| ExtendedBrokerError::Storage { detail: e.to_string() })?;
        Ok(())
    }

    fn check_pool_admission(
        conn: &Connection,
        now: u64,
        phase_a_lock: bool,
        pool_name: &str,
        est_cost_usd: f64,
    ) -> Result<(), ExtendedBrokerError> {
        let row: Option<(String, i64, f64, f64, i64)> = conn
            .query_row(
                "SELECT billing_class, aimd_cap, monthly_usd_cap, spent_usd, cooldown_until_ms
                 FROM pools WHERE pool = ?1",
                params![pool_name],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )
            .optional()
            .map_err(|e| ExtendedBrokerError::Storage { detail: e.to_string() })?;
        let Some((billing_raw, aimd_cap, monthly_usd_cap, spent_usd, cooldown_until_ms)) = row else {
            return Err(ExtendedBrokerError::UnknownPool { pool: pool_name.to_string() });
        };

        // Account for in-flight estimated spend alongside settled spend so concurrent Phase B
        // reservations cannot overshoot `monthly_usd_cap`.
        let inflight_est: f64 = conn
            .query_row(
                "SELECT COALESCE(SUM(est_cost_usd), 0.0) FROM leases WHERE pool = ?1 AND revoked = 0 AND expires_at_ms > ?2",
                params![pool_name, now as i64],
                |r| r.get(0),
            )
            .map_err(|e| ExtendedBrokerError::Storage { detail: e.to_string() })?;
        let projected_spend = spent_usd + inflight_est + est_cost_usd;

        let billing = BillingClass::parse(&billing_raw).unwrap_or(BillingClass::PaygApi);
        if billing == BillingClass::PaygApi {
            if phase_a_lock
                || monthly_usd_cap <= 0.0
                || !projected_spend.is_finite()
                || projected_spend > monthly_usd_cap
            {
                return Err(ExtendedBrokerError::BudgetExhausted {
                    pool: pool_name.to_string(),
                    billing_class: billing_raw,
                    spent: spent_usd + inflight_est,
                    cap: if phase_a_lock { 0.0 } else { monthly_usd_cap },
                });
            }
        } else if monthly_usd_cap > 0.0 && (!projected_spend.is_finite() || projected_spend > monthly_usd_cap) {
            return Err(ExtendedBrokerError::BudgetExhausted {
                pool: pool_name.to_string(),
                billing_class: billing_raw,
                spent: spent_usd + inflight_est,
                cap: monthly_usd_cap,
            });
        }

        // Sub-minute 429 cooldown enforcement:
        if cooldown_until_ms > now as i64 {
            return Err(ExtendedBrokerError::Cooldown {
                pool: pool_name.to_string(),
                remaining_ms: (cooldown_until_ms as u64).saturating_sub(now),
            });
        }

        // Atomic active slot count against current AIMD cap:
        let active: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM leases WHERE pool = ?1 AND revoked = 0 AND expires_at_ms > ?2",
                params![pool_name, now as i64],
                |r| r.get(0),
            )
            .map_err(|e| ExtendedBrokerError::Storage { detail: e.to_string() })?;
        let cap = usize::try_from(aimd_cap.max(0)).unwrap_or(0);
        let active_u = usize::try_from(active.max(0)).unwrap_or(0);
        if active_u >= cap {
            return Err(ExtendedBrokerError::PoolFull { pool: pool_name.to_string(), active: active_u, cap });
        }
        Ok(())
    }

    /// Atomic reservation supporting either an explicit pool OR vendor-normalized tier-preserving
    /// failover across eligible pools.
    pub fn reserve_ext(&self, req: ExtendedReserveRequest) -> Result<LeaseGrant, ExtendedBrokerError> {
        if req.holder.trim().is_empty() {
            return Err(ExtendedBrokerError::Invalid { detail: "holder cannot be empty".into() });
        }
        if !req.est_cost_usd.is_finite() || req.est_cost_usd < 0.0 {
            return Err(ExtendedBrokerError::Invalid { detail: "est_cost_usd must be finite >= 0".into() });
        }
        let ttl_secs = if req.ttl_secs == 0 { DEFAULT_LEASE_TTL_SECS } else { req.ttl_secs.min(MAX_LEASE_TTL_SECS) };
        let phase_a_lock = self.phase_a_lock;
        let worker_host = req.worker_host.as_deref().map(str::trim).filter(|s| !s.is_empty()).map(str::to_string);

        self.with_immediate_tx(|conn, now| {
            Self::reap_expired_in_tx(conn, now)?;
            if Self::get_state_u64(conn, "paused")? != 0 {
                return Err(ExtendedBrokerError::SwarmPaused);
            }
            if Self::get_state_u64(conn, "draining")? != 0 {
                return Err(ExtendedBrokerError::WaveDraining);
            }

            let chosen_pool = if let Some(explicit) = req.pool.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                Self::check_pool_admission(conn, now, phase_a_lock, explicit, req.est_cost_usd)?;
                explicit.to_string()
            } else {
                let min_tier_str = req.min_tier.as_deref().unwrap_or("T1");
                let min_rank = tier_rank(min_tier_str).ok_or_else(|| ExtendedBrokerError::Invalid {
                    detail: format!("invalid min_tier {min_tier_str:?}"),
                })?;
                let excluded: Vec<String> = req.exclude_vendors.iter().map(|v| canonical_vendor(v)).collect();

                let mut stmt = conn
                    .prepare(
                        "SELECT pool, vendor, tier, billing_class, aimd_cap FROM pools ORDER BY
                           CASE WHEN billing_class = 'subscription_or_included' THEN 0 ELSE 1 END,
                           pool ASC",
                    )
                    .map_err(|e| ExtendedBrokerError::Storage { detail: e.to_string() })?;
                let candidates: Vec<(String, String, String, String, i64)> = stmt
                    .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))
                    .map_err(|e| ExtendedBrokerError::Storage { detail: e.to_string() })?
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(|e| ExtendedBrokerError::Storage { detail: e.to_string() })?;
                drop(stmt);

                // Pick lowest utilization eligible pool (preferring subscription_or_included over payg_api).
                let mut best: Option<(u8, usize, usize, String)> = None;
                for (pool_name, vendor, tier, billing_raw, aimd_cap) in candidates {
                    if tier_rank(&tier).unwrap_or(0) < min_rank {
                        continue;
                    }
                    let v_norm = canonical_vendor(&vendor);
                    if excluded.iter().any(|ex| ex == &v_norm) {
                        continue;
                    }
                    if Self::check_pool_admission(conn, now, phase_a_lock, &pool_name, req.est_cost_usd).is_err() {
                        continue;
                    }
                    let active: i64 = conn
                        .query_row(
                            "SELECT COUNT(*) FROM leases WHERE pool = ?1 AND revoked = 0 AND expires_at_ms > ?2",
                            params![&pool_name, now as i64],
                            |r| r.get(0),
                        )
                        .map_err(|e| ExtendedBrokerError::Storage { detail: e.to_string() })?;
                    let billing_prio =
                        if BillingClass::parse(&billing_raw) == Some(BillingClass::SubscriptionOrIncluded) { 0 } else { 1 };
                    let cap = usize::try_from(aimd_cap.max(1)).unwrap_or(1);
                    let active_u = usize::try_from(active.max(0)).unwrap_or(0);
                    let util_permille = (active_u * 1000) / cap;
                    let key = (billing_prio, util_permille, active_u, pool_name);
                    if best.as_ref().is_none_or(|b| key < *b) {
                        best = Some(key);
                    }
                }
                best.map(|(_, _, _, p)| p).ok_or_else(|| ExtendedBrokerError::NoEligiblePool {
                    min_tier: min_tier_str.to_string(),
                    exclude_vendors: excluded,
                })?
            };

            let next_id = Self::get_state_u64(conn, "next_id")?;
            let next_epoch = Self::get_state_u64(conn, "next_epoch")?;
            Self::set_state_u64(conn, "next_id", next_id + 1)?;
            Self::set_state_u64(conn, "next_epoch", next_epoch + 1)?;

            let lease_id = format!("ls_{next_id:08}");
            let expires_at_ms = now.saturating_add(ttl_secs.saturating_mul(1000));
            conn.execute(
                "INSERT INTO leases(lease_id, pool, holder, worker_pgid, worker_host, lease_epoch, expires_at_ms, revoked, created_at_ms, est_cost_usd)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 0, ?8, ?9)",
                params![
                    &lease_id,
                    &chosen_pool,
                    req.holder.trim(),
                    req.worker_pgid.map(i64::from),
                    worker_host.as_deref(),
                    next_epoch as i64,
                    expires_at_ms as i64,
                    now as i64,
                    req.est_cost_usd,
                ],
            )
            .map_err(|e| ExtendedBrokerError::Storage { detail: e.to_string() })?;
            Self::record_audit(conn, now, "reserve", Some(&chosen_pool), Some(&lease_id), req.holder.trim())?;

            Ok(LeaseGrant {
                lease_id,
                pool: chosen_pool,
                holder: req.holder.trim().to_string(),
                lease_epoch: next_epoch,
                expires_at_unix_ms: expires_at_ms,
            })
        })
    }

    /// Renews an active lease, bumping `lease_epoch` monotonically and rejecting stale/revoked leases.
    pub fn heartbeat_ext(
        &self,
        lease_id: &str,
        lease_epoch: u64,
        ttl_secs: u64,
    ) -> Result<LeaseGrant, ExtendedBrokerError> {
        let ttl = if ttl_secs == 0 { DEFAULT_LEASE_TTL_SECS } else { ttl_secs.min(MAX_LEASE_TTL_SECS) };
        self.with_immediate_tx(|conn, now| {
            Self::reap_expired_in_tx(conn, now)?;
            let row: Option<(String, String, i64, i64, i64)> = conn
                .query_row(
                    "SELECT pool, holder, lease_epoch, expires_at_ms, revoked FROM leases WHERE lease_id = ?1",
                    params![lease_id],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
                )
                .optional()
                .map_err(|e| ExtendedBrokerError::Storage { detail: e.to_string() })?;
            let Some((pool, holder, cur_epoch, expires_at, revoked)) = row else {
                return Err(ExtendedBrokerError::UnknownLease { lease_id: lease_id.to_string() });
            };
            if revoked != 0 || expires_at <= now as i64 {
                return Err(ExtendedBrokerError::LeaseRevoked { lease_id: lease_id.to_string() });
            }
            if cur_epoch as u64 != lease_epoch {
                return Err(ExtendedBrokerError::StaleEpoch {
                    lease_id: lease_id.to_string(),
                    provided: lease_epoch,
                    current: cur_epoch as u64,
                });
            }
            let next_epoch = Self::get_state_u64(conn, "next_epoch")?;
            Self::set_state_u64(conn, "next_epoch", next_epoch + 1)?;
            let new_exp = now.saturating_add(ttl.saturating_mul(1000));
            conn.execute(
                "UPDATE leases SET lease_epoch = ?1, expires_at_ms = ?2 WHERE lease_id = ?3",
                params![next_epoch as i64, new_exp as i64, lease_id],
            )
            .map_err(|e| ExtendedBrokerError::Storage { detail: e.to_string() })?;
            Ok(LeaseGrant {
                lease_id: lease_id.to_string(),
                pool,
                holder,
                lease_epoch: next_epoch,
                expires_at_unix_ms: new_exp,
            })
        })
    }

    /// Releases a lease cleanly, accounting token/USD telemetry and advancing AIMD recovery streak.
    pub fn release_ext(
        &self,
        lease_id: &str,
        lease_epoch: u64,
        metrics: ReleaseMetrics,
    ) -> Result<(), ExtendedBrokerError> {
        if !metrics.cost_usd.is_finite() || metrics.cost_usd < 0.0 {
            return Err(ExtendedBrokerError::Invalid { detail: "cost_usd must be finite >= 0".into() });
        }
        self.with_immediate_tx(|conn, now| {
            Self::reap_expired_in_tx(conn, now)?;
            let row: Option<(String, i64, i64)> = conn
                .query_row(
                    "SELECT pool, lease_epoch, revoked FROM leases WHERE lease_id = ?1",
                    params![lease_id],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .optional()
                .map_err(|e| ExtendedBrokerError::Storage { detail: e.to_string() })?;
            let Some((pool, cur_epoch, revoked)) = row else {
                return Err(ExtendedBrokerError::UnknownLease { lease_id: lease_id.to_string() });
            };
            if revoked != 0 {
                return Err(ExtendedBrokerError::LeaseRevoked { lease_id: lease_id.to_string() });
            }
            if cur_epoch as u64 != lease_epoch {
                return Err(ExtendedBrokerError::StaleEpoch {
                    lease_id: lease_id.to_string(),
                    provided: lease_epoch,
                    current: cur_epoch as u64,
                });
            }
            conn.execute(
                "UPDATE leases SET revoked = 1, tokens_in = ?1, tokens_out = ?2, cost_usd = ?3 WHERE lease_id = ?4",
                params![metrics.tokens_in as i64, metrics.tokens_out as i64, metrics.cost_usd, lease_id],
            )
            .map_err(|e| ExtendedBrokerError::Storage { detail: e.to_string() })?;

            let (base_cap, aimd_cap, clean_streak, cooldown_until_ms): (i64, i64, i64, i64) = conn
                .query_row(
                    "SELECT base_cap, aimd_cap, clean_streak, cooldown_until_ms FROM pools WHERE pool = ?1",
                    params![&pool],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                )
                .map_err(|e| ExtendedBrokerError::Storage { detail: e.to_string() })?;
            let (new_cap, new_streak) = if cooldown_until_ms <= now as i64 {
                let next_streak = (clean_streak.max(0) as u64) + 1;
                if next_streak >= AIMD_RECOVERY_STREAK && aimd_cap < base_cap {
                    ((aimd_cap + 1).min(base_cap), 0i64)
                } else {
                    (aimd_cap, next_streak as i64)
                }
            } else {
                (aimd_cap, 0i64)
            };
            conn.execute(
                "UPDATE pools SET spent_usd = spent_usd + ?1, aimd_cap = ?2, clean_streak = ?3 WHERE pool = ?4",
                params![metrics.cost_usd, new_cap, new_streak, &pool],
            )
            .map_err(|e| ExtendedBrokerError::Storage { detail: e.to_string() })?;
            Self::record_audit(conn, now, "release", Some(&pool), Some(lease_id), "clean")?;
            Ok(())
        })
    }

    /// Records a 429 rate-limit feedback event: multiplicative decrease on `aimd_cap` once per
    /// cooldown window (so simultaneous in-flight 429s do not collapse the cap to 1) plus
    /// immediate cooldown propagation in SQLite-WAL.
    pub fn record_429(&self, pool: &str, retry_after_secs: u64) -> Result<PoolStatus, ExtendedBrokerError> {
        struct Pool429Row {
            vendor: String,
            tier: String,
            billing_raw: String,
            base_cap: i64,
            aimd_cap: i64,
            monthly_usd_cap: f64,
            spent_usd: f64,
            prev_cooldown: i64,
        }
        let retry_ms = retry_after_secs.clamp(1, 3600).saturating_mul(1000);
        self.with_immediate_tx(|conn, now| {
            let row: Option<Pool429Row> = conn
                .query_row(
                    "SELECT vendor, tier, billing_class, base_cap, aimd_cap, monthly_usd_cap, spent_usd, cooldown_until_ms
                     FROM pools WHERE pool = ?1",
                    params![pool],
                    |r| {
                        Ok(Pool429Row {
                            vendor: r.get(0)?,
                            tier: r.get(1)?,
                            billing_raw: r.get(2)?,
                            base_cap: r.get(3)?,
                            aimd_cap: r.get(4)?,
                            monthly_usd_cap: r.get(5)?,
                            spent_usd: r.get(6)?,
                            prev_cooldown: r.get(7)?,
                        })
                    },
                )
                .optional()
                .map_err(|e| ExtendedBrokerError::Storage { detail: e.to_string() })?;
            let Some(Pool429Row {
                vendor,
                tier,
                billing_raw,
                base_cap,
                aimd_cap,
                monthly_usd_cap,
                spent_usd,
                prev_cooldown,
            }) = row
            else {
                return Err(ExtendedBrokerError::UnknownPool { pool: pool.to_string() });
            };
            // Standard AIMD: halve aimd_cap only once per cooldown window.
            let next_aimd =
                if prev_cooldown <= now as i64 { (aimd_cap / 2).max(1).min(base_cap) } else { aimd_cap.min(base_cap) };
            let requested_until = now.saturating_add(retry_ms);
            let effective_until = requested_until.max(prev_cooldown.max(0) as u64);
            conn.execute(
                "UPDATE pools SET aimd_cap = ?1, clean_streak = 0, cooldown_until_ms = ?2 WHERE pool = ?3",
                params![next_aimd, effective_until as i64, pool],
            )
            .map_err(|e| ExtendedBrokerError::Storage { detail: e.to_string() })?;
            Self::record_audit(conn, now, "feedback_429", Some(pool), None, &format!("retry_after={retry_after_secs}s"))?;

            let active: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM leases WHERE pool = ?1 AND revoked = 0 AND expires_at_ms > ?2",
                    params![pool, now as i64],
                    |r| r.get(0),
                )
                .map_err(|e| ExtendedBrokerError::Storage { detail: e.to_string() })?;
            Ok(PoolStatus {
                pool: pool.to_string(),
                vendor,
                tier,
                billing_class: BillingClass::parse(&billing_raw).unwrap_or(BillingClass::SubscriptionOrIncluded),
                base_cap: base_cap.max(0) as usize,
                aimd_cap: next_aimd.max(0) as usize,
                active_leases: active.max(0) as usize,
                cooldown_remaining_ms: effective_until.saturating_sub(now),
                monthly_usd_cap,
                spent_usd,
            })
        })
    }

    pub fn pause_swarm(&self) -> Result<(), ExtendedBrokerError> {
        self.with_immediate_tx(|conn, now| {
            Self::set_state_u64(conn, "paused", 1)?;
            Self::record_audit(conn, now, "pause_swarm", None, None, "halted admissions")
        })
    }

    pub fn resume_swarm(&self) -> Result<(), ExtendedBrokerError> {
        self.with_immediate_tx(|conn, now| {
            Self::set_state_u64(conn, "paused", 0)?;
            Self::set_state_u64(conn, "draining", 0)?;
            Self::record_audit(conn, now, "resume_swarm", None, None, "resumed admissions")
        })
    }

    pub fn drain_wave(&self) -> Result<(), ExtendedBrokerError> {
        self.with_immediate_tx(|conn, now| {
            Self::set_state_u64(conn, "draining", 1)?;
            Self::record_audit(conn, now, "drain_wave", None, None, "draining active leases")
        })
    }

    /// Reaps all expired leases and any active lease on THIS host (`worker_host == local_host`)
    /// whose OS process group is provably dead (`ESRCH` via `rustix::process::test_kill_process_group`).
    /// Remote-host leases (where `worker_host` differs from `local_host` or is absent) are NEVER
    /// probed against the local kernel and are reclaimed solely via TTL expiry.
    pub fn kill_orphans(&self) -> Result<KillOrphansResult, ExtendedBrokerError> {
        let local_host = self.local_host.clone();
        self.with_immediate_tx(|conn, now| {
            let mut reaped = Self::reap_expired_in_tx(conn, now)?;

            let mut stmt = conn
                .prepare(
                    "SELECT lease_id, worker_pgid FROM leases
                     WHERE revoked = 0 AND worker_pgid IS NOT NULL AND worker_host = ?1",
                )
                .map_err(|e| ExtendedBrokerError::Storage { detail: e.to_string() })?;
            let local_candidates: Vec<(String, u32)> = stmt
                .query_map(params![&local_host], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))
                .map_err(|e| ExtendedBrokerError::Storage { detail: e.to_string() })?
                .filter_map(Result::ok)
                .filter_map(|(id, p)| u32::try_from(p).ok().filter(|&pg| pg > 1).map(|pg| (id, pg)))
                .collect();
            drop(stmt);

            let mut dead_ids = Vec::new();
            for (id, pgid) in local_candidates {
                if is_local_pgid_dead(pgid) {
                    conn.execute("UPDATE leases SET revoked = 1 WHERE lease_id = ?1", params![&id])
                        .map_err(|e| ExtendedBrokerError::Storage { detail: e.to_string() })?;
                    dead_ids.push((id, Some(pgid)));
                }
            }
            if !dead_ids.is_empty() {
                let prev = Self::get_state_u64(conn, "total_reaped")?;
                Self::set_state_u64(conn, "total_reaped", prev.saturating_add(dead_ids.len() as u64))?;
                reaped.extend(dead_ids);
            }

            let reaped_lease_ids: Vec<String> = reaped.iter().map(|(id, _)| id.clone()).collect();
            let reaped_pgids: Vec<u32> = reaped.iter().filter_map(|(_, pg)| *pg).collect();
            Self::record_audit(conn, now, "kill_orphans", None, None, &format!("reaped={}", reaped_lease_ids.len()))?;
            Ok(KillOrphansResult { reaped_lease_ids, reaped_pgids })
        })
    }

    pub fn status(&self) -> Result<BrokerStatus, ExtendedBrokerError> {
        let phase_a_lock = self.phase_a_lock;
        let local_host = self.local_host.clone();
        self.with_immediate_tx(|conn, now| {
            Self::reap_expired_in_tx(conn, now)?;
            let paused = Self::get_state_u64(conn, "paused")? != 0;
            let draining = Self::get_state_u64(conn, "draining")? != 0;
            let total_reaped = Self::get_state_u64(conn, "total_reaped")?;

            let mut stmt = conn
                .prepare(
                    "SELECT pool, vendor, tier, billing_class, base_cap, aimd_cap, monthly_usd_cap, spent_usd, cooldown_until_ms
                     FROM pools ORDER BY pool ASC",
                )
                .map_err(|e| ExtendedBrokerError::Storage { detail: e.to_string() })?;
            let pool_rows = stmt
                .query_map([], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, String>(3)?,
                        r.get::<_, i64>(4)?,
                        r.get::<_, i64>(5)?,
                        r.get::<_, f64>(6)?,
                        r.get::<_, f64>(7)?,
                        r.get::<_, i64>(8)?,
                    ))
                })
                .map_err(|e| ExtendedBrokerError::Storage { detail: e.to_string() })?
                .collect::<Result<Vec<_>, _>>()
                .map_err(|e| ExtendedBrokerError::Storage { detail: e.to_string() })?;
            drop(stmt);

            let mut pools = Vec::with_capacity(pool_rows.len());
            let mut total_slots = 0usize;
            let mut subscription_usd = 0.0f64;
            let mut payg_api_usd = 0.0f64;

            for (pool, vendor, tier, billing_raw, base_cap, aimd_cap, monthly_usd_cap, spent_usd, cooldown_until_ms) in
                pool_rows
            {
                let billing = BillingClass::parse(&billing_raw).unwrap_or(BillingClass::SubscriptionOrIncluded);
                let active: i64 = conn
                    .query_row(
                        "SELECT COUNT(*) FROM leases WHERE pool = ?1 AND revoked = 0 AND expires_at_ms > ?2",
                        params![&pool, now as i64],
                        |r| r.get(0),
                    )
                    .map_err(|e| ExtendedBrokerError::Storage { detail: e.to_string() })?;
                if billing == BillingClass::SubscriptionOrIncluded {
                    total_slots += base_cap.max(0) as usize;
                    subscription_usd += spent_usd;
                } else {
                    payg_api_usd += spent_usd;
                }
                pools.push(PoolStatus {
                    pool,
                    vendor,
                    tier,
                    billing_class: billing,
                    base_cap: base_cap.max(0) as usize,
                    aimd_cap: aimd_cap.max(0) as usize,
                    active_leases: active.max(0) as usize,
                    cooldown_remaining_ms: (cooldown_until_ms.max(0) as u64).saturating_sub(now),
                    monthly_usd_cap: if phase_a_lock && billing == BillingClass::PaygApi { 0.0 } else { monthly_usd_cap },
                    spent_usd,
                });
            }

            let active_total: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM leases WHERE revoked = 0 AND expires_at_ms > ?1",
                    params![now as i64],
                    |r| r.get(0),
                )
                .map_err(|e| ExtendedBrokerError::Storage { detail: e.to_string() })?;

            let (total_tokens_in, total_tokens_out): (i64, i64) = conn
                .query_row(
                    "SELECT COALESCE(SUM(tokens_in), 0), COALESCE(SUM(tokens_out), 0) FROM leases",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .map_err(|e| ExtendedBrokerError::Storage { detail: e.to_string() })?;

            let mut lstmt = conn
                .prepare(
                    "SELECT lease_id, pool, holder, lease_epoch, expires_at_ms, worker_pgid, worker_host
                     FROM leases WHERE revoked = 0 AND expires_at_ms > ?1
                     ORDER BY created_at_ms ASC LIMIT 128",
                )
                .map_err(|e| ExtendedBrokerError::Storage { detail: e.to_string() })?;
            let active_leases: Vec<ActiveLeaseSummary> = lstmt
                .query_map(params![now as i64], |r| {
                    let pg: Option<i64> = r.get(5)?;
                    Ok(ActiveLeaseSummary {
                        lease_id: r.get(0)?,
                        pool: r.get(1)?,
                        holder: r.get(2)?,
                        lease_epoch: r.get::<_, i64>(3)?.max(0) as u64,
                        expires_at_unix_ms: r.get::<_, i64>(4)?.max(0) as u64,
                        worker_pgid: pg.and_then(|p| u32::try_from(p).ok()),
                        worker_host: r.get(6)?,
                    })
                })
                .map_err(|e| ExtendedBrokerError::Storage { detail: e.to_string() })?
                .collect::<Result<Vec<_>, _>>()
                .map_err(|e| ExtendedBrokerError::Storage { detail: e.to_string() })?;
            drop(lstmt);

            let mut st = BrokerStatus {
                ok: true,
                paused,
                draining,
                phase_a_lock,
                local_host,
                total_slots,
                active_leases_count: active_total.max(0) as usize,
                total_reaped,
                total_tokens_in: total_tokens_in.max(0) as u64,
                total_tokens_out: total_tokens_out.max(0) as u64,
                subscription_usd,
                payg_api_usd,
                pools,
                active_leases,
                active_leases_truncated: (active_total.max(0) as usize) > 128,
            };

            // Enforce hard <= 65,536 B serialized JSON ceiling mechanically.
            while serde_json::to_vec(&st).map_or(0, |b| b.len()) > MAX_STATUS_JSON_BYTES && !st.active_leases.is_empty()
            {
                let next_len = st.active_leases.len() / 2;
                st.active_leases.truncate(next_len);
                st.active_leases_truncated = true;
            }
            Ok(st)
        })
    }
}

impl LeaseBroker for SqliteLeaseBroker {
    fn reserve(&self, req: LeaseRequest) -> Result<LeaseGrant, BrokerError> {
        self.reserve_ext(ExtendedReserveRequest {
            pool: Some(req.pool),
            min_tier: None,
            exclude_vendors: Vec::new(),
            holder: req.holder,
            ttl_secs: req.ttl_secs,
            worker_pgid: None,
            worker_host: None,
            est_cost_usd: 0.0,
        })
        .map_err(ExtendedBrokerError::into_broker_error)
    }

    fn heartbeat(&self, lease_id: &str, lease_epoch: u64, ttl_secs: u64) -> Result<LeaseGrant, BrokerError> {
        self.heartbeat_ext(lease_id, lease_epoch, ttl_secs).map_err(ExtendedBrokerError::into_broker_error)
    }

    fn release(&self, lease_id: &str, lease_epoch: u64) -> Result<(), BrokerError> {
        self.release_ext(lease_id, lease_epoch, ReleaseMetrics::default())
            .map_err(ExtendedBrokerError::into_broker_error)
    }

    fn is_active(&self, lease_id: &str, lease_epoch: u64) -> bool {
        let Ok(conn) = self.conn.lock() else {
            return false;
        };
        let now = self.now_ms();
        let row: Option<(i64, i64, i64)> = conn
            .query_row(
                "SELECT lease_epoch, expires_at_ms, revoked FROM leases WHERE lease_id = ?1",
                params![lease_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()
            .ok()
            .flatten();
        matches!(row, Some((ep, exp, 0)) if ep as u64 == lease_epoch && exp > now as i64)
    }
}

/// Safe, locale-independent, zero-subprocess OS check whether local process group `pgid` has
/// completely exited (`ESRCH`). Never returns `true` for `pgid <= 1` or on `EPERM` (fail-closed).
fn is_local_pgid_dead(pgid: u32) -> bool {
    if pgid <= 1 {
        return false;
    }
    let Ok(raw) = i32::try_from(pgid) else {
        return false;
    };
    let Some(pid) = rustix::process::Pid::from_raw(raw) else {
        return false;
    };
    matches!(rustix::process::test_kill_process_group(pid), Err(rustix::io::Errno::SRCH))
}
