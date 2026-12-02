//! Who drives a session, what runs it, and where.
//!
//! Three names, as the fleet ADR (broomva/workspace
//! `docs/adrs/2026-10-19-fleet-runtime-boundaries.html`) fixes them:
//!
//! - a [`Surface`] drives a session: Paseo, T3, or [`Surface::Direct`] for a bare
//!   harness process (`claude -p`, `codex exec`, wave, persist, launchd);
//! - a [`Harness`] executes tools and loads hooks: Claude Code, Codex, Gemini, agy;
//! - a [`NodeId`] names the tailnet machine.
//!
//! Every session Maestro names is namespaced by its surface, so a T3 thread id never
//! stands in for a Paseo agent id. Capabilities split the same way: what a surface can
//! do to a session, and what a harness can do inside one.

use serde::{Deserialize, Serialize};
use std::fmt;

/// What drives a session: starts it, sends into it, stops it.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Surface {
    Paseo,
    T3,
    /// A bare harness process with no orchestrator around it: `claude -p`, `codex exec`,
    /// wave, persist, launchd.
    Direct,
    #[serde(untagged)]
    Other(String),
}

impl Surface {
    pub const KNOWN: [Surface; 3] = [Surface::Paseo, Surface::T3, Surface::Direct];

    pub fn as_str(&self) -> &str {
        match self {
            Self::Paseo => "paseo",
            Self::T3 => "t3",
            Self::Direct => "direct",
            Self::Other(s) => s,
        }
    }
}

impl std::str::FromStr for Surface {
    type Err = std::convert::Infallible;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Ok(match s {
            "paseo" => Self::Paseo,
            "t3" => Self::T3,
            "direct" => Self::Direct,
            other => Self::Other(other.to_string()),
        })
    }
}

/// What executes tools and loads hooks inside a session.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Harness {
    ClaudeCode,
    Codex,
    Gemini,
    Agy,
    #[serde(untagged)]
    Other(String),
}

impl Harness {
    pub const KNOWN: [Harness; 4] = [Harness::ClaudeCode, Harness::Codex, Harness::Gemini, Harness::Agy];

    pub fn as_str(&self) -> &str {
        match self {
            Self::ClaudeCode => "claude-code",
            Self::Codex => "codex",
            Self::Gemini => "gemini",
            Self::Agy => "agy",
            Self::Other(s) => s,
        }
    }
}

impl std::str::FromStr for Harness {
    type Err = std::convert::Infallible;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Ok(match s {
            "claude-code" | "claude" => Self::ClaudeCode,
            "codex" => Self::Codex,
            "gemini" => Self::Gemini,
            "agy" => Self::Agy,
            other => Self::Other(other.to_string()),
        })
    }
}

/// A tailnet machine, by its Tailscale stable node ID (`Self.ID` in `tailscale status --json`).
/// The fleet ADR binds a machine by this ID because names change and the WireGuard key
/// rotates on re-authentication.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct NodeId(pub String);

impl fmt::Display for NodeId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// This machine as Maestro reports it: the stable ID, and its MagicDNS label for people.
/// A report, not a proof: under the fleet ADR the change-plane authority, not Maestro,
/// checks a caller's ID through `tailscale whois`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Node {
    pub id: NodeId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

impl Node {
    /// From `tailscale status --json`: `Self.ID`, and the first label of `Self.DNSName`
    /// (`carloss-macbook-pro.tailf3e897.ts.net.` names `carloss-macbook-pro`). No ID, no node.
    pub fn from_tailscale_status(status: &serde_json::Value) -> Option<Self> {
        let me = status.get("Self")?;
        let id = me.get("ID")?.as_str()?.trim();
        if id.is_empty() {
            // A blank ID is no node; a name alone is not an identity.
            return None;
        }
        let name = me
            .get("DNSName")
            .and_then(|d| d.as_str())
            .and_then(|d| d.split('.').next())
            .map(|l| l.trim().to_lowercase())
            .filter(|l| !l.is_empty());
        Some(Self { id: NodeId(id.to_string()), name })
    }
}

/// `{surface, environment, id}`, e.g. `t3:local/6ff25f7c` or `paseo:-/ae7d9f21`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct SessionRef {
    pub surface: Surface,
    /// Surface-specific scope: a T3 environment id, a Paseo daemon.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub environment: Option<String>,
    pub id: String,
}

impl fmt::Display for SessionRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}/{}", self.surface.as_str(), self.environment.as_deref().unwrap_or("-"), self.id)
    }
}

impl SessionRef {
    /// This session with a T3 environment alias made canonical (BRO-3846): `local` and `-` (none)
    /// both name this host's T3, so they become `host_environment`, the environment id this host's
    /// registry reports. Any other environment, and every other surface, is left as it is, so a
    /// session of another T3 environment never matches this host's.
    pub fn canonical(&self, host_environment: Option<&str>) -> SessionRef {
        if self.surface != Surface::T3 {
            return self.clone();
        }
        match self.environment.as_deref() {
            None | Some("local") | Some("-") => SessionRef {
                surface: Surface::T3,
                environment: host_environment.map(str::to_string),
                id: self.id.clone(),
            },
            Some(_) => self.clone(),
        }
    }
}

impl std::str::FromStr for SessionRef {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let (surface, rest) = s.split_once(':').ok_or_else(|| format!("expected surface:env/id, got `{s}`"))?;
        let (env, id) = match rest.split_once('/') {
            Some((env, id)) => (Some(env).filter(|e| *e != "-").map(str::to_string), id),
            None => (None, rest),
        };
        if id.is_empty() {
            return Err(format!("empty session id in `{s}`"));
        }
        let Ok(surface) = surface.parse();
        Ok(Self { surface, environment: env, id: id.into() })
    }
}

/// What a surface can do to a session. Maestro plans against capabilities, never names.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SurfaceCapabilities {
    /// Start a new session with a brief.
    pub launch: bool,
    /// Deliver a message into a running session.
    pub send: bool,
    pub interrupt: bool,
    pub archive: bool,
    /// Run a prompt on a schedule bound to a session.
    pub schedule: bool,
}

/// What a harness can do inside a session.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HarnessCapabilities {
    /// Add context at session start or per prompt (hooks or equivalent).
    pub inject_context: bool,
    /// Serve MCP tools to the session.
    pub mcp: bool,
}

/// Surface capabilities as observed on 2026-10-18. Adapters confirm at runtime; this is the plan.
pub fn surface_capabilities(surface: &Surface) -> SurfaceCapabilities {
    match surface {
        Surface::T3 | Surface::Paseo => {
            SurfaceCapabilities { launch: true, send: true, interrupt: true, archive: true, schedule: true }
        }
        // A bare process is started and scheduled (launchd, persist), never reached once running.
        Surface::Direct => SurfaceCapabilities { launch: true, schedule: true, ..Default::default() },
        Surface::Other(_) => SurfaceCapabilities::default(),
    }
}

/// Harness capabilities as observed on 2026-10-21: each known harness has a registration that
/// runs `maestro mcp`. An unknown harness is promised nothing. Adapters confirm at runtime.
pub fn harness_capabilities(harness: &Harness) -> HarnessCapabilities {
    match harness {
        // Codex loads SessionStart and UserPromptSubmit hooks (`~/.codex/hooks.json`).
        Harness::ClaudeCode | Harness::Codex => HarnessCapabilities { inject_context: true, mcp: true },
        Harness::Gemini | Harness::Agy => HarnessCapabilities { mcp: true, ..Default::default() },
        Harness::Other(_) => HarnessCapabilities::default(),
    }
}

impl NodeId {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::str::FromStr for NodeId {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let trimmed = s.trim();
        if trimmed.is_empty() {
            return Err("node id cannot be empty".into());
        }
        Ok(Self(trimmed.to_string()))
    }
}

/// Longest lifetime of a tuple-bound bridge credential, in milliseconds (1 hour).
pub const MAX_BRIDGE_CREDENTIAL_TTL_MS: i64 = 3_600_000;

/// Peer credentials read from a local socket where the platform provides them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeerCredentials {
    pub pid: u32,
    pub uid: u32,
}

/// How Maestro discovered or connected to a surface's session registry/bridge.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BridgeTransport {
    T3McpBridge,
    T3SqliteReadonly,
    T3JsonSnapshot,
    PaseoAgentRegistry,
    DirectLaunchLease,
}

/// Discovered surface transport, runtime version, and connection state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BridgeDiscovery {
    pub transport: BridgeTransport,
    pub version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub endpoint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub environment_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node: Option<NodeId>,
    pub connected: bool,
}

/// Short-lived credential bound to `(session, node, cwd, issued_at_ms, expires_at_ms, generation)`.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BridgeCredential {
    pub session: SessionRef,
    pub node: NodeId,
    pub cwd: String,
    pub issued_at_ms: i64,
    pub expires_at_ms: i64,
    pub generation: u64,
    #[serde(default)]
    pub signature: String,
}

impl fmt::Debug for BridgeCredential {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BridgeCredential")
            .field("session", &self.session)
            .field("node", &self.node)
            .field("cwd", &self.cwd)
            .field("issued_at_ms", &self.issued_at_ms)
            .field("expires_at_ms", &self.expires_at_ms)
            .field("generation", &self.generation)
            .field("signature", &"<redacted>")
            .finish()
    }
}

/// What a caller claims about the session it is speaking from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CallerClaim {
    pub surface: Surface,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peer: Option<PeerCredentials>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node: Option<NodeId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credential: Option<BridgeCredential>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generation: Option<u64>,
    /// The T3 thread the claiming process's own thread variable resolved to (BRO-3846). Set only
    /// by the caller check, from the variables the surface registry captured at start; never read
    /// from arguments, so it is skipped by serde both ways.
    #[serde(skip)]
    pub attribution: Option<Attribution>,
}

/// A thread variable of the claiming process, resolved through T3's registry (BRO-3846): which
/// variable carried it, and the thread it names.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Attribution {
    /// `T3CODE_THREAD_ID`, `CODEX_THREAD_ID`, or `stdin:session_id` for a Codex Stop hook.
    pub variable: String,
    /// The T3 thread id it resolved to.
    pub thread: String,
}

impl CallerClaim {
    pub fn paseo(session_id: Option<impl Into<String>>, cwd: Option<impl Into<String>>) -> Self {
        Self {
            surface: Surface::Paseo,
            session_id: session_id.map(Into::into),
            cwd: cwd.map(Into::into),
            token: None,
            peer: None,
            node: None,
            credential: None,
            generation: None,
            attribution: None,
        }
    }

    pub fn t3(session_id: Option<impl Into<String>>, cwd: Option<impl Into<String>>) -> Self {
        Self {
            surface: Surface::T3,
            session_id: session_id.map(Into::into),
            cwd: cwd.map(Into::into),
            token: None,
            peer: None,
            node: None,
            credential: None,
            generation: None,
            attribution: None,
        }
    }

    pub fn direct(
        session_id: Option<impl Into<String>>,
        cwd: Option<impl Into<String>>,
        token: Option<impl Into<String>>,
    ) -> Self {
        Self {
            surface: Surface::Direct,
            session_id: session_id.map(Into::into),
            cwd: cwd.map(Into::into),
            token: token.map(Into::into),
            peer: None,
            node: None,
            credential: None,
            generation: None,
            attribution: None,
        }
    }

    pub fn with_peer(mut self, peer: PeerCredentials) -> Self {
        self.peer = Some(peer);
        self
    }

    pub fn with_node(mut self, node: NodeId) -> Self {
        self.node = Some(node);
        self
    }

    pub fn with_credential(mut self, credential: BridgeCredential) -> Self {
        self.credential = Some(credential);
        self
    }

    pub fn with_generation(mut self, generation: u64) -> Self {
        self.generation = Some(generation);
        self
    }
}

/// Whether a registered session is live or has ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionLiveness {
    Live,
    Archived,
    Closed,
    Settled,
}

impl SessionLiveness {
    pub fn is_live(self) -> bool {
        matches!(self, Self::Live)
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Live => "live",
            Self::Archived => "archived",
            Self::Closed => "closed",
            Self::Settled => "settled",
        }
    }
}

/// A live permission prompt held by a session on its surface.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PermissionPrompt {
    pub request_id: String,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

impl PermissionPrompt {
    /// Turn a live permission prompt into a [`crate::need::Need`] for the owner.
    pub fn to_need(&self, session: &SessionRef, project: Option<String>, since: Option<String>) -> crate::need::Need {
        let title = match &self.detail {
            Some(detail) if !detail.is_empty() => format!("{}: {detail}", self.title),
            _ => self.title.clone(),
        };
        crate::need::Need {
            kind: crate::need::NeedKind::Approval,
            source: crate::need::NeedSource::Approvals,
            key: format!("approval:{session}#{}", self.request_id),
            title,
            since,
            ask: None,
            project,
            unblocks: vec![session.to_string()],
        }
    }
}

/// A question an agent put to the owner in its own session and that waits there (BRO-3936): a T3
/// AskUserQuestion card. It is a hold on the owner like a permission prompt, but it is answered in
/// the session, never through Maestro, so it carries no approval verb.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuestionPrompt {
    pub request_id: String,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    /// When the card was put to the owner, as the surface recorded it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub asked_at: Option<String>,
}

impl QuestionPrompt {
    /// Turn a waiting question into a [`crate::need::Need`]: an ask whose source is the session.
    pub fn to_need(&self, session: &SessionRef, project: Option<String>, since: Option<String>) -> crate::need::Need {
        let title = match &self.detail {
            Some(detail) if !detail.is_empty() => format!("{}: {detail}", self.title),
            _ => self.title.clone(),
        };
        crate::need::Need {
            kind: crate::need::NeedKind::Ask,
            source: crate::need::NeedSource::Questions,
            key: format!("question:{session}#{}", self.request_id),
            title,
            since: self.asked_at.clone().or(since),
            ask: None,
            project,
            unblocks: vec![session.to_string()],
        }
    }
}

/// Point-in-time registry snapshot of a session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionSnapshot {
    pub session: SessionRef,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node: Option<NodeId>,
    pub cwd: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harness: Option<Harness>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<String>,
    pub liveness: SessionLiveness,
    pub generation: u64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pending_permissions: Vec<PermissionPrompt>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub discovery: Option<BridgeDiscovery>,
}

/// State transition observed between two registry reads of a session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SessionUpdate {
    Snapshot { snapshot: Box<SessionSnapshot> },
    LivenessChanged { session: SessionRef, liveness: SessionLiveness },
    PermissionsChanged { session: SessionRef, pending_permissions: Vec<PermissionPrompt> },
    BridgeStateChanged { surface: Surface, connected: bool, version: Option<String> },
    Ended { session: SessionRef },
}

/// Maximum attested parent-child delegation depth for a performer session (IR v11 P2).
pub const MAX_PERFORMER_LINEAGE: usize = 3;

/// A session that a surface registry has verified as live and matching its folder and credentials.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VerifiedSession {
    session: SessionRef,
    cwd: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    node: Option<NodeId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    harness: Option<Harness>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    parent_id: Option<String>,
    #[serde(default)]
    generation: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    incarnation: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    owner_marker: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pending_permissions: Vec<PermissionPrompt>,
    /// How the caller was verified and facts about the claiming process (BRO-3846), recorded on
    /// the events its writes append. Never an input to any check.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    audit: Option<Audit>,
    /// Dedicated worker process group ID (`pgid > 1`) for IR v10 child subflow quiescence
    /// verification (`kill(-pgid, 0) == ESRCH`), distinct from any short-lived CLI/MCP audit PID.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    worker_pgid: Option<u32>,
    /// Dedicated OS cgroup v2 directory path (e.g. `/sys/fs/cgroup/.../maestro-worker-<id>`)
    /// containing the worker and all descendants (`setsid`/`setpgid` cannot escape a cgroup).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    worker_cgroup: Option<String>,
    /// Host-attested normalized provider / account identifier (IR v11 P2).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    provider: Option<String>,
    /// Host-attested model identifier (IR v11 P2).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    model: Option<String>,
    /// Host-attested intelligence tier (`T0`..`T3`, IR v11 P2).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    tier: Option<String>,
    /// Host-attested delegation chain from root owner down to this session's parent (`len <= 3`, IR v11 P2).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    lineage: Vec<String>,
}

/// What a flow event records of the writer (BRO-3846): how its identity was established, and facts
/// about the process that made the claim. Investigation clues only: no check reads them, and the
/// spine ignores them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Audit {
    pub identity: IdentityFacts,
    pub process: ProcessFacts,
}

/// `{mode, variable, thread}`: the identity mode the write was accepted under, and the thread
/// variable (by name) and thread it resolved to, when one did.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IdentityFacts {
    /// `t3-attributed`, `bridge-credential` or `direct-token`.
    pub mode: String,
    pub variable: Option<String>,
    pub thread: Option<String>,
}

/// Facts about the claiming process: the CLI process itself, or the `maestro mcp` server for stdio
/// MCP. A fact that could not be read is `null`, and `unread` names it with the reason.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProcessFacts {
    pub pid: u32,
    pub start_time: Option<String>,
    pub uid: Option<u32>,
    /// Parent first, at most 8 ancestors.
    pub ancestors: Option<Vec<Ancestor>>,
    /// The names of the thread variables present in the process, never their values' use as proof.
    pub variables: Vec<String>,
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub unread: std::collections::BTreeMap<String, String>,
}

/// One ancestor of the claiming process: its pid and command name (`null` when unread).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Ancestor {
    pub pid: u32,
    pub command: Option<String>,
}

impl VerifiedSession {
    /// Construct a verified session record. Intended for surface adapters in `maestro-hosts`.
    pub fn new(
        session: SessionRef,
        cwd: impl Into<String>,
        harness: Option<Harness>,
        parent_id: Option<String>,
        pending_permissions: Vec<PermissionPrompt>,
    ) -> Self {
        Self {
            session,
            cwd: cwd.into(),
            node: None,
            harness,
            parent_id,
            generation: 0,
            incarnation: None,
            owner_marker: None,
            pending_permissions,
            audit: None,
            worker_pgid: None,
            worker_cgroup: None,
            provider: None,
            model: None,
            tier: None,
            lineage: Vec::new(),
        }
    }

    pub fn with_provider(mut self, provider: impl Into<String>) -> Self {
        self.provider = Some(provider.into());
        self
    }
}

/// Derives a canonical attested capability tier (`T0`..`T3`) from host-attested model,
/// provider, and harness metadata (IR v11 P2). Returns `None` when none of the attested fields
/// map to a known capability tier (fail-closed).
pub fn infer_tier(model: Option<&str>, provider: Option<&str>, harness: Option<&Harness>) -> Option<&'static str> {
    if let Some(m) = model.map(|s| s.trim().to_ascii_lowercase()).filter(|s| !s.is_empty()) {
        if m == "deterministic" || m == "script" || m == "local" {
            return Some("T0");
        }
        let is_mini =
            m == "mini" || m.contains("-mini") || m.contains("_mini") || m.ends_with(" mini") || m.starts_with("mini-");
        let is_nano = m == "nano" || m.contains("-nano") || m.contains("_nano");
        if m.contains("haiku") || is_mini || is_nano || m.contains("flash-lite") {
            return Some("T1");
        }
        if m.contains("opus")
            || m.contains("o1")
            || m.contains("o3")
            || m.contains("gpt-5.4")
            || m.contains("gpt-6")
            || m.contains("codex-max")
            || m.contains("gemini-4")
            || m.contains("gemini-3.1-pro")
            || m.contains("gemini-2.5-pro")
            || m.contains("grok-4")
        {
            return Some("T3");
        }
        if m.contains("sonnet")
            || m.contains("gpt-5")
            || m.contains("gpt-4")
            || m.contains("codex")
            || m.contains("gemini")
            || m.contains("grok")
            || m.contains("claude")
        {
            return Some("T2");
        }
    }
    if let Some(h) = harness {
        match h {
            Harness::ClaudeCode | Harness::Codex | Harness::Gemini | Harness::Agy => return Some("T2"),
            Harness::Other(other) => {
                let lower = other.trim().to_ascii_lowercase();
                if matches!(lower.as_str(), "grok" | "xai" | "claude" | "openai" | "anthropic" | "google") {
                    return Some("T2");
                }
            }
        }
    }
    if let Some(p) = provider.map(|s| s.trim().to_ascii_lowercase())
        && matches!(
            p.as_str(),
            "claude" | "claude-code" | "anthropic" | "codex" | "openai" | "gemini" | "google" | "grok" | "xai" | "agy"
        )
    {
        return Some("T2");
    }
    None
}

impl VerifiedSession {
    pub fn provider(&self) -> Option<&str> {
        self.provider.as_deref()
    }

    pub fn with_model(mut self, model: impl Into<String>) -> Self {
        self.model = Some(model.into());
        self
    }

    pub fn model(&self) -> Option<&str> {
        self.model.as_deref()
    }

    pub fn with_tier(mut self, tier: impl Into<String>) -> Self {
        self.tier = Some(tier.into());
        self
    }

    pub fn tier(&self) -> Option<&str> {
        self.tier.as_deref()
    }

    pub fn with_lineage(mut self, lineage: Vec<String>) -> Self {
        self.lineage = lineage;
        self
    }

    pub fn lineage(&self) -> &[String] {
        &self.lineage
    }

    pub fn with_audit(mut self, audit: Audit) -> Self {
        self.audit = Some(audit);
        self
    }

    /// What events record of this writer (see [`Audit`]).
    pub fn audit(&self) -> Option<&Audit> {
        self.audit.as_ref()
    }

    pub fn with_worker_pgid(mut self, pgid: u32) -> Self {
        self.worker_pgid = Some(pgid);
        self
    }

    /// Dedicated worker process group ID for IR v10 child subflow termination tracking.
    pub fn worker_pgid(&self) -> Option<u32> {
        self.worker_pgid
    }

    pub fn with_worker_cgroup(mut self, cgroup: impl Into<String>) -> Self {
        self.worker_cgroup = Some(cgroup.into());
        self
    }

    /// Dedicated OS cgroup v2 path providing kernel-enforced process containment for child workers.
    pub fn worker_cgroup(&self) -> Option<&str> {
        self.worker_cgroup.as_deref()
    }

    pub fn with_incarnation(mut self, incarnation: impl Into<String>) -> Self {
        self.incarnation = Some(incarnation.into());
        self
    }

    pub fn incarnation(&self) -> Option<&str> {
        self.incarnation.as_deref()
    }

    pub fn with_owner_marker(mut self, marker: impl Into<String>) -> Self {
        self.owner_marker = Some(marker.into());
        self
    }

    /// The owner marker: fixed for the life of the session, new when it is replaced. Unlike
    /// `incarnation`, it survives turns, provider switches and restarts. Ownership is always keyed
    /// on (`SessionRef`, marker) together, never on the marker alone (Direct sessions that share a
    /// token share a marker). `None` when the surface cannot supply every part.
    pub fn owner_marker(&self) -> Option<&str> {
        self.owner_marker.as_deref()
    }

    pub fn with_node_and_generation(mut self, node: Option<NodeId>, generation: u64) -> Self {
        self.node = node;
        self.generation = generation;
        self
    }

    pub fn session(&self) -> &SessionRef {
        &self.session
    }

    pub fn agent_id(&self) -> &str {
        &self.session.id
    }

    pub fn cwd(&self) -> &str {
        &self.cwd
    }

    pub fn node(&self) -> Option<&NodeId> {
        self.node.as_ref()
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }

    pub fn harness(&self) -> Option<&Harness> {
        self.harness.as_ref()
    }

    pub fn parent_id(&self) -> Option<&str> {
        self.parent_id.as_deref()
    }

    pub fn pending_permissions(&self) -> &[PermissionPrompt] {
        &self.pending_permissions
    }

    pub fn principal(&self) -> crate::authority::Principal {
        crate::authority::Principal::Agent { session: self.session.clone() }
    }

    pub fn verified_identity(&self) -> crate::authority::Principal {
        self.principal()
    }

    pub fn into_principal(self) -> crate::authority::Principal {
        crate::authority::Principal::Agent { session: self.session }
    }

    pub fn snapshot(&self, discovery: Option<BridgeDiscovery>) -> SessionSnapshot {
        SessionSnapshot {
            session: self.session.clone(),
            node: self.node.clone(),
            cwd: self.cwd.clone(),
            harness: self.harness.clone(),
            parent_id: self.parent_id.clone(),
            liveness: SessionLiveness::Live,
            generation: self.generation,
            pending_permissions: self.pending_permissions.clone(),
            discovery,
        }
    }

    /// Convert all live permission prompts on this session into [`crate::need::Need`] items.
    pub fn needs(&self, project: Option<&str>, since: Option<&str>) -> Vec<crate::need::Need> {
        self.pending_permissions
            .iter()
            .map(|prompt| prompt.to_need(&self.session, project.map(str::to_string), since.map(str::to_string)))
            .collect()
    }
}

/// Promote a verified session into a [`crate::authority::Principal::Agent`].
pub fn verified_identity(verified: &VerifiedSession) -> crate::authority::Principal {
    verified.verified_identity()
}

/// Why a surface registry refused a caller claim.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RefusalReason {
    MissingSessionId,
    MissingCwd,
    RelativeCwd,
    NotFound,
    NotLive,
    OutsideCwd,
    CrossSurface,
    PeerMismatch,
    InvalidToken,
    WrongNode,
    StaleCredential,
    IdReused,
    RegistryDisconnected,
    UnsupportedSurface,
    /// Attributed mode: an unsigned T3 claim from a process with no thread variable (BRO-3846).
    AttributionMissing,
    /// A thread variable that maps to no thread, to more than one, or to an archived or deleted one.
    AttributionUnresolved,
    /// A thread variable whose thread is not the claimed session, or two that disagree.
    ThreadMismatch,
    /// T3's registry could not be read to resolve a thread variable; never a fallback.
    RegistryUnavailable,
    /// A named performer session (BRO-3828) that is not a child of the owner on this host.
    PerformerUnverified,
}

impl RefusalReason {
    /// The stable snake_case code, as the reason serializes.
    pub fn code(self) -> &'static str {
        match self {
            Self::MissingSessionId => "missing_session_id",
            Self::MissingCwd => "missing_cwd",
            Self::RelativeCwd => "relative_cwd",
            Self::NotFound => "not_found",
            Self::NotLive => "not_live",
            Self::OutsideCwd => "outside_cwd",
            Self::CrossSurface => "cross_surface",
            Self::PeerMismatch => "peer_mismatch",
            Self::InvalidToken => "invalid_token",
            Self::WrongNode => "wrong_node",
            Self::StaleCredential => "stale_credential",
            Self::IdReused => "id_reused",
            Self::RegistryDisconnected => "registry_disconnected",
            Self::UnsupportedSurface => "unsupported_surface",
            Self::AttributionMissing => "attribution_missing",
            Self::AttributionUnresolved => "attribution_unresolved",
            Self::ThreadMismatch => "thread_mismatch",
            Self::RegistryUnavailable => "registry_unavailable",
            Self::PerformerUnverified => "performer_unverified",
        }
    }

    /// The four refusals attributed identity adds (BRO-3846): a flow write reports each as its
    /// own code rather than `caller_refused`.
    pub fn is_attribution(self) -> bool {
        matches!(
            self,
            Self::AttributionMissing | Self::AttributionUnresolved | Self::ThreadMismatch | Self::RegistryUnavailable
        )
    }
}

/// A refused caller identity check.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IdentityRefusal {
    pub reason: RefusalReason,
    pub message: String,
}

impl IdentityRefusal {
    pub fn new(reason: RefusalReason, message: impl Into<String>) -> Self {
        Self { reason, message: message.into() }
    }
}

impl fmt::Display for IdentityRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for IdentityRefusal {}

/// Typed error returned by session verification and bridge operations.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SessionError {
    Refused(IdentityRefusal),
    WrongNode { expected: NodeId, actual: NodeId },
    StaleCredential { session_id: String, reason: String },
    IdReused { session_id: String, expected_generation: u64, presented_generation: u64 },
    RegistryDisconnected { surface: Surface, detail: String },
}

impl SessionError {
    pub fn into_refusal(self) -> IdentityRefusal {
        match self {
            Self::Refused(r) => r,
            Self::WrongNode { expected, actual } => IdentityRefusal::new(
                RefusalReason::WrongNode,
                format!("Session is bound to node {expected}, not {actual}."),
            ),
            Self::StaleCredential { session_id, reason } => IdentityRefusal::new(
                RefusalReason::StaleCredential,
                format!("Bridge credential for {session_id} is stale: {reason}."),
            ),
            Self::IdReused { session_id, expected_generation, presented_generation } => IdentityRefusal::new(
                RefusalReason::IdReused,
                format!(
                    "Session id {session_id} was reused (generation {expected_generation}, credential presented {presented_generation})."
                ),
            ),
            Self::RegistryDisconnected { surface, detail } => IdentityRefusal::new(
                RefusalReason::RegistryDisconnected,
                format!("Surface `{}` registry is disconnected: {detail}.", surface.as_str()),
            ),
        }
    }

    pub fn reason(&self) -> RefusalReason {
        match self {
            Self::Refused(r) => r.reason,
            Self::WrongNode { .. } => RefusalReason::WrongNode,
            Self::StaleCredential { .. } => RefusalReason::StaleCredential,
            Self::IdReused { .. } => RefusalReason::IdReused,
            Self::RegistryDisconnected { .. } => RefusalReason::RegistryDisconnected,
        }
    }
}

impl From<IdentityRefusal> for SessionError {
    fn from(value: IdentityRefusal) -> Self {
        Self::Refused(value)
    }
}

impl fmt::Display for SessionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.clone().into_refusal())
    }
}

impl std::error::Error for SessionError {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_ref_round_trips() {
        for s in ["t3:local/6ff25f7c", "paseo:-/ae7d9f21", "direct:-/abc"] {
            let parsed: SessionRef = s.parse().unwrap();
            assert_eq!(parsed.to_string(), s);
        }
        let bare: SessionRef = "direct:xyz".parse().unwrap();
        assert_eq!(bare.to_string(), "direct:-/xyz");
    }

    #[test]
    fn a_t3_alias_is_canonical_to_the_hosts_environment() {
        let host = Some("env-1");
        let canon = |s: &str| s.parse::<SessionRef>().unwrap().canonical(host).to_string();
        for alias in ["t3:local/x", "t3:-/x", "t3:x", "t3:env-1/x"] {
            assert_eq!(canon(alias), "t3:env-1/x", "{alias}");
        }
        assert_eq!(canon("t3:env-2/x"), "t3:env-2/x", "another environment stays another");
        assert_eq!(canon("paseo:local/x"), "paseo:local/x", "only T3 has the alias");
        assert_eq!("t3:local/x".parse::<SessionRef>().unwrap().canonical(None).to_string(), "t3:-/x");
    }

    #[test]
    fn surfaces_do_not_alias() {
        let a: SessionRef = "t3:-/x".parse().unwrap();
        let b: SessionRef = "paseo:-/x".parse().unwrap();
        assert_ne!(a, b);
    }

    #[test]
    fn a_harness_is_not_a_surface() {
        // A harness name in surface position stays unknown: a bare Claude Code process
        // is `direct`, and Maestro never guesses that from the harness.
        let r: SessionRef = "claude-code:-/abc".parse().unwrap();
        assert_eq!(r.surface, Surface::Other("claude-code".into()));
        assert_eq!(surface_capabilities(&r.surface), SurfaceCapabilities::default());
    }

    #[test]
    fn names_round_trip_through_serde() {
        for s in Surface::KNOWN.iter().chain([&Surface::Other("wave".into())]) {
            let v = serde_json::to_value(s).unwrap();
            assert_eq!(v, serde_json::json!(s.as_str()));
            assert_eq!(&serde_json::from_value::<Surface>(v).unwrap(), s);
        }
        for h in Harness::KNOWN.iter().chain([&Harness::Other("aider".into())]) {
            let v = serde_json::to_value(h).unwrap();
            assert_eq!(v, serde_json::json!(h.as_str()));
            assert_eq!(&serde_json::from_value::<Harness>(v).unwrap(), h);
            assert_eq!(&h.as_str().parse::<Harness>().unwrap(), h);
        }
    }

    #[test]
    fn node_is_the_stable_id_named_by_its_dns_label() {
        let status = serde_json::json!({ "Self": { "ID": "nwPbDUaNzo11CNTRL", "HostName": "Carlos’s MacBook Pro", "DNSName": "Carloss-MacBook-Pro.tailf3e897.ts.net." } });
        let node = Node::from_tailscale_status(&status).unwrap();
        assert_eq!(node.id, NodeId("nwPbDUaNzo11CNTRL".into()));
        assert_eq!(node.name.as_deref(), Some("carloss-macbook-pro"));
        let nameless = serde_json::json!({ "Self": { "ID": "n1", "DNSName": "" } });
        assert_eq!(Node::from_tailscale_status(&nameless), Some(Node { id: NodeId("n1".into()), name: None }));
        for absent in [
            serde_json::json!({}),
            serde_json::json!({ "Self": { "DNSName": "a.ts.net." } }),
            serde_json::json!({ "Self": { "ID": " ", "DNSName": "a.ts.net." } }),
            serde_json::json!({ "Self": { "ID": 3 } }),
        ] {
            assert_eq!(Node::from_tailscale_status(&absent), None, "{absent}");
        }
    }

    #[test]
    fn harness_capabilities_are_the_observed_ones() {
        let table = [
            (Harness::ClaudeCode, true, true),
            (Harness::Codex, true, true),
            (Harness::Gemini, false, true),
            (Harness::Agy, false, true),
            (Harness::Other("aider".into()), false, false),
        ];
        for (h, inject_context, mcp) in table {
            assert_eq!(harness_capabilities(&h), HarnessCapabilities { inject_context, mcp }, "{h:?}");
        }
    }

    #[test]
    fn surface_capabilities_are_the_observed_ones() {
        let all = SurfaceCapabilities { launch: true, send: true, interrupt: true, archive: true, schedule: true };
        let table = [
            (Surface::Paseo, all.clone()),
            (Surface::T3, all),
            (Surface::Direct, SurfaceCapabilities { launch: true, schedule: true, ..Default::default() }),
            (Surface::Other("wave".into()), SurfaceCapabilities::default()),
        ];
        for (s, caps) in table {
            assert_eq!(surface_capabilities(&s), caps, "{s:?}");
        }
    }

    #[test]
    fn names_parse_to_their_variants() {
        for s in Surface::KNOWN {
            assert_eq!(s.as_str().parse::<Surface>().unwrap(), s);
            let r: SessionRef = format!("{}:-/x", s.as_str()).parse().unwrap();
            assert_eq!(r.surface, s);
        }
        for h in Harness::KNOWN {
            assert_eq!(h.as_str().parse::<Harness>().unwrap(), h);
        }
        assert_eq!("claude".parse::<Harness>().unwrap(), Harness::ClaudeCode);
    }
}
