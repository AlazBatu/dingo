//! Session task dependency graph (Task Dependencies P0).
//!
//! A [`TaskNode`] is a checklist entry plus the IDs of tasks that must finish before it can
//! start. The graph is a pure value: nothing here touches the store, the filesystem, or the
//! clock, so callers can validate and plan work before mutating persisted todos.
//!
//! Validation rejects three shapes ([`TaskGraphError`]):
//!
//! * duplicate task IDs,
//! * `depends_on` entries pointing at a task that is not in the graph,
//! * dependency cycles, reported with the concrete path that closes the loop.
//!
//! [`validate_task_graph`] returns a deterministic topological order. Ties are broken by input
//! order, so the same slice always yields the same plan.

use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt;
use std::fmt::Write as _;

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::store::TodoStatus;

/// One planning node: a checklist entry plus its direct prerequisites.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskNode {
    /// Stable identifier, unique within the graph.
    pub id: String,
    /// Human-readable description shown in summaries.
    pub content: String,
    /// Current checklist state reused from the session store.
    pub status: TodoStatus,
    /// IDs of tasks that must reach [`TodoStatus::Completed`] first.
    #[serde(default)]
    pub depends_on: Vec<String>,
}

/// Rejection reasons produced by [`validate_task_graph`] and friends.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum TaskGraphError {
    /// Two nodes share the same ID. Carries the offending ID.
    #[error("duplicate task id `{0}`")]
    DuplicateId(String),
    /// A `depends_on` entry names a task that is missing from the graph.
    #[error("task `{task}` depends on unknown task `{dependency}`")]
    UnknownDependency { task: String, dependency: String },
    /// A dependency loop was found; the path starts and ends with the same task ID.
    #[error("task dependency cycle detected: {}", .0.join(" -> "))]
    CycleDetected(Vec<String>),
}

/// Planning snapshot derived from a valid graph.
///
/// Lists keep input order for deterministic rendering. A [`TodoStatus::Cancelled`] task appears
/// in none of them: it neither waits for nor unblocks anything.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskReadiness {
    /// Pending tasks whose every dependency is already completed.
    pub ready: Vec<String>,
    /// Pending tasks mapped to the dependency IDs that are not completed yet.
    pub blocked: Vec<(String, Vec<String>)>,
    /// Tasks already completed.
    pub completed: Vec<String>,
    /// Tasks currently being worked on.
    pub in_progress: Vec<String>,
}

/// Validates the graph and returns a topological order (dependencies first).
///
/// The order is computed with Kahn's algorithm; among nodes that become available at the same
/// time, earlier input order wins.
pub fn validate_task_graph(tasks: &[TaskNode]) -> Result<Vec<String>, TaskGraphError> {
    let index = index_by_id(tasks)?;
    let mut indegree = vec![0usize; tasks.len()];
    let mut dependents: Vec<Vec<usize>> = vec![Vec::new(); tasks.len()];

    for (task_pos, task) in tasks.iter().enumerate() {
        let mut seen = HashSet::new();
        for dependency in &task.depends_on {
            let dependency_pos = *index
                .get(dependency.as_str())
                .expect("dependency presence checked by index_by_id");
            // A dependency listed twice is still one edge; counting it twice would corrupt
            // Kahn's in-degree bookkeeping.
            if seen.insert(dependency_pos) {
                indegree[task_pos] += 1;
                dependents[dependency_pos].push(task_pos);
            }
        }
    }

    let mut queue: VecDeque<usize> = indegree
        .iter()
        .enumerate()
        .filter(|(_, degree)| **degree == 0)
        .map(|(pos, _)| pos)
        .collect();
    let mut order = Vec::with_capacity(tasks.len());
    while let Some(pos) = queue.pop_front() {
        order.push(tasks[pos].id.clone());
        for &dependent in &dependents[pos] {
            indegree[dependent] -= 1;
            if indegree[dependent] == 0 {
                queue.push_back(dependent);
            }
        }
    }

    if order.len() != tasks.len() {
        let remaining: Vec<bool> = indegree.iter().map(|degree| *degree > 0).collect();
        return Err(TaskGraphError::CycleDetected(find_cycle(
            tasks, &index, &remaining,
        )));
    }

    Ok(order)
}

/// Classifies every task against the current checklist states.
///
/// A pending task is ready exactly when all of its dependencies are completed; otherwise it is
/// blocked and the unfinished dependency IDs are reported. Cancelled dependencies count as
/// unfinished because they will never complete.
pub fn compute_readiness(tasks: &[TaskNode]) -> Result<TaskReadiness, TaskGraphError> {
    validate_task_graph(tasks)?;

    let status_by_id: HashMap<&str, TodoStatus> = tasks
        .iter()
        .map(|task| (task.id.as_str(), task.status))
        .collect();

    let mut readiness = TaskReadiness::default();
    for task in tasks {
        match task.status {
            TodoStatus::Completed => readiness.completed.push(task.id.clone()),
            TodoStatus::InProgress => readiness.in_progress.push(task.id.clone()),
            TodoStatus::Cancelled => {}
            TodoStatus::Pending => {
                let mut seen = HashSet::new();
                let unfinished: Vec<String> = task
                    .depends_on
                    .iter()
                    .filter(|dependency| {
                        status_by_id
                            .get(dependency.as_str())
                            .map_or(true, |status| *status != TodoStatus::Completed)
                    })
                    .filter(|dependency| seen.insert(dependency.as_str()))
                    .cloned()
                    .collect();
                if unfinished.is_empty() {
                    readiness.ready.push(task.id.clone());
                } else {
                    readiness.blocked.push((task.id.clone(), unfinished));
                }
            }
        }
    }

    Ok(readiness)
}

/// Returns whether `id` may start now: it must be pending and every dependency completed.
///
/// An ID that is not part of the graph returns `Ok(false)`; an invalid graph is an error.
pub fn can_start_task(tasks: &[TaskNode], id: &str) -> Result<bool, TaskGraphError> {
    validate_task_graph(tasks)?;

    let by_id: HashMap<&str, &TaskNode> =
        tasks.iter().map(|task| (task.id.as_str(), task)).collect();
    let Some(task) = by_id.get(id) else {
        return Ok(false);
    };
    if task.status != TodoStatus::Pending {
        return Ok(false);
    }

    Ok(task.depends_on.iter().all(|dependency| {
        by_id
            .get(dependency.as_str())
            .is_some_and(|dependency_task| dependency_task.status == TodoStatus::Completed)
    }))
}

/// Renders a one-screen summary of the graph, including per-task readiness.
///
/// Invalid graphs render a single diagnostic line instead of a table.
pub fn render_task_graph_summary(tasks: &[TaskNode]) -> String {
    let readiness = match compute_readiness(tasks) {
        Ok(readiness) => readiness,
        Err(error) => return format!("Task graph invalid: {error}"),
    };

    let completed: HashSet<&str> = readiness.completed.iter().map(String::as_str).collect();
    let in_progress: HashSet<&str> = readiness.in_progress.iter().map(String::as_str).collect();
    let ready: HashSet<&str> = readiness.ready.iter().map(String::as_str).collect();
    let blocked: HashMap<&str, &[String]> = readiness
        .blocked
        .iter()
        .map(|(id, dependencies)| (id.as_str(), dependencies.as_slice()))
        .collect();

    let mut summary = format!(
        "Task graph: {} task{} ({} completed, {} in progress, {} ready, {} blocked, {} cancelled)\n",
        tasks.len(),
        plural(tasks.len()),
        readiness.completed.len(),
        readiness.in_progress.len(),
        readiness.ready.len(),
        readiness.blocked.len(),
        cancelled_count(tasks, &completed, &in_progress, &ready, &blocked),
    );

    for (position, task) in tasks.iter().enumerate() {
        let (marker, state, note) = describe_task(task, &completed, &in_progress, &ready, &blocked);
        let content = single_line(&task.content);
        let label = if content.is_empty() {
            task.id.clone()
        } else {
            format!("{}: {}", task.id, content)
        };
        let _ = writeln!(
            summary,
            "  {}. [{}] {} ({}{})",
            position + 1,
            marker,
            label,
            state,
            note
        );
    }

    summary.trim_end_matches('\n').to_owned()
}

fn describe_task(
    task: &TaskNode,
    completed: &HashSet<&str>,
    in_progress: &HashSet<&str>,
    ready: &HashSet<&str>,
    blocked: &HashMap<&str, &[String]>,
) -> (&'static str, &'static str, String) {
    let id = task.id.as_str();
    if completed.contains(id) {
        return ("x", "completed", dependency_note(task));
    }
    if in_progress.contains(id) {
        return ("~", "in progress", dependency_note(task));
    }
    if ready.contains(id) {
        return (" ", "ready", dependency_note(task));
    }
    if let Some(pending) = blocked.get(id) {
        return (
            "!",
            "blocked",
            format!("; waiting on {}", pending.join(", ")),
        );
    }
    ("-", "cancelled", dependency_note(task))
}

fn dependency_note(task: &TaskNode) -> String {
    if task.depends_on.is_empty() {
        String::new()
    } else {
        format!("; depends on {}", task.depends_on.join(", "))
    }
}

fn cancelled_count(
    tasks: &[TaskNode],
    completed: &HashSet<&str>,
    in_progress: &HashSet<&str>,
    ready: &HashSet<&str>,
    blocked: &HashMap<&str, &[String]>,
) -> usize {
    tasks
        .iter()
        .filter(|task| {
            let id = task.id.as_str();
            !completed.contains(id)
                && !in_progress.contains(id)
                && !ready.contains(id)
                && !blocked.contains_key(id)
        })
        .count()
}

fn plural(count: usize) -> &'static str {
    if count == 1 {
        ""
    } else {
        "s"
    }
}

/// Keeps each task on one rendered line, even when its content contains newlines.
fn single_line(content: &str) -> String {
    content.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Builds a validated ID index, rejecting duplicates and dangling dependencies.
fn index_by_id(tasks: &[TaskNode]) -> Result<HashMap<&str, usize>, TaskGraphError> {
    let mut index: HashMap<&str, usize> = HashMap::with_capacity(tasks.len());
    for (position, task) in tasks.iter().enumerate() {
        if index.insert(task.id.as_str(), position).is_some() {
            return Err(TaskGraphError::DuplicateId(task.id.clone()));
        }
    }

    for task in tasks {
        for dependency in &task.depends_on {
            if !index.contains_key(dependency.as_str()) {
                return Err(TaskGraphError::UnknownDependency {
                    task: task.id.clone(),
                    dependency: dependency.clone(),
                });
            }
        }
    }

    Ok(index)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mark {
    New,
    Active,
    Done,
}

/// Finds one dependency loop among the nodes left over by Kahn's algorithm.
///
/// The returned path follows `depends_on` edges and starts and ends with the same task ID.
fn find_cycle(tasks: &[TaskNode], index: &HashMap<&str, usize>, remaining: &[bool]) -> Vec<String> {
    let mut marks = vec![Mark::New; tasks.len()];
    let mut stack = Vec::new();
    for start in 0..tasks.len() {
        if !remaining[start] || marks[start] != Mark::New {
            continue;
        }
        if let Some(cycle) = walk_for_cycle(start, tasks, index, remaining, &mut marks, &mut stack)
        {
            return cycle;
        }
    }

    // Kahn's algorithm only leaves nodes behind when at least one loop exists, so an empty
    // path here would mean a bug in the in-degree bookkeeping.
    Vec::new()
}

fn walk_for_cycle(
    node: usize,
    tasks: &[TaskNode],
    index: &HashMap<&str, usize>,
    remaining: &[bool],
    marks: &mut [Mark],
    stack: &mut Vec<usize>,
) -> Option<Vec<String>> {
    marks[node] = Mark::Active;
    stack.push(node);

    let mut seen = HashSet::new();
    for dependency in &tasks[node].depends_on {
        let dependency_pos = *index
            .get(dependency.as_str())
            .expect("dependency presence checked by index_by_id");
        if !remaining[dependency_pos] || !seen.insert(dependency_pos) {
            continue;
        }
        match marks[dependency_pos] {
            Mark::Active => {
                let loop_start = stack
                    .iter()
                    .position(|&position| position == dependency_pos)
                    .unwrap_or(0);
                let mut cycle: Vec<String> = stack[loop_start..]
                    .iter()
                    .map(|&position| tasks[position].id.clone())
                    .collect();
                cycle.push(tasks[dependency_pos].id.clone());
                return Some(cycle);
            }
            Mark::New => {
                if let Some(cycle) =
                    walk_for_cycle(dependency_pos, tasks, index, remaining, marks, stack)
                {
                    return Some(cycle);
                }
            }
            Mark::Done => {}
        }
    }

    stack.pop();
    marks[node] = Mark::Done;
    None
}

impl fmt::Display for TaskReadiness {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} ready, {} blocked, {} completed, {} in progress",
            self.ready.len(),
            self.blocked.len(),
            self.completed.len(),
            self.in_progress.len()
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn task(id: &str, status: TodoStatus, depends_on: &[&str]) -> TaskNode {
        TaskNode {
            id: id.to_owned(),
            content: format!("work {id}"),
            status,
            depends_on: depends_on
                .iter()
                .map(|dependency| (*dependency).to_owned())
                .collect(),
        }
    }

    fn pending(id: &str) -> TaskNode {
        task(id, TodoStatus::Pending, &[])
    }

    fn completed(id: &str) -> TaskNode {
        task(id, TodoStatus::Completed, &[])
    }

    fn ids(order: &[String]) -> Vec<&str> {
        order.iter().map(String::as_str).collect()
    }

    // -- validation ------------------------------------------------------

    #[test]
    fn valid_dag_orders_dependencies_before_dependents() {
        let tasks = vec![
            task("c", TodoStatus::Pending, &["a", "b"]),
            task("a", TodoStatus::Pending, &[]),
            task("b", TodoStatus::Pending, &[]),
        ];

        let order = validate_task_graph(&tasks).expect("valid dag");

        assert_eq!(ids(&order), vec!["a", "b", "c"]);
    }

    #[test]
    fn linear_chain_keeps_declared_order() {
        let tasks = vec![
            task("third", TodoStatus::Pending, &["second"]),
            task("first", TodoStatus::Pending, &[]),
            task("second", TodoStatus::Pending, &["first"]),
        ];

        let order = validate_task_graph(&tasks).expect("valid chain");

        assert_eq!(ids(&order), vec!["first", "second", "third"]);
    }

    #[test]
    fn multi_dependency_fan_in_is_ordered_last() {
        let tasks = vec![
            pending("a"),
            pending("b"),
            pending("c"),
            task("merge", TodoStatus::Pending, &["a", "b", "c"]),
        ];

        let order = validate_task_graph(&tasks).expect("valid fan-in");

        assert_eq!(ids(&order), vec!["a", "b", "c", "merge"]);
    }

    #[test]
    fn repeated_dependency_is_a_single_edge() {
        let tasks = vec![pending("a"), task("b", TodoStatus::Pending, &["a", "a"])];

        let order = validate_task_graph(&tasks).expect("duplicate edge tolerated");

        assert_eq!(ids(&order), vec!["a", "b"]);
    }

    #[test]
    fn empty_graph_is_valid() {
        assert!(validate_task_graph(&[]).expect("empty graph").is_empty());
    }

    #[test]
    fn duplicate_id_is_rejected() {
        let tasks = vec![pending("a"), pending("a")];

        let error = validate_task_graph(&tasks).expect_err("duplicate id");

        assert_eq!(error, TaskGraphError::DuplicateId("a".to_owned()));
    }

    #[test]
    fn unknown_dependency_is_rejected() {
        let tasks = vec![pending("a"), task("b", TodoStatus::Pending, &["ghost"])];

        let error = validate_task_graph(&tasks).expect_err("unknown dependency");

        assert_eq!(
            error,
            TaskGraphError::UnknownDependency {
                task: "b".to_owned(),
                dependency: "ghost".to_owned(),
            }
        );
    }

    #[test]
    fn self_cycle_reports_closed_path() {
        let tasks = vec![task("a", TodoStatus::Pending, &["a"])];

        let error = validate_task_graph(&tasks).expect_err("self cycle");

        assert_eq!(
            error,
            TaskGraphError::CycleDetected(vec!["a".to_owned(), "a".to_owned()])
        );
    }

    #[test]
    fn three_node_cycle_reports_every_member() {
        let tasks = vec![
            task("a", TodoStatus::Pending, &["b"]),
            task("b", TodoStatus::Pending, &["c"]),
            task("c", TodoStatus::Pending, &["a"]),
        ];

        let error = validate_task_graph(&tasks).expect_err("cycle");

        let TaskGraphError::CycleDetected(path) = error else {
            panic!("expected CycleDetected");
        };
        assert_eq!(path, vec!["a", "b", "c", "a"]);
    }

    #[test]
    fn cycle_is_detected_even_with_healthy_prefix() {
        let tasks = vec![
            pending("root"),
            task("x", TodoStatus::Pending, &["root", "y"]),
            task("y", TodoStatus::Pending, &["x"]),
        ];

        let error = validate_task_graph(&tasks).expect_err("cycle behind a valid prefix");

        let TaskGraphError::CycleDetected(path) = error else {
            panic!("expected CycleDetected");
        };
        assert_eq!(path.first(), path.last());
        assert!(path.contains(&"x".to_owned()));
        assert!(path.contains(&"y".to_owned()));
    }

    // -- readiness -------------------------------------------------------

    #[test]
    fn readiness_is_empty_for_empty_graph() {
        let readiness = compute_readiness(&[]).expect("empty graph");

        assert_eq!(readiness, TaskReadiness::default());
    }

    #[test]
    fn readiness_buckets_tasks_by_state() {
        let tasks = vec![
            completed("a"),
            task("b", TodoStatus::InProgress, &["a"]),
            task("c", TodoStatus::Pending, &["a"]),
            task("d", TodoStatus::Pending, &["b"]),
            task("e", TodoStatus::Cancelled, &[]),
        ];

        let readiness = compute_readiness(&tasks).expect("valid graph");

        assert_eq!(readiness.completed, vec!["a"]);
        assert_eq!(readiness.in_progress, vec!["b"]);
        assert_eq!(readiness.ready, vec!["c"]);
        assert_eq!(
            readiness.blocked,
            vec![("d".to_owned(), vec!["b".to_owned()])]
        );
    }

    #[test]
    fn blocked_lists_every_unfinished_dependency() {
        let tasks = vec![
            completed("a"),
            task("b", TodoStatus::InProgress, &[]),
            task("c", TodoStatus::Cancelled, &[]),
            task("d", TodoStatus::Pending, &["a", "b", "c"]),
        ];

        let readiness = compute_readiness(&tasks).expect("valid graph");

        assert_eq!(
            readiness.blocked,
            vec![("d".to_owned(), vec!["b".to_owned(), "c".to_owned()],)]
        );
    }

    #[test]
    fn pending_task_without_dependencies_is_ready() {
        let readiness = compute_readiness(&[pending("solo")]).expect("valid graph");

        assert_eq!(readiness.ready, vec!["solo"]);
        assert!(readiness.blocked.is_empty());
    }

    #[test]
    fn readiness_transitions_as_dependencies_complete() {
        let mut tasks = vec![pending("a"), task("b", TodoStatus::Pending, &["a"])];

        let before = compute_readiness(&tasks).expect("valid graph");
        assert_eq!(before.ready, vec!["a"]);
        assert_eq!(before.blocked, vec![("b".to_owned(), vec!["a".to_owned()])]);

        tasks[0].status = TodoStatus::InProgress;
        let running = compute_readiness(&tasks).expect("valid graph");
        assert!(running.ready.is_empty());
        assert_eq!(running.in_progress, vec!["a"]);
        assert_eq!(
            running.blocked,
            vec![("b".to_owned(), vec!["a".to_owned()])]
        );

        tasks[0].status = TodoStatus::Completed;
        let after = compute_readiness(&tasks).expect("valid graph");
        assert_eq!(after.completed, vec!["a"]);
        assert_eq!(after.ready, vec!["b"]);
        assert!(after.blocked.is_empty());
    }

    #[test]
    fn readiness_rejects_invalid_graphs() {
        let tasks = vec![task("a", TodoStatus::Pending, &["missing"])];

        let error = compute_readiness(&tasks).expect_err("unknown dependency");

        assert!(matches!(error, TaskGraphError::UnknownDependency { .. }));
    }

    // -- can_start_task --------------------------------------------------

    #[test]
    fn can_start_task_requires_completed_dependencies() {
        let tasks = vec![pending("a"), task("b", TodoStatus::Pending, &["a"])];

        assert!(can_start_task(&tasks, "a").expect("valid graph"));
        assert!(!can_start_task(&tasks, "b").expect("valid graph"));
    }

    #[test]
    fn can_start_task_turns_true_after_dependency_completes() {
        let tasks = vec![completed("a"), task("b", TodoStatus::Pending, &["a"])];

        assert!(can_start_task(&tasks, "b").expect("valid graph"));
    }

    #[test]
    fn can_start_task_rejects_non_pending_and_unknown_tasks() {
        let tasks = vec![
            task("a", TodoStatus::InProgress, &[]),
            completed("b"),
            task("c", TodoStatus::Cancelled, &[]),
        ];

        assert!(!can_start_task(&tasks, "a").expect("valid graph"));
        assert!(!can_start_task(&tasks, "b").expect("valid graph"));
        assert!(!can_start_task(&tasks, "c").expect("valid graph"));
        assert!(!can_start_task(&tasks, "absent").expect("valid graph"));
    }

    #[test]
    fn can_start_task_surfaces_invalid_graphs() {
        let tasks = vec![
            task("a", TodoStatus::Pending, &["b"]),
            task("b", TodoStatus::Pending, &["a"]),
        ];

        let error = can_start_task(&tasks, "a").expect_err("cycle");

        assert!(matches!(error, TaskGraphError::CycleDetected(_)));
    }

    // -- summary ---------------------------------------------------------

    #[test]
    fn summary_counts_and_marks_every_state() {
        let tasks = vec![
            completed("a"),
            task("b", TodoStatus::InProgress, &["a"]),
            task("c", TodoStatus::Pending, &["a"]),
            task("d", TodoStatus::Pending, &["b"]),
            task("e", TodoStatus::Cancelled, &[]),
        ];

        let summary = render_task_graph_summary(&tasks);

        assert!(summary.starts_with(
            "Task graph: 5 tasks (1 completed, 1 in progress, 1 ready, 1 blocked, 1 cancelled)"
        ));
        assert!(summary.contains("1. [x] a: work a (completed)"));
        assert!(summary.contains("2. [~] b: work b (in progress; depends on a)"));
        assert!(summary.contains("3. [ ] c: work c (ready; depends on a)"));
        assert!(summary.contains("4. [!] d: work d (blocked; waiting on b)"));
        assert!(summary.contains("5. [-] e: work e (cancelled)"));
    }

    #[test]
    fn summary_is_singular_for_one_task() {
        let summary = render_task_graph_summary(&[pending("only")]);

        assert!(summary.starts_with("Task graph: 1 task (0 completed, 0 in progress, 1 ready"));
    }

    #[test]
    fn summary_reports_invalid_graphs_without_panicking() {
        let tasks = vec![
            task("a", TodoStatus::Pending, &["b"]),
            task("b", TodoStatus::Pending, &["a"]),
        ];

        let summary = render_task_graph_summary(&tasks);

        assert!(summary.starts_with("Task graph invalid: task dependency cycle detected:"));
    }

    #[test]
    fn summary_flattens_multiline_content() {
        let mut tasks = vec![pending("a")];
        tasks[0].content = "line one\nline two".to_owned();

        let summary = render_task_graph_summary(&tasks);

        assert!(summary.contains("1. [ ] a: line one line two (ready)"));
        assert!(!summary.contains("line one\nline two"));
    }

    // -- serde -----------------------------------------------------------

    #[test]
    fn task_node_round_trips_through_json() {
        let node = task("merge", TodoStatus::InProgress, &["a", "b"]);

        let encoded = serde_json::to_string(&node).expect("serialize");
        let decoded: TaskNode = serde_json::from_str(&encoded).expect("deserialize");

        assert_eq!(decoded, node);
    }

    #[test]
    fn task_node_defaults_missing_dependencies() {
        let decoded: TaskNode =
            serde_json::from_str(r#"{"id":"a","content":"work a","status":"pending"}"#)
                .expect("deserialize");

        assert!(decoded.depends_on.is_empty());
    }

    #[test]
    fn readiness_round_trips_through_json() {
        let readiness = TaskReadiness {
            ready: vec!["c".to_owned()],
            blocked: vec![("d".to_owned(), vec!["b".to_owned()])],
            completed: vec!["a".to_owned()],
            in_progress: vec!["b".to_owned()],
        };

        let encoded = serde_json::to_string(&readiness).expect("serialize");
        let decoded: TaskReadiness = serde_json::from_str(&encoded).expect("deserialize");

        assert_eq!(decoded, readiness);
    }

    #[test]
    fn readiness_display_summarizes_counts() {
        let readiness = TaskReadiness {
            ready: vec!["a".to_owned()],
            blocked: vec![("b".to_owned(), vec!["a".to_owned()])],
            completed: Vec::new(),
            in_progress: Vec::new(),
        };

        assert_eq!(
            readiness.to_string(),
            "1 ready, 1 blocked, 0 completed, 0 in progress"
        );
    }
}
