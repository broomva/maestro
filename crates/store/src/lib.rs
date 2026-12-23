//! Readers for the control plane Maestro governs.
//!
//! Every reader returns a [`Section`]: what parsed, where it came from, and
//! every file that failed. Ledger writes use Maestro's separate checkout and shared lock;
//! the owner workspace remains untouched.

#[cfg(not(unix))]
compile_error!("maestro-store reads the Broomva path registry, whose reader is Unix only (BRO-3266)");

pub mod answer;
pub mod broomva_paths;
pub(crate) mod cache;
pub mod delivery;
pub mod doctor;
pub mod health;
pub mod ledger;
pub mod locks;
pub mod passkey;
pub mod paths;
pub mod requests;
pub mod tree;
pub mod views;
pub mod yaml;

use maestro_core::ask::AskLedger;
use maestro_core::fleet::{FleetReport, FleetSummary};
use maestro_core::grant::Preauth;
use maestro_core::initiative::Initiative;
use maestro_core::loops::LoopSpec;
use maestro_core::plan::PlanGraph;
use maestro_core::tick::{LedgerEvent, Tick, pair_ticks};
use maestro_core::work::{Flag, FlagKind, OrchState, WorkFrontmatter, WorkItem, WorkState};
use maestro_core::{Section, SourceError};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

/// The names present under both `.broomva/` and `.control/`, as the registry's `shadowed` reads
/// them, and the commit when the store reads a git revision.
#[derive(Debug, Clone)]
struct Layout {
    commit: Option<String>,
    shadowed: Vec<String>,
}

pub use paths::{Paths, UNFILED, WorkLayout, WorkspaceOrigin};
pub use tree::{Tree, TreeError, TreeSource};

/// The workspace names Maestro reads, as the path registry names them.
pub const ASKS: &str = "asks";
pub const INITIATIVES: &str = "initiatives";
pub const PREAUTH: &str = "preauth";
pub const LOOPS: &str = "loops";
/// Plan graphs, a workspace folder the registry does not name (plans are not control state).
pub const PLANS: &str = "docs/plans";
/// The plugin's `LEDGER_LIMIT`: a ledger over this size is refused, not cut.
pub const LEDGER_LIMIT: usize = 1024 * 1024;
/// The plugin's `STREAM_TAIL` (`server/loops.ts`): an envelope stream is judged on its last
/// this many UTF-16 units, so a ledger that only grows costs the same to read every call.
pub const STREAM_TAIL: usize = 2 * 1024 * 1024;

/// Ticks read from the ledger's tail. `from` is the byte offset of the tail's first line: 0 when
/// the tail is the whole ledger, so only then does an absent tick mean the ledger holds none.
#[derive(Debug, Clone, Default, Serialize)]
pub struct TickTail {
    pub ticks: Vec<Tick>,
    pub from: u64,
}

impl TickTail {
    pub fn whole(&self) -> bool {
        self.from == 0
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct LedgerFile {
    pub file: String,
    pub ledger: AskLedger,
}

#[derive(Debug, Clone)]
pub struct Store {
    pub paths: Paths,
    /// The tree asked for, before [`Paths::auto_tree`] chose the working tree: what a long-lived
    /// server builds each request's store from, so the choice is made again every time.
    pub requested: TreeSource,
    pub tree: Tree,
    /// What the registry's rule needs to know about this store's tree, read once.
    layout: OnceLock<Result<Layout, String>>,
    /// Immutable git ledgers and overlay refs are pinned for this Store/request. Filesystem reads stay live.
    pub(crate) cache_asks: bool,
    ask_tree: OnceLock<Section<Vec<LedgerFile>>>,
    answer_branches: OnceLock<Vec<(&'static str, &'static str, Store)>>,
    /// [`origin_main_absent`] as [`Store::for_read`] decided it for this request, so the tree it
    /// reads and where its asks come from never disagree across a fetch (BRO-4317). Unset on a
    /// store built by [`Store::new`], which asks again on every read.
    main_absent: OnceLock<bool>,
}

impl Store {
    /// A git revision is resolved to one commit here, so every read of this store sees the same tree.
    /// The workspace root is made absolute and its `.` and `..` resolved by the text, as the
    /// registry spells a root it reads from the environment (it refuses a `..` part).
    pub fn new(mut paths: Paths, source: TreeSource) -> Self {
        if let Ok(abs) = std::path::absolute(&paths.workspace) {
            paths.workspace = views::lexical(&abs);
        }
        let requested = source.clone();
        let tree = Tree::resolved(paths.workspace.clone(), source);
        Self {
            paths,
            requested,
            tree,
            layout: OnceLock::new(),
            cache_asks: false,
            ask_tree: OnceLock::new(),
            answer_branches: OnceLock::new(),
            main_absent: OnceLock::new(),
        }
    }

    /// The store a CLI command or an MCP request reads: as [`Store::new`], except that with
    /// [`Paths::auto_tree`] and `origin/main` confirmed absent it reads the working tree. Only
    /// these read entry points choose so; every other store (filing, the flow kernel, the asks
    /// redirect) reads exactly the tree it names (BRO-4317).
    pub fn for_read(paths: Paths, source: TreeSource) -> Self {
        let workspace = std::path::absolute(&paths.workspace).map(|a| views::lexical(&a)).unwrap_or_default();
        // Probed only where the answer is used: the automatic choice, or a project's working-tree
        // asks. An explicit revision reads that revision and never touches origin/main.
        let needed = (paths.auto_tree && is_origin_main(&source))
            || (paths.workspace_origin == WorkspaceOrigin::Project && source == TreeSource::WorkingTree);
        let probe = needed.then(|| origin_main_probe(&workspace));
        let auto = paths.auto_tree && is_origin_main(&source) && matches!(probe, Some(Ok(true)));
        let mut store = Self::new(paths, if auto { TreeSource::WorkingTree } else { source.clone() });
        store.requested = source;
        match probe {
            Some(Ok(absent)) => {
                let _ = store.main_absent.set(absent);
            }
            // Not absence: the read stays at origin/main, and says why it could not choose.
            Some(Err(reason)) => {
                let _ = store.main_absent.set(false);
                if let Some(unresolved) = &mut store.tree.unresolved {
                    unresolved.push_str(&format!("; and whether origin/main exists is unknown: {reason}"));
                }
            }
            None => {}
        }
        store
    }

    /// A single read request pins overlay refs and reuses immutable git ledgers.
    /// Construct a fresh scope for every request; ordinary Store calls continue to see new answers.
    pub fn read_scope(&self) -> Self {
        Self {
            paths: self.paths.clone(),
            requested: self.requested.clone(),
            tree: self.tree.clone(),
            layout: OnceLock::new(),
            cache_asks: true,
            ask_tree: OnceLock::new(),
            answer_branches: OnceLock::new(),
            main_absent: self.main_absent.clone(),
        }
    }

    /// Whether this store reads the working tree itself, not a git revision.
    pub fn reads_worktree(&self) -> bool {
        self.tree.source == TreeSource::WorkingTree
    }

    /// Whether asks are read at `origin/main` though this store reads the working tree: in any git
    /// checkout, except a project found from the current folder that has no `origin/main` yet,
    /// whose working tree is the only record it has (BRO-4317).
    pub fn asks_from_main(&self) -> bool {
        self.reads_worktree()
            && self.has_git_checkout()
            && !(self.paths.workspace_origin == WorkspaceOrigin::Project
                && self.main_absent.get().copied().unwrap_or_else(|| origin_main_absent(&self.paths.workspace)))
    }

    /// Whether the workspace has a git marker, including a broken or unreadable one.
    pub fn has_git_checkout(&self) -> bool {
        !std::fs::symlink_metadata(self.paths.workspace.join(".git"))
            .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
    }

    /// The workspace-relative path the registry gives `name` in this store's tree: `.broomva/<path>`
    /// when the tree has it, `.control/<path>` otherwise (on disk, or in the git revision read).
    /// A tree holding both is an error, as is one the registry refuses (a symlinked `.control`):
    /// which copy is the record is then unknown, so neither is read.
    pub fn rel(&self, name: &str) -> Result<String, String> {
        let rels = broomva_paths::repo_rels(name).map_err(|e| e.to_string())?;
        let root = self.tree.root();
        let layout = self.layout.get_or_init(|| self.read_layout()).as_ref().map_err(Clone::clone)?;
        if layout.shadowed.iter().any(|n| n == name) {
            return Err(format!(
                "both {} and {} exist in {}: the record is one of them, so neither is read until one is removed",
                rels[0],
                rels[1],
                self.tree.place()
            ));
        }
        match &layout.commit {
            None => {
                let path = broomva_paths::repo_path(name, root).map_err(|e| e.to_string())?;
                rels.into_iter()
                    .find(|rel| path.ends_with(rel))
                    .ok_or_else(|| format!("the registry put {name} at {}, outside {}", path.display(), root.display()))
            }
            // In neither, the registry's git reader has no answer: the name is unread at its new place.
            Some(commit) => Ok(cache::git_tree_path(root, commit, name, || {
                broomva_paths::tree_path(name, root, commit).map_err(|e| e.to_string())
            })?
            .unwrap_or_else(|| rels[0].clone())),
        }
    }

    /// The registry's `shadowed`, on disk or at the commit read.
    fn read_layout(&self) -> Result<Layout, String> {
        let commit = self.tree.commit_to_read().map_err(|e| e.to_string())?.map(str::to_string);
        let shadowed = match commit.as_deref() {
            Some(sha) => cache::git_layout(self.tree.root(), sha, || {
                broomva_paths::shadowed(self.tree.root(), Some(sha)).map_err(|e| e.to_string())
            })?,
            None => broomva_paths::shadowed(self.tree.root(), None).map_err(|e| e.to_string())?,
        };
        Ok(Layout { commit, shadowed })
    }

    /// Read every YAML file in a workspace directory as a document, with `parse`.
    /// A file the listing skipped (not a regular file) is an error, not a silence.
    fn yaml_docs_with<T>(
        &self,
        dir: &str,
        suffixes: &[&str],
        parse: impl Fn(&str) -> Result<(T, Vec<String>), String>,
    ) -> Section<Vec<(String, T)>> {
        let label = self.tree.label(dir);
        let listing = match self.tree.list(dir, suffixes) {
            Ok(listing) => listing,
            Err(e) => return Section::unavailable(label, e.to_string()),
        };
        let mut errors: Vec<SourceError> = listing
            .skipped
            .into_iter()
            .map(|(name, reason)| SourceError { at: format!("{dir}/{name}"), reason })
            .collect();
        let rels: Vec<String> = listing.names.iter().map(|n| format!("{dir}/{n}")).collect();
        let mut items = Vec::new();
        for (name, (rel, text)) in listing.names.into_iter().zip(self.tree.read_many(&rels)) {
            match text.map_err(|e| e.to_string()).and_then(|t| parse(&t)) {
                Ok((value, warnings)) => {
                    errors.extend(warnings.into_iter().map(|reason| SourceError { at: rel.clone(), reason }));
                    items.push((name, value));
                }
                Err(reason) => errors.push(SourceError { at: rel, reason }),
            }
        }
        Section::partial(label, items, errors)
    }

    /// Typed YAML (initiatives, loops): serde_yaml, whose reading no hash depends on.
    fn yaml_docs(&self, dir: &str) -> Section<Vec<(String, serde_json::Value)>> {
        self.yaml_docs_with(dir, &[".yaml"], |t| {
            serde_yaml::from_str(t).map(|v| (v, Vec::new())).map_err(|e| e.to_string())
        })
    }

    /// Every YAML document in the workspace folder the registry names `name`.
    fn yaml_dir<T: DeserializeOwned>(&self, name: &str) -> Section<Vec<T>> {
        let dir = match self.rel(name) {
            Ok(dir) => dir,
            Err(reason) => return Section::unavailable(self.tree.label(name), reason),
        };
        let dir = dir.as_str();
        let docs = self.yaml_docs(dir);
        let mut errors = docs.errors;
        let data = docs.data.map(|docs| {
            docs.into_iter()
                .filter_map(|(name, doc)| match serde_json::from_value::<T>(doc) {
                    Ok(v) => Some(v),
                    Err(e) => {
                        errors.push(SourceError { at: format!("{dir}/{name}"), reason: e.to_string() });
                        None
                    }
                })
                .collect()
        });
        Section { source: docs.source, data, errors }
    }

    /// Ask ledgers. A ledger that does not parse, and each entry inside one that does not, is an error.
    /// Ledgers are named as the plugin's `LEDGER` names them (`.yaml` or `.yml`) and read
    /// with [`yaml::parse`], so every value, and so every entry hash, is the plugin's.
    pub fn asks(&self) -> Section<Vec<LedgerFile>> {
        if !self.cache_asks {
            return self.read_scope().asks();
        }
        if self.asks_from_main() {
            return Store::new(self.paths.clone(), TreeSource::GitRev("origin/main".into())).asks();
        }
        let mut base = self.asks_at_tree();
        let main = matches!(&self.tree.source, TreeSource::GitRev(rev) if
            matches!(rev.as_str(), "main" | "origin/main" | "refs/heads/main" | "refs/remotes/origin/main"));
        if !main || base.data.is_none() {
            return base;
        }
        // Legacy first, then the current ledger. For each branch the fetched origin ref wins.
        let owned;
        let branches: &[(&'static str, &'static str, Store)] = if self.cache_asks {
            self.answer_branches()
        } else {
            owned = self.resolve_answer_branches();
            &owned
        };
        for index in [2, 3, 0, 1] {
            let (name, label, branch) = &branches[index];
            if branch.tree.commit.is_none() {
                let existence = branch.tree.has_ref(name);
                match existence {
                    Ok(false) => continue,
                    Ok(true) => base.errors.push(SourceError {
                        at: (*label).into(),
                        reason: branch.tree.unresolved.clone().unwrap_or_else(|| "unread".into()),
                    }),
                    Err(reason) => base.errors.push(SourceError { at: (*label).into(), reason }),
                }
                base.source.push_str(&format!(" + {label}"));
                base.data = None;
                continue;
            }
            base.source.push_str(&format!(" + {label}"));
            let read = branch.asks_at_tree();
            let Some(ledgers) = read.data else {
                base.errors.extend(
                    read.errors.into_iter().map(|e| SourceError { at: format!("{label}:{}", e.at), reason: e.reason }),
                );
                base.data = None;
                continue;
            };
            if let Some(current) = &mut base.data {
                for error in &read.errors {
                    current.retain(|lf| !views::may_hide(&error.at, &lf.file));
                }
                for ledger in ledgers {
                    current.retain(|lf| lf.file != ledger.file);
                    current.push(ledger);
                }
                current.sort_by(|a, b| a.file.cmp(&b.file));
            }
            base.errors.extend(
                read.errors.into_iter().map(|e| SourceError { at: format!("{label}:{}", e.at), reason: e.reason }),
            );
        }
        base
    }

    /// Ask ledgers at exactly the selected tree, without a branch overlay.
    pub fn asks_at_tree(&self) -> Section<Vec<LedgerFile>> {
        if self.cache_asks && !self.reads_worktree() {
            return self.ask_tree.get_or_init(|| self.read_asks_at_tree_cached()).clone();
        }
        self.read_asks_at_tree_cached()
    }

    fn read_asks_at_tree_cached(&self) -> Section<Vec<LedgerFile>> {
        if let (TreeSource::GitRev(rev), Some(commit)) = (&self.tree.source, self.tree.commit.as_deref()) {
            return cache::git_asks(self.tree.root(), rev, commit, || self.read_asks_at_tree());
        }
        if self.reads_worktree()
            && let Ok(dir) = self.rel(ASKS)
        {
            let full = self.tree.root().join(&dir);
            let label = self.tree.label(&dir);
            return cache::fs_asks(&full, &label, || self.read_asks_at_tree());
        }
        self.read_asks_at_tree()
    }

    fn resolve_answer_branches(&self) -> Vec<(&'static str, &'static str, Store)> {
        let ref_names: Vec<&str> = views::ANSWERS_REFS.iter().map(|(n, _)| *n).collect();
        if self.tree.commit.is_some()
            && let Some(resolved) = self.tree.resolve_refs_batch(&ref_names)
        {
            let root = self.tree.root().to_path_buf();
            return views::ANSWERS_REFS
                .into_iter()
                .map(|(name, label)| {
                    let tree = match resolved.get(name) {
                        Some(sha) => Tree::from_resolved(root.clone(), TreeSource::GitRev(name.into()), sha.clone()),
                        None => Tree::from_unresolved(
                            root.clone(),
                            TreeSource::GitRev(name.into()),
                            format!("no commit is named `{name}` in {}", root.display()),
                        ),
                    };
                    (name, label, Store::from_tree(self.paths.clone(), tree, true))
                })
                .collect();
        }
        views::ANSWERS_REFS
            .into_iter()
            .map(|(name, label)| {
                (name, label, Store::new(self.paths.clone(), TreeSource::GitRev(name.into())).read_scope())
            })
            .collect()
    }

    pub(crate) fn answer_branches(&self) -> &[(&'static str, &'static str, Store)] {
        self.answer_branches.get_or_init(|| self.resolve_answer_branches())
    }

    fn from_tree(paths: Paths, tree: Tree, cache_asks: bool) -> Self {
        Self {
            paths,
            requested: tree.source.clone(),
            tree,
            layout: OnceLock::new(),
            cache_asks,
            ask_tree: OnceLock::new(),
            answer_branches: OnceLock::new(),
            main_absent: OnceLock::new(),
        }
    }

    fn read_asks_at_tree(&self) -> Section<Vec<LedgerFile>> {
        let dir = match self.rel(ASKS) {
            Ok(dir) => dir,
            Err(reason) => return Section::unavailable(self.tree.label(ASKS), reason),
        };
        let docs = self.yaml_docs_with(&dir, &[".yaml", ".yml"], |t| {
            if t.len() > LEDGER_LIMIT {
                return Err(format!("it is over {LEDGER_LIMIT} bytes"));
            }
            yaml::parse(t).map(|r| (r.value, r.warnings))
        });
        // Invalid UTF-8 is outside the subset too: say so in the same words as every other refusal.
        let mut docs = docs;
        for e in &mut docs.errors {
            if e.reason.contains("not valid UTF-8") {
                e.reason = format!("{}: {}", yaml::OUTSIDE, e.reason);
            }
        }
        let mut errors = docs.errors;
        let data = docs.data.map(|docs| {
            let mut out = Vec::new();
            for (file, doc) in docs {
                match AskLedger::from_value(doc) {
                    Ok((ledger, bad)) => {
                        for (i, reason) in bad {
                            errors.push(SourceError { at: format!("{dir}/{file}#{i}"), reason });
                        }
                        out.push(LedgerFile { file, ledger });
                    }
                    Err(reason) => errors.push(SourceError { at: format!("{dir}/{file}"), reason }),
                }
            }
            out
        });
        Section { source: docs.source, data, errors }
    }

    /// One ask ledger, `file` in the asks folder, read as [`Store::asks`] reads each (the same
    /// YAML reader, [`LEDGER_LIMIT`], and so the same entry hashes), and nothing else in the
    /// folder. `Ok(None)` when the tree holds no such file. An entry that does not read is an
    /// error, never skipped: it may be the one a caller looks for. Used where a caller needs one
    /// ask by its id, not a listing (the flow kernel's human steps, BRO-3635).
    pub fn ask_ledger(&self, file: &str) -> Result<Option<AskLedger>, String> {
        if !requests::ledger_name_ok(file) {
            return Err(format!("`{file}` is not a ledger name"));
        }
        let dir = self.rel(ASKS)?;
        let listing =
            self.tree.list(&dir, &[".yaml", ".yml"]).map_err(|e| format!("{}: {e}", self.tree.label(&dir)))?;
        if let Some((_, reason)) = listing.skipped.iter().find(|(name, _)| name == file) {
            return Err(format!("{dir}/{file}: {reason}"));
        }
        if !listing.names.iter().any(|name| name == file) {
            return Ok(None);
        }
        let rel = format!("{dir}/{file}");
        // Bounded at the read: a ledger over the limit, at any revision, is never taken in.
        let text = self.tree.read_bounded(&rel, LEDGER_LIMIT).map_err(|e| e.to_string())?;
        ask_ledger_of(&rel, &text).map(Some)
    }

    /// One ledger overlaid with the current and legacy branch refs, without listing other ledgers.
    pub fn ask_ledger_overlay(&self, file: &str) -> Result<Option<AskLedger>, String> {
        if self.asks_from_main() {
            return Store::new(self.paths.clone(), TreeSource::GitRev("origin/main".into())).ask_ledger_overlay(file);
        }
        let mut ledger = self.ask_ledger(file)?;
        let main = matches!(&self.tree.source, TreeSource::GitRev(rev) if
            matches!(rev.as_str(), "main" | "origin/main" | "refs/heads/main" | "refs/remotes/origin/main"));
        if !main {
            return Ok(ledger);
        }
        let owned;
        let branches: &[(&'static str, &'static str, Store)] = if self.cache_asks {
            self.answer_branches()
        } else {
            owned = self.resolve_answer_branches();
            &owned
        };
        for index in [2, 3, 0, 1] {
            let (name, label, branch) = &branches[index];
            if branch.tree.commit.is_none() {
                match branch.tree.has_ref(name) {
                    Ok(false) => continue,
                    Ok(true) => {
                        return Err(format!("{label}: {}", branch.tree.unresolved.as_deref().unwrap_or("unread")));
                    }
                    Err(error) => return Err(format!("{label}: {error}")),
                }
            }
            if let Some(next) = branch.ask_ledger(file).map_err(|error| format!("{label}: {error}"))? {
                ledger = Some(next);
            }
        }
        Ok(ledger)
    }

    /// [`Store::ask_ledger`] at `commit`, every object on the way checked against its id
    /// ([`tree::read_verified`]), so nothing planted in the object store reads as the ledger. The
    /// folder is the registry's at this store's tree (as [`Store::rel`] gives it). `Ok(None)` when
    /// the commit has no such file.
    pub fn ask_ledger_verified(
        &self,
        file: &str,
        commit: &str,
        timeout: std::time::Duration,
    ) -> Result<Option<AskLedger>, String> {
        if !requests::ledger_name_ok(file) {
            return Err(format!("`{file}` is not a ledger name"));
        }
        let current = tree::directory_verified(self.tree.root(), commit, ".broomva/asks", timeout)?;
        let legacy = tree::directory_verified(self.tree.root(), commit, ".control/asks", timeout)?;
        if current && legacy {
            return Err("both .broomva/asks and .control/asks exist at the verified commit".into());
        }
        let dir = if current { ".broomva/asks" } else { ".control/asks" };
        let rel = format!("{dir}/{file}");
        match tree::read_verified(self.tree.root(), commit, &rel, LEDGER_LIMIT, timeout)? {
            Some(text) => ask_ledger_of(&rel, &text).map(Some),
            None => Ok(None),
        }
    }

    pub fn initiatives(&self) -> Section<Vec<Initiative>> {
        if let (TreeSource::GitRev(rev), Some(commit)) = (&self.tree.source, self.tree.commit.as_deref()) {
            return cache::git_initiatives(self.tree.root(), rev, commit, || self.yaml_dir(INITIATIVES));
        }
        self.yaml_dir(INITIATIVES)
    }

    pub fn loops(&self) -> Section<Vec<LoopSpec>> {
        if let (TreeSource::GitRev(rev), Some(commit)) = (&self.tree.source, self.tree.commit.as_deref()) {
            return cache::git_loops(self.tree.root(), rev, commit, || self.yaml_dir(LOOPS));
        }
        self.yaml_dir(LOOPS)
    }

    /// Plan graphs (`docs/plans/*.graph.yaml`) at the tree read, with their file names.
    pub fn plans(&self) -> Section<Vec<(String, PlanGraph)>> {
        let read = || {
            self.yaml_docs_with(PLANS, &[".graph.yaml"], |t| {
                serde_yaml::from_str::<PlanGraph>(t).map(|g| (g, Vec::new())).map_err(|e| e.to_string())
            })
        };
        if let (TreeSource::GitRev(rev), Some(commit)) = (&self.tree.source, self.tree.commit.as_deref()) {
            return cache::git_plans(self.tree.root(), rev, commit, read);
        }
        read()
    }

    /// The usage rows in the file [`Paths::usage`] names: a JSON list, as
    /// `provider_manager.py --json usage` prints it. Unset, unreadable or not a list is unread.
    pub fn usage(&self) -> Section<Vec<serde_json::Value>> {
        let Some(path) = &self.paths.usage else {
            return Section::unavailable("env:MAESTRO_USAGE", "no usage file is set");
        };
        let label = format!("fs:{}", path.display());
        let text = match std::fs::read_to_string(path) {
            Ok(t) => t,
            Err(e) => return Section::unavailable(label, e.to_string()),
        };
        match maestro_core::schema::parse_json(&text) {
            Ok(serde_json::Value::Array(rows)) => Section::ok(label, rows),
            Ok(_) => Section::unavailable(label, "it is not a list of usage rows"),
            Err(e) => Section::unavailable(label, e),
        }
    }

    /// When the commit read was made (its committer date); `None` for the working tree.
    pub fn committed_at(&self) -> Result<Option<jiff::Timestamp>, String> {
        self.tree.committed_at().map_err(|e| e.to_string())
    }

    pub fn preauth(&self) -> Section<Preauth> {
        let file = match self.rel(PREAUTH) {
            Ok(file) => file,
            Err(reason) => return Section::unavailable(self.tree.label(PREAUTH), reason),
        };
        let label = self.tree.label(&file);
        match self.tree.read(&file) {
            Ok(text) => match serde_yaml::from_str(&text) {
                Ok(p) => Section::ok(label, p),
                Err(e) => Section::unavailable(label, e.to_string()),
            },
            Err(e) => Section::unavailable(label, e.to_string()),
        }
    }

    /// Read an optional file from the workspace's repo-control folder (new layout first, legacy
    /// fallback), refusing when both exist so shadowed files are never silently picked.
    fn optional_repo_file(&self, filename: &str) -> Result<Option<(String, String)>, (String, String)> {
        let new_rel = format!("{}/{filename}", broomva_paths::REPO_DIR);
        let legacy_dir = broomva_paths::repo_rels(PREAUTH)
            .ok()
            .and_then(|rels| rels.into_iter().nth(1))
            .and_then(|p| p.split('/').next().map(str::to_string));
        let legacy_rel = legacy_dir.map(|d| format!("{d}/{filename}"));

        let read_opt = |rel: &str| -> Result<Option<String>, String> {
            match self.tree.read(rel) {
                Ok(text) => Ok(Some(text)),
                Err(TreeError::Io(e)) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
                Err(TreeError::Git { stderr, .. })
                    if stderr.contains("does not exist")
                        || stderr.contains("Not a valid object name")
                        || stderr.contains("exists on disk, but not in") =>
                {
                    Ok(None)
                }
                Err(e) => Err(e.to_string()),
            }
        };

        let new_res = read_opt(&new_rel);
        let legacy_res = match &legacy_rel {
            Some(rel) => read_opt(rel),
            None => Ok(None),
        };

        match (new_res, legacy_res) {
            (Ok(Some(_)), Ok(Some(_))) => Err((
                self.tree.label(&new_rel),
                format!(
                    "both {new_rel} and {} exist in {}: neither is read until one is removed",
                    legacy_rel.as_deref().unwrap_or(""),
                    self.tree.place()
                ),
            )),
            (Ok(Some(text)), Ok(None)) => Ok(Some((self.tree.label(&new_rel), text))),
            (Ok(None), Ok(Some(text))) => {
                let rel = legacy_rel.as_deref().unwrap_or(&new_rel);
                Ok(Some((self.tree.label(rel), text)))
            }
            (Ok(None), Ok(None)) => Ok(None),
            (Err(e), _) => Err((self.tree.label(&new_rel), e)),
            (_, Err(e)) => Err((self.tree.label(legacy_rel.as_deref().unwrap_or(&new_rel)), e)),
        }
    }

    /// Active governance rules from `rules.yaml` in the workspace control folder.
    /// Absent returns an empty `Ok` section; malformed or shadowed returns `unavailable`.
    pub fn rules(&self) -> Section<Vec<RuleEntry>> {
        let Some((label, text)) = (match self.optional_repo_file("rules.yaml") {
            Ok(opt) => opt,
            Err((label, reason)) => return Section::unavailable(label, reason),
        }) else {
            return Section::ok(self.tree.label("rules.yaml"), Vec::new());
        };
        #[derive(Deserialize)]
        struct RulesDoc {
            #[serde(default)]
            rules: Vec<RuleEntry>,
        }
        match serde_yaml::from_str::<RulesDoc>(&text) {
            Ok(doc) => Section::ok(label, doc.rules),
            Err(e) => Section::unavailable(label, e.to_string()),
        }
    }

    /// Open (unresolved) papercuts from the machine ledger (`$BROOMVA_HOME/ledger/papercuts.jsonl`)
    /// and any optional workspace papercut ledger (`papercuts.jsonl` or `papercuts.yaml`).
    /// Absent ledgers return empty `Ok`; unreadable or malformed lines surface in `errors`.
    pub fn papercuts(&self) -> Section<Vec<PapercutRecord>> {
        let path = self.paths.papercuts_ledger();
        let label = format!("fs:{}", path.display());
        let mut errors = Vec::new();
        let mut raw_events: Vec<RawPapercutEvent> = Vec::new();

        match read_tail(&path, STREAM_TAIL) {
            Ok((text, _)) => parse_papercut_jsonl(&text, &label, &mut raw_events, &mut errors),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => errors.push(SourceError { at: label.clone(), reason: e.to_string() }),
        }

        match self.optional_repo_file("papercuts.jsonl") {
            Ok(Some((ws_label, text))) => parse_papercut_jsonl(&text, &ws_label, &mut raw_events, &mut errors),
            Ok(None) => {}
            Err((ws_label, reason)) => errors.push(SourceError { at: ws_label, reason }),
        }

        match self.optional_repo_file("papercuts.yaml") {
            Ok(Some((ws_label, text))) => parse_papercut_yaml(&text, &ws_label, &mut raw_events, &mut errors),
            Ok(None) => {}
            Err((ws_label, reason)) => errors.push(SourceError { at: ws_label, reason }),
        }

        let open = reduce_open_papercuts(raw_events);
        Section::partial(label, open, errors)
    }

    /// Paired ticks from the loops ledger's tail ([`STREAM_TAIL`]), oldest first. A tick that
    /// started before the tail is not read, as the plugin does not read it.
    pub fn ticks(&self) -> Section<TickTail> {
        let path = self.paths.ticks_ledger();
        cache::fs_ticks(&path, || {
            let label = format!("fs:{}", path.display());
            let (text, from) = match read_tail(&path, STREAM_TAIL) {
                Ok(t) => t,
                Err(e) => return Section::unavailable(label, e.to_string()),
            };
            // Line numbers count from the tail's first line, whose byte offset the label says.
            let label = if from == 0 { label } else { format!("{label} from byte {from}") };
            let mut events = Vec::new();
            let mut errors = Vec::new();
            for (n, line) in text.lines().enumerate().filter(|(_, l)| !l.trim().is_empty()) {
                match serde_json::from_str::<LedgerEvent>(line) {
                    Ok(e) => events.push(e),
                    Err(e) => errors.push(SourceError { at: format!("{label}:{}", n + 1), reason: e.to_string() }),
                }
            }
            Section::partial(label, TickTail { ticks: pair_ticks(&events), from }, errors)
        })
    }

    /// The latest fleet-reconcile report per scope.
    pub fn fleet(&self) -> Section<Vec<FleetSummary>> {
        let root = &self.paths.fleet_state;
        let label = format!("fs:{}", root.display());
        let mut errors = Vec::new();
        let mut scope_dirs = match entries(root, &mut errors) {
            Ok(dirs) => dirs,
            Err(e) => return Section::unavailable(label, e),
        };
        scope_dirs.sort();
        let mut out = Vec::new();
        for dir in scope_dirs {
            let ticks = dir.join("ticks");
            if !ticks.is_dir() {
                continue;
            }
            match latest_report(&ticks, &mut errors) {
                Ok(Some(report)) => out.push(FleetSummary::from(&report)),
                Ok(None) => {}
                Err(reason) => errors.push(SourceError { at: ticks.display().to_string(), reason }),
            }
        }
        Section::partial(label, out, errors)
    }

    /// Work items under the work root, in its [`WorkLayout`]: `<root>/<slug>/_work.md`, or
    /// `<root>/<initiative>/<slug>/_work.md` under `$BROOMVA_HOME/work`.
    pub fn work(&self) -> Section<Vec<WorkItem>> {
        let root = &self.paths.work_root;
        let label = format!("fs:{}", root.display());
        let mut errors = Vec::new();
        let top = match entries(root, &mut errors) {
            Ok(dirs) => dirs,
            Err(e) => return Section::unavailable(label, e),
        };
        let mut dirs = Vec::new();
        match self.paths.work_layout() {
            WorkLayout::Flat => dirs.extend(top.into_iter().map(|d| (None, d))),
            WorkLayout::ByInitiative => {
                for bucket in top.into_iter().filter(|d| d.is_dir()) {
                    let name = bucket.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                    if name.starts_with('.') {
                        continue;
                    }
                    // An item filed at the top, as in a flat root: read, and reported as misfiled,
                    // so moving a flat root here never hides an item.
                    if std::fs::symlink_metadata(bucket.join("_work.md")).is_ok() {
                        errors.push(SourceError {
                            at: bucket.display().to_string(),
                            reason: format!(
                                "a work item at the top of the work root: file it under <initiative>/ or {UNFILED}/"
                            ),
                        });
                        dirs.push((None, bucket));
                        continue;
                    }
                    // A bucket that cannot be listed hides its items: recorded, never an empty bucket.
                    match entries(&bucket, &mut errors) {
                        Ok(items) => {
                            let initiative = (name != UNFILED).then_some(name);
                            dirs.extend(items.into_iter().map(|d| (initiative.clone(), d)));
                        }
                        Err(reason) => errors.push(SourceError { at: bucket.display().to_string(), reason }),
                    }
                }
            }
        }
        let mut items = Vec::new();
        for (initiative, dir) in dirs {
            let file = dir.join("_work.md");
            if !file.is_file() {
                continue;
            }
            match read_work(&file) {
                Ok((mut item, warnings)) => {
                    item.filed_under = initiative;
                    items.push(item);
                    errors.extend(warnings);
                }
                Err(reason) => errors.push(SourceError { at: file.display().to_string(), reason }),
            }
        }
        items.sort_by(|a, b| b.front.updated.cmp(&a.front.updated).then(a.slug.cmp(&b.slug)));
        Section::partial(label, items, errors)
    }
}

/// The plugin's `readTail`: `text.slice(text.indexOf("\n", text.length - limit) + 1)` when the
/// file is over `limit` UTF-16 units, else the whole file, with the byte offset in the file of the
/// returned text's first byte. The bytes decode as the plugin's `readFile(path, "utf8")` decodes them: an invalid sequence
/// is U+FFFD. JavaScript measures in UTF-16 units and a unit is at most 3 bytes of UTF-8, so the cut
/// lies in the last `3 * limit + 3` bytes and only those are read, except when no line break
/// follows the cut: then the tail is the whole file, as `indexOf` giving -1 makes it there.
/// One ledger's text read as [`Store::asks`] reads each; an entry that does not read is an error.
fn is_origin_main(source: &TreeSource) -> bool {
    matches!(source, TreeSource::GitRev(rev) if rev == "origin/main")
}

/// Whether `origin/main` is confirmed absent in `workspace` (BRO-4317): the folder is no git
/// checkout, or `origin/main` names no commit and `git show-ref --exists` (git 2.43, which the
/// ask overlays need too) says `refs/remotes/origin/main` does not exist. A ref git cannot read, or a git that does not run, is not absence: the read at
/// `origin/main` then reports its error instead of a working tree that looks healthy.
pub fn origin_main_absent(workspace: &Path) -> bool {
    origin_main_probe(workspace) == Ok(true)
}

/// [`origin_main_absent`], with why git could not say: `Ok(false)` when origin/main resolves.
fn origin_main_probe(workspace: &Path) -> Result<bool, String> {
    if std::fs::symlink_metadata(workspace.join(".git")).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound) {
        return Ok(true);
    }
    let tree = Tree::resolved(workspace.to_path_buf(), TreeSource::GitRev("origin/main".into()));
    if tree.commit.is_some() {
        return Ok(false);
    }
    tree.has_ref("refs/remotes/origin/main").map(|exists| !exists)
}

pub(crate) fn ask_ledger_of(rel: &str, text: &str) -> Result<AskLedger, String> {
    let doc = yaml::parse(text).map_err(|e| format!("{rel}: {e}"))?.value;
    let (ledger, bad) = AskLedger::from_value(doc).map_err(|e| format!("{rel}: {e}"))?;
    if let Some((i, reason)) = bad.first() {
        return Err(format!("{rel}#{i}: {reason}"));
    }
    Ok(ledger)
}

pub fn read_tail(path: &Path, limit: usize) -> std::io::Result<(String, u64)> {
    use std::io::{Read, Seek, SeekFrom};
    let mut file = std::fs::File::open(path)?;
    let size = file.metadata()?.len();
    // Plus 3: the character the window starts inside is skipped, and the rest still holds `limit` units.
    let window = (limit as u64).saturating_mul(3).saturating_add(3).min(size);
    let start = size - window;
    file.seek(SeekFrom::Start(start))?;
    let mut bytes = Vec::with_capacity(window as usize);
    file.take(window).read_to_end(&mut bytes)?;
    // A window that starts mid-file may start inside a character: skip its continuation bytes.
    let skip = if start == 0 { 0 } else { bytes.iter().take_while(|b| (**b & 0xC0) == 0x80).count().min(3) };
    let raw = &bytes[skip..];
    let text = String::from_utf8_lossy(raw);
    let units: usize = text.chars().map(char::len_utf16).sum();
    if start == 0 && units <= limit {
        return Ok((text.into_owned(), 0));
    }
    // `units` counts the window only; the cut is `limit` units before the end either way.
    let target = units - limit;
    let mut seen = 0;
    let at = text
        .char_indices()
        .find(|(_, c)| {
            let here = seen;
            seen += c.len_utf16();
            here >= target
        })
        .map_or(text.len(), |(i, _)| i);
    match text[at..].find('\n') {
        Some(nl) => {
            let cut = at + nl + 1;
            // A line break decodes from one 0x0A byte and nothing else does: the cut in the raw
            // bytes is after as many of them.
            let breaks = text[..cut].bytes().filter(|b| *b == b'\n').count();
            let raw_cut =
                raw.iter().enumerate().filter(|(_, b)| **b == b'\n').nth(breaks - 1).map_or(0, |(i, _)| i + 1);
            Ok((text[cut..].to_string(), start + (skip + raw_cut) as u64))
        }
        None if start == 0 => Ok((text.into_owned(), 0)),
        None => Ok((String::from_utf8_lossy(&std::fs::read(path)?).into_owned(), 0)),
    }
}

/// Directory entries of `dir`. A failed entry is recorded, not skipped silently.
fn entries(dir: &Path, errors: &mut Vec<SourceError>) -> Result<Vec<PathBuf>, String> {
    let mut out = Vec::new();
    for entry in std::fs::read_dir(dir).map_err(|e| e.to_string())? {
        match entry {
            Ok(e) => out.push(e.path()),
            Err(e) => errors.push(SourceError { at: dir.display().to_string(), reason: e.to_string() }),
        }
    }
    Ok(out)
}

fn latest_report(ticks: &Path, errors: &mut Vec<SourceError>) -> Result<Option<FleetReport>, String> {
    let mut best: Option<(u64, PathBuf)> = None;
    for path in entries(ticks, errors)? {
        let Some(n) = path.file_name().and_then(|n| n.to_str()).and_then(|n| n.parse::<u64>().ok()) else { continue };
        let report = path.join("report.json");
        if report.is_file() && best.as_ref().is_none_or(|(b, _)| n > *b) {
            best = Some((n, report));
        }
    }
    let Some((_, path)) = best else { return Ok(None) };
    let text = std::fs::read_to_string(&path).map_err(|e| format!("{}: {e}", path.display()))?;
    serde_json::from_str(&text).map(Some).map_err(|e| format!("{}: {e}", path.display()))
}

/// Split `---\n<yaml>\n---\n<body>`. Delimiters are lines that are exactly `---`.
fn split_frontmatter(text: &str) -> Result<(&str, &str), String> {
    let rest = text.strip_prefix("---\n").or_else(|| text.strip_prefix("---\r\n")).ok_or("no frontmatter")?;
    let mut offset = 0;
    for line in rest.split_inclusive('\n') {
        if line.trim_end_matches(['\n', '\r']) == "---" {
            return Ok((&rest[..offset], &rest[offset + line.len()..]));
        }
        offset += line.len();
    }
    Err("unterminated frontmatter".into())
}

/// The plugin's `parseEvents`: one JSON object per line, kept when it has a
/// string `ts` and `type`. Blank lines are skipped; anything else counts as bad.
///
/// `JSON.parse` accepts what serde_json refuses: a number past f64 range, and a
/// lone surrogate escape. A line is first split into raw members, which checks
/// syntax without parsing numbers, so a huge number never makes a line bad.
/// Each member is then parsed on its own, a lone surrogate read as U+FFFD, and
/// a member that still fails is null. A later duplicate key wins, as in JavaScript.
pub fn parse_events(text: &str) -> (Vec<serde_json::Value>, usize) {
    let mut events = Vec::new();
    let mut bad = 0;
    for line in text.split('\n').filter(|l| !l.trim().is_empty()) {
        match event_of(line) {
            Some(v) if v.get("ts").is_some_and(|t| t.is_string()) && v.get("type").is_some_and(|t| t.is_string()) => {
                events.push(v)
            }
            _ => bad += 1,
        }
    }
    (events, bad)
}

fn event_of(line: &str) -> Option<serde_json::Value> {
    use serde_json::value::RawValue;
    let members: std::collections::BTreeMap<String, Box<RawValue>> = serde_json::from_str(line)
        .ok()
        .or_else(|| serde_json::from_str(&yaml::lone_surrogates_to_replacement(line)).ok())?;
    let object = members
        .into_iter()
        .map(|(k, raw)| {
            let value = serde_json::from_str(raw.get())
                .or_else(|_| serde_json::from_str(&yaml::lone_surrogates_to_replacement(raw.get())))
                .unwrap_or(serde_json::Value::Null);
            (k, value)
        })
        .collect();
    Some(serde_json::Value::Object(object))
}

/// The loop's current flag: the last parsed event, when it is `loop.flagged`
/// (the plugin's `flagOf` over `parseEvents`, so a torn tail never hides a flag).
fn flag_of(events: &[serde_json::Value]) -> Option<Flag> {
    let last = events.last()?;
    if last.get("type")?.as_str()? != "loop.flagged" {
        return None;
    }
    let kind = match last.get("kind") {
        Some(serde_json::Value::String(k)) => serde_json::from_value(serde_json::Value::String(k.clone())).ok()?,
        Some(other) => FlagKind::Other(other.to_string()),
        None => FlagKind::Other(String::new()),
    };
    let text = |k: &str| last.get(k).and_then(|x| x.as_str()).map(str::to_string);
    Some(Flag { kind, reason: text("reason"), since: text("since") })
}

/// Read one work item: frontmatter, title, last event and the loop's flag.
/// The second value holds failures that leave the item readable, such as an
/// `_events.jsonl` that exists but cannot be read: then the flag is unknown, and that is reported.
pub fn read_work(file: &Path) -> Result<(WorkItem, Vec<SourceError>), String> {
    let text = std::fs::read_to_string(file).map_err(|e| e.to_string())?;
    let (yaml, body) = split_frontmatter(&text)?;
    let front: WorkFrontmatter = serde_yaml::from_str(yaml).map_err(|e| e.to_string())?;
    let slug = file.parent().and_then(|p| p.file_name()).map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let title = body.lines().find_map(|l| l.strip_prefix("# ")).map(str::trim).unwrap_or(&slug).to_string();
    let events_file = file.with_file_name("_events.jsonl");
    let mut warnings = Vec::new();
    let raw = match std::fs::read_to_string(&events_file) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => {
            warnings.push(SourceError { at: events_file.display().to_string(), reason: e.to_string() });
            String::new()
        }
    };
    let (events, _bad) = parse_events(&raw);
    let last_event_at = events.last().and_then(|v| v.get("ts")).and_then(|t| t.as_str()).map(str::to_string);
    let flag = flag_of(&events);
    let quiet = flag.as_ref().is_some_and(|f| f.kind == FlagKind::Quiet);
    let work_state = WorkState::of(front.state, quiet);
    let finished = front.state == OrchState::Review;
    Ok((WorkItem { slug, title, work_state, front, last_event_at, flag, finished, filed_under: None }, warnings))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frontmatter_delimiter_is_a_whole_line() {
        let (yaml, body) = split_frontmatter("---\nid: a\nnote: ----\n---\n# T\n").unwrap();
        assert_eq!(yaml, "id: a\nnote: ----\n");
        assert_eq!(body, "# T\n");
        assert!(split_frontmatter("---\nid: a\n----\n").is_err());
    }

    fn flag(text: &str) -> Option<Flag> {
        flag_of(&parse_events(text).0)
    }

    #[test]
    fn only_a_trailing_flag_counts() {
        let flagged = "{\"ts\":\"1\",\"type\":\"state\"}\n{\"ts\":\"2\",\"type\":\"loop.flagged\",\"kind\":\"yours\",\"reason\":\"r\"}\n";
        assert_eq!(flag(flagged).unwrap().kind, FlagKind::Yours);
        let cleared = "{\"ts\":\"1\",\"type\":\"loop.flagged\",\"kind\":\"yours\"}\n{\"ts\":\"2\",\"type\":\"note\"}\n";
        assert!(flag(cleared).is_none());
    }

    #[test]
    fn a_torn_or_untimed_tail_does_not_hide_the_flag() {
        let flagged = "{\"ts\":\"1\",\"type\":\"loop.flagged\",\"kind\":\"yours\"}\n";
        for tail in ["{\"ts\":\"2\",\"type\":\"no", "{\"type\":\"note\"}", "[1,2]", "{\"ts\":3,\"type\":\"note\"}"] {
            let text = format!("{flagged}{tail}\n");
            assert_eq!(flag(&text).map(|f| f.kind), Some(FlagKind::Yours), "tail {tail}");
            assert_eq!(parse_events(&text).1, 1);
        }
    }

    #[test]
    fn a_line_json_parse_accepts_is_an_event_here_too() {
        // JSON.parse keeps both tails as the last event, so the earlier flag is cleared.
        let flagged = "{\"ts\":\"1\",\"type\":\"loop.flagged\",\"kind\":\"yours\"}\n";
        for tail in [
            "{\"ts\":\"2\",\"type\":\"note\",\"text\":\"cut \\ud83d\"}",
            "{\"ts\":\"2\",\"type\":\"note\",\"n\":1e400}",
            "{\"ts\":\"2\",\"type\":\"loop.flagged\",\"kind\":\"yours\",\"type\":\"note\"}",
        ] {
            let text = format!("{flagged}{tail}\n");
            assert!(flag(&text).is_none(), "tail {tail}");
            assert_eq!(parse_events(&text), (parse_events(&text).0, 0), "tail {tail}");
        }
        let (events, _) = parse_events("{\"ts\":\"\\ud83d\",\"type\":\"x\"}");
        assert_eq!(events[0]["ts"], "\u{FFFD}", "a lone surrogate in ts is still a string");
    }

    #[test]
    fn an_unreadable_events_file_is_reported() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("item/_work.md");
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, "---\nid: x\nkind: task\nstate: running\n---\n# T\n").unwrap();
        assert!(read_work(&file).unwrap().1.is_empty(), "no events file is not an error");
        std::fs::create_dir(file.with_file_name("_events.jsonl")).unwrap(); // exists, cannot be read as a file
        let (item, warnings) = read_work(&file).unwrap();
        assert_eq!(item.title, "T");
        assert_eq!(warnings.len(), 1, "{warnings:?}");
    }
}

/// One active rule row from `rules.yaml`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RuleEntry {
    pub id: String,
    #[serde(default)]
    pub rule: String,
    #[serde(default)]
    pub level: String,
    #[serde(default)]
    pub source: Option<String>,
    #[serde(default)]
    pub scope: Option<String>,
    #[serde(default)]
    pub repos: Vec<String>,
    #[serde(default)]
    pub paths: Vec<String>,
    #[serde(default)]
    pub enforcer: Option<serde_json::Value>,
    #[serde(default)]
    pub target: Option<serde_json::Value>,
}

/// An open (unresolved) papercut group aggregated from filed/resolved events.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PapercutRecord {
    pub group: String,
    pub tool_ref: String,
    pub signature: String,
    pub workaround: Option<String>,
    pub trying: Option<String>,
    pub happened: Option<String>,
    pub ran: Option<String>,
    pub project: Option<String>,
    pub latest_at: Option<String>,
    pub sessions: usize,
}

#[derive(Debug)]
enum RawPapercutEvent {
    Filed {
        group: String,
        tool_ref: String,
        signature: String,
        workaround: Option<String>,
        trying: Option<String>,
        happened: Option<String>,
        ran: Option<String>,
        project: Option<String>,
        session: String,
        at: Option<String>,
    },
    Resolved {
        group: String,
        tool_ref: Option<String>,
        signature: Option<String>,
    },
}

fn str_field(obj: &serde_json::Map<String, serde_json::Value>, keys: &[&str]) -> Option<String> {
    keys.iter()
        .find_map(|k| obj.get(*k).and_then(serde_json::Value::as_str))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn decode_papercut_value(v: &serde_json::Value, seq: usize) -> Result<Option<RawPapercutEvent>, String> {
    let Some(obj) = v.as_object() else {
        return Err("expected a JSON object".into());
    };
    let ev_type = obj.get("type").and_then(serde_json::Value::as_str).unwrap_or("papercut.filed");
    let at = str_field(obj, &["ts", "at", "timestamp", "created_at"]);
    let data = obj.get("data").and_then(serde_json::Value::as_object).unwrap_or(obj);

    if ev_type == "papercut.resolved"
        || obj.get("resolved").and_then(serde_json::Value::as_bool) == Some(true)
        || str_field(data, &["status"]).as_deref() == Some("resolved")
    {
        let tool_ref = str_field(data, &["ref", "tool_ref"]);
        let signature = str_field(data, &["signature", "normalized"]);
        let group = str_field(data, &["group"]).unwrap_or_else(|| {
            format!("{}::{}", tool_ref.as_deref().unwrap_or(""), signature.as_deref().unwrap_or(""))
        });
        return Ok(Some(RawPapercutEvent::Resolved { group, tool_ref, signature }));
    }

    if ev_type != "papercut.filed" && !ev_type.is_empty() {
        return Ok(None);
    }

    let Some(tool_ref) = str_field(data, &["ref", "tool_ref"]) else {
        return Err("papercut missing `ref`".into());
    };
    let Some(signature) = str_field(data, &["signature", "normalized"]) else {
        return Err("papercut missing `signature`".into());
    };
    let group = str_field(data, &["group"]).unwrap_or_else(|| format!("{tool_ref}::{signature}"));
    let session = str_field(data, &["session", "session_id"])
        .or_else(|| str_field(obj, &["session", "session_id"]))
        .unwrap_or_else(|| format!("anon-{seq}"));
    Ok(Some(RawPapercutEvent::Filed {
        group,
        tool_ref,
        signature,
        workaround: str_field(data, &["instead", "workaround", "fix"]),
        trying: str_field(data, &["trying"]),
        happened: str_field(data, &["happened"]),
        ran: str_field(data, &["ran"]),
        project: str_field(data, &["project", "repo", "scope"]),
        session,
        at: at.or_else(|| str_field(data, &["ts", "at", "filed_at"])),
    }))
}

fn parse_papercut_jsonl(text: &str, label: &str, out: &mut Vec<RawPapercutEvent>, errors: &mut Vec<SourceError>) {
    for (n, line) in text.lines().enumerate().filter(|(_, l)| !l.trim().is_empty()) {
        match serde_json::from_str::<serde_json::Value>(line) {
            Ok(v) => match decode_papercut_value(&v, out.len()) {
                Ok(Some(ev)) => out.push(ev),
                Ok(None) => {}
                Err(reason) => errors.push(SourceError { at: format!("{label}:{}", n + 1), reason }),
            },
            Err(e) => errors.push(SourceError { at: format!("{label}:{}", n + 1), reason: e.to_string() }),
        }
    }
}

fn parse_papercut_yaml(text: &str, label: &str, out: &mut Vec<RawPapercutEvent>, errors: &mut Vec<SourceError>) {
    let val: serde_json::Value = match serde_yaml::from_str(text) {
        Ok(v) => v,
        Err(e) => {
            errors.push(SourceError { at: label.to_string(), reason: e.to_string() });
            return;
        }
    };
    let items = match &val {
        serde_json::Value::Array(a) => a.as_slice(),
        serde_json::Value::Object(m) => match m.get("papercuts").and_then(serde_json::Value::as_array) {
            Some(a) => a.as_slice(),
            None => {
                errors
                    .push(SourceError { at: label.to_string(), reason: "expected a list or `papercuts:` key".into() });
                return;
            }
        },
        serde_json::Value::Null => &[],
        _ => {
            errors.push(SourceError { at: label.to_string(), reason: "expected a list or mapping".into() });
            return;
        }
    };
    for (i, item) in items.iter().enumerate() {
        match decode_papercut_value(item, out.len()) {
            Ok(Some(ev)) => out.push(ev),
            Ok(None) => {}
            Err(reason) => errors.push(SourceError { at: format!("{label}#{i}"), reason }),
        }
    }
}

fn reduce_open_papercuts(events: Vec<RawPapercutEvent>) -> Vec<PapercutRecord> {
    use std::collections::{BTreeMap, BTreeSet};
    struct Acc {
        record: PapercutRecord,
        sessions: BTreeSet<String>,
    }
    let mut open: BTreeMap<String, Acc> = BTreeMap::new();
    for ev in events {
        match ev {
            RawPapercutEvent::Resolved { group, tool_ref, signature } => {
                open.remove(&group);
                if let (Some(r), Some(s)) = (tool_ref, signature) {
                    open.retain(|_, acc| !(acc.record.tool_ref == r && acc.record.signature == s));
                }
            }
            RawPapercutEvent::Filed {
                group,
                tool_ref,
                signature,
                workaround,
                trying,
                happened,
                ran,
                project,
                session,
                at,
            } => {
                let entry = open.entry(group.clone()).or_insert_with(|| Acc {
                    record: PapercutRecord {
                        group,
                        tool_ref,
                        signature,
                        workaround: None,
                        trying: None,
                        happened: None,
                        ran: None,
                        project: None,
                        latest_at: None,
                        sessions: 0,
                    },
                    sessions: BTreeSet::new(),
                });
                entry.sessions.insert(session);
                entry.record.sessions = entry.sessions.len();
                if workaround.is_some() {
                    entry.record.workaround = workaround;
                }
                if trying.is_some() {
                    entry.record.trying = trying;
                }
                if happened.is_some() {
                    entry.record.happened = happened;
                }
                if ran.is_some() {
                    entry.record.ran = ran;
                }
                if project.is_some() {
                    entry.record.project = project;
                }
                if at.as_deref() > entry.record.latest_at.as_deref() {
                    entry.record.latest_at = at;
                }
            }
        }
    }
    let mut out: Vec<PapercutRecord> = open.into_values().map(|a| a.record).collect();
    out.sort_by(|a, b| b.sessions.cmp(&a.sessions).then_with(|| b.latest_at.cmp(&a.latest_at)));
    out
}
