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
        let (root, origin) = match project_root(cwd, &Bounds::of_this_process()) {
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

    /// The machine-local papercuts ledger (`$BROOMVA_HOME/ledger/papercuts.jsonl`).
    pub fn papercuts_ledger(&self) -> PathBuf {
        self.broomva_home.join("ledger/papercuts.jsonl")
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

/// What project discovery and `maestro init` must never take for a workspace (BRO-4317), by
/// identity, never by what a folder holds: the homes (`HOME`, and the account's home in the
/// password database, which a moved `HOME` in CI or a sandbox does not change) and the machine
/// roots (`$BROOMVA_HOME`, and each home's `.broomva`), whether or not they exist yet.
#[derive(Debug, Clone, Default)]
pub struct Bounds {
    pub homes: Vec<PathBuf>,
    pub machine_roots: Vec<PathBuf>,
    /// Why the account's home could not be read, if it could not. Neither discovery nor
    /// `maestro init` can then tell a home from a project, so discovery finds none and init
    /// refuses to write.
    pub lookup_error: Option<String>,
}

impl Bounds {
    /// This process's bounds: the environment's and the account's homes, and the machine roots.
    pub fn of_this_process() -> Self {
        Self::from_homes(effective_home(), account_home(), registry::machine_root().ok())
    }

    /// The bounds from the environment's home, the account's (as [`account_home`] read it) and
    /// the configured machine root.
    pub fn from_homes(
        env_home: Option<PathBuf>,
        account: Result<Option<PathBuf>, String>,
        machine_root: Option<PathBuf>,
    ) -> Self {
        // No home known is no home ruled out: glibc's getent exits 2 for "no such user" and for a
        // directory service that did not answer alike (BRO-4317).
        let (account, lookup_error) = match account {
            Ok(Some(home)) => (Some(home), None),
            Ok(None) => (None, Some("the password database has no home for this account".into())),
            Err(e) => (None, Some(e)),
        };
        let homes: Vec<PathBuf> = [env_home, account].into_iter().flatten().collect();
        let mut machine_roots: Vec<PathBuf> = homes.iter().map(|h| h.join(registry::REPO_DIR)).collect();
        machine_roots.extend(machine_root);
        Self { homes, machine_roots, lookup_error }
    }

    pub fn is_home(&self, dir: &Path) -> bool {
        self.homes.iter().any(|h| same_place(dir, h))
    }

    /// Whether `dir`'s `.broomva` is a machine root.
    pub fn holds_machine_root(&self, dir: &Path) -> bool {
        // `dir` itself counts: a machine root is never a workspace, by its folder or its own name.
        let folder = dir.join(registry::REPO_DIR);
        self.machine_roots.iter().any(|m| same_place(&folder, m) || same_place(dir, m))
    }
}

/// The same place, whether or not it exists yet. Two that exist are the same file (device and
/// inode, so a symlink, a case alias on a case-insensitive volume or a hard link all match).
/// Otherwise each is [`settled`] and the results compared.
fn same_place(a: &Path, b: &Path) -> bool {
    use std::os::unix::fs::MetadataExt as _;
    if let (Ok(x), Ok(y)) = (std::fs::metadata(a), std::fs::metadata(b)) {
        return x.dev() == y.dev() && x.ino() == y.ino();
    }
    // A place whose identity cannot be read (no permission, an I/O error) settles to nothing,
    // and counts as the same: nothing is written there and no project is found there.
    match (settled(a), settled(b)) {
        (Some(x), Some(y)) => x == y,
        _ => true,
    }
}

/// Where a path that may not exist yet would be, as the file system resolves it: walked one
/// component at a time from the root, each symlink followed where it is met (at most 40), and
/// each `..` applied to the folder the walk is really in, never to the text (`link/..` is the
/// parent of the link's target). The part that does not exist yet is kept as written.
fn settled(p: &Path) -> Option<PathBuf> {
    use std::ffi::OsString;
    use std::path::Component;
    // Components still to walk, last first: a symlink met on the way puts its target's in front.
    fn queue(pending: &mut Vec<OsString>, path: &Path) {
        for c in path.components().rev() {
            match c {
                Component::Normal(name) => pending.push(name.to_os_string()),
                Component::ParentDir => pending.push(OsString::from("..")),
                Component::RootDir | Component::Prefix(_) | Component::CurDir => {}
            }
        }
    }
    let mut pending = Vec::new();
    queue(&mut pending, &std::path::absolute(p).ok()?);
    let mut out = PathBuf::from("/");
    let mut hops = 0;
    while let Some(name) = pending.pop() {
        // `..` steps out of the folder the walk is really in, symlinks already followed.
        if name == ".." {
            out.pop();
            continue;
        }
        let next = out.join(&name);
        match std::fs::symlink_metadata(&next) {
            Ok(m) if m.file_type().is_symlink() => {
                hops += 1;
                if hops > 40 {
                    return None;
                }
                let target = std::fs::read_link(&next).ok()?;
                if target.is_absolute() {
                    out = PathBuf::from("/");
                }
                queue(&mut pending, &target);
            }
            Ok(_) => out = next,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => out = next,
            // A component that cannot be read leaves the place unknown, never guessed.
            Err(_) => return None,
        }
    }
    Some(out)
}

/// The account's home from the password database, for the real user ID, unaffected by `HOME`.
/// `Ok(None)` only when the system says the account has no entry; an error whenever the answer
/// is unavailable, ambiguous or malformed, so nothing is written on a guess. On macOS `id -P`
/// with no argument (the real user ID, from Directory Services); elsewhere the system lookup
/// `getent passwd` (NSS, in its order) when it is installed, else `/etc/passwd`, where an entry
/// that is missing or listed twice cannot be told from a directory account and is an error.
/// The home is the second-to-last field, so a `:` in the comment cannot move it. Bounded by
/// [`LOOKUP_DEADLINE`].
pub fn account_home() -> Result<Option<PathBuf>, String> {
    let uid = rustix::process::getuid().as_raw().to_string();
    let macos = cfg!(target_os = "macos");
    let home = |record: &str| {
        passwd_home(record, macos, &uid).ok_or_else(|| format!("a malformed or ambiguous password entry: {record:?}"))
    };
    if cfg!(target_os = "macos") {
        return match lookup("/usr/bin/id", &["-P"])? {
            Some(record) => home(&record).map(Some),
            None => Err("id -P could not read the account".into()),
        };
    }
    if std::fs::metadata("/usr/bin/getent").is_ok() {
        // getent exits 2 when the database has no such entry.
        return lookup("/usr/bin/getent", &["passwd", &uid])?.map(|record| home(&record)).transpose();
    }
    let text = std::fs::read_to_string("/etc/passwd").map_err(|e| format!("/etc/passwd: {e}"))?;
    let entries: Vec<&str> = text.lines().filter(|l| l.split(':').nth(2) == Some(uid.as_str())).collect();
    match entries.as_slice() {
        [one] => home(one).map(Some),
        [] => Err(format!("user {uid} is not in /etc/passwd and there is no getent to ask a directory")),
        _ => Err(format!("user {uid} is in /etc/passwd more than once")),
    }
}

/// How long [`account_home`] waits for a directory service before giving up.
pub const LOOKUP_DEADLINE: std::time::Duration = std::time::Duration::from_secs(2);

/// `program args` stdout, `Ok(None)` on exit 2 (no such entry), an error on any other failure
/// or past [`LOOKUP_DEADLINE`] (the process is then killed).
fn lookup(program: &str, args: &[&str]) -> Result<Option<String>, String> {
    use std::io::Read as _;
    let mut child = std::process::Command::new(program)
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map_err(|e| format!("{program}: {e}"))?;
    let started = std::time::Instant::now();
    let status = loop {
        match child.try_wait().map_err(|e| format!("{program}: {e}"))? {
            Some(status) => break status,
            None if started.elapsed() > LOOKUP_DEADLINE => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("{program} did not answer within {LOOKUP_DEADLINE:?}"));
            }
            None => std::thread::sleep(std::time::Duration::from_millis(10)),
        }
    };
    let mut out = String::new();
    child.stdout.take().map(|mut s| s.read_to_string(&mut out)).transpose().map_err(|e| format!("{program}: {e}"))?;
    match status.code() {
        Some(0) => Ok(Some(out)),
        Some(2) => Ok(None),
        _ => Err(format!("{program} failed ({status})")),
    }
}

/// The home field of a passwd record (`/etc/passwd`, or macOS's `master.passwd` from `id -P`).
fn passwd_home(record: &str, macos: bool, uid: &str) -> Option<PathBuf> {
    // One record, for this account: more than one line is ambiguous, never the first one's.
    let mut lines = record.lines().filter(|l| !l.is_empty());
    let record = lines.next()?;
    if lines.next().is_some() {
        return None;
    }
    let fields: Vec<&str> = record.split(':').collect();
    // /etc/passwd and getent: exactly name:passwd:uid:gid:gecos:home:shell. macOS `id -P`:
    // master.passwd's ten, whose comment field Apple prints verbatim, colons and all, so the home
    // is read from the end. The uid must be this account's and the gid a number; any other shape
    // is malformed, never a home.
    let numeric = |f: &str| !f.is_empty() && f.bytes().all(|b| b.is_ascii_digit());
    let well_formed =
        (if macos { fields.len() >= 10 } else { fields.len() == 7 }) && fields[2] == uid && numeric(fields[3]);
    let home = fields[fields.len() - 2];
    (well_formed && home.starts_with('/')).then(|| PathBuf::from(home))
}

/// The nearest of `cwd` and its ancestors that holds a `.broomva/` or `.control/` folder. A home
/// ends the search: no project is above or at it. A folder whose `.broomva` is a machine root is
/// passed over and the search goes on, so a workspace above it is still found.
pub fn project_root(cwd: &Path, bounds: &Bounds) -> Option<PathBuf> {
    // A home that could not be read cannot be told from a project: find none (fail closed).
    if bounds.lookup_error.is_some() {
        return None;
    }
    let cwd = std::path::absolute(cwd).ok()?;
    for dir in cwd.ancestors() {
        if bounds.is_home(dir) {
            return None;
        }
        if bounds.holds_machine_root(dir) {
            continue;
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
    use super::{Bounds, effective_home_from, project_root};

    #[test]
    fn an_unset_or_empty_home_is_the_accounts_home() {
        let account = std::env::home_dir();
        assert!(account.is_some());
        assert_eq!(effective_home_from(None), account);
        assert_eq!(effective_home_from(Some("".into())), account);
        assert_eq!(effective_home_from(Some("/x".into())), Some("/x".into()));
    }

    fn bounds(home: &std::path::Path, machine_root: &std::path::Path) -> Bounds {
        Bounds { homes: vec![home.to_path_buf()], machine_roots: vec![machine_root.to_path_buf()], lookup_error: None }
    }

    #[test]
    fn the_nearest_marked_folder_below_home_is_the_project() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let project = home.join("code/app");
        std::fs::create_dir_all(project.join("src/x")).unwrap();
        std::fs::create_dir_all(home.join(".broomva")).unwrap();
        let b = bounds(&home, &home.join(".broomva"));
        // Home's own `.broomva` (the machine root) is never a project.
        assert_eq!(project_root(&project.join("src/x"), &b), None);
        // Home ends the search: a marked folder above it is never reached.
        std::fs::create_dir_all(tmp.path().join(".control")).unwrap();
        assert_eq!(project_root(&project.join("src/x"), &b), None);
        std::fs::create_dir_all(project.join(".control")).unwrap();
        assert_eq!(project_root(&project.join("src/x"), &b), Some(project.clone()));
        std::fs::create_dir_all(project.join("src/.broomva")).unwrap();
        assert_eq!(project_root(&project.join("src/x"), &b), Some(project.join("src")));
    }

    #[test]
    fn a_machine_root_is_passed_over_and_a_workspace_above_it_is_found() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let project = home.join("project");
        let machine = project.join("tmp/.broomva");
        std::fs::create_dir_all(machine.join("ledger")).unwrap();
        std::fs::create_dir_all(project.join("tmp/task")).unwrap();
        let b = bounds(&home, &machine);
        assert_eq!(project_root(&project.join("tmp/task"), &b), None);
        std::fs::create_dir_all(project.join(".control")).unwrap();
        assert_eq!(project_root(&project.join("tmp/task"), &b), Some(project.clone()));
        // By identity: a machine root that does not exist yet, and one reached through a symlink.
        assert!(b.holds_machine_root(&project.join("tmp")));
        let fresh = bounds(&home, &project.join("new/.broomva"));
        assert!(fresh.holds_machine_root(&project.join("new")));
        std::os::unix::fs::symlink(project.join("tmp"), tmp.path().join("alias")).unwrap();
        assert!(b.holds_machine_root(&tmp.path().join("alias")));
    }

    #[test]
    fn the_account_home_is_read_from_the_password_database_and_bounds_hold_it() {
        // Whatever HOME says in this process, the account has a home there (macOS and Linux CI).
        // A host whose account has no readable entry (some containers) cannot run this check.
        let Ok(Some(home)) = super::account_home() else {
            eprintln!("skipped: this host's account has no readable password entry");
            return;
        };
        assert!(home.is_absolute());
        let b = Bounds::of_this_process();
        assert!(b.is_home(&home), "{b:?}");
        assert!(b.holds_machine_root(&home), "{b:?}");
    }

    #[test]
    fn a_moved_home_keeps_the_accounts_home_and_machine_root() {
        let b = Bounds::from_homes(Some("/ci/home".into()), Ok(Some("/Users/me".into())), None);
        assert!(b.is_home(std::path::Path::new("/Users/me")) && b.is_home(std::path::Path::new("/ci/home")));
        assert!(b.holds_machine_root(std::path::Path::new("/Users/me")));
        assert!(b.lookup_error.is_none());
        let failed = Bounds::from_homes(Some("/ci/home".into()), Err("no database".into()), None);
        assert_eq!(failed.lookup_error.as_deref(), Some("no database"));
        let unknown = Bounds::from_homes(Some("/ci/home".into()), Ok(None), None);
        assert!(unknown.lookup_error.is_some(), "an account with no known home must stop init");
    }

    #[test]
    fn a_password_record_gives_a_home_only_in_its_own_shape() {
        let home = |r: &str, macos: bool| super::passwd_home(r, macos, "501");
        assert_eq!(home("me:x:501:20:Me, Room 3:/home/me:/bin/sh\n", false), Some("/home/me".into()));
        // Six fields (a record missing one), or eight: malformed, never a home.
        assert_eq!(home("me:x:501:20:/srv/other:/bin/sh", false), None);
        assert_eq!(home("me:x:501:20:a:b:/home/me:/bin/sh", false), None);
        assert_eq!(home("me:x:501:20::relative:/bin/sh", false), None);
        // Another account's uid, a uid or gid that is not a number, or two records: not a home.
        assert_eq!(home("me:x:502:20::/home/me:/bin/sh", false), None);
        assert_eq!(home("me:x:invalid:invalid::/srv/other:/bin/sh", false), None);
        assert_eq!(home("me:x:501:staff::/home/me:/bin/sh", false), None);
        assert_eq!(home("me:x:501:20::/home/me:/bin/sh\nme:x:501:20::/srv/other:/bin/sh\n", false), None);
        // macOS prints the comment verbatim, colons included: the home is read from the end.
        let macos = "me:********:501:20::0:0:Me: the owner:/Users/me:/bin/zsh\n";
        assert_eq!(home(macos, true), Some("/Users/me".into()));
        assert_eq!(home("me:*:501:20:/Users/me:/bin/zsh", true), None);
    }

    #[test]
    fn a_home_that_cannot_be_read_finds_no_project() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(tmp.path().join("p/.control")).unwrap();
        let unknown = Bounds { lookup_error: Some("no database".into()), ..Bounds::default() };
        assert_eq!(project_root(&tmp.path().join("p"), &unknown), None);
        assert_eq!(project_root(&tmp.path().join("p"), &Bounds::default()), Some(tmp.path().join("p")));
    }

    #[test]
    fn a_symlink_is_followed_before_the_parent_step() {
        // P/.broomva exists; P/link -> Q/child; the machine root names P/link/../.broomva, which
        // is Q/.broomva on disk (absent), never P's.
        let tmp = tempfile::tempdir().unwrap();
        let (p, q) = (tmp.path().join("P"), tmp.path().join("Q"));
        std::fs::create_dir_all(p.join(".broomva")).unwrap();
        std::fs::create_dir_all(q.join("child")).unwrap();
        std::os::unix::fs::symlink(q.join("child"), p.join("link")).unwrap();
        std::os::unix::fs::symlink(p.join("link/../.broomva"), tmp.path().join("root")).unwrap();
        let b = Bounds { machine_roots: vec![tmp.path().join("root")], ..Bounds::default() };
        assert!(!b.holds_machine_root(&p), "P was taken for the machine root by its text");
        assert!(b.holds_machine_root(&q));
    }

    #[test]
    fn a_dangling_symlink_and_an_existing_alias_are_the_place_they_name() {
        let tmp = tempfile::tempdir().unwrap();
        let project = tmp.path().join("project");
        std::fs::create_dir_all(&project).unwrap();
        // A symlink to the project's .broomva before it exists.
        std::os::unix::fs::symlink(project.join(".broomva"), tmp.path().join("link")).unwrap();
        let b = Bounds { machine_roots: vec![tmp.path().join("link")], ..Bounds::default() };
        assert!(b.holds_machine_root(&project));
        // `..` after a symlink is resolved on disk, not by the text.
        std::fs::create_dir_all(project.join("child")).unwrap();
        std::os::unix::fs::symlink(project.join("child"), tmp.path().join("to-child")).unwrap();
        std::fs::create_dir_all(project.join(".broomva")).unwrap();
        let b = Bounds { machine_roots: vec![project.join(".broomva")], ..Bounds::default() };
        assert!(b.holds_machine_root(&tmp.path().join("to-child/..")));
    }
}
