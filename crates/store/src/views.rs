//! Derived views: needs, loop health, the snapshot, and context packets.
//!
//! Pure functions over what the readers returned, so every surface (CLI, MCP,
//! hooks) computes the same counts from the same inputs.

use crate::{LedgerFile, Store, TickTail};
use maestro_core::ask::{Ask, AskRef, AskState};
use maestro_core::context::{AskBrief, ContextPacket, ContextScope, InitiativeBrief, LoopBrief};
use maestro_core::fleet::FleetSummary;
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

/// Infer a project name from a cwd: the outermost git repository holding it below the
/// workspace (`core/maestro` → `maestro`). Outermost, so a worktree checked out inside
/// its repo (`core/life/.claude/worktrees/feat-x`) still names `life`. The workspace's own
/// directories (`research/notes`) and its own worktrees (`.claude/worktrees/x`) name no
/// project, and neither does a cwd that is not on this disk: its repo cannot be known.
pub fn project_of(cwd: &Path, workspace: &Path) -> Option<String> {
    let cwd = lexical(cwd);
    let workspace = lexical(workspace);
    cwd.strip_prefix(&workspace).ok()?;
    let workspace_git = workspace.join(".git");
    cwd.ancestors()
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
        .map(|n| n.to_string_lossy().into_owned())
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
    scope.project.as_deref().and_then(|p| live().find(|i| i.id == p))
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

    let scoped = scope.project.is_some() || scope.initiative.is_some();
    let in_scope = |ledger: Option<&str>, project: Option<&String>| {
        !scoped
            || project.is_some() && project == scope.project.as_ref()
            || ledger.is_some_and(|l| linked_ledgers.iter().any(|x| x == l))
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

    let loops = snap
        .loops
        .data
        .iter()
        .flatten()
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
