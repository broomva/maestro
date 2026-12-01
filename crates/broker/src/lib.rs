//! `maestro-broker` — SQLite-WAL atomic quota & slot lease broker (`maestro-brokerd`) for Flow
//! Kernel v11 Wave 3 (Spec §5 / §7 Wave 3, `BRO-4286`).
//!
//! Guarantees:
//! - Zero overshoot across concurrent burst reserve calls (`BEGIN IMMEDIATE` SQLite-WAL transactions).
//! - 90 s default TTL + monotonic `lease_epoch` revocation so stale/zombie workers are rejected.
//! - Host-scoped orphan PGID reaping (never probes remote-host PGIDs on the broker host).
//! - Sub-minute 429 AIMD feedback (once-per-cooldown-window multiplicative decrease, additive recovery).
//! - Startup-immutable Phase A `$0.00` `payg_api` lock (`phase_a_lock = true` rejects both admission
//!   and runtime upserts attempting to lift or reclassify `payg_api` pools).
//! - Vendor-normalized tier-preserving failover (`vendor_of` + `T0..T3` rank).
//! - War-Room controls (`pause-swarm`, `resume-swarm`, `drain-wave`, `kill-orphans`) and status
//!   JSON strictly bounded to `<= 65,536 B`.

pub mod client;
pub mod server;
pub mod store;

pub use server::{BrokerServerConfig, serve_tcp, serve_unix};
pub use store::{
    BillingClass, BrokerStatus, ExtendedBrokerError, ExtendedReserveRequest, KillOrphansResult, PoolConfig, PoolStatus,
    ReleaseMetrics, SqliteLeaseBroker, default_phase_a_pools,
};
