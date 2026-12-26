use crate::{PlanDiagnostic, RouteCondition, TaskTemplate};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use xshell_flow::{EdgeKind, Flow};

/// Report each pair of tasks that may run in either order and whose write
/// capabilities overlap.
///
/// Only tasks that write are compared, the paths are compared before the
/// graph is searched, and the graph is searched at most once for each task,
/// keeping one task's result at a time. Searching it for every pair of tasks
/// is the costly way round (M-24).
pub(crate) fn check_write_conflicts(
    flow: &Flow,
    tasks: &[TaskTemplate],
    diagnostics: &mut Vec<PlanDiagnostic>,
) {
    let reachability = Reachability::new(flow);
    let writers: Vec<_> = tasks
        .iter()
        .filter(|task| !task.capabilities.write.is_empty())
        .collect();
    for (left_index, left) in writers.iter().enumerate() {
        let mut ordered_with_left = None;
        for right in writers.iter().skip(left_index + 1) {
            let overlaps: Vec<_> = left
                .capabilities
                .write
                .iter()
                .flat_map(|left_path| {
                    right
                        .capabilities
                        .write
                        .iter()
                        .map(move |right_path| (left_path, right_path))
                })
                .filter(|(left_path, right_path)| path_specs_overlap(left_path, right_path))
                .collect();
            if overlaps.is_empty()
                || mutually_exclusive(
                    &left.readiness.activate_on_any,
                    &right.readiness.activate_on_any,
                )
                || ordered_with_left
                    .get_or_insert_with(|| reachability.ordered_with(&left.id))
                    .contains(right.id.as_str())
            {
                continue;
            }
            for (left_path, right_path) in overlaps {
                diagnostics.push(PlanDiagnostic {
                    code: "P0401".into(),
                    path: format!("tasks.{}.capabilities.write", left.id),
                    message: format!(
                        "unordered tasks {:?} and {:?} have overlapping write capabilities {:?} and {:?}",
                        left.id, right.id, left_path, right_path
                    ),
                });
            }
        }
    }
}

fn mutually_exclusive(left: &[RouteCondition], right: &[RouteCondition]) -> bool {
    !left.is_empty()
        && !right.is_empty()
        && left.iter().all(|left| {
            right
                .iter()
                .all(|right| left.gate == right.gate && left.outcome != right.outcome)
        })
}

fn path_specs_overlap(left: &str, right: &str) -> bool {
    let left_prefix = literal_prefix(left);
    let right_prefix = literal_prefix(right);
    if left_prefix.is_empty() || right_prefix.is_empty() {
        return true;
    }
    component_prefix(&left_prefix, &right_prefix) || component_prefix(&right_prefix, &left_prefix)
}

fn literal_prefix(specification: &str) -> Vec<&str> {
    specification
        .split('/')
        .take_while(|component| !component.contains(['*', '?', '[', ']']))
        .collect()
}

fn component_prefix(prefix: &[&str], path: &[&str]) -> bool {
    prefix.len() <= path.len() && prefix.iter().zip(path).all(|(left, right)| left == right)
}

/// The flow's ordering edges, in both directions.
struct Reachability<'a> {
    outgoing: BTreeMap<&'a str, Vec<&'a str>>,
    incoming: BTreeMap<&'a str, Vec<&'a str>>,
}

impl<'a> Reachability<'a> {
    fn new(flow: &'a Flow) -> Self {
        let mut outgoing: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
        let mut incoming: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
        for edge in &flow.edges {
            if !matches!(edge.kind, EdgeKind::Feedback { .. }) {
                outgoing
                    .entry(&edge.from.node)
                    .or_default()
                    .push(&edge.to.node);
                incoming
                    .entry(&edge.to.node)
                    .or_default()
                    .push(&edge.from.node);
            }
        }
        Self { outgoing, incoming }
    }

    /// Every node ordered before or after `node`: those it reaches and those
    /// that reach it, by a path of one or more edges.
    fn ordered_with(&self, node: &str) -> BTreeSet<&'a str> {
        let mut ordered = Self::reachable(&self.outgoing, node);
        ordered.extend(Self::reachable(&self.incoming, node));
        ordered
    }

    fn reachable(edges: &BTreeMap<&'a str, Vec<&'a str>>, start: &str) -> BTreeSet<&'a str> {
        let mut queue: VecDeque<&str> = VecDeque::from([start]);
        let mut seen = BTreeSet::new();
        while let Some(node) = queue.pop_front() {
            for next in edges.get(node).into_iter().flatten() {
                if seen.insert(*next) {
                    queue.push_back(next);
                }
            }
        }
        seen
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::PlanGateOutcome;

    #[test]
    fn recognizes_obvious_path_overlap() {
        assert!(path_specs_overlap("generated/**", "generated/model.step"));
        assert!(path_specs_overlap("output", "output/report.json"));
        assert!(path_specs_overlap("**", "anything"));
        assert!(!path_specs_overlap("mesh.msh", "analysis.json"));
        assert!(!path_specs_overlap("left/**", "right/**"));
    }

    #[test]
    fn route_disjunctions_are_exclusive_only_when_every_pair_conflicts() {
        let condition = |gate: &str, outcome| RouteCondition {
            gate: gate.into(),
            outcome,
        };
        assert!(mutually_exclusive(
            &[condition("gate", PlanGateOutcome::Valid)],
            &[condition("gate", PlanGateOutcome::Invalid)]
        ));
        assert!(!mutually_exclusive(
            &[
                condition("gate", PlanGateOutcome::Valid),
                condition("other", PlanGateOutcome::Valid),
            ],
            &[condition("gate", PlanGateOutcome::Invalid)]
        ));
    }
}
