//! `TicketDAGDraft` invariants: acyclicity, dependency completeness, and parallel-path safety.
//!
//! Stage 2 hands a [`TicketDAGDraft`] to Stage 3, where unlocked tickets run concurrently in
//! separate Git worktrees. A draft that slips through with a cycle deadlocks dispatch; a draft
//! whose concurrently runnable tickets overlap on `owned_paths` makes parallel worktrees clobber
//! the same files. [`TicketDAGDraft::validate`] rejects both before the graph is frozen, and it
//! is the same pure function `panel-worker` and `panel-hub` call — see `GLOSSARY.md` §3.
//!
//! Vocabulary follows `GLOSSARY.md`: a *ticket* owns glob *patterns* and waits on other tickets
//! via `depends_on`. Two tickets without a direct or transitive dependency path between them are
//! *concurrent*, and concurrent tickets must own disjoint paths.

use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap};

use thiserror::Error;

use crate::domain::{TicketDAGDraft, TicketDraftItem};

/// Why a [`TicketDAGDraft`] cannot be accepted for Stage 3 execution.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum DagValidationError {
    /// The draft declares no tickets at all.
    #[error("ticket DAG has no tickets")]
    EmptyTickets,
    /// A ticket declares an empty or whitespace-only `ticket_id`.
    ///
    /// The id is the ticket's identity everywhere downstream — the dispatch directive, the
    /// landed-ticket ledger, `depends_on` edges and the Hub's `tickets` row — so a blank one
    /// cannot be addressed and would collide with every other blank one.
    #[error("ticket at position {index} has a blank ticket_id")]
    EmptyTicketId {
        /// Position of the offending ticket in `tickets`.
        index: usize,
    },
    /// Two tickets share a `ticket_id`.
    #[error("duplicate ticket id: {ticket_id}")]
    DuplicateTicketId {
        /// The identifier declared more than once.
        ticket_id: String,
    },
    /// A ticket waits on an identifier the draft does not declare.
    #[error("ticket {ticket_id} depends on unknown ticket {unknown_dep}")]
    UnknownDependency {
        /// The ticket carrying the dangling dependency.
        ticket_id: String,
        /// The identifier no ticket in the draft declares.
        unknown_dep: String,
    },
    /// The dependency graph contains a cycle, so no execution order exists.
    ///
    /// `cycle_path` lists the cycle's tickets in dependency order and repeats the first node
    /// last, e.g. `["T1", "T2", "T3", "T1"]`. A self-loop is `["T1", "T1"]`.
    #[error("dependency cycle detected: {}", .cycle_path.join(" -> "))]
    CycleDetected {
        /// The tickets forming the cycle, closed back onto the first one.
        cycle_path: Vec<String>,
    },
    /// A ticket declares no verification command, or one of them is blank.
    #[error("ticket {ticket_id} has no usable verify_cmds")]
    EmptyVerifyCommands {
        /// The ticket missing its verification gate.
        ticket_id: String,
    },
    /// A ticket declares no owned path pattern, or one of them is blank.
    #[error("ticket {ticket_id} has no owned_paths")]
    EmptyOwnedPaths {
        /// The ticket missing its modification boundary.
        ticket_id: String,
    },
    /// Two concurrently runnable tickets could write the same file.
    #[error("tickets {ticket_a} and {ticket_b} can run concurrently but both own {pattern}")]
    ParallelOwnedPathOverlap {
        /// The ticket whose pattern is reported in `pattern`.
        ticket_a: String,
        /// The concurrent ticket whose `owned_paths` overlap with `ticket_a`.
        ticket_b: String,
        /// The `ticket_a` pattern that overlaps with `owned_paths` of `ticket_b`.
        pattern: String,
    },
}

/// The dependency graph of a draft, indexed by declaration position.
struct Graph {
    /// `deps[i]`: tickets ticket `i` waits on, deduplicated, in declaration order.
    deps: Vec<Vec<usize>>,
    /// `dependents[i]`: tickets waiting on ticket `i`.
    dependents: Vec<Vec<usize>>,
}

impl Graph {
    fn new(tickets: &[TicketDraftItem], index: &HashMap<&str, usize>) -> Self {
        let mut deps: Vec<Vec<usize>> = Vec::with_capacity(tickets.len());
        let mut dependents: Vec<Vec<usize>> = vec![Vec::new(); tickets.len()];

        for (i, ticket) in tickets.iter().enumerate() {
            let mut deduped: Vec<usize> = Vec::with_capacity(ticket.depends_on.len());
            for dep in &ticket.depends_on {
                let dep_index = index[dep.as_str()];
                if !deduped.contains(&dep_index) {
                    deduped.push(dep_index);
                    dependents[dep_index].push(i);
                }
            }
            deps.push(deduped);
        }

        Self { deps, dependents }
    }
}

impl TicketDAGDraft {
    /// Proves the draft can be executed, returning its deterministic topological order.
    ///
    /// The order lists every `ticket_id` exactly once with dependencies before dependents; ties
    /// are broken by declaration order, so the same draft always yields the same vector.
    ///
    /// # Errors
    ///
    /// Returns the first defect found, in check order: [`DagValidationError::EmptyTickets`],
    /// [`DagValidationError::EmptyTicketId`], [`DagValidationError::DuplicateTicketId`],
    /// [`DagValidationError::UnknownDependency`],
    /// [`DagValidationError::CycleDetected`], [`DagValidationError::EmptyVerifyCommands`],
    /// [`DagValidationError::EmptyOwnedPaths`], then
    /// [`DagValidationError::ParallelOwnedPathOverlap`].
    pub fn validate(&self) -> Result<Vec<String>, DagValidationError> {
        let index = self.index_by_id()?;
        let graph = Graph::new(&self.tickets, &index);
        let order = topological_order(&graph, &self.tickets)?;
        self.check_ticket_content()?;
        self.check_parallel_ownership(&graph)?;

        Ok(order)
    }

    /// Concurrently runnable tickets must not own the same files.
    ///
    /// Two tickets are concurrent when neither reaches the other through `depends_on`, directly
    /// or transitively. Sequentially related tickets may share globs, because the later one
    /// starts from the earlier one's finished work.
    fn check_parallel_ownership(&self, graph: &Graph) -> Result<(), DagValidationError> {
        let reachable = transitive_dependencies(graph);

        for (i, ticket_a) in self.tickets.iter().enumerate() {
            for (j, ticket_b) in self.tickets.iter().enumerate().skip(i + 1) {
                if reachable[i][j] || reachable[j][i] {
                    continue;
                }

                for pattern in &ticket_a.owned_paths {
                    if ticket_b
                        .owned_paths
                        .iter()
                        .any(|other| globs_overlap(pattern, other))
                    {
                        return Err(DagValidationError::ParallelOwnedPathOverlap {
                            ticket_a: ticket_a.ticket_id.clone(),
                            ticket_b: ticket_b.ticket_id.clone(),
                            pattern: pattern.clone(),
                        });
                    }
                }
            }
        }

        Ok(())
    }

    /// Every ticket must carry a verification gate and a modification boundary.
    fn check_ticket_content(&self) -> Result<(), DagValidationError> {
        for ticket in &self.tickets {
            if ticket.verify_cmds.is_empty()
                || ticket.verify_cmds.iter().any(|cmd| cmd.trim().is_empty())
            {
                return Err(DagValidationError::EmptyVerifyCommands {
                    ticket_id: ticket.ticket_id.clone(),
                });
            }

            if ticket.owned_paths.is_empty()
                || ticket.owned_paths.iter().any(|glob| glob.trim().is_empty())
            {
                return Err(DagValidationError::EmptyOwnedPaths {
                    ticket_id: ticket.ticket_id.clone(),
                });
            }
        }

        Ok(())
    }

    /// Maps `ticket_id` to declaration position in `tickets`.
    fn index_by_id(&self) -> Result<HashMap<&str, usize>, DagValidationError> {
        if self.tickets.is_empty() {
            return Err(DagValidationError::EmptyTickets);
        }

        let mut index: HashMap<&str, usize> = HashMap::with_capacity(self.tickets.len());
        for (i, ticket) in self.tickets.iter().enumerate() {
            if ticket.ticket_id.trim().is_empty() {
                return Err(DagValidationError::EmptyTicketId { index: i });
            }

            if index.insert(ticket.ticket_id.as_str(), i).is_some() {
                return Err(DagValidationError::DuplicateTicketId {
                    ticket_id: ticket.ticket_id.clone(),
                });
            }
        }

        for ticket in &self.tickets {
            for dep in &ticket.depends_on {
                if !index.contains_key(dep.as_str()) {
                    return Err(DagValidationError::UnknownDependency {
                        ticket_id: ticket.ticket_id.clone(),
                        unknown_dep: dep.clone(),
                    });
                }
            }
        }

        Ok(index)
    }
}

/// Kahn's algorithm with declaration-order tie-breaking, falling back to cycle reconstruction.
fn topological_order(
    graph: &Graph,
    tickets: &[TicketDraftItem],
) -> Result<Vec<String>, DagValidationError> {
    let mut indegree: Vec<usize> = graph.deps.iter().map(Vec::len).collect();
    let mut ready: BinaryHeap<Reverse<usize>> = indegree
        .iter()
        .enumerate()
        .filter(|(_, &pending)| pending == 0)
        .map(|(i, _)| Reverse(i))
        .collect();

    let mut order: Vec<usize> = Vec::with_capacity(tickets.len());
    while let Some(Reverse(i)) = ready.pop() {
        order.push(i);
        for &dependent in &graph.dependents[i] {
            indegree[dependent] -= 1;
            if indegree[dependent] == 0 {
                ready.push(Reverse(dependent));
            }
        }
    }

    if order.len() != tickets.len() {
        return Err(DagValidationError::CycleDetected {
            cycle_path: find_cycle(graph, tickets),
        });
    }

    Ok(order
        .into_iter()
        .map(|i| tickets[i].ticket_id.clone())
        .collect())
}

/// Reconstructs one cycle among the tickets Kahn's algorithm could not order.
fn find_cycle(graph: &Graph, tickets: &[TicketDraftItem]) -> Vec<String> {
    let mut color = vec![Color::Unvisited; graph.deps.len()];
    let mut stack: Vec<usize> = Vec::new();

    for start in 0..graph.deps.len() {
        if color[start] == Color::Unvisited {
            if let Some(cycle) = walk_for_cycle(start, graph, &mut color, &mut stack) {
                return cycle
                    .into_iter()
                    .map(|i| tickets[i].ticket_id.clone())
                    .collect();
            }
        }
    }

    Vec::new()
}

/// Depth-first walk that returns the first back edge it closes, as a cycle path.
fn walk_for_cycle(
    node: usize,
    graph: &Graph,
    color: &mut [Color],
    stack: &mut Vec<usize>,
) -> Option<Vec<usize>> {
    color[node] = Color::OnStack;
    stack.push(node);

    for &dep in &graph.deps[node] {
        match color[dep] {
            Color::Unvisited => {
                if let Some(cycle) = walk_for_cycle(dep, graph, color, stack) {
                    return Some(cycle);
                }
            }
            Color::OnStack => {
                let start = stack
                    .iter()
                    .position(|&i| i == dep)
                    .expect("an OnStack node is always on the stack");
                let mut cycle = stack[start..].to_vec();
                cycle.push(dep);
                return Some(cycle);
            }
            Color::Done => {}
        }
    }

    stack.pop();
    color[node] = Color::Done;
    None
}

/// `reachable[i][j]` is true when ticket `i` waits on ticket `j` directly or transitively.
fn transitive_dependencies(graph: &Graph) -> Vec<Vec<bool>> {
    (0..graph.deps.len())
        .map(|start| {
            let mut seen = vec![false; graph.deps.len()];
            let mut pending = graph.deps[start].clone();

            while let Some(node) = pending.pop() {
                if !seen[node] {
                    seen[node] = true;
                    pending.extend(graph.deps[node].iter().copied());
                }
            }

            seen
        })
        .collect()
}

/// True when some single path could match both `pattern_a` and `pattern_b`.
///
/// Patterns are repository-relative globs: `*` and `?` match within one path segment and `**`
/// matches any number of segments, including none. Two patterns overlap when the languages they
/// accept intersect, so `crates/panel-hub/src/**` overlaps `crates/panel-hub/src/db.rs` while
/// `crates/panel-hub/**` and `crates/panel-worker/**` are disjoint. An empty pattern matches
/// nothing and therefore overlaps nothing.
pub fn globs_overlap(pattern_a: &str, pattern_b: &str) -> bool {
    let segments_a = glob_segments(pattern_a);
    let segments_b = glob_segments(pattern_b);
    if segments_a.is_empty() || segments_b.is_empty() {
        return false;
    }

    let mut memo = HashMap::new();
    segments_overlap(&segments_a, &segments_b, 0, 0, &mut memo)
}

/// Splits a glob into path segments, dropping the `.`/`` noise a hand-written pattern carries.
fn glob_segments(pattern: &str) -> Vec<&str> {
    pattern
        .trim()
        .trim_start_matches("./")
        .split('/')
        .filter(|segment| !segment.is_empty() && *segment != ".")
        .collect()
}

/// Segment-wise intersection of two globs, with memoization over `(a_index, b_index)`.
fn segments_overlap(
    a: &[&str],
    b: &[&str],
    i: usize,
    j: usize,
    memo: &mut HashMap<(usize, usize), bool>,
) -> bool {
    if let Some(&known) = memo.get(&(i, j)) {
        return known;
    }

    let verdict = if i == a.len() && j == b.len() {
        true
    } else if i == a.len() {
        b[j..].iter().all(|segment| *segment == "**")
    } else if j == b.len() {
        a[i..].iter().all(|segment| *segment == "**")
    } else if a[i] == "**" || b[j] == "**" {
        // `**` matches zero segments, or one more segment the other side goes on to produce.
        segments_overlap(a, b, i + 1, j, memo) || segments_overlap(a, b, i, j + 1, memo)
    } else {
        wildcard_intersect(a[i], b[j]) && segments_overlap(a, b, i + 1, j + 1, memo)
    };

    memo.insert((i, j), verdict);
    verdict
}

/// True when one path segment could match both wildcard segments.
fn wildcard_intersect(a: &str, b: &str) -> bool {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();

    fn walk(
        a: &[char],
        b: &[char],
        i: usize,
        j: usize,
        memo: &mut HashMap<(usize, usize), bool>,
    ) -> bool {
        if let Some(&known) = memo.get(&(i, j)) {
            return known;
        }

        let verdict = if i == a.len() && j == b.len() {
            true
        } else if i == a.len() {
            b[j..].iter().all(|&c| c == '*')
        } else if j == b.len() {
            a[i..].iter().all(|&c| c == '*')
        } else if a[i] == '*' || b[j] == '*' {
            walk(a, b, i + 1, j, memo) || walk(a, b, i, j + 1, memo)
        } else if a[i] == '?' || b[j] == '?' || a[i] == b[j] {
            walk(a, b, i + 1, j + 1, memo)
        } else {
            false
        };

        memo.insert((i, j), verdict);
        verdict
    }

    walk(&a, &b, 0, 0, &mut HashMap::new())
}

/// Depth-first visit state used by cycle reconstruction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Color {
    /// Not reached yet.
    Unvisited,
    /// On the current DFS stack; an edge back into this node closes a cycle.
    OnStack,
    /// Fully explored.
    Done,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ticket(ticket_id: &str, depends_on: &[&str], owned_paths: &[&str]) -> TicketDraftItem {
        TicketDraftItem {
            ticket_id: ticket_id.to_string(),
            title: format!("{ticket_id} title"),
            objective: format!("{ticket_id} objective"),
            depends_on: depends_on.iter().map(ToString::to_string).collect(),
            owned_paths: owned_paths.iter().map(ToString::to_string).collect(),
            shared_readonly_paths: Vec::new(),
            verify_cmds: vec![format!(
                "cargo test -p panel-protocol {}",
                ticket_id.to_lowercase()
            )],
            acceptance_criteria: vec![format!("{ticket_id} is done")],
        }
    }

    fn draft(tickets: Vec<TicketDraftItem>) -> TicketDAGDraft {
        TicketDAGDraft {
            brief_id: "brief-1".to_string(),
            tickets,
        }
    }

    #[test]
    fn valid_linear_graph_returns_dependency_order() {
        let graph = draft(vec![
            ticket("T1", &[], &["crates/a/src/**"]),
            ticket("T2", &["T1"], &["crates/b/src/**"]),
            ticket("T3", &["T2"], &["crates/c/src/**"]),
        ]);

        assert_eq!(
            graph.validate().unwrap(),
            vec!["T1".to_string(), "T2".to_string(), "T3".to_string()]
        );
    }

    #[test]
    fn valid_tree_graph_returns_parents_before_children() {
        let graph = draft(vec![
            ticket("T1", &[], &["crates/a/src/**"]),
            ticket("T2", &["T1"], &["crates/b/src/**"]),
            ticket("T3", &["T1"], &["crates/c/src/**"]),
            ticket("T4", &["T2"], &["crates/d/src/**"]),
        ]);

        assert_eq!(
            graph.validate().unwrap(),
            ["T1", "T2", "T3", "T4"].map(str::to_string).to_vec()
        );
    }

    #[test]
    fn valid_diamond_graph_orders_root_first_and_sink_last() {
        let graph = draft(vec![
            ticket("T1", &[], &["crates/a/src/**"]),
            ticket("T2", &["T1"], &["crates/b/src/**"]),
            ticket("T3", &["T1"], &["crates/c/src/**"]),
            ticket("T4", &["T3", "T2"], &["crates/d/src/**"]),
        ]);

        assert_eq!(
            graph.validate().unwrap(),
            ["T1", "T2", "T3", "T4"].map(str::to_string).to_vec()
        );
    }

    #[test]
    fn topological_order_ignores_declaration_order_of_dependents() {
        let graph = draft(vec![
            ticket("T2", &["T1"], &["crates/b/src/**"]),
            ticket("T3", &["T1", "T2"], &["crates/c/src/**"]),
            ticket("T1", &[], &["crates/a/src/**"]),
        ]);

        assert_eq!(
            graph.validate().unwrap(),
            ["T1", "T2", "T3"].map(str::to_string).to_vec()
        );
    }

    #[test]
    fn empty_tickets_are_rejected() {
        assert_eq!(
            draft(vec![]).validate(),
            Err(DagValidationError::EmptyTickets)
        );
    }

    #[test]
    fn duplicate_ticket_id_is_rejected() {
        let graph = draft(vec![
            ticket("T1", &[], &["crates/a/src/**"]),
            ticket("T1", &[], &["crates/b/src/**"]),
        ]);

        assert_eq!(
            graph.validate(),
            Err(DagValidationError::DuplicateTicketId {
                ticket_id: "T1".to_string(),
            })
        );
    }

    #[test]
    fn unknown_dependency_is_rejected() {
        let graph = draft(vec![
            ticket("T1", &[], &["crates/a/src/**"]),
            ticket("T2", &["T1", "T9"], &["crates/b/src/**"]),
        ]);

        assert_eq!(
            graph.validate(),
            Err(DagValidationError::UnknownDependency {
                ticket_id: "T2".to_string(),
                unknown_dep: "T9".to_string(),
            })
        );
    }

    #[test]
    fn self_loop_is_reported_as_a_cycle() {
        let graph = draft(vec![
            ticket("T1", &[], &["crates/a/src/**"]),
            ticket("T2", &["T2"], &["crates/b/src/**"]),
        ]);

        assert_eq!(
            graph.validate(),
            Err(DagValidationError::CycleDetected {
                cycle_path: ["T2", "T2"].map(str::to_string).to_vec(),
            })
        );
    }

    #[test]
    fn three_node_cycle_is_reported_with_its_nodes() {
        let graph = draft(vec![
            ticket("T1", &["T3"], &["crates/a/src/**"]),
            ticket("T2", &["T1"], &["crates/b/src/**"]),
            ticket("T3", &["T2"], &["crates/c/src/**"]),
        ]);

        match graph.validate() {
            Err(DagValidationError::CycleDetected { cycle_path }) => assert_eq!(
                cycle_path,
                ["T1", "T3", "T2", "T1"].map(str::to_string).to_vec()
            ),
            other => panic!("expected a cycle on T1 -> T3 -> T2 -> T1, got {other:?}"),
        }
    }

    #[test]
    fn ticket_without_verify_cmds_is_rejected() {
        let mut bare = ticket("T2", &["T1"], &["crates/b/src/**"]);
        bare.verify_cmds.clear();
        let graph = draft(vec![ticket("T1", &[], &["crates/a/src/**"]), bare]);

        assert_eq!(
            graph.validate(),
            Err(DagValidationError::EmptyVerifyCommands {
                ticket_id: "T2".to_string(),
            })
        );
    }

    #[test]
    fn whitespace_only_verify_command_is_rejected() {
        let mut blank = ticket("T1", &[], &["crates/a/src/**"]);
        blank.verify_cmds = vec![
            "cargo test -p panel-protocol".to_string(),
            "   ".to_string(),
        ];

        assert_eq!(
            draft(vec![blank]).validate(),
            Err(DagValidationError::EmptyVerifyCommands {
                ticket_id: "T1".to_string(),
            })
        );
    }

    /// A blank `ticket_id` names nothing, so no dispatch, ledger row or `depends_on` edge can
    /// address the ticket; the draft is rejected before it is frozen.
    #[test]
    fn blank_ticket_id_is_rejected() {
        for blank in ["", " ", "\t\n"] {
            let mut unnamed = ticket("T2", &[], &["crates/b/src/**"]);
            unnamed.ticket_id = blank.to_string();
            let graph = draft(vec![ticket("T1", &[], &["crates/a/src/**"]), unnamed]);

            assert_eq!(
                graph.validate(),
                Err(DagValidationError::EmptyTicketId { index: 1 }),
                "ticket_id {blank:?} names nothing"
            );
        }
    }

    #[test]
    fn ticket_without_owned_paths_is_rejected() {
        let graph = draft(vec![
            ticket("T1", &[], &["crates/a/src/**"]),
            ticket("T2", &["T1"], &[]),
        ]);

        assert_eq!(
            graph.validate(),
            Err(DagValidationError::EmptyOwnedPaths {
                ticket_id: "T2".to_string(),
            })
        );
    }

    #[test]
    fn whitespace_only_owned_path_is_rejected() {
        for patterns in [
            vec!["crates/a/src/**", "   "],
            vec!["\t"],
            vec!["crates/a/src/**", ""],
        ] {
            let graph = draft(vec![ticket("T1", &[], &patterns)]);

            assert_eq!(
                graph.validate(),
                Err(DagValidationError::EmptyOwnedPaths {
                    ticket_id: "T1".to_string(),
                }),
                "owned_paths {patterns:?} contain no usable glob"
            );
        }
    }

    #[test]
    fn concurrent_tickets_with_overlapping_globs_are_rejected() {
        let graph = draft(vec![
            ticket("T1", &[], &["crates/panel-hub/src/**"]),
            ticket("T2", &[], &["crates/panel-hub/src/db.rs"]),
        ]);

        assert_eq!(
            graph.validate(),
            Err(DagValidationError::ParallelOwnedPathOverlap {
                ticket_a: "T1".to_string(),
                ticket_b: "T2".to_string(),
                pattern: "crates/panel-hub/src/**".to_string(),
            })
        );
    }

    #[test]
    fn direct_dependency_allows_overlapping_globs() {
        let graph = draft(vec![
            ticket("T1", &[], &["crates/panel-hub/src/**"]),
            ticket("T2", &["T1"], &["crates/panel-hub/src/db.rs"]),
        ]);

        assert_eq!(
            graph.validate().unwrap(),
            ["T1", "T2"].map(str::to_string).to_vec()
        );
    }

    #[test]
    fn transitive_dependency_allows_overlapping_globs() {
        let graph = draft(vec![
            ticket("T1", &[], &["crates/panel-hub/src/schema.rs"]),
            ticket("T2", &["T1"], &["crates/panel-hub/src/other.rs"]),
            ticket("T3", &["T2"], &["crates/panel-hub/src/**"]),
        ]);

        assert_eq!(
            graph.validate().unwrap(),
            ["T1", "T2", "T3"].map(str::to_string).to_vec()
        );
    }

    #[test]
    fn disjoint_globs_on_concurrent_tickets_are_allowed() {
        let graph = draft(vec![
            ticket("T1", &[], &["crates/panel-hub/**"]),
            ticket("T2", &[], &["crates/panel-worker/**"]),
        ]);

        assert_eq!(
            graph.validate().unwrap(),
            ["T1", "T2"].map(str::to_string).to_vec()
        );
    }

    #[test]
    fn globs_overlap_decides_intersection_laws() {
        // Identical and wildcard-covered paths overlap.
        for (a, b) in [
            ("crates/panel-hub/src/**", "crates/panel-hub/src/db.rs"),
            ("crates/panel-hub/src/**", "crates/panel-hub/src/db/mod.rs"),
            ("crates/panel-hub/**", "crates/panel-hub"),
            ("crates/*/src/db.rs", "crates/panel-hub/src/db.rs"),
            ("crates/panel-hub/src/d?.rs", "crates/panel-hub/src/db.rs"),
            ("Cargo.toml", "Cargo.toml"),
            ("crates/panel-hub/src/**", "crates/panel-hub/**"),
            ("./crates/panel-hub/src/db.rs", "crates/panel-hub/src/db.rs"),
        ] {
            assert!(globs_overlap(a, b), "{a} should overlap {b}");
            assert!(globs_overlap(b, a), "{b} should overlap {a}");
        }

        // Disjoint siblings, different modules, and distinct file names do not overlap.
        for (a, b) in [
            ("crates/panel-hub/**", "crates/panel-worker/**"),
            ("crates/panel-hub/src/a.rs", "crates/panel-hub/src/b.rs"),
            (
                "crates/panel-hub/src/db.rs",
                "crates/panel-hub/src/db.rs.bak",
            ),
            ("crates/panel-hub/*", "crates/panel-hub/src/db.rs"),
        ] {
            assert!(!globs_overlap(a, b), "{a} should not overlap {b}");
            assert!(!globs_overlap(b, a), "{b} should not overlap {a}");
        }
    }
}
