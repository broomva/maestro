use maestro_core::authority::{Authority, OwnerVerb};
use maestro_mcp::{MaestroServer, TOOLS, call};
use maestro_store::{Paths, Store, TreeSource};
use serde_json::json;
use std::path::Path;

fn store() -> Store {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/machine");
    Store::new(Paths::under(root), TreeSource::WorkingTree)
}

#[test]
fn reads_say_read_only_and_requests_do_not() {
    for tool in MaestroServer::tools() {
        let spec = TOOLS.iter().find(|s| s.name == tool.name).unwrap();
        let ann = tool.annotations.as_ref().expect("annotations");
        assert_eq!(ann.read_only_hint, Some(spec.authority == Authority::Read), "{}", tool.name);
        assert_eq!(ann.destructive_hint, Some(false), "{}", tool.name);
        // A request appends a record each time it is made: only a read may be retried freely.
        assert_eq!(ann.idempotent_hint, Some(spec.authority == Authority::Read), "{}", tool.name);
        assert_eq!(spec.request.is_some(), spec.authority == Authority::AgentRequest, "{}", tool.name);
        assert_eq!(tool.input_schema.get("type").and_then(|t| t.as_str()), Some("object"), "{}", tool.name);
    }
}

/// The flow tools are the kernel's ten verbs and the spine and open reads, and nothing else
/// (BRO-3634; `ask` and the two proposals, BRO-3635; `spine` and `open`, BRO-3636): no raw append, no verb that adopts or
/// retires (owner decisions the kernel applies only on the owner's answer to a proposal), no owner
/// verb under a flow name.
#[test]
fn the_flow_tools_are_the_kernel_verbs_alone() {
    let flow: Vec<(&str, Authority)> =
        TOOLS.iter().filter(|t| t.name.starts_with("maestro_flow_")).map(|t| (t.name, t.authority)).collect();
    assert_eq!(
        flow,
        [
            ("maestro_flow_start", Authority::AgentWrite),
            ("maestro_flow_next", Authority::Read),
            ("maestro_flow_claim", Authority::AgentWrite),
            ("maestro_flow_complete", Authority::AgentWrite),
            ("maestro_flow_choose", Authority::AgentWrite),
            ("maestro_flow_status", Authority::Read),
            ("maestro_flow_spine", Authority::Read),
            ("maestro_flow_open", Authority::Read),
            ("maestro_flow_heartbeat", Authority::AgentWrite),
            ("maestro_flow_ask", Authority::AgentWrite),
            ("maestro_flow_propose_adoption", Authority::AgentWrite),
            ("maestro_flow_propose_retirement", Authority::AgentWrite),
            ("maestro_flow_authorize_graph", Authority::AgentWrite),
            ("maestro_flow_ack_dead_letter", Authority::AgentWrite),
        ]
    );
    let s = store();
    for name in [
        "maestro_flow_append",
        "maestro_flow_event",
        "maestro_flow_adopt",
        "maestro_flow_retire",
        "maestro_flow_archive",
        "maestro_flow_decide",
        "maestro_flow_answer",
        "maestro_flow_approve",
        "maestro_flow_adopted",
        "maestro_flow_retired",
        "maestro_flow_transfer",
    ] {
        let e = call(&s, name, json!({})).unwrap_err();
        assert!(e.message.contains("unknown tool"), "{name}: {}", e.message);
    }
    // No tool takes an event: neither a kind and body (the storage layer's NewEvent) nor a seq.
    for tool in MaestroServer::tools() {
        let props = tool.input_schema.get("properties").and_then(|p| p.as_object()).cloned().unwrap_or_default();
        for field in ["kind", "body", "event", "seq", "expected_seq"] {
            assert!(!props.contains_key(field), "{} takes `{field}`", tool.name);
        }
    }
}

#[test]
fn no_owner_verb_is_reachable() {
    let s = store();
    for verb in OwnerVerb::ALL {
        let name = serde_json::to_value(verb).unwrap().as_str().unwrap().replace('.', "_");
        assert!(call(&s, &format!("maestro_{name}"), json!({})).is_err(), "{name}");
    }
    assert!(call(&s, "maestro_answer_ask", json!({})).is_err());
}

#[test]
fn every_tool_answers_on_the_fixture() {
    let s = store();
    let args = |name: &str| match name {
        "maestro_ask_get" | "maestro_wait_for_decision" => json!({ "ledger": "demo-arc.yaml", "id": "merge-now" }),
        "maestro_ui_render" => json!({ "root": "s", "blocks": { "s": { "type": "snapshot" } } }),
        "maestro_ui_poll" => json!({ "spec": { "root": "s", "blocks": { "s": { "type": "snapshot" } } } }),
        "maestro_flow_next" | "maestro_flow_status" | "maestro_flow_spine" => json!({ "instance": "fi_none" }),
        "maestro_flow_open" => json!({ "session": "t3:-/nobody" }),
        _ => json!({}),
    };
    for spec in TOOLS.iter().filter(|t| t.authority == Authority::Read) {
        let v = call(&s, spec.name, args(spec.name)).unwrap_or_else(|e| panic!("{}: {}", spec.name, e.message));
        assert!(!v.is_null(), "{}", spec.name);
    }
}

#[test]
fn asks_list_filters_and_hashes() {
    let s = store();
    let open = call(&s, "maestro_asks_list", json!({})).unwrap();
    assert_eq!(open["readable"], true);
    assert_eq!(open["asks"].as_array().unwrap().len(), 3);
    let blocking = call(&s, "maestro_asks_list", json!({ "blocking": true, "project": "demo" })).unwrap();
    let rows = blocking["asks"].as_array().unwrap();
    assert_eq!(rows.len(), 2);
    let rows: Vec<_> = rows.iter().filter(|r| r["ledger"] == "demo-arc.yaml").collect();
    assert_eq!(rows[0]["recommended"], "merge");
    let full = call(&s, "maestro_ask_get", json!({ "ledger": "demo-arc.yaml", "id": "merge-now" })).unwrap();
    assert_eq!(full["hash"], rows[0]["hash"]);
    assert!(call(&s, "maestro_asks_list", json!({ "state": "bogus" })).is_err());
}

#[test]
fn work_state_filter_uses_canonical_labels() {
    let s = store();
    let v = call(&s, "maestro_work_list", json!({ "state": "Needs you" })).unwrap();
    let items = v["items"].as_array().unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["finished"], true);
    let standing = call(&s, "maestro_work_list", json!({ "state": "Standing" })).unwrap();
    assert_eq!(standing["items"].as_array().unwrap().len(), 1);
    assert!(call(&s, "maestro_work_list", json!({ "state": "review" })).is_err());
}

#[test]
fn context_returns_markdown_and_packet() {
    let s = store();
    let v = call(&s, "maestro_context", json!({ "project": "demo" })).unwrap();
    assert!(v["markdown"].as_str().unwrap().starts_with("## Maestro context"));
    assert_eq!(v["packet"]["needs_you"], 3);
}

#[test]
fn unreadable_asks_are_not_an_empty_list() {
    let s = Store::new(Paths::under("/nonexistent/maestro-test"), TreeSource::WorkingTree);
    let asks = call(&s, "maestro_asks_list", json!({})).unwrap();
    assert_eq!(asks["readable"], false);
    let needs = call(&s, "maestro_needs_list", json!({})).unwrap();
    assert!(needs["data"].is_null());
    let ctx = call(&s, "maestro_context", json!({})).unwrap();
    assert!(ctx["packet"]["needs_you"].is_null());
}

#[test]
fn an_ambiguous_bare_id_is_refused() {
    let tmp = std::env::temp_dir().join(format!("maestro-ambiguous-{}", std::process::id()));
    let asks = tmp.join("workspace/.control/asks");
    std::fs::create_dir_all(&asks).unwrap();
    std::fs::write(
        asks.join("dup.yaml"),
        "asks:\n  - id: a\n    ask: one?\n  - id: a\n    ask: two?\n  - id: a\n    uid: u1\n    ask: three?\n",
    )
    .unwrap();
    let s = Store::new(Paths::under(&tmp), TreeSource::WorkingTree);
    assert!(call(&s, "maestro_ask_get", json!({ "ledger": "dup.yaml", "id": "a" })).is_err());
    let by_uid = call(&s, "maestro_ask_get", json!({ "ledger": "dup.yaml", "id": "u1" })).unwrap();
    assert_eq!(by_uid["ask"]["ask"], "three?");
    let _ = std::fs::remove_dir_all(&tmp);
}

fn git(dir: &Path, args: &[&str]) {
    let status = std::process::Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["-c", "user.email=t@example.com", "-c", "user.name=t", "-c", "commit.gpgsign=false"])
        .args(args)
        .status()
        .unwrap();
    assert!(status.success(), "git {args:?}");
}

#[test]
fn a_long_lived_server_follows_the_revision_as_it_moves() {
    let tmp = tempfile::tempdir().unwrap();
    let ws = tmp.path().join("workspace");
    let asks = ws.join(".control/asks");
    std::fs::create_dir_all(&asks).unwrap();
    std::fs::write(asks.join("one.yaml"), "asks:\n  - id: a\n    ask: first?\n").unwrap();
    git(&ws, &["init", "-q", "-b", "main"]);
    git(&ws, &["add", "."]);
    git(&ws, &["commit", "-q", "-m", "one"]);

    let mut paths = Paths::under(tmp.path());
    paths.workspace = ws.clone();
    let server = MaestroServer::new(Store::new(paths, TreeSource::GitRev("main".into())));
    let count = |v: serde_json::Value| v["asks"].as_array().unwrap().len();
    assert_eq!(count(server.call("maestro_asks_list", json!({ "state": "all" })).unwrap()), 1);

    std::fs::write(asks.join("two.yaml"), "asks:\n  - id: b\n    ask: second?\n").unwrap();
    git(&ws, &["add", "."]);
    git(&ws, &["commit", "-q", "-m", "two"]);
    let after = server.call("maestro_asks_list", json!({ "state": "all" })).unwrap();
    assert_eq!(count(after.clone()), 2, "the server read the commit it started on: {after}");
}

#[test]
fn asks_list_reports_total_and_truncation() {
    let s = store();
    let all = call(&s, "maestro_asks_list", json!({ "state": "all", "limit": 1 })).unwrap();
    assert_eq!(all["asks"].as_array().unwrap().len(), 1);
    assert!(all["total"].as_u64().unwrap() > 1, "{all}");
    assert_eq!(all["truncated"], true);
    let open = call(&s, "maestro_asks_list", json!({})).unwrap();
    assert_eq!(open["total"], 3);
    assert_eq!(open["truncated"], false);
}

#[test]
fn an_ask_in_an_unreadable_ledger_is_unreadable_not_missing() {
    let s = store();
    let broken = call(&s, "maestro_ask_get", json!({ "ledger": "broken.yaml", "id": "anything" })).unwrap();
    assert_eq!(broken["state"], "unreadable", "{broken}");
    assert!(!broken["errors"].as_array().unwrap().is_empty());
    // An entry that failed inside a readable ledger makes that ledger's misses unreadable too.
    let partial = call(&s, "maestro_ask_get", json!({ "ledger": "alt-key.yaml", "id": "gone" })).unwrap();
    assert_eq!(partial["state"], "unreadable");
    // A clean ledger's miss is still a plain miss.
    assert!(call(&s, "maestro_ask_get", json!({ "ledger": "demo-arc.yaml", "id": "gone" })).is_err());
}

/// Main holds `x` twice: once as a uid-less id, once as a uid. `maestro/answers` answers only the
/// uid. The overlay shows only the uid's row as answered.
#[test]
fn waiting_to_land_is_the_plugins_key_not_the_handle_text() {
    let tmp = tempfile::tempdir().unwrap();
    let ws = tmp.path().join("workspace");
    let asks = ws.join(".control/asks");
    std::fs::create_dir_all(&asks).unwrap();
    let open = "asks:\n  - id: x\n    ask: by id?\n  - id: y\n    uid: x\n    ask: by uid?\n";
    std::fs::write(asks.join("z.yaml"), open).unwrap();
    git(&ws, &["init", "-q", "-b", "main"]);
    git(&ws, &["add", "."]);
    git(&ws, &["commit", "-q", "-m", "open"]);
    git(&ws, &["checkout", "-q", "-b", "maestro/answers"]);
    let answered = open.replacen("    ask: by uid?\n", "    ask: by uid?\n    answer: yes\n", 1);
    assert_ne!(answered, open);
    std::fs::write(asks.join("z.yaml"), answered).unwrap();
    git(&ws, &["commit", "-q", "-am", "answer"]);
    git(&ws, &["checkout", "-q", "main"]);
    git(&ws, &["update-ref", "refs/remotes/origin/main", "refs/heads/main"]);

    let mut paths = Paths::under(tmp.path());
    paths.workspace = ws.clone();
    // Rows come in ledger order, and `id` is the handle: the uid-less `x`, then uid `x`.
    let rows = |source: TreeSource| {
        let v = call(&Store::new(paths.clone(), source), "maestro_asks_list", json!({"state": "all"})).unwrap();
        v["asks"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| (r["id"].clone(), r["state"].clone(), r["waiting_to_land"].clone()))
            .collect::<Vec<_>>()
    };
    assert_eq!(
        rows(TreeSource::GitRev("main".into())),
        vec![(json!("x"), json!("open"), json!(false)), (json!("x"), json!("answered"), json!(true))]
    );
    // Reading the working tree itself, nothing lands onto it: no row claims either way.
    assert_eq!(
        rows(TreeSource::WorkingTree),
        vec![(json!("x"), json!("open"), json!(null)), (json!("x"), json!("answered"), json!(null))]
    );
}

/// An unreadable overlay ledger cannot fall back to main, while another ledger is unaffected.
#[test]
fn waiting_to_land_is_null_where_a_read_may_hide_it() {
    let tmp = tempfile::tempdir().unwrap();
    let ws = tmp.path().join("workspace");
    let asks = ws.join(".control/asks");
    std::fs::create_dir_all(&asks).unwrap();
    std::fs::write(asks.join("a.yaml"), "asks:\n  - id: p\n    ask: one?\n").unwrap();
    std::fs::write(asks.join("b.yaml"), "asks:\n  - id: q\n    ask: two?\n").unwrap();
    git(&ws, &["init", "-q", "-b", "main"]);
    git(&ws, &["add", "."]);
    git(&ws, &["commit", "-q", "-m", "open"]);
    git(&ws, &["checkout", "-q", "-b", "maestro/answers"]);
    std::fs::write(asks.join("a.yaml"), "asks: [unclosed\n").unwrap();
    git(&ws, &["commit", "-q", "-am", "broken"]);
    git(&ws, &["checkout", "-q", "main"]);

    let mut paths = Paths::under(tmp.path());
    paths.workspace = ws.clone();
    let v = call(&Store::new(paths, TreeSource::GitRev("main".into())), "maestro_asks_list", json!({})).unwrap();
    let rows: Vec<_> =
        v["asks"].as_array().unwrap().iter().map(|r| (r["ledger"].clone(), r["waiting_to_land"].clone())).collect();
    assert_eq!(rows, vec![(json!("b.yaml"), json!(false))], "{v}");
    assert!(v.to_string().contains("maestro/answers:"), "{v}");
}
