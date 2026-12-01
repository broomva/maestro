//! `maestro-broker` — SQLite-WAL atomic quota & slot lease broker (`maestro-brokerd`) for Flow
//! Kernel v11 Wave 3 (Spec §5 / §7 Wave 3, `BRO-4286`).
//!
//! Guarantees:
//! - Zero overshoot under concurrent burst reserve calls (`BEGIN IMMEDIATE` SQLite-WAL transactions).
//! - 90 s default TTL + monotonic `lease_epoch` revocation so stale/zombie workers are rejected.
//! - Sub-minute 429 AIMD feedback (multiplicative decrease + cooldown, additive recovery on clean
//!   releases) propagated immediately across all callers.
//! - Phase A `$0.00` incremental API spend lock: `payg_api` pools default to `monthly_usd_cap = 0.0`
//!   and are mechanically refused on admission even under total subscription lockout.
//! - Vendor-normalized tier-preserving failover (`vendor_of` + `T0..T3` rank).
//! - War-Room controls: `pause-swarm`, `resume-swarm`, `drain-wave`, `kill-orphans`, and bounded
//!   status telemetry (`<= 65,536 B`).

pub mod client;
pub mod server;
pub mod store;

pub use server::{BrokerServerConfig, serve_tcp, serve_unix};
pub use store::{
    BillingClass, BrokerStatus, ExtendedBrokerError, ExtendedReserveRequest, KillOrphansResult, PoolConfig, PoolStatus,
    ReleaseMetrics, SqliteLeaseBroker, default_phase_a_pools,
};
