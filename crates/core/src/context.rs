//! Context packets: what Maestro injects into an agent session so it works
//! inside the governance layer without being told.
//!
//! A packet is built from one snapshot and scoped to the session (its cwd,
//! project, branch or initiative). The same packet renders for every injection
//! strategy; only the envelope changes per harness.

use crate::authority::INVARIANTS;
use crate::need::Need;
use serde::{Deserialize, Serialize};
use std::fmt::Write as _;

/// How a packet reaches a session. Adapters pick the strongest one their harness or surface supports.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum InjectionStrategy {
    /// Harness hook at session start (Claude Code `SessionStart`, Codex/T3 equivalents).
    SessionStart,
    /// Harness hook on each user prompt; keep packets small here.
    UserPrompt,
    /// MCP prompt the agent or user pulls (`maestro_context`).
    McpPrompt,
    /// MCP resource a client may attach (`maestro://context`).
    McpResource,
    /// A message delivered into a running thread by an orchestrator (T3 `thread_send`).
    ThreadMessage,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextScope {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub initiative: Option<String>,
}

impl ContextScope {
    pub fn is_scoped(&self) -> bool {
        self.project.is_some() || self.initiative.is_some()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InitiativeBrief {
    pub id: String,
    pub title: String,
    pub status: String,
    pub next_action: String,
    pub driver: String,
}

/// An open ask in scope that does not block a lane: decided by the owner in their own time.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AskBrief {
    pub key: String,
    pub title: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LoopBrief {
    pub id: String,
    pub note: String,
}

/// A live peer session working in the same repo, branch, worktree or PR.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeerSession {
    pub session: String,
    pub surface: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harness: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pr_numbers: Vec<u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub collisions: Vec<String>,
}

/// A recently answered owner ask in scope, surfaced so loops do not re-litigate settled choices.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DecisionBrief {
    pub key: String,
    pub title: String,
    pub answer: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answered_at: Option<String>,
}

/// A standing grant from the workspace preauth ledger applicable to this scope.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GrantBrief {
    pub granted: bool,
    pub summary: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

/// An open pull request in scope with locally recorded merge-gate and owner state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PullRequestBrief {
    pub repository: String,
    pub number: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    pub state: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checks: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mergeable: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_session: Option<String>,
}

/// Compact provider capacity, cadence and routing headroom signal.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CapacityBrief {
    pub mode: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runway_hours: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_5h_pct: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_7d_pct: Option<f64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub lanes: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub host_holds: Vec<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub stale: bool,
}

fn is_false(b: &bool) -> bool {
    !*b
}

/// An unresolved papercut (known tool or harness friction) relevant to this scope.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PapercutBrief {
    pub tool_ref: String,
    pub signature: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workaround: Option<String>,
    pub sessions: usize,
}

/// An active workspace rule matching the resolved repo/scope.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuleBrief {
    pub id: String,
    pub level: String,
    pub rule: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ContextPacket {
    pub generated_at: String,
    pub scope: ContextScope,
    /// Total holds on the owner across all scopes; `None` when the ask ledgers could not be read.
    pub needs_you: Option<usize>,
    /// False when some ledgers or work items failed to read: the count is a lower bound.
    pub needs_complete: bool,
    /// Holds relevant to this scope, most relevant first.
    pub needs: Vec<Need>,
    /// Open, non-blocking asks in this scope.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub open_asks: Vec<AskBrief>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub initiative: Option<InitiativeBrief>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub loops: Vec<LoopBrief>,
    /// Active peer sessions in the same repo, branch, worktree or PR.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub peers: Vec<PeerSession>,
    /// Recently answered owner asks in this scope.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub recent_decisions: Vec<DecisionBrief>,
    /// Applicable standing grants from preauth.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub standing_grants: Vec<GrantBrief>,
    /// Open pull requests in this scope from local state.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pull_requests: Vec<PullRequestBrief>,
    /// Compact capacity, cadence and routing headroom signal.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capacity: Option<CapacityBrief>,
    /// Unresolved papercuts relevant to this scope.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub papercuts: Vec<PapercutBrief>,
    /// Active rules matching this scope.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rules: Vec<RuleBrief>,
    /// Sources that could not be read; the agent must not treat them as empty.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub degraded: Vec<String>,
}

impl ContextPacket {
    /// Render compact, delta-only markdown for a model. `max_needs` bounds lists so injection stays small.
    pub fn render_markdown(&self, max_needs: usize) -> String {
        self.render_markdown_options(max_needs, false)
    }

    /// Render markdown, optionally including static standing-rule boilerplate and verbose scope details.
    pub fn render_markdown_options(&self, max_needs: usize, verbose: bool) -> String {
        let mut out = String::new();
        let _ = writeln!(out, "## Maestro context");
        let _ = writeln!(out);

        let scoped = self.scope.is_scoped();
        let scope_parts = [
            self.scope.project.as_deref().map(|p| format!("project `{p}`")),
            self.scope.branch.as_deref().map(|b| format!("branch `{b}`")),
            self.scope.initiative.as_deref().map(|i| format!("initiative `{i}`")),
            if !scoped || verbose { self.scope.cwd.as_deref().map(|c| format!("cwd `{c}`")) } else { None },
        ]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>();

        let has_signal = self.initiative.is_some()
            || !self.peers.is_empty()
            || !self.pull_requests.is_empty()
            || !self.needs.is_empty()
            || !self.open_asks.is_empty()
            || !self.recent_decisions.is_empty()
            || !self.standing_grants.is_empty()
            || self.capacity.is_some()
            || !self.papercuts.is_empty()
            || !self.rules.is_empty()
            || !self.loops.is_empty()
            || !self.degraded.is_empty()
            || self.needs_you.is_none()
            || !self.needs_complete
            || (!scoped && self.needs_you.unwrap_or(0) > 0);

        if !has_signal && !verbose {
            if scope_parts.is_empty() {
                let _ = writeln!(out, "Scope: workspace · clean (no active holds, peers or notices).");
            } else {
                let _ = writeln!(out, "Scope: {} · clean (no active holds, peers or notices).", scope_parts.join(", "));
            }
            return out;
        }

        if !scope_parts.is_empty() {
            let _ = writeln!(out, "Scope: {}.", scope_parts.join(", "));
        }

        match self.needs_you {
            None => {
                let _ = writeln!(
                    out,
                    "Needs you: unknown. The ask ledgers could not be read; do not assume nothing is held."
                );
            }
            Some(n) if !self.needs_complete => {
                let _ =
                    writeln!(out, "Needs you: at least {n} open hold{} on the owner.", if n == 1 { "" } else { "s" });
            }
            Some(n) => {
                let show_needs_line = verbose || !self.needs.is_empty() || (!scoped && n > 0);
                if show_needs_line {
                    if scoped && self.needs.len() != n {
                        let _ = writeln!(
                            out,
                            "Needs you: {n} open hold{} ({} in this scope).",
                            if n == 1 { "" } else { "s" },
                            self.needs.len()
                        );
                    } else {
                        let _ =
                            writeln!(out, "Needs you: {n} open hold{} on the owner.", if n == 1 { "" } else { "s" });
                    }
                }
            }
        }

        if let Some(init) = &self.initiative {
            let _ = writeln!(out);
            let _ = writeln!(out, "### Initiative `{}`", init.id);
            let _ =
                writeln!(out, "{} ({}, driver {}). Next: {}", init.title, init.status, init.driver, init.next_action);
        }

        if !self.peers.is_empty() {
            let _ = writeln!(out);
            let _ = writeln!(out, "### Peers & collisions");
            for p in &self.peers {
                let mut meta = Vec::new();
                if let Some(h) = &p.harness {
                    meta.push(h.clone());
                } else {
                    meta.push(p.surface.clone());
                }
                if let Some(st) = &p.status {
                    meta.push(st.clone());
                }
                if let Some(br) = &p.branch {
                    meta.push(format!("branch `{br}`"));
                }
                if !p.pr_numbers.is_empty() {
                    let prs = p.pr_numbers.iter().map(|n| format!("#{n}")).collect::<Vec<_>>().join(", ");
                    meta.push(format!("PR {prs}"));
                }
                let collision = if p.collisions.is_empty() {
                    String::new()
                } else {
                    format!(" [COLLISION: {}]", p.collisions.join(", "))
                };
                let label = p.title.as_deref().unwrap_or(&p.session);
                let _ = writeln!(out, "- `{}` ({}): {}{}", p.session, meta.join(", "), label, collision);
            }
        }

        if !self.pull_requests.is_empty() {
            let _ = writeln!(out);
            let _ = writeln!(out, "### Active PRs");
            for pr in &self.pull_requests {
                let mut details = vec![pr.state.clone()];
                if let Some(br) = &pr.branch {
                    details.push(format!("`{br}`"));
                }
                if let Some(c) = &pr.checks {
                    details.push(format!("checks:{c}"));
                }
                if let Some(r) = &pr.review {
                    details.push(format!("review:{r}"));
                }
                if let Some(m) = &pr.mergeable {
                    details.push(format!("merge:{m}"));
                }
                if let Some(o) = &pr.owner_session {
                    details.push(format!("owner:`{o}`"));
                }
                let title = pr.title.as_deref().map(|t| format!(" — {t}")).unwrap_or_default();
                let _ = writeln!(out, "- `{}#{}` ({}){}", pr.repository, pr.number, details.join(", "), title);
            }
        }

        if !self.needs.is_empty() {
            let _ = writeln!(out);
            let _ = writeln!(out, "### Holds in this scope");
            for need in self.needs.iter().take(max_needs) {
                let _ = writeln!(out, "- `{}`: {}", need.key, need.title);
            }
            if self.needs.len() > max_needs {
                let _ = writeln!(out, "- and {} more; run `maestro needs`.", self.needs.len() - max_needs);
            }
        }

        if !self.open_asks.is_empty() {
            let _ = writeln!(out);
            let _ = writeln!(out, "### Open asks in this scope");
            for a in self.open_asks.iter().take(max_needs) {
                let _ = writeln!(out, "- `{}`: {}", a.key, a.title);
            }
            if self.open_asks.len() > max_needs {
                let _ = writeln!(out, "- and {} more; run `maestro asks`.", self.open_asks.len() - max_needs);
            }
        }

        if !self.recent_decisions.is_empty() {
            let _ = writeln!(out);
            let _ = writeln!(out, "### Recent owner decisions");
            for d in &self.recent_decisions {
                let date =
                    d.answered_at.as_deref().map(|s| format!(" ({})", &s[..s.len().min(10)])).unwrap_or_default();
                let _ = writeln!(out, "- `{}`{}: {} -> {}", d.key, date, d.title, d.answer);
            }
        }

        if !self.standing_grants.is_empty() {
            let _ = writeln!(out);
            let _ = writeln!(out, "### Standing grants");
            for g in &self.standing_grants {
                let verdict = if g.granted { "ALLOW" } else { "ASK" };
                let note = g.note.as_deref().map(|n| format!(" ({n})")).unwrap_or_default();
                let _ = writeln!(out, "- [{verdict}] {}{}", g.summary, note);
            }
        }

        if let Some(cap) = &self.capacity {
            let _ = writeln!(out);
            let _ = writeln!(out, "### Capacity");
            let mut parts = vec![format!("mode `{}`", cap.mode)];
            if let Some(r) = cap.runway_hours {
                parts.push(format!("runway {r:.1}h"));
            }
            if let Some(p5) = cap.active_5h_pct {
                parts.push(format!("5h {p5:.0}%"));
            }
            if let Some(p7) = cap.active_7d_pct {
                parts.push(format!("7d {p7:.0}%"));
            }
            if cap.stale {
                parts.push("stale".into());
            }
            let reason = cap.reason.as_deref().map(|r| format!(" — {r}")).unwrap_or_default();
            let _ = writeln!(out, "- {}{}", parts.join(", "), reason);
            if !cap.lanes.is_empty() {
                let _ = writeln!(out, "- Lanes: {}", cap.lanes.join(", "));
            }
            if !cap.host_holds.is_empty() {
                let _ = writeln!(out, "- Holds: {}", cap.host_holds.join(", "));
            }
        }

        if !self.papercuts.is_empty() {
            let _ = writeln!(out);
            let _ = writeln!(out, "### Known friction (papercuts)");
            for pc in &self.papercuts {
                let instead = pc.workaround.as_deref().map(|w| format!(" | instead: {w}")).unwrap_or_default();
                let count = if pc.sessions > 1 { format!(" ({} sessions)", pc.sessions) } else { String::new() };
                let _ = writeln!(out, "- `{}`{}: {}{}", pc.tool_ref, count, pc.signature, instead);
            }
        }

        if !self.rules.is_empty() {
            let _ = writeln!(out);
            let _ = writeln!(out, "### Active rules");
            for r in &self.rules {
                let _ = writeln!(out, "- `{}` [{}]: {}", r.id, r.level, r.rule);
            }
        }

        if !self.loops.is_empty() {
            let _ = writeln!(out);
            let _ = writeln!(out, "### Loops needing attention");
            for l in &self.loops {
                let _ = writeln!(out, "- `{}`: {}", l.id, l.note);
            }
        }

        if !self.degraded.is_empty() {
            let _ = writeln!(out);
            let _ = writeln!(out, "Unread sources (treat as unknown, not empty): {}.", self.degraded.join(", "));
        }

        if verbose {
            let _ = writeln!(out);
            let _ = writeln!(out, "### Standing rules");
            for (id, rule) in INVARIANTS {
                let _ = writeln!(out, "- {id}: {rule}");
            }
            let _ = writeln!(out, "\nQuery more with the `maestro` CLI or the `maestro_*` MCP tools (read-only).");
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::need::{NeedKind, NeedSource};

    fn need(i: usize) -> Need {
        Need {
            kind: NeedKind::Ask,
            source: NeedSource::Asks,
            key: format!("ask:l#{i}"),
            title: format!("Question {i}?"),
            since: None,
            ask: None,
            project: None,
            unblocks: vec![],
        }
    }

    #[test]
    fn rendering_bounds_needs_omits_boilerplate_by_default_and_supports_verbose() {
        let packet = ContextPacket {
            generated_at: "now".into(),
            scope: ContextScope { project: Some("maestro".into()), ..Default::default() },
            needs_you: Some(5),
            needs_complete: true,
            needs: (0..5).map(need).collect(),
            degraded: vec!["fleet".into()],
            ..Default::default()
        };
        let md = packet.render_markdown(2);
        assert!(md.contains("Needs you: 5 open holds"));
        assert!(md.contains("`ask:l#1`"));
        assert!(!md.contains("`ask:l#2`"));
        assert!(md.contains("and 3 more"));
        assert!(md.contains("Unread sources (treat as unknown, not empty): fleet."));
        assert!(!md.contains("### Standing rules"));
        assert!(!md.contains("A8:"));

        let verbose = packet.render_markdown_options(2, true);
        assert!(verbose.contains("### Standing rules"));
        assert!(verbose.contains("A8:"));
    }

    #[test]
    fn clean_scoped_packet_renders_compactly() {
        let packet = ContextPacket {
            generated_at: "now".into(),
            scope: ContextScope {
                cwd: Some("/work/core/maestro".into()),
                project: Some("maestro".into()),
                branch: Some("feat/ctx".into()),
                initiative: None,
            },
            needs_you: Some(12),
            needs_complete: true,
            ..Default::default()
        };
        let md = packet.render_markdown(8);
        assert!(md.starts_with("## Maestro context"));
        assert!(md.contains("project `maestro`"));
        assert!(md.contains("branch `feat/ctx`"));
        assert!(md.contains("clean"));
        assert!(!md.contains("12 open holds"));
        assert!(!md.contains("Standing rules"));
        assert!(md.lines().count() <= 4, "expected compact output, got:\n{md}");
    }

    #[test]
    fn unread_needs_render_as_unknown_and_partial_as_a_bound() {
        let mut packet = ContextPacket {
            generated_at: "now".into(),
            scope: ContextScope::default(),
            needs_you: None,
            needs_complete: false,
            degraded: vec!["asks".into()],
            ..Default::default()
        };
        let md = packet.render_markdown(8);
        assert!(md.contains("Needs you: unknown"));
        assert!(!md.contains("Needs you: 0"));
        packet.needs_you = Some(2);
        assert!(packet.render_markdown(8).contains("Needs you: at least 2 open holds"));
    }

    #[test]
    fn renders_all_enriched_sections_when_present() {
        let packet = ContextPacket {
            generated_at: "now".into(),
            scope: ContextScope {
                project: Some("maestro".into()),
                branch: Some("feat/x".into()),
                ..Default::default()
            },
            needs_you: Some(0),
            needs_complete: true,
            peers: vec![PeerSession {
                session: "t3:local/t-peer".into(),
                surface: "t3".into(),
                harness: Some("codex".into()),
                status: Some("running".into()),
                title: Some("Refactor context".into()),
                branch: Some("feat/x".into()),
                cwd: Some("/wt/maestro/1".into()),
                pr_numbers: vec![99],
                collisions: vec!["same-branch".into()],
            }],
            pull_requests: vec![PullRequestBrief {
                repository: "broomva/maestro".into(),
                number: 99,
                url: Some("https://github.com/broomva/maestro/pull/99".into()),
                title: Some("Upgrade context".into()),
                branch: Some("feat/x".into()),
                state: "open".into(),
                checks: Some("passing".into()),
                review: Some("approved".into()),
                mergeable: Some("clean".into()),
                owner_session: Some("t3:local/t-peer".into()),
            }],
            recent_decisions: vec![DecisionBrief {
                key: "ask:arc.yaml#d1".into(),
                title: "Drop static boilerplate?".into(),
                answer: "Yes, opt-in via verbose.".into(),
                answered_at: Some("2026-12-20T12:00:00Z".into()),
            }],
            standing_grants: vec![GrantBrief {
                granted: false,
                summary: "authority: publish artifacts".into(),
                note: Some("always ask".into()),
            }],
            capacity: Some(CapacityBrief {
                mode: "conserve".into(),
                reason: Some("5h near limit".into()),
                runway_hours: Some(14.5),
                active_5h_pct: Some(82.0),
                active_7d_pct: Some(45.0),
                lanes: vec!["codex:green(1/4)".into()],
                host_holds: vec![],
                stale: false,
            }),
            papercuts: vec![PapercutBrief {
                tool_ref: "cargo".into(),
                signature: "locked build failed".into(),
                workaround: Some("pass --locked".into()),
                sessions: 3,
            }],
            rules: vec![RuleBrief {
                id: "maestro-stop-gate".into(),
                level: "gap".into(),
                rule: "Keep stop gate tested.".into(),
            }],
            ..Default::default()
        };
        let md = packet.render_markdown(8);
        assert!(md.contains("### Peers & collisions"));
        assert!(md.contains("[COLLISION: same-branch]"));
        assert!(md.contains("### Active PRs"));
        assert!(md.contains("`broomva/maestro#99`"));
        assert!(md.contains("### Recent owner decisions"));
        assert!(md.contains("Drop static boilerplate? -> Yes, opt-in via verbose."));
        assert!(md.contains("### Standing grants"));
        assert!(md.contains("[ASK] authority: publish artifacts"));
        assert!(md.contains("### Capacity"));
        assert!(md.contains("mode `conserve`"));
        assert!(md.contains("### Known friction (papercuts)"));
        assert!(md.contains("instead: pass --locked"));
        assert!(md.contains("### Active rules"));
        assert!(md.contains("`maestro-stop-gate` [gap]"));
    }
}
