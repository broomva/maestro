//! The web pages' decision layout (BRO-3783, design approved in maestro#20): the queue as
//! links beside the decision, the header's counts from the same read, and the calm screen only
//! when every ask was read and none is open.

use maestro_store::{Paths, Store, TreeSource};
use maestro_view::page::{self, Shell};
use maestro_view::{Rendered, render_web, validate};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

fn fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/machine")
}

fn copy_tree(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let dest = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_tree(&entry.path(), &dest);
        } else {
            std::fs::copy(entry.path(), dest).unwrap();
        }
    }
}

/// The fixture machine with the decisions ledger beside its own.
fn machine() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    copy_tree(&fixture(), dir.path());
    std::fs::copy(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/decisions.yaml"),
        dir.path().join("workspace/.control/asks/decisions.yaml"),
    )
    .unwrap();
    dir
}

/// The fixture machine whose only ledger holds one answered ask: nothing is open.
fn all_answered(broken: bool) -> tempfile::TempDir {
    let dir = machine();
    let asks = dir.path().join("workspace/.control/asks");
    for entry in std::fs::read_dir(&asks).unwrap() {
        std::fs::remove_file(entry.unwrap().path()).unwrap();
    }
    std::fs::write(
        asks.join("done.yaml"),
        "arc: done\nasks:\n  - id: shipped\n    ask: \"Ship it?\"\n    class: decision\n    gates: [ship]\n    blocking: false\n    preanswerable: true\n    exhausted: [\"read: x\", \"default: y\"]\n    answer: \"yes\"\n    answered_at: \"2026-10-02T00:00:00Z\"\n    status: resolved\n",
    )
    .unwrap();
    if broken {
        std::fs::write(asks.join("broken.yaml"), "not: [valid\n").unwrap();
    }
    // The fixture holds one work item for the owner; with it, something still needs you.
    std::fs::remove_dir_all(dir.path().join("work/held-for-you")).unwrap();
    dir
}

fn at() -> jiff::Timestamp {
    "2026-10-23T12:00:00Z".parse().unwrap()
}

fn spec(block: Value) -> Value {
    json!({ "root": "s", "blocks": { "s": block } })
}

fn worktree(root: &Path) -> Store {
    Store::new(Paths::under(root.to_path_buf()), TreeSource::WorkingTree)
}

fn web(store: &Store, block: Value) -> (Rendered, Shell) {
    let v = validate(&spec(block)).unwrap();
    assert!(v.drops.is_empty(), "{:?}", v.drops);
    render_web(store, &v, at(), maestro_view::render::Owner::Off("test".into()))
}

/// The rows of the queue column, in order: (href, whether it is the current one).
fn queue_links(html: &str) -> Vec<(String, bool)> {
    let start = html.find(r#"<aside class="mv-queue""#).expect("a queue column");
    let column = &html[start..start + html[start..].find("</aside>").unwrap()];
    column
        .match_indices("<a href=\"")
        .map(|(i, m)| {
            let rest = &column[i + m.len()..];
            let href = rest[..rest.find('"').unwrap()].to_string();
            let tag = &rest[..rest.find('>').unwrap()];
            (href, tag.contains(r#"aria-current="true""#))
        })
        .collect()
}

#[test]
fn decisions_opens_the_first_ask_in_queue_order_beside_the_queue() {
    let m = machine();
    let store = worktree(m.path());
    let (r, shell) = web(&store, json!({ "type": "decisions" }));
    assert!(r.html.contains(r#"<div class="mv-decide">"#), "{}", r.html);
    let links = queue_links(&r.html);
    assert!(links.len() >= 2, "{links:?}");
    assert!(links[0].1 && links.iter().skip(1).all(|(_, current)| !current), "only the first is current: {links:?}");
    // The decision shown is the first row's: its article names the same ledger and handle.
    let (ledger, handle) = links[0].0.trim_start_matches("/decisions/").split_once('/').unwrap();
    assert!(r.html.contains(&format!(r#"<article class="mv-decision" data-ask="{ledger}#{handle}""#)), "{}", r.html);
    // The header counts from the same read as the queue: every open ask is a row.
    let (open, _) = shell.open.expect("the asks were read");
    assert!(shell.partial, "the fixture holds a broken ledger");
    assert!(r.html.contains(&format!(r#"<span class="mv-queue-count">{open}+</span>"#)), "{}", r.html);
    assert_eq!(shell.summary(), format!("at least {open} decisions for you, {} blocking", shell.open.unwrap().1));
    assert_eq!(shell.badge(), format!("{open}+"));
}

#[test]
fn one_decision_marks_its_row_and_offers_the_neighbours_on_a_phone() {
    let m = machine();
    let store = worktree(m.path());
    let (first, _) = web(&store, json!({ "type": "decisions" }));
    let links = queue_links(&first.html);
    let (ledger, handle) = links[1].0.trim_start_matches("/decisions/").split_once('/').unwrap();
    let (r, _) = web(&store, json!({ "type": "decision", "props": { "ledger": ledger, "id": handle } }));
    let now = queue_links(&r.html);
    assert_eq!(now.iter().filter(|(_, c)| *c).count(), 1, "{now:?}");
    assert!(now[1].1, "the second row is current: {now:?}");
    // The fixture holds a broken ledger: the pager's count is a lower bound, and the phone's
    // read note (the column is hidden there) names what could not be read.
    assert!(r.html.contains(&format!(r#"2 of {}+"#, links.len())), "{}", r.html);
    assert!(r.html.contains(r#"<div class="mv-pager-read">"#) && r.html.contains("could not be read"), "{}", r.html);
    assert!(r.html.contains(&format!(r#"href="{}" rel="prev""#, links[0].0)), "{}", r.html);
}

#[test]
fn nothing_needs_you_only_when_every_ask_was_read() {
    let calm = all_answered(false);
    let (r, shell) = web(&worktree(calm.path()), json!({ "type": "decisions" }));
    assert!(r.html.contains(r#"class="mv-calm""#), "{}", r.html);
    assert!(r.html.contains("Nothing needs <em>you</em>"), "{}", r.html);
    assert_eq!((shell.open, shell.partial), (Some((0, 0)), false));
    assert_eq!(shell.summary(), "Nothing needs you");
    assert!(shell.calm && shell.state() == "calm");
    // It says no ask is open, not that every ask has an answer: an archived ask has none.
    assert!(r.html.contains("is open, and nothing else is held for you"), "{}", r.html);
    assert!(!r.html.contains("has an answer"), "{}", r.html);

    // A ledger that did not read may hold an open ask: no calm screen, the inbox says so.
    let partial = all_answered(true);
    let (r, shell) = web(&worktree(partial.path()), json!({ "type": "decisions" }));
    assert!(!r.html.contains("mv-calm"), "{}", r.html);
    assert!(r.html.contains(r#"data-type="decisions" data-state="partial""#), "{}", r.html);
    assert!(shell.partial);
    assert_eq!(shell.summary(), "at least 0 decisions for you, none seen blocking");

    // Nothing read at all: unavailable, never calm, never zero.
    let empty = tempfile::tempdir().unwrap();
    let (r, shell) = web(&worktree(empty.path()), json!({ "type": "decisions" }));
    assert!(!r.html.contains("mv-calm"), "{}", r.html);
    assert!(r.html.contains(r#"data-state="unavailable""#), "{}", r.html);
    assert_eq!(shell.open, None);
    assert_eq!(shell.summary(), "Decisions could not be read");
    assert_eq!(shell.badge(), "?");
}

/// The calm screen's stat for `label`: its `data-state` and its value.
fn stat<'h>(html: &'h str, label: &str) -> (&'h str, &'h str) {
    let end = html
        .find(&format!(r#"<span class="mv-stat-label bv-meta">{label}</span>"#))
        .unwrap_or_else(|| panic!("no stat {label}: {html}"));
    let start = html[..end].rfind(r#"<div class="mv-stat" data-state=""#).unwrap()
        + r#"<div class="mv-stat" data-state=""#.len();
    let state = &html[start..start + html[start..].find('"').unwrap()];
    let v = html[start..end].find(r#"class="mv-stat-value"#).unwrap() + start;
    let v = v + html[v..].find('>').unwrap() + 1;
    (state, &html[v..v + html[v..].find('<').unwrap()])
}

#[test]
fn an_unread_work_root_is_not_nothing_needs_you() {
    // Every ask answered, and the work root unreadable: the needs list reads as empty with an
    // error. Its error alone keeps the calm claim off, and the header's hold count unknown.
    let m = all_answered(false);
    let work = m.path().join("work");
    std::fs::remove_dir_all(&work).unwrap();
    std::fs::write(&work, "not a directory").unwrap();
    let (r, shell) = web(&worktree(m.path()), json!({ "type": "decisions" }));
    assert!(!r.html.contains("mv-calm"), "{}", r.html);
    assert!(r.html.contains(r#"data-type="needs""#), "the needs card says what could not be read: {}", r.html);
    assert_eq!((shell.calm, shell.needs), (false, None), "{shell:?}");
    assert_eq!(shell.summary(), "No decision open; not everything that could need you was read");
    // The needs card does not read an empty list from a failed read as an all-clear.
    assert!(r.html.contains("Nothing needs you in what could be read."), "{}", r.html);
    assert!(!r.html.contains(">Nothing needs you.<"), "{}", r.html);
}

/// One open, undated ask in YAML, with an optional uid.
fn open_ask(id: &str, uid: Option<&str>, title: &str) -> String {
    let uid = uid.map(|u| format!("    uid: {u}\n")).unwrap_or_default();
    format!(
        "  - id: {id}\n{uid}    ask: \"{title}\"\n    class: decision\n    gates: [g]\n    blocking: false\n    preanswerable: true\n    exhausted: [\"read: x\", \"default: y\"]\n"
    )
}

#[test]
fn a_uid_equal_to_another_asks_id_marks_one_row_current() {
    // `a1`'s legacy id is `z`, and `z` is the other ask's uid: a link to `z` names only that one.
    let m = all_answered(false);
    let asks = m.path().join("workspace/.control/asks");
    std::fs::write(
        asks.join("clash.yaml"),
        format!("asks:\n{}{}", open_ask("z", Some("a1"), "Legacy"), open_ask("b0", Some("z"), "By uid")),
    )
    .unwrap();
    let (r, _) =
        web(&worktree(m.path()), json!({ "type": "decision", "props": { "ledger": "clash.yaml", "id": "z" } }));
    let current: Vec<_> = queue_links(&r.html).into_iter().filter(|(_, c)| *c).collect();
    assert_eq!(current, vec![("/decisions/clash.yaml/z".to_string(), true)], "{}", r.html);
}

#[test]
fn a_legacy_link_by_id_still_marks_the_asks_row() {
    // The ask is addressed by its uid `u1`; an old link names it by its id `old`. With no handle
    // `old` in the ledger, the id names the row: it is current, and the pager places it.
    let m = all_answered(false);
    let asks = m.path().join("workspace/.control/asks");
    std::fs::write(
        asks.join("legacy.yaml"),
        format!("asks:\n{}{}", open_ask("first", None, "First"), open_ask("old", Some("u1"), "Renamed")),
    )
    .unwrap();
    let (r, _) =
        web(&worktree(m.path()), json!({ "type": "decision", "props": { "ledger": "legacy.yaml", "id": "old" } }));
    let current: Vec<_> = queue_links(&r.html).into_iter().filter(|(_, c)| *c).collect();
    assert_eq!(current, vec![("/decisions/legacy.yaml/u1".to_string(), true)], "{}", r.html);
    assert!(r.html.contains("2 of 2"), "{}", r.html);
}

#[test]
fn the_pager_steps_over_rows_it_cannot_link() {
    // Undated asks sort by ledger: `0a`, the two that share `same` in `1dup`, then `2c`.
    let m = all_answered(false);
    let asks = m.path().join("workspace/.control/asks");
    std::fs::write(asks.join("0a.yaml"), format!("asks:\n{}", open_ask("x", None, "First"))).unwrap();
    std::fs::write(
        asks.join("1dup.yaml"),
        format!("asks:\n{}{}", open_ask("same", None, "A"), open_ask("same", None, "B")),
    )
    .unwrap();
    std::fs::write(asks.join("2c.yaml"), format!("asks:\n{}", open_ask("y", None, "Last"))).unwrap();
    let store = worktree(m.path());
    let (a, _) = web(&store, json!({ "type": "decision", "props": { "ledger": "0a.yaml", "id": "x" } }));
    assert!(a.html.contains(r#"href="/decisions/2c.yaml/y" rel="next""#), "{}", a.html);
    assert!(a.html.contains("1 of 4"), "the position counts every row: {}", a.html);
    let (c, _) = web(&store, json!({ "type": "decision", "props": { "ledger": "2c.yaml", "id": "y" } }));
    assert!(c.html.contains(r#"href="/decisions/0a.yaml/x" rel="prev""#), "{}", c.html);
}

#[test]
fn calm_counts_say_when_their_read_was_partial_or_failed() {
    let m = all_answered(false);
    let (r, _) = web(&worktree(m.path()), json!({ "type": "decisions" }));
    assert!(r.html.contains("mv-calm"), "{}", r.html);
    assert_eq!(stat(&r.html, "loops").0, "ok", "{}", r.html);
    assert!(!r.html.contains("mv-calm-note"), "{}", r.html);

    // The ticks ledger unread (drift comes from it) and one initiative that does not parse.
    std::fs::remove_file(m.path().join("broomva-home/ledger/loops/ticks.jsonl")).unwrap();
    std::fs::write(m.path().join("workspace/.control/initiatives/broken.yaml"), "not: [valid\n").unwrap();
    let (r, _) = web(&worktree(m.path()), json!({ "type": "decisions" }));
    assert!(r.html.contains("mv-calm"), "the calm screen stands on asks and holds alone: {}", r.html);
    for label in ["loops", "loops drifting", "initiatives live"] {
        let (state, value) = stat(&r.html, label);
        assert_eq!(state, "partial", "{label}: {}", r.html);
        assert!(value.starts_with("at least "), "{label} is a lower bound: {value}");
    }
    assert!(r.html.contains("Some counts read in part: they are lower bounds."), "{}", r.html);

    // The loop registry and the initiatives folder unreadable: unavailable, never zero.
    let loops = m.path().join("workspace/.broomva/loops");
    std::fs::remove_dir_all(&loops).unwrap();
    std::fs::write(&loops, "not a directory").unwrap();
    let initiatives = m.path().join("workspace/.control/initiatives");
    std::fs::remove_dir_all(&initiatives).unwrap();
    std::fs::write(&initiatives, "not a directory").unwrap();
    let (r, _) = web(&worktree(m.path()), json!({ "type": "decisions" }));
    for label in ["loops", "loops drifting", "initiatives live"] {
        assert_eq!(stat(&r.html, label), ("unavailable", "unavailable"), "{label}: {}", r.html);
    }
}

#[test]
fn the_current_queue_row_is_styled_by_the_mark_it_carries() {
    // The row carries aria-current="true" (the nav tab carries "page"); the stylesheet must
    // highlight what the markup marks, or the current decision is not shown as current.
    let m = machine();
    let (r, shell) = web(&worktree(m.path()), json!({ "type": "decisions" }));
    assert!(r.html.contains(r#"aria-current="true">"#), "{}", r.html);
    let doc = page::web(&r.html, "Decisions", "/decisions", &shell);
    assert!(doc.contains(r#".mv-qrow > a[aria-current="true"] {"#), "the current row's style");
    assert!(!doc.contains(r#".mv-qrow > a[aria-current="page"]"#), "a selector the markup never matches");
}

#[test]
fn work_held_for_you_is_not_nothing_needs_you() {
    // Every ask answered, but the fixture's work item is held for the owner (an owner step).
    let held = all_answered(false);
    copy_tree(&fixture().join("work/held-for-you"), &held.path().join("work/held-for-you"));
    let store = worktree(held.path());
    let (r, shell) = web(&store, json!({ "type": "decisions" }));
    assert!(!r.html.contains("mv-calm"), "{}", r.html);
    assert!(r.html.contains(r#"data-type="needs""#), "the needs card names the hold: {}", r.html);
    assert!(!shell.calm);
    assert_eq!(shell.needs, Some(1));
    assert_eq!(shell.summary(), "No decision open, 1 other hold for you");
    assert_eq!(shell.state(), "held");
    // Today's page under the same header: the header never says nothing needs you.
    let (_, today) = web(&store, json!({ "type": "today" }));
    assert_eq!(today.summary(), "No decision open, 1 other hold for you");
}

#[test]
fn an_unread_answers_read_is_not_nothing_needs_you() {
    // Every ask answered and committed; the tree reads whole at `main`, but the working tree's
    // answers cannot be read (its asks folder is a file). Calm needs every source Maestro reads.
    let m = all_answered(false);
    let ws = m.path().join("workspace");
    for args in [&["init", "-q", "-b", "main"][..], &["add", "."], &["commit", "-q", "-m", "seed"]] {
        let ok = std::process::Command::new("git")
            .current_dir(&ws)
            .args(["-c", "user.email=t@example.com", "-c", "user.name=t", "-c", "commit.gpgsign=false"])
            .args(args)
            .status()
            .unwrap()
            .success();
        assert!(ok, "git {args:?}");
    }
    let store = Store::new(Paths::under(m.path().to_path_buf()), TreeSource::GitRev("main".into()));
    let (r, shell) = web(&store, json!({ "type": "decisions" }));
    assert!(r.html.contains("mv-calm") && shell.calm, "whole, before the break: {}", r.html);
    let dir = ws.join(".control/asks");
    std::fs::remove_dir_all(&dir).unwrap();
    std::fs::write(&dir, "not a directory").unwrap();
    let (r, shell) = web(&store, json!({ "type": "decisions" }));
    assert!(!r.html.contains("mv-calm"), "{}", r.html);
    assert!(!shell.calm && shell.summary() != "Nothing needs you", "{shell:?}");
}

#[test]
fn an_unread_queue_is_a_question_mark_never_zero() {
    let empty = tempfile::tempdir().unwrap();
    let (r, _) =
        web(&worktree(empty.path()), json!({ "type": "decision", "props": { "ledger": "a.yaml", "id": "x" } }));
    assert!(
        r.html.contains(r#"<aside class="mv-queue" aria-label="Waiting on you" data-state="unavailable">"#),
        "{}",
        r.html
    );
    assert!(r.html.contains(r#"<span class="mv-queue-count">?</span>"#), "{}", r.html);
    assert!(r.html.contains("The asks could not be read. This is not the same as none."), "{}", r.html);
}

#[test]
fn an_ask_whose_handle_is_shared_is_never_opened_or_linked() {
    // `0dup.yaml` sorts first among undated asks, and both its asks share the handle `same`.
    let m = all_answered(false);
    let asks = m.path().join("workspace/.control/asks");
    let ask = |id: &str, title: &str| {
        format!(
            "  - id: {id}\n    ask: \"{title}\"\n    class: decision\n    gates: [g]\n    blocking: false\n    preanswerable: true\n    exhausted: [\"read: x\", \"default: y\"]\n"
        )
    };
    std::fs::write(asks.join("0dup.yaml"), format!("asks:\n{}{}", ask("same", "First"), ask("same", "Second")))
        .unwrap();
    std::fs::write(asks.join("a.yaml"), format!("asks:\n{}", ask("x", "The one to open"))).unwrap();
    let store = worktree(m.path());
    let (r, _) = web(&store, json!({ "type": "decisions" }));
    assert!(
        r.html.contains(r#"<article class="mv-decision" data-ask="a.yaml#x""#),
        "the first keyed ask opens: {}",
        r.html
    );
    let (d, _) = web(&store, json!({ "type": "decision", "props": { "ledger": "a.yaml", "id": "x" } }));
    for html in [&r.html, &d.html] {
        assert!(!html.contains("/decisions/0dup.yaml/same"), "a shared handle is never a link: {html}");
        assert!(html.contains("shares its handle"), "{html}");
    }
    std::fs::remove_file(asks.join("a.yaml")).unwrap();
    let (today, _) = web(&worktree(m.path()), json!({ "type": "today" }));
    assert!(today.html.contains("Decision status incomplete"), "{}", today.html);
    assert!(!today.html.contains("No decisions waiting"), "unknown rows are not zero: {}", today.html);
    assert!(today.html.contains("First") && today.html.contains("Second"), "{}", today.html);
}

#[test]
fn a_queue_link_carries_its_ledger_and_handle_as_single_segments() {
    let m = machine();
    let asks = m.path().join("workspace/.control/asks");
    std::fs::write(
        asks.join("odd name.yaml"),
        "arc: odd\nasks:\n  - id: \"a/b?c#d\"\n    ask: \"Odd handle?\"\n    class: decision\n    gates: [odd]\n    blocking: true\n    preanswerable: true\n    exhausted: [\"read: x\", \"default: y\"]\n",
    )
    .unwrap();
    let (r, _) = web(&worktree(m.path()), json!({ "type": "decisions" }));
    let links = queue_links(&r.html);
    assert!(links.iter().any(|(h, _)| h == "/decisions/odd%20name.yaml/a%2Fb%3Fc%23d"), "{links:?}");
    for (h, _) in &links {
        assert_eq!(h.matches('/').count(), 3, "{h}");
        assert!(!h.contains('?') && !h.contains('#'), "{h}");
    }
}

#[test]
fn the_shell_names_the_tree_short_and_marks_the_current_page() {
    let shell = Shell {
        tree: "git:origin/main@0123456789ab".into(),
        open: Some((3, 0)),
        partial: false,
        needs: Some(3),
        calm: false,
        committed: Some("2 h".into()),
    };
    assert_eq!(shell.tree_short(), "main 0123456");
    assert_eq!(shell.summary(), "3 decisions for you, none blocking");
    assert_eq!(Shell { open: Some((1, 1)), ..shell.clone() }.summary(), "1 decision for you, 1 blocking");
    assert_eq!(Shell { tree: "worktree".into(), ..shell.clone() }.tree_short(), "worktree");
    // The commit is after the last `@`, cut by characters; an unresolved one is said.
    let short = |tree: &str| Shell { tree: tree.into(), ..shell.clone() }.tree_short();
    assert_eq!(short("git:origin/main@unresolved"), "main (commit unresolved)");
    assert_eq!(short("git:HEAD@{1}@0123456789ab"), "HEAD@{1} 0123456");
    assert_eq!(short("git:main@ééééééééé"), "main ééééééé");
    // A partial read is a lower bound on the badge and in the summary; calm wins only when set.
    let partial = Shell { partial: true, ..shell.clone() };
    assert_eq!((partial.badge(), partial.state()), ("3+".to_string(), "partial"));
    assert_eq!(
        Shell { open: Some((0, 0)), needs: Some(0), calm: true, ..shell.clone() }.summary(),
        "Nothing needs you"
    );
    assert_eq!(
        Shell { open: Some((0, 0)), needs: None, ..shell.clone() }.summary(),
        "No decision open; not everything that could need you was read"
    );
    let doc = page::web("<p>x</p>", "Today", "/today", &shell);
    assert!(doc.contains(r#"<a class="mv-tab" href="/today" aria-current="page">Today</a>"#), "{doc}");
    assert!(doc.contains(r#"<span class="mv-nav-count">3</span>"#), "{doc}");
    assert!(doc.contains("main 0123456</span> · committed 2 h ago"), "{doc}");
    for tag in [r#"rel="manifest""#, r#"rel="apple-touch-icon""#, r#"name="apple-mobile-web-app-capable""#] {
        assert!(doc.contains(tag), "missing {tag}");
    }
    for icon in [page::ICON_180_PNG, page::ICON_192_PNG, page::ICON_512_PNG] {
        assert!(icon.starts_with(b"\x89PNG\r\n\x1a\n"));
    }
    assert!(page::web_csp().contains("img-src 'self' data:"));
    assert!(doc.contains("env(safe-area-inset-top)") && doc.contains("env(safe-area-inset-bottom)"));
    // One script, the owner script its policy names by hash (BRO-4042).
    assert_eq!(doc.matches("<script").count(), 1, "one script");
    assert!(doc.contains(&format!("<script>{}</script>", page::OWNER_JS)), "the pinned owner script");
    // The policy names exactly the script the page emits.
    let emitted = doc.split("<script>").nth(1).and_then(|t| t.split("</script>").next()).expect("a script");
    assert!(
        page::web_csp().contains(&format!("script-src 'sha256-{}'", page::script_hash(emitted))),
        "the hash of the emitted script"
    );
    for style in doc.split("<style>").skip(1) {
        assert!(!style.split("</style>").next().unwrap().to_ascii_lowercase().contains("url("), "no remote CSS asset");
    }
    assert!(!doc.contains("<script src="), "the script stays inline and pinned");
}

#[test]
fn today_shows_answer_progress_and_unavailable_sources() {
    let m = all_answered(false);
    let ledger = m.path().join("workspace/.control/asks/done.yaml");
    let text = std::fs::read_to_string(&ledger).unwrap().replace("2026-10-02T00:00:00Z", "2026-10-23T10:00:00Z");
    std::fs::write(ledger, text).unwrap();
    let (r, _) = web(&worktree(m.path()), json!({ "type": "today" }));
    assert!(r.html.contains("Ship it?"), "{}", r.html);
    assert!(r.html.contains("You chose yes"), "{}", r.html);
    assert!(r.html.contains("On main · not yet known"), "{}", r.html);
    assert!(r.html.contains("Agent outcome not reported"), "{}", r.html);
    assert!(r.html.contains("href=\"/decisions\""), "{}", r.html);
    let empty = tempfile::tempdir().unwrap();
    let (r, _) = web(&worktree(empty.path()), json!({ "type": "today" }));
    assert!(r.html.contains("Answers are unavailable"), "{}", r.html);
    assert!(!r.html.contains("No answers found today"), "{}", r.html);
}

#[test]
fn today_does_not_mark_an_overlaid_answer_as_landed_on_main() {
    let m = all_answered(false);
    let workspace = m.path().join("workspace");
    let ledger = workspace.join(".control/asks/done.yaml");
    let answered = std::fs::read_to_string(&ledger).unwrap().replace("2026-10-02T00:00:00Z", "2026-10-23T10:00:00Z");
    let open = answered
        .replace("    answer: \"yes\"\n", "")
        .replace("    answered_at: \"2026-10-23T10:00:00Z\"\n", "")
        .replace("status: resolved", "status: open");
    let git = |args: &[&str]| {
        let out = std::process::Command::new("git")
            .current_dir(&workspace)
            .args(["-c", "user.name=Test", "-c", "user.email=test@example.invalid"])
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "{args:?}: {}", String::from_utf8_lossy(&out.stderr));
    };
    std::fs::write(&ledger, open).unwrap();
    git(&["init", "-q", "-b", "main"]);
    git(&["add", "."]);
    git(&["commit", "-qm", "open"]);
    git(&["checkout", "-qb", "maestro/ledger"]);
    std::fs::write(&ledger, answered).unwrap();
    git(&["commit", "-qam", "answer"]);
    git(&["checkout", "-q", "main"]);
    let store = || Store::new(Paths::under(m.path().to_path_buf()), TreeSource::GitRev("main".into()));
    let (r, _) = web(&store(), json!({ "type": "today" }));
    assert!(r.html.contains("You chose yes"), "{}", r.html);
    assert!(r.html.contains("On main · not yet known"), "an overlay is not main: {}", r.html);
    assert!(r.html.contains("1 answers seen waiting to land"), "{}", r.html);
    git(&["merge", "--ff-only", "maestro/ledger"]);
    let (r, _) = web(&store(), json!({ "type": "today" }));
    assert!(!r.html.contains("On main · not yet known"), "the answer landed: {}", r.html);
    assert!(!r.html.contains("answers seen waiting to land"), "{}", r.html);
}

#[test]
fn today_names_other_owner_holds_and_does_not_offer_a_zero_decision_action() {
    let m = all_answered(false);
    let work = m.path().join("work/held-for-you");
    copy_tree(&fixture().join("work/held-for-you"), &work);
    let (r, _) = web(&worktree(m.path()), json!({ "type": "today" }));
    assert!(r.html.contains("No decisions waiting"), "{}", r.html);
    assert!(r.html.contains("View decisions and holds"), "{}", r.html);
    assert!(!r.html.contains("Decide now"), "{}", r.html);
    let need = worktree(m.path()).work().data.unwrap().into_iter().find(|w| w.owner_step()).unwrap();
    assert!(r.html.contains(&need.title), "the same owner hold as the header: {}", r.html);
}

#[test]
fn health_web_distinguishes_unread_and_measured_sources() {
    let m = machine();
    let mut paths = Paths::under(m.path());
    paths.fleet_meta = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/health");
    let store = Store::new(paths, TreeSource::WorkingTree);
    let (r, _) = web(&store, json!({ "type": "health" }));
    assert!(r.html.contains("2 of 4 sessions"));
    assert!(r.html.contains("25% used"));
    assert!(r.html.contains("not measured"));
    assert!(r.html.contains("fleet needs attention"));
    let (unread, _) = web(&worktree(m.path()), json!({ "type": "health" }));
    assert!(unread.html.contains("Host information is unavailable"));
    assert!(unread.html.contains("Token capacity is unavailable"));
}

#[test]
fn health_uses_producer_freshness_and_all_registered_hosts() {
    let m = machine();
    let mut paths = Paths::under(m.path());
    paths.fleet_meta = m.path().join("telemetry");
    std::fs::create_dir_all(&paths.fleet_meta).unwrap();
    let at = "2026-10-02T01:00:00Z";
    let census = json!({"observed_at":at,"host_load":{"mac":{"live":1,"cpus":8,"load_per_cpu":0.2,"mem_avail_pct":40},"gcp-1":{"live":0}},"host_caps":{"mac":8,"gcp-1":2},"host_last_observed":{"mac":{"at":at},"gcp-1":{"at":at}},"reachable_hosts":["mac"],"connections":{"mac":{"codex":{"state":"down"}}},"coverage_gaps":["unmeasured lane"]});
    let capacity = json!({"generated_at":at,"ttl_seconds":1800,"host":{},"lanes":[{"provider":"codex","account":"example","used":90,"state":"red"}],"routing":[]});
    let loops = json!({"evaluated_at":at,"loops":{"census":{"status":"breach","why":"missing host"}}});
    for (name, value) in [("fleet-snapshot.json", census), ("capacity.json", capacity), ("loop-health.json", loops)] {
        std::fs::write(paths.fleet_meta.join(name), value.to_string()).unwrap();
    }
    let store = Store::new(paths.clone(), TreeSource::WorkingTree);
    let v = validate(&spec(json!({"type":"health"}))).unwrap();
    let (r, _) = render_web(&store, &v, at.parse().unwrap(), maestro_view::render::Owner::Ready);
    assert!(r.html.contains("gcp-1"));
    assert!(r.html.contains("fleet needs attention"));
    assert!(r.html.contains("1 account and host coverage gaps"));
    assert!(r.html.contains("data-state=\"fail\""));
    assert!(r.html.contains("90% used"));
    assert!(r.html.contains("Incident history is incomplete"));
    // Rewriting the files refreshes mtime but never makes their producer readings fresh.
    let (old, _) = render_web(&store, &v, "2026-10-03T01:00:00Z".parse().unwrap(), maestro_view::render::Owner::Ready);
    assert!(old.html.contains("Stale · sampled"));
    assert!(old.html.contains("90% used · stale reading"));
    assert!(!old.html.contains("data-state=\"ok\""));
}

#[test]
fn missing_provider_measurements_cannot_certify_fleet() {
    let m = machine();
    let paths = Paths::under(m.path());
    std::fs::create_dir_all(&paths.fleet_meta).unwrap();
    let at = "2026-10-23T12:00:00Z";
    let mut census = json!({"observed_at":at,"host_load":{"mac":{"live":1,"cpus":8,"load_per_cpu":0.2,"mem_avail_pct":40},"nuc":{"live":0,"cpus":8,"load_per_cpu":0.1,"mem_avail_pct":80}},"host_caps":{"mac":8,"nuc":3},"host_last_observed":{"mac":{"at":at},"nuc":{"at":at}},"reachable_hosts":["mac","nuc"],"connections":{}});
    let capacity = json!({"generated_at":at,"ttl_seconds":1800,"host":{},"lanes":[{"provider":"codex","account":"fixture","used":20,"state":"green"}],"routing":[]});
    let loops = json!({"evaluated_at":at,"loops":{"census":{"status":"ok","why":"fixture"}}});
    for (name, value) in [("capacity.json", capacity), ("loop-health.json", loops)] {
        std::fs::write(paths.fleet_meta.join(name), value.to_string()).unwrap();
    }
    for name in ["capacity-history.jsonl", "capacity.log", "signals.jsonl", "usage-watch.jsonl"] {
        std::fs::write(paths.fleet_meta.join(name), "").unwrap();
    }
    for connections in [
        json!({}),
        json!({"mac":{"codex":{"state":"up"}}}),
        json!({"mac":{"codex":{"state":"up"}},"nuc":{}}),
        json!({"mac":{"codex":{"state":"up"}},"nuc":{"codex":{"state":"unknown"}}}),
    ] {
        census["connections"] = connections;
        std::fs::write(paths.fleet_meta.join("fleet-snapshot.json"), census.to_string()).unwrap();
        let (r, _) = web(&Store::new(paths.clone(), TreeSource::WorkingTree), json!({"type":"health"}));
        assert!(r.html.contains("Fleet status is incomplete."), "unmeasured providers must remain incomplete");
        assert!(!r.html.contains("No problems reported in current readings."));
        if census["connections"].as_object().unwrap().is_empty() {
            assert!(!r.html.contains("No impaired connections reported."));
        }
    }
    census["connections"] = json!({"mac":{"codex":{"state":"up"}},"nuc":{"codex":{"state":"idle"}}});
    std::fs::write(paths.fleet_meta.join("fleet-snapshot.json"), census.to_string()).unwrap();
    let (r, _) = web(&Store::new(paths, TreeSource::WorkingTree), json!({"type":"health"}));
    assert!(
        r.html.contains("No problems reported in current readings."),
        "readable complete scope must not always be incomplete"
    );
}

#[test]
fn decisions_skips_in_flight_asks_and_page_includes_persistent_toast_host() {
    let dir = tempfile::tempdir().unwrap();
    let asks = dir.path().join("workspace/.broomva/asks");
    std::fs::create_dir_all(&asks).unwrap();
    std::fs::write(
        asks.join("demo.yaml"),
        r#"ledger: demo
asks:
  - id: first
    headline: First decision
    ask: Should we do first?
    blocking: true
    class: authority
    options:
      - id: yes
        label: Yes
  - id: second
    headline: Second decision
    ask: Should we do second?
    blocking: false
    class: authority
    options:
      - id: ship
        label: Ship it
"#,
    )
    .unwrap();
    let store = Store::new(Paths::under(dir.path()), TreeSource::WorkingTree);
    let spec = json!({ "root": "page", "blocks": { "page": { "type": "decisions" } } });
    let validated = maestro_view::catalog::validate(&spec).unwrap();
    let mut pending = std::collections::BTreeSet::new();
    pending.insert(("demo.yaml".to_string(), "first".to_string()));
    let (rendered, shell) = maestro_view::render::render_web_with_pending(
        &store,
        &validated,
        at(),
        maestro_view::render::Owner::Ready,
        pending,
    );
    assert!(
        rendered.html.contains(r#"data-handle="second""#),
        "decisions landing should advance past the in-flight first ask"
    );
    assert!(rendered.html.contains(r#"data-pending="true""#), "queue row for in-flight ask should be marked pending");
    let doc = maestro_view::page::web(&rendered.html, "Decisions", "/decisions", &shell);
    assert!(doc.contains(r#"class="mv-toasts" data-toasts="true""#), "web shell must carry persistent toast host");
}

#[test]
fn owner_script_matches_flat_receipt_wire_contract() {
    let js = maestro_view::page::OWNER_JS;
    assert!(js.contains("done.id"), "owner.js must read flat done.id from /owner/answer/finish");
    assert!(js.contains("receipt.landing"), "owner.js must read receipt.landing (not receipt.landed)");
    assert!(!js.contains("done.receipt"), "owner.js must not expect nested done.receipt");
    assert!(!js.contains("receipt.landed"), "owner.js must not reference nonexistent receipt.landed");
}

#[test]
fn decision_cards_and_queue_handle_expires_at_and_archived_reason() {
    let dir = tempfile::tempdir().unwrap();
    let asks = dir.path().join("workspace/.broomva/asks");
    std::fs::create_dir_all(&asks).unwrap();
    std::fs::write(
        asks.join("ttl.yaml"),
        r#"asks:
  - id: expired-one
    headline: Expired decision
    ask: Should have expired
    blocking: true
    class: decision
    expires_at: "2026-10-20T00:00:00Z"
    options:
      - id: yes
        label: Yes
  - id: future-one
    headline: Future expiry decision
    ask: Still open with TTL
    blocking: true
    class: decision
    expires_at: "2026-10-25T15:00:00Z"
    options:
      - id: ship
        label: Ship
  - id: malformed-one
    headline: Malformed TTL decision
    ask: Bad timestamp stays open
    blocking: true
    class: decision
    expires_at: "bogus-date"
    options:
      - id: keep
        label: Keep
  - id: dismissed-one
    headline: Dismissed decision
    ask: Archived by owner
    blocking: false
    class: decision
    status: archived
    archived_at: "2026-10-22T09:00:00Z"
    archived_reason: "no longer needed"
"#,
    )
    .unwrap();
    let store = Store::new(Paths::under(dir.path()), TreeSource::WorkingTree);

    // 1. Decisions queue excludes expired-one, keeps future-one and malformed-one (fail-closed).
    let q_spec = json!({ "root": "page", "blocks": { "page": { "type": "decisions" } } });
    let q_val = maestro_view::catalog::validate(&q_spec).unwrap();
    let (q_rendered, _) = maestro_view::render::render_web(&store, &q_val, at(), maestro_view::render::Owner::Ready);
    assert!(!q_rendered.html.contains("expired-one"), "expired ask must not appear in open Decisions queue");
    assert!(q_rendered.html.contains("future-one"), "future-TTL ask must appear in open Decisions queue");
    assert!(q_rendered.html.contains("malformed-one"), "malformed-TTL ask must fail closed and stay in queue");
    assert!(
        q_rendered.html.contains(r#"data-expires-at="2026-10-25T15:00:00Z""#),
        "future expires_at chip must appear on the Decision card"
    );
    assert!(q_rendered.html.contains("Expires "), "expiry label must be rendered");
    assert!(q_rendered.html.contains(r#"data-dismiss-bar="true""#), "secondary dismiss control must be rendered");

    // 2. Inspecting the expired ask directly surfaces it clearly as expired without an answer bar.
    let exp_spec = json!({
        "root": "page",
        "blocks": { "page": { "type": "decision", "props": { "ledger": "ttl.yaml", "id": "expired-one" } } }
    });
    let exp_val = maestro_view::catalog::validate(&exp_spec).unwrap();
    let (exp_rendered, _) =
        maestro_view::render::render_web(&store, &exp_val, at(), maestro_view::render::Owner::Ready);
    assert!(exp_rendered.html.contains(r#"data-expired="true""#), "expired ask must show Expired badge/callout");
    assert!(exp_rendered.html.contains("No longer waiting for an answer."));
    assert!(!exp_rendered.html.contains(r#"data-answer-bar="true""#), "expired ask must not offer answer bar");

    // 3. Malformed expires_at stays open and renders no bogus expiry chip.
    let mal_spec = json!({
        "root": "page",
        "blocks": { "page": { "type": "decision", "props": { "ledger": "ttl.yaml", "id": "malformed-one" } } }
    });
    let mal_val = maestro_view::catalog::validate(&mal_spec).unwrap();
    let (mal_rendered, _) =
        maestro_view::render::render_web(&store, &mal_val, at(), maestro_view::render::Owner::Ready);
    assert!(mal_rendered.html.contains(r#"data-answer-bar="true""#), "malformed expires_at must remain answerable");
    assert!(!mal_rendered.html.contains("data-expires-at="), "malformed expires_at must not render expiry chip");
    assert!(!mal_rendered.html.contains("data-expired="));

    // 4. Archived/dismissed ask renders archived_reason and archived_at cleanly.
    let arch_spec = json!({
        "root": "page",
        "blocks": { "page": { "type": "decision", "props": { "ledger": "ttl.yaml", "id": "dismissed-one" } } }
    });
    let arch_val = maestro_view::catalog::validate(&arch_spec).unwrap();
    let (arch_rendered, _) =
        maestro_view::render::render_web(&store, &arch_val, at(), maestro_view::render::Owner::Ready);
    assert!(arch_rendered.html.contains("Archived: "), "{}", arch_rendered.html);
    assert!(arch_rendered.html.contains("no longer needed"), "{}", arch_rendered.html);
    assert!(arch_rendered.html.contains("2026-10-22T09:00:00Z"), "{}", arch_rendered.html);

    // 5. Asks block with state=archived surfaces both explicitly archived and expired asks.
    let list_spec = json!({
        "root": "page",
        "blocks": { "page": { "type": "asks", "props": { "state": "archived" } } }
    });
    let list_val = maestro_view::catalog::validate(&list_spec).unwrap();
    let list_rendered = maestro_view::render::render_at(&store, &list_val, at());
    assert!(list_rendered.html.contains("Expired decision"), "archived asks view must surface expired asks");
    assert!(list_rendered.html.contains("expired"), "expired ask must be clearly marked");
    assert!(list_rendered.html.contains("Dismissed decision"));
}
