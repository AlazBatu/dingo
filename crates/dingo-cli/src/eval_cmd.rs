//! `dingo eval` subcommands: run declarative TOML eval suites or grade a recorded run.

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::Subcommand;
use dingo_core::adapter::ProviderId;
use dingo_core::config::ProjectConfig;
use dingo_core::eval::{
    collect_run_metrics, evaluate_case, load_suite, run_suite_with_adapter, EvalCase,
};

use super::{
    adapter_for_with_model_effort, exit_code, open_store, EXIT_OK, EXIT_VERIFY_OR_REVIEW_FAILED,
};

#[derive(Debug, Subcommand)]
pub(crate) enum EvalAction {
    /// Execute a TOML evaluation suite and report pass/fail & budgets.
    Run {
        /// Path to the TOML evaluation suite file.
        suite: PathBuf,
        /// Backend override (`claude`, `opencode`, `claude-oauth`, `antigravity`, `agy`).
        #[arg(long)]
        provider: Option<ProviderId>,
        /// Optional model override for the provider.
        #[arg(long)]
        model: Option<String>,
        /// Emit a machine-readable JSON report.
        #[arg(long)]
        json: bool,
    },
    /// Grade a recorded run in SQLite against status/tool/token assertions.
    Check {
        /// Full ID, unique prefix, or callsign of the run to grade.
        run_id: String,
        /// Expected status (`completed_or_ready`, `completed`, `ready_for_merge`, `failed`, `cancelled`).
        #[arg(long, default_value = "completed_or_ready")]
        expect_status: String,
        /// Maximum allowed tool calls.
        #[arg(long)]
        max_tools: Option<usize>,
        /// Maximum allowed total tokens (`input + output`).
        #[arg(long)]
        max_tokens: Option<u64>,
        /// Emit a machine-readable JSON report.
        #[arg(long)]
        json: bool,
    },
}

pub(crate) fn handle_eval(
    cwd: &Path,
    data_dir: &Path,
    action: EvalAction,
) -> Result<ExitCode, String> {
    match action {
        EvalAction::Run {
            suite,
            provider,
            model,
            json,
        } => eval_run(cwd, data_dir, &suite, provider, model.as_deref(), json),
        EvalAction::Check {
            run_id,
            expect_status,
            max_tools,
            max_tokens,
            json,
        } => eval_check(
            data_dir,
            &run_id,
            &expect_status,
            max_tools,
            max_tokens,
            json,
        ),
    }
}

fn eval_run(
    cwd: &Path,
    data_dir: &Path,
    suite_path: &Path,
    provider_override: Option<ProviderId>,
    model_override: Option<&str>,
    json: bool,
) -> Result<ExitCode, String> {
    let suite = load_suite(suite_path)?;
    let config = ProjectConfig::load_from_dir(cwd)
        .ok()
        .flatten()
        .unwrap_or_default();
    let (default_provider, default_model) = config.resolve_role_with_file(cwd, "hunter");
    let default_effort = config.resolve_effort("hunter");
    let provider_kind = provider_override.unwrap_or(default_provider);
    let effective_model = model_override.or(default_model.as_deref());
    let adapter = adapter_for_with_model_effort(provider_kind, effective_model, default_effort);
    let store = open_store(data_dir)?;

    let report = run_suite_with_adapter(
        &store,
        adapter.as_ref(),
        provider_kind,
        cwd,
        data_dir,
        &suite,
    )?;

    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&report).map_err(|e| e.to_string())?
        );
    } else {
        println!(
            "Eval suite '{}': {}/{} passed",
            report.suite, report.passed, report.total
        );
        for case in &report.cases {
            let tag = if case.passed { "PASS" } else { "FAIL" };
            println!(
                "  [{tag}] {:<24} status={:<15} tools={} tokens={}",
                case.name,
                case.metrics.status.as_str(),
                case.metrics.tool_calls,
                case.metrics.total_tokens
            );
            for reason in &case.failures {
                println!("         - {reason}");
            }
        }
    }

    if report.failed == 0 {
        Ok(exit_code(EXIT_OK))
    } else {
        Ok(exit_code(EXIT_VERIFY_OR_REVIEW_FAILED))
    }
}

fn eval_check(
    data_dir: &Path,
    run_id: &str,
    expect_status: &str,
    max_tools: Option<usize>,
    max_tokens: Option<u64>,
    json: bool,
) -> Result<ExitCode, String> {
    let store = open_store(data_dir)?;
    let metrics = collect_run_metrics(&store, run_id)?;
    let case = EvalCase {
        name: metrics.run_id.clone(),
        prompt: String::new(),
        role: "hunter".to_owned(),
        verify: Vec::new(),
        expect_status: Some(expect_status.to_owned()),
        max_tool_calls: max_tools,
        max_tokens,
        isolated: false,
        require_stable_system_prompt: false,
    };
    let report = evaluate_case(&case, metrics);

    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&report).map_err(|e| e.to_string())?
        );
    } else {
        let tag = if report.passed { "PASS" } else { "FAIL" };
        println!(
            "[{tag}] run={} status={} tools={} tokens={} verifications={}/{}",
            report.metrics.run_id,
            report.metrics.status.as_str(),
            report.metrics.tool_calls,
            report.metrics.total_tokens,
            report.metrics.verifications_passed,
            report.metrics.verifications_total
        );
        for reason in &report.failures {
            println!("  - {reason}");
        }
    }

    if report.passed {
        Ok(exit_code(EXIT_OK))
    } else {
        Ok(exit_code(EXIT_VERIFY_OR_REVIEW_FAILED))
    }
}
