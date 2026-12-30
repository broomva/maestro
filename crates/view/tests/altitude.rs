//! Semantic-altitude container queries (`strip` / `card` / `dossier`) on `ask` and `initiatives`
//! blocks: one ledger-backed DOM adapts across narrow embeds and wide browser panes with zero JS.

use maestro_store::{Paths, Store, TreeSource, broomva_paths};
use maestro_view::{page, render_at, validate};
use serde_json::json;
use std::path::{Path, PathBuf};

fn fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/machine")
}

fn store_at(root: &Path) -> Store {
    Store::new(Paths::under(root.to_path_buf()), TreeSource::WorkingTree)
}

fn at() -> jiff::Timestamp {
    "2026-10-23T12:00:00Z".parse().unwrap()
}

fn copy_tree(from: &Path, to: &Path) {
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let dest = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            std::fs::create_dir_all(&dest).unwrap();
            copy_tree(&entry.path(), &dest);
        } else {
            std::fs::copy(entry.path(), dest).unwrap();
        }
    }
}

#[test]
fn css_declares_inline_size_container_and_three_altitude_tiers() {
    let css = page::css();
    assert!(css.contains(r#".mv-card[data-type="ask"]"#), "ask container selector missing");
    assert!(css.contains(r#".mv-card[data-type="initiatives"]"#), "initiatives container selector missing");
    assert!(css.contains("container-type: inline-size;"), "must use inline-size containment");
    assert!(!css.contains("container-type: size;"), "size containment collapses vertical stack height");
    assert!(css.contains("container-name: mv-block;"), "named container missing");
    assert!(css.contains("@container mv-block (max-width: 379px)"), "strip tier query missing");
    assert!(css.contains("@container mv-block (min-width: 680px)"), "dossier tier query missing");
}

#[test]
fn ask_block_emits_ledger_backed_strip_card_and_dossier_fields() {
    let tmp = tempfile::tempdir().unwrap();
    copy_tree(&fixture(), tmp.path());
    let ledger = broomva_paths::repo_path("asks", &tmp.path().join("workspace")).unwrap().join("rich-arc.yaml");
    std::fs::write(
        &ledger,
        r#"arc: rich-arc
ticket: BRO-9999
tz: America/Bogota
lanes: [release]
opened: 2026-10-20T10:00Z
asks:
  - id: ship-v2
    headline: "Ship v2 to production now?"
    ask: "Ship v2?"
    class: decision
    gates: [release, billing]
    blocking: true
    preanswerable: false
    default: "Wait until Monday morning"
    stakes: "Billing migration touches live invoices."
    why_you: "Production spend approval requires the owner."
    project: billing
    asked_at: "2026-10-20T11:00Z"
    exhausted: ["read: checked staging"]
    options:
      - id: ship
        label: Ship today
        consequence: Cuts over immediately with rollback script.
        recommended: true
      - id: wait
        label: Wait until Monday
        consequence: Holds migration over the weekend.
"#,
    )
    .unwrap();

    let spec = validate(&json!({
        "root": "a",
        "blocks": {
            "a": { "type": "ask", "props": { "ledger": "rich-arc.yaml", "id": "ship-v2" } }
        }
    }))
    .unwrap();
    let rendered = render_at(&store_at(tmp.path()), &spec, at());

    // Strip tier cue
    assert!(rendered.html.contains(r#"class="mv-ask-rec mv-alt-strip-only""#), "{}", rendered.html);
    assert!(rendered.html.contains("Recommended: Ship today"), "{}", rendered.html);
    // Card tier fields
    assert!(rendered.html.contains(r#"class="mv-ask-stakes mv-alt-card""#), "{}", rendered.html);
    assert!(rendered.html.contains("Billing migration touches live invoices."), "{}", rendered.html);
    assert!(rendered.html.contains(r#"class="mv-ask-why mv-alt-card""#), "{}", rendered.html);
    assert!(rendered.html.contains("Production spend approval requires the owner."), "{}", rendered.html);
    // Dossier tier fields
    assert!(rendered.html.contains(r#"class="mv-option-consequence mv-alt-dossier bv-meta""#), "{}", rendered.html);
    assert!(rendered.html.contains(r#"class="mv-dossier mv-ask-dossier mv-alt-dossier""#), "{}", rendered.html);
    assert!(rendered.html.contains("Wait until Monday morning"), "{}", rendered.html);
    assert!(rendered.html.contains("release, billing"), "{}", rendered.html);
    assert!(rendered.html.contains(r#"class="mv-hash mv-alt-dossier bv-meta""#), "{}", rendered.html);

    // Self-contained snapshot carries CSS container queries and zero script tags.
    let doc = page::snapshot(&rendered.html, Some("dark"));
    assert!(doc.contains("@container mv-block (max-width: 379px)"));
    assert!(doc.contains("@container mv-block (min-width: 680px)"));
    assert!(!doc.contains("<script"));
}

#[test]
fn ask_block_omits_optional_altitude_elements_when_absent_and_escapes_text() {
    let tmp = tempfile::tempdir().unwrap();
    copy_tree(&fixture(), tmp.path());
    let ledger = broomva_paths::repo_path("asks", &tmp.path().join("workspace")).unwrap().join("minimal-arc.yaml");
    std::fs::write(
        &ledger,
        r#"arc: minimal-arc
asks:
  - id: bare
    ask: "Plain question"
    blocking: false
    no_default_because: spends-money
    stakes: "<img src=x onerror=alert(1)>"
"#,
    )
    .unwrap();

    let spec = validate(&json!({
        "root": "a",
        "blocks": {
            "a": { "type": "ask", "props": { "ledger": "minimal-arc.yaml", "id": "bare" } }
        }
    }))
    .unwrap();
    let html = render_at(&store_at(tmp.path()), &spec, at()).html;

    assert!(!html.contains("mv-ask-rec"), "no recommended option should omit strip rec: {html}");
    assert!(!html.contains("mv-ask-why"), "absent why_you should be omitted: {html}");
    assert!(!html.contains("mv-options"), "empty options should be omitted: {html}");
    assert!(html.contains("<dt>No default</dt><dd>spends-money</dd>"), "{html}");
    assert!(!html.contains("<img src=x"), "HTML in stakes must be escaped: {html}");
    assert!(html.contains("&lt;img src=x onerror=alert(1)&gt;"), "{html}");
}

#[test]
fn initiatives_block_emits_ledger_backed_altitude_fields_and_handles_unavailable() {
    let tmp = tempfile::tempdir().unwrap();
    copy_tree(&fixture(), tmp.path());
    let init_file = broomva_paths::repo_path("initiatives", &tmp.path().join("workspace")).unwrap().join("rich.yaml");
    std::fs::write(
        &init_file,
        r#"id: rich
title: "Rich initiative"
intent: "Verify semantic altitude rendering for <initiatives>."
stated: 2026-10-15
status: blocked_on_owner
next_action: "Approve the rollout gate."
driver: fleet
summary: "Short summary shown at card and dossier widths."
waiting_on:
  - kind: ask
    ref: "demo-arc.yaml#merge-now"
review_by: "2026-11-30"
exit: "Rollout verified across MCP App and PWA."
"#,
    )
    .unwrap();

    let spec = validate(&json!({
        "root": "i",
        "blocks": { "i": { "type": "initiatives", "props": { "all": true } } }
    }))
    .unwrap();
    let html = render_at(&store_at(tmp.path()), &spec, at()).html;

    assert!(html.contains(r#"class="mv-row-head""#), "{html}");
    assert!(html.contains(r#"class="mv-init-summary mv-alt-card""#), "{html}");
    assert!(html.contains("Short summary shown at card and dossier widths."), "{html}");
    assert!(html.contains(r#"class="mv-init-driver mv-alt-card bv-meta""#), "{html}");
    assert!(html.contains("Driver: fleet"), "{html}");
    assert!(html.contains(r#"class="mv-dossier mv-init-dossier mv-alt-dossier""#), "{html}");
    assert!(html.contains("Verify semantic altitude rendering for &lt;initiatives&gt;."), "{html}");
    assert!(html.contains("ask: demo-arc.yaml#merge-now"), "{html}");
    assert!(html.contains("2026-11-30"), "{html}");
    assert!(html.contains("Rollout verified across MCP App and PWA."), "{html}");

    // Unreadable store still renders unavailable, never zero.
    let empty = tempfile::tempdir().unwrap();
    let missing = render_at(&store_at(empty.path()), &spec, at()).html;
    assert!(missing.contains(r#"data-type="initiatives" data-state="unavailable""#), "{missing}");
    assert!(!missing.contains("mv-init-dossier"), "{missing}");
}
