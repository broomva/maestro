//! Wave 1 P4 — Storage Trait Seam (`trait LogStore` + `trait LeaseBroker`).
//!
//! Decouples the flow kernel and quota admission from local JSONL+flock storage so future
//! distributed backends (Postgres / NATS JetStream in Wave 5, only if Phase B measures flock
//! wait p99 > 250 ms) plug in without changing kernel semantics.
//!
//! **Invariant:** Hash-chain verification (`prev_event` / SHA-256) lives strictly *above* the
//! storage trait. Every `LogStore` implementation enforces compare-and-swap (`expected_seq`)
//! atomically on append and refuses stale sequence numbers with `FlowError::StaleSeq`.

use crate::error::{FlowError, Result};
use crate::ids::InstanceId;
use crate::ledger::{Appended, Ledger};
use crate::log::{Log, NewEvent};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Compare-and-swap append-only log store abstraction (Wave 1 P4).
///
/// Hash-chain verification runs above this seam (`log::verify` / `Ledger`).
pub trait LogStore: Send + Sync {
    /// Atomically appends `event` to `id` if and only if its current sequence number equals
    /// `expected_seq` (0 creates the instance). Refuses mismatches with [`FlowError::StaleSeq`].
    fn append_cas(&self, id: &InstanceId, expected_seq: u64, event: NewEvent) -> Result<Appended>;

    /// Reads and returns the verified log for `id`.
    fn read_log(&self, id: &InstanceId) -> Result<Log>;

    /// Lists all live (non-retired) instance IDs in sorted order.
    fn list_instances(&self) -> Result<Vec<InstanceId>>;

    /// Retires `id` so subsequent reads and appends fail closed with [`FlowError::Retired`].
    fn retire(&self, id: &InstanceId) -> Result<()>;
}

/// Local filesystem JSONL + per-instance `flock` implementation of [`LogStore`].
pub struct FsLogStore {
    ledger: Mutex<Ledger>,
}

impl FsLogStore {
    pub fn new(ledger: Ledger) -> Self {
        Self { ledger: Mutex::new(ledger) }
    }

    pub fn into_inner(self) -> Result<Ledger> {
        self.ledger.into_inner().map_err(|_| FlowError::LedgerDamaged { detail: "FsLogStore mutex poisoned".into() })
    }
}

impl LogStore for FsLogStore {
    fn append_cas(&self, id: &InstanceId, expected_seq: u64, event: NewEvent) -> Result<Appended> {
        let guard = self.ledger.lock().map_err(|_| FlowError::LedgerDamaged { detail: "mutex poisoned".into() })?;
        let mut wg = guard.lock_instance(id)?;
        wg.append(id, expected_seq, event)
    }

    fn read_log(&self, id: &InstanceId) -> Result<Log> {
        let guard = self.ledger.lock().map_err(|_| FlowError::LedgerDamaged { detail: "mutex poisoned".into() })?;
        let wg = guard.lock_instance(id)?;
        wg.log(id)
    }

    fn list_instances(&self) -> Result<Vec<InstanceId>> {
        let mut guard = self.ledger.lock().map_err(|_| FlowError::LedgerDamaged { detail: "mutex poisoned".into() })?;
        let wg = guard.lock()?;
        wg.instances()
    }

    fn retire(&self, id: &InstanceId) -> Result<()> {
        let mut guard = self.ledger.lock().map_err(|_| FlowError::LedgerDamaged { detail: "mutex poisoned".into() })?;
        crate::operator::retire(&mut guard, id)?;
        Ok(())
    }
}

/// Request to reserve a worker capacity lease from a [`LeaseBroker`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LeaseRequest {
    pub pool: String,
    pub holder: String,
    pub ttl_secs: u64,
}

/// Active lease granted by a [`LeaseBroker`], carrying a monotonic `lease_epoch` for fencing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LeaseGrant {
    pub lease_id: String,
    pub pool: String,
    pub holder: String,
    pub lease_epoch: u64,
    pub expires_at_unix_ms: u64,
}

/// Typed errors returned by [`LeaseBroker`].
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum BrokerError {
    #[error("pool {pool:?} is at capacity ({limit})")]
    PoolExhausted { pool: String, limit: usize },
    #[error("unknown lease {lease_id:?}")]
    UnknownLease { lease_id: String },
    #[error("lease {lease_id:?} epoch {epoch} is revoked or expired")]
    LeaseRevoked { lease_id: String, epoch: u64 },
    #[error("invalid lease request: {detail}")]
    InvalidRequest { detail: String },
}

impl BrokerError {
    pub fn code(&self) -> &'static str {
        match self {
            BrokerError::PoolExhausted { .. } => "pool_exhausted",
            BrokerError::UnknownLease { .. } => "unknown_lease",
            BrokerError::LeaseRevoked { .. } => "lease_revoked",
            BrokerError::InvalidRequest { .. } => "invalid_request",
        }
    }
}

/// Atomic quota & capacity lease broker abstraction (Wave 1 P4; backed by `maestro-brokerd` in Wave 3).
pub trait LeaseBroker: Send + Sync {
    fn reserve(&self, req: LeaseRequest) -> std::result::Result<LeaseGrant, BrokerError>;
    fn heartbeat(
        &self,
        lease_id: &str,
        lease_epoch: u64,
        ttl_secs: u64,
    ) -> std::result::Result<LeaseGrant, BrokerError>;
    fn release(&self, lease_id: &str, lease_epoch: u64) -> std::result::Result<(), BrokerError>;
    fn is_active(&self, lease_id: &str, lease_epoch: u64) -> bool;
}

#[derive(Debug)]
struct LocalBrokerState {
    pool_caps: BTreeMap<String, usize>,
    next_epoch: u64,
    next_id: u64,
    leases: BTreeMap<String, LeaseRecord>,
    now_override_ms: Option<u64>,
}

#[derive(Debug, Clone)]
struct LeaseRecord {
    pool: String,
    holder: String,
    lease_epoch: u64,
    expires_at_unix_ms: u64,
    revoked: bool,
}

/// Thread-safe in-process [`LeaseBroker`] reference implementation with monotonic `lease_epoch`
/// and TTL expiry / stale-lease revocation.
pub struct LocalLeaseBroker {
    state: Mutex<LocalBrokerState>,
}

impl LocalLeaseBroker {
    pub fn new(pool_caps: BTreeMap<String, usize>) -> Self {
        Self {
            state: Mutex::new(LocalBrokerState {
                pool_caps,
                next_epoch: 1,
                next_id: 1,
                leases: BTreeMap::new(),
                now_override_ms: None,
            }),
        }
    }

    /// Overrides the broker clock in milliseconds since UNIX epoch (for deterministic TTL tests).
    pub fn set_now_ms(&self, now_ms: Option<u64>) {
        if let Ok(mut st) = self.state.lock() {
            st.now_override_ms = now_ms;
        }
    }

    fn current_ms(st: &LocalBrokerState) -> u64 {
        st.now_override_ms.unwrap_or_else(|| {
            SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or(Duration::ZERO).as_millis() as u64
        })
    }

    fn reap_expired(st: &mut LocalBrokerState, now: u64) {
        for rec in st.leases.values_mut() {
            if !rec.revoked && now >= rec.expires_at_unix_ms {
                rec.revoked = true;
            }
        }
    }
}

impl LeaseBroker for LocalLeaseBroker {
    fn reserve(&self, req: LeaseRequest) -> std::result::Result<LeaseGrant, BrokerError> {
        if req.pool.trim().is_empty() || req.holder.trim().is_empty() || req.ttl_secs == 0 {
            return Err(BrokerError::InvalidRequest {
                detail: "pool, holder, and positive ttl_secs are required".into(),
            });
        }
        let mut st = self.state.lock().map_err(|_| BrokerError::InvalidRequest { detail: "mutex poisoned".into() })?;
        let now = Self::current_ms(&st);
        Self::reap_expired(&mut st, now);
        let limit = st.pool_caps.get(&req.pool).copied().unwrap_or(0);
        let active_in_pool = st.leases.values().filter(|r| !r.revoked && r.pool == req.pool).count();
        if active_in_pool >= limit {
            return Err(BrokerError::PoolExhausted { pool: req.pool, limit });
        }
        let lease_epoch = st.next_epoch;
        st.next_epoch = st.next_epoch.saturating_add(1);
        let id_num = st.next_id;
        st.next_id = st.next_id.saturating_add(1);
        let lease_id = format!("lease_{id_num:08x}");
        let expires_at_unix_ms = now.saturating_add(req.ttl_secs.saturating_mul(1000));
        st.leases.insert(
            lease_id.clone(),
            LeaseRecord {
                pool: req.pool.clone(),
                holder: req.holder.clone(),
                lease_epoch,
                expires_at_unix_ms,
                revoked: false,
            },
        );
        Ok(LeaseGrant { lease_id, pool: req.pool, holder: req.holder, lease_epoch, expires_at_unix_ms })
    }

    fn heartbeat(
        &self,
        lease_id: &str,
        lease_epoch: u64,
        ttl_secs: u64,
    ) -> std::result::Result<LeaseGrant, BrokerError> {
        if ttl_secs == 0 {
            return Err(BrokerError::InvalidRequest { detail: "ttl_secs must be positive".into() });
        }
        let mut st = self.state.lock().map_err(|_| BrokerError::InvalidRequest { detail: "mutex poisoned".into() })?;
        let now = Self::current_ms(&st);
        Self::reap_expired(&mut st, now);
        let Some(rec) = st.leases.get_mut(lease_id) else {
            return Err(BrokerError::UnknownLease { lease_id: lease_id.to_string() });
        };
        if rec.revoked || rec.lease_epoch != lease_epoch {
            return Err(BrokerError::LeaseRevoked { lease_id: lease_id.to_string(), epoch: lease_epoch });
        }
        rec.expires_at_unix_ms = now.saturating_add(ttl_secs.saturating_mul(1000));
        Ok(LeaseGrant {
            lease_id: lease_id.to_string(),
            pool: rec.pool.clone(),
            holder: rec.holder.clone(),
            lease_epoch: rec.lease_epoch,
            expires_at_unix_ms: rec.expires_at_unix_ms,
        })
    }

    fn release(&self, lease_id: &str, lease_epoch: u64) -> std::result::Result<(), BrokerError> {
        let mut st = self.state.lock().map_err(|_| BrokerError::InvalidRequest { detail: "mutex poisoned".into() })?;
        let now = Self::current_ms(&st);
        Self::reap_expired(&mut st, now);
        let Some(rec) = st.leases.get_mut(lease_id) else {
            return Err(BrokerError::UnknownLease { lease_id: lease_id.to_string() });
        };
        if rec.revoked || rec.lease_epoch != lease_epoch {
            return Err(BrokerError::LeaseRevoked { lease_id: lease_id.to_string(), epoch: lease_epoch });
        }
        rec.revoked = true;
        Ok(())
    }

    fn is_active(&self, lease_id: &str, lease_epoch: u64) -> bool {
        let Ok(mut st) = self.state.lock() else {
            return false;
        };
        let now = Self::current_ms(&st);
        Self::reap_expired(&mut st, now);
        st.leases.get(lease_id).is_some_and(|r| !r.revoked && r.lease_epoch == lease_epoch)
    }
}
