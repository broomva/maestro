//! Maestro on a machine outside the Broomva workspace (BRO-4317): with no workspace variable and
//! no `~/broomva`, it reads the project the current folder sits in (one holding the registry's
//! workspace folder, new or legacy), says how to set one up when there is none, and `maestro init` creates the folders
//! it reads. Where a variable or the default names the workspace, nothing changes.

use maestro_store::broomva_paths::{REPO_DIR, REPO_LEGACY_DIR};
use serde_json::Value;
use std::path::Path;
use std::process::Command;

/// The binary in `cwd` with a clean environment: HOME is `home`, no workspace or tree variable.
fn maestro(home: &Path, cwd: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_maestro"));
    cmd.env_clear().env("PATH", std::env::var_os("PATH").unwrap_or_default()).env("HOME", home).current_dir(cwd);
    cmd
}

fn out(cmd: &mut Command) -> String {
    let o = cmd.output().unwrap();
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    String::from_utf8(o.stdout).unwrap()
}

fn json(cmd: &mut Command) -> Value {
    serde_json::from_str(&out(cmd.arg("--json"))).unwrap()
}

fn git(dir: &Path, args: &[&str]) {
    let o = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["-c", "user.name=t", "-c", "user.email=t@localhost", "-c", "core.hooksPath=/dev/null"])
        .args(args)
        .output()
        .unwrap();
    assert!(o.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&o.stderr));
}

const ASK: &str = "asks:\n  - id: pick-db\n    title: Which database?\n    blocking: true\n";

struct Machine {
    _tmp: tempfile::TempDir,
    home: std::path::PathBuf,
    project: std::path::PathBuf,
}

/// An empty home and a git project with nothing of Maestro's in it.
fn machine() -> Machine {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let project = tmp.path().join("project");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(project.join("src/deep")).unwrap();
    git(&project, &["init", "-q"]);
    Machine { _tmp: tmp, home, project }
}

#[test]
fn a_machine_with_no_workspace_says_how_to_set_one_up() {
    let m = machine();
    let text = out(maestro(&m.home, &m.project).arg("snapshot"));
    assert!(text.contains("No workspace found"), "{text}");
    assert!(text.contains("maestro init"), "{text}");
    // Unread is not empty: every section still says it was not read.
    let v = json(maestro(&m.home, &m.project).arg("snapshot"));
    assert!(v["asks"]["data"].is_null(), "{v}");
    assert_eq!(v["workspace"], m.home.join("broomva").display().to_string());
}

#[test]
fn init_creates_the_folders_and_the_project_reads_from_any_folder_inside_it() {
    let m = machine();
    let v = json(maestro(&m.home, &m.project.join("src")).arg("init"));
    let states: Vec<_> = v["folders"].as_array().unwrap().iter().map(|r| r["state"].as_str().unwrap()).collect();
    assert_eq!(states, ["created"; 4], "{v}");
    for name in ["asks", "initiatives", "loops"] {
        assert!(m.project.join(REPO_DIR).join(name).join(".gitkeep").is_file(), "{name}");
    }
    assert!(m.home.join(".broomva/work").is_dir());
    // Twice changes nothing.
    let again = json(maestro(&m.home, &m.project).arg("init"));
    let states: Vec<_> = again["folders"].as_array().unwrap().iter().map(|r| r["state"].as_str().unwrap()).collect();
    assert_eq!(states, ["kept"; 4], "{again}");

    std::fs::write(m.project.join(REPO_DIR).join("asks/a.yaml"), ASK).unwrap();
    let deep = m.project.join("src/deep");
    let v = json(maestro(&m.home, &deep).arg("snapshot"));
    // No origin/main yet: the working tree, asks included, is what the project has.
    assert_eq!(v["tree"], "worktree", "{v}");
    assert_eq!(v["asks"]["data"]["open_blocking"], 1, "{v}");
    assert!(
        v["initiatives"]["errors"].as_array().is_none_or(Vec::is_empty) && !v["initiatives"]["data"].is_null(),
        "{v}"
    );
    assert!(v["work"]["errors"].as_array().is_none_or(Vec::is_empty) && !v["work"]["data"].is_null(), "{v}");
    let text = out(maestro(&m.home, &deep).arg("snapshot"));
    assert!(text.contains("(this project: no workspace is configured)"), "{text}");
    assert!(!text.contains("Run `maestro init`"), "{text}");
}

#[test]
fn a_bootstrapped_project_is_found_and_told_to_init() {
    let m = machine();
    std::fs::create_dir_all(m.project.join(REPO_LEGACY_DIR)).unwrap();
    std::fs::write(m.project.join(REPO_LEGACY_DIR).join("policy.yaml"), "x: 1\n").unwrap();
    let text = out(maestro(&m.home, &m.project).arg("snapshot"));
    assert!(text.contains("this project"), "{text}");
    assert!(text.contains("Run `maestro init`"), "{text}");
}

#[test]
fn a_project_with_origin_main_is_read_there_and_an_explicit_tree_is_kept() {
    let m = machine();
    out(maestro(&m.home, &m.project).arg("init"));
    std::fs::write(m.project.join(REPO_DIR).join("asks/a.yaml"), ASK).unwrap();
    // An explicit tree is honoured even where it does not resolve.
    let v = json(maestro(&m.home, &m.project).args(["--tree", "origin/main", "snapshot"]));
    assert!(v["asks"]["data"].is_null(), "{v}");
    git(&m.project, &["add", "-A"]);
    git(&m.project, &["commit", "-qm", "init"]);
    let remote = m.project.parent().unwrap().join("remote.git");
    git(m.project.parent().unwrap(), &["init", "-q", "--bare", remote.to_str().unwrap()]);
    git(&m.project, &["remote", "add", "origin", remote.to_str().unwrap()]);
    git(&m.project, &["push", "-q", "origin", "HEAD:main"]);
    git(&m.project, &["fetch", "-q", "origin"]);
    // An ask only in the working tree is not on main, so it is not read.
    std::fs::write(m.project.join(REPO_DIR).join("asks/b.yaml"), ASK.replace("pick-db", "other")).unwrap();
    let v = json(maestro(&m.home, &m.project).arg("snapshot"));
    assert!(v["tree"].as_str().unwrap().starts_with("git:origin/main@"), "{v}");
    assert_eq!(v["asks"]["data"]["open"], 1, "{v}");
}

#[test]
fn a_configured_workspace_wins_over_the_project() {
    let m = machine();
    out(maestro(&m.home, &m.project).arg("init"));
    std::fs::write(m.project.join(REPO_DIR).join("asks/a.yaml"), ASK).unwrap();
    // The registry's default exists: it is read, as on the owner's machine, not the project.
    let default = m.home.join("broomva");
    std::fs::create_dir_all(&default).unwrap();
    let v = json(maestro(&m.home, &m.project).arg("snapshot"));
    assert_eq!(v["workspace"], default.display().to_string(), "{v}");
    assert!(v["tree"].as_str().unwrap().starts_with("git:origin/main"), "{v}");
    // So is a workspace variable, even where its folder does not exist.
    std::fs::remove_dir(&default).unwrap();
    let elsewhere = m.home.parent().unwrap().join("elsewhere");
    let v = json(maestro(&m.home, &m.project).env("BROOMVA_WORKSPACE", &elsewhere).arg("snapshot"));
    assert_eq!(v["workspace"], elsewhere.display().to_string(), "{v}");
}

#[test]
fn home_is_never_a_project() {
    let m = machine();
    // `~/.broomva` is the machine root: a folder in home with no project of its own finds none.
    std::fs::create_dir_all(m.home.join(".broomva/work")).unwrap();
    let inside = m.home.join("notes");
    std::fs::create_dir_all(&inside).unwrap();
    let text = out(maestro(&m.home, &inside).arg("snapshot"));
    assert!(text.contains("No workspace found"), "{text}");
    let o = maestro(&m.home, &m.home).arg("init").output().unwrap();
    assert!(!o.status.success());
    assert!(String::from_utf8_lossy(&o.stderr).contains("cannot be $HOME"));
}

#[test]
fn the_mcp_server_tells_an_agent_how_to_set_up() {
    use std::io::Write as _;
    let m = machine();
    let mut child = maestro(&m.home, &m.project)
        .arg("mcp")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let init = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"t","version":"0"}}}"#;
    let mut stdin = child.stdin.take().unwrap();
    writeln!(stdin, "{init}").unwrap();
    let mut line = String::new();
    std::io::BufRead::read_line(&mut std::io::BufReader::new(child.stdout.take().unwrap()), &mut line).unwrap();
    drop(stdin);
    let _ = child.kill();
    let _ = child.wait();
    let v: Value = serde_json::from_str(&line).unwrap();
    let instructions = v["result"]["instructions"].as_str().unwrap();
    assert!(instructions.contains("No workspace is set up here"), "{instructions}");
    assert!(instructions.contains("maestro init"), "{instructions}");
}

#[test]
fn a_configured_checkout_without_origin_main_still_reads_asks_from_main() {
    let m = machine();
    out(maestro(&m.home, &m.project).arg("init"));
    std::fs::write(m.project.join(REPO_DIR).join("asks/a.yaml"), ASK).unwrap();
    // The home rule holds for a configured workspace: its asks are read at origin/main, even
    // when the rest is read from the working tree, so with no origin/main they are unread.
    let v =
        json(maestro(&m.home, &m.home).env("BROOMVA_WORKSPACE", &m.project).args(["--tree", "worktree", "snapshot"]));
    assert!(v["asks"]["data"].is_null(), "{v}");
    assert!(!v["initiatives"]["data"].is_null(), "{v}");
}

#[test]
fn init_refuses_a_symlinked_workspace_folder_and_writes_nothing() {
    let m = machine();
    let elsewhere = m.project.parent().unwrap().join("elsewhere");
    std::fs::create_dir_all(&elsewhere).unwrap();
    std::os::unix::fs::symlink(&elsewhere, m.project.join(REPO_DIR)).unwrap();
    let o = maestro(&m.home, &m.project).args(["--workspace", m.project.to_str().unwrap(), "init"]).output().unwrap();
    assert!(!o.status.success());
    assert!(String::from_utf8_lossy(&o.stderr).contains("is a symlink"), "{}", String::from_utf8_lossy(&o.stderr));
    assert_eq!(std::fs::read_dir(&elsewhere).unwrap().count(), 0);
    assert!(!m.home.join(".broomva").exists(), "nothing is written before every entry is checked");
}

#[test]
fn init_sets_up_the_marked_subproject_not_the_outer_checkout() {
    let m = machine();
    let sub = m.project.join("src");
    std::fs::create_dir_all(sub.join(REPO_DIR)).unwrap();
    let v = json(maestro(&m.home, &sub.join("deep")).arg("init"));
    assert_eq!(
        std::path::Path::new(v["workspace"].as_str().unwrap()).canonicalize().unwrap(),
        sub.canonicalize().unwrap()
    );
    assert!(sub.join(REPO_DIR).join("asks/.gitkeep").is_file());
    assert!(!m.project.join(REPO_DIR).exists());
}

#[test]
fn a_ref_git_cannot_read_is_an_error_not_a_working_tree() {
    let m = machine();
    out(maestro(&m.home, &m.project).arg("init"));
    std::fs::write(m.project.join(REPO_DIR).join("asks/a.yaml"), ASK).unwrap();
    git(&m.project, &["add", "-A"]);
    git(&m.project, &["commit", "-qm", "init"]);
    std::fs::create_dir_all(m.project.join(".git/refs/remotes/origin")).unwrap();
    std::fs::write(m.project.join(".git/refs/remotes/origin/main"), "garbage\n").unwrap();
    let v = json(maestro(&m.home, &m.project).arg("snapshot"));
    assert!(v["tree"].as_str().unwrap().starts_with("git:origin/main"), "{v}");
    assert!(v["asks"]["data"].is_null(), "{v}");
    // It says why it could not choose the working tree.
    assert!(v["asks"]["errors"].to_string().contains("whether origin/main exists is unknown"), "{v}");
}

#[test]
fn a_running_server_follows_the_projects_first_fetch() {
    use std::io::{BufRead as _, Write as _};
    let m = machine();
    out(maestro(&m.home, &m.project).arg("init"));
    std::fs::write(m.project.join(REPO_DIR).join("asks/a.yaml"), ASK).unwrap();
    let mut child = maestro(&m.home, &m.project)
        .arg("mcp")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut lines = std::io::BufReader::new(child.stdout.take().unwrap()).lines();
    // A request (Some id) waits for its reply; a notification (None) does not.
    let mut send = |id: Option<u64>, body: &str| -> Value {
        writeln!(stdin, "{body}").unwrap();
        let Some(id) = id else { return Value::Null };
        loop {
            let v: Value = serde_json::from_str(&lines.next().unwrap().unwrap()).unwrap();
            if v["id"] == id {
                return v;
            }
        }
    };
    send(
        Some(1),
        r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"t","version":"0"}}}"#,
    );
    send(None, r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#);
    let tree = |v: Value| -> String {
        let text = v["result"]["content"][0]["text"].as_str().unwrap().to_string();
        serde_json::from_str::<Value>(&text).unwrap()["tree"].as_str().unwrap().to_string()
    };
    let call = r#"{"jsonrpc":"2.0","id":ID,"method":"tools/call","params":{"name":"maestro_snapshot","arguments":{}}}"#;
    assert_eq!(tree(send(Some(2), &call.replace("ID", "2"))), "worktree");
    git(&m.project, &["add", "-A"]);
    git(&m.project, &["commit", "-qm", "init"]);
    let remote = m.project.parent().unwrap().join("remote.git");
    git(m.project.parent().unwrap(), &["init", "-q", "--bare", remote.to_str().unwrap()]);
    git(&m.project, &["remote", "add", "origin", remote.to_str().unwrap()]);
    git(&m.project, &["push", "-q", "origin", "HEAD:main"]);
    git(&m.project, &["fetch", "-q", "origin"]);
    let after = tree(send(Some(3), &call.replace("ID", "3")));
    drop(stdin);
    let _ = child.kill();
    let _ = child.wait();
    assert!(after.starts_with("git:origin/main@"), "{after}");
}

#[test]
fn init_refuses_a_name_found_in_both_places_and_checks_each_one() {
    let m = machine();
    std::fs::create_dir_all(m.project.join(REPO_DIR).join("asks")).unwrap();
    std::fs::create_dir_all(m.project.join(REPO_LEGACY_DIR).join("asks")).unwrap();
    let o = maestro(&m.home, &m.project).arg("init").output().unwrap();
    assert!(!o.status.success());
    assert!(String::from_utf8_lossy(&o.stderr).contains("both"), "{}", String::from_utf8_lossy(&o.stderr));
    // A legacy entry that is a symlink is refused even beside a real new one.
    std::fs::remove_dir(m.project.join(REPO_LEGACY_DIR).join("asks")).unwrap();
    let elsewhere = m.project.parent().unwrap().join("elsewhere");
    std::fs::create_dir_all(&elsewhere).unwrap();
    std::os::unix::fs::symlink(&elsewhere, m.project.join(REPO_LEGACY_DIR).join("asks")).unwrap();
    let o = maestro(&m.home, &m.project).arg("init").output().unwrap();
    assert!(!o.status.success());
    assert!(String::from_utf8_lossy(&o.stderr).contains("is a symlink"), "{}", String::from_utf8_lossy(&o.stderr));
    assert!(!m.project.join(REPO_DIR).join("initiatives").exists(), "nothing is written before every entry is checked");
}

#[test]
fn a_legacy_loops_folder_is_not_where_loops_are_read() {
    let m = machine();
    std::fs::create_dir_all(m.project.join(REPO_LEGACY_DIR).join("loops")).unwrap();
    let v = json(maestro(&m.home, &m.project).arg("init"));
    let loops = v["folders"].as_array().unwrap().iter().find(|r| r["name"] == "loops").unwrap().clone();
    assert_eq!(loops["state"], "created", "{v}");
    assert!(m.project.join(REPO_DIR).join("loops/.gitkeep").is_file());
}

#[test]
fn init_finds_the_checkout_whatever_git_discovery_the_caller_set() {
    let m = machine();
    let deep = m.project.join("src/deep");
    // A caller's ceiling would stop git below the checkout; init runs git without it.
    let v = json(maestro(&m.home, &deep).env("GIT_CEILING_DIRECTORIES", m.project.join("src")).arg("init"));
    assert_eq!(
        std::path::Path::new(v["workspace"].as_str().unwrap()).canonicalize().unwrap(),
        m.project.canonicalize().unwrap()
    );
    assert!(!deep.join(REPO_DIR).exists());
}

#[test]
fn a_machine_root_is_never_set_up_and_a_workspace_above_it_is_found() {
    // The machine root sits above HOME, as when HOME is moved inside the account's own folder.
    let tmp = tempfile::tempdir().unwrap();
    let account = tmp.path().join("account");
    let machine = account.join(REPO_DIR);
    std::fs::create_dir_all(machine.join("ledger")).unwrap();
    let home = account.join(".cache/run/home");
    let project = account.join(".cache/run/project");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&project).unwrap();
    let with_root = |cwd: &std::path::Path| {
        let mut cmd = maestro(&home, cwd);
        cmd.env("BROOMVA_HOME", &machine);
        cmd
    };
    let text = out(with_root(&project).arg("snapshot"));
    assert!(text.contains("No workspace found"), "{text}");
    let o = with_root(&project).arg("init").output().unwrap();
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    assert!(project.join(REPO_DIR).join("asks/.gitkeep").is_file());
    assert!(!machine.join("asks").exists(), "the machine root got a workspace folder");
    let o = with_root(&project).args(["--workspace", account.to_str().unwrap(), "init"]).output().unwrap();
    assert!(!o.status.success());
    assert!(String::from_utf8_lossy(&o.stderr).contains("is a machine root"));
    // Passed over, not a stop: a workspace above the machine root's folder is still found.
    std::fs::create_dir_all(tmp.path().join(REPO_LEGACY_DIR)).unwrap();
    let v = json(with_root(&account.join(".cache")).arg("snapshot"));
    let found = std::path::Path::new(v["workspace"].as_str().unwrap()).canonicalize().unwrap();
    assert_eq!(found, tmp.path().canonicalize().unwrap(), "{v}");
}

#[test]
fn an_empty_configured_machine_root_is_never_set_up() {
    let m = machine();
    // BROOMVA_HOME names the project's .broomva before anything is in it.
    let o = maestro(&m.home, &m.project).env("BROOMVA_HOME", m.project.join(REPO_DIR)).arg("init").output().unwrap();
    assert!(!o.status.success());
    assert!(String::from_utf8_lossy(&o.stderr).contains("is a machine root"), "{}", String::from_utf8_lossy(&o.stderr));
    assert!(!m.project.join(REPO_DIR).exists());
}

#[test]
fn a_work_root_inside_the_project_keeps_it_a_project() {
    let m = machine();
    let work = m.project.join(REPO_DIR).join("work");
    let run = |args: &[&str]| {
        let mut cmd = maestro(&m.home, &m.project);
        cmd.env("MAESTRO_WORK_ROOT", &work).args(args);
        cmd
    };
    out(&mut run(&["init"]));
    assert!(work.is_dir());
    let v = json(&mut run(&["snapshot"]));
    assert!(std::path::Path::new(v["workspace"].as_str().unwrap()).ends_with("project"), "{v}");
    out(&mut run(&["init"]));
}

/// `maestro init` with BROOMVA_HOME set to `root` refuses and leaves `project` without .broomva.
fn refused_with_root(m: &Machine, root: &std::path::Path, workspace: &std::path::Path) {
    let o = maestro(&m.home, &m.project)
        .env("BROOMVA_HOME", root)
        .args(["--workspace", workspace.to_str().unwrap(), "init"])
        .output()
        .unwrap();
    assert!(!o.status.success(), "init accepted a machine root: {}", String::from_utf8_lossy(&o.stdout));
    assert!(String::from_utf8_lossy(&o.stderr).contains("is a machine root"), "{}", String::from_utf8_lossy(&o.stderr));
    assert!(!m.project.join(REPO_DIR).join("asks").exists(), "a workspace folder went into the machine root");
    // Whatever init made before it saw the machine root is taken back, .broomva included.
    assert!(!m.project.join(REPO_DIR).exists(), "init left a .broomva behind");
}

#[test]
fn init_checks_the_folder_it_writes_through_links_and_aliases() {
    let m = machine();
    let scratch = m.project.parent().unwrap();
    // `link/..` is the project (the link's target's parent), not the folder beside the link.
    std::fs::create_dir_all(m.project.join("child")).unwrap();
    std::os::unix::fs::symlink(m.project.join("child"), scratch.join("link")).unwrap();
    refused_with_root(&m, &m.project.join(REPO_DIR), &scratch.join("link/.."));
    // A machine root named through a symlink to the project's .broomva before it exists.
    std::os::unix::fs::symlink(m.project.join(REPO_DIR), scratch.join("root-link")).unwrap();
    refused_with_root(&m, &scratch.join("root-link"), &m.project);
    // A dangling symlink whose target only resolves once .broomva exists, and whose text a
    // textual `..` reads elsewhere: `l` goes three folders down, so `l/../../../.broomva` is the
    // project's .broomva on disk but two folders up by its text. The path walk follows `l`
    // before the `..`, so it is caught before anything is written.
    std::fs::create_dir_all(m.project.join("b/c/d")).unwrap();
    std::os::unix::fs::symlink(m.project.join("b/c/d"), m.project.join("l")).unwrap();
    std::os::unix::fs::symlink(m.project.join("l/../../../").join(REPO_DIR), scratch.join("deep-link")).unwrap();
    refused_with_root(&m, &scratch.join("deep-link"), &m.project);
    assert!(!m.project.join(REPO_DIR).exists(), "the .broomva init made was not taken back");
    // One that resolves only once a child exists (`.broomva/asks/..`): taken back to nothing.
    std::os::unix::fs::symlink(
        m.project.join("l/../../../").join(REPO_DIR).join("asks/.."),
        scratch.join("child-link"),
    )
    .unwrap();
    refused_with_root(&m, &scratch.join("child-link"), &m.project);
    assert!(!m.project.join(REPO_DIR).exists(), "init left entries in a machine root");
    // A case alias, on a volume that folds case (macOS by default).
    let probe = scratch.join("CaseProbe");
    std::fs::create_dir_all(&probe).unwrap();
    if scratch.join("caseprobe").exists() {
        refused_with_root(&m, &m.project.join(REPO_DIR.to_uppercase()), &m.project);
    }
}

#[test]
fn a_configured_machine_root_that_already_holds_the_folders_is_refused() {
    let m = machine();
    let root = m.project.join(REPO_DIR);
    for name in ["asks", "initiatives", "loops"] {
        std::fs::create_dir_all(root.join(name)).unwrap();
    }
    let work = m.home.join(".local/share/maestro/work");
    std::fs::create_dir_all(&work).unwrap();
    // Every row (including work) would be "kept": only the check before any write can refuse it.
    let o = maestro(&m.home, &m.project)
        .env("BROOMVA_HOME", &root)
        .env("MAESTRO_WORK_ROOT", &work)
        .arg("init")
        .output()
        .unwrap();
    assert!(!o.status.success());
    assert!(String::from_utf8_lossy(&o.stderr).contains("is a machine root"), "{}", String::from_utf8_lossy(&o.stderr));
}

#[test]
fn the_machine_root_itself_is_never_set_up() {
    let m = machine();
    // BROOMVA_HOME names the project folder itself, not its .broomva.
    let o = maestro(&m.home, &m.project).env("BROOMVA_HOME", &m.project).arg("init").output().unwrap();
    assert!(!o.status.success());
    assert!(String::from_utf8_lossy(&o.stderr).contains("is a machine root"), "{}", String::from_utf8_lossy(&o.stderr));
    assert!(!m.project.join(REPO_DIR).exists());
}

#[test]
fn a_machine_root_that_cannot_be_read_stops_init() {
    use std::os::unix::fs::PermissionsExt as _;
    let m = machine();
    // BROOMVA_HOME is a link to the project's .broomva behind a folder this process cannot search.
    let locked = m.project.parent().unwrap().join("locked");
    std::fs::create_dir_all(&locked).unwrap();
    std::os::unix::fs::symlink(m.project.join(REPO_DIR), locked.join("root")).unwrap();
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
    let searchable =
        std::fs::metadata(locked.join("root")).is_ok() || std::fs::symlink_metadata(locked.join("root")).is_ok();
    let o = maestro(&m.home, &m.project)
        .env("BROOMVA_HOME", locked.join("root"))
        .env("MAESTRO_WORK_ROOT", m.project.parent().unwrap().join("work"))
        .args(["--workspace", m.project.to_str().unwrap(), "init"])
        .output()
        .unwrap();
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
    if searchable {
        eprintln!("skipped: this process can search a mode-000 folder (root)");
        return;
    }
    assert!(
        !o.status.success(),
        "init wrote past a machine root it could not read: {}",
        String::from_utf8_lossy(&o.stdout)
    );
    assert!(!m.project.join(REPO_DIR).exists());
}
