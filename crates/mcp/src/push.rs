//! Background delivery from the same ledger overlay used by Decisions.
use crate::owner_web::Owner;
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use maestro_core::ask::AskState;
use maestro_store::{Store, TreeSource, views};
use rusqlite::{Connection, params};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Mutex;
use webpush::{Subscription, VapidKey};

const INTERVAL: Duration = Duration::from_secs(60);
const LIFETIME: Duration = Duration::from_secs(3600);
const MAX_DEVICES: i64 = 12;

#[derive(Clone, Deserialize, Serialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub(crate) enum Change {
    Subscribe { subscription: Subscription },
    Unsubscribe { endpoint: String },
}

impl Change {
    pub(crate) fn validate(&self) -> Result<(), &'static str> {
        let endpoint = match self {
            Self::Subscribe { subscription } => {
                subscription.validate().map_err(|_| "Invalid push subscription")?;
                &subscription.endpoint
            }
            Self::Unsubscribe { endpoint } => endpoint,
        };
        let uri: axum::http::Uri = endpoint.parse().map_err(|_| "Invalid push endpoint")?;
        let allowed = uri.host().is_some_and(|host| {
            host == "web.push.apple.com" || host == "fcm.googleapis.com" || host == "updates.push.services.mozilla.com"
        });
        if endpoint.len() > 2048
            || endpoint.contains(['@', '#'])
            || uri.scheme_str() != Some("https")
            || !allowed
            || uri.port().is_some()
            || uri.path() == "/"
        {
            return Err("Unsupported push endpoint");
        }
        Ok(())
    }
}

#[derive(Clone)]
pub(crate) struct Push {
    key: VapidKey,
    contact: String,
    http: reqwest::Client,
    db: Arc<Mutex<Connection>>,
}

impl Push {
    pub(crate) fn start(
        owner: Owner,
        store: Store,
        cancel: tokio_util::sync::CancellationToken,
    ) -> Result<Option<Self>, Box<dyn std::error::Error>> {
        let Some(path) = std::env::var_os("MAESTRO_PUSH_KEY_FILE").filter(|v| !v.is_empty()) else { return Ok(None) };
        let contact = std::env::var("MAESTRO_PUSH_CONTACT")?;
        let key: VapidKey = read_private_key(Path::new(&path))?.trim().parse()?;
        webpush::Client::new(key.clone(), &contact)?;
        let push = Self {
            key,
            contact,
            http: reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .no_proxy()
                .timeout(Duration::from_secs(10))
                .build()?,
            db: Arc::new(Mutex::new(open(&owner.dir)?)),
        };
        let worker = push.clone();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    () = cancel.cancelled() => break,
                    result = worker.poll(&owner, &store) => {
                        if result.is_err() {
                            eprintln!("maestro: owner push scan failed; it will retry");
                        }
                    }
                }
                tokio::select! {
                    () = cancel.cancelled() => break,
                    () = tokio::time::sleep(INTERVAL) => {}
                }
            }
        });
        Ok(Some(push))
    }

    pub(crate) fn public_key(&self) -> &str {
        self.key.public_key()
    }

    pub(crate) async fn subscribed(&self, endpoint: &str) -> rusqlite::Result<bool> {
        self.db.lock().await.query_row(
            "SELECT EXISTS(SELECT 1 FROM subscription WHERE endpoint = ?1)",
            [endpoint],
            |row| row.get(0),
        )
    }

    pub(crate) async fn apply(&self, change: Change, store: &Store) -> Result<(), &'static str> {
        match change {
            Change::Unsubscribe { endpoint } => {
                self.db
                    .lock()
                    .await
                    .execute("DELETE FROM subscription WHERE endpoint = ?1", [&endpoint])
                    .map_err(|_| "Could not remove the subscription")?;
            }
            Change::Subscribe { subscription } => {
                let snapshot = fresh_snapshot(store).await.ok_or("Decisions could not be read. Try again.")?;
                let mut db = self.db.lock().await;
                add(&mut db, &subscription, &snapshot).map_err(|_| "Could not save the subscription")?;
            }
        }
        Ok(())
    }

    async fn poll(&self, owner: &Owner, store: &Store) -> Result<(), ()> {
        let count: i64 = {
            let db = self.db.lock().await;
            db.query_row("SELECT count(*) FROM subscription", [], |r| r.get(0)).map_err(|_| ())?
        };
        if count == 0 {
            return Ok(());
        }
        let snapshot = fresh_snapshot(store).await.ok_or(())?;
        let in_flight = owner.book.in_flight();
        let now = views::now().as_second();
        let pending: Vec<(String, Option<i64>, Vec<Job>)> = {
            let mut db = self.db.lock().await;
            enqueue(&mut db, &snapshot, now).map_err(|_| ())?;
            // Only still-actionable asks can be retried. The row remains as a deduplication receipt.
            let mut out = Vec::new();
            for ask in snapshot.iter().filter(|ask| ask.actionable && !in_flight.contains(&ask.locator)) {
                let jobs = due(&db, &ask.path, now).map_err(|_| ())?;
                if !jobs.is_empty() {
                    out.push((ask.path.clone(), ask.expires_at_us, jobs));
                }
            }
            out
        };
        for (path, expires_at_us, jobs) in pending {
            for job in jobs {
                let Some(ttl) = delivery_ttl(expires_at_us, views::timestamp_us(views::now())) else {
                    break;
                };
                let result = self.deliver(&job.subscription, &path, ttl).await;
                let db = self.db.lock().await;
                record(&db, &job, &path, now, result).map_err(|_| ())?;
            }
        }
        Ok(())
    }

    async fn deliver(&self, subscription: &Subscription, path: &str, ttl: Duration) -> Outcome {
        let Ok(request) = notification_request(&self.key, &self.contact, subscription, path, ttl) else {
            return Outcome::Retry;
        };
        let Ok(request) = reqwest::Request::try_from(request) else { return Outcome::Retry };
        match self.http.execute(request).await.map(|r| r.status().as_u16()) {
            Ok(200..=299) => Outcome::Accepted,
            Ok(404 | 410) => Outcome::Gone,
            _ => Outcome::Retry,
        }
    }
}

const MAX_PUSH_TTL_SECS: u64 = 300;

/// Compute the outgoing Web Push TTL against `now_us`, clamped to `remaining_secs.min(300)` when
/// `expires_at_us` is set. Returns `None` once the ask has expired so delivery is skipped.
fn delivery_ttl(expires_at_us: Option<i64>, now_us: i64) -> Option<Duration> {
    match expires_at_us {
        None => Some(Duration::from_secs(MAX_PUSH_TTL_SECS)),
        Some(exp_us) => {
            let remaining_us = exp_us.checked_sub(now_us)?;
            if remaining_us <= 0 {
                return None;
            }
            let remaining_secs = u64::try_from(remaining_us / 1_000_000).unwrap_or(0);
            Some(Duration::from_secs(remaining_secs.min(MAX_PUSH_TTL_SECS)))
        }
    }
}

fn notification_request(
    key: &VapidKey,
    contact: &str,
    subscription: &Subscription,
    path: &str,
    ttl: Duration,
) -> Result<axum::http::Request<Vec<u8>>, webpush::Error> {
    let tag = URL_SAFE_NO_PAD.encode(&Sha256::digest(path)[..18]);
    let payload = serde_json::json!({ "path": path, "tag": tag }).to_string();
    webpush::Client::new(key.clone(), contact)?.with_ttl(ttl).with_topic(tag).request(subscription, payload.as_bytes())
}

struct Ask {
    path: String,
    locator: (String, String),
    actionable: bool,
    expires_at_us: Option<i64>,
}

async fn fresh_snapshot(store: &Store) -> Option<Vec<Ask>> {
    let mut git = tokio::process::Command::new(maestro_store::tree::git());
    for (name, _) in std::env::vars_os() {
        if name.to_string_lossy().starts_with("GIT_") {
            git.env_remove(name);
        }
    }
    git.current_dir(&store.paths.workspace).env("GIT_TERMINAL_PROMPT", "0").kill_on_drop(true).args([
        "fetch",
        "--quiet",
        "origin",
        "+refs/heads/main:refs/remotes/origin/main",
        "+refs/heads/maestro/ledger:refs/remotes/origin/maestro/ledger",
    ]);
    if !tokio::time::timeout(Duration::from_secs(15), git.output()).await.ok()?.ok()?.status.success() {
        return None;
    }
    let store = Store::new(store.paths.clone(), TreeSource::GitRev("origin/main".into()));
    tokio::task::spawn_blocking(move || snapshot(&store.read_scope())).await.ok()?
}

fn snapshot(store: &Store) -> Option<Vec<Ask>> {
    snapshot_at(store, views::now())
}

fn snapshot_at(store: &Store, at: jiff::Timestamp) -> Option<Vec<Ask>> {
    let now_us = views::timestamp_us(at);
    let asks = store.asks();
    let ledgers = asks.data.as_ref()?;
    let waiting = views::unlanded(store, ledgers);
    if !asks.errors.is_empty() || !waiting.errors.is_empty() {
        return None;
    }
    Some(
        ledgers
            .iter()
            .flat_map(|ledger| {
                ledger.ledger.asks.iter().filter_map(|ask| {
                    let path = maestro_view::decision_path(&ledger.file, ask.handle())?;
                    let actionable = ask.state() == AskState::Open
                        && !ask.is_expired_at(now_us)
                        && !ask.options.is_empty()
                        && views::waits(&asks, &waiting, ledger, ask) == Some(false);
                    Some(Ask {
                        path,
                        locator: (ledger.file.clone(), ask.handle().to_string()),
                        actionable,
                        expires_at_us: ask.expires_at_us(),
                    })
                })
            })
            .collect(),
    )
}

fn read_private_key(path: &Path) -> std::io::Result<String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let metadata = path.symlink_metadata()?;
        if !metadata.is_file() || metadata.permissions().mode() & 0o077 != 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "push key file must be a regular file with mode 0600",
            ));
        }
    }
    std::fs::read_to_string(path)
}

fn open(dir: &Path) -> rusqlite::Result<Connection> {
    let path = dir.canonicalize().map_err(|_| rusqlite::Error::InvalidPath(dir.into()))?.join("push.sqlite3");
    #[cfg(unix)]
    {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        let invalid = || rusqlite::Error::InvalidPath(path.clone());
        match std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&path) {
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(_) => return Err(invalid()),
        }
        let metadata = path.symlink_metadata().map_err(|_| invalid())?;
        if !metadata.is_file() || metadata.permissions().mode() & 0o077 != 0 {
            return Err(invalid());
        }
    }
    use rusqlite::OpenFlags;
    let db = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_CREATE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )?;
    db.execute_batch(
        "PRAGMA foreign_keys = ON;
         CREATE TABLE IF NOT EXISTS subscription (endpoint TEXT PRIMARY KEY, config TEXT NOT NULL);
         CREATE TABLE IF NOT EXISTS delivery (
             endpoint TEXT NOT NULL REFERENCES subscription(endpoint) ON DELETE CASCADE,
             path TEXT NOT NULL, expires INTEGER NOT NULL, next INTEGER, attempts INTEGER NOT NULL DEFAULT 0,
             PRIMARY KEY (endpoint, path)
         );",
    )?;
    Ok(db)
}

fn add(db: &mut Connection, sub: &Subscription, snapshot: &[Ask]) -> rusqlite::Result<()> {
    let tx = db.transaction()?;
    let config = serde_json::to_string(sub).map_err(|e| rusqlite::Error::ToSqlConversionFailure(Box::new(e)))?;
    if tx.execute("UPDATE subscription SET config = ?2 WHERE endpoint = ?1", params![sub.endpoint, config])? == 0 {
        let count: i64 = tx.query_row("SELECT count(*) FROM subscription", [], |r| r.get(0))?;
        if count >= MAX_DEVICES {
            return Err(rusqlite::Error::ExecuteReturnedResults);
        }
        tx.execute("INSERT INTO subscription VALUES (?1, ?2)", params![sub.endpoint, config])?;
        for ask in snapshot {
            tx.execute(
                "INSERT OR IGNORE INTO delivery (endpoint, path, expires) VALUES (?1, ?2, 0)",
                params![sub.endpoint, ask.path],
            )?;
        }
    }
    tx.commit()
}

fn enqueue(db: &mut Connection, asks: &[Ask], now: i64) -> rusqlite::Result<()> {
    let tx = db.transaction()?;
    for ask in asks.iter().filter(|ask| ask.actionable) {
        tx.execute(
            "INSERT OR IGNORE INTO delivery (endpoint, path, expires, next) SELECT endpoint, ?1, ?2, ?3 FROM subscription",
            params![ask.path, now + LIFETIME.as_secs() as i64, now],
        )?;
    }
    tx.commit()
}

struct Job {
    subscription: Subscription,
    attempts: u32,
}

fn due(db: &Connection, path: &str, now: i64) -> rusqlite::Result<Vec<Job>> {
    let mut query = db.prepare(
        "SELECT config, attempts FROM delivery JOIN subscription USING(endpoint)
         WHERE path = ?1 AND expires > ?2 AND next <= ?2",
    )?;
    query
        .query_map(params![path, now], |r| {
            let subscription = serde_json::from_str(&r.get::<_, String>(0)?)
                .map_err(|e| rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Text, Box::new(e)))?;
            Ok(Job { subscription, attempts: r.get(1)? })
        })?
        .collect()
}

enum Outcome {
    Accepted,
    Gone,
    Retry,
}

fn record(db: &Connection, job: &Job, path: &str, now: i64, outcome: Outcome) -> rusqlite::Result<()> {
    let endpoint = &job.subscription.endpoint;
    match outcome {
        Outcome::Gone => db.execute("DELETE FROM subscription WHERE endpoint = ?1", [endpoint])?,
        result => {
            let next = matches!(result, Outcome::Retry).then(|| now + (60 << job.attempts.min(4)));
            db.execute(
                "UPDATE delivery SET next = ?3, attempts = attempts + 1 WHERE endpoint = ?1 AND path = ?2",
                params![endpoint, path, next],
            )?
        }
    };
    Ok(())
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    #[test]
    fn push_key_file_refuses_group_or_world_readable_permissions() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vapid.key");
        std::fs::write(&path, "secret").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(read_private_key(&path).is_err());
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(read_private_key(&path).unwrap(), "secret");
    }

    use super::*;

    fn ask(id: &str) -> Ask {
        Ask {
            path: format!("/decisions/test.yaml/{id}"),
            locator: ("test.yaml".into(), id.into()),
            actionable: true,
            expires_at_us: None,
        }
    }

    #[test]
    fn encrypted_payload_contains_only_a_decision_link_and_stable_tag() {
        let key = VapidKey::generate();
        let agent = webpush::UserAgent::generate();
        let subscription = agent.subscription("https://web.push.apple.com/test");
        let path = "/decisions/example.yaml/ask%20one";
        let first = notification_request(
            &key,
            "mailto:operator@example.com",
            &subscription,
            path,
            Duration::from_secs(MAX_PUSH_TTL_SECS),
        )
        .unwrap();
        let retry = notification_request(
            &key,
            "mailto:operator@example.com",
            &subscription,
            path,
            Duration::from_secs(MAX_PUSH_TTL_SECS),
        )
        .unwrap();
        assert_eq!(first.headers()["topic"], retry.headers()["topic"]);
        assert_ne!(first.body(), retry.body(), "each attempt encrypts with fresh randomness");
        let data: serde_json::Value = serde_json::from_slice(&agent.decrypt(first.body()).unwrap()).unwrap();
        assert_eq!(data, serde_json::json!({ "path": path, "tag": first.headers()["topic"].to_str().unwrap() }));
    }

    #[tokio::test]
    async fn the_pushed_ledger_ref_supplies_new_decisions_and_removes_closed_ones() {
        use maestro_store::ledger::git;
        let dir = tempfile::tempdir().unwrap();
        let paths = maestro_store::Paths::under(dir.path());
        let origin = dir.path().join("origin");
        let candidates = maestro_store::broomva_paths::repo_rels(maestro_store::ASKS).unwrap();
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/machine/workspace");
        let file = "demo-arc.yaml";
        let source = candidates
            .iter()
            .find_map(|dir| std::fs::read_to_string(fixture.join(dir).join(file)).ok())
            .expect("fixture ledger");
        let rel = format!("{}/{file}", candidates[0]);
        std::fs::create_dir_all(origin.join(&candidates[0])).unwrap();
        std::fs::create_dir(&paths.workspace).unwrap();
        git(&origin, &["init", "-b", "main"]).unwrap();
        let commit = |message: &str| {
            git(&origin, &["add", &rel]).unwrap();
            git(&origin, &["-c", "user.name=Test", "-c", "user.email=test@example.org", "commit", "-m", message])
                .unwrap();
        };
        let baseline = source.replace("id: merge-now", "id: existing");
        std::fs::write(origin.join(&rel), &baseline).unwrap();
        commit("initial ledger");
        git(&paths.workspace, &["clone", "--single-branch", origin.to_str().unwrap(), "."]).unwrap();
        git(&origin, &["checkout", "-b", "maestro/ledger"]).unwrap();
        std::fs::write(origin.join(&rel), &source).unwrap();
        commit("asks: file demo-arc.yaml#merge-now");
        let store = Store::new(paths, TreeSource::GitRev("origin/main".into()));
        let current = fresh_snapshot(&store).await.unwrap();
        let open =
            |asks: &[Ask]| asks.iter().any(|ask| ask.path == "/decisions/demo-arc.yaml/merge-now" && ask.actionable);
        assert!(open(&current));
        assert!(current.iter().filter(|ask| ask.actionable).all(|ask| ask.path.ends_with("/merge-now")));

        let answered = source.replace("    liveness:", "    answer: merge\n    status: resolved\n    liveness:");
        std::fs::write(origin.join(&rel), answered).unwrap();
        commit("asks: answer demo-arc.yaml#merge-now");
        assert!(!open(&fresh_snapshot(&store).await.unwrap()));
    }

    #[test]
    fn delivery_survives_restart_and_deduplicates_per_device() {
        let dir = tempfile::tempdir().unwrap();
        let mut db = open(dir.path()).unwrap();
        let first = webpush::UserAgent::generate().subscription("https://web.push.apple.com/first");
        let second = webpush::UserAgent::generate().subscription("https://web.push.apple.com/second");
        let asks = [ask("existing"), ask("new")];
        add(&mut db, &first, &asks[..1]).unwrap();
        enqueue(&mut db, &asks, 100).unwrap();
        add(&mut db, &second, &asks).unwrap();
        assert!(due(&db, &asks[0].path, 100).unwrap().is_empty());
        let jobs = due(&db, &asks[1].path, 100).unwrap();
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].subscription, first);
        record(&db, &jobs[0], &asks[1].path, 100, Outcome::Retry).unwrap();
        add(&mut db, &first, &asks).unwrap();
        drop(db);

        let mut db = open(dir.path()).unwrap();
        enqueue(&mut db, &asks, 130).unwrap();
        assert!(due(&db, &asks[1].path, 159).unwrap().is_empty());
        let jobs = due(&db, &asks[1].path, 160).unwrap();
        assert_eq!(jobs.len(), 1);
        record(&db, &jobs[0], &asks[1].path, 160, Outcome::Accepted).unwrap();
        enqueue(&mut db, &asks, 200).unwrap();
        assert!(due(&db, &asks[1].path, 200).unwrap().is_empty());

        let mut deferred = ask("deferred");
        deferred.actionable = false;
        enqueue(&mut db, std::slice::from_ref(&deferred), 200).unwrap();
        assert!(due(&db, &deferred.path, 200).unwrap().is_empty());
        deferred.actionable = true;
        let actionable_at = 200 + LIFETIME.as_secs() as i64 + 1;
        enqueue(&mut db, std::slice::from_ref(&deferred), actionable_at).unwrap();
        assert_eq!(due(&db, &deferred.path, actionable_at).unwrap().len(), 2);

        let later = [ask("later")];
        enqueue(&mut db, &later, 210).unwrap();
        let jobs = due(&db, &later[0].path, 210).unwrap();
        assert_eq!(jobs.len(), 2);
        let gone = jobs.iter().find(|job| job.subscription == first).unwrap();
        record(&db, gone, &later[0].path, 210, Outcome::Gone).unwrap();
        assert_eq!(due(&db, &later[0].path, 210).unwrap().len(), 1);
        assert!(due(&db, &later[0].path, 210 + LIFETIME.as_secs() as i64).unwrap().is_empty());
    }

    #[test]
    fn arbitrary_or_ambiguous_push_destinations_are_refused() {
        for endpoint in [
            "http://web.push.apple.com/test",
            "https://web.push.apple.com:443/test",
            "https://web.push.apple.com@127.0.0.1/test",
            "https://127.0.0.1/test",
            "https://web.push.apple.com.evil.example/test",
        ] {
            assert!(Change::Unsubscribe { endpoint: endpoint.into() }.validate().is_err(), "{endpoint}");
        }
        assert!(Change::Unsubscribe { endpoint: "https://web.push.apple.com/test".into() }.validate().is_ok());
        assert_eq!(URL_SAFE_NO_PAD.decode(VapidKey::generate().public_key()).unwrap().len(), 65);
    }
    #[test]
    fn expired_asks_are_excluded_from_push_while_future_and_malformed_stay_actionable() {
        let dir = tempfile::tempdir().unwrap();
        let asks_dir = dir.path().join("workspace/.broomva/asks");
        std::fs::create_dir_all(&asks_dir).unwrap();
        std::fs::write(
            asks_dir.join("push-ttl.yaml"),
            "\
asks:
  - id: past
    ask: Past ask
    expires_at: \"2026-12-23T11:00:00Z\"
    options:
      - id: ok
        label: OK
  - id: future
    ask: Future ask
    expires_at: \"2026-12-23T13:00:00Z\"
    options:
      - id: ok
        label: OK
  - id: malformed
    ask: Malformed ask
    expires_at: \"not-a-date\"
    options:
      - id: ok
        label: OK
",
        )
        .unwrap();
        let store = Store::new(maestro_store::Paths::under(dir.path()), TreeSource::WorkingTree);
        let at: jiff::Timestamp = "2026-12-23T12:00:00Z".parse().unwrap();
        let snap = snapshot_at(&store, at).unwrap();
        let by_id = |id: &str| snap.iter().find(|a| a.locator.1 == id).unwrap().actionable;
        assert!(!by_id("past"), "expired ask must not be actionable for Web Push");
        assert!(by_id("future"), "future expires_at ask must remain actionable for Web Push");
        assert!(by_id("malformed"), "malformed expires_at must fail closed and stay actionable for Web Push");
    }

    #[test]
    fn delivery_ttl_skips_expired_asks_and_clamps_ttl_to_remaining_seconds_max_300() {
        let now_us = 1_800_000_000_000_000i64;
        assert_eq!(delivery_ttl(None, now_us), Some(Duration::from_secs(300)));
        assert_eq!(delivery_ttl(Some(now_us), now_us), None, "expires_at == now must skip delivery");
        assert_eq!(delivery_ttl(Some(now_us - 1), now_us), None, "past expires_at must skip delivery");
        assert_eq!(delivery_ttl(Some(now_us + 45_000_000), now_us), Some(Duration::from_secs(45)));
        assert_eq!(delivery_ttl(Some(now_us + 900_000_000), now_us), Some(Duration::from_secs(300)));

        // Verify the clamped TTL header is emitted on the outgoing Web Push request.
        let key = VapidKey::generate();
        let agent = webpush::UserAgent::generate();
        let subscription = agent.subscription("https://web.push.apple.com/test");
        let ttl = delivery_ttl(Some(now_us + 45_000_000), now_us).unwrap();
        let req = notification_request(&key, "mailto:operator@example.com", &subscription, "/decisions/a.yaml/q1", ttl)
            .unwrap();
        assert_eq!(req.headers()["ttl"], "45");
    }
}
