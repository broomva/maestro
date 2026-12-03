//! `maestro init`: the folders Maestro reads, in a project and on this machine (BRO-4317).
//!
//! A machine outside the Broomva workspace has none of them, so every section of a snapshot is
//! unread. `init` creates the empty folders and nothing else: no ledger, no ask, no initiative,
//! no loop. Each workspace folder gets a `.gitkeep`, so it can be committed while it is empty and a
//! read at `origin/main` finds it. A folder that exists, at its new place or its legacy one, is
//! left as it is, so running it twice changes nothing.

use anyhow::{Result, bail};
use maestro_store::Paths;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::process::Command;

/// The workspace folders a snapshot reads, by their registry names.
pub const WORKSPACE_NAMES: [&str; 3] = ["asks", "initiatives", "loops"];

/// The project `init` sets up: `--workspace`, else the project a snapshot would find from `cwd`
/// (so a marked subproject is the one set up), else the git checkout around `cwd`, else `cwd`.
pub fn target(flag: Option<&Path>, cwd: &Path, home: Option<&Path>) -> PathBuf {
    if let Some(dir) = flag {
        return dir.to_path_buf();
    }
    if let Some(project) = maestro_store::paths::project_root(cwd, home) {
        return project;
    }
    Command::new("git")
        .arg("-C")
        .arg(cwd)
        .args(["rev-parse", "--show-toplevel"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .and_then(|o| {
            let mut bytes = o.stdout;
            while bytes.last().is_some_and(|b| *b == b'\n' || *b == b'\r') {
                bytes.pop();
            }
            path_from_bytes(bytes)
        })
        .unwrap_or_else(|| cwd.to_path_buf())
}

/// git's path bytes as a path: kept byte for byte on Unix, and only when UTF-8 elsewhere.
fn path_from_bytes(bytes: Vec<u8>) -> Option<PathBuf> {
    if bytes.is_empty() {
        return None;
    }
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStringExt as _;
        Some(PathBuf::from(std::ffi::OsString::from_vec(bytes)))
    }
    #[cfg(not(unix))]
    {
        String::from_utf8(bytes).ok().map(PathBuf::from)
    }
}

fn same(a: &Path, b: &Path) -> bool {
    a == b || matches!((a.canonicalize(), b.canonicalize()), (Ok(x), Ok(y)) if x == y)
}

/// Whether `path` exists, refusing anything but a real folder: a symlink there would put the
/// folders in another tree (whose ledgers the registry would then refuse to read through it).
fn folder(path: &Path) -> Result<bool> {
    match std::fs::symlink_metadata(path) {
        Ok(m) if m.file_type().is_symlink() => {
            bail!("{} is a symlink: init writes only into real folders", path.display())
        }
        Ok(m) if !m.is_dir() => bail!("{} is not a folder", path.display()),
        Ok(_) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => bail!("{}: {e}", path.display()),
    }
}

/// Create what is missing under `root` and the machine's work root. Every workspace entry is
/// checked before anything is written. Returns one row per folder.
pub fn run(root: &Path, paths: &Paths, home: Option<&Path>) -> Result<Value> {
    if !root.is_dir() {
        bail!("{} is not a folder", root.display());
    }
    if let Some(home) = home
        && same(root, home)
    {
        bail!("the workspace cannot be $HOME ({}): run `maestro init` inside a project folder", root.display());
    }
    let current_dir = root.join(maestro_store::broomva_paths::REPO_DIR);
    let legacy_dir = root.join(maestro_store::broomva_paths::REPO_LEGACY_DIR);
    let has_current = folder(&current_dir)?;
    let has_legacy = folder(&legacy_dir)?;
    let mut plan = Vec::new();
    for name in WORKSPACE_NAMES {
        let current = Path::new(maestro_store::broomva_paths::REPO_DIR).join(name);
        let legacy = Path::new(maestro_store::broomva_paths::REPO_LEGACY_DIR).join(name);
        let row = if has_current && folder(&root.join(&current))? {
            (name, current, "kept")
        } else if has_legacy && folder(&root.join(&legacy))? {
            (name, legacy, "kept")
        } else {
            (name, current, "created")
        };
        plan.push(row);
    }
    let mut rows = Vec::new();
    for (name, rel, state) in plan {
        if state == "created" {
            if !folder(&current_dir)? {
                std::fs::create_dir(&current_dir)?;
            }
            let dir = root.join(&rel);
            std::fs::create_dir(&dir)?;
            std::fs::OpenOptions::new().write(true).create_new(true).open(dir.join(".gitkeep"))?;
        }
        rows.push(json!({ "name": name, "path": rel.display().to_string(), "state": state }));
    }
    let work = &paths.work_root;
    let state = if work.exists() {
        "kept"
    } else {
        std::fs::create_dir_all(work)?;
        "created"
    };
    rows.push(json!({ "name": "work", "path": work.display().to_string(), "state": state }));
    Ok(json!({ "workspace": root.display().to_string(), "folders": rows }))
}
/// The human form of [`run`]'s result, with what to do next.
pub fn print(v: &Value) {
    println!("Maestro init  {}", v["workspace"].as_str().unwrap_or(""));
    for row in v["folders"].as_array().into_iter().flatten() {
        println!("  {:<8} {}", row["state"].as_str().unwrap_or(""), row["path"].as_str().unwrap_or(""));
    }
    println!();
    println!("Next:");
    println!("  maestro snapshot                 read this project (from any folder inside it)");
    println!("  claude mcp add maestro -- maestro mcp");
    println!("                                   serve it to Claude Code, from this project");
    println!("  git add .broomva && git commit   reads default to origin/main once the project has one");
}
