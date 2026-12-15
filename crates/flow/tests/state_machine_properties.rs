//! Generated traces through the public writers and the hash-chained ledger.

mod common;

use common::{agent, append_at_head, host, root_in};
use maestro_flow::kernel::events::{GraphAuthorized, KernelEvent, SubflowCompiled};
use maestro_flow::kernel::{
    Choosing, Completion, Limits, State, authorize_graph, choose, claim, compile, complete, guard_entry,
    project_statechart, spine, start, status,
};
use maestro_flow::log::line_hash;
use maestro_flow::{Ledger, NewEvent, Options, Reader};
use proptest::prelude::*;
use serde_json::{Value, json};

#[test]
fn guard_process_entry() {
    guard_entry();
}

const FLOW: &str = r#"
flow: generated
version: 1
params: [dir]
workdir: "{{params.dir}}"
nodes:
  build: {class: work, verify: ['true']}
  pick: {class: choice, edges: {left: {guard: "true"}, right: {guard: "true"}}}
  pending: {class: work, verify: ['true']}
"#;

// Keep a third node enabled so the terminal latch cannot mask a token refusal.
proptest! {
    #![proptest_config(ProptestConfig { cases: 12, failure_persistence: None, ..Default::default() })]

    #[test]
    fn fenced_writes_replay_identically(
        operations in prop::collection::vec((0usize..2, 0u8..4, any::<bool>()), 1..16),
    ) {
        guard_entry();
        let tmp = tempfile::tempdir().unwrap();
        let root = root_in(tmp.path());
        let mut ledger = Ledger::open(&root, &host("mac"), Options::default()).unwrap();
        let reader = Reader::new(&root, Options::default()).unwrap();
        let owner = agent("property", "marker");
        let fi = start(&mut ledger, &owner, &compile(FLOW).unwrap(), json!({"dir":tmp.path()})).unwrap().instance;
        let mut accepted = Vec::new();
        let mut choice = None;
        let finish = |node: &str, ledger: &mut Ledger, token: &str, bit: bool| {
            if node == "pick" {
                choose(ledger, &owner, token, if bit { "left" } else { "right" })
                    .map(|c| matches!(c, Choosing::Chosen { .. }))
            } else {
                complete(ledger, &owner, token, json!({"bit":bit}), &Limits::default())
                    .map(|c| matches!(c, Completion::Completed { .. }))
            }
        };
        let mut tokens = Vec::new();
        for node in ["build", "pick"] {
            // Plant an expired lease, then supersede a still-live claim to isolate the two fences.
            let expired = format!("{fi}.{node}-old");
            append_at_head(
                &mut ledger,
                &fi,
                NewEvent::new(
                    "Claimed",
                    json!({
                        "node":node, "iteration":{}, "attempt":1, "lease_until":"2000-01-01T00:00:00Z",
                        "token_sha256":line_hash(expired.as_bytes())
                    }),
                ),
            )
            .unwrap();
            prop_assert_eq!(finish(node, &mut ledger, &expired, false).unwrap_err().code(), "lease_expired");
            let live = claim(&mut ledger, &owner, &fi, node).unwrap();
            prop_assert_eq!(claim(&mut ledger, &owner, &fi, node).unwrap_err().code(), "already_claimed");
            let current = format!("{fi}.{node}-new");
            let mut body = live.appended.event.body;
            body["attempt"] = json!(live.attempt + 1);
            body["token_sha256"] = json!(line_hash(current.as_bytes()));
            append_at_head(&mut ledger, &fi, NewEvent::new("Claimed", body)).unwrap();
            prop_assert_eq!(finish(node, &mut ledger, &live.token, false).unwrap_err().code(), "lease_expired");
            tokens.push((node, [expired, live.token, current]));
        }

        // Force a successful spend and a conflicting retry even on the shortest shrunk trace.
        // Operations 0..=2 spend expired, superseded and current handles. Operation 3 reclaims.
        let suffix = [(0, 2, true), (1, 2, true), (0, 2, false), (1, 2, false), (0, 3, false), (1, 3, false)];
        for (i, op, bit) in operations.into_iter().chain(suffix) {
            let (node, handles) = &tokens[i];
            let done = accepted.contains(node);
            if op == 3 {
                let err = claim(&mut ledger, &owner, &fi, node).unwrap_err();
                prop_assert_eq!(err.code(), if done { "not_enabled" } else { "already_claimed" });
            } else {
                let result = finish(node, &mut ledger, &handles[op as usize], bit);
                if op < 2 {
                    prop_assert_eq!(result.unwrap_err().code(), "lease_expired");
                } else if done {
                    prop_assert_eq!(result.unwrap_err().code(), "token_spent");
                } else {
                    prop_assert!(result.unwrap());
                    accepted.push(*node);
                    if *node == "pick" {
                        choice = Some(if bit { "left" } else { "right" });
                    }
                }
            }
            let guard = reader.lock().unwrap();
            let now = jiff::Timestamp::now();
            let snapshot = status(&guard, &fi, now).unwrap();
            let path = spine(&guard, &fi).unwrap();
            prop_assert_eq!(&snapshot.nodes, &status(&guard, &fi, now).unwrap().nodes);
            prop_assert_eq!(&path, &spine(&guard, &fi).unwrap());
            prop_assert_eq!(path.records.iter().map(|r| r.node.as_str()).collect::<Vec<_>>(), accepted.clone());
            let chart = project_statechart(&guard, &fi, now).unwrap();
            prop_assert!(chart.contains("pending [ready]"));
            for (index, name) in accepted.iter().enumerate() {
                let label = match (*name, choice) {
                    ("pick", Some(edge)) => format!("pick [done] choice={edge}"),
                    _ => format!("{name} [done]"),
                };
                let declaration = format!("    state \"{label}\" as accepted_{index}");
                prop_assert!(chart.lines().any(|line| line == declaration));
            }
            prop_assert_eq!(chart.matches(" choice=").count(), usize::from(choice.is_some()));
            prop_assert_eq!(chart, project_statechart(&guard, &fi, now).unwrap());
            // The spine coalesces records, so check raw receipts independently.
            let log = guard.log(&fi).unwrap();
            for name in ["build", "pick"] {
                let count = log
                    .events
                    .iter()
                    .filter(|e| matches!(e.kind.as_str(), "Completed" | "Chosen") && e.body["node"] == name)
                    .count();
                prop_assert_eq!(count, usize::from(accepted.contains(&name)));
                prop_assert_eq!(snapshot.nodes[name].state == State::Done, accepted.contains(&name));
            }
        }
    }
}

const DYNAMIC: &str = r#"
flow: dynamic_host
version: 1
params: [dir, base_sha]
workdir: "{{params.dir}}"
nodes:
  architect: {class: work, verify: ['true']}
  build: {class: compile, needs: [architect], from: architect.outputs.graph}
  run: {class: subflow, needs: [build], uses: dynamic(build)}
"#;

proptest! {
    #![proptest_config(ProptestConfig { cases: 4, failure_persistence: None, ..Default::default() })]

    #[test]
    fn dynamic_claim_requires_the_exact_compilation(
        fields in Just(["node", "source_digest", "ir_hash", "base_sha"]).prop_shuffle(),
        seed in any::<u32>(),
    ) {
        guard_entry();
        let tmp = tempfile::tempdir().unwrap();
        let git = |args: &[&str]| {
            let out = std::process::Command::new("git")
                // Inherited Git hook variables can redirect commits to the caller's checkout.
                .env_clear()
                .env("PATH", std::env::var_os("PATH").unwrap())
                .env("HOME", tmp.path())
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .current_dir(tmp.path())
                .args(["-c", "core.hooksPath=/dev/null"])
                .args(["-c", "user.name=test", "-c", "user.email=test@example.org", "-c", "commit.gpgsign=false"])
                .args(args)
                .output()
                .unwrap();
            assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
            String::from_utf8(out.stdout).unwrap().trim().to_owned()
        };
        git(&["init", "-q"]);
        git(&["commit", "--allow-empty", "-qm", &seed.to_string()]);
        let base = git(&["rev-parse", "HEAD"]);
        let mut graph: Value = serde_json::from_str(include_str!("fixtures/execution_graph/valid_swarm.json")).unwrap();
        graph["intent"]["base_sha"] = json!(base);
        let mut ledger = Ledger::open(&root_in(tmp.path()), &host("mac"), Options::default()).unwrap();
        let owner = agent("property", "marker");
        let params = json!({"dir":tmp.path(), "base_sha":base});
        let fi = start(&mut ledger, &owner, &compile(DYNAMIC).unwrap(), params).unwrap().instance;
        for (node, outputs) in [("architect", json!({"graph":graph})), ("build", json!({}))] {
            let c = claim(&mut ledger, &owner, &fi, node).unwrap();
            let result = complete(&mut ledger, &owner, &c.token, outputs, &Limits::default()).unwrap();
            assert!(matches!(result, Completion::Completed { .. }), "{result:?}");
        }
        let log = ledger.lock().unwrap().log(&fi).unwrap();
        let event = log.events.iter().find(|e| e.kind == SubflowCompiled::KIND).unwrap();
        let sc: SubflowCompiled = serde_json::from_value(event.body.clone()).unwrap();
        let expected = json!({"node":"build", "iteration":{}, "ir_hash":sc.ir_hash, "source_digest":sc.source_digest,
                "base_sha":base, "authorized_by":owner.session().to_string(), "owner_approved":false});
        // No valid fallback receipt exists while probing each mismatch.
        for field in fields {
            let mut stale = expected.clone();
            stale[field] = json!(format!("stale-{seed}"));
            append_at_head(&mut ledger, &fi, NewEvent::new(GraphAuthorized::KIND, stale)).unwrap();
            prop_assert_eq!(claim(&mut ledger, &owner, &fi, "run").unwrap_err().code(), "graph_not_authorized");
        }
        let authorize =
            |ledger: &mut Ledger, hash: &str, sha: &str| authorize_graph(ledger, &owner, &fi, "build", hash, sha, None);
        prop_assert_eq!(authorize(&mut ledger, "wrong", &base).unwrap_err().code(), "graph_not_authorized");
        prop_assert_eq!(authorize(&mut ledger, &sc.ir_hash, "wrong").unwrap_err().code(), "base_sha_drift");
        let receipt = authorize(&mut ledger, &sc.ir_hash, &base).unwrap().event;
        prop_assert_eq!(receipt.kind, GraphAuthorized::KIND);
        prop_assert_eq!(receipt.body, expected);
        git(&["commit", "--allow-empty", "-qm", "advance"]);
        prop_assert_eq!(authorize(&mut ledger, &sc.ir_hash, &base).unwrap_err().code(), "base_sha_drift");
        prop_assert_eq!(claim(&mut ledger, &owner, &fi, "run").unwrap_err().code(), "graph_not_authorized");
        git(&["checkout", "-q", "--detach", &base]);
        claim(&mut ledger, &owner, &fi, "run").expect("matching receipt and restored HEAD");
    }
}
