//! `maestro init`: the folders Maestro reads, in a project and on this machine (BRO-4317).
//!
//! A machine outside the Broomva workspace has none of them, so every section of a snapshot is
//! unread. `init` creates the empty folders and nothing else: no ledger, no ask, no initiative,
//! no loop. Each workspace folder gets a `.gitkeep`, so it can be committed while it is empty and a
//! read at `origin/main` finds it. A folder that exists, at its new place or its legacy one, is
//! left as it is, so running it twice changes nothing.

use anyhow::{Result, bail};
use maestro_store::Paths;
use maestro_store::paths::Bounds;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

/// The workspace folders a snapshot reads, by their registry names.
pub const WORKSPACE_NAMES: [&str; 3] = ["asks", "initiatives", "loops"];

/// The project `init` sets up: `--workspace`, else the project a snapshot would find from `cwd`
/// (so a marked subproject is the one set up), else the git checkout around `cwd`, else `cwd`.
pub fn target(flag: Option<&Path>, cwd: &Path, bounds: &Bounds) -> PathBuf {
    if let Some(dir) = flag {
        return dir.to_path_buf();
    }
    if let Some(project) = maestro_store::paths::project_root(cwd, bounds) {
        return project;
    }
    maestro_store::tree::show_toplevel(cwd).and_then(path_from_bytes).unwrap_or_else(|| cwd.to_path_buf())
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
pub fn run(root: &Path, paths: &Paths, bounds: &Bounds) -> Result<Value> {
    if !root.is_dir() {
        bail!("{} is not a folder", root.display());
    }
    if let Some(reason) = &bounds.lookup_error {
        bail!("cannot tell this account's home from a project ({reason}), so init writes nothing");
    }
    // Checked and written as one resolved folder: `link/..` is where the link's target sits.
    let root = &root.canonicalize()?;
    if bounds.is_home(root) {
        bail!("the workspace cannot be $HOME ({}): run `maestro init` inside a project folder", root.display());
    }
    if bounds.holds_machine_root(root) {
        bail!(
            "{}/.broomva is a machine root, not a workspace: run `maestro init` inside a project folder",
            root.display()
        );
    }
    let current_dir = root.join(maestro_store::broomva_paths::REPO_DIR);
    let legacy_dir = root.join(maestro_store::broomva_paths::REPO_LEGACY_DIR);
    let has_current = folder(&current_dir)?;
    let has_legacy = folder(&legacy_dir)?;
    let mut plan = Vec::new();
    for name in WORKSPACE_NAMES {
        // Every place the registry reads `name` from, new first; each is checked before any write.
        let rels = maestro_store::broomva_paths::repo_rels(name).map_err(|e| anyhow::anyhow!("{e}"))?;
        let mut found = Vec::new();
        for rel in &rels {
            let parent = if rel.starts_with(maestro_store::broomva_paths::REPO_DIR) { has_current } else { has_legacy };
            if parent && folder(&root.join(rel))? {
                found.push(rel.clone());
            }
        }
        let row = match found.as_slice() {
            [] => (name, PathBuf::from(&rels[0]), "created"),
            [one] => (name, PathBuf::from(one), "kept"),
            _ => bail!("both {} exist: the registry reads neither until one is removed", found.join(" and ")),
        };
        plan.push(row);
    }
    // Everything this run creates, so a machine-root alias found after any step takes it all back.
    let mut made: Vec<PathBuf> = Vec::new();
    let mut rows = Vec::new();
    for (name, rel, state) in plan {
        if state == "created" {
            if !folder(&current_dir)? {
                std::fs::create_dir(&current_dir)?;
                made.push(current_dir.clone());
                recheck(root, bounds, &made)?;
            }
            let dir = root.join(&rel);
            std::fs::create_dir(&dir)?;
            made.push(dir.clone());
            recheck(root, bounds, &made)?;
            let keep = dir.join(".gitkeep");
            std::fs::OpenOptions::new().write(true).create_new(true).open(&keep)?;
            made.push(keep);
            recheck(root, bounds, &made)?;
        }
        rows.push(json!({ "name": name, "path": rel.display().to_string(), "state": state }));
    }
    let work = &paths.work_root;
    let state = if work.exists() {
        "kept"
    } else {
        // Each folder this creates is recorded and checked as the others are: a work root inside
        // the project's .broomva can be what makes an alias of a machine root resolve.
        // One folder at a time, outermost first, each recorded and checked before the next, so a
        // failure part way leaves nothing it made unrecorded.
        let work = std::path::absolute(work)?;
        let mut missing = Vec::new();
        let mut at = work.as_path();
        while std::fs::symlink_metadata(at).is_err() {
            missing.push(at.to_path_buf());
            match at.parent() {
                Some(parent) if !parent.as_os_str().is_empty() => at = parent,
                _ => break,
            }
        }
        for dir in missing.into_iter().rev() {
            if let Err(e) = std::fs::create_dir(&dir) {
                recheck(root, bounds, &made)?;
                return Err(e.into());
            }
            made.push(dir);
            recheck(root, bounds, &made)?;
        }
        "created"
    };
    rows.push(json!({ "name": "work", "path": work.display().to_string(), "state": state }));
    Ok(json!({ "workspace": root.display().to_string(), "folders": rows }))
}
/// Refuses, after taking back everything in `made` (newest first), when `root`'s `.broomva` has
/// turned out to be a machine root: an alias (a symlink that resolved, a case alias) can name it
/// only once something init created exists. Checked after every entry init creates.
fn recheck(root: &Path, bounds: &Bounds, made: &[PathBuf]) -> Result<()> {
    if !bounds.holds_machine_root(root) {
        return Ok(());
    }
    let mut undo = String::new();
    for path in made.iter().rev() {
        let removed = if path.is_dir() { std::fs::remove_dir(path) } else { std::fs::remove_file(path) };
        if let Err(e) = removed {
            undo.push_str(&format!(" ({} could not be removed: {e})", path.display()));
        }
    }
    bail!(
        "{}/.broomva is a machine root, not a workspace{undo}: run `maestro init` inside a project folder",
        root.display()
    )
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_home_that_cannot_be_read_writes_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let project = tmp.path().join("project");
        std::fs::create_dir_all(&project).unwrap();
        let paths = Paths::under(tmp.path());
        let bounds = Bounds { lookup_error: Some("no password database".into()), ..Bounds::default() };
        let err = run(&project, &paths, &bounds).unwrap_err().to_string();
        assert!(err.contains("no password database"), "{err}");
        assert!(!project.join(maestro_store::broomva_paths::REPO_DIR).exists());
        assert!(!paths.work_root.exists());
        // With the home known, the same call sets the project up.
        run(&project, &paths, &Bounds::default()).unwrap();
        assert!(project.join(maestro_store::broomva_paths::REPO_DIR).join("asks/.gitkeep").is_file());
    }
}
