//! Wave 3 (`BRO-4286`) `maestro-brokerd` integration & acceptance test suite (Spec §5 & §7 Wave 3).

use maestro_broker::{
    BillingClass, ExtendedBrokerError, ExtendedReserveRequest, PoolConfig, ReleaseMetrics, SqliteLeaseBroker,
    serve_unix,
};
use maestro_flow::store::LeaseBroker;
use serde_json::{Value, json};
use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::sync::Arc;
use tempfile::TempDir;
use tokio_util::sync::CancellationToken;

#[test]
fn t01_burst_100_concurrent_zero_overshoot_and_zero_payg_spend() {
    let tmp = TempDir::new().unwrap();
    let broker = Arc::new(SqliteLeaseBroker::open(tmp.path().join("broker.db")).unwrap());
    broker.seed_phase_a_if_empty().unwrap();

    let mut handles = Vec::new();
    for i in 0..100 {
        let b = Arc::clone(&broker);
        handles.push(std::thread::spawn(move || {
            b.reserve_ext(ExtendedReserveRequest {
                pool: None,
                min_tier: Some("T1".into()),
                exclude_vendors: Vec::new(),
                holder: format!("worker-{i}"),
                ttl_secs: 90,
                worker_pgid: None,
                worker_host: None,
                est_cost_usd: 0.0,
            })
        }));
    }
    let mut granted = Vec::new();
    let mut denied = 0usize;
    for h in handles {
        match h.join().unwrap() {
            Ok(g) => granted.push(g),
            Err(_) => denied += 1,
        }
    }
    assert_eq!(granted.len(), 20, "Phase A 6+2+2+5+5=20 slots must grant exactly 20 with 0 overshoots");
    assert_eq!(denied, 80);
    for g in &granted {
        assert_ne!(g.pool, "payg-overflow", "payg_api pool must NEVER be granted under Phase A $0 cap");
    }
    let st = broker.status().unwrap();
    assert_eq!(st.total_slots, 20);
    assert_eq!(st.active_leases_count, 20);
    assert_eq!(st.payg_api_usd, 0.0);
}

#[test]
fn t02_simulated_subscription_lockout_zero_payg_leak() {
    let tmp = TempDir::new().unwrap();
    let broker = SqliteLeaseBroker::open(tmp.path().join("broker.db")).unwrap();
    broker.seed_phase_a_if_empty().unwrap();

    // Put ALL 5 subscription pools into 429 cooldown simultaneously!
    for pool in ["mac", "nuc", "vps", "gcp-1", "gcp-2"] {
        broker.record_429(pool, 120).unwrap();
    }

    // Explicit reserve on payg-overflow MUST be mechanically refused (`budget_exhausted`).
    let err_exp = broker
        .reserve_ext(ExtendedReserveRequest {
            pool: Some("payg-overflow".into()),
            min_tier: None,
            exclude_vendors: Vec::new(),
            holder: "worker-payg".into(),
            ttl_secs: 90,
            worker_pgid: None,
            worker_host: None,
            est_cost_usd: 0.01,
        })
        .unwrap_err();
    assert!(matches!(err_exp, ExtendedBrokerError::BudgetExhausted { .. }), "got {err_exp:?}");

    // Failover reserve MUST also refuse rather than spilling into $0-capped payg_api!
    let err_fail = broker
        .reserve_ext(ExtendedReserveRequest {
            pool: None,
            min_tier: Some("T1".into()),
            exclude_vendors: Vec::new(),
            holder: "worker-failover".into(),
            ttl_secs: 90,
            worker_pgid: None,
            worker_host: None,
            est_cost_usd: 0.0,
        })
        .unwrap_err();
    assert!(matches!(err_fail, ExtendedBrokerError::NoEligiblePool { .. }), "got {err_fail:?}");
    assert_eq!(broker.status().unwrap().payg_api_usd, 0.0);
}

#[test]
fn t03_429_aimd_decrease_cooldown_and_additive_recovery() {
    let tmp = TempDir::new().unwrap();
    let broker = SqliteLeaseBroker::open(tmp.path().join("broker.db")).unwrap();
    broker.set_now_ms(Some(1_000_000));
    broker
        .upsert_pool(&PoolConfig {
            pool: "mac".into(),
            vendor: "anthropic".into(),
            tier: "T3".into(),
            billing_class: BillingClass::SubscriptionOrIncluded,
            cap: 6,
            monthly_usd_cap: 0.0,
        })
        .unwrap();

    // 429 feedback halves aimd_cap (6 -> 3) and activates 30s cooldown immediately.
    let ps = broker.record_429("mac", 30).unwrap();
    assert_eq!(ps.aimd_cap, 3);
    assert_eq!(ps.cooldown_remaining_ms, 30_000);

    let cd_err = broker
        .reserve_ext(ExtendedReserveRequest {
            pool: Some("mac".into()),
            min_tier: None,
            exclude_vendors: Vec::new(),
            holder: "w-cd".into(),
            ttl_secs: 90,
            worker_pgid: None,
            worker_host: None,
            est_cost_usd: 0.0,
        })
        .unwrap_err();
    assert!(matches!(cd_err, ExtendedBrokerError::Cooldown { .. }), "got {cd_err:?}");

    // Advance clock past cooldown: AIMD cap is 3 (4th concurrent reserve denied).
    broker.set_now_ms(Some(1_031_000));
    let mut grants = Vec::new();
    for i in 0..3 {
        grants.push(
            broker
                .reserve_ext(ExtendedReserveRequest {
                    pool: Some("mac".into()),
                    min_tier: None,
                    exclude_vendors: Vec::new(),
                    holder: format!("w-{i}"),
                    ttl_secs: 90,
                    worker_pgid: None,
                    worker_host: None,
                    est_cost_usd: 0.0,
                })
                .unwrap(),
        );
    }
    let full_err = broker
        .reserve_ext(ExtendedReserveRequest {
            pool: Some("mac".into()),
            min_tier: None,
            exclude_vendors: Vec::new(),
            holder: "w-over".into(),
            ttl_secs: 90,
            worker_pgid: None,
            worker_host: None,
            est_cost_usd: 0.0,
        })
        .unwrap_err();
    assert!(matches!(full_err, ExtendedBrokerError::PoolFull { cap: 3, .. }), "got {full_err:?}");

    // 5 consecutive clean releases after cooldown advance aimd_cap from 3 -> 4 (additive increase).
    for g in grants {
        broker.release_ext(&g.lease_id, g.lease_epoch, ReleaseMetrics::default()).unwrap();
    }
    for i in 3..5 {
        let g = broker
            .reserve_ext(ExtendedReserveRequest {
                pool: Some("mac".into()),
                min_tier: None,
                exclude_vendors: Vec::new(),
                holder: format!("w-{i}"),
                ttl_secs: 90,
                worker_pgid: None,
                worker_host: None,
                est_cost_usd: 0.0,
            })
            .unwrap();
        broker.release_ext(&g.lease_id, g.lease_epoch, ReleaseMetrics::default()).unwrap();
    }
    let st = broker.status().unwrap();
    let mac = st.pools.iter().find(|p| p.pool == "mac").unwrap();
    assert_eq!(mac.aimd_cap, 4, "5 clean releases post-cooldown must additively increase aimd_cap 3 -> 4");
}

#[test]
fn t04_ttl_expiry_stale_lease_epoch_revocation_and_kill_orphans() {
    let tmp = TempDir::new().unwrap();
    let broker = SqliteLeaseBroker::open(tmp.path().join("broker.db")).unwrap();
    broker.set_now_ms(Some(2_000_000));
    broker
        .upsert_pool(&PoolConfig {
            pool: "solo".into(),
            vendor: "google".into(),
            tier: "T3".into(),
            billing_class: BillingClass::SubscriptionOrIncluded,
            cap: 1,
            monthly_usd_cap: 0.0,
        })
        .unwrap();

    let g1 = broker
        .reserve_ext(ExtendedReserveRequest {
            pool: Some("solo".into()),
            min_tier: None,
            exclude_vendors: Vec::new(),
            holder: "worker-1".into(),
            ttl_secs: 90,
            worker_pgid: None,
            worker_host: None,
            est_cost_usd: 0.0,
        })
        .unwrap();
    assert!(broker.is_active(&g1.lease_id, g1.lease_epoch));

    // Heartbeat bumps epoch monotonically; stale epoch MUST be rejected!
    let g2 = broker.heartbeat_ext(&g1.lease_id, g1.lease_epoch, 90).unwrap();
    assert!(g2.lease_epoch > g1.lease_epoch);
    assert!(!broker.is_active(&g1.lease_id, g1.lease_epoch));
    assert!(broker.is_active(&g2.lease_id, g2.lease_epoch));
    assert!(matches!(
        broker.release_ext(&g1.lease_id, g1.lease_epoch, ReleaseMetrics::default()),
        Err(ExtendedBrokerError::StaleEpoch { .. })
    ));

    // Advance past 90s TTL: stale worker heartbeat/release rejected and slot reclaimed by worker-2!
    broker.set_now_ms(Some(2_095_000));
    assert!(!broker.is_active(&g2.lease_id, g2.lease_epoch));
    assert!(matches!(
        broker.heartbeat_ext(&g2.lease_id, g2.lease_epoch, 90),
        Err(ExtendedBrokerError::LeaseRevoked { .. })
    ));

    let g_next = broker
        .reserve_ext(ExtendedReserveRequest {
            pool: Some("solo".into()),
            min_tier: None,
            exclude_vendors: Vec::new(),
            holder: "worker-2".into(),
            ttl_secs: 90,
            worker_pgid: Some(999_999), // nonexistent dead PGID
            worker_host: Some(broker.local_host().to_string()),
            est_cost_usd: 0.0,
        })
        .unwrap();
    let reaped = broker.kill_orphans().unwrap();
    assert!(reaped.reaped_lease_ids.contains(&g_next.lease_id), "kill_orphans must reap dead-PGID lease");
    assert!(!broker.is_active(&g_next.lease_id, g_next.lease_epoch));
}

#[test]
fn t05_vendor_normalized_tier_preserving_failover() {
    let tmp = TempDir::new().unwrap();
    let broker = SqliteLeaseBroker::open(tmp.path().join("broker.db")).unwrap();
    broker.seed_phase_a_if_empty().unwrap();

    // Request min_tier=T3 excluding "claude-code" (normalizes to "anthropic" -> excludes mac & vps).
    let g = broker
        .reserve_ext(ExtendedReserveRequest {
            pool: None,
            min_tier: Some("T3".into()),
            exclude_vendors: vec!["claude-code".into()],
            holder: "p20-reviewer".into(),
            ttl_secs: 90,
            worker_pgid: None,
            worker_host: None,
            est_cost_usd: 0.0,
        })
        .unwrap();
    assert!(matches!(g.pool.as_str(), "nuc" | "gcp-1" | "gcp-2"), "must select T3 non-anthropic pool, got {}", g.pool);
}

#[test]
fn t06_war_room_pause_swarm_drain_wave_and_resume() {
    let tmp = TempDir::new().unwrap();
    let broker = SqliteLeaseBroker::open(tmp.path().join("broker.db")).unwrap();
    broker.seed_phase_a_if_empty().unwrap();

    let g1 = broker
        .reserve_ext(ExtendedReserveRequest {
            pool: Some("mac".into()),
            min_tier: None,
            exclude_vendors: Vec::new(),
            holder: "w1".into(),
            ttl_secs: 90,
            worker_pgid: None,
            worker_host: None,
            est_cost_usd: 0.0,
        })
        .unwrap();

    broker.pause_swarm().unwrap();
    assert!(matches!(
        broker.reserve_ext(ExtendedReserveRequest {
            pool: Some("mac".into()),
            min_tier: None,
            exclude_vendors: Vec::new(),
            holder: "w2".into(),
            ttl_secs: 90,
            worker_pgid: None,
            worker_host: None,
            est_cost_usd: 0.0,
        }),
        Err(ExtendedBrokerError::SwarmPaused)
    ));

    broker.resume_swarm().unwrap();
    broker.drain_wave().unwrap();
    assert!(matches!(
        broker.reserve_ext(ExtendedReserveRequest {
            pool: Some("mac".into()),
            min_tier: None,
            exclude_vendors: Vec::new(),
            holder: "w3".into(),
            ttl_secs: 90,
            worker_pgid: None,
            worker_host: None,
            est_cost_usd: 0.0,
        }),
        Err(ExtendedBrokerError::WaveDraining)
    ));
    // Active lease can still heartbeat and release cleanly during drain!
    let g1_hb = broker.heartbeat_ext(&g1.lease_id, g1.lease_epoch, 90).unwrap();
    broker
        .release_ext(
            &g1_hb.lease_id,
            g1_hb.lease_epoch,
            ReleaseMetrics { tokens_in: 1200, tokens_out: 400, cost_usd: 0.0 },
        )
        .unwrap();
    let st = broker.status().unwrap();
    assert_eq!(st.active_leases_count, 0);
    assert_eq!(st.total_tokens_in, 1200);
    assert_eq!(st.total_tokens_out, 400);
}

fn uds_http_json(sock: &std::path::Path, method: &str, path: &str, body: Option<&Value>) -> (u16, Value) {
    let mut stream = UnixStream::connect(sock).unwrap();
    let payload = body.map(|b| serde_json::to_string(b).unwrap()).unwrap_or_default();
    let req = format!(
        "{method} {path} HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
        payload.len()
    );
    stream.write_all(req.as_bytes()).unwrap();
    let mut resp = String::new();
    stream.read_to_string(&mut resp).unwrap();
    let (head, body_str) = resp.split_once("\r\n\r\n").unwrap_or_else(|| panic!("bad HTTP response: {resp:?}"));
    let status: u16 = head.lines().next().unwrap().split_whitespace().nth(1).unwrap().parse().unwrap();
    (status, serde_json::from_str(body_str).unwrap())
}

#[tokio::test]
async fn t07_live_uds_http_daemon_roundtrip_and_restart_recovery() {
    let tmp = TempDir::new().unwrap();
    let db_path = tmp.path().join("broker.db");
    let sock_path = tmp.path().join("broker.sock");

    let broker = SqliteLeaseBroker::open(&db_path).unwrap();
    broker.seed_phase_a_if_empty().unwrap();
    let cancel = CancellationToken::new();
    let srv_handle = tokio::spawn(serve_unix(broker, sock_path.clone(), cancel.clone()));

    // Wait for socket creation
    for _ in 0..50 {
        if sock_path.exists() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    let mode = std::fs::metadata(&sock_path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600, "broker.sock must be owner-only 0600");

    let sock_c = sock_path.clone();
    let (lease_id, lease_epoch) = tokio::task::spawn_blocking(move || {
        let (st_h, h) = uds_http_json(&sock_c, "GET", "/v1/health", None);
        assert_eq!(st_h, 200);
        assert_eq!(h["total_slots"], 20);

        let (st_r, r) = uds_http_json(
            &sock_c,
            "POST",
            "/v1/reserve",
            Some(&json!({"min_tier": "T2", "holder": "uds-worker-1", "ttl_secs": 90})),
        );
        assert_eq!(st_r, 200);
        assert_eq!(r["ok"], true);
        let lid = r["lease_id"].as_str().unwrap().to_string();
        let ep = r["lease_epoch"].as_u64().unwrap();

        let (st_v, v) =
            uds_http_json(&sock_c, "POST", "/v1/verify", Some(&json!({"lease_id": lid, "lease_epoch": ep})));
        assert_eq!(st_v, 200);
        assert_eq!(v["active"], true);

        let (st_s, s) = uds_http_json(&sock_c, "GET", "/v1/status", None);
        assert_eq!(st_s, 200);
        assert!(serde_json::to_vec(&s).unwrap().len() <= 65_536, "status JSON must stay <= 65,536 B");
        (lid, ep)
    })
    .await
    .unwrap();

    // Stop daemon and restart against the SAME SQLite-WAL DB -> lease MUST survive restart!
    cancel.cancel();
    srv_handle.await.unwrap().unwrap();

    let broker2 = SqliteLeaseBroker::open(&db_path).unwrap();
    let cancel2 = CancellationToken::new();
    let srv2 = tokio::spawn(serve_unix(broker2, sock_path.clone(), cancel2.clone()));
    for _ in 0..50 {
        if sock_path.exists() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    let sock_c2 = sock_path.clone();
    tokio::task::spawn_blocking(move || {
        let (st_v2, v2) = uds_http_json(
            &sock_c2,
            "POST",
            "/v1/verify",
            Some(&json!({"lease_id": lease_id, "lease_epoch": lease_epoch})),
        );
        assert_eq!(st_v2, 200);
        assert_eq!(v2["active"], true, "SQLite-WAL lease must survive daemon restart");

        let (st_rel, rel) = uds_http_json(
            &sock_c2,
            "POST",
            "/v1/release",
            Some(&json!({"lease_id": lease_id, "lease_epoch": lease_epoch, "tokens_in": 500, "tokens_out": 200, "cost_usd": 0.0})),
        );
        assert_eq!(st_rel, 200);
        assert_eq!(rel["ok"], true);
    })
    .await
    .unwrap();

    cancel2.cancel();
    srv2.await.unwrap().unwrap();
}

#[test]
fn t08_multi_connection_concurrent_burst_zero_overshoot() {
    let tmp = TempDir::new().unwrap();
    let db_path = tmp.path().join("multi.db");
    let seed = SqliteLeaseBroker::open(&db_path).unwrap();
    seed.seed_phase_a_if_empty().unwrap();
    drop(seed);

    // 10 independent SQLite connections racing across 10 threads (100 total reserves)
    let mut handles = Vec::new();
    for t in 0..10 {
        let p = db_path.clone();
        handles.push(std::thread::spawn(move || {
            let conn = SqliteLeaseBroker::open(&p).unwrap();
            let mut ok = 0usize;
            for j in 0..10 {
                if conn
                    .reserve_ext(ExtendedReserveRequest {
                        pool: None,
                        min_tier: Some("T1".into()),
                        exclude_vendors: Vec::new(),
                        holder: format!("mc-{t}-{j}"),
                        ttl_secs: 90,
                        worker_pgid: None,
                        worker_host: None,
                        est_cost_usd: 0.0,
                    })
                    .is_ok()
                {
                    ok += 1;
                }
            }
            ok
        }));
    }
    let total_granted: usize = handles.into_iter().map(|h| h.join().unwrap()).sum();
    assert_eq!(total_granted, 20, "10 independent SQLite-WAL connections must grant exactly 20/20 with 0 overshoots");
}

#[test]
fn t09_kill_orphans_preserves_remote_host_leases_and_reaps_local_dead_pgid() {
    let tmp = TempDir::new().unwrap();
    let broker = SqliteLeaseBroker::open_with_options(tmp.path().join("host.db"), true, "mac-main".into()).unwrap();
    broker.seed_phase_a_if_empty().unwrap();

    // Remote worker on NUC with a PGID nonexistent on mac-main MUST NOT be reaped!
    let remote = broker
        .reserve_ext(ExtendedReserveRequest {
            pool: Some("nuc".into()),
            min_tier: None,
            exclude_vendors: Vec::new(),
            holder: "nuc-worker".into(),
            ttl_secs: 90,
            worker_pgid: Some(999_998),
            worker_host: Some("nuc-box".into()),
            est_cost_usd: 0.0,
        })
        .unwrap();

    // Local worker on mac-main with dead PGID MUST be reaped!
    let local_dead = broker
        .reserve_ext(ExtendedReserveRequest {
            pool: Some("mac".into()),
            min_tier: None,
            exclude_vendors: Vec::new(),
            holder: "mac-dead".into(),
            ttl_secs: 90,
            worker_pgid: Some(999_999),
            worker_host: Some("mac-main".into()),
            est_cost_usd: 0.0,
        })
        .unwrap();

    let res = broker.kill_orphans().unwrap();
    assert!(res.reaped_lease_ids.contains(&local_dead.lease_id), "dead local PGID must be reaped");
    assert!(
        !res.reaped_lease_ids.contains(&remote.lease_id),
        "remote host worker must NEVER be reaped by local PGID probe"
    );
    assert!(broker.is_active(&remote.lease_id, remote.lease_epoch));
    assert!(!broker.is_active(&local_dead.lease_id, local_dead.lease_epoch));
}

#[test]
fn t10_phase_a_lock_rejects_runtime_pool_override_and_reclassification() {
    let tmp = TempDir::new().unwrap();
    let broker = SqliteLeaseBroker::open(tmp.path().join("phase_a.db")).unwrap();
    broker.seed_phase_a_if_empty().unwrap();

    // 1. Attempting to raise payg-overflow cap > $0.00 while phase_a_lock=true MUST fail closed!
    let err_cap = broker
        .upsert_pool(&PoolConfig {
            pool: "payg-overflow".into(),
            vendor: "anthropic".into(),
            tier: "T3".into(),
            billing_class: BillingClass::PaygApi,
            cap: 16,
            monthly_usd_cap: 50.0,
        })
        .unwrap_err();
    assert!(matches!(err_cap, ExtendedBrokerError::BudgetExhausted { .. }), "got {err_cap:?}");

    // 2. Attempting to reclassify payg-overflow -> subscription_or_included while phase_a_lock=true MUST fail closed!
    let err_reclass = broker
        .upsert_pool(&PoolConfig {
            pool: "payg-overflow".into(),
            vendor: "anthropic".into(),
            tier: "T3".into(),
            billing_class: BillingClass::SubscriptionOrIncluded,
            cap: 16,
            monthly_usd_cap: 0.0,
        })
        .unwrap_err();
    assert!(matches!(err_reclass, ExtendedBrokerError::Invalid { .. }), "got {err_reclass:?}");
}

#[tokio::test]
async fn t11_tcp_rejects_unauthenticated_non_loopback_and_uds_refuses_regular_file() {
    let tmp = TempDir::new().unwrap();
    let db = tmp.path().join("net.db");
    let broker = SqliteLeaseBroker::open(&db).unwrap();
    let cancel = CancellationToken::new();

    // 1. Non-loopback TCP without auth_token MUST be refused at startup
    let non_loopback: std::net::SocketAddr = "0.0.0.0:0".parse().unwrap();
    let err = maestro_broker::serve_tcp(broker.clone(), non_loopback, None, cancel.clone()).await.unwrap_err();
    assert!(err.to_string().contains("auth-token"), "expected auth-token error, got {err}");

    // 2. serve_unix MUST refuse to unlink a regular file (such as broker.db)
    let err_uds = serve_unix(broker, db.clone(), cancel).await.unwrap_err();
    assert!(err_uds.to_string().contains("non-socket"), "expected non-socket refusal, got {err_uds}");
    assert!(db.exists(), "regular file must NEVER be deleted by serve_unix");
}

#[test]
fn t12_aimd_once_per_window_inflight_budget_and_byte_safe_chunked_decoder() {
    let tmp = TempDir::new().unwrap();
    // Phase B broker (phase_a_lock = false) to verify in-flight est_cost_usd accounting
    let broker = SqliteLeaseBroker::open_with_options(tmp.path().join("phase_b.db"), false, "local".into()).unwrap();
    broker.set_now_ms(Some(5_000_000));
    broker
        .upsert_pool(&PoolConfig {
            pool: "b-payg".into(),
            vendor: "anthropic".into(),
            tier: "T3".into(),
            billing_class: BillingClass::PaygApi,
            cap: 8,
            monthly_usd_cap: 1.0,
        })
        .unwrap();

    // Two concurrent $0.60 reservations: first succeeds, second MUST fail (in-flight $0.60 + $0.60 > $1.00)!
    let _g1 = broker
        .reserve_ext(ExtendedReserveRequest {
            pool: Some("b-payg".into()),
            min_tier: None,
            exclude_vendors: Vec::new(),
            holder: "w1".into(),
            ttl_secs: 90,
            worker_pgid: None,
            worker_host: None,
            est_cost_usd: 0.60,
        })
        .unwrap();
    let err_over = broker
        .reserve_ext(ExtendedReserveRequest {
            pool: Some("b-payg".into()),
            min_tier: None,
            exclude_vendors: Vec::new(),
            holder: "w2".into(),
            ttl_secs: 90,
            worker_pgid: None,
            worker_host: None,
            est_cost_usd: 0.60,
        })
        .unwrap_err();
    assert!(matches!(err_over, ExtendedBrokerError::BudgetExhausted { .. }), "got {err_over:?}");

    // Repeated 429s within the same cooldown window MUST only halve aimd_cap once (8 -> 4, NOT 8 -> 4 -> 2)!
    let p1 = broker.record_429("b-payg", 60).unwrap();
    assert_eq!(p1.aimd_cap, 4);
    assert_eq!(p1.cooldown_remaining_ms, 60_000);
    let p2 = broker.record_429("b-payg", 10).unwrap();
    assert_eq!(p2.aimd_cap, 4, "in-window 429 must not compound-halve aimd_cap");
    assert_eq!(p2.cooldown_remaining_ms, 60_000, "cooldown_remaining_ms must reflect stored MAX cooldown");

    // Byte-safe chunked decoder handles ;ext AND multi-byte UTF-8 ("é" = 0xC3 0xA9) split across chunks!
    let chunked = b"2;ext=1\r\n{\"a\":\"\xC3\r\n3\r\n\xA9\"}\r\n0\r\n\r\n";
    let _ = chunked; // exact lengths below:
    let part1 = b"{\"a\":\"\xC3"; // 7 bytes
    let part2 = b"\xA9\"}"; // 3 bytes
    let mut wire = Vec::new();
    wire.extend_from_slice(b"7;ext=foo\r\n");
    wire.extend_from_slice(part1);
    wire.extend_from_slice(b"\r\n3\r\n");
    wire.extend_from_slice(part2);
    wire.extend_from_slice(b"\r\n0\r\n\r\n");
    let decoded = maestro_broker::client::decode_chunked_bytes(&wire).unwrap();
    assert_eq!(std::str::from_utf8(&decoded).unwrap(), "{\"a\":\"é\"}");
}
