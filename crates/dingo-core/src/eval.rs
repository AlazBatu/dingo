//! Offline & live evaluation harness for Dingo runs.
//!
//! Loads declarative TOML eval suites, executes each case through [`execute_run`]
//! (with either a live CLI/API adapter or a deterministic scripted adapter),
//! grades status, verification commands, tool-call budgets, and token budgets,
//! and produces machine-readable [`SuiteReport`] summaries.

use std::fs;
use std::path::Path;
use std::sync::Mutex;

use serde::{Deserialize, Serialize};

use crate::adapter::{AdapterError, AdapterRequest, AgentEvent, CliAdapter, ProviderId};
use crate::engine::{execute_run, system_prompt_fingerprint, RunOptions, RunStatus};
use crate::permissions::load_role_permission_policy;
use crate::store::SqliteStore;
use crate::workspace::MergePolicy;

/// A declarative TOML evaluation suite.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EvalSuite {
    pub name: String,
    #[serde(default, rename = "case")]
    pub cases: Vec<EvalCase>,
}

/// A single test case inside an [`EvalSuite`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EvalCase {
    pub name: String,
    pub prompt: String,
    #[serde(default = "default_role")]
    pub role: String,
    #[serde(default)]
    pub verify: Vec<String>,
    /// Expected final status: `"completed"`, `"ready_for_merge"`, `"failed"`,
    /// `"cancelled"`, or `"completed_or_ready"` (default).
    #[serde(default)]
    pub expect_status: Option<String>,
    #[serde(default)]
    pub max_tool_calls: Option<usize>,
    #[serde(default)]
    pub max_tokens: Option<u64>,
    #[serde(default = "default_isolated")]
    pub isolated: bool,
    /// When `true`, fails the case if the adapter observes the frozen system prompt changing
    /// across turns/retries within the same run (prompt-cache stability invariant).
    #[serde(default)]
    pub require_stable_system_prompt: bool,
}

fn default_role() -> String {
    "hunter".to_owned()
}

fn default_isolated() -> bool {
    true
}

/// Deterministic metrics extracted from a recorded run in SQLite.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunMetrics {
    pub run_id: String,
    pub status: RunStatus,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub total_tokens: u64,
    pub tool_calls: usize,
    pub tool_errors: usize,
    pub verifications_passed: usize,
    pub verifications_total: usize,
    #[serde(default)]
    pub system_prompt_changes: usize,
}

/// Evaluation outcome for one case.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CaseReport {
    pub name: String,
    pub passed: bool,
    pub failures: Vec<String>,
    pub metrics: RunMetrics,
}

/// Aggregate report for a full [`EvalSuite`] execution.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SuiteReport {
    pub suite: String,
    pub total: usize,
    pub passed: usize,
    pub failed: usize,
    pub cases: Vec<CaseReport>,
}

/// Loads an [`EvalSuite`] from a TOML file.
pub fn load_suite(path: &Path) -> Result<EvalSuite, String> {
    let raw = fs::read_to_string(path)
        .map_err(|e| format!("cannot read eval suite {}: {e}", path.display()))?;
    let suite: EvalSuite = toml::from_str(&crate::store::old_names::settings(&raw))
        .map_err(|e| format!("invalid eval suite {}: {e}", path.display()))?;
    if suite.cases.is_empty() {
        return Err(format!(
            "eval suite '{}' has no [[case]] entries",
            suite.name
        ));
    }
    Ok(suite)
}

/// Extracts deterministic execution metrics from a persisted run.
pub fn collect_run_metrics(store: &SqliteStore, run_id: &str) -> Result<RunMetrics, String> {
    let run = store
        .find_run_by_prefix(run_id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("run '{run_id}' not found"))?;
    let events = store.list_events(&run.id).map_err(|e| e.to_string())?;
    let verifications = store
        .list_verifications(&run.id)
        .map_err(|e| e.to_string())?;

    let mut tool_calls = 0usize;
    let mut tool_errors = 0usize;
    for ev in &events {
        match &ev.event {
            AgentEvent::ToolCall { .. } => tool_calls += 1,
            AgentEvent::ToolResult { is_error: true, .. } => tool_errors += 1,
            _ => {}
        }
    }

    let verifications_passed = verifications.iter().filter(|v| v.passed).count();
    let total_tokens = run.input_tokens.saturating_add(run.output_tokens);

    Ok(RunMetrics {
        run_id: run.id,
        status: run.status,
        input_tokens: run.input_tokens,
        output_tokens: run.output_tokens,
        total_tokens,
        tool_calls,
        tool_errors,
        verifications_passed,
        verifications_total: verifications.len(),
        system_prompt_changes: 0,
    })
}

/// Grades recorded [`RunMetrics`] against an [`EvalCase`]'s assertions.
pub fn evaluate_case(case: &EvalCase, metrics: RunMetrics) -> CaseReport {
    let mut failures = Vec::new();
    let expected = case
        .expect_status
        .as_deref()
        .unwrap_or("completed_or_ready")
        .trim()
        .to_ascii_lowercase();

    let status_ok = match expected.as_str() {
        "completed_or_ready" | "ok" | "success" => {
            matches!(
                metrics.status,
                RunStatus::Completed | RunStatus::ReadyForMerge
            )
        }
        "completed" => metrics.status == RunStatus::Completed,
        "ready_for_merge" => metrics.status == RunStatus::ReadyForMerge,
        "failed" => metrics.status == RunStatus::Failed,
        "cancelled" => metrics.status == RunStatus::Cancelled,
        other => {
            failures.push(format!("unknown expect_status '{other}'"));
            false
        }
    };
    if !status_ok && failures.is_empty() {
        failures.push(format!(
            "expected status '{}', got '{}'",
            expected,
            metrics.status.as_str()
        ));
    }

    if expected != "failed"
        && expected != "cancelled"
        && metrics.verifications_passed < metrics.verifications_total
    {
        failures.push(format!(
            "verifications failed: {}/{} passed",
            metrics.verifications_passed, metrics.verifications_total
        ));
    }

    if let Some(max_tools) = case.max_tool_calls {
        if metrics.tool_calls > max_tools {
            failures.push(format!(
                "tool calls {} exceeded budget {}",
                metrics.tool_calls, max_tools
            ));
        }
    }

    if let Some(max_tok) = case.max_tokens {
        if metrics.total_tokens > max_tok {
            failures.push(format!(
                "total tokens {} exceeded budget {}",
                metrics.total_tokens, max_tok
            ));
        }
    }

    if case.require_stable_system_prompt && metrics.system_prompt_changes > 0 {
        failures.push(format!(
            "system prompt changed {} time(s) mid-run (breaks prompt caching)",
            metrics.system_prompt_changes
        ));
    }

    CaseReport {
        name: case.name.clone(),
        passed: failures.is_empty(),
        failures,
        metrics,
    }
}

struct PromptStabilityProbeAdapter<'a> {
    inner: &'a dyn CliAdapter,
    fingerprints: Mutex<Vec<String>>,
}

impl<'a> PromptStabilityProbeAdapter<'a> {
    fn new(inner: &'a dyn CliAdapter) -> Self {
        Self {
            inner,
            fingerprints: Mutex::new(Vec::new()),
        }
    }

    fn change_count(&self) -> usize {
        let guard = self.fingerprints.lock().unwrap_or_else(|e| e.into_inner());
        guard.windows(2).filter(|pair| pair[0] != pair[1]).count()
    }
}

impl CliAdapter for PromptStabilityProbeAdapter<'_> {
    fn kind(&self) -> ProviderId {
        self.inner.kind()
    }

    fn run(
        &self,
        request: &AdapterRequest,
        on_event: &mut dyn FnMut(AgentEvent),
    ) -> Result<(), AdapterError> {
        let fp = system_prompt_fingerprint(request.role_instructions.as_deref());
        if let Ok(mut guard) = self.fingerprints.lock() {
            guard.push(fp);
        }
        self.inner.run(request, on_event)
    }
}

/// Executes every case in `suite` sequentially using `adapter` and returns a [`SuiteReport`].
pub fn run_suite_with_adapter(
    store: &SqliteStore,
    adapter: &dyn CliAdapter,
    provider_kind: ProviderId,
    project_root: &Path,
    data_dir: &Path,
    suite: &EvalSuite,
) -> Result<SuiteReport, String> {
    let mut reports = Vec::with_capacity(suite.cases.len());
    for case in &suite.cases {
        let probe = PromptStabilityProbeAdapter::new(adapter);
        let opts = RunOptions {
            actor: crate::actor::ActorContext::user(),
            project_root: project_root.to_path_buf(),
            data_dir: data_dir.to_path_buf(),
            parent_run_id: None,
            role_name: case.role.clone(),
            prompt: case.prompt.clone().into(),
            provider: provider_kind,
            watchdog: None,
            merge_policy: MergePolicy::ManualApproval,
            isolated_worktree: case.isolated,
            max_retries: 0,
            max_tool_calls: case
                .max_tool_calls
                .and_then(|n| u32::try_from(n).ok())
                .unwrap_or(80),
            verify: case.verify.clone().into(),
            role_instructions: None,
            watchdog_instructions: None,
            cancel_flag: None,
            permission_policy: load_role_permission_policy(project_root, data_dir, &case.role),
            approval_handler: None,
        };
        let record = execute_run(store, &probe, None, &opts, &mut |_| {})
            .map_err(|e| format!("case '{}' execution error: {e}", case.name))?;
        let mut metrics = collect_run_metrics(store, &record.id)?;
        metrics.system_prompt_changes = probe.change_count();
        reports.push(evaluate_case(case, metrics));
    }

    let passed = reports.iter().filter(|r| r.passed).count();
    let total = reports.len();
    Ok(SuiteReport {
        suite: suite.name.clone(),
        total,
        passed,
        failed: total.saturating_sub(passed),
        cases: reports,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapter::{AdapterError, AdapterRequest};
    use std::path::PathBuf;
    use std::process::Command;

    struct ScriptedEvalAdapter {
        tokens: (u64, u64),
        tool_calls: usize,
    }

    impl CliAdapter for ScriptedEvalAdapter {
        fn kind(&self) -> ProviderId {
            ProviderId::OPENCODE
        }

        fn run(
            &self,
            _request: &AdapterRequest,
            on_event: &mut dyn FnMut(AgentEvent),
        ) -> Result<(), AdapterError> {
            on_event(AgentEvent::Started {
                cli: ProviderId::OPENCODE,
                model: Some("eval-mock".to_owned()),
                session_id: None,
            });
            for i in 0..self.tool_calls {
                on_event(AgentEvent::ToolCall {
                    name: "read".to_owned(),
                    input: serde_json::json!({ "path": format!("f{i}.rs") }),
                });
                on_event(AgentEvent::ToolResult {
                    name: "read".to_owned(),
                    output: "ok".to_owned(),
                    is_error: false,
                });
            }
            on_event(AgentEvent::Usage {
                input_tokens: self.tokens.0,
                output_tokens: self.tokens.1,
                cache_read_tokens: 0,
                cache_write_tokens: 0,
                cumulative: false,
            });
            on_event(AgentEvent::Completed {
                summary: Some("done".to_owned()),
            });
            Ok(())
        }
    }

    fn init_temp_repo() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("dingo-eval-repo-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).expect("create repo");
        fs::write(dir.join("README.md"), "# eval\n").expect("write readme");
        let run_git = |args: &[&str]| {
            let status = Command::new("git")
                .args(args)
                .current_dir(&dir)
                .status()
                .expect("git");
            assert!(status.success(), "git {args:?} failed");
        };
        run_git(&["init", "-b", "main"]);
        run_git(&["add", "."]);
        run_git(&[
            "-c",
            "user.name=tester",
            "-c",
            "user.email=tester@local",
            "commit",
            "-m",
            "init",
        ]);
        dir
    }

    #[test]
    fn load_and_run_eval_suite_grades_status_and_budgets() {
        let repo = init_temp_repo();
        let data = std::env::temp_dir().join(format!("dingo-eval-data-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&data).expect("create data dir");
        let suite_path = data.join("smoke.toml");
        fs::write(
            &suite_path,
            r#"
name = "smoke"

[[case]]
name = "pass-within-budget"
prompt = "inspect readme"
verify = ["test -f README.md"]
max_tool_calls = 5
max_tokens = 200

[[case]]
name = "fail-token-budget"
prompt = "inspect readme"
verify = ["test -f README.md"]
max_tokens = 10
"#,
        )
        .expect("write suite");

        let suite = load_suite(&suite_path).expect("load suite");
        let store = SqliteStore::open_in_memory().expect("store");
        let adapter = ScriptedEvalAdapter {
            tokens: (40, 20),
            tool_calls: 2,
        };

        let report =
            run_suite_with_adapter(&store, &adapter, ProviderId::OPENCODE, &repo, &data, &suite)
                .expect("run suite");

        assert_eq!(report.suite, "smoke");
        assert_eq!(report.total, 2);
        assert_eq!(report.passed, 1);
        assert_eq!(report.failed, 1);
        assert!(report.cases[0].passed);
        assert_eq!(report.cases[0].metrics.tool_calls, 2);
        assert_eq!(report.cases[0].metrics.total_tokens, 60);
        assert!(!report.cases[1].passed);
        assert!(report.cases[1].failures[0].contains("exceeded budget"));

        let _ = fs::remove_dir_all(&repo);
        let _ = fs::remove_dir_all(&data);
    }

    #[test]
    fn prompt_stability_invariant_holds_across_clock_and_memory_changes() {
        let repo = init_temp_repo();
        let store = SqliteStore::open_in_memory().expect("store");

        let fp_before = system_prompt_fingerprint(
            crate::engine::build_effective_role_instructions(&repo, "alpha", None).as_deref(),
        );
        store
            .add_memory(
                &repo,
                None,
                crate::store::MemoryKind::Decision,
                "Volatile note",
                "Added mid-session; must never mutate the frozen system prompt.",
                &[],
                &[],
                false,
            )
            .expect("add memory");
        let fp_after = system_prompt_fingerprint(
            crate::engine::build_effective_role_instructions(&repo, "alpha", None).as_deref(),
        );
        assert_eq!(fp_before, fp_after);

        // Eval assertion passes when system_prompt_changes == 0 and fails when > 0.
        let case = EvalCase {
            name: "stable-prompt".to_owned(),
            prompt: "noop".to_owned(),
            role: "hunter".to_owned(),
            verify: Vec::new(),
            expect_status: Some("completed_or_ready".to_owned()),
            max_tool_calls: None,
            max_tokens: None,
            isolated: false,
            require_stable_system_prompt: true,
        };
        let base_metrics = RunMetrics {
            run_id: "r1".to_owned(),
            status: RunStatus::Completed,
            input_tokens: 10,
            output_tokens: 5,
            total_tokens: 15,
            tool_calls: 0,
            tool_errors: 0,
            verifications_passed: 0,
            verifications_total: 0,
            system_prompt_changes: 0,
        };
        assert!(evaluate_case(&case, base_metrics.clone()).passed);

        let mut drifted = base_metrics;
        drifted.system_prompt_changes = 1;
        let failed = evaluate_case(&case, drifted);
        assert!(!failed.passed);
        assert!(failed.failures[0].contains("system prompt changed 1 time(s)"));

        let _ = fs::remove_dir_all(&repo);
    }
}
