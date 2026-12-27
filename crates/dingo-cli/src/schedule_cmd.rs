//! `dingo schedule` subcommands: list scheduled jobs and dispatch due ones.

use std::path::Path;
use std::process::ExitCode;

use clap::Subcommand;
use dingo_core::adapter::ProviderId;
use dingo_core::config::ProjectConfig;
use dingo_core::schedule::{self, Job, RefusedJob, StartError};

use super::{exit_code, handle_dispatch, now_ms, EXIT_OK};

#[derive(Debug, Subcommand)]
pub(crate) enum ScheduleAction {
    /// List configured scheduled jobs with their next run time.
    List {
        /// Emit a machine-readable JSON object.
        #[arg(long)]
        json: bool,
    },
    /// Compute and dispatch any jobs due since the persisted last-check time.
    RunDue,
}

pub(crate) fn handle_schedule(
    cwd: &Path,
    data_dir: &Path,
    action: ScheduleAction,
) -> Result<ExitCode, String> {
    match action {
        ScheduleAction::List { json } => schedule_list(cwd, data_dir, json),
        ScheduleAction::RunDue => schedule_run_due(cwd, data_dir),
    }
}

fn schedule_list(cwd: &Path, data_dir: &Path, json: bool) -> Result<ExitCode, String> {
    let jobs = schedule::load_jobs(cwd)?;
    let unapproved = schedule::load_approved_jobs(cwd, data_dir).err();
    let approved = unapproved.is_none();
    let blocked = unapproved.or_else(|| {
        let config = ProjectConfig::load_for_new_run(cwd, data_dir);
        config.err().map(|err| err.to_string())
    });
    let refused = schedule::refused_jobs(data_dir);
    let refusal_of = |job: &Job| refused.iter().find(|refused| refused.is_for(cwd, job));
    let now = now_ms() / 1000;

    if json {
        let items: Vec<_> = jobs
            .iter()
            .map(|job| job_json(job, now, refusal_of(job)))
            .collect();
        println!(
            "{}",
            serde_json::json!({
                "count": items.len(),
                "jobs": items,
                "approved": approved,
                "blocked": blocked,
            })
        );
        return Ok(exit_code(EXIT_OK));
    }

    if jobs.is_empty() {
        println!("No scheduled jobs configured (.dingo/schedules.toml).");
        return Ok(exit_code(EXIT_OK));
    }

    println!("{:<24} {:<16} {:<16} NEXT RUN", "NAME", "CRON", "ROLE");
    for job in &jobs {
        let next = next_run_label(&job.cron, now);
        let role = dingo_core::role_display_name(job.role.as_deref().unwrap_or("hunter"));
        println!("{:<24} {:<16} {:<16} {}", job.name, job.cron, role, next);
        if let Some(refused) = refusal_of(job) {
            println!(
                "  due {} but not started: {} (last tried {}{})",
                schedule::format_utc(refused.due),
                refused.error,
                schedule::format_utc(refused.tried),
                if refused.retry {
                    ", tried again at every check"
                } else {
                    ""
                }
            );
        }
    }
    if let Some(reason) = blocked {
        println!("These jobs do not run: {reason}");
    }
    Ok(exit_code(EXIT_OK))
}

fn next_run_label(cron: &str, now: i64) -> String {
    schedule::parse(cron)
        .ok()
        .and_then(|spec| spec.next_after(now))
        .map(schedule::format_utc)
        .unwrap_or_else(|| "(invalid cron)".to_owned())
}

fn job_json(job: &Job, now: i64, refused: Option<&RefusedJob>) -> serde_json::Value {
    let next = schedule::parse(&job.cron)
        .ok()
        .and_then(|spec| spec.next_after(now))
        .map(schedule::format_utc);
    serde_json::json!({
        "name": job.name,
        "cron": job.cron,
        "prompt": job.prompt,
        "role": job.role,
        "provider": job.provider,
        "next_run_utc": next,
        "refused": refused.map(|refused| serde_json::json!({
            "due": refused.due,
            "tried": refused.tried,
            "error": refused.error,
        })),
    })
}

fn schedule_run_due(cwd: &Path, data_dir: &Path) -> Result<ExitCode, String> {
    // Says why when the file is not approved; an empty tick would hide it.
    schedule::load_approved_jobs(cwd, data_dir)?;
    let mut refused = 0usize;
    let start = |_: &Path, job: &Job| {
        dispatch_job(cwd, data_dir, job).map_err(|err| {
            refused += 1;
            eprintln!("error: {}: {err}", job.name);
            StartError::from(err)
        })
    };
    let projects = [cwd.to_path_buf()];
    let dispatched = schedule::start_due_jobs(data_dir, &projects, now_ms() / 1000, start);
    match (dispatched, refused) {
        (0, 0) => println!("No scheduled jobs due."),
        (dispatched, 0) => println!("Dispatched {dispatched} scheduled job(s)."),
        (dispatched, refused) => println!(
            "Dispatched {dispatched} scheduled job(s); {refused} did not start; see `dingo schedule list`."
        ),
    }
    Ok(exit_code(EXIT_OK))
}

fn dispatch_job(cwd: &Path, data_dir: &Path, job: &Job) -> Result<(), String> {
    let provider = job
        .provider
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.parse::<ProviderId>())
        .transpose()
        .map_err(|e| format!("job '{}' has invalid backend: {e}", job.name))?;

    let _ = handle_dispatch(
        cwd,
        data_dir,
        job.prompt.clone(),
        None,
        provider,
        None,
        job.role.clone(),
        false,
        false,
        false,
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn next_run_label_handles_invalid_cron() {
        assert_eq!(next_run_label("not a cron", 0), "(invalid cron)");
    }

    #[test]
    fn job_json_includes_next_run_for_valid_cron() {
        let job = Job {
            name: "hourly".to_owned(),
            cron: "0 * * * *".to_owned(),
            prompt: "tick".to_owned(),
            role: Some("hunter".to_owned()),
            provider: Some("claude".to_owned()),
        };
        let value = job_json(&job, 100, None);
        assert_eq!(value["name"], "hourly");
        assert_eq!(value["cron"], "0 * * * *");
        assert_eq!(value["provider"], "claude");
        // Next top-of-hour after second 100 is 3600.
        assert_eq!(value["next_run_utc"], "1970-01-01 01:00:00 UTC");
    }
}
