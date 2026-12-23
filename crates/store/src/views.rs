//! Derived views: needs, loop health, the snapshot, and context packets.
//!
//! Pure functions over what the readers returned, so every surface (CLI, MCP,
//! hooks) computes the same counts from the same inputs.

use crate::{LedgerFile, PapercutRecord, RuleEntry, Store, TickTail};
use maestro_core::ask::{Ask, AskRef, AskState};
use maestro_core::context::{
    AskBrief, CapacityBrief, ContextPacket, ContextScope, DecisionBrief, GrantBrief, InitiativeBrief, LoopBrief,
    PapercutBrief, PullRequestBrief, RuleBrief,
};
use maestro_core::fleet::FleetSummary;
use maestro_core::grant::{Grant, GrantAct};
use maestro_core::initiative::Initiative;
use maestro_core::loops::{Desired, Drift, DriftClass, LoopSpec, Notice, NoticeKind, TICK_CLOSE_SECS};
use maestro_core::need::{Need, NeedKind, NeedSource};
use maestro_core::tick::Tick;
use maestro_core::work::{WorkItem, WorkState};
use maestro_core::{Section, SourceError};
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

pub fn now() -> jiff::Timestamp {
    jiff::Timestamp::now()
}

/// UTC epoch microseconds for `at`, matching [`maestro_core::ask::Ask::is_expired_at`].
pub fn timestamp_us(at: jiff::Timestamp) -> i64 {
    at.as_second().saturating_mul(1_000_000).saturating_add(i64::from(at.subsec_nanosecond() / 1_000))
}

/// Holds on the owner from on-disk data: open non-expired blocking asks, and queued work only
/// the owner may start (`onlyYouStart`). Work paused on a permission prompt is a
/// hold too, but that prompt is live surface state and joins with surface adapters.
pub fn needs(asks: &[LedgerFile], work: &[WorkItem]) -> Vec<Need> {
    needs_at(asks, work, now())
}

/// [`needs`] evaluated at an explicit timestamp `at` for deterministic expiry checks.
pub fn needs_at(asks: &[LedgerFile], work: &[WorkItem], at: jiff::Timestamp) -> Vec<Need> {
    let now_us = timestamp_us(at);
    let mut out = Vec::new();
    for lf in asks {
        for ask in &lf.ledger.asks {
            if ask.state() != AskState::Open || !ask.blocking {
                continue;
            }
            if ask.is_expired_at(now_us) {
                continue;
            }
            let r = AskRef { ledger: lf.file.clone(), id: ask.handle().to_string() };
            out.push(Need {
                kind: NeedKind::Ask,
                source: NeedSource::Asks,
                key: format!("ask:{r}"),
                title: ask.title().to_string(),
                since: ask.asked_at.clone().or_else(|| lf.ledger.opened.clone()),
                ask: Some(r),
                project: ask.project.clone(),
                unblocks: ask.gates.clone(),
            });
        }
    }
    for item in work.iter().filter(|w| w.owner_step()) {
        out.push(Need {
            kind: NeedKind::OwnerStep,
            source: NeedSource::Work,
            key: format!("work:{}", item.front.id),
            title: item.title.clone(),
            since: item.flag.as_ref().and_then(|f| f.since.clone()).or_else(|| item.last_event_at.clone()),
            ask: None,
            project: None,
            unblocks: vec![],
        });
    }
    out
}

#[derive(Debug, Clone, Serialize)]
pub struct LoopRow {
    pub id: String,
    pub title: String,
    pub substrate: String,
    pub cadence: String,
    pub desired: Desired,
    pub owner: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_tick: Option<Tick>,
    /// Ticks started inside the ledger's tail ([`crate::STREAM_TAIL`]), not the whole history.
    pub ticks_recorded: usize,
    /// Plugin drift classes, with the plugin's meaning. Only those the ticks ledger proves.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub drift: Vec<Drift>,
    /// Maestro's own signals from the registry and ledger; not drift classes.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub notices: Vec<Notice>,
}

fn substrate_label(spec: &LoopSpec) -> String {
    serde_json::to_value(&spec.substrate.kind)
        .ok()
        .and_then(|v| v.as_str().map(str::to_string))
        .unwrap_or_else(|| "unknown".into())
}

fn instant(ts: &str) -> Option<jiff::Timestamp> {
    ts.parse::<jiff::Timestamp>().ok()
}

fn secs(ts: &str) -> Option<i64> {
    ts.parse::<jiff::Timestamp>().ok().map(|t| t.as_second())
}

fn median(values: &mut [i64]) -> i64 {
    if values.is_empty() {
        return 0;
    }
    values.sort_unstable();
    let mid = values.len() / 2;
    if values.len() % 2 == 1 { values[mid] } else { (values[mid - 1] + values[mid]) / 2 }
}

/// The plugin's unclosed limit: max(`TICK_CLOSE_SECS`, 2 x the row's median closed tick length).
pub fn unclosed_limit(ticks: &[&Tick]) -> i64 {
    let mut lengths: Vec<i64> =
        ticks.iter().filter_map(|t| Some(secs(t.ended_at.as_deref()?)? - secs(&t.started_at)?)).collect();
    TICK_CLOSE_SECS.max(2 * median(&mut lengths))
}

/// Join the registry with the ticks ledger. `ticks` is `None` when the ledger is unread:
/// then nothing about ticks is claimed. A tail that is not the whole ledger claims no absence.
pub fn loop_rows(specs: &[LoopSpec], ticks: Option<&TickTail>, now: jiff::Timestamp) -> Vec<LoopRow> {
    let mut by_loop: BTreeMap<&str, Vec<&Tick>> = BTreeMap::new();
    for t in ticks.map(|t| t.ticks.as_slice()).unwrap_or_default() {
        by_loop.entry(t.loop_id.as_str()).or_default().push(t);
    }
    let today = now.to_zoned(jiff::tz::TimeZone::UTC).date().to_string();
    specs
        .iter()
        .map(|spec| {
            let mine = by_loop.get(spec.id.as_str()).cloned().unwrap_or_default();
            // By instant, not text: offsets and precisions differ across writers. Unparseable sorts lowest.
            let last = mine.iter().max_by_key(|t| (instant(&t.started_at), t.started_at.clone())).map(|t| (*t).clone());
            let active = spec.desired() == Desired::Active;
            let mut drift = Vec::new();
            let mut notices = Vec::new();

            if let Some(t) = &last
                && !t.is_closed()
            {
                let limit = unclosed_limit(&mine);
                if secs(&t.started_at).is_some_and(|s| now.as_second() - s > limit) {
                    drift.push(Drift {
                        class: DriftClass::TickUnclosed,
                        loop_id: spec.id.clone(),
                        detail: format!("the tick started at {} has not ended after {} min", t.started_at, limit / 60),
                    });
                }
            }
            // A date sorts as text; a non-date review_by is left alone rather than guessed at.
            let review_is_date = spec.review_by.len() == 10 && spec.review_by.parse::<jiff::civil::Date>().is_ok();
            if active && review_is_date && spec.review_by < today {
                notices.push(Notice {
                    kind: NoticeKind::ReviewOverdue,
                    loop_id: spec.id.clone(),
                    detail: format!("review_by {} has passed", spec.review_by),
                });
            }
            let names_receipts = spec
                .contract
                .as_ref()
                .and_then(|c| c.produces.as_deref())
                .is_some_and(|p| p.contains("loop.tick.started") || p.contains("loop.tick.ended"));
            if active && ticks.is_some_and(TickTail::whole) && names_receipts && mine.is_empty() {
                notices.push(Notice {
                    kind: NoticeKind::NoTickReceipts,
                    loop_id: spec.id.clone(),
                    detail: "the contract names tick receipts and the ledger holds none for this loop".into(),
                });
            }
            LoopRow {
                id: spec.id.clone(),
                title: spec.title.clone(),
                substrate: substrate_label(spec),
                cadence: spec.cadence.clone(),
                desired: spec.desired(),
                owner: spec.owner.clone(),
                last_tick: last,
                ticks_recorded: mine.len(),
                drift,
                notices,
            }
        })
        .collect()
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct AskCounts {
    pub ledgers: usize,
    pub open: usize,
    pub open_blocking: usize,
    pub answered: usize,
    pub archived: usize,
    /// Open on the read revision but answered in the working tree or on `maestro/answers`:
    /// waiting to land, as the plugin's batch counts them. `None` when it is not known: a read
    /// came back in part or not at all (unread is not none), or the store reads the working
    /// tree itself (nothing lands onto it, so no count is made).
    pub unlanded: Option<usize>,
}

/// Maestro's ledger branch; the legacy answers branch remains a reader source.
pub const ANSWERS_BRANCH: &str = "maestro/ledger";

/// Answered asks by ledger and the plugin's key: `u:<uid>`, else `i:<id>` for an ask without a
/// uid (`answers-landing.ts`), so a uid and a uid-less id that share their text never match.
type Answered = BTreeSet<(String, String)>;

fn key(ask: &Ask) -> String {
    match &ask.uid {
        Some(uid) => format!("u:{uid}"),
        None => format!("i:{}", ask.id),
    }
}

/// An ask open at the read revision whose answer waits to land: its ledger and the plugin's key.
/// Match it with [`Waiting::is`], never by handle: a uid and a uid-less id may share their text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Waiting {
    pub ledger: String,
    key: String,
}

impl Waiting {
    /// Whether this is `ask` in `ledger`.
    pub fn is(&self, ledger: &str, ask: &Ask) -> bool {
        self.ledger == ledger && self.key == key(ask)
    }
}

/// Whether a read error at `at` may hide `ledger`'s asks or answers: every error but one that
/// names a different ledger file (`<source>:<asks>/<file>` or `…/<file>#<entry>`).
pub fn may_hide(at: &str, ledger: &str) -> bool {
    let path = at.split('#').next().unwrap_or(at);
    match path.rsplit_once('/') {
        Some((_, name)) if name.ends_with(".yaml") || name.ends_with(".yml") => name == ledger,
        _ => true,
    }
}

/// The plugin's `ambiguity()`: a uid twice, or an id twice among asks without a uid. Paseo
/// refuses an answer to such a handle.
pub fn ambiguous(lf: &LedgerFile, ask: &Ask) -> bool {
    let same = |a: &&Ask| match &ask.uid {
        Some(uid) => a.uid.as_ref() == Some(uid),
        None => a.uid.is_none() && a.id == ask.id,
    };
    lf.ledger.asks.iter().filter(same).count() > 1
}

/// Whether `ask` in `lf`, read at the tree in `asks`, has an answer waiting to land: the one
/// place this is decided, for every screen and tool. `None` when it is not known: a read that
/// may hide this ledger's entries or answers failed (an entry that did not read may share its
/// handle), or its handle names two asks.
pub fn waits(
    asks: &Section<Vec<LedgerFile>>,
    unlanded: &Section<Vec<Waiting>>,
    lf: &LedgerFile,
    ask: &Ask,
) -> Option<bool> {
    if asks.errors.iter().any(|e| e.at != asks.source && may_hide(&e.at, &lf.file)) {
        return None;
    }
    let refs = unlanded.data.as_ref()?;
    if unlanded.errors.iter().any(|e| may_hide(&e.at, &lf.file)) || ambiguous(lf, ask) {
        return None;
    }
    Some(refs.iter().any(|r| r.is(&lf.file, ask)))
}

/// The asks in `asks` whose state passes `closed`, by ledger and key.
fn closed_in(asks: &[LedgerFile], closed: impl Fn(AskState) -> bool) -> Answered {
    asks.iter()
        .flat_map(|lf| lf.ledger.asks.iter().map(move |a| (lf, a)))
        .filter(|(_, a)| closed(a.state()))
        .map(|(lf, a)| (lf.file.clone(), key(a)))
        .collect()
}

/// The current and legacy ledger refs in this clone and as last fetched from origin.
/// Origin itself is not asked here, so a push since the last fetch is not seen.
/// Each is `(ref, label)`; a read error there is labelled `<label>:`.
pub const ANSWERS_REFS: [(&str, &str); 4] = [
    ("refs/heads/maestro/ledger", ANSWERS_BRANCH),
    ("refs/remotes/origin/maestro/ledger", "origin/maestro/ledger"),
    ("refs/heads/maestro/answers", "maestro/answers"),
    ("refs/remotes/origin/maestro/answers", "origin/maestro/answers"),
];

/// How screens and the CLI name what [`ANSWERS_REFS`] read.
pub const ANSWERS_READ: &str = "maestro/ledger and maestro/answers (this clone or origin as last fetched)";

/// Answers on [`ANSWERS_BRANCH`]: the union over [`ANSWERS_REFS`]. A ref that is not there holds
/// none; one that exists but does not read at all makes the whole `None` with its errors: its
/// answers are unknown. Errors are labelled with the branch, so they never read as the tree read's.
fn answered_on_branch(store: &Store) -> (Option<Answered>, Vec<SourceError>) {
    let mut union = Some(Answered::new());
    let mut errors = Vec::new();
    for (name, label, branch) in store.answer_branches() {
        let (read, errs) = answered_at_ref(branch, name, label);
        errors.extend(errs);
        match (&mut union, read) {
            (Some(union), Some(at_ref)) => union.extend(at_ref),
            _ => union = None,
        }
    }
    (union, errors)
}

/// Answers at one of [`ANSWERS_REFS`].
fn answered_at_ref(branch: &Store, name: &str, label: &str) -> (Option<Answered>, Vec<SourceError>) {
    if branch.tree.unresolved.is_some() {
        // Only a ref that is not there holds no answers; one that does not resolve is unread.
        return match branch.tree.has_ref(name) {
            Ok(false) => (Some(Answered::new()), Vec::new()),
            Ok(true) => {
                let reason = branch.tree.unresolved.clone().unwrap_or_default();
                (None, vec![SourceError { at: format!("{label}:{name}"), reason }])
            }
            Err(reason) => (None, vec![SourceError { at: format!("{label}:{name}"), reason }]),
        };
    }
    let read = branch.asks();
    let mut errors: Vec<SourceError> = read
        .errors
        .iter()
        .map(|e| SourceError {
            at: if e.at.starts_with("git:") { e.at.clone() } else { format!("{label}:{}", e.at) },
            reason: e.reason.clone(),
        })
        .collect();
    match read.data {
        // The plugin's `unlandedAnswers`: any entry answered or otherwise closed on the branch.
        Some(asks) => (Some(closed_in(&asks, |s| s != AskState::Open)), errors),
        None => {
            if errors.is_empty() {
                errors.push(SourceError { at: read.source, reason: "unread".into() });
            }
            (None, errors)
        }
    }
}

/// Asks open at the store's git revision but answered in the workspace working tree or on
/// [`ANSWERS_BRANCH`]. Empty when the store already reads the working tree. The section's
/// errors are those two reads' failures: an unreadable ledger there may hide answers waiting to
/// land, so the rows are then the ones seen, and `data` is `None` when either read failed whole.
pub fn unlanded(store: &Store, _at_rev: &[LedgerFile]) -> Section<Vec<Waiting>> {
    if !store.cache_asks {
        return unlanded(&store.read_scope(), _at_rev);
    }
    if store.reads_worktree() {
        return Section::ok("worktree", Vec::new());
    }
    // Compare the branch with the underlying tree, before its overlay is applied.
    let base = store.asks_at_tree();
    let Some(at_rev) = base.data.as_deref() else {
        return Section { source: base.source, data: None, errors: base.errors };
    };
    // `None` once a read failed whole: what waits to land is then unknown, never none.
    let (mut answered, mut errors) = answered_on_branch(store);
    // The plugin's `unlandedAnswers`: an answer waits when the first ask at the read tree with its
    // key is open. One answer is one wait, however many asks share its key.
    let waiting = |answered: &Answered| -> Vec<Waiting> {
        let mut first = std::collections::BTreeMap::new();
        for lf in at_rev {
            for a in &lf.ledger.asks {
                first.entry((lf.file.clone(), key(a))).or_insert_with(|| a.state());
            }
        }
        answered
            .iter()
            // Open there, or not held there at all: such an answer still waits (the plugin).
            .filter(|k| first.get(*k).is_none_or(|s| *s == AskState::Open))
            .map(|(ledger, key)| Waiting { ledger: ledger.clone(), key: key.clone() })
            .collect()
    };
    // No local asks directory holds no local answers: nothing waits there, and nothing is unread.
    // Anything else in its place (a file, a dangling link) is unread, and the read reports it.
    let local = Store::new(store.paths.clone(), crate::TreeSource::WorkingTree);
    let (source, local) = match local.rel(crate::ASKS) {
        Err(reason) => {
            let at = local.tree.label(crate::ASKS);
            errors.push(SourceError { at: at.clone(), reason });
            (at, None)
        }
        Ok(rel) => {
            let local_dir = store.paths.workspace.join(&rel);
            if std::fs::symlink_metadata(&local_dir).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound) {
                (format!("worktree:{rel}"), Some(Answered::new()))
            } else {
                let read = local.asks_at_tree();
                errors.extend(read.errors.iter().map(|e| SourceError {
                    at: if e.at.starts_with("worktree:") { e.at.clone() } else { format!("worktree:{}", e.at) },
                    reason: e.reason.clone(),
                }));
                // Answered, not archived: an ask archived in the working tree is not an answer.
                (read.source, read.data.map(|d| closed_in(&d, |s| s == AskState::Answered)))
            }
        }
    };
    match (&mut answered, local) {
        (Some(all), Some(here)) => all.extend(here),
        _ => answered = None,
    }
    match answered {
        Some(all) => Section::partial(source, waiting(&all), errors),
        None => Section { source, data: None, errors },
    }
}

pub fn ask_counts(asks: &[LedgerFile]) -> AskCounts {
    ask_counts_at(asks, now())
}

/// [`ask_counts`] evaluated at an explicit timestamp `at`: open asks past a valid `expires_at`
/// are excluded from `open` / `open_blocking` and counted under `archived`.
pub fn ask_counts_at(asks: &[LedgerFile], at: jiff::Timestamp) -> AskCounts {
    let now_us = timestamp_us(at);
    let mut c = AskCounts { ledgers: asks.len(), ..Default::default() };
    for ask in asks.iter().flat_map(|l| &l.ledger.asks) {
        match ask.state() {
            AskState::Open if ask.is_expired_at(now_us) => c.archived += 1,
            AskState::Open => {
                c.open += 1;
                c.open_blocking += usize::from(ask.blocking);
            }
            AskState::Answered => c.answered += 1,
            AskState::Archived => c.archived += 1,
        }
    }
    c
}

/// Counts by stored state. A count labelled `Needs you` would claim holds that only
/// the needs list can make.
pub fn work_counts(work: &[WorkItem]) -> BTreeMap<&'static str, usize> {
    let mut out = BTreeMap::new();
    for item in work {
        *out.entry(item.front.state.as_str()).or_insert(0) += 1;
    }
    out
}

/// Every source read once. Snapshot and context both derive from one of these.
pub struct Reads {
    pub asks: Section<Vec<LedgerFile>>,
    pub work: Section<Vec<WorkItem>>,
    pub ticks: Section<TickTail>,
    pub loops: Section<Vec<LoopSpec>>,
    pub initiatives: Section<Vec<Initiative>>,
    pub fleet: Section<Vec<FleetSummary>>,
}

impl Reads {
    pub fn of(store: &Store) -> Self {
        Self {
            asks: store.asks(),
            work: store.work(),
            ticks: store.ticks(),
            loops: store.loops(),
            initiatives: store.initiatives(),
            fleet: store.fleet(),
        }
    }

    /// Needs are unknown when the asks are unread, and a lower bound when anything they read is partial.
    pub fn needs(&self) -> Section<Vec<Need>> {
        self.needs_at(now())
    }

    /// [`Self::needs`] evaluated at `at`.
    pub fn needs_at(&self, at: jiff::Timestamp) -> Section<Vec<Need>> {
        let mut errors = self.asks.errors.clone();
        errors.extend(self.work.errors.clone());
        let source = format!("{} + {}", self.asks.source, self.work.source);
        match &self.asks.data {
            None => Section { source, data: None, errors },
            Some(asks) => {
                if self.work.data.is_none() && errors.is_empty() {
                    errors.push(maestro_core::SourceError { at: self.work.source.clone(), reason: "unread".into() });
                }
                Section::partial(source, needs_at(asks, self.work.data.as_deref().unwrap_or_default(), at), errors)
            }
        }
    }

    pub fn loop_rows(&self, now: jiff::Timestamp) -> Section<Vec<LoopRow>> {
        let mut errors = self.loops.errors.clone();
        errors.extend(self.ticks.errors.clone());
        let rows = self.loops.data.as_deref().map(|specs| loop_rows(specs, self.ticks.data.as_ref(), now));
        Section { source: format!("{} + {}", self.loops.source, self.ticks.source), data: rows, errors }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct Snapshot {
    pub generated_at: String,
    pub workspace: String,
    pub tree: String,
    pub needs: Section<Vec<Need>>,
    pub asks: Section<AskCounts>,
    pub work: Section<BTreeMap<&'static str, usize>>,
    pub loops: Section<Vec<LoopRow>>,
    pub initiatives: Section<Vec<Initiative>>,
    pub fleet: Section<Vec<FleetSummary>>,
}

/// Ask counts, with the working tree's read errors joined in: with any read error the unlanded count is not known.
fn asks_with_unlanded(
    store: &Store,
    asks: &Section<Vec<LedgerFile>>,
    waiting: &Section<Vec<Waiting>>,
    at: jiff::Timestamp,
) -> Section<AskCounts> {
    let whole_tree = asks.errors.is_empty();
    let mut section = asks.as_ref().map(|a| {
        // The plugin's batch count, known only when every read was whole: an entry that did not
        // read may hold an answer, or shadow one by its key. Never a bound that may be false.
        let whole = whole_tree && waiting.errors.is_empty();
        let count = waiting.data.as_ref().map(Vec::len).filter(|_| whole && !store.reads_worktree());
        (AskCounts { unlanded: count, ..ask_counts_at(a, at) }, waiting.errors.clone())
    });
    let local_errors = section.data.as_mut().map(|(_, e)| std::mem::take(e)).unwrap_or_default();
    section.errors.extend(local_errors);
    section.map(|(counts, _)| counts)
}

pub fn snapshot(store: &Store) -> Snapshot {
    snapshot_of(store, &Reads::of(store), now())
}

pub fn snapshot_of(store: &Store, reads: &Reads, at: jiff::Timestamp) -> Snapshot {
    let waiting = unlanded(store, reads.asks.data.as_deref().unwrap_or_default());
    snapshot_with_waiting(store, reads, at, &waiting)
}

/// Build a snapshot using the same unlanded-answer read as its containing render. This keeps
/// the header, counts and decision rows coherent without caching live data across requests.
pub fn snapshot_with_waiting(
    store: &Store,
    reads: &Reads,
    at: jiff::Timestamp,
    waiting: &Section<Vec<Waiting>>,
) -> Snapshot {
    Snapshot {
        generated_at: at.to_string(),
        workspace: store.paths.workspace.display().to_string(),
        tree: store.tree.label("").trim_end_matches(':').to_string(),
        needs: reads.needs_at(at),
        asks: asks_with_unlanded(store, &reads.asks, waiting, at),
        work: reads.work.as_ref().map(|w| work_counts(w)),
        loops: reads.loop_rows(at),
        initiatives: reads.initiatives.as_ref().map(|v| v.iter().filter(|i| i.status.is_live()).cloned().collect()),
        fleet: reads.fleet.clone(),
    }
}

/// Infer a project name from a cwd:
/// 1. Below `workspace`: the outermost git repository holding `cwd` (`core/maestro` → `maestro`).
///    The workspace's own directories and its own worktrees name no project.
/// 2. Outside `workspace` on disk: resolve `.git` (including worktree `gitdir:` + `commondir`)
///    to find the main repo; worktrees of the workspace itself name no project, while worktrees
///    of a nested or standalone repo name that repo (or fallback to `remote "origin"` URL basename).
/// 3. Outside `workspace` not on local disk: recognize T3 worktree paths
///    (`.../.t3/worktrees/<repo>/<id>` or `.../dot-t3/worktrees/<repo>/<id>`), including nested
///    repos below a workspace worktree (`.../worktrees/broomva/<id>/core/maestro` → `maestro`).
pub fn project_of(cwd: &Path, workspace: &Path) -> Option<String> {
    let cwd = lexical(cwd);
    let workspace = lexical(workspace);
    if cwd.strip_prefix(&workspace).is_ok() {
        let workspace_git = workspace.join(".git");
        return cwd
            .ancestors()
            .take_while(|d| *d != workspace)
            .filter(|d| match std::fs::read_to_string(d.join(".git")) {
                // A `.git` file is a worktree: it is the workspace's own when its gitdir lies in the workspace's `.git`.
                Ok(link) => !link
                    .strip_prefix("gitdir:")
                    .map(|g| lexical(&d.join(g.trim())))
                    .is_some_and(|g| g.starts_with(&workspace_git)),
                Err(_) => d.join(".git").is_dir(),
            })
            .last()
            .and_then(|repo| repo.file_name())
            .map(|n| n.to_string_lossy().into_owned());
    }

    match project_from_git_on_disk(&cwd, &workspace) {
        GitProbe::Project(name) => Some(name),
        GitProbe::WorkspaceItself => None,
        GitProbe::NotFound => project_from_t3_worktree_path(&cwd, &workspace),
    }
}

/// Resolve the current git branch for `cwd` via pure local `.git/HEAD` inspection (no subprocess).
pub fn branch_of(cwd: &Path) -> Option<String> {
    branch_of_bounded(cwd, None)
}

/// Resolve the current git branch for `cwd`, stopping at `workspace` when `cwd` sits inside it
/// so an uninitialized fixture folder never inherits an unrelated outer repository's branch.
pub fn branch_of_in_workspace(cwd: &Path, workspace: &Path) -> Option<String> {
    let cwd_lex = lexical(cwd);
    let ws_lex = lexical(workspace);
    let bound = cwd_lex.strip_prefix(&ws_lex).ok().map(|_| ws_lex);
    branch_of_bounded(&cwd_lex, bound.as_deref())
}

fn branch_of_bounded(cwd: &Path, stop_at: Option<&Path>) -> Option<String> {
    let cwd = lexical(cwd);
    for dir in cwd.ancestors() {
        let dot_git = dir.join(".git");
        let head_path = if let Ok(link) = std::fs::read_to_string(&dot_git) {
            let gitdir = link.strip_prefix("gitdir:").map(|g| lexical(&dir.join(g.trim())))?;
            Some(gitdir.join("HEAD"))
        } else if dot_git.is_dir() {
            Some(dot_git.join("HEAD"))
        } else {
            None
        };
        if let Some(head_path) = head_path {
            let head = std::fs::read_to_string(head_path).ok()?;
            let trimmed = head.trim();
            return trimmed.strip_prefix("ref: refs/heads/").map(str::to_string);
        }
        if stop_at.is_some_and(|s| dir == s) {
            break;
        }
    }
    None
}

enum GitProbe {
    Project(String),
    WorkspaceItself,
    NotFound,
}

fn same_dir_or_lexical(a: &Path, b: &Path) -> bool {
    if lexical(a) == lexical(b) {
        return true;
    }
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(ca), Ok(cb)) => ca == cb,
        _ => false,
    }
}

fn project_from_git_on_disk(cwd: &Path, workspace: &Path) -> GitProbe {
    for dir in cwd.ancestors() {
        let dot_git = dir.join(".git");
        if let Ok(link) = std::fs::read_to_string(&dot_git) {
            let Some(gitdir) = link.strip_prefix("gitdir:").map(|g| lexical(&dir.join(g.trim()))) else {
                continue;
            };
            let common_git = resolve_common_git(&gitdir);
            let main_repo = if common_git.file_name().and_then(|n| n.to_str()) == Some(".git") {
                common_git.parent()
            } else {
                None
            };
            if let Some(mr) = main_repo {
                if same_dir_or_lexical(mr, workspace) {
                    return GitProbe::WorkspaceItself;
                }
                if let Some(name) = mr.file_name().and_then(|n| n.to_str()).filter(|s| !s.is_empty()) {
                    return GitProbe::Project(name.to_string());
                }
            }
            if let Some(remote_repo) = repo_from_git_config(&common_git.join("config")) {
                if workspace.file_name().and_then(|n| n.to_str()) == Some(remote_repo.as_str()) {
                    return GitProbe::WorkspaceItself;
                }
                return GitProbe::Project(remote_repo);
            }
            return GitProbe::NotFound;
        }
        if dot_git.is_dir() {
            if same_dir_or_lexical(dir, workspace) {
                return GitProbe::WorkspaceItself;
            }
            if let Some(name) = dir.file_name().and_then(|n| n.to_str()).filter(|s| !s.is_empty()) {
                return GitProbe::Project(name.to_string());
            }
            if let Some(remote_repo) = repo_from_git_config(&dot_git.join("config")) {
                return GitProbe::Project(remote_repo);
            }
            return GitProbe::NotFound;
        }
    }
    GitProbe::NotFound
}

fn resolve_common_git(gitdir: &Path) -> std::path::PathBuf {
    if let Ok(commondir) = std::fs::read_to_string(gitdir.join("commondir")) {
        let trimmed = commondir.trim();
        if !trimmed.is_empty() {
            return lexical(&gitdir.join(trimmed));
        }
    }
    if let Some(parent) = gitdir.parent()
        && parent.file_name().and_then(|n| n.to_str()) == Some("worktrees")
        && let Some(grandparent) = parent.parent()
    {
        return lexical(grandparent);
    }
    lexical(gitdir)
}

fn repo_from_git_config(config_path: &Path) -> Option<String> {
    let text = std::fs::read_to_string(config_path).ok()?;
    let mut in_origin = false;
    for raw in text.lines() {
        let line = raw.trim();
        if line.starts_with('[') && line.ends_with(']') {
            in_origin = line.eq_ignore_ascii_case("[remote \"origin\"]");
            continue;
        }
        if in_origin && let Some(rest) = line.strip_prefix("url") {
            let rest = rest.trim_start();
            if let Some(url) = rest.strip_prefix('=').map(str::trim) {
                return repo_basename_of_url(url);
            }
        }
    }
    None
}

fn repo_basename_of_url(url: &str) -> Option<String> {
    let trimmed = url.trim().trim_end_matches('/');
    let tail = trimmed.rsplit(['/', ':']).next()?;
    let clean = tail.strip_suffix(".git").unwrap_or(tail).trim();
    (!clean.is_empty()).then(|| clean.to_string())
}

const NESTED_REPO_GROUPS: &[&str] = &["core", "apps", "packages", "external", "work"];

fn project_from_t3_worktree_path(cwd: &Path, workspace: &Path) -> Option<String> {
    let comps: Vec<&str> = cwd
        .components()
        .filter_map(|c| match c {
            std::path::Component::Normal(os) => os.to_str(),
            _ => None,
        })
        .collect();
    for i in 0..comps.len() {
        if (comps[i] == ".t3" || comps[i] == "dot-t3")
            && comps.get(i + 1) == Some(&"worktrees")
            && let Some(&repo) = comps.get(i + 2)
            && comps.get(i + 3).is_some()
        {
            if repo.is_empty() || repo == "." || repo == ".." {
                return None;
            }
            let ws_name = workspace.file_name().and_then(|n| n.to_str());
            if ws_name == Some(repo) {
                let sub = &comps[i + 4..];
                if let (Some(&group), Some(&name)) = (sub.first(), sub.get(1))
                    && NESTED_REPO_GROUPS.contains(&group)
                    && !name.is_empty()
                {
                    return Some(name.to_string());
                }
                // Check if a prefix under workspace is a known nested repo on disk (e.g. `bstack`, `skills`).
                let mut acc = workspace.to_path_buf();
                for &seg in sub {
                    acc.push(seg);
                    if acc.join(".git").exists() {
                        return Some(seg.to_string());
                    }
                }
                return None;
            }
            return Some(repo.to_string());
        }
    }
    None
}

/// A path with `.` and `..` resolved by the text alone, so `core/maestro/../life` is `core/life`.
pub(crate) fn lexical(p: &Path) -> std::path::PathBuf {
    let mut out = std::path::PathBuf::new();
    for c in p.components() {
        match c {
            std::path::Component::ParentDir => {
                out.pop();
            }
            std::path::Component::CurDir => {}
            other => out.push(other),
        }
    }
    out
}

/// Case-insensitive project/repo equality that also matches `org/repo` or `core/repo` by basename.
pub fn matches_project(candidate: &str, target: &str) -> bool {
    let c = candidate.trim().trim_end_matches('/');
    let t = target.trim().trim_end_matches('/');
    if c.is_empty() || t.is_empty() {
        return false;
    }
    if c.eq_ignore_ascii_case(t) {
        return true;
    }
    let c_base = c.rsplit('/').next().unwrap_or(c);
    let t_base = t.rsplit('/').next().unwrap_or(t);
    c_base.eq_ignore_ascii_case(t_base)
}

fn initiative_for<'a>(
    initiatives: &'a [Initiative],
    scope: &ContextScope,
    cwd_rel: Option<&str>,
) -> Option<&'a Initiative> {
    if let Some(id) = scope.initiative.as_deref() {
        return initiatives.iter().find(|i| i.id == id);
    }
    let live = || initiatives.iter().filter(|i| i.status.is_live());
    if let Some(rel) = cwd_rel {
        let by_repo = live().find(|i| {
            i.extra.get("links").and_then(|l| l.get("repos")).and_then(|r| r.as_array()).is_some_and(|repos| {
                repos.iter().filter_map(|r| r.as_str()).any(|r| rel == r || rel.starts_with(&format!("{r}/")))
            })
        });
        if by_repo.is_some() {
            return by_repo;
        }
    }
    if let Some(project) = scope.project.as_deref() {
        if let Some(exact) = live().find(|i| i.id.eq_ignore_ascii_case(project)) {
            return Some(exact);
        }
        let by_repo_name = live().find(|i| {
            i.extra
                .get("links")
                .and_then(|l| l.get("repos"))
                .and_then(|r| r.as_array())
                .is_some_and(|repos| repos.iter().filter_map(|r| r.as_str()).any(|r| matches_project(r, project)))
        });
        if by_repo_name.is_some() {
            return by_repo_name;
        }
    }
    None
}

const RECENT_DECISION_DAYS: i64 = 14;
const RECENT_PAPERCUT_DAYS: i64 = 30;
const MAX_DECISIONS: usize = 6;
const MAX_GRANTS: usize = 10;
const MAX_PAPERCUTS: usize = 5;
const MAX_RULES: usize = 5;

fn is_absent_error(reason: &str) -> bool {
    let lower = reason.to_ascii_lowercase();
    lower.contains("no such file or directory")
        || lower.contains("does not exist")
        || lower.contains("not a valid object name")
        || lower.contains("exists on disk, but not in")
        || lower.contains("not found")
}

fn is_absent_section<T>(sec: &Section<T>) -> bool {
    sec.data.is_none() && !sec.errors.is_empty() && sec.errors.iter().all(|e| is_absent_error(&e.reason))
}

fn parse_any_timestamp(s: &str) -> Option<jiff::Timestamp> {
    let trimmed = s.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(ts) = trimmed.parse::<jiff::Timestamp>() {
        return Some(ts);
    }
    if let Ok(date) = trimmed.parse::<jiff::civil::Date>() {
        return date.at(0, 0, 0, 0).to_zoned(jiff::tz::TimeZone::UTC).ok().map(|z| z.timestamp());
    }
    None
}

fn truncate_clean(s: &str, max_chars: usize) -> String {
    let single = s.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut chars = single.chars();
    let collected: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() { format!("{collected}…") } else { collected }
}

fn ask_answered_at(ask: &Ask) -> Option<String> {
    if let Some(ts) = ask.answered_at.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        return Some(ts.to_string());
    }
    for key in ["decided_at", "defaulted_at", "resolved_at", "updated_at"] {
        if let Some(ts) = ask.extra.get(key).and_then(|v| v.as_str()).map(str::trim).filter(|s| !s.is_empty()) {
            return Some(ts.to_string());
        }
    }
    None
}

fn ask_answer_summary(ask: &Ask) -> String {
    let base = ask
        .answer
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| {
            ask.answer_option.as_deref().map(str::trim).filter(|s| !s.is_empty()).map(|opt| {
                let label = ask
                    .options
                    .iter()
                    .find(|o| o.id == opt)
                    .map(|o| format!("{} ({})", o.label, opt))
                    .unwrap_or_else(|| opt.to_string());
                match ask.answer_note.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                    Some(note) => format!("{label}: {note}"),
                    None => label,
                }
            })
        })
        .or_else(|| {
            ["resolution", "outcome"]
                .iter()
                .find_map(|k| ask.extra.get(*k).and_then(|v| v.as_str()))
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        })
        .or_else(|| ask.status.as_deref().map(str::trim).filter(|s| !s.is_empty()).map(str::to_string))
        .unwrap_or_else(|| "answered".to_string());
    truncate_clean(&base, 140)
}

fn contains_token(haystack: &str, needle: &str) -> bool {
    let n = needle.trim().to_ascii_lowercase();
    if n.is_empty() {
        return false;
    }
    let h = haystack.to_ascii_lowercase();
    let bytes = h.as_bytes();
    let nbytes = n.as_bytes();
    if nbytes.len() > bytes.len() {
        return false;
    }
    let is_word = |b: u8| b.is_ascii_alphanumeric();
    let mut i = 0;
    while i + nbytes.len() <= bytes.len() {
        if &bytes[i..i + nbytes.len()] == nbytes {
            let left_ok = i == 0 || !is_word(bytes[i - 1]);
            let right_ok = i + nbytes.len() == bytes.len() || !is_word(bytes[i + nbytes.len()]);
            if left_ok && right_ok {
                return true;
            }
        }
        i += 1;
    }
    false
}

fn grant_is_empty(g: &Grant) -> bool {
    g.matcher.class.is_none() && g.matcher.action.is_none() && g.matcher.act.is_none() && g.matcher.extra.is_empty()
}

fn grant_act_label(act: &GrantAct) -> &str {
    match act {
        GrantAct::OpenPr => "open-pr",
        GrantAct::Commit => "commit",
        GrantAct::PushBranch => "push-branch",
        GrantAct::FileTicket => "file-ticket",
        GrantAct::Other(s) => s.as_str(),
    }
}

/// Returns `Some(is_specific)` when the grant applies to `scope`, `None` when scoped to a different project/repo.
fn grant_matches_scope(g: &Grant, scope: &ContextScope, cwd_rel: Option<&str>) -> Option<bool> {
    if grant_is_empty(g) {
        return None;
    }
    let mut targets: Vec<String> = Vec::new();
    for key in ["project", "repo", "repos", "scope", "paths"] {
        if let Some(val) = g.matcher.extra.get(key) {
            match val {
                serde_json::Value::String(s) if !s.trim().is_empty() => targets.push(s.trim().to_string()),
                serde_json::Value::Array(arr) => {
                    for item in arr {
                        if let Some(s) = item.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                            targets.push(s.to_string());
                        }
                    }
                }
                _ => {}
            }
        }
    }
    if targets.is_empty() {
        return Some(false);
    }
    if !scope.is_scoped() {
        return Some(true);
    }
    let matched = targets.iter().any(|t| {
        let trimmed = t.trim_end_matches("/**").trim_end_matches('*').trim_end_matches('/');
        scope.project.as_deref().is_some_and(|p| matches_project(trimmed, p) || contains_token(trimmed, p))
            || scope.initiative.as_deref().is_some_and(|i| matches_project(trimmed, i) || contains_token(trimmed, i))
            || cwd_rel.is_some_and(|rel| rel == trimmed || rel.starts_with(&format!("{trimmed}/")))
    });
    matched.then_some(true)
}

fn is_structured_grant(g: &Grant) -> bool {
    g.matcher.class.is_some() || g.matcher.act.is_some()
}

fn summarize_grant(g: &Grant) -> GrantBrief {
    let mut parts = Vec::new();
    if let Some(c) = g.matcher.class.as_deref() {
        parts.push(c.to_string());
    }
    if let Some(act) = g.matcher.act.as_ref() {
        parts.push(grant_act_label(act).to_string());
    }
    if let Some(a) = g.matcher.action.as_deref() {
        parts.push(a.to_string());
    }
    let mut quals = Vec::new();
    for key in ["repo", "project", "repo_visibility", "target_branch", "tracker"] {
        if let Some(s) = g.matcher.extra.get(key).and_then(|v| v.as_str()).filter(|s| !s.is_empty()) {
            quals.push(s.to_string());
        }
    }
    if parts.is_empty() {
        for (k, v) in &g.matcher.extra {
            parts.push(format!("{k}={v}"));
        }
    }
    let mut head = parts.join(": ");
    if !quals.is_empty() {
        head.push_str(&format!(" [{}]", quals.join(", ")));
    }
    let summary = truncate_clean(&head, 120);
    let note = g.note.as_deref().map(|n| truncate_clean(n, 100)).filter(|s| !s.is_empty());
    GrantBrief { granted: g.granted, summary, note }
}

fn build_capacity_brief(store: &Store, at: jiff::Timestamp, degraded: &mut Vec<String>) -> Option<CapacityBrief> {
    let mut cap_degraded = false;

    let (usage_rows, eco_val) = if store.paths.usage.is_some() {
        let usage = store.usage();
        let eco = economy(&usage, at);
        if eco.is_degraded() {
            cap_degraded = true;
        }
        (usage.data, eco.data)
    } else {
        (None, None)
    };

    let hcap_path = store.paths.fleet_meta.join("capacity.json");
    let hcap_present = !matches!(
        std::fs::symlink_metadata(&hcap_path),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound
    );
    let hcap_val = if hcap_present {
        let hcap = store.health_capacity();
        if hcap.is_degraded() {
            cap_degraded = true;
        }
        hcap.data
    } else {
        None
    };

    if cap_degraded {
        degraded.push("capacity".to_string());
    }

    if eco_val.is_none() && hcap_val.is_none() {
        return None;
    }

    let mut mode = None;
    let mut reason = None;
    let mut runway_hours = None;
    let mut active_5h_pct = None;
    let mut active_7d_pct = None;

    if let Some(eco) = &eco_val {
        if let Some(cad) = eco.get("cadence") {
            mode = cad.get("mode").and_then(|v| v.as_str()).map(str::to_string);
            reason = cad.get("reason").and_then(|v| v.as_str()).map(|s| truncate_clean(s, 100));
        }
        runway_hours = eco
            .get("runway_h")
            .or_else(|| eco.get("forecast").and_then(|f| f.get("runway_h")))
            .and_then(|v| v.as_f64());
    }
    if let Some(rows) = &usage_rows {
        for row in rows {
            if row.get("isActive").and_then(|v| v.as_bool()) == Some(true) {
                active_5h_pct = row.get("fiveHourUtil").and_then(|v| v.as_f64());
                active_7d_pct = row.get("sevenDayUtil").and_then(|v| v.as_f64());
                break;
            }
        }
    }

    let mut lanes = Vec::new();
    let mut host_holds = Vec::new();
    let mut stale = false;
    let mut any_red = false;
    let mut any_amber = false;

    if let Some(hc) = &hcap_val {
        if let (Some(generated), Some(ttl)) = (hc.generated_at.as_deref().and_then(parse_any_timestamp), hc.ttl_seconds)
        {
            let age_s = at.as_second() - generated.as_second();
            if age_s > ttl as i64 {
                stale = true;
            }
        }
        for lane in &hc.lanes {
            let provider = lane.get("provider").and_then(|v| v.as_str()).unwrap_or("?");
            let state = lane.get("state").and_then(|v| v.as_str()).unwrap_or("unknown");
            if state.eq_ignore_ascii_case("red") {
                any_red = true;
            } else if state.eq_ignore_ascii_case("amber") || state.eq_ignore_ascii_case("yellow") {
                any_amber = true;
            }
            let used = lane.get("used").and_then(|v| v.as_f64());
            let routing = hc.routing.iter().find(|r| {
                r.get("provider").and_then(|v| v.as_str()) == Some(provider) && r.get("account") == lane.get("account")
            });
            let slots = routing.and_then(|r| {
                let live = r.get("live").and_then(|v| v.as_u64())?;
                let max = r.get("max_concurrent").and_then(|v| v.as_u64())?;
                Some(format!("{live}/{max}"))
            });
            let mut desc = format!("{provider}:{state}");
            if let Some(u) = used {
                desc.push_str(&format!(" {u:.0}%"));
            }
            if let Some(s) = slots {
                desc.push_str(&format!(" ({s})"));
            }
            lanes.push(desc);
        }
        if let Some(holds) = hc.host_holds.as_object() {
            for (k, v) in holds {
                if v.as_bool() == Some(true) || v.as_str().is_some_and(|s| !s.is_empty()) {
                    host_holds.push(format!("{k}:{v}"));
                }
            }
        } else if let Some(arr) = hc.host_holds.as_array() {
            for item in arr {
                if let Some(s) = item.as_str() {
                    host_holds.push(s.to_string());
                }
            }
        }
    }

    let final_mode = mode.unwrap_or_else(|| {
        if any_red || !host_holds.is_empty() {
            "constrained".to_string()
        } else if any_amber || stale {
            "conserve".to_string()
        } else {
            "normal".to_string()
        }
    });

    Some(CapacityBrief {
        mode: final_mode,
        reason,
        runway_hours,
        active_5h_pct,
        active_7d_pct,
        lanes,
        host_holds,
        stale,
    })
}

fn papercut_matches_scope(pc: &PapercutRecord, scope: &ContextScope, cwd_rel: Option<&str>) -> bool {
    if !scope.is_scoped() {
        return true;
    }
    if let Some(p) = pc.project.as_deref() {
        return scope.project.as_deref().is_some_and(|sp| matches_project(p, sp))
            || scope.initiative.as_deref().is_some_and(|si| matches_project(p, si));
    }
    let hay = [
        pc.tool_ref.as_str(),
        pc.signature.as_str(),
        pc.trying.as_deref().unwrap_or(""),
        pc.happened.as_deref().unwrap_or(""),
        pc.ran.as_deref().unwrap_or(""),
        pc.workaround.as_deref().unwrap_or(""),
    ]
    .join(" ");
    scope.project.as_deref().is_some_and(|p| contains_token(&hay, p))
        || scope.initiative.as_deref().is_some_and(|i| contains_token(&hay, i))
        || cwd_rel.is_some_and(|rel| contains_token(&hay, rel))
}

fn rule_matches_scope(r: &RuleEntry, scope: &ContextScope, cwd_rel: Option<&str>) -> bool {
    if !scope.is_scoped() {
        return false;
    }
    if let Some(rs) = r.scope.as_deref()
        && (scope.project.as_deref().is_some_and(|p| matches_project(rs, p))
            || scope.initiative.as_deref().is_some_and(|i| matches_project(rs, i)))
    {
        return true;
    }
    if r.repos.iter().any(|repo| {
        scope.project.as_deref().is_some_and(|p| matches_project(repo, p))
            || cwd_rel.is_some_and(|rel| rel == repo || rel.starts_with(&format!("{repo}/")))
    }) {
        return true;
    }
    if r.paths.iter().any(|path| {
        let trimmed = path.trim_end_matches("/**").trim_end_matches('*').trim_end_matches('/');
        scope.project.as_deref().is_some_and(|p| contains_token(trimmed, p))
            || cwd_rel.is_some_and(|rel| rel == trimmed || rel.starts_with(&format!("{trimmed}/")))
    }) {
        return true;
    }
    let enf = r.enforcer.as_ref().map(|v| v.to_string()).unwrap_or_default();
    let tgt = r.target.as_ref().map(|v| v.to_string()).unwrap_or_default();
    let hay = format!("{} {} {} {} {}", r.id, r.rule, r.source.as_deref().unwrap_or(""), enf, tgt);
    scope.project.as_deref().is_some_and(|p| contains_token(&hay, p))
        || scope.initiative.as_deref().is_some_and(|i| contains_token(&hay, i))
}

fn rule_level_rank(level: &str) -> u8 {
    match level {
        "architecture" => 0,
        "hook" => 1,
        "lint" => 2,
        "sensor" => 3,
        "gap" => 4,
        _ => 5,
    }
}

fn work_item_prs(work: &[WorkItem], scope: &ContextScope, linked_ledgers: &[String]) -> Vec<PullRequestBrief> {
    let scoped = scope.is_scoped();
    let mut out = Vec::new();
    for w in work {
        if matches!(w.work_state, WorkState::Done | WorkState::Standing) {
            continue;
        }
        let Some(pr_raw) = w
            .front
            .extra
            .get("pr")
            .or_else(|| w.front.extra.get("pr_url"))
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        if scoped {
            let item_project = w
                .front
                .extra
                .get("project")
                .or_else(|| w.front.extra.get("repo"))
                .and_then(|v| v.as_str())
                .or(w.filed_under.as_deref());
            let matched = item_project.is_some_and(|p| {
                scope.project.as_deref().is_some_and(|sp| matches_project(p, sp))
                    || scope.initiative.as_deref().is_some_and(|si| matches_project(p, si))
            }) || w.filed_under.as_deref().is_some_and(|i| linked_ledgers.iter().any(|l| l.contains(i)));
            if !matched {
                continue;
            }
        }
        if let Some((repo, num, url)) = parse_pr_ref(pr_raw) {
            out.push(PullRequestBrief {
                repository: repo,
                number: num,
                url,
                title: Some(w.title.clone()),
                branch: w.front.extra.get("branch").and_then(|v| v.as_str()).map(str::to_string),
                state: "open".to_string(),
                checks: None,
                review: None,
                mergeable: None,
                owner_session: None,
            });
        }
    }
    out
}

fn parse_pr_ref(raw: &str) -> Option<(String, u64, Option<String>)> {
    if raw.starts_with("http://") || raw.starts_with("https://") {
        let parts: Vec<&str> = raw.trim_end_matches('/').split('/').collect();
        if let Some(pos) = parts.iter().position(|&s| s == "pull" || s == "pulls")
            && pos >= 2
            && let Some(num) = parts.get(pos + 1).and_then(|n| n.parse::<u64>().ok())
        {
            let repo = format!("{}/{}", parts[pos - 2], parts[pos - 1]);
            return Some((repo, num, Some(raw.to_string())));
        }
        return None;
    }
    let (repo, num_str) = raw.split_once('#')?;
    let num = num_str.parse::<u64>().ok()?;
    (!repo.trim().is_empty()).then(|| (repo.trim().to_string(), num, None))
}

/// Build the packet injected into a session scoped to `scope`.
pub fn context(store: &Store, mut scope: ContextScope) -> ContextPacket {
    let at = now();
    let reads = Reads::of(store);
    let snap = snapshot_of(store, &reads, at);
    let workspace = &store.paths.workspace;
    let cwd_rel = scope
        .cwd
        .as_deref()
        .and_then(|c| lexical(Path::new(c)).strip_prefix(lexical(workspace)).ok().map(Path::to_path_buf))
        .map(|p| p.to_string_lossy().into_owned());
    if scope.project.is_none() {
        scope.project = scope.cwd.as_deref().and_then(|c| project_of(Path::new(c), workspace));
    }
    if scope.branch.is_none() {
        scope.branch = scope.cwd.as_deref().and_then(|c| branch_of_in_workspace(Path::new(c), workspace));
    }
    let init =
        reads.initiatives.data.as_deref().and_then(|list| initiative_for(list, &scope, cwd_rel.as_deref())).cloned();
    if scope.initiative.is_none() {
        scope.initiative = init.as_ref().map(|i| i.id.clone());
    }
    let linked_ledgers: Vec<String> = init
        .as_ref()
        .and_then(|i| i.extra.get("links")?.get("asks")?.as_array().cloned())
        .unwrap_or_default()
        .into_iter()
        .filter_map(|v| v.as_str().map(str::to_string))
        .collect();

    let scoped = scope.is_scoped();
    let in_scope = |ledger: Option<&str>, project: Option<&String>| -> bool {
        if !scoped {
            return true;
        }
        if let Some(p) = project {
            return scope.project.as_deref().is_some_and(|sp| matches_project(p, sp))
                || scope.initiative.as_deref().is_some_and(|si| matches_project(p, si));
        }
        ledger.is_some_and(|l| linked_ledgers.iter().any(|x| x == l))
    };

    let all_needs = snap.needs.data.clone();
    let needs: Vec<Need> = all_needs
        .iter()
        .flatten()
        .filter(|n| in_scope(n.ask.as_ref().map(|a| a.ledger.as_str()), n.project.as_ref()))
        .cloned()
        .collect();

    let open_asks = if scoped {
        reads
            .asks
            .data
            .iter()
            .flatten()
            .flat_map(|lf| lf.ledger.asks.iter().map(move |a| (lf, a)))
            .filter(|(lf, a)| {
                a.is_open_at(timestamp_us(at)) && !a.blocking && in_scope(Some(&lf.file), a.project.as_ref())
            })
            .map(|(lf, a)| AskBrief { key: format!("ask:{}#{}", lf.file, a.handle()), title: a.title().to_string() })
            .collect()
    } else {
        Vec::new()
    };

    // Recent owner decisions (answered asks in scope within RECENT_DECISION_DAYS).
    let decision_cutoff = at.as_second() - RECENT_DECISION_DAYS * 86_400;
    let mut recent_decisions_with_ts: Vec<(i64, DecisionBrief)> = reads
        .asks
        .data
        .iter()
        .flatten()
        .flat_map(|lf| lf.ledger.asks.iter().map(move |a| (lf, a)))
        .filter(|(lf, a)| a.state() == AskState::Answered && in_scope(Some(&lf.file), a.project.as_ref()))
        .filter_map(|(lf, a)| {
            let ts_str = ask_answered_at(a)?;
            let ts = parse_any_timestamp(&ts_str)?;
            if ts.as_second() < decision_cutoff {
                return None;
            }
            Some((
                ts.as_second(),
                DecisionBrief {
                    key: format!("ask:{}#{}", lf.file, a.handle()),
                    title: truncate_clean(a.title(), 100),
                    answer: ask_answer_summary(a),
                    answered_at: Some(ts_str),
                },
            ))
        })
        .collect();
    recent_decisions_with_ts.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.key.cmp(&b.1.key)));
    let recent_decisions: Vec<DecisionBrief> =
        recent_decisions_with_ts.into_iter().take(MAX_DECISIONS).map(|(_, d)| d).collect();

    // Strict scope filtering for loops: never leak workspace-wide or other-project loops into a repo-scoped call.
    let loop_specs: BTreeMap<&str, &LoopSpec> = reads.loops.data.iter().flatten().map(|s| (s.id.as_str(), s)).collect();
    let loop_in_scope = |row: &LoopRow| -> bool {
        if !scoped {
            return true;
        }
        if let Some(spec) = loop_specs.get(row.id.as_str())
            && let Some(init_id) = spec.initiative.as_deref()
            && (scope.initiative.as_deref().is_some_and(|si| si.eq_ignore_ascii_case(init_id))
                || scope.project.as_deref().is_some_and(|sp| matches_project(init_id, sp)))
        {
            return true;
        }
        scope.project.as_deref().is_some_and(|sp| contains_token(&row.id, sp))
            || scope.initiative.as_deref().is_some_and(|si| contains_token(&row.id, si))
    };
    let loops = snap
        .loops
        .data
        .iter()
        .flatten()
        .filter(|row| loop_in_scope(row))
        .flat_map(|row| {
            row.drift
                .iter()
                .map(|d| LoopBrief { id: d.loop_id.clone(), note: d.detail.clone() })
                .chain(row.notices.iter().map(|n| LoopBrief { id: n.loop_id.clone(), note: n.detail.clone() }))
        })
        .collect();

    let mut degraded = Vec::new();
    for (name, bad) in [
        ("asks", snap.asks.is_degraded()),
        ("work", snap.work.is_degraded()),
        ("loops", snap.loops.is_degraded()),
        ("initiatives", reads.initiatives.is_degraded()),
        ("fleet", snap.fleet.is_degraded()),
    ] {
        if bad {
            degraded.push(name.to_string());
        }
    }

    // Standing grants from preauth.yaml.
    let preauth_sec = store.preauth();
    let standing_grants = if let Some(preauth) = preauth_sec.data {
        let mut matched: Vec<(bool, bool, GrantBrief)> = preauth
            .grants
            .iter()
            .filter_map(|g| {
                grant_matches_scope(g, &scope, cwd_rel.as_deref())
                    .map(|spec| (spec, is_structured_grant(g), summarize_grant(g)))
            })
            .collect();
        // Drop unscoped bare-keyword guardrails when structured/scoped grants are present so
        // preauth classifier blocklist tokens do not crowd out standing owner grants.
        if matched.iter().any(|(spec, structured, _)| *spec || *structured) {
            matched.retain(|(spec, structured, _)| *spec || *structured);
        }
        // Repo-specific grants first, then ALLOW grants, then structured ASK grants.
        matched.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)).then_with(|| b.2.granted.cmp(&a.2.granted)));
        matched.into_iter().take(MAX_GRANTS).map(|(_, _, g)| g).collect()
    } else {
        if preauth_sec.is_degraded() && !is_absent_section(&preauth_sec) {
            degraded.push("preauth".to_string());
        }
        Vec::new()
    };

    // Capacity / economy / routing headroom.
    let capacity = build_capacity_brief(store, at, &mut degraded);

    // Unresolved papercuts in scope (recent or undated).
    let papercut_sec = store.papercuts();
    if papercut_sec.is_degraded() {
        degraded.push("papercuts".to_string());
    }
    let pc_cutoff = at.as_second() - RECENT_PAPERCUT_DAYS * 86_400;
    let papercuts: Vec<PapercutBrief> = papercut_sec
        .data
        .unwrap_or_default()
        .into_iter()
        .filter(|pc| pc.latest_at.as_deref().and_then(parse_any_timestamp).is_none_or(|ts| ts.as_second() >= pc_cutoff))
        .filter(|pc| papercut_matches_scope(pc, &scope, cwd_rel.as_deref()))
        .take(MAX_PAPERCUTS)
        .map(|pc| PapercutBrief {
            tool_ref: pc.tool_ref,
            signature: truncate_clean(&pc.signature, 120),
            workaround: pc.workaround.map(|w| truncate_clean(&w, 100)),
            sessions: pc.sessions,
        })
        .collect();

    // Matching active rules in scope.
    let rules_sec = store.rules();
    if rules_sec.is_degraded() {
        degraded.push("rules".to_string());
    }
    let mut matched_rules: Vec<RuleEntry> = rules_sec
        .data
        .unwrap_or_default()
        .into_iter()
        .filter(|r| rule_matches_scope(r, &scope, cwd_rel.as_deref()))
        .collect();
    matched_rules.sort_by_key(|r| rule_level_rank(&r.level));
    let rules: Vec<RuleBrief> = matched_rules
        .into_iter()
        .take(MAX_RULES)
        .map(|r| RuleBrief { id: r.id, level: r.level, rule: truncate_clean(&r.rule, 160) })
        .collect();

    // Pull requests referenced by open work items in scope (T3 live PRs are merged by the MCP/host layer).
    let pull_requests =
        reads.work.data.as_deref().map(|w| work_item_prs(w, &scope, &linked_ledgers)).unwrap_or_default();

    ContextPacket {
        generated_at: snap.generated_at,
        scope,
        needs_you: all_needs.as_ref().map(Vec::len),
        needs_complete: !snap.needs.is_degraded(),
        needs,
        open_asks,
        initiative: init.map(|i| InitiativeBrief {
            id: i.id,
            title: i.title,
            status: serde_json::to_value(i.status)
                .ok()
                .and_then(|v| v.as_str().map(str::to_string))
                .unwrap_or_default(),
            next_action: i.next_action,
            driver: i.driver.into(),
        }),
        loops,
        peers: Vec::new(),
        recent_decisions,
        standing_grants,
        pull_requests,
        capacity,
        papercuts,
        rules,
        degraded,
    }
}

/// Work items with a canonical state, or all of them.
/// The economy as core's `capacity` computes it from the usage rows read now, with no samples
/// and no balancer state: a stale active account then fails closed, as `maestro economy capacity`
/// does without `--state`. Unread rows leave it unread; rows core refuses make it unavailable.
pub fn economy(usage: &Section<Vec<serde_json::Value>>, at: jiff::Timestamp) -> Section<serde_json::Value> {
    let Some(rows) = &usage.data else {
        return Section { source: usage.source.clone(), data: None, errors: usage.errors.clone() };
    };
    let gate = maestro_core::economy::Gate::default();
    match maestro_core::economy::capacity(rows, &[], at.as_microsecond(), &gate) {
        Ok(v) => Section::partial(usage.source.clone(), v, usage.errors.clone()),
        Err(e) => Section::unavailable(usage.source.clone(), e.to_string()),
    }
}

pub fn work_by_state(work: &[WorkItem], state: Option<WorkState>) -> Vec<&WorkItem> {
    work.iter().filter(|w| state.is_none_or(|s| w.work_state == s)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use maestro_core::loops::LoopSpec;

    fn branch_with_asks(whole_directory_broken: bool) -> (tempfile::TempDir, Store) {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path().join("workspace");
        let asks = ws.join(".control/asks");
        std::fs::create_dir_all(&asks).unwrap();
        std::fs::write(asks.join("a.yaml"), "asks: []\n").unwrap();
        let git = |args: &[&str]| {
            let out = std::process::Command::new(crate::tree::git())
                .current_dir(&ws)
                .args(["-c", "user.name=test", "-c", "user.email=test@example.com", "-c", "commit.gpgsign=false"])
                .args(args)
                .output()
                .unwrap();
            assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        };
        git(&["init", "-q", "-b", "main"]);
        git(&["add", "."]);
        git(&["commit", "-qm", "main"]);
        git(&["checkout", "-qb", "maestro/answers"]);
        if whole_directory_broken {
            std::fs::remove_dir_all(&asks).unwrap();
            std::fs::write(&asks, "not a directory").unwrap();
        } else {
            std::fs::write(asks.join("a.yaml"), "asks: [broken\n").unwrap();
        }
        git(&["add", "-A"]);
        git(&["commit", "-qm", "broken"]);
        git(&["checkout", "-q", "main"]);
        let store = Store::new(crate::Paths::under(tmp.path().to_path_buf()), crate::TreeSource::GitRev("main".into()));
        (tmp, store)
    }

    #[test]
    fn unread_branch_directory_has_no_answer_set() {
        let (_tmp, store) = branch_with_asks(true);
        let branch = &store.answer_branches()[2].2;
        let (answers, errors) = answered_at_ref(branch, "refs/heads/maestro/answers", "maestro/answers");
        assert!(answers.is_none());
        assert!(!errors.is_empty());
    }

    #[test]
    fn branch_ledger_errors_name_the_branch() {
        let (_tmp, store) = branch_with_asks(false);
        let branch = &store.answer_branches()[2].2;
        let (answers, errors) = answered_at_ref(branch, "refs/heads/maestro/answers", "maestro/answers");
        assert!(answers.is_some());
        assert!(errors.iter().any(|e| e.at.starts_with("maestro/answers:.control/asks/a.yaml")), "{errors:?}");
    }

    fn tick(started_at: &str) -> Tick {
        Tick {
            loop_id: "l".into(),
            actor: "a".into(),
            started_at: started_at.into(),
            start_id: started_at.into(),
            ended_at: Some(started_at.into()),
            outcome: None,
            summary: None,
            tiers: vec![],
            calls: None,
        }
    }

    #[test]
    fn the_latest_tick_is_the_latest_instant_not_the_largest_text() {
        let spec: LoopSpec = serde_yaml::from_str(
            "id: l\ntitle: L\npurpose: p\nowner: o\nscope: broomva\nsubstrate: {kind: t3-schedule}\ncadence: x\nreview_by: '2099-01-01'\n",
        )
        .unwrap();
        // 09:00-05:00 is 14:00Z, the latest instant, though it is the smallest text.
        let ticks = [tick("2026-10-19T13:30:00Z"), tick("2026-10-19T09:00:00-05:00"), tick("2026-10-19T12:00:00Z")];
        let rows = loop_rows(std::slice::from_ref(&spec), Some(&whole(&ticks)), now());
        assert_eq!(rows[0].last_tick.as_ref().unwrap().started_at, "2026-10-19T09:00:00-05:00");
        // 16:00+02:00 is 14:00Z: the largest text, and the earlier instant.
        let ticks = [tick("2026-10-19T16:00:00+02:00"), tick("2026-10-19T14:30:00Z")];
        let rows = loop_rows(std::slice::from_ref(&spec), Some(&whole(&ticks)), now());
        assert_eq!(rows[0].last_tick.as_ref().unwrap().started_at, "2026-10-19T14:30:00Z");
    }

    /// The plugin's `TICK_UNCLOSED` "waits 2x the median tick when that is longer" (loops-model.test.ts).
    #[test]
    fn an_unclosed_tick_waits_twice_the_median_tick_when_that_is_longer() {
        let spec: LoopSpec = serde_yaml::from_str(
            "id: l\ntitle: L\npurpose: p\nowner: o\nscope: broomva\nsubstrate: {kind: t3-schedule}\ncadence: x\nreview_by: '2099-01-01'\n",
        )
        .unwrap();
        let now: jiff::Timestamp = "2026-10-19T20:00:00Z".parse().unwrap();
        let at = |mins: i64| (now - jiff::SignedDuration::from_mins(mins)).to_string();
        let closed = |start: i64| Tick { ended_at: Some(at(start - 50)), ..tick(&at(start)) };
        let open = |start: i64| Tick { ended_at: None, ..tick(&at(start)) };
        let unclosed = |ticks: &[Tick]| {
            loop_rows(std::slice::from_ref(&spec), Some(&whole(ticks)), now)[0]
                .drift
                .iter()
                .any(|d| d.class == DriftClass::TickUnclosed)
        };
        // Two 50-minute ticks: the limit is 100 minutes, past the 60-minute floor.
        assert!(!unclosed(&[closed(600), closed(480), open(61)]));
        assert!(unclosed(&[closed(600), closed(480), open(101)]));
        // With no closed tick the floor holds.
        assert!(unclosed(&[open(61)]));
    }

    fn whole(ticks: &[Tick]) -> TickTail {
        TickTail { ticks: ticks.to_vec(), from: 0 }
    }

    /// No receipts in a cut tail is not "none in the ledger": the ticks before it are unread.
    #[test]
    fn a_cut_tail_claims_no_missing_receipts() {
        let spec: LoopSpec = serde_yaml::from_str(
            "id: l\ntitle: L\npurpose: p\nowner: o\nscope: broomva\nsubstrate: {kind: t3-schedule}\ncadence: x\nreview_by: '2099-01-01'\ncontract: {produces: a loop.tick.started per fire}\n",
        )
        .unwrap();
        let notices = |ticks: TickTail| loop_rows(std::slice::from_ref(&spec), Some(&ticks), now())[0].notices.clone();
        assert_eq!(notices(TickTail::default())[0].kind, NoticeKind::NoTickReceipts);
        assert!(notices(TickTail { ticks: vec![], from: 1 }).is_empty());
    }
    #[test]
    fn expires_at_excludes_past_asks_from_needs_and_counts_while_failing_closed_on_malformed() {
        let dir = tempfile::tempdir().unwrap();
        let asks_dir = dir.path().join("workspace/.broomva/asks");
        std::fs::create_dir_all(&asks_dir).unwrap();
        std::fs::write(
            asks_dir.join("ttl.yaml"),
            "\
asks:
  - id: expired-blocking
    ask: Expired blocking ask
    blocking: true
    expires_at: \"2026-12-23T11:00:00Z\"
  - id: future-blocking
    ask: Future blocking ask
    blocking: true
    expires_at: \"2026-12-23T13:00:00Z\"
  - id: malformed-blocking
    ask: Malformed expires_at blocking ask
    blocking: true
    expires_at: \"next-tuesday\"
  - id: no-ttl-blocking
    ask: No TTL blocking ask
    blocking: true
",
        )
        .unwrap();
        let store = Store::new(crate::Paths::under(dir.path()), crate::TreeSource::WorkingTree);
        let at: jiff::Timestamp = "2026-12-23T12:00:00Z".parse().unwrap();
        let reads = Reads::of(&store);
        let snap = snapshot_of(&store, &reads, at);
        let need_ids: Vec<&str> =
            snap.needs.data.as_ref().unwrap().iter().filter_map(|n| n.ask.as_ref().map(|a| a.id.as_str())).collect();
        assert!(!need_ids.contains(&"expired-blocking"), "past expires_at must be excluded from needs: {need_ids:?}");
        assert!(need_ids.contains(&"future-blocking"), "future expires_at must remain in needs: {need_ids:?}");
        assert!(need_ids.contains(&"malformed-blocking"), "malformed expires_at must fail closed: {need_ids:?}");
        assert!(need_ids.contains(&"no-ttl-blocking"), "absent expires_at must remain in needs: {need_ids:?}");
        let counts = snap.asks.data.as_ref().unwrap();
        assert_eq!(counts.open, 3);
        assert_eq!(counts.open_blocking, 3);
        assert_eq!(counts.archived, 1);
    }
}
