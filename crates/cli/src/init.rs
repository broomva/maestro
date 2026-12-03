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

/// The project `init` sets up: `--workspace`, else the git checkout around `cwd`, else `cwd`.
pub fn target(flag: Option<&Path>, cwd: &Path) -> PathBuf {
    if let Some(dir) = flag {
        return dir.to_path_buf();
    }
    Command::new("git")
        .arg("-C")
        .arg(cwd)
        .args(["rev-parse", "--show-toplevel"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| PathBuf::from(String::from_utf8_lossy(&o.stdout).trim()))
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| cwd.to_path_buf())
}

fn same(a: &Path, b: &Path) -> bool {
    a == b || matches!((a.canonicalize(), b.canonicalize()), (Ok(x), Ok(y)) if x == y)
}

/// Create what is missing under `root` and the machine's work root. Returns one row per folder.
pub fn run(root: &Path, paths: &Paths) -> Result<Value> {
    if !root.is_dir() {
        bail!("{} is not a folder", root.display());
    }
    if let Some(home) = std::env::var_os("HOME").filter(|h| !h.is_empty())
        && same(root, Path::new(&home))
    {
        bail!("the workspace cannot be $HOME ({}): run `maestro init` inside a project folder", root.display());
    }
    let mut rows = Vec::new();
    for name in WORKSPACE_NAMES {
        let legacy = Path::new(maestro_store::broomva_paths::REPO_LEGACY_DIR).join(name);
        let current = Path::new(maestro_store::broomva_paths::REPO_DIR).join(name);
        let (rel, state) = if root.join(&current).exists() {
            (current, "kept")
        } else if root.join(&legacy).exists() {
            (legacy, "kept")
        } else {
            let dir = root.join(&current);
            std::fs::create_dir_all(&dir)?;
            std::fs::OpenOptions::new().write(true).create_new(true).open(dir.join(".gitkeep"))?;
            (current, "created")
        };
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
