//! `dingo pr` subcommand: open a GitHub pull request for a finished run.

use std::path::Path;
use std::process::{Command, ExitCode};

use clap::Subcommand;
use dingo_core::engine::RunStatus;

use super::{exit_code, open_store, EXIT_OK, EXIT_USAGE};

#[derive(Debug, Subcommand)]
pub(crate) enum PrAction {
    /// Push a finished run's branch and open a GitHub pull request for it.
    Create {
        /// Full ID or unique prefix of the run to open a PR for.
        run_id: String,
        /// Open the pull request in draft mode.
        #[arg(long)]
        draft: bool,
    },
}

pub(crate) fn handle_pr(data_dir: &Path, action: PrAction) -> Result<ExitCode, String> {
    match action {
        PrAction::Create { run_id, draft } => pr_create(data_dir, &run_id, draft),
    }
}

/// Builds the `git push -u origin <branch>` argument list.
pub(crate) fn build_git_push_args(branch: &str) -> Vec<String> {
    vec![
        "push".to_owned(),
        "-u".to_owned(),
        "origin".to_owned(),
        branch.to_owned(),
    ]
}

/// Builds the `gh pr create` argument list (minus the `gh` binary itself).
pub(crate) fn build_gh_pr_args(
    branch: &str,
    base: &str,
    title: &str,
    body: &str,
    draft: bool,
) -> Vec<String> {
    let mut args = vec![
        "pr".to_owned(),
        "create".to_owned(),
        "--head".to_owned(),
        branch.to_owned(),
        "--base".to_owned(),
        base.to_owned(),
        "--title".to_owned(),
        title.to_owned(),
        "--body".to_owned(),
        body.to_owned(),
    ];
    if draft {
        args.push("--draft".to_owned());
    }
    args
}

fn gh_available() -> bool {
    Command::new("gh").arg("--version").output().is_ok()
}

fn pr_create(data_dir: &Path, run_id: &str, draft: bool) -> Result<ExitCode, String> {
    if !gh_available() {
        eprintln!(
            "error: the GitHub CLI `gh` is not installed or not on PATH (required to open PRs)"
        );
        return Ok(exit_code(EXIT_USAGE));
    }

    let store = open_store(data_dir)?;
    let run = store
        .find_run_by_prefix(run_id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("run '{run_id}' not found"))?;

    if !matches!(run.status, RunStatus::ReadyForMerge | RunStatus::Completed) {
        return Err(format!(
            "run '{}' is '{}', expected 'ready_for_merge' or 'completed'",
            run.id,
            run.status.as_str()
        ));
    }

    let branch = run
        .branch_name
        .as_deref()
        .ok_or_else(|| format!("run '{}' has no isolated git worktree branch", run.id))?;
    let base = run
        .base_branch
        .as_deref()
        .ok_or_else(|| format!("run '{}' is missing base branch metadata", run.id))?;

    let title = run
        .name
        .clone()
        .filter(|n| !n.trim().is_empty())
        .unwrap_or_else(|| first_line(&run.prompt));
    let body = run
        .summary
        .clone()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| run.prompt.clone());

    let push_args = build_git_push_args(branch);
    let args: Vec<&str> = push_args.iter().map(String::as_str).collect();
    let push = dingo_core::git::command(&run.project_root, &args)
        .and_then(|mut git| git.status())
        .map_err(|e| format!("failed to run git: {e}"))?;
    if !push.success() {
        return Err(format!(
            "`git {}` failed with exit status {push}",
            push_args.join(" ")
        ));
    }

    let gh_args = build_gh_pr_args(branch, base, &title, &body, draft);
    let out = Command::new("gh")
        .args(&gh_args)
        .current_dir(&run.project_root)
        .output()
        .map_err(|e| format!("failed to run gh: {e}"))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        return Err(format!("`gh pr create` failed: {}", stderr.trim()));
    }

    print!("{}", String::from_utf8_lossy(&out.stdout));
    Ok(exit_code(EXIT_OK))
}

fn first_line(s: &str) -> String {
    s.lines().next().unwrap_or("").trim().to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn git_push_args_are_correct() {
        assert_eq!(
            build_git_push_args("dingo/abc12345"),
            vec!["push", "-u", "origin", "dingo/abc12345"]
        );
    }

    #[test]
    fn gh_pr_args_include_all_fields() {
        let args = build_gh_pr_args("dingo/abc12345", "main", "Fix bug", "Body text", false);
        assert_eq!(
            args,
            vec![
                "pr",
                "create",
                "--head",
                "dingo/abc12345",
                "--base",
                "main",
                "--title",
                "Fix bug",
                "--body",
                "Body text",
            ]
        );
    }

    #[test]
    fn gh_pr_args_add_draft_flag() {
        let args = build_gh_pr_args("b", "main", "t", "b", true);
        assert_eq!(args.last().map(String::as_str), Some("--draft"));
        let no_draft = build_gh_pr_args("b", "main", "t", "b", false);
        assert_eq!(no_draft.len(), args.len() - 1);
    }

    #[test]
    fn first_line_extracts_trimmed_first_line() {
        assert_eq!(first_line("  hello world\nsecond line"), "hello world");
        assert_eq!(first_line(""), "");
    }
}
