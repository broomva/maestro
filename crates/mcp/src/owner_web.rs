//! The owner's routes on the web pages (BRO-4042): passkey setup, and answering a decision.
//!
//! Every route here is a same-origin `POST` of JSON (or a `GET` of one receipt), refused unless
//! the request names the configured origin, so no other site and no plain form can drive it.
//! The proof is the passkey: an answer is accepted only with an assertion over a challenge
//! that commits to the ask's ledger, handle, entry hash, option and note ([`crate::passkey`]).

use crate::answers::{self, Book, Intent, Receipt, Stage, Writer};
use crate::passkey::{self, Assertion, Keyring, Party, Registration};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// How long a challenge stays good.
const CHALLENGE_TTL: Duration = Duration::from_secs(180);

/// The secure page's origin, for the App and the snapshot to link open decisions to:
/// `MAESTRO_WEB_ORIGIN`, else the one the running web daemon recorded at start in
/// `<owner dir>/web-origin`. `None` when neither is set or the recorded one does not parse.
pub fn web_origin() -> Option<String> {
    let set = std::env::var("MAESTRO_WEB_ORIGIN").ok().filter(|v| !v.is_empty());
    let origin = set.or_else(|| std::fs::read_to_string(passkey::owner_dir().join("web-origin")).ok())?;
    Party::parse(origin.trim()).ok().map(|p| p.origin)
}

/// What answering needs: the party, the passkeys' folder, the writer, and the live state.
#[derive(Clone)]
pub struct Owner {
    /// The owner-role lock, held while any clone lives.
    #[allow(dead_code)]
    daemon: Arc<std::fs::File>,
    pub party: Party,
    pub dir: PathBuf,
    pub writer: Writer,
    pub book: Book,
    pending: Arc<Mutex<HashMap<String, Pending>>>,
    /// The one-time code that allows the first passkey to be set up; `None` once one is.
    enroll_code: Arc<Mutex<Option<String>>>,
}

#[derive(Clone)]
enum Pending {
    Push {
        change: crate::push::Change,
        challenge: String,
        at: Instant,
    },
    Enroll {
        challenge: String,
        at: Instant,
    },
    Answer {
        intent: Intent,
        label: String,
        session: Option<String>,
        expires_at_us: Option<i64>,
        challenge: String,
        at: Instant,
    },
}

impl Pending {
    fn at(&self) -> Instant {
        match self {
            Pending::Enroll { at, .. } | Pending::Answer { at, .. } | Pending::Push { at, .. } => *at,
        }
    }
}

/// Resolve the fallback T3 thread id (e.g. Meta Orchestrator) for answered asks whose origin
/// session is missing or unreachable. Prefers `MAESTRO_FALLBACK_THREAD`, falling back to the
/// thread segment of `MAESTRO_ANSWER_THREAD`. Set `MAESTRO_FALLBACK_THREAD=off` to disable.
fn resolve_fallback_thread() -> Option<String> {
    if let Ok(raw) = std::env::var("MAESTRO_FALLBACK_THREAD") {
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("off") || trimmed.eq_ignore_ascii_case("none") {
            return None;
        }
        return parse_thread_id(trimmed);
    }
    let raw = std::env::var(crate::web::ANSWER_THREAD_ENV).ok()?;
    parse_thread_id(raw.trim())
}

fn parse_thread_id(raw: &str) -> Option<String> {
    let thread = match raw.strip_prefix("t3:").unwrap_or(raw).split_once('/') {
        Some((_, t)) => t,
        None => raw,
    };
    let ok = !thread.is_empty()
        && thread != "."
        && thread != ".."
        && !thread.starts_with('-')
        && thread.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b':' | b'.'));
    ok.then(|| thread.to_string())
}

impl Owner {
    /// From the environment: `MAESTRO_WEB_ORIGIN` names the page's secure origin. Unset, the
    /// pages offer no answering, and say why.
    pub fn from_env(workspace: PathBuf, asks: String) -> Result<Self, String> {
        let origin = std::env::var("MAESTRO_WEB_ORIGIN")
            .ok()
            .filter(|v| !v.is_empty())
            .ok_or("Maestro is not served at a secure address, which a passkey needs")?;
        let party = Party::parse(&origin)?;
        let dir = passkey::owner_dir();
        let home = std::env::home_dir().unwrap_or_default();
        let checkout = std::env::var_os("MAESTRO_ANSWERS_CHECKOUT")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".local/state/maestro/answers-checkout"));
        // MAESTRO_T3_BIN, else the CLI of the T3 server running at each wake.
        let t3 = match std::env::var_os("MAESTRO_T3_BIN").filter(|v| !v.is_empty()) {
            Some(bin) => answers::T3::Fixed(PathBuf::from(bin)),
            None => answers::T3::Active(
                std::env::var_os("T3CODE_HOME")
                    .filter(|v| !v.is_empty())
                    .map(PathBuf::from)
                    .unwrap_or_else(|| home.join(".t3")),
            ),
        };
        let t3 = Some(t3);
        let t3_registry = maestro_hosts::SurfaceRegistry::t3_root_from(
            std::env::var("MAESTRO_T3_HOME").ok().as_deref(),
            std::env::var("T3CODE_HOME").ok().as_deref(),
            Some(home.as_path()).filter(|p| !p.as_os_str().is_empty()),
        )
        .map(|(root, _)| maestro_hosts::T3Registry::new(root));
        let remote = std::env::var("MAESTRO_ANSWERS_LOCAL").ok().as_deref() != Some("1");
        let fallback_thread = resolve_fallback_thread();
        let writer =
            Writer { workspace, asks, checkout, owner_dir: dir.clone(), t3, t3_registry, fallback_thread, remote };
        let owner = Self::claim(party, dir, writer)?;
        // Recorded for the MCP servers on this machine, which link open decisions here.
        let _ = std::fs::write(owner.dir.join("web-origin"), format!("{}\n", owner.party.origin));
        Ok(owner)
    }

    pub fn new(party: Party, dir: PathBuf, writer: Writer) -> Self {
        Self::claim(party, dir, writer).expect("a fresh owner directory")
    }

    /// The owner role, held by one daemon at a time: an exclusive lock on `<dir>/daemon.lock`,
    /// kept for the daemon's life. A second daemon on the same directory takes no answers.
    pub fn claim(party: Party, dir: PathBuf, writer: Writer) -> Result<Self, String> {
        std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let lock = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(dir.join("daemon.lock"))
            .map_err(|e| format!("owner lock: {e}"))?;
        lock.try_lock().map_err(|_| "another Maestro daemon already takes the owner's answers here".to_string())?;
        let owner = Owner {
            daemon: Arc::new(lock),
            party,
            dir,
            writer,
            book: Book::default(),
            pending: Arc::default(),
            enroll_code: Arc::default(),
        };
        owner.recover();
        if Keyring::load(&owner.dir).is_ok_and(|k| k.credentials.is_empty()) {
            let code = setup_code();
            eprintln!("maestro: set up the owner's passkey at {}/owner with the code {code}", owner.party.origin);
            let _ = std::fs::create_dir_all(&owner.dir);
            let _ = std::fs::write(owner.dir.join("setup-code"), format!("{code}\n"));
            *owner.enroll_code.lock().expect("fresh") = Some(code);
        }
        Ok(owner)
    }

    /// Pending answers left by a stopped daemon: each is written once its window has closed, or
    /// at once if it already has. Needs a running Tokio runtime; without one (a unit test) none is resumed.
    fn recover(&self) {
        let Ok(rt) = tokio::runtime::Handle::try_current() else { return };
        for p in answers::pending(&self.dir) {
            if answers::undone(&self.dir, &p.receipt.id) {
                let mut r = p.receipt.clone();
                r.stage = Stage::Undone;
                let _ = answers::log(&self.dir, &r);
                answers::settle(&self.dir, &r.id);
                continue;
            }
            self.book.put(p.receipt.clone());
            let wait = (p.receipt.applies_at_ms - jiff::Timestamp::now().as_millisecond()).max(0) as u64;
            let owner = self.clone();
            rt.spawn(async move {
                tokio::time::sleep(Duration::from_millis(wait)).await;
                let _ = tokio::task::spawn_blocking(move || {
                    answers::apply(
                        &owner.writer,
                        &owner.book,
                        &p.receipt.id,
                        &p.assertion,
                        &p.nonce,
                        &p.by,
                        p.session.as_deref(),
                    )
                })
                .await;
            });
        }
    }

    /// A receipt by id: the running daemon's, else the last one logged.
    pub fn receipt(&self, id: &str) -> Option<Receipt> {
        self.book.get(id).or_else(|| answers::logged(&self.dir, id))
    }

    /// Undo inside the window, recorded on disk so neither the write nor a restart applies it.
    pub fn undo(&self, id: &str, now_ms: i64) -> Result<Receipt, String> {
        if !answers::valid_id(id) {
            return Err("not an answer id".into());
        }
        // The marker is written inside the state change, under the lock the write's claim takes:
        // recorded and honoured (here, by the write, and after a restart), or refused with nothing recorded.
        let r = self.book.undo(id, now_ms, || answers::mark_undone(&self.dir, id))?;
        let _ = answers::log(&self.dir, &r);
        Ok(r)
    }

    /// The setup code, for tests.
    pub fn setup_code(&self) -> Option<String> {
        self.enroll_code.lock().ok()?.clone()
    }

    /// How the decision pages offer answering.
    pub fn state(&self) -> maestro_view::render::Owner {
        match Keyring::load(&self.dir) {
            // Ready only with a passkey for this address: one enrolled for another host cannot sign here.
            Ok(k) if !k.credentials.iter().any(|c| c.rp_id == self.party.id) => maestro_view::render::Owner::Enroll,
            Ok(_) => maestro_view::render::Owner::Ready,
            Err(e) => maestro_view::render::Owner::Off(format!("the enrolled passkeys could not be read ({e})")),
        }
    }

    fn keep(&self, nonce: &str, p: Pending) {
        if let Ok(mut m) = self.pending.lock() {
            m.retain(|_, v| v.at().elapsed() < CHALLENGE_TTL);
            m.insert(nonce.to_string(), p);
        }
    }

    /// Atomically prune expired/excess pre-fetched challenges for an ask and insert the new one.
    fn keep_answer(&self, nonce: &str, ledger: &str, handle: &str, p: Pending) {
        if let Ok(mut m) = self.pending.lock() {
            m.retain(|_, v| v.at().elapsed() < CHALLENGE_TTL);
            let mut same: Vec<(String, Instant)> = m
                .iter()
                .filter_map(|(k, v)| match v {
                    Pending::Answer { intent, at, .. } if intent.ledger == ledger && intent.handle == handle => {
                        Some((k.clone(), *at))
                    }
                    _ => None,
                })
                .collect();
            if same.len() >= 4 {
                same.sort_by_key(|(_, at)| *at);
                let drop_count = same.len() - 3;
                for (old_key, _) in same.into_iter().take(drop_count) {
                    m.remove(&old_key);
                }
            }
            m.insert(nonce.to_string(), p);
        }
    }

    fn take(&self, nonce: &str) -> Option<Pending> {
        let mut m = self.pending.lock().ok()?;
        m.remove(nonce).filter(|p| p.at().elapsed() < CHALLENGE_TTL)
    }

    pub(crate) fn push_begin(&self, change: crate::push::Change) -> Result<serde_json::Value, String> {
        change.validate()?;
        let keyring = Keyring::load(&self.dir)?;
        let ids: Vec<&str> =
            keyring.credentials.iter().filter(|c| c.rp_id == self.party.id).map(|c| c.id.as_str()).collect();
        if ids.is_empty() {
            return Err("Set up your passkey first".into());
        }
        let nonce = passkey::nonce();
        let intent = serde_json::json!({ "verb": "push.change", "change": change }).to_string();
        let challenge = passkey::challenge(&intent, &nonce);
        let mut pending = self.pending.lock().map_err(|_| "Passkey challenge unavailable")?;
        pending.retain(|_, entry| entry.at().elapsed() < CHALLENGE_TTL);
        if pending.values().filter(|entry| matches!(entry, Pending::Push { .. })).count() >= 32 {
            return Err("Too many pending notification changes. Try again shortly.".into());
        }
        pending.insert(nonce.clone(), Pending::Push { change, challenge: challenge.clone(), at: Instant::now() });
        Ok(serde_json::json!({ "nonce": nonce, "challenge": challenge, "rp_id": self.party.id, "credentials": ids }))
    }

    pub(crate) fn push_finish(&self, nonce: &str, assertion: &Assertion) -> Result<crate::push::Change, String> {
        let Some(Pending::Push { change, challenge, .. }) = self.take(nonce) else {
            return Err("The notification request expired. Try again.".into());
        };
        passkey::verify(&self.party, &Keyring::load(&self.dir)?, &challenge, assertion)?;
        Ok(change)
    }

    /// Start setting up a passkey: only while none is enrolled, and only with the setup code.
    pub fn enroll_begin(&self, code: &str) -> Result<serde_json::Value, String> {
        let keyring = Keyring::load(&self.dir)?;
        if !keyring.credentials.is_empty() {
            return Err("a passkey is already set up".into());
        }
        let expected = self.enroll_code.lock().map_err(|_| "busy")?.clone().ok_or("setup is closed")?;
        if !constant_eq(code.trim().to_ascii_uppercase().as_bytes(), expected.as_bytes()) {
            return Err("that setup code is not the one Maestro printed".into());
        }
        let nonce = passkey::nonce();
        let challenge = passkey::challenge("{\"verb\":\"owner.enroll\"}", &nonce);
        self.keep(&nonce, Pending::Enroll { challenge: challenge.clone(), at: Instant::now() });
        Ok(
            serde_json::json!({ "nonce": nonce, "challenge": challenge, "rp_id": self.party.id, "user_id": passkey::nonce() }),
        )
    }

    pub fn enroll_finish(&self, nonce: &str, r: &Registration, at: &str) -> Result<(), String> {
        let Some(Pending::Enroll { challenge, .. }) = self.take(nonce) else {
            return Err("that setup request expired; start again".into());
        };
        let mut keyring = Keyring::load(&self.dir)?;
        if !keyring.credentials.is_empty() {
            return Err("a passkey is already set up".into());
        }
        keyring.credentials.push(passkey::register(&self.party, &challenge, r, at)?);
        keyring.save(&self.dir)?;
        if let Ok(mut c) = self.enroll_code.lock() {
            *c = None;
        }
        let _ = std::fs::remove_file(self.dir.join("setup-code"));
        Ok(())
    }

    /// Start an answer: the ask must be open with the hash the page showed, and the option one of
    /// its own. Returns the challenge the passkey signs.
    pub fn answer_begin(&self, store: &maestro_store::Store, req: &AnswerBegin) -> Result<serde_json::Value, String> {
        let keyring = Keyring::load(&self.dir)?;
        if keyring.credentials.is_empty() {
            return Err("no passkey is set up yet".into());
        }
        let ledger = store.ask_ledger_overlay(&req.ledger)?.ok_or("no such ledger")?;
        let ask = maestro_store::answer::find(&ledger, &maestro_store::answer::Select { handle: &req.handle })
            .map_err(|e| e.to_string())?;
        if ask.hash() != req.hash {
            return Err("the ask changed since you opened it; reload to see the new version".into());
        }
        if ask.state() != maestro_core::ask::AskState::Open {
            return Err("the ask is no longer open".into());
        }
        if ask.is_expired_at(maestro_store::views::timestamp_us(maestro_store::views::now())) {
            return Err("the ask has expired".into());
        }
        let option = ask.options.iter().find(|o| o.id == req.option).ok_or("that is not one of the ask's options")?;
        if req.note.chars().count() > 2000 {
            return Err("the note is longer than 2000 characters".into());
        }
        let intent = Intent::answer(&req.ledger, &req.handle, &req.hash, &option.id, Some(&req.note));
        let nonce = passkey::nonce();
        let challenge = passkey::challenge(&intent.canonical(), &nonce);
        let session = ask.origin.as_ref().and_then(|o| o.session.clone());
        let expires_at_us = ask.expires_at_us();
        self.keep_answer(
            &nonce,
            &req.ledger,
            &req.handle,
            Pending::Answer {
                intent,
                label: option.label.clone(),
                session,
                expires_at_us,
                challenge: challenge.clone(),
                at: Instant::now(),
            },
        );
        let matching: Vec<&passkey::Credential> =
            keyring.credentials.iter().filter(|c| c.rp_id == self.party.id).collect();
        let ids: Vec<&str> = matching.iter().map(|c| c.id.as_str()).collect();
        let descriptors: Vec<serde_json::Value> = matching
            .iter()
            .map(|c| {
                let transports: Vec<&str> = if c.transports.is_empty() {
                    vec!["internal"]
                } else {
                    c.transports.iter().map(String::as_str).collect()
                };
                serde_json::json!({ "id": c.id, "transports": transports })
            })
            .collect();
        Ok(serde_json::json!({
            "nonce": nonce,
            "challenge": challenge,
            "rp_id": self.party.id,
            "credentials": ids,
            "credential_descriptors": descriptors,
        }))
    }

    /// Start a passkey-signed dismiss (archive without answer): the ask must be open with the
    /// exact entry hash the page showed. Returns the challenge the passkey signs, bound to
    /// `(verb="ask.dismiss", ledger, handle, hash, optional note)`.
    pub fn dismiss_begin(&self, store: &maestro_store::Store, req: &DismissBegin) -> Result<serde_json::Value, String> {
        let keyring = Keyring::load(&self.dir)?;
        if keyring.credentials.is_empty() {
            return Err("no passkey is set up yet".into());
        }
        let matching: Vec<&passkey::Credential> =
            keyring.credentials.iter().filter(|c| c.rp_id == self.party.id).collect();
        if matching.is_empty() {
            return Err("no passkey is set up for this address".into());
        }
        let ledger = store.ask_ledger_overlay(&req.ledger)?.ok_or("no such ledger")?;
        let ask = maestro_store::answer::find(&ledger, &maestro_store::answer::Select { handle: &req.handle })
            .map_err(|e| e.to_string())?;
        if req.hash != ask.hash() {
            return Err("the ask changed since you opened it; reload to see the new version".into());
        }
        if !matches!(ask.state(), maestro_core::ask::AskState::Open) {
            return Err("the ask is no longer open".into());
        }
        if req.note.chars().count() > 2000 {
            return Err("the reason is longer than 2000 characters".into());
        }
        let intent = Intent::dismiss(&req.ledger, &req.handle, &req.hash, Some(&req.note));
        let nonce = passkey::nonce();
        let challenge = passkey::challenge(&intent.canonical(), &nonce);
        self.keep_answer(
            &nonce,
            &req.ledger,
            &req.handle,
            Pending::Answer {
                intent,
                label: "Dismissed without answer".into(),
                session: None,
                expires_at_us: None,
                challenge: challenge.clone(),
                at: Instant::now(),
            },
        );
        let ids: Vec<&str> = matching.iter().map(|c| c.id.as_str()).collect();
        let descriptors: Vec<serde_json::Value> = matching
            .iter()
            .map(|c| {
                let transports: Vec<&str> = if c.transports.is_empty() {
                    vec!["internal"]
                } else {
                    c.transports.iter().map(String::as_str).collect()
                };
                serde_json::json!({ "id": c.id, "transports": transports })
            })
            .collect();
        Ok(serde_json::json!({
            "nonce": nonce,
            "challenge": challenge,
            "rp_id": self.party.id,
            "credentials": ids,
            "credential_descriptors": descriptors,
        }))
    }

    /// Bind an abandonment to the instance and reason the owner will sign.
    pub fn abandon_begin(&self, req: &AbandonBegin) -> Result<serde_json::Value, String> {
        let keyring = Keyring::load(&self.dir)?;
        let ids: Vec<&str> =
            keyring.credentials.iter().filter(|c| c.rp_id == self.party.id).map(|c| c.id.as_str()).collect();
        if ids.is_empty() {
            return Err("no passkey is set up for this address".into());
        }
        maestro_flow::InstanceId::new(&req.instance).map_err(|e| e.to_string())?;
        let reason = req.reason.trim();
        if reason.is_empty() || reason.chars().count() > 2000 {
            return Err("a reason of at most 2000 characters is required".into());
        }
        let intent = Intent::abandon(&req.instance, reason);
        let nonce = passkey::nonce();
        let challenge = passkey::challenge(&intent.canonical(), &nonce);
        self.keep(
            &nonce,
            Pending::Answer {
                intent,
                label: "Abandon this flow instance".into(),
                session: None,
                expires_at_us: None,
                challenge: challenge.clone(),
                at: Instant::now(),
            },
        );
        Ok(serde_json::json!({ "nonce": nonce, "challenge": challenge, "rp_id": self.party.id, "credentials": ids }))
    }

    /// Finish an answer: the assertion must verify over the challenge. The answer is then held for
    /// the undo window and written by a background task.
    pub fn answer_finish(&self, nonce: &str, a: &Assertion, now: jiff::Timestamp) -> Result<Receipt, String> {
        self.finish_signed(nonce, a, now, false)
    }

    /// Finish a passkey-signed dismiss: only accepts a challenge begun with [`Self::dismiss_begin`].
    pub fn dismiss_finish(&self, nonce: &str, a: &Assertion, now: jiff::Timestamp) -> Result<Receipt, String> {
        self.finish_signed(nonce, a, now, true)
    }

    fn finish_signed(
        &self,
        nonce: &str,
        a: &Assertion,
        now: jiff::Timestamp,
        expect_dismiss: bool,
    ) -> Result<Receipt, String> {
        let Some(Pending::Answer { intent, label, session, expires_at_us, challenge, .. }) = self.take(nonce) else {
            return Err("that answer request expired; answer again".into());
        };
        if expect_dismiss && intent.verb != "ask.dismiss" {
            return Err("that request is not a dismiss".into());
        }
        if !expect_dismiss && intent.verb == "ask.dismiss" {
            return Err("that dismiss request must finish on the dismiss endpoint".into());
        }
        if !expect_dismiss
            && let Some(exp_us) = expires_at_us
            && exp_us <= maestro_store::views::timestamp_us(now)
        {
            return Err("the ask has expired".into());
        }
        let keyring = Keyring::load(&self.dir)?;
        let cred = passkey::verify(&self.party, &keyring, &challenge, a)?;
        let receipt = Receipt {
            id: passkey::nonce()[..16].to_string(),
            intent,
            label,
            stage: Stage::Signed,
            signed_at: now.strftime("%Y-%m-%dT%H:%M:%SZ").to_string(),
            applies_at_ms: now.as_millisecond() + answers::UNDO.as_millis() as i64,
            commit: None,
            woke: None,
            delivery: None,
            landing: None,
            error: None,
        };
        let by = format!("owner (passkey {})", &cred.id[..cred.id.len().min(8)]);
        // Durable before acknowledged: a restart inside or after the window resumes it.
        let pending = answers::Pending {
            receipt: receipt.clone(),
            assertion: a.clone(),
            nonce: nonce.to_string(),
            by: by.clone(),
            session: session.clone(),
        };
        answers::persist(&self.dir, &pending)?;
        if let Err(e) = answers::log(&self.dir, &receipt) {
            answers::settle(&self.dir, &receipt.id);
            return Err(e);
        }
        self.book.put(receipt.clone());
        let (owner, id, assertion, nonce) = (self.clone(), receipt.id.clone(), a.clone(), nonce.to_string());
        tokio::spawn(async move {
            tokio::time::sleep(answers::UNDO).await;
            let _ = tokio::task::spawn_blocking(move || {
                answers::apply(&owner.writer, &owner.book, &id, &assertion, &nonce, &by, session.as_deref())
            })
            .await;
        });
        Ok(receipt)
    }
}

#[derive(Debug, Clone, serde::Deserialize)]
pub struct AbandonBegin {
    pub instance: String,
    pub reason: String,
}

/// What the page sends to start an answer.
#[derive(Debug, Clone, serde::Deserialize)]
pub struct AnswerBegin {
    pub ledger: String,
    pub handle: String,
    pub hash: String,
    pub option: String,
    #[serde(default)]
    pub note: String,
}

/// What the page sends to start a passkey-signed dismiss (archive without answer).
#[derive(Debug, Clone, serde::Deserialize)]
pub struct DismissBegin {
    pub ledger: String,
    pub handle: String,
    pub hash: String,
    #[serde(default)]
    pub note: String,
}

/// A setup code a person can read off a log and type on a phone: eight characters from an
/// alphabet with no look-alikes (no 0, O, 1 or I) and no punctuation.
fn setup_code() -> String {
    const ALPHABET: &[u8; 32] = b"ABCDEFGHJKLMNPQRSTUVWXYZ23456789";
    let mut b = [0u8; 8];
    getrandom::fill(&mut b).expect("the system's random source");
    b.iter().map(|x| char::from(ALPHABET[usize::from(x % 32)])).collect()
}

fn constant_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::passkey::tests::{keyring, party, sign};

    fn owner_writer(dir: &std::path::Path) -> Writer {
        Writer {
            workspace: dir.join("ws"),
            asks: ".control/asks".into(),
            checkout: dir.join("co"),
            owner_dir: dir.join("owner"),
            t3: None,
            t3_registry: None,
            fallback_thread: None,
            remote: false,
        }
    }

    fn owner(dir: &std::path::Path) -> Owner {
        let writer = Writer {
            workspace: dir.join("ws"),
            asks: ".control/asks".into(),
            checkout: dir.join("co"),
            owner_dir: dir.join("owner"),
            t3: None,
            t3_registry: None,
            fallback_thread: None,
            remote: false,
        };
        Owner::new(party(), dir.join("owner"), writer)
    }

    #[test]
    fn push_change_needs_its_own_passkey_proof_and_cannot_be_replayed() {
        use crate::push::Change;
        let dir = tempfile::tempdir().unwrap();
        let owner = owner(dir.path());
        keyring().save(&owner.dir).unwrap();
        let sub = webpush::UserAgent::generate().subscription("https://web.push.apple.com/test");
        let begin = owner.push_begin(Change::Subscribe { subscription: sub.clone() }).unwrap();
        let nonce = begin["nonce"].as_str().unwrap();
        let challenge = begin["challenge"].as_str().unwrap();
        assert!(owner.push_finish(nonce, &sign("another action")).is_err());
        assert!(owner.push_finish(nonce, &sign(challenge)).is_err());

        let begin = owner.push_begin(Change::Subscribe { subscription: sub.clone() }).unwrap();
        let nonce = begin["nonce"].as_str().unwrap();
        let assertion = sign(begin["challenge"].as_str().unwrap());
        let Change::Subscribe { subscription } = owner.push_finish(nonce, &assertion).unwrap() else {
            panic!("expected signed subscription");
        };
        assert_eq!(subscription, sub);
        assert!(owner.push_finish(nonce, &assertion).is_err());

        let removed = owner.push_begin(Change::Unsubscribe { endpoint: sub.endpoint }).unwrap();
        assert!(owner.push_finish(removed["nonce"].as_str().unwrap(), &assertion).is_err());
    }

    #[tokio::test]
    async fn signed_abandonment_waits_for_undo_and_undo_appends_nothing() {
        let d = tempfile::tempdir().unwrap();
        let o = owner(d.path());
        keyring().save(&o.dir).unwrap();
        std::fs::create_dir_all(o.writer.workspace.join(".broomva")).unwrap();
        let root = crate::flow::flows_root(&o.writer.workspace).unwrap();
        let host = crate::flow::host_id().unwrap();
        let mut ledger = maestro_flow::Ledger::open(&root, &host, maestro_flow::Options::default()).unwrap();
        let me = maestro_core::session::VerifiedSession::new(
            "t3:-/test".parse().unwrap(),
            d.path().to_string_lossy(),
            None,
            None,
            vec![],
        )
        .with_owner_marker("owner-marker");
        let flow = maestro_flow::kernel::compile(
            "flow: example\nversion: 1\nnodes:\n  step: {class: work, verify: ['true']}\n",
        )
        .unwrap();
        let first = maestro_flow::kernel::start(&mut ledger, &me, &flow, serde_json::json!({})).unwrap().instance;
        let second = maestro_flow::kernel::start(&mut ledger, &me, &flow, serde_json::json!({})).unwrap().instance;
        drop(ledger);
        let signed = |instance: &maestro_flow::InstanceId| {
            let begin = o
                .abandon_begin(&AbandonBegin { instance: instance.to_string(), reason: "finished elsewhere".into() })
                .unwrap();
            let nonce = begin["nonce"].as_str().unwrap();
            let challenge = begin["challenge"].as_str().unwrap();
            o.answer_finish(nonce, &sign(challenge), jiff::Timestamp::now()).unwrap()
        };
        let undone = signed(&first);
        let applied = signed(&second);
        o.undo(&undone.id, jiff::Timestamp::now().as_millisecond()).unwrap();
        let read = || maestro_flow::Reader::new(&root, maestro_flow::Options::default()).unwrap();
        assert_eq!(read().lock().unwrap().log(&second).unwrap().events.len(), 1);
        tokio::time::sleep(answers::UNDO + Duration::from_millis(500)).await;
        assert_eq!(read().lock().unwrap().log(&first).unwrap().events.len(), 1);
        let log = read().lock().unwrap().log(&second).unwrap();
        assert_eq!(log.events.len(), 2);
        assert_eq!(log.events[1].kind, "Abandoned");
        let by = log.events[1].body["by"].as_str().unwrap();
        assert!(by.starts_with("owner (passkey "));
        assert_eq!(o.receipt(&applied.id).unwrap().stage, Stage::Written);
        // Recovery retries the same signed receipt if the daemon stopped after append.
        o.book.put(applied.clone());
        answers::apply(&o.writer, &o.book, &applied.id, &sign("unused"), "unused", by, None);
        assert_eq!(o.receipt(&applied.id).unwrap().stage, Stage::Written);
        assert_eq!(read().lock().unwrap().log(&second).unwrap().events.len(), 2);
    }

    #[test]
    fn setup_needs_the_printed_code_and_closes_once_a_passkey_is_set_up() {
        let d = tempfile::tempdir().unwrap();
        let o = owner(d.path());
        let code = o.setup_code().unwrap();
        assert!(o.enroll_begin("WRONG123").is_err());
        assert!(o.enroll_begin(&code.to_lowercase()).is_ok());
        keyring().save(&o.dir).unwrap();
        assert!(o.enroll_begin(&code).is_err(), "closed once a passkey exists");
        assert_eq!(o.state(), maestro_view::render::Owner::Ready);
    }

    #[test]
    fn an_answer_is_accepted_only_with_a_signature_over_its_own_challenge() {
        let d = tempfile::tempdir().unwrap();
        let o = owner(d.path());
        keyring().save(&o.dir).unwrap();
        let intent = Intent::answer("t.yaml", "a", "h", "no", None);
        let nonce = passkey::nonce();
        let challenge = passkey::challenge(&intent.canonical(), &nonce);
        let keep = |n: &str, c: &str| {
            o.keep(
                n,
                Pending::Answer {
                    intent: intent.clone(),
                    label: "No".into(),
                    session: None,
                    expires_at_us: None,
                    challenge: c.into(),
                    at: Instant::now(),
                },
            )
        };
        // A signature over another challenge is refused, and the request is spent.
        keep(&nonce, &challenge);
        let now = jiff::Timestamp::from_second(1_800_000_000).unwrap();
        assert!(o.answer_finish(&nonce, &sign("another"), now).is_err());
        assert!(o.answer_finish(&nonce, &sign(&challenge), now).is_err(), "a spent request");
        // A nonce never issued is refused.
        assert!(o.answer_finish("never", &sign(&challenge), now).is_err());
    }

    #[test]
    fn answer_begin_accepts_an_open_ask_on_the_ledger_branch() {
        let d = tempfile::tempdir().unwrap();
        let ws = d.path().join("ws");
        std::fs::create_dir_all(ws.join(".control/asks")).unwrap();
        std::fs::write(ws.join(".control/asks/main.yaml"), "asks: []\n").unwrap();
        let git = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .arg("-C")
                .arg(&ws)
                .args(["-c", "user.name=Test", "-c", "user.email=test@example.invalid", "-c", "commit.gpgsign=false"])
                .args(args)
                .output()
                .unwrap();
            assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        };
        git(&["init", "-q", "-b", "main"]);
        git(&["add", "."]);
        git(&["commit", "-qm", "main"]);
        git(&["checkout", "-qb", "maestro/ledger"]);
        std::fs::write(
            ws.join(".control/asks/branch.yaml"),
            "asks:\n  - id: a\n    ask: Go?\n    options:\n      - id: yes\n        label: Yes\n",
        )
        .unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "file"]);
        git(&["checkout", "-q", "main"]);
        let mut paths = maestro_store::Paths::under(d.path());
        paths.workspace = ws;
        let store = maestro_store::Store::new(paths, maestro_store::TreeSource::GitRev("main".into()));
        let row =
            store.asks().data.unwrap().into_iter().find(|l| l.file == "branch.yaml").unwrap().ledger.asks.remove(0);
        let o = owner(d.path());
        keyring().save(&o.dir).unwrap();
        let req = AnswerBegin {
            ledger: "branch.yaml".into(),
            handle: "a".into(),
            hash: row.hash(),
            option: "yes".into(),
            note: String::new(),
        };
        assert!(o.answer_begin(&store, &req).is_ok());
    }

    #[test]
    fn one_daemon_holds_the_owner_role() {
        let d = tempfile::tempdir().unwrap();
        let first = owner(d.path());
        let second = Owner::claim(party(), d.path().join("owner"), first.writer.clone());
        assert!(second.is_err(), "a second daemon on the same owner directory");
        drop(first);
        // Free once the first is gone. A child another test forks may hold the descriptor for an
        // instant before its exec closes it, so the claim is tried for up to a second.
        let third = (0..20).find_map(|_| {
            Owner::claim(party(), d.path().join("owner"), owner_writer(d.path()))
                .map_err(|_| std::thread::sleep(std::time::Duration::from_millis(50)))
                .ok()
        });
        assert!(third.is_some(), "free once the first is gone");
    }

    #[test]
    fn an_undo_is_on_disk_before_it_is_acknowledged_and_a_restart_honours_it() {
        let d = tempfile::tempdir().unwrap();
        let o = owner(d.path());
        let receipt = Receipt {
            id: "r1AAAAAAAAAAAAAA".into(),
            intent: Intent::answer("t.yaml", "a", "h", "no", None),
            label: "No".into(),
            stage: Stage::Signed,
            signed_at: "t".into(),
            applies_at_ms: i64::MAX,
            commit: None,
            woke: None,
            delivery: None,
            landing: None,
            error: None,
        };
        o.book.put(receipt.clone());
        let a = crate::passkey::tests::sign("c");
        answers::persist(
            &o.dir,
            &answers::Pending { receipt, assertion: a, nonce: "n".into(), by: "o".into(), session: None },
        )
        .unwrap();
        o.undo("r1AAAAAAAAAAAAAA", 0).unwrap();
        assert!(answers::undone(&o.dir, "r1AAAAAAAAAAAAAA"));
        // A repeated undo keeps the first one's record.
        o.undo("r1AAAAAAAAAAAAAA", 0).unwrap();
        assert!(answers::undone(&o.dir, "r1AAAAAAAAAAAAAA"), "a second undo withdrew the first");
        // The write, here or after a restart, finds the marker and writes nothing.
        let r = answers::write(
            &o.writer,
            &o.book.get("r1AAAAAAAAAAAAAA").unwrap(),
            &crate::passkey::tests::sign("c"),
            "n",
            "o",
        );
        assert_eq!(r, Err(answers::UNDONE.to_string()));
    }

    #[test]
    fn an_expired_request_is_refused_even_unused() {
        let d = tempfile::tempdir().unwrap();
        let o = owner(d.path());
        keyring().save(&o.dir).unwrap();
        let intent = Intent::answer("t.yaml", "a", "h", "no", None);
        let challenge = passkey::challenge(&intent.canonical(), "old");
        let at = Instant::now().checked_sub(CHALLENGE_TTL + Duration::from_secs(1)).expect("a clock past the TTL");
        // Inserted directly, so no newer request prunes it first.
        o.pending.lock().unwrap().insert(
            "old".into(),
            Pending::Answer {
                intent,
                label: "No".into(),
                session: None,
                expires_at_us: None,
                challenge: challenge.clone(),
                at,
            },
        );
        let now = jiff::Timestamp::from_second(1_800_000_000).unwrap();
        assert!(o.answer_finish("old", &sign(&challenge), now).is_err());
    }

    #[test]
    fn a_receipt_id_that_is_not_one_touches_no_file() {
        let d = tempfile::tempdir().unwrap();
        let o = owner(d.path());
        for bad in ["../../escape", "a/b", "", "AAAAAAAAAAAAAAA/", "AAAAAAAAAAAAAAAAA"] {
            assert!(o.undo(bad, 0).is_err(), "{bad:?}");
        }
        assert!(!d.path().join("escape.undo").exists() && !d.path().join("owner/escape.undo").exists());
        assert!(answers::valid_id("Ab-_0123456789xy"));
        // The marker writer refuses such an id itself, before any path is built from it.
        assert!(answers::mark_undone(&o.dir, "../../escape").is_err());
        assert!(!d.path().join("escape.undo").exists(), "a marker was written outside the owner folder");
    }

    #[test]
    fn a_passkey_for_another_address_does_not_make_answering_ready() {
        let d = tempfile::tempdir().unwrap();
        let o = owner(d.path());
        let mut k = keyring();
        k.credentials[0].rp_id = "old.example".into();
        k.save(&o.dir).unwrap();
        assert_eq!(o.state(), maestro_view::render::Owner::Enroll);
    }

    #[test]
    fn a_setup_code_has_no_look_alikes_or_punctuation() {
        for _ in 0..200 {
            let c = setup_code();
            assert_eq!(c.len(), 8);
            assert!(c.bytes().all(|b| b"ABCDEFGHJKLMNPQRSTUVWXYZ23456789".contains(&b)), "{c}");
        }
    }

    #[test]
    fn codes_compare_in_constant_time_and_exactly() {
        assert!(constant_eq(b"ABCD", b"ABCD"));
        assert!(!constant_eq(b"ABCD", b"ABCE"));
        assert!(!constant_eq(b"ABC", b"ABCD"));
    }

    #[test]
    fn answer_begin_emits_internal_transport_descriptors_and_caps_prefetch_challenges() {
        let d = tempfile::tempdir().unwrap();
        let o = owner(d.path());
        keyring().save(&o.dir).unwrap();
        let asks = o.writer.workspace.join(".broomva/asks");
        std::fs::create_dir_all(&asks).unwrap();
        std::fs::write(
            asks.join("demo.yaml"),
            "asks:\n  - id: q1\n    headline: Ship?\n    ask: Ship now?\n    options:\n      - id: go\n        label: Go\n",
        )
        .unwrap();
        let mut paths = maestro_store::Paths::under(d.path());
        paths.workspace = o.writer.workspace.clone();
        let store = maestro_store::Store::new(paths, maestro_store::TreeSource::WorkingTree);
        let ledger = store.ask_ledger("demo.yaml").unwrap().unwrap();
        let ask = &ledger.asks[0];
        let mut last = serde_json::Value::Null;
        for _ in 0..6 {
            last = o
                .answer_begin(
                    &store,
                    &AnswerBegin {
                        ledger: "demo.yaml".into(),
                        handle: ask.handle().into(),
                        hash: ask.hash().to_string(),
                        option: "go".into(),
                        note: String::new(),
                    },
                )
                .unwrap();
        }
        let descs = last["credential_descriptors"].as_array().unwrap();
        assert_eq!(descs.len(), 1);
        assert_eq!(descs[0]["transports"], serde_json::json!(["internal"]));
        let pending_count = o.pending.lock().unwrap().len();
        assert!(pending_count <= 4, "pre-fetched challenges must be capped, got {pending_count}");
    }

    #[test]
    fn parse_thread_id_accepts_t3_ids_and_rejects_option_flags() {
        assert_eq!(parse_thread_id("env/a6ede81a-0170"), Some("a6ede81a-0170".into()));
        assert_eq!(parse_thread_id("t3:env/mcp:abc-1"), Some("mcp:abc-1".into()));
        assert_eq!(parse_thread_id("a6ede81a"), Some("a6ede81a".into()));
        assert_eq!(parse_thread_id("--help"), None);
        assert_eq!(parse_thread_id("env/-flag"), None);
        assert_eq!(parse_thread_id("."), None);
        assert_eq!(parse_thread_id(".."), None);
        assert_eq!(parse_thread_id(""), None);
    }
    #[tokio::test]
    async fn dismiss_passkey_flow_binds_hash_prevents_replay_and_cross_endpoint_misuse() {
        let d = tempfile::tempdir().unwrap();
        let o = owner(d.path());
        keyring().save(&o.dir).unwrap();
        let asks = o.writer.workspace.join(".broomva/asks");
        std::fs::create_dir_all(&asks).unwrap();
        std::fs::write(
            asks.join("demo.yaml"),
            "\
asks:
  - id: q1
    headline: Ship?
    ask: Ship now?
    options:
      - id: go
        label: Go
  - id: no-opts
    headline: Optionless ask
    ask: Open without options
  - id: old-ttl
    headline: Expired ask
    ask: Already expired
    expires_at: \"2020-01-01T00:00:00Z\"
    options:
      - id: go
        label: Go
",
        )
        .unwrap();
        let mut paths = maestro_store::Paths::under(d.path());
        paths.workspace = o.writer.workspace.clone();
        let store = maestro_store::Store::new(paths, maestro_store::TreeSource::WorkingTree);
        let ledger = store.ask_ledger("demo.yaml").unwrap().unwrap();
        let q1 = &ledger.asks[0];
        let no_opts = &ledger.asks[1];
        let old_ttl = &ledger.asks[2];
        let now = jiff::Timestamp::from_second(1_800_000_000).unwrap();

        // 1. Wrong hash rejected.
        let err = o
            .dismiss_begin(
                &store,
                &DismissBegin {
                    ledger: "demo.yaml".into(),
                    handle: "q1".into(),
                    hash: "badhash".into(),
                    note: "".into(),
                },
            )
            .unwrap_err();
        assert!(err.contains("changed since you opened it"), "{err}");

        // 2. Happy path dismiss_begin -> sign -> dismiss_finish.
        let begin = o
            .dismiss_begin(
                &store,
                &DismissBegin {
                    ledger: "demo.yaml".into(),
                    handle: "q1".into(),
                    hash: q1.hash().to_string(),
                    note: "not needed anymore".into(),
                },
            )
            .unwrap();
        let nonce = begin["nonce"].as_str().unwrap().to_string();
        let challenge = begin["challenge"].as_str().unwrap().to_string();
        let assertion = sign(&challenge);

        // Cross-endpoint rejection: answer_finish refuses a dismiss challenge (and consumes the nonce).
        let begin2 = o
            .dismiss_begin(
                &store,
                &DismissBegin {
                    ledger: "demo.yaml".into(),
                    handle: "q1".into(),
                    hash: q1.hash().to_string(),
                    note: "not needed anymore".into(),
                },
            )
            .unwrap();
        let n2 = begin2["nonce"].as_str().unwrap().to_string();
        let c2 = begin2["challenge"].as_str().unwrap().to_string();
        assert!(o.answer_finish(&n2, &sign(&c2), now).is_err(), "answer_finish must refuse ask.dismiss");

        // Finish on dismiss_finish succeeds and binds verb=ask.dismiss + note.
        let receipt = o.dismiss_finish(&nonce, &assertion, now).unwrap();
        assert_eq!(receipt.stage, Stage::Signed);
        assert_eq!(receipt.intent.verb, "ask.dismiss");
        assert_eq!(receipt.intent.ledger, "demo.yaml");
        assert_eq!(receipt.intent.handle, "q1");
        assert_eq!(receipt.intent.hash, q1.hash());
        assert_eq!(receipt.intent.note.as_deref(), Some("not needed anymore"));

        // 3. Replay of the same nonce/assertion is rejected.
        assert!(o.dismiss_finish(&nonce, &assertion, now).is_err(), "replayed assertion must fail");

        // 4. An assertion signed over a different challenge (e.g. another ask) is rejected.
        let begin_other = o
            .dismiss_begin(
                &store,
                &DismissBegin {
                    ledger: "demo.yaml".into(),
                    handle: "no-opts".into(),
                    hash: no_opts.hash().to_string(),
                    note: String::new(),
                },
            )
            .unwrap();
        let n_other = begin_other["nonce"].as_str().unwrap().to_string();
        assert!(
            o.dismiss_finish(&n_other, &assertion, now).is_err(),
            "assertion bound to q1 must not verify for no-opts"
        );

        // 5. Optionless ask can be dismissed cleanly with its own signed challenge.
        let begin_no_opts = o
            .dismiss_begin(
                &store,
                &DismissBegin {
                    ledger: "demo.yaml".into(),
                    handle: "no-opts".into(),
                    hash: no_opts.hash().to_string(),
                    note: String::new(),
                },
            )
            .unwrap();
        let r_no_opts = o
            .dismiss_finish(
                begin_no_opts["nonce"].as_str().unwrap(),
                &sign(begin_no_opts["challenge"].as_str().unwrap()),
                now,
            )
            .unwrap();
        assert_eq!(r_no_opts.intent.verb, "ask.dismiss");
        assert_eq!(r_no_opts.intent.note, None);

        // 6. Answer challenge cannot finish on dismiss_finish.
        let ans_begin = o
            .answer_begin(
                &store,
                &AnswerBegin {
                    ledger: "demo.yaml".into(),
                    handle: "q1".into(),
                    hash: q1.hash().to_string(),
                    option: "go".into(),
                    note: String::new(),
                },
            )
            .unwrap();
        assert!(
            o.dismiss_finish(
                ans_begin["nonce"].as_str().unwrap(),
                &sign(ans_begin["challenge"].as_str().unwrap()),
                now,
            )
            .is_err(),
            "dismiss_finish must refuse ask.answer"
        );

        // 7. Expired ask is refused by answer_begin.
        let exp_err = o
            .answer_begin(
                &store,
                &AnswerBegin {
                    ledger: "demo.yaml".into(),
                    handle: "old-ttl".into(),
                    hash: old_ttl.hash().to_string(),
                    option: "go".into(),
                    note: String::new(),
                },
            )
            .unwrap_err();
        assert!(exp_err.contains("expired"), "{exp_err}");
    }

    #[tokio::test]
    async fn prefetched_answer_challenge_is_refused_if_ask_expires_before_finish() {
        let d = tempfile::tempdir().unwrap();
        let o = owner(d.path());
        keyring().save(&o.dir).unwrap();
        let asks = o.writer.workspace.join(".broomva/asks");
        std::fs::create_dir_all(&asks).unwrap();
        std::fs::write(
            asks.join("ttl.yaml"),
            "\
asks:
  - id: bounded
    headline: Time-bounded ask
    ask: Answer before deadline
    expires_at: \"2099-01-01T00:00:00Z\"
    options:
      - id: yes
        label: Yes
",
        )
        .unwrap();
        let mut paths = maestro_store::Paths::under(d.path());
        paths.workspace = o.writer.workspace.clone();
        let store = maestro_store::Store::new(paths, maestro_store::TreeSource::WorkingTree);
        let ledger = store.ask_ledger("ttl.yaml").unwrap().unwrap();
        let ask = &ledger.asks[0];

        // Prefetch challenge while still before expires_at.
        let begin = o
            .answer_begin(
                &store,
                &AnswerBegin {
                    ledger: "ttl.yaml".into(),
                    handle: "bounded".into(),
                    hash: ask.hash().to_string(),
                    option: "yes".into(),
                    note: String::new(),
                },
            )
            .unwrap();
        let nonce = begin["nonce"].as_str().unwrap();
        let assertion = sign(begin["challenge"].as_str().unwrap());

        // Finishing at or after expires_at must be refused even though the challenge was prefetched.
        let at_expiry: jiff::Timestamp = "2099-01-01T00:00:00Z".parse().unwrap();
        let err = o.answer_finish(nonce, &assertion, at_expiry).unwrap_err();
        assert!(err.contains("expired"), "expected expiry refusal, got: {err}");

        // Finishing strictly before expires_at succeeds.
        let begin2 = o
            .answer_begin(
                &store,
                &AnswerBegin {
                    ledger: "ttl.yaml".into(),
                    handle: "bounded".into(),
                    hash: ask.hash().to_string(),
                    option: "yes".into(),
                    note: String::new(),
                },
            )
            .unwrap();
        let before_expiry: jiff::Timestamp = "2098-12-31T23:59:59Z".parse().unwrap();
        let ok = o
            .answer_finish(
                begin2["nonce"].as_str().unwrap(),
                &sign(begin2["challenge"].as_str().unwrap()),
                before_expiry,
            )
            .unwrap();
        assert_eq!(ok.stage, Stage::Signed);
    }
}
