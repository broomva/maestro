//! Maestro over MCP: the same reads as the CLI, plus context as prompts and resources.
//! Served on stdio ([`serve_stdio`]) and over Streamable HTTP ([`http`]), both through
//! [`MaestroServer`], which dispatches through [`call`] as the CLI does.
//!
//! Tools have [`Authority::Read`] or [`Authority::AgentRequest`] (BRO-3267): an agent may
//! file a validated ask and record a request, and nothing it requests starts anything (A8).
//! [`Authority::AgentWrite`] is the flow kernel's write verbs ([`flow`], BRO-3634): they take
//! effect, so they act only for a verified session; an unverified caller is refused them.
//! Owner actions are not exposed: a model-visible tool is not proof of the owner. A caller
//! whose surface has no registry here and that makes no claim is [`Principal::Unverified`], so
//! its requests are recorded as unverified and, but for an ask, held.

use maestro_core::ask::AskState;
use maestro_core::authority::{Authority, Principal};
use maestro_core::context::{ContextPacket, ContextScope, PeerSession, PullRequestBrief};
use maestro_core::request::RequestKind;
use maestro_core::work::WorkState;
use maestro_store::{Store, requests, views};
use rmcp::ErrorData as McpError;
use rmcp::handler::server::ServerHandler;
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, GetPromptRequestParams, GetPromptResponse,
    GetPromptResult, Implementation, ListPromptsResult, ListResourcesResult, ListToolsResult, MetaObject,
    PaginatedRequestParams, Prompt, PromptArgument, PromptMessage, ReadResourceRequestParams, ReadResourceResponse,
    ReadResourceResult, Resource, ResourceContents, Role, ServerCapabilities, ServerConfig, Tool, ToolAnnotations,
};
use rmcp::service::{RequestContext, RoleServer};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::future::Future;
use std::sync::Arc;

pub mod answers;
mod file_pilot;
pub mod flow;
pub mod flows_web;
pub mod http;
pub mod owner_web;
pub mod passkey;
mod push;
pub mod skills;
pub mod stop;
pub mod tasks;
pub mod web;

/// One tool: its name, what it may do, and its argument type.
pub struct ToolSpec {
    pub name: &'static str,
    pub title: &'static str,
    pub description: &'static str,
    pub authority: Authority,
    /// The agent request a tool makes; `None` for a read.
    pub request: Option<RequestKind>,
    /// What the tool may change: `read` for reads; for a request, the one place it writes.
    pub scope: &'static str,
    /// Where the tool shows in an MCP Apps host.
    pub ui: Ui,
    schema: fn() -> Value,
}

/// A tool's place in an MCP Apps host.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ui {
    /// A plain tool.
    None,
    /// The host opens the App with this tool's result; the model and the App may call it.
    Opens,
    /// Meant for the App only: `_meta.ui.visibility` is `["app"]`. A host that honours it hides
    /// the tool from the model; plain `tools/list` still lists it, so it must stay read-only.
    AppOnly,
}

fn schema_of<T: JsonSchema>() -> Value {
    serde_json::to_value(schemars::schema_for!(T)).unwrap_or_else(|_| json!({"type": "object"}))
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
pub struct NoArgs {}

#[derive(Debug, Default, Deserialize, JsonSchema)]
pub struct NeedsArgs {
    /// Only holds for this project.
    pub project: Option<String>,
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
pub struct AsksArgs {
    /// `open` (default), `answered`, `archived`, `expired` or `all`.
    pub state: Option<String>,
    pub project: Option<String>,
    /// Only asks that block a lane.
    #[serde(default)]
    pub blocking: bool,
    /// Maximum asks returned (default 50).
    pub limit: Option<usize>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct AskGetArgs {
    /// Ledger file name, e.g. `bro-2827-answers-landing.yaml`.
    pub ledger: String,
    /// Ask `uid` or `id`.
    pub id: String,
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
pub struct WorkArgs {
    /// Canonical state label: `Queued`, `Running`, `Stuck`, `Needs you`, `Done`, `Standing`.
    pub state: Option<String>,
    /// Maximum items returned (default 50).
    pub limit: Option<usize>,
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
pub struct LoopsArgs {
    /// One loop id; omit for all.
    pub id: Option<String>,
    /// Only loops with drift or notices.
    #[serde(default)]
    pub drifting: bool,
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
pub struct InitiativesArgs {
    /// Include parked, done and killed initiatives.
    #[serde(default)]
    pub all: bool,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct UiRenderArgs {
    /// The block id to start from.
    pub root: String,
    /// Blocks by id: `{ type, props?, children? }`, types from `maestro_ui_catalog`.
    pub blocks: serde_json::Map<String, Value>,
    /// `app` (default) for an MCP Apps host; `snapshot` returns a standalone HTML document as
    /// the text result, for a host without MCP Apps (T3's `html_render` in Claude threads).
    pub format: Option<String>,
    /// `light` or `dark`, for a snapshot.
    pub theme: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct UiPollArgs {
    /// The spec the last render placed (its `spec`).
    pub spec: Value,
    /// The revision the App holds; an equal one returns no html.
    pub revision: Option<String>,
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
pub struct ContextArgs {
    /// The session's working directory; project, branch and initiative are inferred from it.
    pub cwd: Option<String>,
    pub project: Option<String>,
    pub initiative: Option<String>,
    /// Optional caller session id or `surface:env/id` so peer collision detection excludes self.
    pub session: Option<String>,
    /// Maximum holds listed (default 8).
    pub max_needs: Option<usize>,
    /// Include static standing-rule boilerplate and verbose global hold counts (default false).
    #[serde(default)]
    pub verbose: bool,
}

/// Every agent request names the session making it.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct AskFileArgs {
    /// Your session as `surface:environment/id` with the full thread or session id (for example
    /// `t3:<environment-id>/<full-thread-id>` or `paseo:-/<session-id>`). Never pass a shortened
    /// UUID prefix or a worktree label. Optional inside a T3 thread where Maestro resolves your
    /// exact thread from `T3CODE_THREAD_ID` or `CODEX_THREAD_ID`.
    pub session: Option<String>,
    /// Ledger file name in the asks folder, e.g. `bro-3261-maestro-production.yaml`. It must exist: a ledger is opened with its arc in a workspace change.
    pub ledger: String,
    /// The ask, as ask_ledger.py's schema and the decision layer (`.control/asks/DECISION-LAYER.md`)
    /// want it: `id`, `ask`, `class`, `gates`, `exhausted`, `blocking`, `preanswerable`, `default`,
    /// `headline`, `stakes`, `why_you`, `options`, `tradeoffs`, `sources`. Never an answer, a status
    /// or an origin: Maestro writes `asked_at` (when absent) and `origin`.
    pub ask: serde_json::Map<String, Value>,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
pub struct WorkQueueArgs {
    pub session: String,
    pub title: String,
    /// What the work is and how its done is checked.
    pub brief: String,
    pub project: Option<String>,
    pub initiative: Option<String>,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
pub struct ActionRequestArgs {
    pub session: String,
    /// The one exact action, e.g. a command line or a permission.
    pub action: String,
    pub reason: String,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
pub struct SessionCloseArgs {
    pub session: String,
    /// The evidence the session's work is finished: PRs, merge SHAs, checks run.
    pub receipt: String,
    pub summary: Option<String>,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
pub struct HandbackArgs {
    pub session: String,
    pub summary: String,
    /// What the next owner of the work should do first.
    pub next: Option<String>,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
pub struct EscalateArgs {
    pub session: String,
    /// Why the owner's attention is needed now.
    pub reason: String,
}

pub const TOOLS: &[ToolSpec] = &[
    ToolSpec {
        name: "maestro_snapshot",
        title: "Snapshot",
        description: "Counts across the control plane: needs, asks, work by state, loops with drift, live initiatives, fleet. Every section names its source and any read errors; a section with data null was not readable, which is not the same as empty.",
        authority: Authority::Read,
        request: None,
        scope: "read",
        ui: Ui::None,
        schema: schema_of::<NoArgs>,
    },
    ToolSpec {
        name: "maestro_health_report",
        title: "Health report",
        description: "Read the workspace health report or a single section. Verified HTTP clients that declare Tasks may supply a UUIDv7 retry_key to receive a durable task.",
        authority: Authority::Read,
        request: None,
        scope: "read",
        ui: Ui::None,
        schema: schema_of::<tasks::ReportArgs>,
    },
    ToolSpec {
        name: "maestro_wait_for_decision",
        title: "Follow a decision",
        description: "Inspect a filed ask or follow it with an interactive Task. URL consent opens Decisions, where the owner can authenticate and answer. Use an explicit interactive opt-in and UUIDv7 retry_key when your HTTP client supports Tasks and URL Elicitation.",
        authority: Authority::Read,
        request: None,
        scope: "read",
        ui: Ui::None,
        schema: schema_of::<tasks::DecisionArgs>,
    },
    ToolSpec {
        name: "maestro_needs_list",
        title: "Needs you",
        description: "Holds on the owner: open blocking asks, and queued work only the owner may start. Work paused on a permission prompt is live surface state and joins when a surface adapter reports it. This list is the Needs you count; nothing else is. data null means the asks could not be read: the count is unknown, not zero.",
        authority: Authority::Read,
        request: None,
        scope: "read",
        ui: Ui::None,
        schema: schema_of::<NeedsArgs>,
    },
    ToolSpec {
        name: "maestro_asks_list",
        title: "Asks",
        description: "Asks from .control/asks, filtered by state, project and blocking. Read before filing a new ask so you never duplicate one.",
        authority: Authority::Read,
        request: None,
        scope: "read",
        ui: Ui::None,
        schema: schema_of::<AsksArgs>,
    },
    ToolSpec {
        name: "maestro_ask_get",
        title: "Ask",
        description: "One ask in full, with its entry hash: the Paseo plugin's entryHash over the raw entry, which its answer path rechecks. Any change to the entry, an answer included, changes the hash.",
        authority: Authority::Read,
        request: None,
        scope: "read",
        ui: Ui::None,
        schema: schema_of::<AskGetArgs>,
    },
    ToolSpec {
        name: "maestro_work_list",
        title: "Work",
        description: "Work items with their canonical state (Queued, Running, Stuck, Needs you, Done, Standing), labelled as the Paseo plugin labels them. Work at the gate is labelled Needs you with finished: true; it is not a need unless it appears in maestro_needs_list.",
        authority: Authority::Read,
        request: None,
        scope: "read",
        ui: Ui::None,
        schema: schema_of::<WorkArgs>,
    },
    ToolSpec {
        name: "maestro_loops_get",
        title: "Loops",
        description: "Standing loops from .broomva/loops joined with their tick receipts. drift holds plugin drift classes the ticks ledger proves (tick_unclosed); notices holds Maestro's own signals (review_overdue, no_tick_receipts). Substrate drift needs surface adapters and is not claimed. Ticks are read from the ledger's tail, as the plugin reads it (its STREAM_TAIL: the last 2,097,152 UTF-16 units, from the first whole line); ticks_recorded counts those, and no_tick_receipts is raised only when the tail is the whole ledger.",
        authority: Authority::Read,
        request: None,
        scope: "read",
        ui: Ui::None,
        schema: schema_of::<LoopsArgs>,
    },
    ToolSpec {
        name: "maestro_initiatives_list",
        title: "Initiatives",
        description: "Initiatives from .control/initiatives: intent, status, driver and next action. Live ones by default.",
        authority: Authority::Read,
        request: None,
        scope: "read",
        ui: Ui::None,
        schema: schema_of::<InitiativesArgs>,
    },
    ToolSpec {
        name: "maestro_fleet_get",
        title: "Fleet",
        description: "The latest fleet-reconcile report per scope, condensed. The fleet skill acts; Maestro only reads.",
        authority: Authority::Read,
        request: None,
        scope: "read",
        ui: Ui::None,
        schema: schema_of::<NoArgs>,
    },
    ToolSpec {
        name: "maestro_context",
        title: "Context",
        description: "Scope-filtered governance context for a session: live peer sessions and collisions, active PRs, in-scope holds, recent owner decisions, standing grants, capacity headroom, papercuts, active rules, initiative and loops, as compact markdown plus structured data. Call when coordinating across parallel lanes, before filing an ask or escalating, or starting multi-file repo work.",
        authority: Authority::Read,
        request: None,
        scope: "read",
        ui: Ui::None,
        schema: schema_of::<ContextArgs>,
    },
    ToolSpec {
        name: "maestro_ask_file",
        title: "File an ask",
        description: "File one ask into a ledger in the asks folder, through the workspace's writer of record (ask_ledger.py file), which holds the ledger's lock. Read maestro_asks_list first so you never duplicate one. Nothing is written unless the ledger reads back as its asks plus exactly this one with no new validator error. Until sessions are verified your origin is recorded as unverified, and answers are not routed back into your session.",
        authority: Authority::AgentRequest,
        request: Some(RequestKind::AskFile),
        scope: "asks: appends one ask to one ledger",
        ui: Ui::None,
        schema: schema_of::<AskFileArgs>,
    },
    ToolSpec {
        name: "maestro_work_queue",
        title: "Queue work",
        description: "Queue work for the owner to dispatch. It is recorded and held: nothing starts until the owner dispatches it (A8).",
        authority: Authority::AgentRequest,
        request: Some(RequestKind::WorkQueue),
        scope: "requests journal: appends one held request",
        ui: Ui::None,
        schema: schema_of::<WorkQueueArgs>,
    },
    ToolSpec {
        name: "maestro_action_request",
        title: "Request an action",
        description: "Request one exact action the owner must allow, such as a command or a permission. It is recorded and held for the owner's decision; nothing runs.",
        authority: Authority::AgentRequest,
        request: Some(RequestKind::ActionRequest),
        scope: "requests journal: appends one held request",
        ui: Ui::None,
        schema: schema_of::<ActionRequestArgs>,
    },
    ToolSpec {
        name: "maestro_session_close",
        title: "Close with a receipt",
        description: "Record that your session's work is finished, with the receipt that shows it. It closes nothing by itself: work reaches Done only through gates, checks or the owner (A1).",
        authority: Authority::AgentRequest,
        request: Some(RequestKind::SessionClose),
        scope: "requests journal: appends one request",
        ui: Ui::None,
        schema: schema_of::<SessionCloseArgs>,
    },
    ToolSpec {
        name: "maestro_handback",
        title: "Hand back",
        description: "Hand your work back to the owner with a summary and the first next step. Recorded for the owner.",
        authority: Authority::AgentRequest,
        request: Some(RequestKind::Handback),
        scope: "requests journal: appends one request",
        ui: Ui::None,
        schema: schema_of::<HandbackArgs>,
    },
    ToolSpec {
        name: "maestro_escalate",
        title: "Escalate",
        description: "Escalate to the owner: something needs their attention now. Recorded for the owner.",
        authority: Authority::AgentRequest,
        request: Some(RequestKind::Escalate),
        scope: "requests journal: appends one request",
        ui: Ui::None,
        schema: schema_of::<EscalateArgs>,
    },
    ToolSpec {
        name: "maestro_ui_catalog",
        title: "UI catalog",
        description: "The block types maestro_ui_render accepts, with their props. Blocks carry types and ledger handles only; Maestro reads every value shown.",
        authority: Authority::Read,
        request: None,
        scope: "read",
        ui: Ui::None,
        schema: schema_of::<NoArgs>,
    },
    ToolSpec {
        name: "maestro_ui_render",
        title: "Show in Maestro",
        description: "Render a screen from catalog blocks: { root, blocks: { id: { type, props?, children? } } }. Maestro validates the spec, reads every value from the ledgers at call time, and reports each dropped block with its reason. In an MCP Apps host the result opens Maestro's App, which keeps it current; format snapshot returns a standalone HTML document instead.",
        authority: Authority::Read,
        request: None,
        scope: "read",
        ui: Ui::Opens,
        schema: schema_of::<UiRenderArgs>,
    },
    ToolSpec {
        name: "maestro_ui_poll",
        title: "Refresh view",
        description: "For Maestro's App: render a placed spec again and return html only when its revision changed.",
        authority: Authority::Read,
        request: None,
        scope: "read",
        ui: Ui::AppOnly,
        schema: schema_of::<UiPollArgs>,
    },
    ToolSpec {
        name: flow::START,
        title: "Start a flow",
        description: "Start an instance of a flow from its YAML definition and params. The instance is yours: only your verified session (and not a replacement of it) writes it, until the owner approves another session's proposal to adopt it. Needs a verified session; an unverified caller is refused, with code caller_unverified. A refusal is a result: ok false, a stable code and the reason.",
        authority: Authority::AgentWrite,
        request: None,
        scope: flow::FLOWS,
        ui: Ui::None,
        schema: schema_of::<flow::FlowStartArgs>,
    },
    ToolSpec {
        name: flow::NEXT,
        title: "Next flow steps",
        description: "The nodes of a flow instance you can claim now, each with its launch hint, and why every other node is not ready. A node whose performer is agent:<name> also has a launch_spec: how Claude Code, Gemini CLI and Grok launch that agent (its file, tool, and subagent_type or agent_name) and Codex's spawn_agent brief, or kind unknown_agent when this maestro has no source for it. Replays the instance's log and writes nothing.",
        authority: Authority::Read,
        request: None,
        scope: "read",
        ui: Ui::None,
        schema: schema_of::<flow::FlowInstanceArgs>,
    },
    ToolSpec {
        name: flow::CLAIM,
        title: "Claim a flow step",
        description: "Claim an enabled node of your flow instance. Returns a claim_token, a lease and the attempt number; finish with maestro_flow_complete (or maestro_flow_choose for a choice node), and extend the lease with maestro_flow_heartbeat. Needs a verified session that owns the instance.",
        authority: Authority::AgentWrite,
        request: None,
        scope: flow::FLOWS,
        ui: Ui::None,
        schema: schema_of::<flow::FlowClaimArgs>,
    },
    ToolSpec {
        name: flow::COMPLETE,
        title: "Complete a flow step",
        description: "Finish a claimed node: the kernel runs the node's own command and records the receipt only when it passes. Your say-so is never a receipt. A failure is recorded and keeps the claim, so you can fix the work and complete again while the lease holds.",
        authority: Authority::AgentWrite,
        request: None,
        scope: flow::FLOWS,
        ui: Ui::None,
        schema: schema_of::<flow::FlowCompleteArgs>,
    },
    ToolSpec {
        name: flow::CHOOSE,
        title: "Choose a flow edge",
        description: "Take one declared edge of a claimed choice node. The kernel evaluates the edge's guard over the recorded state and records the choice only when it holds; otherwise the refusal is recorded and the claim kept.",
        authority: Authority::AgentWrite,
        request: None,
        scope: flow::FLOWS,
        ui: Ui::None,
        schema: schema_of::<flow::FlowChooseArgs>,
    },
    ToolSpec {
        name: flow::STATUS,
        title: "Flow status",
        description: "Every node of a flow instance with its state (done, ready, blocked, stale, waiting, exhausted, failed) and what it waits on. Replays the instance's log and writes nothing.",
        authority: Authority::Read,
        request: None,
        scope: "read",
        ui: Ui::None,
        schema: schema_of::<flow::FlowInstanceArgs>,
    },
    ToolSpec {
        name: flow::SPINE,
        title: "Flow spine",
        description: "The accepting spine of a flow instance: one record per node and iteration the kernel accepted, with its chosen edge and the exit status of the verify it ran, in log order. Refusals, leases, attempts, performers and timestamps are left out. With against, compares it with another instance's spine. Two instances of different definitions are not compared: ok false, code definition_mismatch. Otherwise equal is ok, and a difference is ok false, code spine_differs, with the first difference (a node skipped or reordered, another edge, another exit). Writes nothing.",
        authority: Authority::Read,
        request: None,
        scope: "read",
        ui: Ui::None,
        schema: schema_of::<flow::FlowSpineArgs>,
    },
    ToolSpec {
        name: flow::OPEN,
        title: "Your open flows",
        description: "The flow instances your verified session owns that are not finished, each with work (what you can do now: an enabled node, a pending verdict, an ask to file or an answer to take) and waiting (whom it waits on: the owner's answer, or a former owner's claim). refuses_stop is true while any has work: Maestro's Stop-hook gate then refuses your final message. Needs a verified session; writes nothing.",
        authority: Authority::Read,
        request: None,
        scope: "read",
        ui: Ui::None,
        schema: schema_of::<flow::FlowOpenArgs>,
    },
    ToolSpec {
        name: flow::HEARTBEAT,
        title: "Extend a flow claim",
        description: "Extend the lease of your claim on a flow node. After the lease ends the claim is void and the node is claimed again.",
        authority: Authority::AgentWrite,
        request: None,
        scope: flow::FLOWS,
        ui: Ui::None,
        schema: schema_of::<flow::FlowHeartbeatArgs>,
    },
    ToolSpec {
        name: flow::ASK,
        title: "Ask the owner for a flow step",
        description: "For a human node of your flow instance that is waiting: the first call files its ask (the definition's question plus your `ask` fields, into `ledger`) through the asks ledger's writer of record, ask_ledger.py, and links it; later calls read the owner's answer once it has landed on main in the answers remote compiled into Maestro, and record it, which resumes the flow. Call it again until it says answered; while the node waits, each call may take up to 20 s to ask the answers remote where main is. It takes no answer: only the owner's path records one. Needs a verified session that owns the instance.",
        authority: Authority::AgentWrite,
        request: None,
        scope: flow::FLOWS,
        ui: Ui::None,
        schema: schema_of::<flow::FlowAskArgs>,
    },
    ToolSpec {
        name: flow::PROPOSE_ADOPTION,
        title: "Propose adopting a flow instance",
        description: "Propose to the owner that your verified session take over a flow instance another session owns (a replacement of its owner, say). The first call files a Maestro ask naming the instance, its owner, your session and the progress so far (your `ask` fields, into `ledger`), through the asks ledger's writer of record; later calls read the owner's answer once it has landed on main in the answers remote compiled into Maestro. Only the owner's adopt answer hands the instance over: completed steps stand, claims in flight run out on their leases, and you go on from the next ready step. Any other answer changes nothing and is reported declined on every call. To ask again after a decline, or once the instance changed owner (proposal_stale), pass again: true with ledger and ask. Call it until it says adopted or declined; each call may take up to 20 s while it waits. It takes no answer and no ask id.",
        authority: Authority::AgentWrite,
        request: None,
        scope: flow::FLOWS,
        ui: Ui::None,
        schema: schema_of::<flow::FlowProposeArgs>,
    },
    ToolSpec {
        name: flow::PROPOSE_RETIREMENT,
        title: "Propose retiring a flow instance",
        description: "Propose to the owner that a flow instance (an abandoned one, say) be retired. The first call files a Maestro ask naming the instance, its owner, your session and the progress so far (your `ask` fields, into `ledger`), through the asks ledger's writer of record; later calls read the owner's answer once it has landed on main in the answers remote compiled into Maestro. Only the owner's retire answer retires it: its log is kept and it is never written again. Any other answer changes nothing and is reported declined on every call. To ask again after a decline, or once the instance changed owner (proposal_stale), pass again: true with ledger and ask. Call it until it says retired or declined. It takes no answer and no ask id. Needs a verified session.",
        authority: Authority::AgentWrite,
        request: None,
        scope: flow::FLOWS,
        ui: Ui::None,
        schema: schema_of::<flow::FlowProposeArgs>,
    },
    ToolSpec {
        name: flow::AUTHORIZE_GRAPH,
        title: "Authorize a compiled dynamic execution graph",
        description: "Authorize a compiled ExecutionGraph@1 (`SubflowCompiled`) for dynamic execution (`uses: dynamic(<node>)`), recording `GraphAuthorized` bound to `(node, source_digest, ir_hash, base_sha)`. Verifies the live repository HEAD against `base_sha`, enforces `MAX_SPAWN`, and when `requires_owner_approval` is true requires a non-circular owner `Answered` receipt on a `Class::Human` gate bound to the compile node.",
        authority: Authority::AgentWrite,
        request: None,
        scope: flow::FLOWS,
        ui: Ui::None,
        schema: schema_of::<flow::FlowAuthorizeGraphArgs>,
    },
    ToolSpec {
        name: flow::ACK_DEAD_LETTER,
        title: "Acknowledge a dead-lettered map item",
        description: "Acknowledge an active-epoch dead-lettered map item (`ItemDeadLettered`), appending `DeadLetterAcknowledged` so the stop-gate hold for that item clears.",
        authority: Authority::AgentWrite,
        request: None,
        scope: flow::FLOWS,
        ui: Ui::None,
        schema: schema_of::<flow::FlowAckDeadLetterArgs>,
    },
];

fn parse<T: for<'de> Deserialize<'de>>(args: Value) -> Result<T, McpError> {
    serde_json::from_value(args).map_err(|e| McpError::invalid_params(e.to_string(), None))
}

fn parse_work_state(label: &str) -> Result<WorkState, McpError> {
    serde_json::from_value(Value::String(label.to_string()))
        .map_err(|_| McpError::invalid_params(format!("unknown state `{label}`"), None))
}

/// The asks `ledger#id` names in `section`, and the read errors that may hide one. A uid names
/// one ask; a bare id names one only when no other uid-less ask shares it. A ledger that did not
/// parse, or an entry in it that did not, may be the one asked for: that is "unreadable", which
/// is not the same as "no such ask". Errors name the folder the registry chose; an unresolved one
/// names no file.
pub(crate) fn ask_matches<'a>(
    store: &Store,
    section: &'a maestro_core::Section<Vec<maestro_store::LedgerFile>>,
    ledger: &str,
    id: &str,
) -> (Vec<&'a maestro_core::ask::Ask>, Vec<maestro_core::SourceError>) {
    let matches = section
        .data
        .iter()
        .flatten()
        .filter(|lf| lf.file == ledger)
        .flat_map(|lf| lf.ledger.asks.iter())
        .filter(|ask| ask.uid.as_deref() == Some(id) || (ask.uid.is_none() && ask.id == id))
        .collect();
    let file_at = match store.rel(maestro_store::ASKS) {
        Ok(dir) => format!("{dir}/{ledger}"),
        Err(_) => section.source.clone(),
    };
    let unread = section
        .errors
        .iter()
        .filter(|e| e.at == file_at || e.at.starts_with(&format!("{file_at}#")) || e.at == section.source)
        .cloned()
        .collect();
    (matches, unread)
}

/// Run one tool using host registries from the environment when configured.
pub fn call(store: &Store, name: &str, args: Value) -> Result<Value, McpError> {
    let hosts = maestro_hosts::SurfaceRegistry::from_env();
    call_with_hosts(store, &hosts, name, args)
}

/// Run one tool against an explicit [`maestro_hosts::SurfaceRegistry`]. A caller with no claim
/// of its own takes the one in this process's caller variables (see [`Ambient`]).
pub fn call_with_hosts(
    store: &Store,
    hosts: &maestro_hosts::SurfaceRegistry,
    name: &str,
    args: Value,
) -> Result<Value, McpError> {
    dispatch(store, hosts, Ambient::Caller, name, args)
}

/// Whose environment this process is, for the caller variables (`MAESTRO_CALLER_CWD`,
/// `MAESTRO_DIRECT_TOKEN`, `MAESTRO_CALLER_NODE`, `MAESTRO_BRIDGE_CREDENTIAL`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ambient {
    /// The caller's own process (the CLI, or a stdio server its harness started): a caller with
    /// no claim in its arguments takes the claim in the variables.
    Caller,
    /// A shared daemon (`maestro serve --http`): its variables are nobody's claim, so a caller
    /// is verified only from its own arguments.
    Shared,
}

fn dispatch(
    store: &Store,
    hosts: &maestro_hosts::SurfaceRegistry,
    ambient: Ambient,
    name: &str,
    args: Value,
) -> Result<Value, McpError> {
    let args = if args.is_null() { json!({}) } else { args };
    match name {
        "maestro_snapshot" => {
            let mut snap = views::snapshot(store);
            // Live prompts fail open with a signal (BRO-3846): what did not read is an error of
            // the section, so the needs never look complete when they are not.
            let live = hosts.live_permission_report(None, None);
            snap.needs.errors.extend(live.errors());
            if let Some(list) = snap.needs.data.as_mut() {
                list.extend(live.needs);
            }
            Ok(json!(snap))
        }
        "maestro_wait_for_decision" => {
            let decision = tasks::DecisionView::read(store, parse(args)?, false);
            Ok(decision.fallback("inspect"))
        }
        "maestro_health_report" => {
            let report: tasks::ReportArgs = parse(args)?;
            report.section.read(store)
        }
        "maestro_needs_list" => {
            let a: NeedsArgs = parse(args)?;
            let snap = views::snapshot(store);
            let mut section = snap.needs;
            if let Some(list) = section.data.as_mut() {
                if a.project.is_none() {
                    let live = hosts.live_permission_report(None, None);
                    section.errors.extend(live.errors());
                    list.extend(live.needs);
                } else if let Some(p) = a.project.as_deref() {
                    list.retain(|n| n.project.as_deref() == Some(p));
                }
            }
            Ok(json!(section))
        }
        "maestro_asks_list" => {
            let a: AsksArgs = parse(args)?;
            enum Filter {
                Open,
                Answered,
                Archived,
                Expired,
                All,
            }
            let filter = match a.state.as_deref().unwrap_or("open") {
                "open" => Filter::Open,
                "answered" => Filter::Answered,
                "archived" => Filter::Archived,
                "expired" => Filter::Expired,
                "all" => Filter::All,
                other => return Err(McpError::invalid_params(format!("unknown ask state `{other}`"), None)),
            };
            let now_us = views::timestamp_us(views::now());
            let section = store.asks();
            let unlanded = views::unlanded(store, section.data.as_deref().unwrap_or_default());
            // Each row says what `views::waits` decides: null when it is not known, and null when
            // the store reads the working tree (nothing lands onto it, so no claim is made).
            let worktree = store.reads_worktree();
            let limit = a.limit.unwrap_or(50);
            let matching: Vec<_> = section
                .data
                .iter()
                .flatten()
                .flat_map(|lf| lf.ledger.asks.iter().map(move |ask| (lf, ask)))
                .filter(|(_, ask)| match filter {
                    Filter::Open => ask.is_open_at(now_us),
                    Filter::Answered => ask.state() == AskState::Answered,
                    Filter::Archived => ask.state() == AskState::Archived || ask.is_expired_at(now_us),
                    Filter::Expired => ask.is_expired_at(now_us),
                    Filter::All => true,
                })
                .filter(|(_, ask)| !a.blocking || ask.blocking)
                .filter(|(_, ask)| a.project.is_none() || ask.project == a.project)
                .collect();
            let total = matching.len();
            let rows: Vec<Value> = matching
                .into_iter()
                .take(limit)
                .map(|(lf, ask)| {
                    json!({
                        "ledger": lf.file,
                        "id": ask.handle(),
                        "title": ask.title(),
                        "state": ask.state(),
                        "expired": ask.is_expired_at(now_us),
                        "expires_at": ask.expires_at,
                        "class": ask.class,
                        "blocking": ask.blocking,
                        "project": ask.project,
                        "asked_at": ask.asked_at,
                        "recommended": ask.recommended().map(|o| &o.id),
                        "hash": ask.hash(),
                        "waiting_to_land": if worktree { None } else { views::waits(&section, &unlanded, lf, ask) },
                    })
                })
                .collect();
            let mut errors = section.errors;
            errors.extend(unlanded.errors);
            Ok(json!({
                "source": section.source,
                "errors": errors,
                "readable": section.data.is_some(),
                "total": total,
                "truncated": total > rows.len(),
                "asks": rows,
            }))
        }
        "maestro_ask_get" => {
            let a: AskGetArgs = parse(args)?;
            let section = store.asks();
            let (matches, unread) = ask_matches(store, &section, &a.ledger, &a.id);
            match matches.as_slice() {
                [ask] => {
                    let expired = ask.is_expired_at(views::timestamp_us(views::now()));
                    Ok(json!({
                        "source": section.source,
                        "state": ask.state(),
                        "expired": expired,
                        "hash": ask.hash(),
                        "ask": ask,
                        "row": ask.row,
                    }))
                }
                [] if !unread.is_empty() => Ok(json!({
                    "source": section.source,
                    "state": "unreadable",
                    "detail": format!("{}#{} was not found, and part of {} could not be read", a.ledger, a.id, a.ledger),
                    "errors": unread,
                })),
                [] => {
                    Err(McpError::invalid_params(format!("no ask {}#{} in {}", a.ledger, a.id, section.source), None))
                }
                _ => Err(McpError::invalid_params(
                    format!("{}#{} names {} asks; address it by uid", a.ledger, a.id, matches.len()),
                    None,
                )),
            }
        }
        "maestro_work_list" => {
            let a: WorkArgs = parse(args)?;
            let state = a.state.as_deref().map(parse_work_state).transpose()?;
            let section = store.work();
            let items: Vec<_> = views::work_by_state(section.data.as_deref().unwrap_or_default(), state)
                .into_iter()
                .take(a.limit.unwrap_or(50))
                .cloned()
                .collect();
            Ok(
                json!({ "source": section.source, "errors": section.errors, "readable": section.data.is_some(), "items": items }),
            )
        }
        "maestro_loops_get" => {
            let a: LoopsArgs = parse(args)?;
            let mut section = views::snapshot(store).loops;
            if let Some(rows) = section.data.as_mut() {
                rows.retain(|r| {
                    a.id.as_deref().is_none_or(|id| r.id == id)
                        && (!a.drifting || !r.drift.is_empty() || !r.notices.is_empty())
                });
            }
            Ok(json!(section))
        }
        "maestro_initiatives_list" => {
            let a: InitiativesArgs = parse(args)?;
            let section =
                store.initiatives().map(|v| v.into_iter().filter(|i| a.all || i.status.is_live()).collect::<Vec<_>>());
            Ok(json!(section))
        }
        "maestro_fleet_get" => Ok(json!(store.fleet())),
        "maestro_ui_catalog" => Ok(maestro_view::catalog()),
        "maestro_ui_render" => {
            let a: UiRenderArgs = parse(args)?;
            let snapshot = match a.format.as_deref().unwrap_or("app") {
                "app" => false,
                "snapshot" => true,
                other => return Err(McpError::invalid_params(format!("unknown format `{other}`"), None)),
            };
            let theme = match a.theme.as_deref() {
                None => None,
                Some(t @ ("light" | "dark")) => Some(t),
                Some(other) => return Err(McpError::invalid_params(format!("unknown theme `{other}`"), None)),
            };
            let spec = json!({ "root": a.root, "blocks": a.blocks });
            let v = maestro_view::validate(&spec).map_err(|e| McpError::invalid_params(e, None))?;
            let origin = owner_web::web_origin();
            let r = maestro_view::render_app(store, &v, maestro_store::views::now(), origin.as_deref());
            let mut out = json!(r);
            out["text"] = if snapshot {
                Value::String(maestro_view::page::snapshot(&r.html, theme))
            } else {
                Value::String(render_summary(&r))
            };
            Ok(out)
        }
        "maestro_ui_poll" => {
            let a: UiPollArgs = parse(args)?;
            let v = maestro_view::validate(&a.spec).map_err(|e| McpError::invalid_params(e, None))?;
            let origin = owner_web::web_origin();
            let r = maestro_view::render_app(store, &v, maestro_store::views::now(), origin.as_deref());
            if a.revision.as_deref() == Some(r.revision.as_str()) {
                Ok(json!({ "revision": r.revision, "changed": false, "tree": r.tree }))
            } else {
                let mut out = json!(r);
                out["changed"] = Value::Bool(true);
                Ok(out)
            }
        }
        "maestro_context" => {
            let a: ContextArgs = parse(args)?;
            let packet = build_context_packet(store, hosts, &a);
            let markdown = packet.render_markdown_options(a.max_needs.unwrap_or(8), a.verbose);
            Ok(json!({ "markdown": markdown, "packet": packet }))
        }
        flow::START
        | flow::NEXT
        | flow::CLAIM
        | flow::COMPLETE
        | flow::CHOOSE
        | flow::STATUS
        | flow::SPINE
        | flow::HEARTBEAT
        | flow::ASK
        | flow::PROPOSE_ADOPTION
        | flow::PROPOSE_RETIREMENT
        | flow::OPEN
        | flow::AUTHORIZE_GRAPH
        | flow::ACK_DEAD_LETTER => flow::call(&store.paths, hosts, ambient, name, args),
        other => match request_of(other) {
            Some(kind) => agent_request_in(store, hosts, ambient, kind, args),
            None => Err(McpError::invalid_params(format!("unknown tool `{other}`"), None)),
        },
    }
}

fn request_of(tool: &str) -> Option<RequestKind> {
    TOOLS.iter().find(|t| t.name == tool).and_then(|t| t.request)
}

fn session_of(text: &str) -> Result<maestro_core::session::SessionRef, McpError> {
    text.parse().map_err(|e: String| McpError::invalid_params(format!("`session`: {e}"), None))
}

fn resolve_caller(
    hosts: &maestro_hosts::SurfaceRegistry,
    session: &maestro_core::session::SessionRef,
    args: &Value,
    ambient: Ambient,
) -> Result<(maestro_core::session::SessionRef, Principal), McpError> {
    Ok(match verified_caller(hosts, Some(session), args, ambient, Check::Request)? {
        Some(verified) => (verified.session().clone(), maestro_hosts::verified_identity(&verified)),
        None => (session.clone(), Principal::Unverified),
    })
}

/// Which caller check a call needs. Attributed identity (BRO-3846) applies only to flow writes
/// (`Authority::AgentWrite`, `flow open`, the stop gate); an agent request keeps the rules it had,
/// so a claimless one stays [`Principal::Unverified`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Check {
    Request,
    Write,
}

/// The claim fields a caller presented: from its arguments or, in its own process, the caller
/// variables.
struct Presented {
    cwd: Option<String>,
    token: Option<String>,
    node: Option<String>,
    credential: Option<maestro_hosts::BridgeCredential>,
}

impl Presented {
    fn read(args: &Value, ambient: Ambient) -> Result<Self, McpError> {
        let var = |key: &str| match ambient {
            Ambient::Caller => std::env::var(key).ok().filter(|s| !s.is_empty()),
            Ambient::Shared => None,
        };
        let cwd = args.get("cwd").and_then(Value::as_str).map(str::to_owned).or_else(|| var("MAESTRO_CALLER_CWD"));
        let token =
            args.get("token").and_then(Value::as_str).map(str::to_owned).or_else(|| var("MAESTRO_DIRECT_TOKEN"));
        let node = args.get("node").and_then(Value::as_str).map(str::to_owned).or_else(|| var("MAESTRO_CALLER_NODE"));
        let credential: Option<maestro_hosts::BridgeCredential> = match args.get("credential") {
            Some(v) => Some(
                serde_json::from_value(v.clone())
                    .map_err(|e| McpError::invalid_params(format!("`credential`: {e}"), None))?,
            ),
            None => match var("MAESTRO_BRIDGE_CREDENTIAL") {
                Some(raw) => Some(
                    serde_json::from_str(&raw)
                        .map_err(|e| McpError::invalid_params(format!("MAESTRO_BRIDGE_CREDENTIAL: {e}"), None))?,
                ),
                None => None,
            },
        };
        Ok(Self { cwd, token, node, credential })
    }

    /// A credential or token was presented: the credential verifier decides, in full.
    fn credentialed(&self) -> bool {
        self.credential.is_some() || self.token.is_some()
    }
}

/// Whether a caller presents a credential or a token, in `args` or (in its own process) the caller
/// variables: then the credential verifier decides its identity, never attribution. A credential
/// that does not parse is presented all the same: its parse error is the refusal, never `false`.
pub(crate) fn presented_credential(args: &Value, ambient: Ambient) -> Result<bool, McpError> {
    Presented::read(args, ambient).map(|p| p.credentialed())
}

const MAX_PEERS: usize = 10;
const MAX_PULL_REQUESTS: usize = 10;

fn normalize_lexical(path: &str) -> std::path::PathBuf {
    let mut out = std::path::PathBuf::new();
    for c in std::path::Path::new(path).components() {
        match c {
            std::path::Component::ParentDir => {
                out.pop();
            }
            std::path::Component::CurDir => {}
            other => out.push(other),
        }
    }
    out
}

fn is_trunk_branch(b: &str) -> bool {
    matches!(b, "main" | "master")
}

fn self_session_ids(explicit: Option<&str>) -> Vec<String> {
    let mut ids = Vec::new();
    if let Some(s) = explicit.map(str::trim).filter(|s| !s.is_empty()) {
        ids.push(s.to_string());
    }
    for var in [maestro_hosts::T3CODE_THREAD_ID, maestro_hosts::CODEX_THREAD_ID, "MAESTRO_SESSION_ID"] {
        if let Ok(v) = std::env::var(var) {
            let trimmed = v.trim();
            if !trimmed.is_empty() && !ids.iter().any(|x| x == trimmed) {
                ids.push(trimmed.to_string());
            }
        }
    }
    ids
}

fn pr_is_open(state: Option<&str>) -> bool {
    !matches!(state.map(|s| s.to_ascii_lowercase()).as_deref(), Some("merged" | "closed"))
}

fn build_context_packet(store: &Store, hosts: &maestro_hosts::SurfaceRegistry, args: &ContextArgs) -> ContextPacket {
    let mut packet = views::context(
        store,
        ContextScope {
            cwd: args.cwd.clone(),
            project: args.project.clone(),
            branch: None,
            initiative: args.initiative.clone(),
        },
    );

    let scoped = packet.scope.is_scoped();
    let live_report = hosts.live_context_report(None, None);
    let self_ids = self_session_ids(args.session.as_deref());
    let caller_cwd = packet.scope.cwd.as_deref().filter(|s| !s.is_empty()).map(normalize_lexical);
    let caller_branch = packet.scope.branch.as_deref().filter(|s| !s.is_empty());

    let mut peers: Vec<PeerSession> = Vec::new();
    let mut pr_map: std::collections::BTreeMap<(String, u64), PullRequestBrief> = std::collections::BTreeMap::new();
    for existing in packet.pull_requests.drain(..) {
        pr_map.insert((existing.repository.to_ascii_lowercase(), existing.number), existing);
    }

    for live in &live_report.sessions {
        let session_str = live.session.to_string();
        let is_self = self_ids.iter().any(|id| id == &live.session.id || id == &session_str);
        let peer_cwd = (!live.cwd.is_empty()).then(|| normalize_lexical(&live.cwd));
        let peer_project = (!live.cwd.is_empty())
            .then(|| views::project_of(std::path::Path::new(&live.cwd), &store.paths.workspace))
            .flatten();
        let peer_branch = live.branch.clone().or_else(|| {
            (!live.cwd.is_empty())
                .then(|| views::branch_of_in_workspace(std::path::Path::new(&live.cwd), &store.paths.workspace))
                .flatten()
        });

        let same_worktree = caller_cwd.is_some() && caller_cwd == peer_cwd;
        let project_match = !scoped
            || same_worktree
            || peer_project.as_deref().is_some_and(|pp| {
                packet.scope.project.as_deref().is_some_and(|sp| views::matches_project(pp, sp))
                    || packet.scope.initiative.as_deref().is_some_and(|si| views::matches_project(pp, si))
            })
            || live.pull_requests.iter().any(|pr| {
                pr_is_open(pr.state.as_deref())
                    && packet.scope.project.as_deref().is_some_and(|sp| views::matches_project(&pr.repository, sp))
            });

        for pr in &live.pull_requests {
            if !pr_is_open(pr.state.as_deref()) {
                continue;
            }
            let pr_in_scope = !scoped
                || packet.scope.project.as_deref().is_some_and(|sp| views::matches_project(&pr.repository, sp))
                || peer_project
                    .as_deref()
                    .is_some_and(|pp| packet.scope.project.as_deref().is_some_and(|sp| views::matches_project(pp, sp)));
            if !pr_in_scope {
                continue;
            }
            let key = (pr.repository.to_ascii_lowercase(), pr.number);
            let entry = pr_map.entry(key).or_insert_with(|| PullRequestBrief {
                repository: pr.repository.clone(),
                number: pr.number,
                url: pr.url.clone(),
                title: pr.title.clone(),
                branch: pr.branch.clone().or_else(|| peer_branch.clone()),
                state: pr.state.clone().unwrap_or_else(|| "open".to_string()),
                checks: pr.checks.clone(),
                review: pr.review.clone(),
                mergeable: pr.mergeable.clone(),
                owner_session: Some(session_str.clone()),
            });
            if entry.url.is_none() {
                entry.url = pr.url.clone();
            }
            if entry.title.is_none() {
                entry.title = pr.title.clone();
            }
            if entry.branch.is_none() {
                entry.branch = pr.branch.clone().or_else(|| peer_branch.clone());
            }
            if entry.checks.is_none() {
                entry.checks = pr.checks.clone();
            }
            if entry.review.is_none() {
                entry.review = pr.review.clone();
            }
            if entry.mergeable.is_none() {
                entry.mergeable = pr.mergeable.clone();
            }
            if entry.owner_session.is_none() {
                entry.owner_session = Some(session_str.clone());
            }
        }

        if scoped && project_match {
            packet.needs.extend(live.needs.iter().cloned());
        }

        if is_self || !project_match {
            continue;
        }

        let mut collisions = Vec::new();
        if same_worktree {
            collisions.push("same-worktree".to_string());
        }
        if let (Some(cb), Some(pb)) = (caller_branch, peer_branch.as_deref())
            && cb == pb
            && (same_worktree || !is_trunk_branch(cb))
        {
            collisions.push("same-branch".to_string());
        }
        let open_pr_nums: Vec<u64> =
            live.pull_requests.iter().filter(|pr| pr_is_open(pr.state.as_deref())).map(|pr| pr.number).collect();
        if let Some(cb) = caller_branch
            && !is_trunk_branch(cb)
            && live.pull_requests.iter().any(|pr| pr_is_open(pr.state.as_deref()) && pr.branch.as_deref() == Some(cb))
        {
            collisions.push("same-pr".to_string());
        }

        peers.push(PeerSession {
            session: session_str,
            surface: live.session.surface.as_str().to_string(),
            harness: live.harness.clone(),
            status: live.status.clone(),
            title: live.title.clone(),
            branch: peer_branch,
            cwd: (!live.cwd.is_empty()).then(|| live.cwd.clone()),
            pr_numbers: open_pr_nums,
            collisions,
        });
    }

    peers.sort_by(|a, b| {
        a.collisions
            .is_empty()
            .cmp(&b.collisions.is_empty())
            .then_with(|| {
                let active = |s: &Option<String>| matches!(s.as_deref(), Some("running" | "working" | "starting"));
                active(&b.status).cmp(&active(&a.status))
            })
            .then_with(|| a.session.cmp(&b.session))
    });
    peers.truncate(MAX_PEERS);
    packet.peers = peers;

    let mut prs: Vec<PullRequestBrief> = pr_map.into_values().collect();
    prs.sort_by(|a, b| a.repository.cmp(&b.repository).then_with(|| b.number.cmp(&a.number)));
    prs.truncate(MAX_PULL_REQUESTS);
    packet.pull_requests = prs;

    let degraded = live_report.permissions.degraded_surfaces();
    if packet.scope.project.is_none() && packet.scope.initiative.is_none() {
        packet.needs.extend(live_report.permissions.needs);
    }
    if !degraded.is_empty() {
        packet.needs_complete = false;
        for (surface, n) in degraded {
            packet.degraded.push(format!("{} permission prompts ({n} unread)", surface.as_str()));
        }
    }

    packet
}

/// A refused caller, as every caller check reports one.
fn refused(refusal: maestro_hosts::IdentityRefusal) -> McpError {
    McpError::invalid_params(
        format!("caller identity refused ({:?}): {}", refusal.reason, refusal.message),
        Some(json!({ "reason": refusal.reason, "refused": true })),
    )
}

fn refuse(reason: maestro_hosts::RefusalReason, message: impl Into<String>) -> McpError {
    refused(maestro_hosts::IdentityRefusal::new(reason, message))
}

/// The caller, verified against its surface's registry from the claim in `args` (or, in the
/// caller's own process, the `MAESTRO_*` caller variables). `None` when its surface has no
/// registry here and it makes no claim: an unverified caller. A claim that does not verify is an
/// error.
///
/// A flow write in attributed mode (BRO-3846, the default; `MAESTRO_IDENTITY=strict` turns it off)
/// follows the spec's decision matrix, credential first:
/// - a presented credential or token runs the existing verifier in full, and its result is final:
///   it never falls back to attribution. Before it, in the caller's own process, a thread variable
///   that contradicts the claim is refused: one that does not resolve, or names another thread, or
///   any T3 variable beside a Paseo or Direct claim (a T3 thread is never such a session);
/// - with none, a T3 claim (or no session at all) is verified through the thread its process's
///   own thread variable resolves to (`attribution_missing` with none), and the session, when
///   named, must be that thread (`thread_mismatch`). A Paseo or Direct claim keeps its refusal.
///
/// The precedence is `registry_unavailable`, `attribution_unresolved`, `thread_mismatch`, then the
/// result. A shared daemon has no caller environment, so it never attributes. `session` is `None`
/// only for a flow write that names none: the thread's own session is derived.
pub(crate) fn verified_caller(
    hosts: &maestro_hosts::SurfaceRegistry,
    session: Option<&maestro_core::session::SessionRef>,
    args: &Value,
    ambient: Ambient,
    check: Check,
) -> Result<Option<maestro_core::session::VerifiedSession>, McpError> {
    use maestro_core::session::{SessionRef, Surface};
    use maestro_hosts::{Attributed, IdentityMode, RefusalReason};
    let presented = Presented::read(args, ambient)?;
    let write = check == Check::Write;
    let mode = |p: &Presented| if p.credential.is_some() { "bridge-credential" } else { "direct-token" };
    if !write || hosts.identity_mode() == IdentityMode::Strict {
        let Some(session) = session else {
            return Err(refuse(
                RefusalReason::MissingSessionId,
                "no session was named, and strict identity derives none: pass your session",
            ));
        };
        // Strict mode ignores thread variables; a write still records its audit facts.
        let audit = write.then(|| mode(&presented));
        let verified = claimed(hosts, session, presented, None)?;
        return Ok(verified.map(|v| match audit {
            Some(m) => v.with_audit(hosts.audit(m, None)),
            None => v,
        }));
    }
    // Attributed: the caller's own variables, never a shared daemon's.
    let has_vars = ambient == Ambient::Caller && !hosts.thread_vars().is_empty();
    let host = hosts.t3_environment();
    // The resolved thread's session: its registry environment id, the canonical one.
    let thread_session = |thread: &str, environment: &Option<String>| SessionRef {
        surface: Surface::T3,
        environment: environment.clone().or_else(|| host.clone()),
        id: thread.to_string(),
    };
    // The session named must be the resolved thread's, once canonical: `local`, `-` and the
    // registry's environment id are one; another environment, or another thread, is a mismatch.
    let check_named = |named: &SessionRef, a: &maestro_hosts::Attribution, env: &Option<String>| {
        let thread = thread_session(&a.thread, env);
        if named.canonical(thread.environment.as_deref()) != thread {
            return Err(refuse(
                RefusalReason::ThreadMismatch,
                format!("{} names T3 thread {}, but the claimed session is {named}", a.variable, a.thread),
            ));
        }
        Ok::<(), McpError>(())
    };
    if presented.credentialed() {
        let mut attribution = None;
        let mut session = session.cloned();
        if has_vars {
            if let Some(named) = session.as_ref().filter(|s| s.surface != Surface::T3) {
                return Err(refuse(
                    RefusalReason::ThreadMismatch,
                    format!(
                        "this process carries a T3 thread variable ({}), which can never name the {} session {named}",
                        hosts.thread_vars().names().join(", "),
                        named.surface.as_str()
                    ),
                ));
            }
            match hosts.attribution() {
                Attributed::Absent => {}
                Attributed::Refused(r) => return Err(refused(r)),
                Attributed::Resolved { attribution: a, environment } => {
                    let named = session.get_or_insert_with(|| thread_session(&a.thread, &environment));
                    check_named(named, &a, &environment)?;
                    attribution = Some(a);
                }
            }
        }
        let Some(session) = session else {
            return Err(refuse(
                RefusalReason::AttributionMissing,
                "no session was named and this process carries no T3 thread variable to derive one from",
            ));
        };
        let session = session.canonical(host.as_deref());
        let m = mode(&presented);
        let verified = claimed(hosts, &session, presented, None)?;
        return Ok(verified.map(|v| v.with_audit(hosts.audit(m, attribution.as_ref()))));
    }
    if let Some(named) = session.filter(|s| s.surface != Surface::T3) {
        // A Paseo or Direct claim with no credential: refused as before.
        return claimed(hosts, named, presented, None);
    }
    if !has_vars {
        let why = match ambient {
            Ambient::Shared => {
                "a shared daemon has no caller environment, so an unsigned T3 write needs a bridge credential"
            }
            Ambient::Caller => {
                "this process carries no T3 thread variable (T3CODE_THREAD_ID or CODEX_THREAD_ID), and no credential was presented"
            }
        };
        return Err(refuse(RefusalReason::AttributionMissing, why));
    }
    let (a, environment) = match hosts.attribution() {
        Attributed::Absent => {
            return Err(refuse(RefusalReason::AttributionMissing, "this process carries no T3 thread variable"));
        }
        Attributed::Refused(r) => return Err(refused(r)),
        Attributed::Resolved { attribution, environment } => (attribution, environment),
    };
    if let Some(named) = session {
        check_named(named, &a, &environment)?;
    }
    let session = thread_session(&a.thread, &environment);
    let verified = claimed(hosts, &session, presented, Some(a.clone()))?;
    Ok(verified.map(|v| v.with_audit(hosts.audit("t3-attributed", Some(&a)))))
}

/// The credential verifier, as it ran before BRO-3846, for `session` and the presented claim. With
/// `attribution` (an unsigned T3 claim the caller check resolved from this process's own thread
/// variable), the pre-check lets it through to the registry, which verifies the thread.
fn claimed(
    hosts: &maestro_hosts::SurfaceRegistry,
    session: &maestro_core::session::SessionRef,
    presented: Presented,
    attribution: Option<maestro_hosts::Attribution>,
) -> Result<Option<maestro_core::session::VerifiedSession>, McpError> {
    let Presented { cwd: arg_cwd, token: arg_token, node: arg_node, credential: arg_cred } = presented;
    let has_claim_meta = arg_cwd.is_some() || arg_token.is_some() || arg_node.is_some() || arg_cred.is_some();
    let attributed = session.surface == maestro_core::session::Surface::T3 && attribution.is_some();
    if !hosts.has_configured_surface(&session.surface) && !has_claim_meta && !attributed {
        return Ok(None);
    }
    if arg_cred.is_none()
        && (session.surface != maestro_core::session::Surface::Direct || arg_token.is_none())
        && !attributed
    {
        return Err(McpError::invalid_params(
            "caller identity refused (InvalidToken): authenticated bridge credential or launch token is required",
            Some(json!({ "reason": "invalid_token", "refused": true })),
        ));
    }
    let mut claim = maestro_hosts::CallerClaim {
        surface: session.surface.clone(),
        session_id: Some(session.id.clone()),
        cwd: arg_cwd,
        token: arg_token,
        peer: None,
        node: None,
        credential: arg_cred,
        generation: None,
        attribution,
    };
    if let Some(raw_node) = arg_node {
        let parsed = raw_node
            .parse::<maestro_hosts::NodeId>()
            .map_err(|e| McpError::invalid_params(format!("`node`: {e}"), None))?;
        claim = claim.with_node(parsed);
    }
    let verified = hosts.verify_caller(&claim).map_err(refused)?;
    if session.environment.is_some() && session.environment != verified.session().environment {
        return Err(McpError::invalid_params(
            format!(
                "caller session environment `{}` does not match verified session `{}`",
                session,
                verified.session()
            ),
            Some(json!({ "reason": "environment_mismatch", "refused": true })),
        ));
    }
    Ok(Some(verified))
}

fn strip_auth_fields(mut args: Value) -> Value {
    if let Some(obj) = args.as_object_mut() {
        for key in ["cwd", "token", "node", "credential"] {
            obj.remove(key);
        }
    }
    args
}

/// One agent request using host registries from the environment when configured.
pub fn agent_request(store: &Store, kind: RequestKind, args: Value) -> Result<Value, McpError> {
    let hosts = maestro_hosts::SurfaceRegistry::from_env();
    agent_request_with_hosts(store, &hosts, kind, args)
}

/// One agent request verified against `hosts` when a surface registry or caller claim is present.
pub fn agent_request_with_hosts(
    store: &Store,
    hosts: &maestro_hosts::SurfaceRegistry,
    kind: RequestKind,
    args: Value,
) -> Result<Value, McpError> {
    agent_request_in(store, hosts, Ambient::Caller, kind, args)
}

/// Destination classification recorded at ask filing time (BRO-4229).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum AskDestination {
    /// Resolved to an exact open thread on this host's local T3 environment.
    ResolvedLocal,
    /// Names a linked remote T3 environment (not verifiable against local threads, never routed
    /// locally by the local T3 CLI transport).
    RemoteLinked { environment_id: String },
    /// Non-T3 surface (for example `paseo` or `direct`), preserved as-is.
    NonT3,
    /// T3 session filed on a host with no T3 registry installed (not checked against a registry).
    UnverifiedNoRegistry,
}

impl AskDestination {
    fn as_json(&self, session: &maestro_core::session::SessionRef) -> Value {
        match self {
            AskDestination::ResolvedLocal => {
                json!({ "session": session.to_string(), "status": "resolved_local" })
            }
            AskDestination::RemoteLinked { environment_id } => json!({
                "session": session.to_string(),
                "status": "remote_linked",
                "environment": environment_id,
                "direct_t3_cli_routable": false,
            }),
            AskDestination::NonT3 => json!({ "session": session.to_string(), "status": "non_t3" }),
            AskDestination::UnverifiedNoRegistry => {
                json!({ "session": session.to_string(), "status": "unverified_no_registry" })
            }
        }
    }
}

/// Resolve the asking session and caller authority for `maestro_ask_file` (BRO-4229).
///
/// - Credentialed callers verify strictly through `verified_caller` and keep `Principal::Verified`.
/// - Uncredentialed callers in a T3 child process (`Ambient::Caller`, `Attributed`, thread vars
///   present) resolve their exact thread via `hosts.attribution()`, refuse any contradictory
///   `session` argument (including shortened UUIDs or worktree labels), preserve configured-surface
///   credential requirements, and stay `Principal::Unverified`.
/// - Uncredentialed callers without T3 process vars (including the shared HTTP daemon
///   `Ambient::Shared`) verify `t3:*` destinations against `hosts.resolve_t3_destination`:
///   exact live local threads canonicalize to the host's authoritative environment id while
///   staying `Principal::Unverified`; unresolved destinations (short UUIDs, worktree labels,
///   archived/deleted/unknown threads) and unlinked remote environments are refused; an unreadable
///   present T3 registry fails closed; linked remote environments are preserved verbatim without
///   local lookup; and non-T3 callers are preserved.
fn resolve_ask_filer(
    hosts: &maestro_hosts::SurfaceRegistry,
    session_opt: Option<&str>,
    args: &Value,
    ambient: Ambient,
) -> Result<(maestro_core::session::SessionRef, Principal, AskDestination), McpError> {
    use maestro_core::session::Surface;
    use maestro_hosts::{Attributed, IdentityMode, RefusalReason, T3Destination};

    let named = session_opt.map(session_of).transpose()?;
    let presented = Presented::read(args, ambient)?;

    if presented.credentialed() {
        let check = if hosts.identity_mode() == IdentityMode::Attributed { Check::Write } else { Check::Request };
        let verified = verified_caller(hosts, named.as_ref(), args, ambient, check)?.ok_or_else(|| {
            refuse(RefusalReason::InvalidToken, "presented credential did not verify against any configured surface")
        })?;
        let session = verified.session().clone();
        let dest = if session.surface == Surface::T3 { AskDestination::ResolvedLocal } else { AskDestination::NonT3 };
        return Ok((session, maestro_hosts::verified_identity(&verified), dest));
    }

    let has_vars =
        ambient == Ambient::Caller && hosts.identity_mode() != IdentityMode::Strict && !hosts.thread_vars().is_empty();
    if has_vars {
        if let Some(ref s) = named
            && s.surface != Surface::T3
        {
            let var = hosts.thread_vars().iter().next().map(|v| v.name.as_str()).unwrap_or("T3 thread variable");
            return Err(refuse(
                RefusalReason::ThreadMismatch,
                format!(
                    "this process carries a T3 thread variable ({var}), which can never name the {} session {s}",
                    s.surface.as_str()
                ),
            ));
        }
        let (attribution, environment) = match hosts.attribution() {
            Attributed::Resolved { attribution, environment } => (attribution, environment),
            Attributed::Refused(r) => return Err(refused(r)),
            Attributed::Absent => {
                return Err(refuse(
                    RefusalReason::AttributionMissing,
                    "no session was named and this process carries no T3 thread variable",
                ));
            }
        };
        let resolved = maestro_core::session::SessionRef {
            surface: Surface::T3,
            environment: environment.or_else(|| hosts.t3_environment()),
            id: attribution.thread.clone(),
        };
        if let Some(ref s) = named
            && s.canonical(resolved.environment.as_deref()) != resolved
        {
            return Err(refuse(
                RefusalReason::ThreadMismatch,
                format!(
                    "{} names T3 thread {}, but the claimed session is {s}; omit session or pass the exact full thread id",
                    attribution.variable, attribution.thread
                ),
            ));
        }
        if (hosts.has_configured_surface(&Surface::T3) || presented.cwd.is_some() || presented.node.is_some())
            && let Some(verified) = claimed(hosts, &resolved, presented, None)?
        {
            return Ok((
                verified.session().clone(),
                maestro_hosts::verified_identity(&verified),
                AskDestination::ResolvedLocal,
            ));
        }
        return Ok((resolved, Principal::Unverified, AskDestination::ResolvedLocal));
    }

    let Some(session) = named else {
        return Err(refuse(
            RefusalReason::MissingSessionId,
            "no session was named and this process carries no T3 thread variable (T3CODE_THREAD_ID or CODEX_THREAD_ID): pass your full session as surface:environment/id",
        ));
    };
    if (hosts.has_configured_surface(&session.surface) || presented.cwd.is_some() || presented.node.is_some())
        && let Some(verified) = claimed(hosts, &session, presented, None)?
    {
        let s = verified.session().clone();
        let dest = if s.surface == Surface::T3 { AskDestination::ResolvedLocal } else { AskDestination::NonT3 };
        return Ok((s, maestro_hosts::verified_identity(&verified), dest));
    }
    if session.surface != Surface::T3 {
        return Ok((session, Principal::Unverified, AskDestination::NonT3));
    }
    match hosts.resolve_t3_destination(&session) {
        T3Destination::Local { session: canonical, .. } => {
            Ok((canonical, Principal::Unverified, AskDestination::ResolvedLocal))
        }
        T3Destination::Remote { session: remote, environment_id, linked, .. } => {
            if linked {
                Ok((remote, Principal::Unverified, AskDestination::RemoteLinked { environment_id }))
            } else {
                Err(McpError::invalid_params(
                    format!(
                        "T3 destination `{session}` names environment `{environment_id}`, which is neither this host's T3 environment nor a linked T3 environment"
                    ),
                    None,
                ))
            }
        }
        T3Destination::Unresolved { reason } => Err(McpError::invalid_params(
            format!(
                "T3 destination `{session}` does not resolve to an open T3 thread on this host ({reason}); pass the exact full T3 thread id, never a short prefix or worktree label"
            ),
            None,
        )),
        T3Destination::Unavailable { reason } => {
            if hosts.t3().is_some() {
                Err(refuse(
                    RefusalReason::RegistryUnavailable,
                    format!("cannot verify T3 destination `{session}`: {reason}"),
                ))
            } else {
                Ok((session, Principal::Unverified, AskDestination::UnverifiedNoRegistry))
            }
        }
    }
}

pub(crate) fn agent_request_in(
    store: &Store,
    hosts: &maestro_hosts::SurfaceRegistry,
    ambient: Ambient,
    kind: RequestKind,
    args: Value,
) -> Result<Value, McpError> {
    let session_text = args.get("session").and_then(Value::as_str).unwrap_or_default().to_string();
    let clean_args = strip_auth_fields(args.clone());
    let payload = match kind {
        RequestKind::AskFile => {
            let a: AskFileArgs = parse(clean_args)?;
            let (session, caller, destination) = resolve_ask_filer(hosts, a.session.as_deref(), &args, ambient)?;
            let mut out = file_ask_as(store, session.clone(), &caller, &a.ledger, &a.ask)?;
            if let Some(obj) = out.as_object_mut() {
                obj.insert("destination".into(), destination.as_json(&session));
            }
            return Ok(out);
        }
        RequestKind::WorkQueue => json!(parse::<WorkQueueArgs>(clean_args)?),
        RequestKind::ActionRequest => json!(parse::<ActionRequestArgs>(clean_args)?),
        RequestKind::SessionClose => json!(parse::<SessionCloseArgs>(clean_args)?),
        RequestKind::Handback => json!(parse::<HandbackArgs>(clean_args)?),
        RequestKind::Escalate => json!(parse::<EscalateArgs>(clean_args)?),
    };
    let parsed_session = session_of(&session_text)?;
    let (session, caller) = resolve_caller(hosts, &parsed_session, &args, ambient)?;
    let record = requests::new_record(kind, session, &caller, payload);
    requests::record(&store.paths, &record).map_err(file_error)?;
    Ok(json!({ "request": record, "journal": requests::journal(&store.paths) }))
}

/// Files `ask` into `ledger` for `session` as `caller`, through the writer of record, and journals
/// the request. The ask is committed to Maestro's ledger branch in its own checkout.
pub(crate) fn file_ask_as(
    store: &Store,
    session: maestro_core::session::SessionRef,
    caller: &Principal,
    ledger: &str,
    ask: &serde_json::Map<String, Value>,
) -> Result<Value, McpError> {
    requests::compose_ask(ask).map_err(|e| McpError::invalid_params(e.to_string(), None))?;
    let disk = Store::new(store.paths.clone(), maestro_store::TreeSource::GitRev("origin/main".into()));
    let rel = disk.rel(maestro_store::ASKS).map_err(|e| McpError::invalid_params(e, None))?;
    let dir = disk.paths.workspace.join(rel);
    let filed = requests::file_ask(&disk.paths, &dir, ledger, ask, &session, caller).map_err(file_error)?;
    let mut record =
        requests::new_record(RequestKind::AskFile, session, caller, json!({ "ledger": ledger, "id": filed.id }));
    record.result = Some(json!({ "ledger": filed.ledger, "id": filed.id }));
    // The ask is written, so the request failed only if its journal line was not: say both.
    if let Err(e) = requests::record(&disk.paths, &record) {
        return Err(unjournalled(&filed.ledger, &filed.id, &e));
    }
    Ok(json!({ "request": record, "validator": filed.validator, "commit": filed.commit, "landing": filed.landing }))
}

pub fn unjournalled(ledger: &std::path::Path, id: &str, e: &requests::FileError) -> McpError {
    McpError::internal_error(
        format!(
            "filed `{id}` in {}, but its requests journal line was not written: {}. The ask stands; filing it again is refused as a duplicate.",
            ledger.display(),
            // The lock's own words say "try again", which is wrong here: name only the holder.
            match e {
                requests::FileError::Lock(maestro_store::locks::LockError::Busy { holder, .. }) =>
                    format!("another writer held the journal's lock ({holder}) for the whole wait"),
                other => other.to_string().trim_end_matches('.').to_string(),
            }
        ),
        Some(json!({ "filed": { "ledger": ledger, "id": id } })),
    )
}

fn is_busy(e: &requests::FileError) -> bool {
    matches!(e, requests::FileError::Lock(maestro_store::locks::LockError::Busy { .. }))
}

/// A refusal is the caller's to fix; a busy lock is to retry (`busy: true`; the CLI exits 75).
fn file_error(e: requests::FileError) -> McpError {
    match e {
        requests::FileError::Refused(m) => McpError::invalid_params(m, None),
        other => {
            let busy = is_busy(&other);
            McpError::internal_error(other.to_string(), busy.then(|| json!({ "busy": true })))
        }
    }
}

/// What a render placed and dropped, for the model; the App shows the html itself.
fn render_summary(r: &maestro_view::Rendered) -> String {
    let mut out = format!("Rendered from {} (revision {}).", r.tree, r.revision.get(..12).unwrap_or_default());
    if r.drops.is_empty() {
        out.push_str(" Nothing was dropped.");
    } else {
        out.push_str(&format!(" {} dropped:", r.drops.len()));
        for d in &r.drops {
            out.push_str(&format!("\n- `{}`: {}", d.block, d.reason));
        }
    }
    out
}

pub const RESOURCES: &[(&str, &str, &str)] = &[
    ("maestro://snapshot", "snapshot", "Control-plane snapshot (JSON)"),
    ("maestro://needs", "needs", "Holds on the owner (JSON)"),
    ("maestro://context", "context", "Governance context for this server's workspace (markdown)"),
    (
        maestro_view::page::APP_URI,
        "view",
        "Maestro's MCP App: renders maestro_ui_render results and keeps them current",
    ),
];

/// A long-lived server. It keeps where to read, never what it read: each request
/// builds its own [`Store`], so a git revision resolves anew per call and the server
/// follows `origin/main` as it moves instead of answering from the commit it started on.
/// What the instructions add when the workspace is not the configured one (BRO-4317), so an agent
/// on a machine outside the Broomva workspace learns why every read is unread and what sets it up.
pub fn setup_note(paths: &maestro_store::Paths) -> Option<&'static str> {
    match paths.workspace_origin {
        maestro_store::WorkspaceOrigin::Missing => Some(
            " No workspace is set up here, so every read reports its source as unread: run \
             `maestro init` in the project, or set BROOMVA_WORKSPACE to a workspace checkout, then \
             restart this server.",
        ),
        maestro_store::WorkspaceOrigin::Project => Some(
            " The workspace is the project this server started in (.broomva/ or .control/), read \
             from its working tree until it has an origin/main.",
        ),
        _ => None,
    }
}

#[derive(Clone)]
pub struct MaestroServer {
    paths: Arc<maestro_store::Paths>,
    source: maestro_store::TreeSource,
    hosts: Arc<maestro_hosts::SurfaceRegistry>,
    ambient: Ambient,
    skills: Option<Arc<skills::Catalog>>,
    tasks: Option<Arc<tasks::TaskStore>>,
    task_decisions: bool,
    drain_tasks: bool,
    file_pilot: bool,
}

impl MaestroServer {
    /// A server in its caller's own process (stdio): see [`Ambient::Caller`].
    pub fn new(store: Store) -> Self {
        Self {
            paths: Arc::new(store.paths),
            source: store.requested.clone(),
            hosts: Arc::new(maestro_hosts::SurfaceRegistry::from_env()),
            ambient: Ambient::Caller,
            skills: None,
            tasks: None,
            task_decisions: false,
            drain_tasks: false,
            file_pilot: false,
        }
    }

    /// A shared daemon's server (HTTP): its caller variables verify nobody ([`Ambient::Shared`]).
    pub fn shared(mut self) -> Self {
        self.ambient = Ambient::Shared;
        self
    }

    pub fn with_hosts(mut self, hosts: maestro_hosts::SurfaceRegistry) -> Self {
        self.hosts = Arc::new(hosts);
        self
    }

    pub fn with_skills(mut self, catalog: skills::Catalog) -> Self {
        self.skills = Some(Arc::new(catalog));
        self
    }

    pub fn with_tasks(mut self, store: tasks::TaskStore) -> Self {
        self.tasks = Some(Arc::new(store));
        self
    }

    pub fn with_task_creation(mut self, decisions: bool, drain: bool) -> Self {
        self.task_decisions = decisions;
        self.drain_tasks = drain;
        self
    }

    fn client_accepts_url(context: &RequestContext<RoleServer>) -> bool {
        context.meta.client_capabilities().and_then(|caps| caps.elicitation).is_some_and(|cap| cap.url.is_some())
    }

    fn decision_call(
        &self,
        args: tasks::DecisionArgs,
        context: &RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, McpError> {
        let mut reason = "inspect";
        let mut request = None;
        if args.interactive {
            reason = "interactive_tasks_unavailable";
            if let Some(store) = self.negotiated_tasks(context)
                && Self::client_accepts_url(context)
                && let Ok(owner) = tasks::caller(self, context)
                && let Some(key) = args.retry_key.as_deref()
            {
                if let Some(task) = store.decision_retry(&owner, key, &args.ledger, &args.id)? {
                    return Ok(task_created(task));
                }
                if self.task_decisions && !self.drain_tasks {
                    request = Some((store, owner, key.to_string()));
                    reason = "ask_or_https_origin_unavailable";
                }
            }
        }
        let mut view = tasks::DecisionView::read(&self.store(), args, request.is_some());
        if let Some((store, owner, key)) = request
            && let Some(decision) = view.decision.take()
        {
            return Ok(task_created(store.decision(&owner, &key, decision)?));
        }
        Ok(CallToolResult::structured(view.fallback(reason)).into())
    }

    pub fn with_file_pilot(mut self, enabled: bool) -> Self {
        self.file_pilot = enabled;
        self
    }

    fn negotiated_download(&self, context: &RequestContext<RoleServer>) -> bool {
        self.file_pilot
            && context.protocol_version() == Some(rmcp::model::ProtocolVersion::V_2026_07_28)
            && context
                .meta
                .client_capabilities()
                .and_then(|caps| caps.extensions)
                .and_then(|mut ext| ext.remove(file_pilot::EXTENSION))
                .and_then(|mut settings| settings.remove("download"))
                .is_some_and(|download| download.is_object())
    }

    fn negotiated_tasks(&self, context: &RequestContext<RoleServer>) -> Option<&tasks::TaskStore> {
        self.tasks.as_deref().filter(|_| {
            context.protocol_version() == Some(rmcp::model::ProtocolVersion::V_2026_07_28)
                && context.meta.client_capabilities().is_some_and(|cap| cap.supports_tasks())
        })
    }

    pub fn hosts(&self) -> &maestro_hosts::SurfaceRegistry {
        &self.hosts
    }

    /// The store one request reads: resolved now, consistent within the request.
    pub fn store(&self) -> Store {
        Store::for_read((*self.paths).clone(), self.source.clone())
    }

    /// Run one tool against a store resolved for this call and this server's retained `SurfaceRegistry`.
    pub fn call(&self, name: &str, args: Value) -> Result<Value, McpError> {
        dispatch(&self.store(), &self.hosts, self.ambient, name, args)
    }

    pub fn tools() -> Vec<Tool> {
        TOOLS
            .iter()
            .map(|spec| {
                let schema = (spec.schema)();
                let object = schema.as_object().cloned().unwrap_or_default();
                let tool =
                    Tool::new(spec.name, spec.description, Arc::new(object)).with_title(spec.title).with_annotations(
                        ToolAnnotations::with_title(spec.title)
                            .read_only(spec.authority == Authority::Read)
                            .destructive(false)
                            .idempotent(spec.authority == Authority::Read)
                            .open_world(false),
                    );
                match ui_meta(spec.ui) {
                    Some(meta) => tool.with_meta(meta),
                    None => tool,
                }
            })
            .collect()
    }

    fn read_resource_text(&self, uri: &str) -> Result<(String, &'static str), McpError> {
        let store = &self.store();
        match uri {
            "maestro://snapshot" => Ok((json!(views::snapshot(store)).to_string(), "application/json")),
            "maestro://needs" => Ok((json!(views::snapshot(store).needs).to_string(), "application/json")),
            "maestro://context" => {
                let packet = build_context_packet(store, &self.hosts, &ContextArgs::default());
                Ok((packet.render_markdown(8), "text/markdown"))
            }
            maestro_view::page::APP_URI => Ok((maestro_view::page::app(), maestro_view::page::APP_MIME)),
            other => Err(McpError::resource_not_found(format!("no resource {other}"), None)),
        }
    }
}

fn task_created(mut detailed: rmcp::model::DetailedTask) -> CallToolResponse {
    // Input requests are delivered only by tasks/get, never in the creation response.
    if detailed.task.status == rmcp::model::TaskStatus::InputRequired {
        detailed.task.status = rmcp::model::TaskStatus::Working;
    }
    rmcp::model::CreateTaskResult::new(detailed.task).into()
}

/// The MCP Apps `_meta` for a tool: `ui.resourceUri` and `ui.visibility`, plus the flat
/// `ui/resourceUri` key older hosts read.
fn ui_meta(ui: Ui) -> Option<MetaObject> {
    let visibility = match ui {
        Ui::None => return None,
        Ui::Opens => json!(["model", "app"]),
        Ui::AppOnly => json!(["app"]),
    };
    let uri = maestro_view::page::APP_URI;
    let mut meta = MetaObject::new();
    meta.insert("ui".into(), json!({ "resourceUri": uri, "visibility": visibility }));
    meta.insert("ui/resourceUri".into(), json!(uri));
    Some(meta)
}

fn prompt_arg(name: &str, description: &str) -> PromptArgument {
    let mut arg = PromptArgument::default();
    arg.name = name.to_string();
    arg.description = Some(description.to_string());
    arg.required = Some(false);
    arg
}

impl ServerHandler for MaestroServer {
    async fn initialize(
        &self,
        request: rmcp::model::InitializeRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<rmcp::model::InitializeResult, McpError> {
        context.peer.set_peer_info(request.clone());
        let mut result = self.negotiate_initialize(&request)?;
        result.capabilities.extensions = None;
        Ok(result)
    }

    async fn discover(&self, _context: RequestContext<RoleServer>) -> Result<rmcp::model::DiscoverResult, McpError> {
        let mut info = self.get_info();
        if self.skills.is_some() {
            info.capabilities
                .extensions
                .get_or_insert_default()
                .insert(skills::EXTENSION.to_string(), Default::default());
        }
        if self.file_pilot {
            info.capabilities
                .extensions
                .get_or_insert_default()
                .insert(file_pilot::EXTENSION.to_string(), Default::default());
        }
        Ok(rmcp::model::DiscoverResult::from_server_info(self.supported_protocol_versions().into_owned(), info))
    }

    async fn on_custom_request(
        &self,
        request: rmcp::model::CustomRequest,
        context: RequestContext<RoleServer>,
    ) -> Result<rmcp::model::CustomResult, McpError> {
        match self.skills.as_ref() {
            Some(catalog) if context.protocol_version() == Some(rmcp::model::ProtocolVersion::V_2026_07_28) => {
                catalog.handle(request)
            }
            _ => Err(skills::unsupported(request.method)),
        }
    }

    fn get_info(&self) -> ServerConfig {
        let mut implementation = Implementation::new("maestro", env!("CARGO_PKG_VERSION"));
        implementation.title = Some("Maestro".to_string());
        implementation.description = Some("Governance and orchestration metalayer for agent fleets".to_string());
        let mut info = ServerConfig::default();
        info.capabilities = ServerCapabilities::builder().enable_tools().enable_prompts().enable_resources().build();
        if self.tasks.is_some() {
            info.capabilities
                .extensions
                .get_or_insert_default()
                .insert(rmcp::model::TASKS_EXTENSION_ID.to_string(), Default::default());
        }
        info.server_info = implementation;
        info.instructions = Some(
            "Maestro reports the governance state of the workspace: live peer sessions and collisions, \
             active PRs, owner holds, recent decisions, standing grants, capacity headroom, papercuts, \
             active rules, initiatives and loops. Call maestro_context when coordinating across parallel \
             lanes, before filing an ask or escalating to the owner, or when starting multi-file repo \
             work that needs peer-collision or decision awareness; skip it on casual or single-turn \
             prompts. Agent tools file an ask (maestro_ask_file) or record a request for the owner \
             (queue work, request an action, close with a receipt, hand back, escalate); none of them \
             starts anything. The maestro_flow tools run a flow's steps for a verified session: next and \
             status read, the others write that session's own instances, and propose_adoption and \
             propose_retirement put a change of owner or a retirement to the owner as an ask, applied \
             only on the owner's answer. Answering asks, approving work and dispatch are owner actions \
             taken in the owner's app."
                .to_string(),
        );
        if let Some(note) = setup_note(&self.paths) {
            info.instructions.get_or_insert_default().push_str(note);
        }
        info
    }

    fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> impl Future<Output = Result<ListToolsResult, McpError>> + Send + '_ {
        let mut tools = Self::tools();
        if self.negotiated_download(&context) {
            tools.push(file_pilot::tool());
        }
        std::future::ready(Ok(ListToolsResult::with_all_items(tools)))
    }

    fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> impl Future<Output = Result<CallToolResponse, McpError>> + Send + '_ {
        let this = self.clone();
        async move {
            let name = request.name.to_string();
            let args = Value::Object(request.arguments.unwrap_or_default());
            if name == "maestro_download_health_fixture" && this.negotiated_download(&context) {
                return Ok(file_pilot::result().into());
            }
            if name == "maestro_wait_for_decision" && args.get("interactive") == Some(&Value::Bool(true)) {
                let decision = parse(args)?;
                return tokio::task::spawn_blocking(move || this.decision_call(decision, &context))
                    .await
                    .map_err(|e| McpError::internal_error(e.to_string(), None))?;
            }
            if name == "maestro_health_report" && this.negotiated_tasks(&context).is_some() {
                let report: tasks::ReportArgs = parse(args.clone())?;
                if let Some(key) = report.retry_key {
                    let pending = this.clone();
                    let result = tokio::task::spawn_blocking(move || {
                        let Some(store) = pending.negotiated_tasks(&context) else { return Ok(None) };
                        let Ok(owner) = tasks::caller(&pending, &context) else { return Ok(None) };
                        if pending.drain_tasks {
                            store.report_retry(&owner, &key, report.section)
                        } else {
                            store.report(&owner, &key, report.section).map(Some)
                        }
                    })
                    .await
                    .map_err(|e| McpError::internal_error(e.to_string(), None))??;
                    if let Some(task) = result {
                        return Ok(task_created(task));
                    }
                }
            }
            // Reads shell out to git; keep them off the async workers.
            let outcome = tokio::task::spawn_blocking(move || this.call(&name, args))
                .await
                .map_err(|e| McpError::internal_error(e.to_string(), None))?;
            match outcome {
                Ok(value) => {
                    if let Some(md) = value.get("markdown").or_else(|| value.get("text")).and_then(|m| m.as_str()) {
                        let mut result = CallToolResult::structured(value.clone());
                        result.content = vec![ContentBlock::text(md.to_string())];
                        Ok(result.into())
                    } else {
                        Ok(CallToolResult::structured(value).into())
                    }
                }
                Err(e) if e.code == rmcp::model::ErrorCode::INVALID_PARAMS => {
                    Ok(CallToolResult::error(vec![ContentBlock::text(e.message.to_string())]).into())
                }
                Err(e) => Err(e),
            }
        }
    }

    async fn get_task(
        &self,
        request: rmcp::model::GetTaskParams,
        context: RequestContext<RoleServer>,
    ) -> Result<rmcp::model::GetTaskResult, McpError> {
        let server = self.clone();
        tokio::task::spawn_blocking(move || {
            let store = server.negotiated_tasks(&context).ok_or_else(|| tasks::invalid("Tasks were not negotiated"))?;
            let task = store.poll_decision(&tasks::caller(&server, &context)?, &request.task_id, &server.paths)?;
            if task.task.status == rmcp::model::TaskStatus::InputRequired && !Self::client_accepts_url(&context) {
                let mut required = rmcp::model::ClientCapabilities::default();
                required.elicitation = Some(
                    rmcp::model::ElicitationCapability::new().with_url(rmcp::model::UrlElicitationCapability::new()),
                );
                return Err(McpError::missing_required_client_capability(required));
            }
            Ok(rmcp::model::GetTaskResult::new(task))
        })
        .await
        .map_err(|e| McpError::internal_error(e.to_string(), None))?
    }

    async fn update_task(
        &self,
        request: rmcp::model::UpdateTaskParams,
        context: RequestContext<RoleServer>,
    ) -> Result<(), McpError> {
        let server = self.clone();
        tokio::task::spawn_blocking(move || {
            let store = server.negotiated_tasks(&context).ok_or_else(|| tasks::invalid("Tasks were not negotiated"))?;
            store.respond(&tasks::caller(&server, &context)?, &request.task_id, request.input_responses)
        })
        .await
        .map_err(|e| McpError::internal_error(e.to_string(), None))?
    }

    async fn cancel_task(
        &self,
        request: rmcp::model::CancelTaskParams,
        context: RequestContext<RoleServer>,
    ) -> Result<(), McpError> {
        let server = self.clone();
        tokio::task::spawn_blocking(move || {
            let store = server.negotiated_tasks(&context).ok_or_else(|| tasks::invalid("Tasks were not negotiated"))?;
            store.cancel(&tasks::caller(&server, &context)?, &request.task_id)
        })
        .await
        .map_err(|e| McpError::internal_error(e.to_string(), None))?
    }

    fn list_prompts(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> impl Future<Output = Result<ListPromptsResult, McpError>> + Send + '_ {
        let prompt = Prompt::new(
            "maestro_context",
            Some(
                "Load scope-filtered governance context (peers, PRs, holds, decisions, grants, capacity, papercuts, rules) when coordinating across lanes, before filing an ask, or starting multi-file repo work.",
            ),
            Some(vec![
                prompt_arg("cwd", "Working directory of the session"),
                prompt_arg("project", "Project name, when not inferable from cwd"),
                prompt_arg("initiative", "Initiative id to scope to"),
            ]),
        );
        std::future::ready(Ok(ListPromptsResult::with_all_items(vec![prompt])))
    }

    fn get_prompt(
        &self,
        request: GetPromptRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> impl Future<Output = Result<GetPromptResponse, McpError>> + Send + '_ {
        let this = self.clone();
        async move {
            if request.name != "maestro_context" {
                return Err(McpError::invalid_params(format!("unknown prompt `{}`", request.name), None));
            }
            let args = request.arguments.unwrap_or_default();
            let get = |k: &str| args.get(k).and_then(|v| v.as_str()).map(str::to_string);
            let ctx_args = ContextArgs {
                cwd: get("cwd"),
                project: get("project"),
                initiative: get("initiative"),
                ..Default::default()
            };
            let packet =
                tokio::task::spawn_blocking(move || build_context_packet(&this.store(), &this.hosts, &ctx_args))
                    .await
                    .map_err(|e| McpError::internal_error(e.to_string(), None))?;
            let mut result = GetPromptResult::new(vec![PromptMessage::new_text(Role::User, packet.render_markdown(8))]);
            result.description = Some("Maestro governance context".to_string());
            Ok(result.into())
        }
    }

    fn list_resources(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> impl Future<Output = Result<ListResourcesResult, McpError>> + Send + '_ {
        let resources = RESOURCES
            .iter()
            .map(|(uri, name, description)| {
                let mut resource = Resource::new(*uri, *name);
                resource.description = Some(description.to_string());
                resource
            })
            .collect();
        std::future::ready(Ok(ListResourcesResult::with_all_items(resources)))
    }

    fn read_resource(
        &self,
        request: ReadResourceRequestParams,
        context: RequestContext<RoleServer>,
    ) -> impl Future<Output = Result<ReadResourceResponse, McpError>> + Send + '_ {
        let this = self.clone();
        async move {
            if context.protocol_version() == Some(rmcp::model::ProtocolVersion::V_2026_07_28)
                && let Some(text) = this.skills.as_ref().and_then(|catalog| catalog.read(&request.uri))
            {
                let mime = if request.uri.ends_with(".md") { "text/markdown" } else { "text/plain" };
                let mut contents = ResourceContents::text(text, request.uri);
                if let ResourceContents::TextResourceContents { mime_type, .. } = &mut contents {
                    *mime_type = Some(mime.into());
                }
                let result = ReadResourceResult::new(vec![contents])
                    .with_cache_scope(rmcp::model::CacheScope::Public)
                    .with_ttl_ms(skills::CACHE_MS);
                return Ok(result.into());
            }
            if request.uri.starts_with("skill://")
                && context.protocol_version() == Some(rmcp::model::ProtocolVersion::V_2026_07_28)
            {
                return Err(McpError::invalid_params("unknown skill resource URI", None));
            }
            let uri = request.uri.clone();
            let (text, mime) = tokio::task::spawn_blocking(move || this.read_resource_text(&uri))
                .await
                .map_err(|e| McpError::internal_error(e.to_string(), None))??;
            let mut contents = ResourceContents::text(text, request.uri);
            if let ResourceContents::TextResourceContents { mime_type, .. } = &mut contents {
                *mime_type = Some(mime.to_string());
            }
            Ok(ReadResourceResult::new(vec![contents]).into())
        }
    }
}

/// Serve over stdio until the client disconnects.
pub async fn serve_stdio(store: Store) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    serve_io(store, rmcp::transport::io::stdio()).await
}

/// Serve over any byte stream pair until the peer disconnects; stdio is one such pair.
pub async fn serve_io<R, W>(store: Store, io: (R, W)) -> Result<(), Box<dyn std::error::Error + Send + Sync>>
where
    R: tokio::io::AsyncRead + Send + Unpin + 'static,
    W: tokio::io::AsyncWrite + Send + Unpin + 'static,
{
    serve_io_with(MaestroServer::new(store), io).await
}

/// [`serve_io`] for a server the caller built, such as one with its own surface registry.
pub async fn serve_io_with<R, W>(
    server: MaestroServer,
    io: (R, W),
) -> Result<(), Box<dyn std::error::Error + Send + Sync>>
where
    R: tokio::io::AsyncRead + Send + Unpin + 'static,
    W: tokio::io::AsyncWrite + Send + Unpin + 'static,
{
    use rmcp::ServiceExt;
    let service = server.serve(io).await?;
    service.waiting().await?;
    Ok(())
}
