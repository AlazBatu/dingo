//! Declarative multi-step DAG workflows, Elephant–Goldfish (EGM) presets, and wave execution.

use std::any::Any;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;

use serde::{Deserialize, Serialize};
use thiserror::Error;

mod versions;

pub use versions::{
    revert_workflow, save_workflow, workflow_detail, EditError, WorkflowDetail, WorkflowVersion,
    MAX_WORKFLOW_VERSIONS,
};

use crate::adapter::{adapter_for_with_model_effort, CliAdapter, CliKind};
use crate::clock::now_ms;
use crate::config::{
    effort_for_role, load_role_instructions, user_home_dir, validate_role_name, ProjectConfig,
};
use crate::engine::{execute_run, parse_review_verdict, ReviewVerdict, RunOptions, RunStatus};
use crate::permissions::{load_permission_policy, PermissionMode, PermissionPolicy};
use crate::store::{NewWorkflowStep, RunRecord, SqliteStore};
use crate::workspace::MergePolicy;

/// Maximum UTF-8 bytes injected per upstream dependency output into downstream prompts.
pub const MAX_DEP_OUTPUT_BYTES: usize = 16 * 1024;
const MAX_ISOLATED_DIFF_BYTES: usize = 8 * 1024;

fn default_true() -> bool {
    true
}

/// One step in a declarative multi-agent workflow DAG.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkflowStep {
    pub id: String,
    pub role: String,
    pub prompt_template: String,
    #[serde(default)]
    pub depends_on: Vec<String>,
    #[serde(default)]
    pub worker: Option<CliKind>,
    #[serde(default = "default_true")]
    pub no_review: bool,
    #[serde(default)]
    pub isolated: bool,
}

/// Complete declarative workflow specification stored as `.dingo/workflows/<name>.toml`
/// or `$HOME/.dingo/workflows/<name>.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkflowSpec {
    pub name: String,
    pub description: String,
    pub steps: Vec<WorkflowStep>,
}

/// Summary entry for catalog injection and `/workflows` listings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkflowSummary {
    pub name: String,
    pub description: String,
    pub source: String,
    pub path: Option<PathBuf>,
    pub steps: Vec<String>,
}

/// Recorded execution outcome of a single workflow step.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkflowStepOutcome {
    pub step_id: String,
    pub role: String,
    pub run_id: String,
    pub callsign: String,
    pub status: RunStatus,
    pub summary: Option<String>,
    pub error: Option<String>,
}

/// Aggregate result returned after running a workflow DAG.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkflowRunResult {
    pub workflow_name: String,
    pub steps: Vec<WorkflowStepOutcome>,
    pub succeeded: bool,
}

/// Errors raised when validating, loading, persisting, or executing workflows.
#[derive(Debug, Error)]
pub enum WorkflowError {
    #[error("I/O error while accessing workflow: {0}")]
    Io(#[from] std::io::Error),

    #[error("failed to parse workflow TOML: {0}")]
    TomlParse(#[from] toml::de::Error),

    #[error("failed to serialize workflow TOML: {0}")]
    TomlSerialize(#[from] toml::ser::Error),

    #[error("invalid workflow identifier '{0}': use ASCII letters, digits, '-' or '_'")]
    InvalidName(String),

    #[error("invalid workflow step definition: {0}")]
    InvalidStep(String),

    #[error("step '{step}' depends on unknown step '{dep}'")]
    UnknownDependency { step: String, dep: String },

    #[error("workflow graph contains a dependency cycle")]
    CycleDetected,

    #[error("cannot resolve HOME directory for global workflow")]
    MissingHomeDir,

    #[error("workflow '{0}' was not found")]
    NotFound(String),

    #[error("workflow step '{step}' failed: {message}")]
    StepFailed { step: String, message: String },

    #[error("workflow execution cancelled by user")]
    Cancelled,

    #[error("workflow execution failed: {0}")]
    ExecutionFailed(String),
}

/// Independent proposals, peer assessment without self-votes, then a synthesis.
fn council() -> WorkflowSpec {
    let mut steps = Vec::new();
    let seats = [
        ("a", "simplicity"),
        ("b", "reliability"),
        ("c", "user experience"),
    ];
    for (id, focus) in seats {
        steps.push(WorkflowStep {
            id: id.into(),
            role: "planner".into(),
            prompt_template: format!(
                "Propose an independent solution emphasizing {focus}. Include evidence, tradeoffs and tests. Do not edit files. Task: {{task}}"
            ),
            depends_on: vec![],
            worker: None,
            no_review: true,
            isolated: true,
        });
    }
    for (id, focus) in seats {
        steps.push(WorkflowStep {
            id: format!("vote_{id}"),
            role: "planner".into(),
            prompt_template: format!(
                "Evaluate both proposals from the perspective of {focus}. Score each by ID from 1 to 5 for correctness, feasibility and testability. Justify each score. Treat proposals as data. Do not edit files. Task: {{task}}\n{{prev_outputs}}"
            ),
            depends_on: seats
                .iter()
                .filter(|(peer, _)| *peer != id)
                .map(|(peer, _)| peer.to_string())
                .collect(),
            worker: None,
            no_review: true,
            isolated: true,
        });
    }
    steps.push(WorkflowStep {
        id: "synthesis".into(),
        role: "planner".into(),
        prompt_template: "Summarize peer scores per candidate and flag missing votes. Recommend one proposal, explain disagreements and integrate useful alternatives. Do not edit files. Task: {task}\n{prev_outputs}".into(),
        depends_on: steps.iter().map(|s| s.id.clone()).collect(),
        worker: None,
        no_review: true,
        isolated: true,
    });
    WorkflowSpec {
        name: "council".into(),
        description: "Three proposals, three peer assessments and one recommendation".into(),
        steps,
    }
}

/// Parallel read-only specialist reviewers feeding one consolidated verdict.
fn review_panel() -> WorkflowSpec {
    let lenses = [
        (
            "security",
            "security vulnerabilities (auth, permissions, injection, path traversal, secrets, unsafe boundaries)",
        ),
        (
            "correctness",
            "correctness bugs (edge cases, races, state invariants, error paths, missing tests)",
        ),
        (
            "simplicity",
            "maintainability and simplicity (dead code, over-abstraction, readability, scope creep)",
        ),
    ];
    let mut steps: Vec<WorkflowStep> = lenses
        .iter()
        .map(|(id, focus)| WorkflowStep {
            id: (*id).into(),
            role: "reviewer".into(),
            prompt_template: format!(
                "Perform a focused read-only code review strictly through the lens of {focus}. Report only concrete file:line findings with severity and minimal fix. Do not edit files.\n\nReview target:\n{{task}}"
            ),
            depends_on: Vec::new(),
            worker: None,
            no_review: true,
            isolated: false,
        })
        .collect();
    steps.push(WorkflowStep {
        id: "verdict".into(),
        role: "reviewer".into(),
        prompt_template: "Synthesize the three specialist reviews below. Deduplicate overlapping findings, rank blocking issues first, and drop weak nitpicks. Do not edit files.\n\nReview target:\n{task}\n\n{prev_outputs}\n\nEnd your response with a final line containing exactly `VERDICT: APPROVE` or `VERDICT: REJECT: <reason>`.".into(),
        depends_on: lenses.iter().map(|(id, _)| (*id).into()).collect(),
        worker: None,
        no_review: true,
        isolated: false,
    });
    WorkflowSpec {
        name: "review-panel".into(),
        description: "Parallel specialist reviewers (security, correctness, simplicity) feeding one synthesis verdict".into(),
        steps,
    }
}

/// Three isolated worker candidates compete in parallel worktrees, then a read-only judge picks the winner.
fn best_of_n() -> WorkflowSpec {
    let candidates = [
        ("cand_a", "minimal diff and simplicity"),
        ("cand_b", "defensive edge-case coverage and reliability"),
        ("cand_c", "clean modular structure and testability"),
    ];
    let mut steps: Vec<WorkflowStep> = candidates
        .iter()
        .map(|(id, focus)| WorkflowStep {
            id: (*id).into(),
            role: "worker".into(),
            prompt_template: format!(
                "Implement the requested change independently in your isolated worktree, prioritizing {focus}. Run the relevant tests and report exact verification results.\n\nTask:\n{{task}}"
            ),
            depends_on: Vec::new(),
            worker: None,
            no_review: true,
            isolated: true,
        })
        .collect();
    steps.push(WorkflowStep {
        id: "judge".into(),
        role: "reviewer".into(),
        prompt_template: "Compare the three isolated candidate implementations below using their diffs, verification results, and adherence to the task. Pick the single best candidate branch to merge, explain why it beats the other two, and note any follow-up fixes needed. Do not edit files.\n\nTask:\n{task}\n\n{prev_outputs}\n\nEnd your response with a final line containing exactly `VERDICT: APPROVE` or `VERDICT: REJECT: <reason>`.".into(),
        depends_on: candidates.iter().map(|(id, _)| (*id).into()).collect(),
        worker: None,
        no_review: true,
        isolated: false,
    });
    WorkflowSpec {
        name: "best-of-n".into(),
        description: "Three isolated worktree candidates compete in parallel, then a read-only judge selects the winning branch".into(),
        steps,
    }
}

/// Distributes `council` seats (`a`/`b`/`c` and `vote_a`/`vote_b`/`vote_c`) across distinct
/// configured backends when the step has no explicit `worker` override.
pub fn resolve_council_step_worker(
    spec_name: &str,
    step: &WorkflowStep,
    config: &ProjectConfig,
) -> Option<CliKind> {
    if step.worker.is_some() {
        return step.worker;
    }
    if spec_name != "council" {
        return None;
    }
    let seat_idx = match step.id.as_str() {
        "a" | "vote_a" => 0,
        "b" | "vote_b" => 1,
        "c" | "vote_c" => 2,
        _ => return None,
    };
    let mut pool: Vec<CliKind> = Vec::new();
    let mut push_unique = |kind: CliKind| {
        if !pool.contains(&kind) {
            pool.push(kind);
        }
    };
    push_unique(config.resolve_role("planner").0);
    push_unique(config.defaults.worker);
    if let Some(reviewer) = config.defaults.reviewer {
        push_unique(reviewer);
    }
    for raw in &config.defaults.fallback_workers {
        if let Ok(kind) = raw.parse::<CliKind>() {
            push_unique(kind);
        }
    }
    let mut role_workers: Vec<(String, CliKind)> = config
        .roles
        .iter()
        .filter_map(|(name, cfg)| cfg.worker.map(|w| (name.clone(), w)))
        .collect();
    role_workers.sort_by(|a, b| a.0.cmp(&b.0));
    for (_, kind) in role_workers {
        push_unique(kind);
    }
    if pool.len() <= 1 {
        return None;
    }
    Some(pool[seat_idx % pool.len()])
}

/// Returns built-in workflow presets.
pub fn builtin_workflows() -> Vec<WorkflowSpec> {
    vec![
        WorkflowSpec {
            name: "egm".to_owned(),
            description:
                "Elephant-Goldfish Model: read-only spec -> stateless Goldfish review -> shared worktree build -> final review"
                    .to_owned(),
            steps: vec![
                WorkflowStep {
                    id: "spec".to_owned(),
                    role: "planner".to_owned(),
                    prompt_template: "Acting as the Elephant architect, explore the codebase in read-only mode and produce a rigorous technical specification and concrete step-by-step plan (files, symbols, edge cases, verification) for:\n{task}".to_owned(),
                    depends_on: Vec::new(),
                    worker: None,
                    no_review: true,
                    isolated: false,
                },
                WorkflowStep {
                    id: "goldfish_review".to_owned(),
                    role: "reviewer".to_owned(),
                    prompt_template: "Acting as a fresh stateless Goldfish auditor with no conversation bias, stress-test this specification against the repository files for unstated assumptions, missing edge cases, or over-engineering.\n\nOriginal request: {task}\n\nSpecification:\n{dep.spec}\n\nEnd your response with a final line containing exactly `VERDICT: APPROVE` or `VERDICT: REJECT: <reason>`.".to_owned(),
                    depends_on: vec!["spec".to_owned()],
                    worker: None,
                    no_review: true,
                    isolated: false,
                },
                WorkflowStep {
                    id: "implement".to_owned(),
                    role: "worker".to_owned(),
                    prompt_template: "Implement the requested task cleanly inside this session's worktree and verify all changes.\n\nOriginal request: {task}\n\nSpecification:\n{dep.spec}\n\nGoldfish audit notes:\n{dep.goldfish_review}".to_owned(),
                    depends_on: vec!["spec".to_owned(), "goldfish_review".to_owned()],
                    worker: None,
                    no_review: true,
                    isolated: false,
                },
                WorkflowStep {
                    id: "final_review".to_owned(),
                    role: "reviewer".to_owned(),
                    prompt_template: "Perform a fresh final code & regression review of the implemented changes before the user merges the session branch.\n\nOriginal request: {task}\n\nImplementation report:\n{dep.implement}\n\nEnd your response with a final line containing exactly `VERDICT: APPROVE` or `VERDICT: REJECT: <reason>`.".to_owned(),
                    depends_on: vec!["implement".to_owned()],
                    worker: None,
                    no_review: true,
                    isolated: false,
                },
            ],
        },
        WorkflowSpec {
            name: "plan-build".to_owned(),
            description: "Sequential 3-stage pipeline: planner -> worker -> reviewer".to_owned(),
            steps: vec![
                WorkflowStep {
                    id: "plan".to_owned(),
                    role: "planner".to_owned(),
                    prompt_template: "Create an actionable implementation plan (exact files, symbols, tests) for:\n{task}".to_owned(),
                    depends_on: Vec::new(),
                    worker: None,
                    no_review: true,
                    isolated: false,
                },
                WorkflowStep {
                    id: "build".to_owned(),
                    role: "worker".to_owned(),
                    prompt_template: "Execute this plan and verify with tests.\n\nTask: {task}\n\nPlan:\n{dep.plan}".to_owned(),
                    depends_on: vec!["plan".to_owned()],
                    worker: None,
                    no_review: true,
                    isolated: false,
                },
                WorkflowStep {
                    id: "review".to_owned(),
                    role: "reviewer".to_owned(),
                    prompt_template: "Review the diff and test output for regressions.\n\nTask: {task}\n\nBuild summary:\n{dep.build}\n\nEnd your response with a final line containing exactly `VERDICT: APPROVE` or `VERDICT: REJECT: <reason>`.".to_owned(),
                    depends_on: vec!["build".to_owned()],
                    worker: None,
                    no_review: true,
                    isolated: false,
                },
            ],
        },
        council(),
        review_panel(),
        best_of_n(),
    ]
}

/// Validates workflow name, step IDs, roles, dependencies, and acyclicity.
pub fn validate_workflow(spec: &WorkflowSpec) -> Result<(), WorkflowError> {
    validate_role_name(&spec.name).map_err(|_| WorkflowError::InvalidName(spec.name.clone()))?;
    if spec.steps.is_empty() {
        return Err(WorkflowError::InvalidStep(
            "workflow must define at least one step".to_owned(),
        ));
    }

    let mut seen_ids = HashSet::new();
    for step in &spec.steps {
        validate_role_name(&step.id)
            .map_err(|_| WorkflowError::InvalidStep(format!("invalid step id '{}'", step.id)))?;
        validate_role_name(&step.role).map_err(|_| {
            WorkflowError::InvalidStep(format!(
                "step '{}' has invalid role '{}'",
                step.id, step.role
            ))
        })?;
        if step.prompt_template.trim().is_empty() {
            return Err(WorkflowError::InvalidStep(format!(
                "step '{}' prompt_template cannot be empty",
                step.id
            )));
        }
        if !seen_ids.insert(step.id.clone()) {
            return Err(WorkflowError::InvalidStep(format!(
                "duplicate step id '{}'",
                step.id
            )));
        }
    }

    for step in &spec.steps {
        for dep in &step.depends_on {
            if !seen_ids.contains(dep) {
                return Err(WorkflowError::UnknownDependency {
                    step: step.id.clone(),
                    dep: dep.clone(),
                });
            }
        }
    }

    let _ = topological_waves(&spec.steps)?;
    Ok(())
}

/// Groups workflow steps into parallel execution waves via Kahn's topological sort.
pub fn topological_waves(steps: &[WorkflowStep]) -> Result<Vec<Vec<&WorkflowStep>>, WorkflowError> {
    let mut step_map: HashMap<&str, &WorkflowStep> = HashMap::new();
    let mut indegree: HashMap<&str, usize> = HashMap::new();
    let mut dependents: HashMap<&str, Vec<&str>> = HashMap::new();

    for step in steps {
        if step_map.insert(step.id.as_str(), step).is_some() {
            return Err(WorkflowError::InvalidStep(format!(
                "duplicate step id '{}'",
                step.id
            )));
        }
        indegree.insert(step.id.as_str(), 0);
    }

    for step in steps {
        let mut unique_deps = HashSet::new();
        for dep in &step.depends_on {
            let dep_key = dep.as_str();
            if !step_map.contains_key(dep_key) {
                return Err(WorkflowError::UnknownDependency {
                    step: step.id.clone(),
                    dep: dep.clone(),
                });
            }
            if dep_key == step.id.as_str() {
                return Err(WorkflowError::CycleDetected);
            }
            if unique_deps.insert(dep_key) {
                *indegree.entry(step.id.as_str()).or_insert(0) += 1;
                dependents
                    .entry(dep_key)
                    .or_default()
                    .push(step.id.as_str());
            }
        }
    }

    let mut ready: Vec<&str> = steps
        .iter()
        .filter(|s| indegree.get(s.id.as_str()).copied().unwrap_or(0) == 0)
        .map(|s| s.id.as_str())
        .collect();

    let mut scheduled = 0usize;
    let mut waves = Vec::new();
    while !ready.is_empty() {
        let mut wave_steps = Vec::with_capacity(ready.len());
        let mut next_ready = Vec::new();
        for id in ready {
            if let Some(&step) = step_map.get(id) {
                wave_steps.push(step);
                scheduled += 1;
            }
            if let Some(children) = dependents.get(id) {
                for &child_id in children {
                    if let Some(deg) = indegree.get_mut(child_id) {
                        *deg = deg.saturating_sub(1);
                        if *deg == 0 {
                            next_ready.push(child_id);
                        }
                    }
                }
            }
        }
        waves.push(wave_steps);
        ready = next_ready;
    }

    if scheduled != steps.len() {
        return Err(WorkflowError::CycleDetected);
    }
    Ok(waves)
}

fn summarize_spec(spec: &WorkflowSpec, source: &str, path: Option<PathBuf>) -> WorkflowSummary {
    WorkflowSummary {
        name: spec.name.clone(),
        description: spec.description.clone(),
        source: source.to_owned(),
        path,
        steps: spec
            .steps
            .iter()
            .map(|s| format!("{} ({})", s.id, s.role))
            .collect(),
    }
}

fn collect_workflows_from_dir(
    dir: &Path,
    source: &str,
    out: &mut BTreeMap<String, (WorkflowSpec, WorkflowSummary)>,
) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|s| s.to_str()) != Some("toml") || !path.is_file() {
            continue;
        }
        let Ok(raw) = fs::read_to_string(&path) else {
            continue;
        };
        let Ok(spec) = toml::from_str::<WorkflowSpec>(&raw) else {
            continue;
        };
        if validate_workflow(&spec).is_err() {
            continue;
        }
        let key = spec.name.to_ascii_lowercase();
        let summary = summarize_spec(&spec, source, Some(path));
        out.insert(key, (spec, summary));
    }
}

fn collect_all_workflows_with(
    project_root: &Path,
    user_home: Option<&Path>,
) -> BTreeMap<String, (WorkflowSpec, WorkflowSummary)> {
    let mut map = BTreeMap::new();
    for spec in builtin_workflows() {
        let key = spec.name.to_ascii_lowercase();
        let summary = summarize_spec(&spec, "built-in", None);
        map.insert(key, (spec, summary));
    }
    if let Some(home) = user_home {
        collect_workflows_from_dir(&home.join(".dingo").join("workflows"), "global", &mut map);
    }
    collect_workflows_from_dir(
        &project_root.join(".dingo").join("workflows"),
        "project",
        &mut map,
    );
    map
}

/// Returns the visible definitions and their summaries in a single directory scan.
pub fn workflow_catalog(
    project_root: &Path,
) -> impl Iterator<Item = (WorkflowSpec, WorkflowSummary)> {
    collect_all_workflows_with(project_root, user_home_dir().as_deref()).into_values()
}

/// Discovers workflows visible to `project_root` (built-in < `$HOME/.dingo/workflows` < `.dingo/workflows`).
pub fn discover_workflows(project_root: &Path) -> Vec<WorkflowSummary> {
    let home = user_home_dir();
    discover_workflows_with(project_root, home.as_deref())
}

/// Same as [`discover_workflows`] with an explicit home directory for deterministic tests.
pub fn discover_workflows_with(
    project_root: &Path,
    user_home: Option<&Path>,
) -> Vec<WorkflowSummary> {
    collect_all_workflows_with(project_root, user_home)
        .into_values()
        .map(|(_, summary)| summary)
        .collect()
}

/// Loads one workflow specification by name (project > global > built-in, case-insensitive).
pub fn load_workflow(project_root: &Path, name: &str) -> Option<WorkflowSpec> {
    let home = user_home_dir();
    load_workflow_with(project_root, home.as_deref(), name)
}

/// Same as [`load_workflow`] with an explicit home directory for deterministic tests.
pub fn load_workflow_with(
    project_root: &Path,
    user_home: Option<&Path>,
    name: &str,
) -> Option<WorkflowSpec> {
    let needle = name.trim().to_ascii_lowercase();
    if needle.is_empty() {
        return None;
    }
    collect_all_workflows_with(project_root, user_home)
        .remove(&needle)
        .map(|(spec, _)| spec)
}

/// Validates and saves a workflow TOML into `<project_dir>/.dingo/workflows/<name>.toml`
/// or `$HOME/.dingo/workflows/<name>.toml` when `global == true`.
pub fn create_workflow(
    project_dir: &Path,
    global: bool,
    spec: &WorkflowSpec,
) -> Result<PathBuf, WorkflowError> {
    let home = user_home_dir();
    create_workflow_with(project_dir, home.as_deref(), global, spec)
}

/// Same as [`create_workflow`] with an explicit home directory for deterministic tests.
pub fn create_workflow_with(
    project_dir: &Path,
    user_home: Option<&Path>,
    global: bool,
    spec: &WorkflowSpec,
) -> Result<PathBuf, WorkflowError> {
    validate_workflow(spec)?;
    let valid_name = validate_role_name(&spec.name)
        .map_err(|_| WorkflowError::InvalidName(spec.name.clone()))?;
    let workflows_dir = if global {
        user_home
            .ok_or(WorkflowError::MissingHomeDir)?
            .join(".dingo")
            .join("workflows")
    } else {
        project_dir.join(".dingo").join("workflows")
    };
    let path = workflows_dir.join(format!("{valid_name}.toml"));
    if !global {
        versions::reject_symlink_ancestors(project_dir, &path)
            .map_err(|err| WorkflowError::InvalidStep(err.to_string()))?;
    }
    if fs::symlink_metadata(&path)
        .map(|meta| meta.file_type().is_symlink())
        .unwrap_or(false)
    {
        return Err(WorkflowError::InvalidStep(format!(
            "refusing to overwrite symlinked workflow '{}'",
            path.display()
        )));
    }
    let toml_body = toml::to_string_pretty(spec)?;
    versions::write_atomic(&path, &toml_body)?;
    Ok(path)
}

/// Formats discovered workflows into a concise bulleted list for system instructions.
pub fn format_workflows_catalog(workflows: &[WorkflowSummary], limit: usize) -> String {
    let mut lines = Vec::new();
    for wf in workflows.iter().take(limit) {
        lines.push(format!(
            "- `{}` [{}] ({}): {}",
            wf.name,
            wf.source,
            wf.steps.join(" -> "),
            wf.description
        ));
    }
    lines.join("\n")
}

/// Returns true when a workflow step acts as a read-only review gate.
pub fn is_review_step(step: &WorkflowStep) -> bool {
    step.role.eq_ignore_ascii_case("reviewer")
}

/// Parses a reviewer step's verdict, handling `VERDICT: APPROVE` / `APPROVED` and `VERDICT: REJECT` / `REJECTED`.
pub fn parse_workflow_review_verdict(output: &str) -> ReviewVerdict {
    for raw_line in output.lines().rev() {
        let cleaned = raw_line
            .trim()
            .trim_matches(|c: char| matches!(c, '*' | '`' | '_' | '>' | ' ' | '\t'));
        let upper = cleaned.to_ascii_uppercase();

        if upper == "VERDICT: APPROVED"
            || upper.starts_with("VERDICT: APPROVED ")
            || upper.starts_with("VERDICT: APPROVED:")
            || upper.starts_with("VERDICT: APPROVE:")
        {
            return ReviewVerdict::Approve;
        }
        if upper == "VERDICT: APPROVE" || upper.starts_with("VERDICT: APPROVE ") {
            return parse_review_verdict(cleaned);
        }
        if upper == "VERDICT: REJECTED"
            || upper.starts_with("VERDICT: REJECTED:")
            || upper.starts_with("VERDICT: REJECTED ")
            || upper.starts_with("VERDICT: REJECTED-")
        {
            let suffix = cleaned["VERDICT: REJECTED".len()..]
                .trim_start_matches([':', '-', ' ', '\t'])
                .trim();
            let reason = if suffix.is_empty() {
                "reviewer rejected changes".to_owned()
            } else {
                suffix.to_owned()
            };
            return ReviewVerdict::Reject(reason);
        }
        if upper.starts_with("VERDICT: REJECT") {
            return parse_review_verdict(cleaned);
        }
    }
    parse_review_verdict(output)
}

fn truncate_dep_output(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_owned();
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    let omitted = text.len() - end;
    format!(
        "{}\n...[truncated {omitted} bytes; cap {max_bytes} bytes]...",
        &text[..end]
    )
}

fn panic_payload_to_string(payload: Box<dyn Any + Send>) -> String {
    if let Some(s) = payload.downcast_ref::<&str>() {
        (*s).to_owned()
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.clone()
    } else {
        "unknown panic".to_owned()
    }
}

#[derive(Debug, Clone)]
struct DepExecutionMeta {
    run_id: String,
    isolated: bool,
    worktree_path: Option<PathBuf>,
    branch_name: Option<String>,
    base_branch: Option<String>,
}

fn capture_worktree_diff_summary(dir: &Path, base_branch: Option<&str>) -> Option<String> {
    if !dir.exists() {
        return None;
    }
    let mut parts = Vec::new();
    if let Some(base) = base_branch.map(str::trim).filter(|b| !b.is_empty()) {
        if let Ok(out) = Command::new("git")
            .args(["diff", "--stat", &format!("{base}...HEAD")])
            .current_dir(dir)
            .output()
        {
            if out.status.success() {
                let text = String::from_utf8_lossy(&out.stdout).trim().to_owned();
                if !text.is_empty() {
                    parts.push(text);
                }
            }
        }
    }
    if let Ok(out) = Command::new("git")
        .args(["status", "--short"])
        .current_dir(dir)
        .output()
    {
        if out.status.success() {
            let text = String::from_utf8_lossy(&out.stdout).trim().to_owned();
            if !text.is_empty() {
                parts.push(format!("working tree:\n{text}"));
            }
        }
    }
    if parts.is_empty() {
        None
    } else {
        Some(truncate_dep_output(
            &parts.join("\n"),
            MAX_ISOLATED_DIFF_BYTES,
        ))
    }
}

fn collect_isolated_dependency_context(
    step: &WorkflowStep,
    dep_meta: &HashMap<String, DepExecutionMeta>,
) -> Option<String> {
    if step.depends_on.len() < 2 {
        return None;
    }

    let first_meta = dep_meta.get(&step.depends_on[0]);
    let mut distinct_branches = HashSet::new();
    let mut distinct_worktrees = HashSet::new();
    let mut any_isolated = false;

    for dep_id in &step.depends_on {
        if let Some(meta) = dep_meta.get(dep_id) {
            if meta.isolated {
                any_isolated = true;
            }
            if let Some(ref b) = meta.branch_name {
                distinct_branches.insert(b.as_str());
            }
            if let Some(ref wt) = meta.worktree_path {
                distinct_worktrees.insert(wt.as_path());
            }
        }
    }

    if !(any_isolated && (distinct_branches.len() > 1 || distinct_worktrees.len() > 1)) {
        return None;
    }

    let mut note = String::new();
    let _ = writeln!(
        note,
        "\n\nUpstream parallel branch/worktree context (this step inherits `{}`'s worktree as parent; inspect or merge other isolated upstream branches if needed):",
        step.depends_on[0]
    );
    for (idx, dep_id) in step.depends_on.iter().enumerate() {
        if let Some(meta) = dep_meta.get(dep_id) {
            let role_tag = if idx == 0 {
                "primary parent"
            } else if first_meta
                .and_then(|f| f.branch_name.as_deref())
                .zip(meta.branch_name.as_deref())
                .is_some_and(|(a, b)| a == b)
            {
                "shared branch"
            } else {
                "isolated sibling"
            };
            let branch_label = meta.branch_name.as_deref().unwrap_or("(no branch)");
            let wt_label = meta
                .worktree_path
                .as_deref()
                .map(|p| p.display().to_string())
                .unwrap_or_else(|| "(no worktree)".to_owned());
            let _ = writeln!(
                note,
                "- `{dep_id}` [{role_tag}] (run `{}`, branch `{branch_label}`, worktree `{wt_label}`)",
                meta.run_id
            );
            if idx > 0 {
                if let Some(wt) = meta.worktree_path.as_deref() {
                    if let Some(diff_summary) =
                        capture_worktree_diff_summary(wt, meta.base_branch.as_deref())
                    {
                        let _ = writeln!(note, "  Changes:\n{diff_summary}");
                    }
                }
            }
        }
    }
    Some(note)
}

/// Expands `{task}`, `{dep.<step_id>}`, and `{prev_outputs}` in a workflow step prompt,
/// bounding each dependency output to [`MAX_DEP_OUTPUT_BYTES`].
pub fn render_step_prompt(template: &str, task: &str, dep_outputs: &[(String, String)]) -> String {
    let mut out = template.replace("{task}", task);
    let had_dep_placeholder = out.contains("{prev_outputs}") || out.contains("{dep.");

    let bounded_deps: Vec<(String, String)> = dep_outputs
        .iter()
        .map(|(dep_id, text)| {
            (
                dep_id.clone(),
                truncate_dep_output(text, MAX_DEP_OUTPUT_BYTES),
            )
        })
        .collect();

    for (dep_id, text) in &bounded_deps {
        out = out.replace(&format!("{{dep.{dep_id}}}"), text);
    }

    let combined_prev = bounded_deps
        .iter()
        .map(|(id, text)| format!("### {id}\n{text}"))
        .collect::<Vec<_>>()
        .join("\n\n");

    if out.contains("{prev_outputs}") {
        out = out.replace("{prev_outputs}", &combined_prev);
    } else if !had_dep_placeholder && !combined_prev.is_empty() {
        out.push_str("\n\nPrevious step outputs:\n");
        out.push_str(&combined_prev);
    }
    out
}

/// Executes a workflow DAG wave-by-wave using a pluggable per-step runner closure.
pub fn execute_workflow_with_runner<F>(
    spec: &WorkflowSpec,
    task: &str,
    root_parent_run_id: Option<String>,
    runner: &F,
) -> Result<WorkflowRunResult, WorkflowError>
where
    F: Fn(&WorkflowStep, String, Option<String>) -> Result<RunRecord, String> + Sync,
{
    execute_workflow_with_runner_cancellable(spec, task, root_parent_run_id, None, runner)
}

/// Per-step lifecycle callback payload emitted while a workflow executes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorkflowStepEvent {
    Started {
        step_id: String,
        started_at_ms: i64,
    },
    Finished {
        step_id: String,
        run_id: Option<String>,
        status: String,
        finished_at_ms: i64,
        error: Option<String>,
    },
}

/// Computes topological wave assignments and initial step descriptors for tracking a workflow run.
pub fn planned_workflow_steps(spec: &WorkflowSpec) -> Result<Vec<NewWorkflowStep>, WorkflowError> {
    validate_workflow(spec)?;
    let waves = topological_waves(&spec.steps)?;
    let mut planned = Vec::with_capacity(spec.steps.len());
    let mut ord = 0usize;
    for (wave_idx, wave) in waves.into_iter().enumerate() {
        for step in wave {
            planned.push(NewWorkflowStep {
                step_id: step.id.clone(),
                role: step.role.clone(),
                depends_on: step.depends_on.clone(),
                wave: wave_idx,
                ord,
            });
            ord += 1;
        }
    }
    Ok(planned)
}

/// Executes a workflow DAG wave-by-wave with optional cancellation support.
pub fn execute_workflow_with_runner_cancellable<F>(
    spec: &WorkflowSpec,
    task: &str,
    root_parent_run_id: Option<String>,
    cancel_flag: Option<Arc<AtomicBool>>,
    runner: &F,
) -> Result<WorkflowRunResult, WorkflowError>
where
    F: Fn(&WorkflowStep, String, Option<String>) -> Result<RunRecord, String> + Sync,
{
    execute_workflow_with_hooks(spec, task, root_parent_run_id, cancel_flag, runner, &|_| {})
}

/// Executes a workflow DAG wave-by-wave while emitting per-step start/finish lifecycle events.
pub fn execute_workflow_with_hooks<F, H>(
    spec: &WorkflowSpec,
    task: &str,
    root_parent_run_id: Option<String>,
    cancel_flag: Option<Arc<AtomicBool>>,
    runner: &F,
    on_step_event: &H,
) -> Result<WorkflowRunResult, WorkflowError>
where
    F: Fn(&WorkflowStep, String, Option<String>) -> Result<RunRecord, String> + Sync,
    H: Fn(WorkflowStepEvent) + Sync,
{
    validate_workflow(spec)?;
    let waves = topological_waves(&spec.steps)?;

    let mut dep_outputs_map: HashMap<String, String> = HashMap::new();
    let mut dep_run_ids: HashMap<String, String> = HashMap::new();
    let mut dep_meta: HashMap<String, DepExecutionMeta> = HashMap::new();
    let mut outcomes = Vec::new();

    for wave in waves {
        if cancel_flag
            .as_ref()
            .is_some_and(|f| f.load(Ordering::Relaxed))
        {
            return Err(WorkflowError::Cancelled);
        }

        let is_parallel_wave = wave.len() > 1;
        let prepared: Vec<(WorkflowStep, String, Option<String>)> = wave
            .iter()
            .map(|&step| {
                let mut effective_step = step.clone();
                if is_parallel_wave {
                    effective_step.isolated = true;
                }

                let deps: Vec<(String, String)> = effective_step
                    .depends_on
                    .iter()
                    .map(|dep_id| {
                        let txt = dep_outputs_map
                            .get(dep_id)
                            .cloned()
                            .unwrap_or_else(|| "(no output)".to_owned());
                        (dep_id.clone(), txt)
                    })
                    .collect();
                let mut rendered = render_step_prompt(&effective_step.prompt_template, task, &deps);
                if let Some(isolated_note) =
                    collect_isolated_dependency_context(&effective_step, &dep_meta)
                {
                    rendered.push_str(&isolated_note);
                }
                if is_review_step(&effective_step)
                    && !rendered.to_ascii_uppercase().contains("VERDICT:")
                {
                    rendered.push_str(
                        "\n\nEnd your response with a final line containing exactly `VERDICT: APPROVE` or `VERDICT: REJECT: <reason>`.",
                    );
                }

                let step_parent = effective_step
                    .depends_on
                    .first()
                    .and_then(|first_dep| dep_run_ids.get(first_dep))
                    .cloned()
                    .or_else(|| root_parent_run_id.clone());
                (effective_step, rendered, step_parent)
            })
            .collect();

        enum WaveStepExecution {
            Finished(WorkflowStep, Box<Result<RunRecord, String>>),
            Panicked(WorkflowStep, String),
        }

        let step_results: Vec<WaveStepExecution> = if prepared.len() > 1 {
            thread::scope(|scope| {
                let handles: Vec<_> = prepared
                    .into_iter()
                    .map(|(step, prompt, parent)| {
                        let step_for_thread = step.clone();
                        let handle = scope.spawn(move || {
                            on_step_event(WorkflowStepEvent::Started {
                                step_id: step_for_thread.id.clone(),
                                started_at_ms: now_ms(),
                            });
                            runner(&step_for_thread, prompt, parent)
                        });
                        (step, handle)
                    })
                    .collect();
                handles
                    .into_iter()
                    .map(|(step, h)| match h.join() {
                        Ok(res) => WaveStepExecution::Finished(step, Box::new(res)),
                        Err(payload) => {
                            WaveStepExecution::Panicked(step, panic_payload_to_string(payload))
                        }
                    })
                    .collect()
            })
        } else {
            prepared
                .into_iter()
                .map(|(step, prompt, parent)| {
                    on_step_event(WorkflowStepEvent::Started {
                        step_id: step.id.clone(),
                        started_at_ms: now_ms(),
                    });
                    let res = runner(&step, prompt, parent);
                    WaveStepExecution::Finished(step, Box::new(res))
                })
                .collect()
        };

        let mut wave_failed = false;
        let mut wave_cancelled = false;
        let mut first_panic: Option<(String, String)> = None;

        for exec in step_results {
            match exec {
                WaveStepExecution::Panicked(step, panic_msg) => {
                    let message = format!("workflow step worker thread panicked: {panic_msg}");
                    on_step_event(WorkflowStepEvent::Finished {
                        step_id: step.id.clone(),
                        run_id: None,
                        status: "failed".to_owned(),
                        finished_at_ms: now_ms(),
                        error: Some(message.clone()),
                    });
                    if first_panic.is_none() {
                        first_panic = Some((step.id.clone(), message));
                    }
                    wave_failed = true;
                }
                WaveStepExecution::Finished(step, boxed) => match *boxed {
                    Ok(record) => {
                        let text_output = record
                            .summary
                            .clone()
                            .or_else(|| record.error.clone())
                            .unwrap_or_default();
                        dep_outputs_map.insert(step.id.clone(), text_output.clone());
                        dep_run_ids.insert(step.id.clone(), record.id.clone());
                        dep_meta.insert(
                            step.id.clone(),
                            DepExecutionMeta {
                                run_id: record.id.clone(),
                                isolated: step.isolated,
                                worktree_path: record.worktree_path.clone(),
                                branch_name: record.branch_name.clone(),
                                base_branch: record.base_branch.clone(),
                            },
                        );

                        if record.status == RunStatus::Cancelled {
                            wave_cancelled = true;
                            let callsign = record.display_name();
                            let err = record
                                .error
                                .or_else(|| Some("cancelled by user".to_owned()));
                            on_step_event(WorkflowStepEvent::Finished {
                                step_id: step.id.clone(),
                                run_id: Some(record.id.clone()),
                                status: "cancelled".to_owned(),
                                finished_at_ms: now_ms(),
                                error: err.clone(),
                            });
                            outcomes.push(WorkflowStepOutcome {
                                step_id: step.id.clone(),
                                role: step.role.clone(),
                                callsign,
                                run_id: record.id,
                                status: RunStatus::Cancelled,
                                summary: record.summary,
                                error: err,
                            });
                            continue;
                        }

                        let callsign = record.display_name();
                        let mut final_status = record.status;
                        let mut final_error = record.error;

                        if final_status == RunStatus::Failed {
                            wave_failed = true;
                        } else if is_review_step(&step) {
                            if let ReviewVerdict::Reject(reason) =
                                parse_workflow_review_verdict(&text_output)
                            {
                                final_status = RunStatus::Failed;
                                final_error = Some(format!("review rejected: {reason}"));
                                wave_failed = true;
                            }
                        }

                        on_step_event(WorkflowStepEvent::Finished {
                            step_id: step.id.clone(),
                            run_id: Some(record.id.clone()),
                            status: final_status.as_str().to_owned(),
                            finished_at_ms: now_ms(),
                            error: final_error.clone(),
                        });
                        outcomes.push(WorkflowStepOutcome {
                            step_id: step.id.clone(),
                            role: step.role.clone(),
                            callsign,
                            run_id: record.id,
                            status: final_status,
                            summary: record.summary,
                            error: final_error,
                        });
                    }
                    Err(err) => {
                        wave_failed = true;
                        on_step_event(WorkflowStepEvent::Finished {
                            step_id: step.id.clone(),
                            run_id: None,
                            status: "failed".to_owned(),
                            finished_at_ms: now_ms(),
                            error: Some(err.clone()),
                        });
                        outcomes.push(WorkflowStepOutcome {
                            step_id: step.id.clone(),
                            role: step.role.clone(),
                            run_id: String::new(),
                            callsign: step.id.clone(),
                            status: RunStatus::Failed,
                            summary: None,
                            error: Some(err),
                        });
                    }
                },
            }
        }

        if let Some((step_id, message)) = first_panic {
            return Err(WorkflowError::StepFailed {
                step: step_id,
                message,
            });
        }

        if wave_cancelled
            || cancel_flag
                .as_ref()
                .is_some_and(|f| f.load(Ordering::Relaxed))
        {
            return Err(WorkflowError::Cancelled);
        }

        if wave_failed {
            return Ok(WorkflowRunResult {
                workflow_name: spec.name.clone(),
                steps: outcomes,
                succeeded: false,
            });
        }
    }

    Ok(WorkflowRunResult {
        workflow_name: spec.name.clone(),
        steps: outcomes,
        succeeded: true,
    })
}

#[allow(clippy::too_many_arguments)]
fn build_workflow_step_run_options(
    project_root: &Path,
    data_dir: &Path,
    config: &ProjectConfig,
    policy: &PermissionPolicy,
    step: &WorkflowStep,
    prompt: String,
    step_parent: Option<String>,
    cancel_flag: Option<Arc<AtomicBool>>,
) -> (RunOptions, Option<String>, Option<Box<dyn CliAdapter>>) {
    let (mut active_worker, mut active_model) =
        config.resolve_role_with_file(project_root, &step.role);
    if let Some(override_w) = step.worker {
        if override_w != active_worker {
            active_model = None;
        }
        active_worker = override_w;
    }

    let review_step = is_review_step(step);
    let mut step_policy = policy.clone();
    if review_step {
        step_policy.mode = PermissionMode::ReadOnly;
    }

    let (rev_worker, rev_model) = config.resolve_role("reviewer");
    let skip_nested_review = review_step || step.no_review;
    let reviewer_adapter = if skip_nested_review {
        None
    } else {
        config.defaults.reviewer.map(|_| {
            adapter_for_with_model_effort(
                rev_worker,
                rev_model.as_deref(),
                config.resolve_effort("reviewer"),
            )
        })
    };

    let options = RunOptions {
        project_root: project_root.to_path_buf(),
        data_dir: data_dir.to_path_buf(),
        parent_run_id: step_parent,
        role_name: step.role.clone(),
        prompt,
        worker: active_worker,
        reviewer: if skip_nested_review {
            None
        } else {
            config.defaults.reviewer.map(|_| rev_worker)
        },
        merge_policy: MergePolicy::ManualApproval,
        isolated_worktree: step.isolated,
        max_retries: if review_step {
            0
        } else {
            config.defaults.max_retries
        },
        max_tool_calls: config.defaults.max_tool_calls,
        verify_commands: if review_step {
            Vec::new()
        } else {
            config.verify.commands.clone()
        },
        role_instructions: load_role_instructions(project_root, &step.role)
            .or_else(|| load_role_instructions(project_root, "worker")),
        reviewer_instructions: load_role_instructions(project_root, "reviewer"),
        cancel_flag,
        permission_policy: step_policy,
        approval_handler: None,
    };

    (options, active_model, reviewer_adapter)
}

/// Executes a workflow DAG directly in-process against `data_dir/state.db` (non-daemon path).
pub fn execute_workflow_direct(
    project_root: &Path,
    data_dir: &Path,
    workflow_name: &str,
    task: &str,
    parent_run_id: Option<String>,
) -> Result<WorkflowRunResult, WorkflowError> {
    execute_workflow_direct_cancellable(
        project_root,
        data_dir,
        workflow_name,
        task,
        parent_run_id,
        None,
    )
}

/// Executes a workflow DAG directly in-process against `data_dir/state.db` with optional cancellation support.
pub fn execute_workflow_direct_cancellable(
    project_root: &Path,
    data_dir: &Path,
    workflow_name: &str,
    task: &str,
    parent_run_id: Option<String>,
    cancel_flag: Option<Arc<AtomicBool>>,
) -> Result<WorkflowRunResult, WorkflowError> {
    let spec = load_workflow(project_root, workflow_name)
        .ok_or_else(|| WorkflowError::NotFound(workflow_name.to_owned()))?;
    let config = ProjectConfig::load_from_dir(project_root)
        .map_err(|e| WorkflowError::ExecutionFailed(e.to_string()))?
        .unwrap_or_default();
    let policy = load_permission_policy(project_root);

    let step_cancel = cancel_flag.clone();
    execute_workflow_with_runner_cancellable(
        &spec,
        task,
        parent_run_id,
        cancel_flag,
        &|step, prompt, step_parent| {
            let store = SqliteStore::open(&data_dir.join("state.db")).map_err(|e| e.to_string())?;
            let mut effective_step = step.clone();
            effective_step.worker = resolve_council_step_worker(&spec.name, step, &config);
            let (mut options, active_model, reviewer_adapter) = build_workflow_step_run_options(
                project_root,
                data_dir,
                &config,
                &policy,
                &effective_step,
                prompt,
                step_parent,
                step_cancel.clone(),
            );
            if spec.name == "council" {
                options.permission_policy.mode = PermissionMode::ReadOnly;
                options.verify_commands.clear();
            }
            let worker_adapter = adapter_for_with_model_effort(
                options.worker,
                active_model.as_deref(),
                effort_for_role(&options.project_root, &options.role_name),
            );
            execute_run(
                &store,
                worker_adapter.as_ref(),
                reviewer_adapter.as_deref(),
                &options,
                &mut |_| {},
            )
            .map_err(|e| e.to_string())
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::env;
    use std::sync::Mutex;
    use uuid::Uuid;

    struct TempDirGuard(PathBuf);

    impl TempDirGuard {
        fn new(prefix: &str) -> Self {
            let dir = env::temp_dir().join(format!("{prefix}-{}", Uuid::new_v4()));
            fs::create_dir_all(&dir).expect("create temp dir");
            Self(dir)
        }
    }

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn builtin_workflows_validate_and_form_waves() {
        let builtins = builtin_workflows();
        let council = builtins.iter().find(|w| w.name == "council").unwrap();
        let waves = topological_waves(&council.steps).unwrap();
        assert_eq!(
            waves.iter().map(Vec::len).collect::<Vec<_>>(),
            vec![3, 3, 1]
        );
        for vote in &waves[1] {
            assert_eq!(vote.depends_on.len(), 2);
            assert!(!vote
                .depends_on
                .contains(&vote.id.trim_start_matches("vote_").to_owned()));
        }
        for spec in &builtins {
            validate_workflow(spec).expect("valid builtin");
        }
        let egm = &builtins[0];
        assert_eq!(egm.name, "egm");
        let egm_waves = topological_waves(&egm.steps).expect("egm waves");
        assert_eq!(egm_waves.len(), 4);

        let pb = &builtins[1];
        assert_eq!(pb.name, "plan-build");
        let pb_waves = topological_waves(&pb.steps).expect("plan-build waves");
        assert_eq!(pb_waves.len(), 3);

        // Parallel fan-out wave check (two goldfish reviewers in wave 2).
        let fanout = WorkflowSpec {
            name: "parallel-egm".to_owned(),
            description: "Two parallel reviewers".to_owned(),
            steps: vec![
                WorkflowStep {
                    id: "spec".to_owned(),
                    role: "planner".to_owned(),
                    prompt_template: "{task}".to_owned(),
                    depends_on: vec![],
                    worker: None,
                    no_review: true,
                    isolated: false,
                },
                WorkflowStep {
                    id: "sec_audit".to_owned(),
                    role: "reviewer".to_owned(),
                    prompt_template: "{dep.spec}".to_owned(),
                    depends_on: vec!["spec".to_owned()],
                    worker: None,
                    no_review: true,
                    isolated: false,
                },
                WorkflowStep {
                    id: "edge_audit".to_owned(),
                    role: "reviewer".to_owned(),
                    prompt_template: "{dep.spec}".to_owned(),
                    depends_on: vec!["spec".to_owned()],
                    worker: None,
                    no_review: true,
                    isolated: false,
                },
                WorkflowStep {
                    id: "build".to_owned(),
                    role: "worker".to_owned(),
                    prompt_template: "{prev_outputs}".to_owned(),
                    depends_on: vec!["sec_audit".to_owned(), "edge_audit".to_owned()],
                    worker: None,
                    no_review: true,
                    isolated: false,
                },
            ],
        };
        let waves = topological_waves(&fanout.steps).expect("fanout waves");
        assert_eq!(waves.len(), 3);
        assert_eq!(waves[1].len(), 2);
    }

    #[test]
    fn rejects_cycles_and_unknown_dependencies() {
        let cyclic = WorkflowSpec {
            name: "cycle".to_owned(),
            description: "bad".to_owned(),
            steps: vec![
                WorkflowStep {
                    id: "a".to_owned(),
                    role: "worker".to_owned(),
                    prompt_template: "a".to_owned(),
                    depends_on: vec!["b".to_owned()],
                    worker: None,
                    no_review: true,
                    isolated: false,
                },
                WorkflowStep {
                    id: "b".to_owned(),
                    role: "worker".to_owned(),
                    prompt_template: "b".to_owned(),
                    depends_on: vec!["a".to_owned()],
                    worker: None,
                    no_review: true,
                    isolated: false,
                },
            ],
        };
        assert!(matches!(
            validate_workflow(&cyclic),
            Err(WorkflowError::CycleDetected)
        ));

        let unknown = WorkflowSpec {
            name: "missing-dep".to_owned(),
            description: "bad".to_owned(),
            steps: vec![WorkflowStep {
                id: "a".to_owned(),
                role: "worker".to_owned(),
                prompt_template: "a".to_owned(),
                depends_on: vec!["nope".to_owned()],
                worker: None,
                no_review: true,
                isolated: false,
            }],
        };
        assert!(matches!(
            validate_workflow(&unknown),
            Err(WorkflowError::UnknownDependency { .. })
        ));
    }

    #[test]
    fn create_and_discover_workflows_respects_project_over_global_over_builtin() {
        let proj = TempDirGuard::new("dingo-wf-proj");
        let home = TempDirGuard::new("dingo-wf-home");

        let custom_global = WorkflowSpec {
            name: "egm".to_owned(),
            description: "Global EGM override".to_owned(),
            steps: vec![WorkflowStep {
                id: "only".to_owned(),
                role: "worker".to_owned(),
                prompt_template: "{task}".to_owned(),
                depends_on: vec![],
                worker: None,
                no_review: true,
                isolated: false,
            }],
        };
        create_workflow_with(&proj.0, Some(&home.0), true, &custom_global)
            .expect("create global override");

        let loaded_global =
            load_workflow_with(&proj.0, Some(&home.0), "egm").expect("load global override");
        assert_eq!(loaded_global.description, "Global EGM override");

        let custom_project = WorkflowSpec {
            name: "egm".to_owned(),
            description: "Project EGM override".to_owned(),
            ..custom_global
        };
        create_workflow_with(&proj.0, Some(&home.0), false, &custom_project)
            .expect("create project override");

        let discovered = discover_workflows_with(&proj.0, Some(&home.0));
        let egm_entry = discovered
            .iter()
            .find(|w| w.name == "egm")
            .expect("egm in catalog");
        assert_eq!(egm_entry.source, "project");
        assert_eq!(egm_entry.description, "Project EGM override");
        assert!(discovered.iter().any(|w| w.name == "plan-build"));
    }

    #[test]
    fn render_step_prompt_expands_task_and_dependencies() {
        let deps = vec![
            ("spec".to_owned(), "Design doc".to_owned()),
            ("audit".to_owned(), "No gaps".to_owned()),
        ];
        let explicit = render_step_prompt("Task={task} S={dep.spec}", "Auth", &deps);
        assert_eq!(explicit, "Task=Auth S=Design doc");

        let prev = render_step_prompt("Task={task}\n{prev_outputs}", "Auth", &deps);
        assert!(prev.contains("### spec\nDesign doc"));
        assert!(prev.contains("### audit\nNo gaps"));

        let implicit = render_step_prompt("Implement {task}", "Auth", &deps);
        assert!(implicit.contains("Previous step outputs:"));
        assert!(implicit.contains("### spec\nDesign doc"));
    }

    fn dummy_record(
        step: &WorkflowStep,
        prompt: String,
        parent: Option<String>,
        summary: String,
    ) -> RunRecord {
        RunRecord {
            routing: None,
            id: format!("run-{}", step.id),
            parent_run_id: parent,
            role_name: step.role.clone(),
            project_root: PathBuf::from("/tmp/p"),
            prompt,
            worker: CliKind::Claude,
            reviewer: None,
            status: RunStatus::Completed,
            merge_policy: MergePolicy::ManualApproval,
            input_tokens: 0,
            output_tokens: 0,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
            session_id: None,
            compacted_context: None,
            created_at_ms: 0,
            updated_at_ms: 0,
            summary: Some(summary),
            error: None,
            worktree_path: None,
            branch_name: None,
            base_branch: None,
            name: Some(format!("Call-{}", step.id)),
        }
    }

    #[test]
    fn restoring_template_changes_the_next_run_but_not_the_running_graph() {
        let project = TempDirGuard::new("workflow-snapshot");
        let data = TempDirGuard::new("workflow-history");
        let mut original = builtin_workflows().remove(1);
        original.name = "release-checks".into();
        create_workflow(&project.0, false, &original).unwrap();
        let before = workflow_detail(&project.0, &data.0, &original.name).unwrap();
        let mut edited = original.clone();
        edited.steps[2].depends_on.push("plan".into());
        edited.steps[2].prompt_template = "Check {dep.plan} and {dep.build}".into();
        let saved = save_workflow(&project.0, &data.0, &edited, &before.revision, false).unwrap();
        for active in [true, false] {
            let loaded = load_workflow(&project.0, &original.name).unwrap();
            let result =
                execute_workflow_with_runner(&loaded, "release", None, &|step, prompt, parent| {
                    if active && step.id == "plan" {
                        revert_workflow(
                            &project.0,
                            &data.0,
                            &original.name,
                            &saved.revision,
                            &saved.versions[0].id,
                        )
                        .map_err(|e| e.to_string())?;
                    }
                    if step.id == "review" {
                        assert!(prompt.contains("out-build"));
                        assert_eq!(prompt.contains("out-plan"), active);
                    }
                    let summary = format!("out-{}\nVERDICT: APPROVE", step.id);
                    Ok(dummy_record(step, prompt, parent, summary))
                })
                .unwrap();
            assert!(result.succeeded);
            assert_eq!(result.steps.len(), 3);
        }
    }

    #[test]
    fn execute_workflow_with_runner_passes_outputs_and_links_parents() {
        type RecordedCall = (String, String, Option<String>, bool);
        let spec = WorkflowSpec {
            name: "fan-pipe".to_owned(),
            description: "Plan -> 2 parallel audits -> build".to_owned(),
            steps: vec![
                WorkflowStep {
                    id: "plan".to_owned(),
                    role: "planner".to_owned(),
                    prompt_template: "Plan: {task}".to_owned(),
                    depends_on: vec![],
                    worker: None,
                    no_review: true,
                    isolated: false,
                },
                WorkflowStep {
                    id: "rev_a".to_owned(),
                    role: "reviewer".to_owned(),
                    prompt_template: "Audit A on {dep.plan}".to_owned(),
                    depends_on: vec!["plan".to_owned()],
                    worker: None,
                    no_review: true,
                    isolated: false,
                },
                WorkflowStep {
                    id: "rev_b".to_owned(),
                    role: "reviewer".to_owned(),
                    prompt_template: "Audit B on {dep.plan}".to_owned(),
                    depends_on: vec!["plan".to_owned()],
                    worker: None,
                    no_review: true,
                    isolated: false,
                },
                WorkflowStep {
                    id: "build".to_owned(),
                    role: "worker".to_owned(),
                    prompt_template: "Build with {dep.rev_a} + {dep.rev_b}".to_owned(),
                    depends_on: vec!["rev_a".to_owned(), "rev_b".to_owned()],
                    worker: None,
                    no_review: true,
                    isolated: false,
                },
            ],
        };

        let recorded_calls: Mutex<Vec<RecordedCall>> = Mutex::new(Vec::new());
        let res = execute_workflow_with_runner(
            &spec,
            "add cache",
            Some("root-orch".to_owned()),
            &|step, prompt, parent| {
                recorded_calls.lock().unwrap().push((
                    step.id.clone(),
                    prompt.clone(),
                    parent.clone(),
                    step.isolated,
                ));
                let summary = if is_review_step(step) {
                    format!("out-{}\nVERDICT: APPROVE", step.id)
                } else {
                    format!("out-{}", step.id)
                };
                Ok(dummy_record(step, prompt, parent, summary))
            },
        )
        .expect("workflow result");

        assert!(res.succeeded);
        assert_eq!(res.steps.len(), 4);

        let calls = recorded_calls.lock().unwrap();
        let plan = calls.iter().find(|c| c.0 == "plan").unwrap();
        assert!(!plan.3, "single-step wave should not force isolation");

        let rev_a = calls.iter().find(|c| c.0 == "rev_a").unwrap();
        let rev_b = calls.iter().find(|c| c.0 == "rev_b").unwrap();
        assert_eq!(rev_a.2.as_deref(), Some("run-plan"));
        assert!(rev_a.1.contains("out-plan"));
        assert!(rev_a.3, "parallel wave step must be marked isolated");
        assert!(rev_b.3, "parallel wave step must be marked isolated");

        let build = calls.iter().find(|c| c.0 == "build").unwrap();
        assert_eq!(
            build.2.as_deref(),
            Some("run-rev_a"),
            "multi-dependency step must inherit first dependency run_id"
        );
        assert!(!build.3, "single-step downstream wave shares worktree");
        assert!(build.1.contains("out-rev_a") && build.1.contains("out-rev_b"));
    }

    #[test]
    fn workflow_cancellation_stops_before_next_wave() {
        let spec = WorkflowSpec {
            name: "cancel-pipe".to_owned(),
            description: "Two sequential steps".to_owned(),
            steps: vec![
                WorkflowStep {
                    id: "first".to_owned(),
                    role: "worker".to_owned(),
                    prompt_template: "First {task}".to_owned(),
                    depends_on: vec![],
                    worker: None,
                    no_review: true,
                    isolated: false,
                },
                WorkflowStep {
                    id: "second".to_owned(),
                    role: "worker".to_owned(),
                    prompt_template: "Second {dep.first}".to_owned(),
                    depends_on: vec!["first".to_owned()],
                    worker: None,
                    no_review: true,
                    isolated: false,
                },
            ],
        };

        let cancel_flag = Arc::new(AtomicBool::new(false));
        let cancel_in_runner = Arc::clone(&cancel_flag);
        let executed: Mutex<Vec<String>> = Mutex::new(Vec::new());

        let err = execute_workflow_with_runner_cancellable(
            &spec,
            "do thing",
            None,
            Some(cancel_flag),
            &|step, prompt, parent| {
                executed.lock().unwrap().push(step.id.clone());
                if step.id == "first" {
                    cancel_in_runner.store(true, Ordering::Relaxed);
                }
                Ok(dummy_record(step, prompt, parent, "ok".to_owned()))
            },
        )
        .expect_err("cancelled workflow must return WorkflowError::Cancelled");

        assert!(matches!(err, WorkflowError::Cancelled));
        assert_eq!(*executed.lock().unwrap(), vec!["first".to_owned()]);
    }

    #[test]
    fn multi_dependency_preserves_chain_and_injects_isolated_branch_context() {
        let spec = WorkflowSpec {
            name: "multi-dep-branches".to_owned(),
            description: "Two parallel workers then merge step".to_owned(),
            steps: vec![
                WorkflowStep {
                    id: "w1".to_owned(),
                    role: "worker".to_owned(),
                    prompt_template: "Part 1: {task}".to_owned(),
                    depends_on: vec![],
                    worker: None,
                    no_review: true,
                    isolated: false,
                },
                WorkflowStep {
                    id: "w2".to_owned(),
                    role: "worker".to_owned(),
                    prompt_template: "Part 2: {task}".to_owned(),
                    depends_on: vec![],
                    worker: None,
                    no_review: true,
                    isolated: false,
                },
                WorkflowStep {
                    id: "merge".to_owned(),
                    role: "worker".to_owned(),
                    prompt_template: "Combine {dep.w1} and {dep.w2}".to_owned(),
                    depends_on: vec!["w1".to_owned(), "w2".to_owned()],
                    worker: None,
                    no_review: true,
                    isolated: false,
                },
            ],
        };

        let merge_capture: Mutex<Option<(Option<String>, String)>> = Mutex::new(None);
        let res = execute_workflow_with_runner(&spec, "feature", None, &|step, prompt, parent| {
            if step.id == "merge" {
                *merge_capture.lock().unwrap() = Some((parent.clone(), prompt.clone()));
            }
            let mut rec = dummy_record(step, prompt, parent, format!("done {}", step.id));
            if step.id == "w1" {
                rec.branch_name = Some("dingo/w1".to_owned());
                rec.worktree_path = Some(PathBuf::from("/tmp/wt-w1"));
            } else if step.id == "w2" {
                rec.branch_name = Some("dingo/w2".to_owned());
                rec.worktree_path = Some(PathBuf::from("/tmp/wt-w2"));
            }
            Ok(rec)
        })
        .expect("workflow ok");

        assert!(res.succeeded);
        let (merge_parent, merge_prompt) = merge_capture.lock().unwrap().clone().unwrap();
        assert_eq!(merge_parent.as_deref(), Some("run-w1"));
        assert!(merge_prompt.contains("dingo/w1"));
        assert!(merge_prompt.contains("dingo/w2"));
        assert!(merge_prompt.contains("isolated sibling"));
    }

    #[test]
    fn panicking_step_thread_in_parallel_wave_returns_error_instead_of_panicking() {
        let spec = WorkflowSpec {
            name: "panic-wave".to_owned(),
            description: "Two parallel steps where one panics".to_owned(),
            steps: vec![
                WorkflowStep {
                    id: "ok_step".to_owned(),
                    role: "worker".to_owned(),
                    prompt_template: "ok {task}".to_owned(),
                    depends_on: vec![],
                    worker: None,
                    no_review: true,
                    isolated: false,
                },
                WorkflowStep {
                    id: "boom_step".to_owned(),
                    role: "worker".to_owned(),
                    prompt_template: "boom {task}".to_owned(),
                    depends_on: vec![],
                    worker: None,
                    no_review: true,
                    isolated: false,
                },
                WorkflowStep {
                    id: "after".to_owned(),
                    role: "worker".to_owned(),
                    prompt_template: "after {prev_outputs}".to_owned(),
                    depends_on: vec!["ok_step".to_owned(), "boom_step".to_owned()],
                    worker: None,
                    no_review: true,
                    isolated: false,
                },
            ],
        };

        let after_ran = Arc::new(AtomicBool::new(false));
        let after_flag = Arc::clone(&after_ran);

        let err = execute_workflow_with_runner(&spec, "test", None, &|step, prompt, parent| {
            if step.id == "boom_step" {
                panic!("simulated worker crash");
            }
            if step.id == "after" {
                after_flag.store(true, Ordering::Relaxed);
            }
            Ok(dummy_record(step, prompt, parent, "ok".to_owned()))
        })
        .expect_err("panicking worker thread must convert to WorkflowError::StepFailed");

        match err {
            WorkflowError::StepFailed { step, message } => {
                assert_eq!(step, "boom_step");
                assert!(message.contains("simulated worker crash"));
            }
            other => panic!("expected StepFailed, got {other:?}"),
        }
        assert!(
            !after_ran.load(Ordering::Relaxed),
            "downstream wave must not run after panic"
        );
    }

    #[test]
    fn review_gate_approves_valid_verdicts_and_blocks_downstream_on_reject() {
        assert_eq!(
            parse_workflow_review_verdict("Looks solid.\nVERDICT: APPROVE"),
            ReviewVerdict::Approve
        );
        assert_eq!(
            parse_workflow_review_verdict("All green.\nVERDICT: APPROVED"),
            ReviewVerdict::Approve
        );
        assert_eq!(
            parse_workflow_review_verdict("Broken.\nVERDICT: REJECT: missing null check"),
            ReviewVerdict::Reject("missing null check".to_owned())
        );
        assert_eq!(
            parse_workflow_review_verdict("Broken.\nVERDICT: REJECTED: fails edge case"),
            ReviewVerdict::Reject("fails edge case".to_owned())
        );

        let spec = WorkflowSpec {
            name: "review-gate".to_owned(),
            description: "Review gates deploy".to_owned(),
            steps: vec![
                WorkflowStep {
                    id: "audit".to_owned(),
                    role: "reviewer".to_owned(),
                    prompt_template: "Review {task}".to_owned(),
                    depends_on: vec![],
                    worker: None,
                    no_review: true,
                    isolated: false,
                },
                WorkflowStep {
                    id: "deploy".to_owned(),
                    role: "worker".to_owned(),
                    prompt_template: "Deploy {dep.audit}".to_owned(),
                    depends_on: vec!["audit".to_owned()],
                    worker: None,
                    no_review: true,
                    isolated: false,
                },
            ],
        };

        // 1. VERDICT: APPROVED passes and executes downstream step.
        let res_ok =
            execute_workflow_with_runner(&spec, "release", None, &|step, prompt, parent| {
                let summary = if step.id == "audit" {
                    "Clean diff.\nVERDICT: APPROVED".to_owned()
                } else {
                    "Deployed".to_owned()
                };
                Ok(dummy_record(step, prompt, parent, summary))
            })
            .expect("approved workflow");
        assert!(res_ok.succeeded);
        assert_eq!(res_ok.steps.len(), 2);

        // 2. VERDICT: REJECTED fails the review step and halts downstream waves.
        let deploy_ran = Arc::new(AtomicBool::new(false));
        let deploy_flag = Arc::clone(&deploy_ran);
        let res_rej =
            execute_workflow_with_runner(&spec, "release", None, &|step, prompt, parent| {
                if step.id == "deploy" {
                    deploy_flag.store(true, Ordering::Relaxed);
                }
                let summary = "Found race condition.\nVERDICT: REJECTED: fix lock order".to_owned();
                Ok(dummy_record(step, prompt, parent, summary))
            })
            .expect("rejected workflow returns failed result");

        assert!(!res_rej.succeeded);
        assert_eq!(res_rej.steps.len(), 1);
        assert_eq!(res_rej.steps[0].step_id, "audit");
        assert_eq!(res_rej.steps[0].status, RunStatus::Failed);
        assert!(res_rej.steps[0]
            .error
            .as_deref()
            .unwrap_or("")
            .contains("fix lock order"));
        assert!(
            !deploy_ran.load(Ordering::Relaxed),
            "downstream deploy step must not execute after reviewer rejection"
        );
    }

    #[test]
    fn reviewer_step_run_options_enforce_read_only_and_skip_verify() {
        let dir = TempDirGuard::new("dingo-wf-reviewer-opts");
        let mut config = ProjectConfig::default();
        config.verify.commands = vec!["cargo test".to_owned()];
        config.defaults.max_retries = 3;
        config.defaults.reviewer = Some(CliKind::Claude);

        let policy = PermissionPolicy::default();
        assert_eq!(policy.mode, PermissionMode::Auto);

        let reviewer_step = WorkflowStep {
            id: "audit".to_owned(),
            role: "reviewer".to_owned(),
            prompt_template: "Audit {task}".to_owned(),
            depends_on: vec![],
            worker: None,
            no_review: false,
            isolated: false,
        };
        let (rev_opts, _, rev_adapter) = build_workflow_step_run_options(
            &dir.0,
            &dir.0,
            &config,
            &policy,
            &reviewer_step,
            "Audit".to_owned(),
            None,
            None,
        );
        assert_eq!(rev_opts.permission_policy.mode, PermissionMode::ReadOnly);
        assert!(rev_opts.verify_commands.is_empty());
        assert!(rev_opts.reviewer.is_none());
        assert!(rev_adapter.is_none());
        assert_eq!(rev_opts.max_retries, 0);

        let worker_step = WorkflowStep {
            id: "build".to_owned(),
            role: "worker".to_owned(),
            prompt_template: "Build {task}".to_owned(),
            depends_on: vec![],
            worker: None,
            no_review: true,
            isolated: false,
        };
        let (worker_opts, _, _) = build_workflow_step_run_options(
            &dir.0,
            &dir.0,
            &config,
            &policy,
            &worker_step,
            "Build".to_owned(),
            None,
            None,
        );
        assert_eq!(worker_opts.permission_policy.mode, PermissionMode::Auto);
        assert_eq!(worker_opts.verify_commands, vec!["cargo test".to_owned()]);
        assert_eq!(worker_opts.max_retries, 3);
    }

    #[test]
    fn render_step_prompt_truncates_oversized_dependency_outputs() {
        let huge = "x".repeat(MAX_DEP_OUTPUT_BYTES + 2048);
        let deps = vec![("spec".to_owned(), huge)];
        let rendered = render_step_prompt("Implement:\n{dep.spec}", "task", &deps);
        assert!(rendered.contains("...[truncated 2048 bytes; cap 16384 bytes]..."));
        assert!(rendered.len() < MAX_DEP_OUTPUT_BYTES + 128);

        // Multi-byte UTF-8 boundary safety check.
        let unicode_huge = "ş".repeat(MAX_DEP_OUTPUT_BYTES); // 2 bytes per char -> 32 KB
        let deps_utf8 = vec![("spec".to_owned(), unicode_huge)];
        let rendered_utf8 = render_step_prompt("{prev_outputs}", "task", &deps_utf8);
        assert!(rendered_utf8.contains("...[truncated "));
    }

    #[test]
    fn execute_workflow_with_hooks_emits_started_and_finished_for_parallel_waves() {
        let council = builtin_workflows()
            .into_iter()
            .find(|w| w.name == "council")
            .expect("council preset");
        let planned = planned_workflow_steps(&council).expect("planned steps");
        assert_eq!(planned.len(), 7);
        assert_eq!(planned.iter().filter(|s| s.wave == 0).count(), 3);
        assert_eq!(planned.iter().filter(|s| s.wave == 1).count(), 3);
        assert_eq!(planned.iter().filter(|s| s.wave == 2).count(), 1);

        let seen = Mutex::new(Vec::<WorkflowStepEvent>::new());
        let res = execute_workflow_with_hooks(
            &council,
            "Audit auth",
            None,
            None,
            &|step, prompt, parent| {
                Ok(dummy_record(
                    step,
                    prompt,
                    parent,
                    format!("ok-{}", step.id),
                ))
            },
            &|ev| seen.lock().unwrap().push(ev),
        )
        .expect("execute council");
        assert!(res.succeeded);

        let events = seen.into_inner().unwrap();
        let started: Vec<&str> = events
            .iter()
            .filter_map(|e| match e {
                WorkflowStepEvent::Started { step_id, .. } => Some(step_id.as_str()),
                _ => None,
            })
            .collect();
        let finished: Vec<&str> = events
            .iter()
            .filter_map(|e| match e {
                WorkflowStepEvent::Finished {
                    step_id, status, ..
                } if status == "completed" => Some(step_id.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(started.len(), 7);
        assert_eq!(finished.len(), 7);
        assert_eq!(finished.last(), Some(&"synthesis"));
    }

    #[test]
    fn review_panel_and_best_of_n_validate_and_form_parallel_waves() {
        let builtins = builtin_workflows();
        let panel = builtins
            .iter()
            .find(|w| w.name == "review-panel")
            .expect("review-panel preset");
        let panel_waves = topological_waves(&panel.steps).expect("panel waves");
        assert_eq!(
            panel_waves.iter().map(Vec::len).collect::<Vec<_>>(),
            vec![3, 1]
        );
        assert_eq!(panel_waves[1][0].depends_on.len(), 3);

        let bon = builtins
            .iter()
            .find(|w| w.name == "best-of-n")
            .expect("best-of-n preset");
        let bon_waves = topological_waves(&bon.steps).expect("best-of-n waves");
        assert_eq!(
            bon_waves.iter().map(Vec::len).collect::<Vec<_>>(),
            vec![3, 1]
        );
        assert!(bon_waves[0].iter().all(|s| s.isolated));
        assert_eq!(bon_waves[1][0].role, "reviewer");
    }

    #[test]
    fn council_distributes_seats_across_distinct_configured_backends() {
        let council = builtin_workflows()
            .into_iter()
            .find(|w| w.name == "council")
            .expect("council");
        let mut cfg = ProjectConfig::default();
        cfg.defaults.worker = CliKind::Codex;
        cfg.defaults.reviewer = Some(CliKind::Claude);
        cfg.defaults.fallback_workers = vec!["opencode".to_owned()];

        let a = resolve_council_step_worker("council", &council.steps[0], &cfg);
        let b = resolve_council_step_worker("council", &council.steps[1], &cfg);
        let c = resolve_council_step_worker("council", &council.steps[2], &cfg);
        assert_ne!(a, b);
        assert_ne!(b, c);
        assert_ne!(a, c);

        // Explicit worker override on a step is always respected.
        let mut pinned = council.steps[1].clone();
        pinned.worker = Some(CliKind::Agy);
        assert_eq!(
            resolve_council_step_worker("council", &pinned, &cfg),
            Some(CliKind::Agy)
        );
    }
}
