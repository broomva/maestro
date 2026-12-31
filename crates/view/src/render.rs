//! Render a validated tree to HTML with maud, every value read from one Store.
//!
//! One render reads each source once ([`Reads`]), so every block on a screen agrees with
//! every other. A section that could not be read renders as unavailable with its source and
//! reason, never as 0 or an empty list; a section that read in part says so.

use crate::catalog::{AskFilter, Block, Drop, Gap, Node, Validated};
use maestro_core::Section;
use maestro_core::ask::AskState;
use maestro_store::views::{self, Reads, Snapshot};
use maestro_store::{LedgerFile, Store};
use maud::{Markup, html};
use serde::Serialize;
use sha2::{Digest, Sha256};

const DEFAULT_ROWS: usize = 8;
/// The most rows a list without a `limit` prop shows (loops, initiatives, fleet).
const MAX_ROWS: usize = crate::catalog::MAX_LIMIT as usize;

/// One render: the fragment the app swaps in, its revision, and what was dropped.
#[derive(Debug, Clone, Serialize)]
pub struct Rendered {
    /// The fragment for `#maestro-root`.
    pub html: String,
    /// sha256 of `html`, hex. Equal revisions mean an identical screen.
    pub revision: String,
    /// The tree the store was read at, e.g. `git:origin/main@abc1234`.
    pub tree: String,
    pub drops: Vec<Drop>,
    /// The spec of what was placed: what the app polls with.
    pub spec: serde_json::Value,
}

/// Whether the web pages can take the owner's answer (BRO-4042).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Owner {
    /// Answering is not offered here, and why.
    Off(String),
    /// No passkey is enrolled yet: the page links to enrollment.
    Enroll,
    /// A passkey is enrolled: an open decision takes its answer in place.
    Ready,
    /// The page was opened at another address than the secure one that takes answers: it links there.
    Elsewhere(String),
}

/// Pre-signature destination check for an open decision (BRO-4229): what Maestro knows right now
/// about where a signed answer will be delivered, checked against this host's T3 registry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AnswerRoute {
    /// Exact open thread on this host's local T3 environment; direct T3 wake is supported.
    DirectLocal { session: String, environment: Option<String>, thread: String },
    /// Names a linked remote T3 environment; the local T3 CLI transport cannot route it directly.
    RemoteLinkedUnsupported { session: String, environment: String, thread: String, fallback: Option<String> },
    /// Names a remote T3 environment that is not linked on this host (never routed locally).
    RemoteUnlinked { session: String, environment: String, thread: String, fallback: Option<String> },
    /// Origin names a T3 session that does not resolve to an open local thread (e.g. shortened
    /// UUID, worktree label, archived/deleted thread, or unknown id).
    UnresolvedT3 { session: String, reason: String, fallback: Option<String> },
    /// Origin names a T3 session, but this host's T3 registry is absent or unreadable.
    T3RegistryUnavailable { session: String, reason: String, fallback: Option<String> },
    /// Origin is absent or names a non-T3 surface (e.g. Paseo or Direct).
    NonT3OrMissing { origin: Option<String>, fallback: Option<String> },
}

/// Resolves an ask's `origin.session` to its pre-signature [`AnswerRoute`] (BRO-4229).
pub type RouteResolver<'a> = &'a dyn Fn(Option<&str>) -> AnswerRoute;

pub(crate) struct Ctx<'a> {
    pub(crate) store: &'a Store,
    pub(crate) reads: Reads,
    pub(crate) snap: Snapshot,
    /// The render's clock: ages on the decisions screens are measured from it.
    pub(crate) at: jiff::Timestamp,
    /// Where an open decision's answers are drafted (BRO-3590); `None` keeps the read-only bar.
    pub(crate) answer_thread: Option<crate::handoff::AnswerThread>,
    /// A web page (BRO-4042): an open decision takes its answer there, signed with the owner's
    /// passkey; the App never offers it. `None` in the App.
    pub(crate) web: Option<Owner>,
    /// Where the owner answers (BRO-4042): the secure web page's origin. Outside the web pages
    /// (the MCP App, the snapshot), an open decision links there to be signed with the passkey.
    pub(crate) answer_origin: Option<String>,
    /// Optional pre-signature destination resolver for an ask's `origin.session` (BRO-4229).
    route_resolver: Option<RouteResolver<'a>>,
    /// `(ledger, handle)` pairs currently in the daemon's undo/write window, so `/decisions`
    /// advances past just-signed answers immediately.
    pub(crate) in_flight: std::collections::BTreeSet<(String, String)>,
    /// Asks answered in the working tree or on maestro/answers but open at the read tree, read once per render
    /// and only by a block that shows them.
    unlanded: std::cell::OnceCell<Section<Vec<views::Waiting>>>,
    main_asks: std::cell::OnceCell<Section<Vec<maestro_store::LedgerFile>>>,
    /// Blocks that need document-unique ids (the inbox's radio groups) take the next number.
    ids: std::cell::Cell<usize>,
    /// The plan graphs, the economy and the read commit's date, read once per render and only
    /// by a block that shows them.
    plans: std::cell::OnceCell<Section<Vec<(String, maestro_core::plan::PlanGraph)>>>,
    economy: std::cell::OnceCell<Section<serde_json::Value>>,
    committed: std::cell::OnceCell<Result<Option<jiff::Timestamp>, String>>,
}

impl Ctx<'_> {
    /// Resolve the pre-signature answer delivery route for an ask's `origin.session`, when the
    /// web host supplied a route resolver.
    pub(crate) fn route_for(&self, origin_session: Option<&str>) -> Option<AnswerRoute> {
        self.route_resolver.map(|f| f(origin_session))
    }

    /// Whether an ask is currently in the daemon's undo or write window.
    pub(crate) fn is_in_flight(&self, ledger: &str, handle: &str) -> bool {
        self.in_flight.contains(&(ledger.to_string(), handle.to_string()))
    }

    /// Whether the open row exists only on the ledger branch.
    pub(crate) fn filed(&self, lf: &maestro_store::LedgerFile, ask: &maestro_core::ask::Ask) -> bool {
        let main = self.main_asks();
        main.data.as_ref().is_some_and(|ledgers| {
            !main.errors.iter().any(|e| views::may_hide(&e.at, &lf.file))
                && !ledgers
                    .iter()
                    .filter(|l| l.file == lf.file)
                    .flat_map(|l| &l.ledger.asks)
                    .any(|a| a.id == ask.id && a.uid == ask.uid)
        })
    }

    pub(crate) fn main_asks(&self) -> &Section<Vec<maestro_store::LedgerFile>> {
        self.main_asks.get_or_init(|| {
            if self.store.asks_from_main() {
                Store::new(self.store.paths.clone(), maestro_store::TreeSource::GitRev("origin/main".into()))
                    .asks_at_tree()
            } else {
                self.store.asks_at_tree()
            }
        })
    }

    /// A number no other block of this render has taken.
    pub(crate) fn next_id(&self) -> usize {
        let n = self.ids.get();
        self.ids.set(n + 1);
        n
    }

    pub(crate) fn plans(&self) -> &Section<Vec<(String, maestro_core::plan::PlanGraph)>> {
        self.plans.get_or_init(|| self.store.plans())
    }

    pub(crate) fn economy(&self) -> &Section<serde_json::Value> {
        self.economy.get_or_init(|| views::economy(&self.store.usage(), self.at))
    }

    /// When the commit read was made; `Ok(None)` for the working tree.
    pub(crate) fn committed(&self) -> &Result<Option<jiff::Timestamp>, String> {
        self.committed.get_or_init(|| self.store.committed_at())
    }

    pub(crate) fn unlanded(&self) -> &Section<Vec<views::Waiting>> {
        self.unlanded.get_or_init(|| {
            let at_rev = self.reads.asks.data.as_deref().unwrap_or_default();
            views::unlanded(self.store, at_rev)
        })
    }
}

/// Render `v` from `store`, read now. Each call reads the store anew.
pub fn render(store: &Store, v: &Validated) -> Rendered {
    render_at(store, v, views::now())
}

/// Render as of `at` (loop notices depend on the clock); tests pin it.
pub fn render_at(store: &Store, v: &Validated, at: jiff::Timestamp) -> Rendered {
    render_with(store, v, at, None)
}

/// Render as of `at`, with open decisions offering the T3 answer handoff to `answer_thread`.
pub fn render_with(
    store: &Store,
    v: &Validated,
    at: jiff::Timestamp,
    answer_thread: Option<&crate::handoff::AnswerThread>,
) -> Rendered {
    let store = store.read_scope();
    let cx = Ctx::new(&store, at, answer_thread, None, None);
    finish(&cx, v, node(&cx, &v.root))
}

/// Render for the MCP App and the snapshot (BRO-4042): every open decision links to the secure web
/// page at `answer_origin`, where it is answered with the owner's passkey.
pub fn render_app(store: &Store, v: &Validated, at: jiff::Timestamp, answer_origin: Option<&str>) -> Rendered {
    let store = store.read_scope();
    let cx = Ctx::new(&store, at, None, None, answer_origin.map(str::to_string));
    finish(&cx, v, node(&cx, &v.root))
}

/// Render for the web pages (BRO-3783): the decision screens laid out as the approved design,
/// with the header's [`Shell`](crate::page::Shell) read in the same render, so the header and
/// the page never disagree. Every other block renders as [`render_with`] renders it.
pub fn render_web(store: &Store, v: &Validated, at: jiff::Timestamp, owner: Owner) -> (Rendered, crate::page::Shell) {
    render_web_with_pending(store, v, at, owner, std::collections::BTreeSet::new())
}

/// Like [`render_web`], knowing which `(ledger, handle)` answers are already signed and saving.
pub fn render_web_with_pending(
    store: &Store,
    v: &Validated,
    at: jiff::Timestamp,
    owner: Owner,
    in_flight: std::collections::BTreeSet<(String, String)>,
) -> (Rendered, crate::page::Shell) {
    render_web_with_route(store, v, at, owner, in_flight, None)
}

/// Like [`render_web_with_pending`], with a pre-signature destination resolver for open asks
/// (BRO-4229).
pub fn render_web_with_route(
    store: &Store,
    v: &Validated,
    at: jiff::Timestamp,
    owner: Owner,
    in_flight: std::collections::BTreeSet<(String, String)>,
    route_resolver: Option<RouteResolver<'_>>,
) -> (Rendered, crate::page::Shell) {
    let store = store.read_scope();
    let mut cx = Ctx::new(&store, at, None, Some(owner), None);
    cx.in_flight = in_flight;
    cx.route_resolver = route_resolver;
    let screen = match &v.root.block {
        Block::Today(_) => crate::screens::web_today::today(&cx, &v.root.id),
        Block::Decisions(p) if p.project.is_none() => crate::screens::web::decisions(&cx, &v.root.id, p),
        Block::Decision(p) => crate::screens::web::decide(&cx, &v.root.id, &p.ledger, &p.id),
        Block::Health(_) => crate::screens::health_web::health(&cx, &v.root.id),
        _ => node(&cx, &v.root),
    };
    let rendered = finish(&cx, v, screen);
    (rendered, crate::screens::web::shell(&cx))
}

/// The web header's [`Shell`](crate::page::Shell) alone, for a page rendered from another source
/// than the store (the Flows pages read the flow ledger): the same read the other pages' header is.
pub fn web_shell(store: &Store, at: jiff::Timestamp, owner: Owner) -> crate::page::Shell {
    let store = store.read_scope();
    let cx = Ctx::new(&store, at, None, Some(owner), None);
    crate::screens::web::shell(&cx)
}

impl<'a> Ctx<'a> {
    fn new(
        store: &'a Store,
        at: jiff::Timestamp,
        answer_thread: Option<&crate::handoff::AnswerThread>,
        web: Option<Owner>,
        answer_origin: Option<String>,
    ) -> Self {
        let reads = Reads::of(store);
        let waiting = views::unlanded(store, reads.asks.data.as_deref().unwrap_or_default());
        let snap = views::snapshot_with_waiting(store, &reads, at, &waiting);
        Ctx {
            store,
            reads,
            snap,
            at,
            answer_thread: answer_thread.cloned(),
            web,
            answer_origin,
            route_resolver: None,
            in_flight: std::collections::BTreeSet::new(),
            unlanded: std::cell::OnceCell::from(waiting),
            main_asks: std::cell::OnceCell::new(),
            ids: std::cell::Cell::new(0),
            plans: std::cell::OnceCell::new(),
            economy: std::cell::OnceCell::new(),
            committed: std::cell::OnceCell::new(),
        }
    }
}

/// The screen with its footer, and the revision of the whole fragment.
fn finish(cx: &Ctx, v: &Validated, screen: Markup) -> Rendered {
    let body = html! {
        div class="mv-screen" {
            (screen)
            @if cx.web.is_some() { (provenance(cx)) }
            @else { footer class="mv-foot bv-meta" { "Read from " span class="bv-code" { (cx.snap.tree) } } }
        }
    };
    let html = body.into_string();
    let revision = hex(&Sha256::digest(html.as_bytes()));
    Rendered { html, revision, tree: cx.snap.tree.clone(), drops: v.drops.clone(), spec: v.kept.clone() }
}

/// Request observation time and source scope are separate from the producers' own timestamps.
fn provenance(cx: &Ctx) -> Markup {
    let local = cx.at.to_zoned(jiff::tz::TimeZone::system());
    let state = |has_data: bool, partial: bool| {
        if !has_data {
            "unavailable"
        } else if partial {
            "partial"
        } else {
            "read"
        }
    };
    let reads = &cx.reads;
    let unlanded = cx.unlanded();
    let sources = [
        ("Decisions", reads.asks.source.as_str(), reads.asks.data.is_some(), reads.asks.errors.as_slice()),
        ("Answers waiting to land", unlanded.source.as_str(), unlanded.data.is_some(), unlanded.errors.as_slice()),
        ("Work", reads.work.source.as_str(), reads.work.data.is_some(), reads.work.errors.as_slice()),
        ("Loop definitions", reads.loops.source.as_str(), reads.loops.data.is_some(), reads.loops.errors.as_slice()),
        ("Tick receipts", reads.ticks.source.as_str(), reads.ticks.data.is_some(), reads.ticks.errors.as_slice()),
        (
            "Initiatives",
            reads.initiatives.source.as_str(),
            reads.initiatives.data.is_some(),
            reads.initiatives.errors.as_slice(),
        ),
        ("Fleet reports", reads.fleet.source.as_str(), reads.fleet.data.is_some(), reads.fleet.errors.as_slice()),
    ];
    html! {
        details class="mv-provenance" {
            summary {
                "Data sources"
                span { "Read at " time datetime=(cx.at) { (local.strftime("%H:%M:%S %Z")) } }
            }
            div class="mv-provenance-body" {
                p { "Read time is when Maestro loaded these sources. It does not establish when each producer last updated them." }
                p { "Workspace revision: " code { (cx.snap.tree) } }
                @if let Ok(Some(committed)) = cx.committed() {
                    p { "Revision committed: " time datetime=(committed) { (committed) } ". This is the commit date, not the age of live data." }
                }
                ul class="mv-list" {
                    @for (name, source, has_data, errors) in sources {
                        li data-source-state=(state(has_data, !errors.is_empty())) {
                            strong { (name) } " · " (state(has_data, !errors.is_empty()))
                            code { (source) }
                            @for error in errors { p class="mv-source-error" { (error.at) ": " (error.reason) } }
                        }
                    }
                }
            }
        }
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn node(cx: &Ctx, n: &Node) -> Markup {
    match &n.block {
        Block::Stack(p) => {
            let gap = match p.gap {
                Gap::Tight => "tight",
                Gap::Normal => "normal",
                Gap::Loose => "loose",
            };
            html! { div class="mv-stack" data-gap=(gap) data-block=(n.id) { @for c in &n.children { (node(cx, c)) } } }
        }
        Block::Snapshot(_) => snapshot(cx, &n.id),
        Block::Needs(p) => needs(cx, &n.id, p.project.as_deref(), rows(p.limit)),
        Block::Asks(p) => asks(cx, &n.id, p),
        Block::Ask(p) => ask(cx, &n.id, &p.ledger, &p.id),
        Block::Work(p) => work(cx, &n.id, p.state, rows(p.limit)),
        Block::Loops(p) => loops(cx, &n.id, p.id.as_deref(), p.drifting),
        Block::Initiatives(p) => initiatives(cx, &n.id, p.all),
        Block::Fleet(_) => fleet(cx, &n.id),
        Block::Sessions(_) => sessions(&n.id),
        Block::Today(_) => crate::screens::today(cx, &n.id),
        Block::Health(_) => crate::screens::health(cx, &n.id),
        Block::Decisions(p) => crate::screens::inbox(cx, &n.id, p),
        Block::Decision(p) => crate::screens::decision(cx, &n.id, &p.ledger, &p.id),
    }
}

fn rows(limit: Option<u8>) -> usize {
    limit.map_or(DEFAULT_ROWS, usize::from)
}

/// A card for one source: its title, a count or "unavailable", the body, and the source line.
pub(crate) fn card<T>(
    id: &str,
    kind: &str,
    title: &str,
    section: &Section<T>,
    count: Option<usize>,
    body: Markup,
) -> Markup {
    let state = match (&section.data, section.errors.is_empty()) {
        (None, _) => "unavailable",
        (Some(_), false) => "partial",
        (Some(_), true) => "ok",
    };
    html! {
        section class="mv-card bv-card" data-block=(id) data-type=(kind) data-state=(state) {
            header class="mv-head" {
                h2 class="mv-title" { (title) }
                @if section.data.is_none() {
                    span class="mv-count mv-unavailable" { "unavailable" }
                } @else if let Some(n) = count {
                    span class="mv-count" { (n) }
                }
            }
            @if section.data.is_none() {
                p class="mv-note" data-tone="danger" { "Could not be read. This is not the same as none." }
            } @else {
                (body)
            }
            (errors(section))
            p class="mv-source bv-meta" { span class="bv-code" { (section.source) } }
        }
    }
}

pub(crate) fn errors<T>(section: &Section<T>) -> Markup {
    html! {
        @if !section.errors.is_empty() {
            details class="mv-errors" {
                summary data-tone="warning" {
                    @if section.data.is_some() { "Partial: " }
                    (section.errors.len()) @if section.errors.len() == 1 { " source" } @else { " sources" } " could not be read"
                }
                ul { @for e in &section.errors { li { span class="bv-code" { (e.at) } ": " (e.reason) } } }
            }
        }
    }
}

pub(crate) fn empty(text: &str) -> Markup {
    html! { p class="mv-empty bv-meta" { (text) } }
}

fn more(shown: usize, total: usize) -> Markup {
    html! { @if total > shown { p class="mv-more bv-meta" { (total - shown) " more not shown" } } }
}

fn tile(label: &str, value: Option<usize>, tone: &str) -> Markup {
    html! {
        div class="mv-tile" data-tone=(tone) {
            @match value {
                Some(n) => span class="mv-tile-value" { (n) },
                None => span class="mv-tile-value mv-unavailable" { "unavailable" },
            }
            span class="mv-tile-label bv-meta" { (label) }
        }
    }
}

fn snapshot(cx: &Ctx, id: &str) -> Markup {
    let s = &cx.snap;
    let needs = s.needs.data.as_ref().map(Vec::len);
    let open = s.asks.data.as_ref().map(|a| a.open);
    // By presentation state: the snapshot's work counts are keyed by the stored state.
    let by = |state| cx.reads.work.data.as_deref().map(|w| views::work_by_state(w, Some(state)).len());
    let running = by(maestro_core::work::WorkState::Running);
    let stuck = by(maestro_core::work::WorkState::Stuck);
    let drifting =
        s.loops.data.as_ref().map(|l| l.iter().filter(|r| !r.drift.is_empty() || !r.notices.is_empty()).count());
    let live = s.initiatives.data.as_ref().map(Vec::len);
    let degraded = [
        s.needs.is_degraded(),
        s.asks.is_degraded(),
        s.work.is_degraded(),
        s.loops.is_degraded(),
        s.initiatives.is_degraded(),
    ]
    .iter()
    .filter(|d| **d)
    .count();
    html! {
        section class="mv-card bv-card" data-block=(id) data-type="snapshot" data-state=(if degraded > 0 { "partial" } else { "ok" }) {
            header class="mv-head" { h2 class="mv-title" { "Snapshot" } }
            div class="mv-tiles" {
                (tile("Needs you", needs, if needs.unwrap_or(0) > 0 { "attention" } else { "neutral" }))
                (tile("Open asks", open, "neutral"))
                (tile("Running", running, "neutral"))
                (tile("Stuck", stuck, if stuck.unwrap_or(0) > 0 { "danger" } else { "neutral" }))
                (tile("Loops drifting", drifting, if drifting.unwrap_or(0) > 0 { "warning" } else { "neutral" }))
                (tile("Live initiatives", live, "neutral"))
            }
            @if degraded > 0 {
                p class="mv-note" data-tone="warning" {
                    (degraded) @if degraded == 1 { " section" } @else { " sections" } " read in part or not at all; counts are lower bounds or unavailable."
                }
            }
        }
    }
}

pub(crate) fn needs(cx: &Ctx, id: &str, project: Option<&str>, limit: usize) -> Markup {
    let section = &cx.snap.needs;
    let list: Vec<_> =
        section.data.iter().flatten().filter(|n| project.is_none() || n.project.as_deref() == project).collect();
    let body = html! {
        // An empty list from a read with errors is not an all-clear: say what was read.
        @if list.is_empty() && section.errors.is_empty() { (empty("Nothing needs you.")) }
        @else if list.is_empty() { (empty("Nothing needs you in what could be read.")) } @else {
            ul class="mv-list" {
                @for n in list.iter().take(limit) {
                    li class="mv-row" data-key=(n.key) {
                        @let work: Vec<_> = cx.reads.work.data.iter().flatten().filter(|w| n.key == format!("work:{}", w.front.id)).collect();
                        @if n.kind == maestro_core::need::NeedKind::OwnerStep && work.len() == 1 {
                            (work_details(work[0]))
                        } @else {
                            span class="mv-row-title" { (n.title) }
                            @if n.kind == maestro_core::need::NeedKind::OwnerStep { p class="mv-note" { "Work details could not be identified uniquely." } }
                        }
                        span class="mv-row-meta bv-meta" {
                            (label(&n.kind))
                            @if let Some(p) = &n.project { " · " (p) }
                            @if let Some(since) = &n.since { " · since " (since) }
                        }
                    }
                }
            }
            (more(list.len().min(limit), list.len()))
        }
    };
    card(id, "needs", "Needs you", section, section.data.as_ref().map(|_| list.len()), body)
}

/// Read-only context for a recorded work item. Work lifecycle stays with its existing writer.
pub(crate) fn work_details(w: &maestro_core::work::WorkItem) -> Markup {
    html! {
        details class="mv-work-context" {
            summary { span class="mv-row-title" { (w.title) } span class="mv-work-state" { (w.work_state.label()) } }
            div class="mv-work-context-body" {
                @if let Some(reason) = w.flag.as_ref().and_then(|f| f.reason.as_deref()) { p { strong { "Recorded hold: " } (reason) } }
                @if w.owner_step() { p { "Start or retry this work through its existing work controller. Maestro shows the recorded hold and does not change work state here." } }
                dl {
                    dt { "Work" } dd { code { (w.slug) } }
                    dt { "Identifier" } dd { code { (w.front.id) } }
                    @if let Some(owner) = &w.front.owner { dt { "Owner" } dd { (owner) } }
                    @if let Some(repo) = &w.front.repo { dt { "Repository" } dd { (repo) } }
                    @if let Some(provider) = &w.front.provider { dt { "Provider" } dd { (provider) } }
                    @if let Some(initiative) = &w.filed_under { dt { "Initiative" } dd { (initiative) } }
                    @if let Some(at) = &w.last_event_at { dt { "Last recorded event" } dd { time datetime=(at) { (at) } } }
                    @else { dt { "Last recorded event" } dd { "Not recorded" } }
                }
            }
        }
    }
}

fn ask_matches(filter: AskFilter, ask: &maestro_core::ask::Ask, now_us: i64) -> bool {
    match filter {
        AskFilter::Open => ask.is_open_at(now_us),
        AskFilter::Answered => ask.state() == AskState::Answered,
        AskFilter::Archived => ask.state() == AskState::Archived || ask.is_expired_at(now_us),
        AskFilter::All => true,
    }
}

fn asks(cx: &Ctx, id: &str, p: &crate::catalog::AsksProps) -> Markup {
    let section = &cx.reads.asks;
    let now_us = views::timestamp_us(cx.at);
    let list: Vec<_> = section
        .data
        .iter()
        .flatten()
        .flat_map(|lf| lf.ledger.asks.iter().map(move |a| (lf, a)))
        .filter(|(_, a)| ask_matches(p.state, a, now_us))
        .filter(|(_, a)| !p.blocking || a.blocking)
        .filter(|(_, a)| p.project.is_none() || a.project == p.project)
        .collect();
    let limit = rows(p.limit);
    let title = match p.state {
        AskFilter::Open => "Open asks",
        AskFilter::Answered => "Answered asks",
        AskFilter::Archived => "Archived asks",
        AskFilter::All => "Asks",
    };
    let body = html! {
        @if list.is_empty() { (empty("No asks match.")) } @else {
            ul class="mv-list" {
                @for (lf, a) in list.iter().take(limit) {
                    li class="mv-row" data-ask=(format!("{}#{}", lf.file, a.handle())) {
                        span class="mv-row-title" { (a.title()) }
                        span class="mv-row-meta bv-meta" {
                            (lf.file)
                            @if a.blocking { " · " span data-tone="attention" { "blocking" } }
                            @if a.is_expired_at(now_us) { " · " span data-tone="warning" { "expired" } }
                            @else if a.is_open_at(now_us) {
                                @if let Some(exp) = a.expires_at.as_deref().filter(|_| a.expires_at_us().is_some()) {
                                    " · expires " (exp)
                                }
                            }
                            @if let Some(at) = &a.asked_at { " · " (at) }
                        }
                    }
                }
            }
            (more(list.len().min(limit), list.len()))
        }
    };
    card(id, "asks", title, section, section.data.as_ref().map(|_| list.len()), body)
}

fn ask(cx: &Ctx, id: &str, ledger: &str, ask_id: &str) -> Markup {
    let section = &cx.reads.asks;
    let file: Option<&LedgerFile> = section.data.iter().flatten().find(|lf| lf.file == ledger);
    let matches: Vec<_> = file
        .into_iter()
        .flat_map(|lf| lf.ledger.asks.iter())
        .filter(|a| a.uid.as_deref() == Some(ask_id) || (a.uid.is_none() && a.id == ask_id))
        .collect();
    let handle = format!("{ledger}#{ask_id}");
    // Errors that may hide the asked-for entry belong on this card; a different ledger's do not.
    let scoped = scope_errors(cx, section, ledger);
    let unread = scoped.errors.iter().any(|e| e.at != section.source);
    let body = match matches.as_slice() {
        [a] => {
            let answer = a.answer_option.as_ref().or(a.answer.as_ref());
            let recommended = a.options.iter().find(|o| o.recommended);
            let default_val = a.default.as_deref().filter(|s| !s.is_empty());
            let has_dossier = default_val.is_some() || a.no_default_because.is_some() || !a.gates.is_empty();
            html! {
                div class="mv-ask" data-ask=(handle) data-hash=(a.hash()) {
                    p class="mv-ask-title" { (a.title()) }
                    p class="mv-row-meta bv-meta" {
                        (label(&a.state()))
                        @if a.blocking { " · " span data-tone="attention" { "blocking" } }
                        @if let Some(p) = &a.project { span class="mv-alt-card" { " · " (p) } }
                        @if let Some(at) = &a.asked_at { span class="mv-alt-card" { " · asked " (at) } }
                    }
                    @if answer.is_none() {
                        @if let Some(rec) = recommended {
                            p class="mv-ask-rec mv-alt-strip-only" { "Recommended: " (rec.label) }
                        }
                    }
                    @if let Some(stakes) = a.stakes.as_deref().filter(|s| !s.is_empty()) {
                        p class="mv-ask-stakes mv-alt-card" { (stakes) }
                    }
                    @if let Some(why) = a.why_you.as_deref().filter(|s| !s.is_empty()) {
                        p class="mv-ask-why mv-alt-card" { (why) }
                    }
                    @if !a.options.is_empty() {
                        ol class="mv-options mv-alt-card" {
                            @for o in &a.options {
                                li class="mv-option" data-option=(o.id) data-recommended=(o.recommended) {
                                    span class="mv-option-label" { (o.label) }
                                    @if o.recommended { " " span class="mv-badge" data-tone="info" { "recommended" } }
                                    @if let Some(c) = &o.consequence {
                                        p class="mv-option-consequence mv-alt-dossier bv-meta" { (c) }
                                    }
                                }
                            }
                        }
                    }
                    @if let Some(answer) = answer {
                        p class="mv-answer" data-tone="success" { "Answered: " (answer) }
                    }
                    @if has_dossier {
                        dl class="mv-dossier mv-ask-dossier mv-alt-dossier" {
                            @if let Some(def) = default_val {
                                dt { "Default" }
                                dd { (def) }
                            }
                            @if let Some(reason) = &a.no_default_because {
                                dt { "No default" }
                                dd { (label(reason)) }
                            }
                            @if !a.gates.is_empty() {
                                dt { "Gates" }
                                dd { (a.gates.join(", ")) }
                            }
                        }
                    }
                    p class="mv-hash mv-alt-dossier bv-meta" { "entry " span class="bv-code" { (a.hash().get(..12).unwrap_or_default()) } }
                }
            }
        }
        [] if unread => html! {
            p class="mv-note" data-tone="danger" {
                span class="bv-code" { (handle) } " could not be read. This is not the same as missing."
            }
        },
        [] if file.is_none() => {
            html! { p class="mv-note" data-tone="warning" { "No ledger named " span class="bv-code" { (ledger) } "." } }
        }
        [] => html! { p class="mv-note" data-tone="warning" { "No ask " span class="bv-code" { (handle) } "." } },
        many => {
            html! { p class="mv-note" data-tone="warning" { span class="bv-code" { (handle) } " names " (many.len()) " asks; address it by uid." } }
        }
    };
    card(id, "ask", "Ask", &scoped, None, body)
}

pub(crate) fn scope_errors<'a>(
    cx: &Ctx,
    section: &'a Section<Vec<LedgerFile>>,
    ledger: &str,
) -> Section<&'a Vec<LedgerFile>> {
    let mut s = section.as_ref();
    let file_at = cx.store.rel(maestro_store::ASKS).map(|dir| format!("{dir}/{ledger}"));
    s.errors.retain(|e| {
        e.at == section.source
            || file_at.as_ref().is_ok_and(|f| e.at == *f || e.at.starts_with(&format!("{f}#")))
            || file_at.is_err()
    });
    s
}

fn work(cx: &Ctx, id: &str, state: Option<maestro_core::work::WorkState>, limit: usize) -> Markup {
    let section = &cx.reads.work;
    let list = views::work_by_state(section.data.as_deref().unwrap_or_default(), state);
    let title = state.map_or("Work", |s| s.label());
    let body = html! {
        @if list.is_empty() { (empty("No work in this state.")) } @else {
            ul class="mv-list" {
                @for w in list.iter().take(limit) {
                    li class="mv-row" data-work=(w.slug) {
                        span class="mv-row-title" { (w.title) }
                        span class="mv-row-meta bv-meta" {
                            span class="mv-state" data-state=(w.work_state.label()) { (w.work_state.label()) }
                            @if let Some(i) = &w.filed_under { " · " (i) }
                            @if let Some(at) = &w.last_event_at { " · " (at) }
                        }
                    }
                }
            }
            (more(list.len().min(limit), list.len()))
        }
    };
    card(id, "work", title, section, section.data.as_ref().map(|_| list.len()), body)
}

fn loops(cx: &Ctx, id: &str, only: Option<&str>, drifting: bool) -> Markup {
    let section = &cx.snap.loops;
    let list: Vec<_> = section
        .data
        .iter()
        .flatten()
        .filter(|r| only.is_none_or(|o| r.id == o))
        .filter(|r| !drifting || !r.drift.is_empty() || !r.notices.is_empty())
        .collect();
    let body = html! {
        @if list.is_empty() { (empty(if drifting { "No loop is drifting." } else { "No loops." })) } @else {
            ul class="mv-list" {
                @for r in list.iter().take(MAX_ROWS) {
                    li class="mv-row" data-loop=(r.id) {
                        span class="mv-row-title" { (r.title) }
                        span class="mv-row-meta bv-meta" {
                            (r.cadence) " · " (r.substrate)
                            @match &r.last_tick {
                                Some(t) => { " · last tick " (t.started_at) },
                                None => { " · no tick recorded" },
                            }
                        }
                        @for d in &r.drift { span class="mv-badge" data-tone="warning" { (label(d)) } }
                        @for n in &r.notices { span class="mv-badge" data-tone="info" { (label(n)) } }
                    }
                }
            }
            (more(list.len().min(MAX_ROWS), list.len()))
        }
    };
    card(id, "loops", "Loops", section, section.data.as_ref().map(|_| list.len()), body)
}

/// The serde name of a drift class or notice, which is its label everywhere else too.
pub(crate) fn label<T: Serialize>(v: &T) -> String {
    match serde_json::to_value(v) {
        Ok(serde_json::Value::String(s)) => s.replace('_', " "),
        Ok(serde_json::Value::Object(o)) => {
            o.get("kind").or_else(|| o.get("class")).and_then(|k| k.as_str()).unwrap_or("notice").replace('_', " ")
        }
        _ => "notice".into(),
    }
}

fn json_scalar(v: &serde_json::Value) -> Option<String> {
    match v {
        serde_json::Value::Null => None,
        serde_json::Value::String(s) if s.is_empty() => None,
        serde_json::Value::String(s) => Some(s.clone()),
        other => Some(other.to_string()),
    }
}

fn initiatives(cx: &Ctx, id: &str, all: bool) -> Markup {
    let section = &cx.reads.initiatives;
    let list: Vec<_> = section.data.iter().flatten().filter(|i| all || i.status.is_live()).collect();
    let body = html! {
        @if list.is_empty() { (empty("No live initiatives.")) } @else {
            ul class="mv-list" {
                @for i in list.iter().take(MAX_ROWS) {
                    @let driver = String::from(i.driver.clone());
                    @let waiting = i
                        .waiting_on
                        .iter()
                        .map(|w| format!("{}: {}", w.kind, w.reference))
                        .collect::<Vec<_>>()
                        .join(", ");
                    @let review_by = i.review_by.as_ref().and_then(json_scalar);
                    @let exit = i.exit.as_deref().filter(|s| !s.is_empty());
                    li class="mv-row" data-initiative=(i.id) {
                        div class="mv-row-head" {
                            span class="mv-row-title" { (i.title) }
                            span class="mv-row-meta bv-meta" { (label(&i.status)) }
                        }
                        @if !i.next_action.is_empty() { p class="mv-row-body" { "Next: " (i.next_action) } }
                        @if let Some(summary) = i.summary.as_deref().filter(|s| !s.is_empty()) {
                            p class="mv-init-summary mv-alt-card" { (summary) }
                        }
                        span class="mv-init-driver mv-alt-card bv-meta" { "Driver: " (driver) }
                        dl class="mv-dossier mv-init-dossier mv-alt-dossier" {
                            @if !i.intent.is_empty() {
                                dt { "Intent" }
                                dd { (i.intent) }
                            }
                            dt { "Driver" }
                            dd { (driver) }
                            @if !waiting.is_empty() {
                                dt { "Waiting on" }
                                dd { (waiting) }
                            }
                            @if let Some(when) = &review_by {
                                dt { "Review by" }
                                dd { (when) }
                            }
                            @if let Some(exit) = exit {
                                dt { "Exit" }
                                dd { (exit) }
                            }
                        }
                    }
                }
            }
            (more(list.len().min(MAX_ROWS), list.len()))
        }
    };
    card(id, "initiatives", "Initiatives", section, section.data.as_ref().map(|_| list.len()), body)
}

fn fleet(cx: &Ctx, id: &str) -> Markup {
    let section = &cx.reads.fleet;
    let list: Vec<_> = section.data.iter().flatten().collect();
    let body = html! {
        @if list.is_empty() { (empty("No fleet report.")) } @else {
            ul class="mv-list" {
                @for f in list.iter().take(MAX_ROWS) {
                    li class="mv-row" data-scope=(f.scope) {
                        span class="mv-row-title" { (f.scope) }
                        span class="mv-row-meta bv-meta" {
                            "tick " (f.tick) " · " (f.ts) " · " (f.sessions) " sessions · " (f.drift) " drift"
                            @if f.dry_run == Some(true) { " · dry run" }
                        }
                    }
                }
            }
            (more(list.len().min(MAX_ROWS), list.len()))
        }
    };
    card(id, "fleet", "Fleet", section, section.data.as_ref().map(|_| list.len()), body)
}

fn sessions(id: &str) -> Markup {
    let url = crate::broker_status::default_broker_url();
    render_sessions_for_url(id, &url)
}

/// Renders the War-Room `sessions` card for an explicit broker URL, failing closed with `?`
/// (`data-state="unavailable"`) whenever the broker is unreachable or returns malformed data.
pub fn render_sessions_for_url(id: &str, url: &str) -> Markup {
    match crate::broker_status::fetch_status(url) {
        Ok((200, val)) => {
            let parsed: Result<crate::broker_status::BrokerStatusView, _> = serde_json::from_value(val);
            match parsed {
                Ok(st) => {
                    let mode_badge = if st.paused {
                        "PAUSED"
                    } else if st.draining {
                        "DRAINING"
                    } else {
                        "ACTIVE"
                    };
                    html! {
                        section class="mv-card" data-kind="sessions" data-block=(id) {
                            header class="mv-card-head" {
                                h2 class="mv-card-title" { "War-Room Sessions" }
                                span class="mv-count" {
                                    (st.active_leases_count) "/" (st.total_slots) " slots · " (mode_badge)
                                }
                            }
                            div class="mv-row-meta bv-meta" {
                                "payg_api $" (format!("{:.2}", st.payg_api_usd))
                                " · sub $" (format!("{:.2}", st.subscription_usd))
                                " · tokens " (st.total_tokens_in) "in/" (st.total_tokens_out) "out"
                                " · reaped " (st.total_reaped)
                                " · controls: pause-swarm | drain-wave | kill-orphans"
                            }
                            ul class="mv-list" {
                                @for p in &st.pools {
                                    li class="mv-row" data-pool=(p.pool) {
                                        span class="mv-row-title" { (p.pool) " (" (p.vendor) " " (p.tier) ")" }
                                        span class="mv-row-meta bv-meta" {
                                            (p.active_leases) "/" (p.aimd_cap) " (base " (p.base_cap) ")"
                                            @if p.cooldown_remaining_ms > 0 {
                                                " · 429 cooldown " (p.cooldown_remaining_ms / 1000) "s"
                                            }
                                        }
                                    }
                                }
                            }
                            @if st.active_leases.is_empty() {
                                (empty("No active broker leases."))
                            } @else {
                                ul class="mv-list" {
                                    @for l in st.active_leases.iter().take(MAX_ROWS) {
                                        li class="mv-row" data-lease=(l.lease_id) {
                                            span class="mv-row-title" { (l.holder) }
                                            span class="mv-row-meta bv-meta" {
                                                (l.pool) " · " (l.lease_id) " · epoch " (l.lease_epoch)
                                            }
                                        }
                                    }
                                }
                            }
                            footer class="mv-source" { "broker: " (url) }
                        }
                    }
                }
                Err(e) => sessions_unavailable(id, url, &format!("invalid broker status: {e}")),
            }
        }
        Ok((code, val)) => sessions_unavailable(id, url, &format!("HTTP {code}: {val}")),
        Err(e) => sessions_unavailable(id, url, &e),
    }
}

fn sessions_unavailable(id: &str, url: &str, err: &str) -> Markup {
    html! {
        section class="mv-card" data-kind="sessions" data-block=(id) data-state="unavailable" {
            header class="mv-card-head" {
                h2 class="mv-card-title" { "War-Room Sessions" }
                span class="mv-count" { "?" }
            }
            p class="mv-empty" { "Broker unreachable (fail-closed): " (err) }
            footer class="mv-source" { "broker: " (url) }
        }
    }
}
