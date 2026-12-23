use maestro_hosts::{DirectRegistry, PaseoRegistry, SurfaceRegistry, T3Registry};
use maestro_mcp::{MaestroServer, call_with_hosts};
use maestro_store::{Paths, Store, TreeSource, views};
use rmcp::handler::server::ServerHandler;
use serde_json::json;
use std::path::Path;
use std::process::Command;

fn write(path: &Path, body: &str) {
    if let Some(p) = path.parent() {
        std::fs::create_dir_all(p).unwrap();
    }
    std::fs::write(path, body).unwrap();
}

fn minimal_store(root: &Path) -> Store {
    let paths = Paths::under(root);
    std::fs::create_dir_all(paths.workspace.join(".broomva/asks")).unwrap();
    std::fs::create_dir_all(paths.workspace.join(".broomva/initiatives")).unwrap();
    std::fs::create_dir_all(paths.workspace.join(".broomva/loops")).unwrap();
    std::fs::create_dir_all(&paths.work_root).unwrap();
    std::fs::create_dir_all(&paths.fleet_state).unwrap();
    write(&paths.ticks_ledger(), "");
    Store::new(paths, TreeSource::WorkingTree)
}

#[test]
fn t3_and_git_worktree_cwd_resolution_handles_local_and_remote_paths() {
    let tmp = tempfile::tempdir().unwrap();
    let ws = tmp.path().join("broomva");
    std::fs::create_dir_all(ws.join(".git/worktrees/ws-wt")).unwrap();
    std::fs::create_dir_all(ws.join("core/maestro/.git/worktrees/wt-1")).unwrap();
    write(&ws.join("core/maestro/.git/worktrees/wt-1/commondir"), "../..\n");
    write(&ws.join("core/maestro/.git/worktrees/wt-1/HEAD"), "ref: refs/heads/feat/context-v2\n");
    write(&ws.join(".git/worktrees/ws-wt/commondir"), "../..\n");

    // 1. On-disk external T3 worktree pointing at core/maestro via gitdir + commondir.
    let ext_maestro_wt = tmp.path().join("dot-t3/worktrees/maestro/t3-abc");
    std::fs::create_dir_all(ext_maestro_wt.join("crates/mcp")).unwrap();
    write(
        &ext_maestro_wt.join(".git"),
        &format!("gitdir: {}\n", ws.join("core/maestro/.git/worktrees/wt-1").display()),
    );
    assert_eq!(views::project_of(&ext_maestro_wt.join("crates/mcp"), &ws).as_deref(), Some("maestro"));
    assert_eq!(
        views::branch_of_in_workspace(&ext_maestro_wt.join("crates/mcp"), &ws).as_deref(),
        Some("feat/context-v2")
    );

    // 2. On-disk external worktree of the workspace itself resolves to None (not a sub-project).
    let ext_ws_wt = tmp.path().join("dot-t3/worktrees/broomva/t3-ws");
    std::fs::create_dir_all(ext_ws_wt.join("docs/notes")).unwrap();
    write(&ext_ws_wt.join(".git"), &format!("gitdir: {}\n", ws.join(".git/worktrees/ws-wt").display()));
    assert_eq!(views::project_of(&ext_ws_wt.join("docs/notes"), &ws), None);

    // 3. Nested repo inside an external workspace worktree resolves to the nested repo.
    let nested_wt = ext_ws_wt.join("core/maestro");
    std::fs::create_dir_all(nested_wt.join("src")).unwrap();
    write(&nested_wt.join(".git"), &format!("gitdir: {}\n", ws.join("core/maestro/.git/worktrees/wt-1").display()));
    assert_eq!(views::project_of(&nested_wt.join("src"), &ws).as_deref(), Some("maestro"));

    // 4. Non-local T3 worktree path patterns (macOS /Volumes/.../dot-t3 and ~/.t3).
    assert_eq!(
        views::project_of(Path::new("/Volumes/Broomva/home/dot-t3/worktrees/maestro/t3-999/crates"), &ws).as_deref(),
        Some("maestro")
    );
    assert_eq!(views::project_of(Path::new("/Users/dev/.t3/worktrees/life/t3-xyz"), &ws).as_deref(), Some("life"));
    assert_eq!(
        views::project_of(Path::new("/Volumes/Broomva/home/dot-t3/worktrees/broomva/t3-999/core/maestro/src"), &ws)
            .as_deref(),
        Some("maestro")
    );
    assert_eq!(
        views::project_of(Path::new("/Volumes/Broomva/home/dot-t3/worktrees/broomva/t3-999/research/notes"), &ws),
        None
    );

    // 5. Unrelated non-existent path stays None.
    assert_eq!(views::project_of(Path::new("/tmp/nowhere/random"), &ws), None);
}

#[test]
fn strict_scope_filtering_and_compact_rendering_drop_unrelated_holds_loops_and_boilerplate() {
    let tmp = tempfile::tempdir().unwrap();
    let store = minimal_store(tmp.path());
    let ws = &store.paths.workspace;

    // Initiative for maestro linked by repo path (id differs from repo name to test repo-basename resolution).
    write(
        &ws.join(".broomva/initiatives/maestro-prod.yaml"),
        "id: maestro-prod\ntitle: Maestro Production\nintent: Ship high-signal context.\nstated: 2026-12-01\nstatus: active\ndriver: owner\nnext_action: Ship context v2.\nlinks:\n  repos: [core/maestro]\n  asks: [maestro-arc.yaml]\n",
    );

    // Unrelated personal holds ledger (must NEVER leak into a maestro-scoped call).
    write(
        &ws.join(".broomva/asks/coordinator-owner-needs.yaml"),
        "arc: owner-needs\nasks:\n  - id: income-1\n    ask: Review income-search leads?\n    class: decision\n    gates: [outreach]\n    blocking: true\n    project: income-search\n  - id: personal-unscoped\n    ask: Renew passport?\n    class: decision\n    gates: [admin]\n    blocking: true\n",
    );
    // Maestro-scoped ledger with no open holds right now.
    write(&ws.join(".broomva/asks/maestro-arc.yaml"), "arc: maestro-arc\nasks: []\n");
    // Overdue workspace-wide loop and unrelated initiative loop (neither should leak into maestro scope).
    write(
        &ws.join(".broomva/loops/income-search-weekly.yaml"),
        "id: income-search-weekly\ntitle: Income search weekly\npurpose: Leads\nowner: coordinator\nscope: broomva\ninitiative: income-search\nsubstrate: {kind: launchd, ref: com.example.income}\ncadence: weekly\ncontract: {produces: ticks}\nreview_by: '2020-01-01'\n",
    );
    write(
        &ws.join(".broomva/loops/disk-janitor.yaml"),
        "id: disk-janitor\ntitle: Disk janitor\npurpose: Cleanup\nowner: owner\nscope: broomva\nsubstrate: {kind: launchd, ref: com.example.disk}\ncadence: weekly\ncontract: {produces: ticks}\nreview_by: '2020-01-01'\n",
    );

    // Clean scoped call via T3 worktree path.
    let v = call_with_hosts(
        &store,
        &SurfaceRegistry::default(),
        "maestro_context",
        json!({ "cwd": "/Volumes/Broomva/home/dot-t3/worktrees/maestro/t3-clean" }),
    )
    .unwrap();
    let pkt = &v["packet"];
    let md = v["markdown"].as_str().unwrap();
    assert_eq!(pkt["scope"]["project"], "maestro");
    assert_eq!(pkt["scope"]["initiative"], "maestro-prod");
    assert_eq!(pkt["needs_you"], 2, "global total preserved in structured packet");
    assert_eq!(pkt["needs"].as_array().unwrap().len(), 0, "unrelated holds filtered out");
    assert!(pkt.get("loops").is_none(), "unrelated overdue loops filtered out");
    assert!(!md.contains("income-search"), "personal holds must not leak:\n{md}");
    assert!(!md.contains("Renew passport"), "workspace holds must not leak:\n{md}");
    assert!(!md.contains("disk-janitor"), "unrelated loops must not leak:\n{md}");
    assert!(!md.contains("### Standing rules"), "boilerplate omitted by default:\n{md}");
    assert!(!md.contains("A8:"), "static A8 boilerplate omitted by default:\n{md}");

    // Verbose flag restores standing rules boilerplate and global hold count.
    let vv = call_with_hosts(
        &store,
        &SurfaceRegistry::default(),
        "maestro_context",
        json!({ "cwd": "/Volumes/Broomva/home/dot-t3/worktrees/maestro/t3-clean", "verbose": true }),
    )
    .unwrap();
    let vmd = vv["markdown"].as_str().unwrap();
    assert!(vmd.contains("### Standing rules"));
    assert!(vmd.contains("A8:"));
    assert!(vmd.contains("2 open holds (0 in this scope)"));

    // Clean scope with no initiative renders in <= 4 lines.
    let clean =
        call_with_hosts(&store, &SurfaceRegistry::default(), "maestro_context", json!({ "project": "fresh-repo" }))
            .unwrap();
    let cmd = clean["markdown"].as_str().unwrap();
    assert!(cmd.contains("clean"), "{cmd}");
    assert!(cmd.lines().count() <= 4, "expected <= 4 lines, got:\n{cmd}");

    // Server instructions guide conditional invocation rather than eager per-prompt calls.
    let server = MaestroServer::new(store);
    let instr = server.get_info().instructions.unwrap();
    assert!(instr.contains("coordinating across parallel lanes"), "{instr}");
    assert!(instr.contains("skip it on casual"), "{instr}");
}

#[test]
fn live_peers_collisions_and_active_prs_from_t3_sqlite_and_other_surfaces() {
    let tmp = tempfile::tempdir().unwrap();
    let store = minimal_store(tmp.path());
    let ws = &store.paths.workspace;

    // Create on-disk worktrees for caller and peer on the same branch, plus an unrelated repo.
    std::fs::create_dir_all(ws.join("core/maestro/.git/worktrees/wt-self")).unwrap();
    write(&ws.join("core/maestro/.git/worktrees/wt-self/commondir"), "../..\n");
    write(&ws.join("core/maestro/.git/worktrees/wt-self/HEAD"), "ref: refs/heads/feat/ctx\n");
    let wt_self = tmp.path().join("wt-self");
    std::fs::create_dir_all(&wt_self).unwrap();
    write(&wt_self.join(".git"), &format!("gitdir: {}\n", ws.join("core/maestro/.git/worktrees/wt-self").display()));

    std::fs::create_dir_all(ws.join("core/maestro/.git/worktrees/wt-peer")).unwrap();
    write(&ws.join("core/maestro/.git/worktrees/wt-peer/commondir"), "../..\n");
    write(&ws.join("core/maestro/.git/worktrees/wt-peer/HEAD"), "ref: refs/heads/feat/ctx\n");
    let wt_peer = tmp.path().join("wt-peer");
    std::fs::create_dir_all(&wt_peer).unwrap();
    write(&wt_peer.join(".git"), &format!("gitdir: {}\n", ws.join("core/maestro/.git/worktrees/wt-peer").display()));

    // Build a real T3 SQLite database with threads + projection_thread_pull_requests.
    let t3_root = tmp.path().join("t3-home");
    let db_path = t3_root.join("userdata/statev2.sqlite");
    std::fs::create_dir_all(db_path.parent().unwrap()).unwrap();
    let py = r#"
import json, sqlite3, sys
db, wt_self, wt_peer = sys.argv[1], sys.argv[2], sys.argv[3]
conn = sqlite3.connect(db)
conn.executescript("""
CREATE TABLE projection_projects (project_id TEXT PRIMARY KEY, workspace_root TEXT NOT NULL);
CREATE TABLE orchestration_v2_projection_threads (
  thread_id TEXT PRIMARY KEY, project_id TEXT NOT NULL, title TEXT NOT NULL,
  default_provider TEXT NOT NULL, created_at TEXT NOT NULL, updated_at TEXT NOT NULL,
  archived_at TEXT, deleted_at TEXT, payload_json TEXT NOT NULL
);
CREATE TABLE projection_thread_pull_requests (
  thread_id TEXT NOT NULL, host TEXT NOT NULL, repository TEXT NOT NULL,
  number INTEGER NOT NULL, url TEXT NOT NULL, source TEXT NOT NULL,
  linked_at TEXT NOT NULL, snapshot_json TEXT, stack_json TEXT,
  PRIMARY KEY (thread_id, host, repository, number)
);
""")
conn.execute("INSERT INTO projection_projects VALUES ('p1', ?)", (wt_self,))
# Self thread
conn.execute(
  "INSERT INTO orchestration_v2_projection_threads VALUES (?,?,?,?,?,?,NULL,NULL,?)",
  ("mcp:self", "p1", "My own thread", "codex", "2026-12-20T00:00:00Z", "2026-12-22T10:00:00Z",
   json.dumps({"worktreePath": wt_self, "branch": "feat/ctx", "status": "running"}))
)
# Colliding peer on same branch + open PR
conn.execute(
  "INSERT INTO orchestration_v2_projection_threads VALUES (?,?,?,?,?,?,NULL,NULL,?)",
  ("mcp:peer-branch", "p1", "Competing context PR", "claudeAgent", "2026-12-20T00:00:00Z", "2026-12-22T09:00:00Z",
   json.dumps({"worktreePath": wt_peer, "branch": "feat/ctx", "status": "running"}))
)
# Non-colliding peer on same repo, main branch
conn.execute(
  "INSERT INTO orchestration_v2_projection_threads VALUES (?,?,?,?,?,?,NULL,NULL,?)",
  ("mcp:peer-main", "p1", "Docs cleanup", "codex", "2026-12-20T00:00:00Z", "2026-12-22T08:00:00Z",
   json.dumps({"worktreePath": "/Volumes/Broomva/home/dot-t3/worktrees/maestro/t3-docs", "branch": "main", "status": "idle"}))
)
# Unrelated repo peer (must be excluded)
conn.execute(
  "INSERT INTO orchestration_v2_projection_threads VALUES (?,?,?,?,?,?,NULL,NULL,?)",
  ("mcp:other-repo", "p1", "Unrelated work", "codex", "2026-12-20T00:00:00Z", "2026-12-22T08:00:00Z",
   json.dumps({"worktreePath": "/Volumes/Broomva/home/dot-t3/worktrees/other-app/t3-1", "branch": "feat/ctx", "status": "running"}))
)
# Open PR on maestro (included)
conn.execute(
  "INSERT INTO projection_thread_pull_requests VALUES (?,?,?,?,?,?,?,?,'{}')",
  ("mcp:peer-branch", "github.com", "broomva/maestro", 101, "https://github.com/broomva/maestro/pull/101", "linked",
   "2026-12-22T09:00:00Z",
   json.dumps({"state": "open", "title": "Context packet v2", "headRefName": "feat/ctx",
               "checksState": "passing", "reviewDecision": "approved", "mergeable": "clean"}))
)
# Merged PR on maestro (excluded)
conn.execute(
  "INSERT INTO projection_thread_pull_requests VALUES (?,?,?,?,?,?,?,?,'{}')",
  ("mcp:peer-main", "github.com", "broomva/maestro", 95, "https://github.com/broomva/maestro/pull/95", "linked",
   "2026-12-20T09:00:00Z", json.dumps({"state": "merged", "title": "Old PR"}))
)
# Open PR on another repo (excluded)
conn.execute(
  "INSERT INTO projection_thread_pull_requests VALUES (?,?,?,?,?,?,?,?,'{}')",
  ("mcp:other-repo", "github.com", "broomva/other-app", 7, "https://github.com/broomva/other-app/pull/7", "linked",
   "2026-12-22T08:00:00Z", json.dumps({"state": "open", "title": "Other repo PR"}))
)
conn.commit()
"#;
    let status = Command::new("python3").args(["-c", py]).arg(&db_path).arg(&wt_self).arg(&wt_peer).status().unwrap();
    assert!(status.success());

    // Also add a Direct peer sharing the exact same worktree as self.
    let direct_file = tmp.path().join("direct.json");
    write(
        &direct_file,
        &json!([{ "id": "dir-same-wt", "cwd": wt_self.display().to_string(), "token": "tok-1", "liveness": "live", "harness": "codex" }]).to_string(),
    );
    let paseo_dir = tmp.path().join("paseo-agents");
    std::fs::create_dir_all(&paseo_dir).unwrap();

    let hosts = SurfaceRegistry::new(
        Some(PaseoRegistry::new(&paseo_dir)),
        Some(T3Registry::new(&t3_root)),
        Some(DirectRegistry::from_file(&direct_file)),
    );

    let v = call_with_hosts(
        &store,
        &hosts,
        "maestro_context",
        json!({ "cwd": wt_self.display().to_string(), "session": "mcp:self" }),
    )
    .unwrap();
    let pkt = &v["packet"];
    let peers = pkt["peers"].as_array().unwrap();
    assert_eq!(peers.len(), 3, "two colliding peers + one idle maestro peer; self and other-repo excluded: {peers:?}");
    assert!(!peers.iter().any(|p| p["session"].as_str().unwrap().contains("mcp:self")));
    assert!(!peers.iter().any(|p| p["session"].as_str().unwrap().contains("mcp:other-repo")));

    // First two peers must be the colliding ones (sorted ahead of non-colliding peer-main).
    let branch_peer = peers.iter().find(|p| p["session"].as_str().unwrap().contains("mcp:peer-branch")).unwrap();
    let cols: Vec<&str> = branch_peer["collisions"].as_array().unwrap().iter().filter_map(|v| v.as_str()).collect();
    assert!(cols.contains(&"same-branch"), "{branch_peer}");
    assert!(cols.contains(&"same-pr"), "{branch_peer}");
    assert_eq!(branch_peer["pr_numbers"], json!([101]));

    let wt_direct = peers.iter().find(|p| p["session"].as_str().unwrap().contains("dir-same-wt")).unwrap();
    let dcols: Vec<&str> = wt_direct["collisions"].as_array().unwrap().iter().filter_map(|v| v.as_str()).collect();
    assert!(dcols.contains(&"same-worktree"), "{wt_direct}");
    assert!(dcols.contains(&"same-branch"), "{wt_direct}");

    let main_peer = peers.iter().find(|p| p["session"].as_str().unwrap().contains("mcp:peer-main")).unwrap();
    assert!(main_peer.get("collisions").is_none(), "main branch in separate worktree is not a collision: {main_peer}");

    // Active PRs: only open maestro PR #101 (merged #95 and other-app #7 excluded).
    let prs = pkt["pull_requests"].as_array().unwrap();
    assert_eq!(prs.len(), 1, "{prs:?}");
    assert_eq!(prs[0]["repository"], "broomva/maestro");
    assert_eq!(prs[0]["number"], 101);
    assert_eq!(prs[0]["checks"], "passing");
    assert_eq!(prs[0]["review"], "approved");
    assert_eq!(prs[0]["mergeable"], "clean");

    let md = v["markdown"].as_str().unwrap();
    assert!(md.contains("### Peers & collisions"), "{md}");
    assert!(md.contains("[COLLISION:"), "{md}");
    assert!(md.contains("### Active PRs"), "{md}");
    assert!(md.contains("`broomva/maestro#101`"), "{md}");
}

#[test]
fn recent_decisions_preauth_capacity_papercuts_and_rules_are_scoped_and_surface_degraded_sources() {
    let tmp = tempfile::tempdir().unwrap();
    let mut store = minimal_store(tmp.path());
    let ws = store.paths.workspace.clone();

    let today = jiff::Timestamp::now();
    let recent_ts = jiff::Timestamp::from_second(today.as_second() - 2 * 86_400).unwrap().to_string();
    let stale_ts = jiff::Timestamp::from_second(today.as_second() - 40 * 86_400).unwrap().to_string();

    // 1. Recent vs stale vs other-project answered asks.
    write(
        &ws.join(".broomva/asks/decisions.yaml"),
        &format!(
            "arc: maestro-decisions\nasks:\n\
             - id: d-recent\n  ask: Keep standing rules opt-in?\n  class: decision\n  gates: [ctx]\n  blocking: false\n  project: maestro\n  answer: Yes, behind verbose flag.\n  answered_at: \"{recent_ts}\"\n\
             - id: d-stale\n  ask: Ancient choice?\n  class: decision\n  gates: [ctx]\n  blocking: false\n  project: maestro\n  answer: Old answer.\n  answered_at: \"{stale_ts}\"\n\
             - id: d-other\n  ask: Other repo choice?\n  class: decision\n  gates: [ctx]\n  blocking: false\n  project: other-app\n  answer: Other answer.\n  answered_at: \"{recent_ts}\"\n"
        ),
    );

    // 2. Standing grants in .broomva/preauth.yaml (repo-specific + workspace-wide + other-repo + empty matcher).
    write(
        &ws.join(".broomva/preauth.yaml"),
        "grants:\n\
         - match: {}\n  granted: true\n  note: empty matcher must be ignored\n\
         - match:\n    class: authority\n    action: publish artifacts publicly\n  granted: false\n  note: always ask\n\
         - match:\n    act: open-pr\n    repo: broomva/maestro\n  granted: true\n  note: maestro PRs preauthorized\n\
         - match:\n    act: open-pr\n    repo: broomva/other-app\n  granted: true\n  note: other repo only\n",
    );

    // 3. Capacity from fleet_meta/capacity.json + MAESTRO_USAGE.
    let cap_path = store.paths.fleet_meta.join("capacity.json");
    write(
        &cap_path,
        &json!({
            "host": { "swap_used_mb": 64, "swap_total_mb": 512 },
            "lanes": [{ "provider": "codex", "account": "primary", "used": 30, "state": "green" }],
            "routing": [{ "provider": "codex", "account": "primary", "live": 1, "max_concurrent": 4 }],
            "generated_at": today.to_string(),
            "ttl_seconds": 3600
        })
        .to_string(),
    );
    let usage_path = tmp.path().join("usage.json");
    let reset_5h = jiff::Timestamp::from_second(today.as_second() + 3 * 3600).unwrap().to_string();
    let reset_7d = jiff::Timestamp::from_second(today.as_second() + 5 * 86_400).unwrap().to_string();
    write(
        &usage_path,
        &json!([{
            "email": "primary@example.com",
            "isActive": true,
            "fiveHourUtil": 42.0,
            "sevenDayUtil": 28.0,
            "fiveHourResetsAt": reset_5h,
            "sevenDayResetsAt": reset_7d,
            "numbersAgeSeconds": 60,
            "stale": false
        }])
        .to_string(),
    );
    store.paths.usage = Some(usage_path);

    // 4. Papercuts ledger: one open multi-session maestro papercut, one resolved, one reopened, one other-repo.
    let pc_lines = [
        json!({"type": "papercut.filed", "ts": recent_ts, "data": {
            "group": "g1", "ref": "maestro-cli", "signature": "flag --foo rejected",
            "instead": "use --bar", "session": "s1"
        }}),
        json!({"type": "papercut.filed", "ts": recent_ts, "data": {
            "group": "g1", "ref": "maestro-cli", "signature": "flag --foo rejected",
            "instead": "use --bar", "session": "s2"
        }}),
        json!({"type": "papercut.filed", "ts": recent_ts, "data": {
            "group": "g-resolved", "ref": "maestro", "signature": "old fixed bug", "session": "s1"
        }}),
        json!({"type": "papercut.resolved", "ts": recent_ts, "data": {
            "group": "g-resolved", "note": "fixed in #90"
        }}),
        json!({"type": "papercut.filed", "ts": recent_ts, "data": {
            "group": "g-reopened", "ref": "maestro", "signature": "regressed flag", "session": "s1"
        }}),
        json!({"type": "papercut.resolved", "ts": recent_ts, "data": {
            "group": "g-reopened", "note": "fixed once"
        }}),
        json!({"type": "papercut.filed", "ts": recent_ts, "data": {
            "group": "g-reopened", "ref": "maestro", "signature": "regressed flag", "session": "s3"
        }}),
        json!({"type": "papercut.filed", "ts": recent_ts, "data": {
            "group": "g-other", "ref": "other-tool", "signature": "unrelated failure", "project": "other-app", "session": "s9"
        }}),
    ]
    .into_iter()
    .map(|v| v.to_string())
    .collect::<Vec<_>>()
    .join("\n")
        + "\n";
    write(&store.paths.papercuts_ledger(), &pc_lines);

    // 5. Active rules in .broomva/rules.yaml (matching maestro rules + unrelated rule + retired).
    write(
        &ws.join(".broomva/rules.yaml"),
        "version: 1\nrules:\n\
         - id: maestro-stop-gate\n  level: hook\n  rule: Keep Maestro stop gate verified on every PR.\n  repos: [core/maestro]\n\
         - id: maestro-judgment\n  level: judgment\n  rule: Prefer pure local reads in maestro context.\n\
         - id: unrelated-crm-rule\n  level: hook\n  rule: Never touch CRM exports without approval.\n  repos: [apps/crm]\nretired:\n\
         - id: maestro-old-retired\n  level: hook\n  rule: Retired rule must not appear.\n",
    );

    let v = call_with_hosts(&store, &SurfaceRegistry::default(), "maestro_context", json!({ "project": "maestro" }))
        .unwrap();
    let pkt = &v["packet"];
    let md = v["markdown"].as_str().unwrap();

    // Recent decisions: only d-recent.
    let decs = pkt["recent_decisions"].as_array().unwrap();
    assert_eq!(decs.len(), 1, "{decs:?}");
    assert_eq!(decs[0]["answer"], "Yes, behind verbose flag.");

    // Standing grants: maestro-specific first, then workspace-wide; other-app and empty excluded.
    let grants = pkt["standing_grants"].as_array().unwrap();
    assert_eq!(grants.len(), 2, "{grants:?}");
    assert_eq!(grants[0]["granted"], true);
    assert!(grants[0]["summary"].as_str().unwrap().contains("open-pr"));
    assert_eq!(grants[1]["granted"], false);
    assert!(grants[1]["summary"].as_str().unwrap().contains("publish artifacts"));

    // Capacity: populated from usage + health_capacity.
    assert!(pkt["capacity"].is_object(), "{pkt}");
    assert_eq!(pkt["capacity"]["active_5h_pct"], 42.0);
    assert_eq!(pkt["capacity"]["lanes"][0], "codex:green 30% (1/4)");

    // Papercuts: g1 (2 sessions) and g-reopened (1 session); g-resolved and g-other excluded.
    let pcs = pkt["papercuts"].as_array().unwrap();
    assert_eq!(pcs.len(), 2, "{pcs:?}");
    assert_eq!(pcs[0]["tool_ref"], "maestro-cli");
    assert_eq!(pcs[0]["sessions"], 2);
    assert_eq!(pcs[0]["workaround"], "use --bar");
    assert_eq!(pcs[1]["signature"], "regressed flag");

    // Rules: hook before judgment, unrelated and retired excluded.
    let rules = pkt["rules"].as_array().unwrap();
    assert_eq!(rules.len(), 2, "{rules:?}");
    assert_eq!(rules[0]["id"], "maestro-stop-gate");
    assert_eq!(rules[1]["id"], "maestro-judgment");

    assert!(md.contains("### Recent owner decisions"), "{md}");
    assert!(md.contains("### Standing grants"), "{md}");
    assert!(md.contains("### Capacity"), "{md}");
    assert!(md.contains("### Known friction (papercuts)"), "{md}");
    assert!(md.contains("### Active rules"), "{md}");

    // Degraded-source invariant (unread-is-not-empty): malformed preauth, capacity, papercuts, rules all surface.
    write(&ws.join(".broomva/preauth.yaml"), "grants: [not: valid: yaml\n");
    write(&ws.join(".broomva/rules.yaml"), "rules: [broken\n");
    write(&cap_path, "{broken json");
    write(&store.paths.papercuts_ledger(), "not-json\n");
    let bad = call_with_hosts(&store, &SurfaceRegistry::default(), "maestro_context", json!({ "project": "maestro" }))
        .unwrap();
    let deg: Vec<&str> = bad["packet"]["degraded"].as_array().unwrap().iter().filter_map(|v| v.as_str()).collect();
    for src in ["preauth", "capacity", "papercuts", "rules"] {
        assert!(deg.contains(&src), "expected `{src}` in degraded, got {deg:?}");
    }
}
