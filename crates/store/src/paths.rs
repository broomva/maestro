//! Where the control plane lives, from the Broomva path registry (BRO-3216, BRO-3266).
//!
//! Every workspace and machine path comes from [`crate::broomva_paths`], the generated
//! reader vendored from bstack: the workspace root and `$BROOMVA_HOME` by its rules, and
//! each name inside them by its tables. `MAESTRO_WORK_ROOT` and `MAESTRO_FLEET_STATE`
//! stay as overrides (the registry has no fleet-reconcile entry), so tests and other
//! machines never touch the owner's real files by accident.

use crate::broomva_paths as registry;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone)]
pub struct Paths {
    /// The workspace checkout holding `.broomva/` (legacy `.control/`): the registry's
    /// workspace root (`BROOMVA_WORKSPACE`, then `MAESTRO_WORKSPACE`, then `BSTACK_WORKSPACE`).
    pub workspace: PathBuf,
    /// Work items: the registry's `machine.work`, unless configured (`MAESTRO_WORK_ROOT`,
    /// then `workRoot` in Maestro's config, then in the Paseo plugin's).
    pub work_root: PathBuf,
    /// The `.broomva` home (`BROOMVA_HOME`): `config/`, `ledger/`, `work/`, ...
    pub broomva_home: PathBuf,
    /// fleet-reconcile state, one directory per scope (`MAESTRO_FLEET_STATE`).
    pub fleet_state: PathBuf,
    /// Machine-local fleet telemetry (`MAESTRO_FLEET_META`).
    pub fleet_meta: PathBuf,
    /// The ask ledgers' §5.5 lock root, shared with the Paseo plugin ([`crate::locks::ask_lock_root`]).
    pub ask_locks: PathBuf,
    /// A file holding `provider_manager.py --json usage` (`MAESTRO_USAGE`). Nothing writes one
    /// where Maestro reads by default yet, so unset is the usual case: the economy is then unread.
    pub usage: Option<PathBuf>,
    /// Maestro's own workspace checkout and owner state, never the workspace working tree.
    pub ledger_checkout: PathBuf,
    pub owner_dir: PathBuf,
    /// Whether this environment opens a hosted landing PR after a push.
    pub ledger_landing: bool,
    /// Where [`Paths::workspace`] came from.
    pub workspace_origin: WorkspaceOrigin,
    /// Read the working tree instead of `origin/main` when `origin/main` is confirmed absent: set
    /// for a [`WorkspaceOrigin::Project`] read with no tree asked for. [`crate::Store::for_read`]
    /// decides each time it is built, so a long-lived server follows the project's first fetch
    /// (BRO-4317). Every other store reads exactly the tree it names.
    pub auto_tree: bool,
}

/// Where the workspace root came from (BRO-4317).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkspaceOrigin {
    /// Named explicitly: `--workspace`, or a caller that built the paths itself.
    Explicit,
    /// One of the registry's workspace variables (`BROOMVA_WORKSPACE`, ...).
    Env,
    /// The registry's default (`~/broomva`), which exists.
    Default,
    /// No variable set and no default: the nearest folder above the current one that holds
    /// `.broomva/` or `.control/` (a project set up by `maestro init` or `bstack bootstrap`).
    Project,
    /// No variable set, no default and no project: the default, which does not exist.
    Missing,
}

impl WorkspaceOrigin {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Explicit => "explicit",
            Self::Env => "env",
            Self::Default => "default",
            Self::Project => "project",
            Self::Missing => "missing",
        }
    }
}

/// How work items sit under a work root.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkLayout {
    /// `<root>/<slug>/_work.md`: the legacy root (`~/maestro`) and any configured one.
    Flat,
    /// `<root>/<initiative>/<slug>/_work.md`, with [`UNFILED`] for work in no initiative:
    /// the registry's `$BROOMVA_HOME/work` (owner decision 2026-10-19, BRO-2909).
    ByInitiative,
}

/// The bucket under `$BROOMVA_HOME/work` for work filed under no initiative.
pub const UNFILED: &str = "_unfiled";

fn env_path(key: &str) -> Option<PathBuf> {
    std::env::var_os(key).filter(|v| !v.is_empty()).map(PathBuf::from)
}

/// `name`'s path under the machine root, from the registry's table (new location only).
fn machine_rel(name: &str) -> &'static str {
    registry::MACHINE
        .iter()
        .find(|(n, ..)| *n == name)
        .map(|&(_, path, _)| path)
        .unwrap_or_else(|| panic!("`{name}` is not a machine name in the vendored registry"))
}

impl Paths {
    /// Paths from the environment by the registry's rules. A root the registry refuses
    /// (a relative `BROOMVA_HOME`, the workspace at `$HOME`) is an error, not a guess.
    pub fn from_env() -> Result<Self, registry::Error> {
        Self::from_env_with(None)
    }

    /// As [`Paths::from_env`], with the workspace named explicitly (`--workspace`): the
    /// workspace variables are then not read, so a bad one cannot fail an explicit choice.
    pub fn from_env_with(workspace: Option<PathBuf>) -> Result<Self, registry::Error> {
        let broomva_home = registry::machine_root()?;
        let config = broomva_home.join(machine_rel("config")).join("maestro");
        let work_root = match env_path("MAESTRO_WORK_ROOT")
            .or_else(|| configured_work_root(&config.join("config.json")))
            .or_else(|| home().and_then(|h| configured_work_root(&h.join(".config/maestro-paseo/config.json"))))
        {
            Some(root) => root,
            None => registry::machine_path("work")?,
        };
        let fleet_state = match env_path("MAESTRO_FLEET_STATE") {
            Some(p) => p,
            None => home().unwrap_or_else(|| PathBuf::from(".")).join(".local/state/fleet-reconcile"),
        };
        let explicit = workspace.is_some();
        let workspace = match workspace {
            Some(w) => w,
            None => registry::workspace_root()?,
        };
        Ok(Self {
            workspace,
            work_root,
            broomva_home,
            fleet_state,
            fleet_meta: env_path("MAESTRO_FLEET_META")
                .unwrap_or_else(|| home().unwrap_or_else(|| PathBuf::from(".")).join(".config/broomva/fleet/meta")),
            ask_locks: crate::locks::ask_lock_root(),
            usage: env_path("MAESTRO_USAGE"),
            ledger_checkout: env_path("MAESTRO_ANSWERS_CHECKOUT")
                .unwrap_or_else(|| home().unwrap_or_default().join(".local/state/maestro/answers-checkout")),
            owner_dir: crate::passkey::owner_dir(),
            ledger_landing: true,
            workspace_origin: if explicit { WorkspaceOrigin::Explicit } else { WorkspaceOrigin::Env },
            auto_tree: false,
        })
    }

    /// As [`Paths::from_env_with`], and when neither a flag nor a workspace variable names the
    /// workspace and the registry's default does not exist, the project `cwd` sits in
    /// ([`project_root`]). The owner's machine, where the default or a variable is set, reads
    /// exactly what [`Paths::from_env_with`] reads (BRO-4317).
    pub fn resolve(workspace: Option<PathBuf>, cwd: &Path) -> Result<Self, registry::Error> {
        if workspace.is_some()
            || registry::WORKSPACE_ENV.iter().any(|k| std::env::var_os(k).is_some_and(|v| !v.is_empty()))
        {
            return Self::from_env_with(workspace);
        }
        let default = registry::workspace_root()?;
        if std::fs::symlink_metadata(&default).is_ok() {
            let mut paths = Self::from_env_with(Some(default))?;
            paths.workspace_origin = WorkspaceOrigin::Default;
            return Ok(paths);
        }
        let (root, origin) = match project_root(cwd, effective_home().as_deref()) {
            Some(project) => (project, WorkspaceOrigin::Project),
            None => (default, WorkspaceOrigin::Missing),
        };
        let mut paths = Self::from_env_with(Some(root))?;
        paths.workspace_origin = origin;
        Ok(paths)
    }

    /// All paths under one root, laid out like a real machine. Used by tests and fixtures.
    pub fn under(root: impl Into<PathBuf>) -> Self {
        let root = root.into();
        Self {
            workspace: root.join("workspace"),
            work_root: root.join("work"),
            broomva_home: root.join("broomva-home"),
            fleet_state: root.join("fleet-reconcile"),
            fleet_meta: root.join("fleet-meta"),
            ask_locks: root.join("control-asks/locks"),
            usage: None,
            ledger_checkout: root.join("maestro-checkout"),
            owner_dir: root.join("maestro-owner"),
            ledger_landing: false,
            workspace_origin: WorkspaceOrigin::Explicit,
            auto_tree: false,
        }
    }

    /// Maestro's own configuration: `$BROOMVA_HOME/config/maestro`.
    pub fn config_dir(&self) -> PathBuf {
        self.broomva_home.join(machine_rel("config")).join("maestro")
    }

    /// One ledger stream: `$BROOMVA_HOME/ledger/<stream>`. A stream is one plain folder name.
    pub fn ledger(&self, stream: &str) -> Option<PathBuf> {
        let plain = !stream.is_empty() && !stream.starts_with('.') && !stream.contains(['/', '\\', '\0']);
        plain.then(|| self.broomva_home.join(machine_rel("ledger")).join(stream))
    }

    pub fn ticks_ledger(&self) -> PathBuf {
        self.broomva_home.join(machine_rel("loop_ticks"))
    }

    /// The layout is the location's: `$BROOMVA_HOME/work` is by initiative, any other root flat.
    pub fn work_layout(&self) -> WorkLayout {
        if same_dir(&self.work_root, &self.broomva_home.join(machine_rel("work"))) {
            WorkLayout::ByInitiative
        } else {
            WorkLayout::Flat
        }
    }
}

/// The nearest of `cwd` and its ancestors that holds a `.broomva/` or `.control/` folder, below
/// `home`. `home` itself never counts: `~/.broomva` is the machine root, not a workspace, and the
/// registry refuses the workspace at `$HOME`. Above `home` the search stops, so a folder outside
/// it is found only when it is not under `home` at all.
pub fn project_root(cwd: &Path, home: Option<&Path>) -> Option<PathBuf> {
    let cwd = std::path::absolute(cwd).ok()?;
    for dir in cwd.ancestors() {
        if home.is_some_and(|h| same_dir(dir, h)) || holds_machine_root(dir) {
            return None;
        }
        if [registry::REPO_DIR, registry::REPO_LEGACY_DIR].iter().any(|d| dir.join(d).is_dir()) {
            return Some(dir.to_path_buf());
        }
    }
    None
}

/// The home the registry resolves: `HOME`, or the password database's when `HOME` is unset or
/// empty. Home is never a project and never a workspace, whichever of the two names it.
pub fn effective_home() -> Option<PathBuf> {
    effective_home_from(std::env::var_os("HOME"))
}

fn effective_home_from(var: Option<std::ffi::OsString>) -> Option<PathBuf> {
    match var.filter(|v| !v.is_empty()) {
        Some(v) => Some(PathBuf::from(v)),
        None => std::env::home_dir(),
    }
}

/// Whether `dir`'s `.broomva` is a machine root (`$BROOMVA_HOME`), not a workspace folder: it
/// holds an entry the registry puts only in the machine root (`ledger`, `config`, `locks`, ...).
/// The two sets of names never overlap, so this holds whatever `HOME` says: a home whose `HOME`
/// points elsewhere (CI, a sandbox, a test) is still never a project (BRO-4317).
pub fn holds_machine_root(dir: &Path) -> bool {
    let root = dir.join(registry::REPO_DIR);
    registry::MACHINE.iter().any(|&(_, path, _)| {
        let top = path.split('/').next().unwrap_or(path);
        std::fs::symlink_metadata(root.join(top)).is_ok()
    })
}

fn home() -> Option<PathBuf> {
    env_path("HOME")
}

fn same_dir(a: &Path, b: &Path) -> bool {
    a == b || matches!((a.canonicalize(), b.canonicalize()), (Ok(x), Ok(y)) if x == y)
}

/// A config file's `workRoot`, so Maestro and the Paseo plugin read the same items.
fn configured_work_root(file: &Path) -> Option<PathBuf> {
    let text = std::fs::read_to_string(file).ok()?;
    let value: serde_json::Value = serde_json::from_str(&text).ok()?;
    value.get("workRoot")?.as_str().filter(|s| !s.is_empty()).map(PathBuf::from)
}

#[cfg(test)]
mod tests {
    use super::{effective_home_from, project_root};

    #[test]
    fn an_unset_or_empty_home_is_the_accounts_home() {
        let account = std::env::home_dir();
        assert!(account.is_some());
        assert_eq!(effective_home_from(None), account);
        assert_eq!(effective_home_from(Some("".into())), account);
        assert_eq!(effective_home_from(Some("/x".into())), Some("/x".into()));
    }

    #[test]
    fn the_nearest_marked_folder_below_home_is_the_project() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let project = home.join("code/app");
        std::fs::create_dir_all(project.join("src/x")).unwrap();
        std::fs::create_dir_all(home.join(".broomva")).unwrap();
        // Home's own `.broomva` (the machine root) is never a project.
        assert_eq!(project_root(&project.join("src/x"), Some(&home)), None);
        std::fs::create_dir_all(project.join(".control")).unwrap();
        assert_eq!(project_root(&project.join("src/x"), Some(&home)), Some(project.clone()));
        std::fs::create_dir_all(project.join("src/.broomva")).unwrap();
        assert_eq!(project_root(&project.join("src/x"), Some(&home)), Some(project.join("src")));
    }

    #[test]
    fn a_machine_root_is_never_a_project_whatever_home_says() {
        let tmp = tempfile::tempdir().unwrap();
        let real_home = tmp.path().join("account");
        std::fs::create_dir_all(real_home.join(".broomva/ledger")).unwrap();
        let below = real_home.join(".cache/run/project");
        std::fs::create_dir_all(&below).unwrap();
        // HOME names another folder, as in CI or a sandbox: the account's machine root still stops it.
        assert_eq!(project_root(&below, Some(&tmp.path().join("fake-home"))), None);
        assert!(super::holds_machine_root(&real_home));
        assert!(!super::holds_machine_root(&below));
    }
}
