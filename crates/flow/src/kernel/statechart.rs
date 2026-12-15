//! Deterministic Mermaid projection of an instance's accepted work and current node states.
//!
//! This is evidence formatting only. It reads the already replayed [`Spine`] and [`Status`]; it
//! does not infer transitions from the definition or change the kernel's acceptance rules.

use super::replay::{State, Status};
use super::{Iteration, KernelError, Spine, spine, status};
use crate::{InstanceId, ReadGuard};
use std::collections::BTreeSet;

/// Projects an accepting spine and its current node states to a stable Mermaid statechart.
///
/// Accepted records stay in spine order. Current states not represented by an accepted
/// `(node, iteration)` are appended in `Status.nodes`' key order. Mermaid aliases are positional,
/// so user supplied node names never become identifiers in the output.
/// Arrows show acceptance order only. Choices stay on the choosing node even when it is last.
/// Both reads share one lock and propagate ledger errors.
pub fn project_statechart(
    guard: &ReadGuard,
    instance: &InstanceId,
    now: jiff::Timestamp,
) -> Result<String, KernelError> {
    Ok(render(&spine(guard, instance)?, &status(guard, instance, now)?))
}

fn render(spine: &Spine, status: &Status) -> String {
    let mut out = String::from("stateDiagram-v2\n");
    let mut accepted = BTreeSet::new();

    for (index, record) in spine.records.iter().enumerate() {
        let alias = format!("accepted_{index}");
        let current = status
            .nodes
            .get(&record.node)
            .filter(|node| node.iteration == record.iteration)
            .map_or("accepted", |node| state_name(node.state));
        let choice = record.edge.as_ref().map(|edge| format!(" choice={edge}")).unwrap_or_default();
        let label = format!("{}{} [{current}]{choice}", record.node, iteration_label(&record.iteration));
        out.push_str(&format!("    state {} as {alias}\n", mermaid_string(&label)));
        accepted.insert((record.node.as_str(), &record.iteration));
    }

    if !spine.records.is_empty() {
        out.push_str("    [*] --> accepted_0\n");
    }
    for index in 1..spine.records.len() {
        out.push_str(&format!("    accepted_{} --> accepted_{index}\n", index - 1));
    }

    let mut current_index = 0;
    for (name, node) in &status.nodes {
        if accepted.contains(&(name.as_str(), &node.iteration)) {
            continue;
        }
        let alias = format!("current_{current_index}");
        current_index += 1;
        let iteration = iteration_label(&node.iteration);
        let label = format!("{name}{iteration} [{}]", state_name(node.state));
        out.push_str(&format!("    state {} as {alias}\n", mermaid_string(&label)));
    }

    out
}

fn state_name(state: State) -> &'static str {
    match state {
        State::Done => "done",
        State::Ready => "ready",
        State::Blocked => "blocked",
        State::Stale => "stale",
        State::Waiting => "waiting",
        State::Exhausted => "exhausted",
        State::Failed => "failed",
    }
}

fn iteration_label(iteration: &Iteration) -> String {
    if iteration.is_empty() {
        return String::new();
    }
    let parts = iteration.iter().map(|(repeat, count)| format!("{repeat}={count}")).collect::<Vec<_>>().join(", ");
    format!(" ({parts})")
}

fn mermaid_string(value: &str) -> String {
    let text = value.replace('"', "#quot;").replace(['\r', '\n'], " ");
    format!(r#""{text}""#)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::kernel::ir::Iteration;
    use crate::kernel::replay::{NodeStatus, RepeatStatus};
    use crate::kernel::spine::SpineRecord;
    use std::collections::BTreeMap;

    type NodeFixture<'a> = (&'a str, State, &'a [(&'a str, u32)]);
    fn status(nodes: &[NodeFixture<'_>]) -> Status {
        let nodes = nodes
            .iter()
            .map(|(name, state, iteration)| {
                let iteration = iteration.iter().map(|(key, value)| ((*key).to_string(), *value)).collect();
                (
                    (*name).to_string(),
                    NodeStatus {
                        state: *state,
                        class: "work".into(),
                        iteration,
                        unmet: Vec::new(),
                        inputs: BTreeMap::new(),
                    },
                )
            })
            .collect();
        Status {
            instance: "fi_demo".into(),
            flow: "demo@1".into(),
            ir_hash: "sha256:ir".into(),
            owner: None,
            proposals: Vec::new(),
            retired: None,
            seq: 1,
            terminal: false,
            nodes,
            repeats: BTreeMap::<String, RepeatStatus>::new(),
            rejected: Vec::new(),
            stop_unblockable: Vec::new(),
        }
    }

    fn record(node: &str, iteration: &[(&str, u32)], edge: Option<&str>) -> SpineRecord {
        SpineRecord {
            node: node.into(),
            iteration: iteration.iter().map(|(key, value)| ((*key).to_string(), *value)).collect::<Iteration>(),
            edge: edge.map(str::to_string),
            exit: None,
            map_items: Vec::new(),
        }
    }

    fn spine(records: Vec<SpineRecord>) -> Spine {
        Spine { instance: "fi_demo".into(), flow: "demo@1".into(), ir_hash: "sha256:ir".into(), records }
    }

    #[test]
    fn renders_empty_instance() {
        assert_eq!(render(&spine(Vec::new()), &status(&[])), "stateDiagram-v2\n");
    }

    #[test]
    fn renders_current_nodes_before_any_acceptance() {
        let status = status(&[("wait", State::Waiting, &[]), ("a\"b\r\nc", State::Ready, &[])]);
        assert_eq!(
            render(&spine(Vec::new()), &status),
            concat!(
                "stateDiagram-v2\n",
                "    state \"a#quot;b  c [ready]\" as current_0\n",
                "    state \"wait [waiting]\" as current_1\n",
            )
        );
    }

    #[test]
    fn renders_linear_accepting_spine() {
        let spine = spine(vec![record("build", &[], None), record("test", &[], None)]);
        let status = status(&[("build", State::Done, &[]), ("test", State::Done, &[])]);
        assert_eq!(
            render(&spine, &status),
            concat!(
                "stateDiagram-v2\n",
                "    state \"build [done]\" as accepted_0\n",
                "    state \"test [done]\" as accepted_1\n",
                "    [*] --> accepted_0\n",
                "    accepted_0 --> accepted_1\n",
            )
        );
    }

    #[test]
    fn renders_choice_edge_and_current_branch_state() {
        let spine = spine(vec![record("route", &[], Some("fast")), record("ship", &[], None)]);
        let status =
            status(&[("route", State::Done, &[]), ("ship", State::Done, &[]), ("archive", State::Blocked, &[])]);
        assert_eq!(
            render(&spine, &status),
            concat!(
                "stateDiagram-v2\n",
                "    state \"route [done] choice=fast\" as accepted_0\n",
                "    state \"ship [done]\" as accepted_1\n",
                "    [*] --> accepted_0\n",
                "    accepted_0 --> accepted_1\n",
                "    state \"archive [blocked]\" as current_0\n",
            )
        );
    }

    #[test]
    fn renders_repeat_iteration_and_stale_current_state() {
        let spine = spine(vec![record("check", &[("review", 0)], None)]);
        let status = status(&[("check", State::Stale, &[("review", 1)])]);
        assert_eq!(
            render(&spine, &status),
            concat!(
                "stateDiagram-v2\n",
                "    state \"check (review=0) [accepted]\" as accepted_0\n",
                "    [*] --> accepted_0\n",
                "    state \"check (review=1) [stale]\" as current_0\n",
            )
        );
    }
}
