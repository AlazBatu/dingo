//! `dingo schedule` subcommands: list scheduled jobs and dispatch due ones.

use std::path::Path;
use std::process::ExitCode;

use clap::Subcommand;
use dingo_core::adapter::CliKind;
use dingo_core::schedule::{self, Job};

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
    let blocked = schedule::load_approved_jobs(cwd, data_dir).err();
    let now = now_ms() / 1000;

    if json {
        let items: Vec<_> = jobs.iter().map(|job| job_json(job, now)).collect();
        println!(
            "{}",
            serde_json::json!({"count": items.len(), "jobs": items, "approved": blocked.is_none()})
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

fn job_json(job: &Job, now: i64) -> serde_json::Value {
    let next = schedule::parse(&job.cron)
        .ok()
        .and_then(|spec| spec.next_after(now))
        .map(schedule::format_utc);
    serde_json::json!({
        "name": job.name,
        "cron": job.cron,
        "prompt": job.prompt,
        "role": job.role,
        "worker": job.worker,
        "next_run_utc": next,
    })
}

fn schedule_run_due(cwd: &Path, data_dir: &Path) -> Result<ExitCode, String> {
    let jobs = schedule::load_approved_jobs(cwd, data_dir)?;
    let now = now_ms() / 1000;
    let last_check = schedule::read_last_check(data_dir).unwrap_or(now);
    let due = schedule::due_jobs(&jobs, last_check, now);

    let mut dispatched = 0usize;
    let mut errors: Vec<String> = Vec::new();
    for job in &due {
        match dispatch_job(cwd, data_dir, job) {
            Ok(()) => dispatched += 1,
            Err(e) => errors.push(format!("{}: {e}", job.name)),
        }
    }

    schedule::write_last_check(data_dir, now)?;

    for err in &errors {
        eprintln!("error: {err}");
    }
    if dispatched == 0 {
        println!("No scheduled jobs due.");
    } else {
        println!("Dispatched {dispatched} scheduled job(s).");
    }
    Ok(exit_code(EXIT_OK))
}

fn dispatch_job(cwd: &Path, data_dir: &Path, job: &Job) -> Result<(), String> {
    let worker = job
        .worker
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.parse::<CliKind>())
        .transpose()
        .map_err(|e| format!("job '{}' has invalid backend: {e}", job.name))?;

    let _ = handle_dispatch(
        cwd,
        data_dir,
        job.prompt.clone(),
        None,
        worker,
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
            role: Some("worker".to_owned()),
            worker: Some("claude".to_owned()),
        };
        let value = job_json(&job, 100);
        assert_eq!(value["name"], "hourly");
        assert_eq!(value["cron"], "0 * * * *");
        assert_eq!(value["worker"], "claude");
        // Next top-of-hour after second 100 is 3600.
        assert_eq!(value["next_run_utc"], "1970-01-01 01:00:00 UTC");
    }
}
