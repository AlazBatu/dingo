//! Minimal cron-like scheduling: a 5-field cron expression parser plus job
//! storage in `.dingo/schedules.toml`.

use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::trust::{read_approved_project_file, warn_once, TrustKind};

/// A parsed 5-field cron expression (`minute hour day-of-month month day-of-week`).
///
/// Each field supports `*`, lists (`a,b`), ranges (`a-b`), and steps
/// (`*/n` or `a-b/n`). Day-of-week accepts `0` or `7` for Sunday.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CronSpec {
    minute: Vec<u32>,
    hour: Vec<u32>,
    dom: Vec<u32>,
    month: Vec<u32>,
    dow: Vec<u32>,
    /// `true` when the original `day-of-month` field was exactly `*`.
    dom_wild: bool,
    /// `true` when the original `day-of-week` field was exactly `*`.
    dow_wild: bool,
}

impl CronSpec {
    /// Returns `true` when the schedule matches the given UTC components.
    ///
    /// `dow` is 0-based with Sunday = 0, matching the parser's normalization.
    /// When both `day-of-month` and `day-of-week` are restricted (not `*`), a
    /// day matches if either one matches (standard cron "either" rule).
    pub fn matches(&self, minute: u32, hour: u32, dom: u32, month: u32, dow: u32) -> bool {
        let dom_ok = self.dom.contains(&dom);
        let dow_ok = self.dow.contains(&dow);
        let day_ok = match (self.dom_wild, self.dow_wild) {
            (true, true) => true,
            (true, false) => dow_ok,
            (false, true) => dom_ok,
            (false, false) => dom_ok || dow_ok,
        };
        self.minute.contains(&minute)
            && self.hour.contains(&hour)
            && day_ok
            && self.month.contains(&month)
    }

    /// Returns the next matching minute boundary (UTC, whole minute) strictly
    /// after `unix_secs`, or `None` if nothing matches within one year.
    pub fn next_after(&self, unix_secs: i64) -> Option<i64> {
        let mut t = unix_secs - unix_secs.rem_euclid(60) + 60;
        for _ in 0..(366 * 24 * 60) {
            let (year, month, dom, hour, minute, dow) = utc_parts(t);
            let _ = year;
            if self.matches(minute, hour, dom, month, dow) {
                return Some(t);
            }
            t += 60;
        }
        None
    }
}

/// Parses a 5-field cron expression into a [`CronSpec`].
pub fn parse(expr: &str) -> Result<CronSpec, String> {
    let fields: Vec<&str> = expr.split_whitespace().collect();
    if fields.len() != 5 {
        return Err(format!(
            "cron expression '{expr}' must have exactly 5 fields (minute hour day-of-month month day-of-week), found {}",
            fields.len()
        ));
    }
    let (minute, _) = parse_field(fields[0], 0, 59, false)?;
    let (hour, _) = parse_field(fields[1], 0, 23, false)?;
    let (dom, dom_wild) = parse_field(fields[2], 1, 31, false)?;
    let (month, _) = parse_field(fields[3], 1, 12, false)?;
    let (dow, dow_wild) = parse_field(fields[4], 0, 7, true)?;
    Ok(CronSpec {
        minute,
        hour,
        dom,
        month,
        dow,
        dom_wild,
        dow_wild,
    })
}

/// Parses a single cron field into the sorted set of allowed values plus a
/// flag indicating whether the field was exactly `*`.
fn parse_field(expr: &str, min: u32, max: u32, sunday7: bool) -> Result<(Vec<u32>, bool), String> {
    let trimmed = expr.trim();
    if trimmed.is_empty() {
        return Err("cron expression contains an empty field".to_owned());
    }
    let wild = trimmed == "*";
    let mut values: Vec<u32> = Vec::new();
    for part in trimmed.split(',') {
        let part = part.trim();
        if part.is_empty() {
            return Err(format!("empty list element in cron field '{trimmed}'"));
        }
        let (base, step) = match part.split_once('/') {
            Some((b, s)) => {
                let step: u32 = s
                    .trim()
                    .parse()
                    .map_err(|_| format!("invalid step '{s}' in cron field '{trimmed}'"))?;
                if step == 0 {
                    return Err(format!("step must be greater than 0 in '{part}'"));
                }
                (b.trim(), step)
            }
            None => (part, 1u32),
        };
        let (start, end) = if base == "*" {
            (min, max)
        } else if let Some((lo, hi)) = base.split_once('-') {
            let lo = parse_num(lo, min, max, sunday7)?;
            let hi = parse_num(hi, min, max, sunday7)?;
            if lo > hi {
                return Err(format!("range start {lo} exceeds end {hi} in '{part}'"));
            }
            (lo, hi)
        } else {
            let n = parse_num(base, min, max, sunday7)?;
            (n, n)
        };
        let mut v = start;
        while v <= end {
            values.push(normalize(v, sunday7));
            v = v.saturating_add(step);
        }
    }
    values.sort_unstable();
    values.dedup();
    if values.is_empty() {
        return Err(format!("cron field '{trimmed}' matches no values"));
    }
    Ok((values, wild))
}

fn parse_num(s: &str, min: u32, max: u32, sunday7: bool) -> Result<u32, String> {
    let n: u32 = s
        .trim()
        .parse()
        .map_err(|_| format!("invalid number '{s}' in cron field"))?;
    if sunday7 {
        if n > 7 {
            return Err(format!("value {n} out of range 0-7"));
        }
        Ok(n)
    } else if n < min || n > max {
        Err(format!("value {n} out of range {min}-{max}"))
    } else {
        Ok(n)
    }
}

fn normalize(v: u32, sunday7: bool) -> u32 {
    if sunday7 && v == 7 {
        0
    } else {
        v
    }
}

/// A single scheduled job entry from `.dingo/schedules.toml`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Job {
    pub name: String,
    pub cron: String,
    pub prompt: String,
    #[serde(default)]
    pub role: Option<String>,
    #[serde(default)]
    pub worker: Option<String>,
}

#[derive(Debug, Deserialize)]
struct SchedulesFile {
    #[serde(default)]
    job: Vec<Job>,
}

/// Loads `[[job]]` entries from `<project_root>/.dingo/schedules.toml`.
///
/// Returns an empty list when the file does not exist.
pub fn load_jobs(project_root: &Path) -> Result<Vec<Job>, String> {
    let path = project_root.join(".dingo").join("schedules.toml");
    let raw = match fs::read_to_string(&path) {
        Ok(s) => s,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(format!("cannot read {}: {e}", path.display())),
    };
    parse_jobs(&raw, project_root)
}

/// [`load_jobs`] for starting them: an error unless the user approved the file, since each
/// job sends its prompt to an agent without asking.
pub fn load_approved_jobs(project_root: &Path, data_dir: &Path) -> Result<Vec<Job>, String> {
    match read_approved_project_file(data_dir, TrustKind::Schedules, project_root)? {
        Some(raw) => parse_jobs(&raw, project_root),
        None => Ok(Vec::new()),
    }
}

fn parse_jobs(raw: &str, project_root: &Path) -> Result<Vec<Job>, String> {
    let parsed: SchedulesFile = toml::from_str(raw).map_err(|e| {
        format!(
            "invalid {}: {e}",
            project_root.join(".dingo/schedules.toml").display()
        )
    })?;
    Ok(parsed.job)
}

/// Returns jobs whose next scheduled time falls in `(last_checked_secs, now_secs]`.
///
/// Jobs with an unparseable cron expression are silently skipped.
pub fn due_jobs(jobs: &[Job], last_checked_secs: i64, now_secs: i64) -> Vec<&Job> {
    jobs.iter()
        .filter(|job| {
            let Ok(spec) = parse(&job.cron) else {
                return false;
            };
            match spec.next_after(last_checked_secs) {
                Some(next) => next <= now_secs,
                None => false,
            }
        })
        .collect()
}

/// Path of the persisted scheduler high-water mark timestamp inside `data_dir`.
pub fn last_check_path(data_dir: &Path) -> PathBuf {
    data_dir.join("schedule-last-check")
}

/// Reads the persisted Unix timestamp (seconds) of the last scheduler tick.
pub fn read_last_check(data_dir: &Path) -> Option<i64> {
    let raw = fs::read_to_string(last_check_path(data_dir)).ok()?;
    raw.trim().parse::<i64>().ok()
}

/// Persists the scheduler high-water mark timestamp atomically enough for single-daemon use.
pub fn write_last_check(data_dir: &Path, now_secs: i64) -> Result<(), String> {
    fs::create_dir_all(data_dir)
        .map_err(|e| format!("cannot create data dir for schedule state: {e}"))?;
    fs::write(last_check_path(data_dir), now_secs.to_string())
        .map_err(|e| format!("cannot write schedule last-check file: {e}"))
}

/// Collects every due job across `projects` since the persisted `schedule-last-check`
/// timestamp, then advances the persisted timestamp to `now_secs`.
///
/// On a brand-new `data_dir` (no persisted timestamp yet), initializes the checkpoint
/// to `now_secs` and returns an empty list so historic jobs are not fired all at once.
pub fn collect_due_jobs_for_projects(
    data_dir: &Path,
    projects: &[PathBuf],
    now_secs: i64,
) -> Vec<(PathBuf, Job)> {
    let Some(last_check) = read_last_check(data_dir) else {
        let _ = write_last_check(data_dir, now_secs);
        return Vec::new();
    };
    if now_secs <= last_check {
        return Vec::new();
    }
    let mut due = Vec::new();
    for project in projects {
        let jobs = match load_approved_jobs(project, data_dir) {
            Ok(jobs) => jobs,
            Err(err) => {
                warn_once(&format!("skipping scheduled jobs: {err}"), "");
                continue;
            }
        };
        for job in due_jobs(&jobs, last_check, now_secs) {
            due.push((project.clone(), job.clone()));
        }
    }
    let _ = write_last_check(data_dir, now_secs);
    due
}

/// Formats a Unix timestamp as `YYYY-MM-DD HH:MM:SS UTC`.
pub fn format_utc(unix_secs: i64) -> String {
    let (year, month, dom, hour, minute, _dow) = utc_parts(unix_secs);
    format!("{year:04}-{month:02}-{dom:02} {hour:02}:{minute:02}:00 UTC")
}

/// Decomposes a Unix timestamp into `(year, month, day, hour, minute, dow)` in
/// UTC, with `dow` 0-based Sunday = 0.
pub(crate) fn utc_parts(unix_secs: i64) -> (i64, u32, u32, u32, u32, u32) {
    let days = unix_secs.div_euclid(86_400);
    let secs_of_day = unix_secs.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    let hour = (secs_of_day / 3600) as u32;
    let minute = ((secs_of_day % 3600) / 60) as u32;
    let dow = weekday_from_days(days) as u32;
    (year, month, day, hour, minute, dow)
}

/// Converts days since the Unix epoch to a proleptic Gregorian `(year, month, day)`.
/// Howard Hinnant's public-domain `civil_from_days`.
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = mp + if mp < 10 { 3 } else { -9 };
    (y + i64::from(m <= 2), m as u32, d as u32)
}

/// Weekday (Sunday = 0) for days since the Unix epoch.
fn weekday_from_days(z: i64) -> i64 {
    (z + 4).rem_euclid(7)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_ok(expr: &str) -> CronSpec {
        parse(expr).unwrap_or_else(|e| panic!("expected '{expr}' to parse: {e}"))
    }

    #[test]
    fn wildcard_matches_any_time() {
        let spec = parse_ok("* * * * *");
        assert!(spec.matches(0, 0, 1, 1, 0));
        assert!(spec.matches(59, 23, 31, 12, 6));
        assert!(spec.matches(30, 14, 15, 6, 3));
    }

    #[test]
    fn exact_fields_match_only_exact_components() {
        let spec = parse_ok("0 0 1 1 *");
        assert!(spec.matches(0, 0, 1, 1, 0));
        assert!(spec.matches(0, 0, 1, 1, 6));
        assert!(!spec.matches(1, 0, 1, 1, 0));
        assert!(!spec.matches(0, 1, 1, 1, 0));
        assert!(!spec.matches(0, 0, 2, 1, 0));
        assert!(!spec.matches(0, 0, 1, 2, 0));
    }

    #[test]
    fn lists_and_ranges_expand() {
        let list = parse_ok("0,30 0,12 * * *");
        assert!(list.matches(0, 0, 10, 5, 0));
        assert!(list.matches(30, 12, 10, 5, 0));
        assert!(!list.matches(15, 0, 10, 5, 0));

        let range = parse_ok("0 9-11 * * *");
        assert!(range.matches(0, 9, 10, 5, 0));
        assert!(range.matches(0, 10, 10, 5, 0));
        assert!(range.matches(0, 11, 10, 5, 0));
        assert!(!range.matches(0, 12, 10, 5, 0));
    }

    #[test]
    fn steps_expand_every_nth_value() {
        let every15 = parse_ok("*/15 * * * *");
        assert!(every15.matches(0, 1, 1, 1, 0));
        assert!(every15.matches(15, 1, 1, 1, 0));
        assert!(every15.matches(30, 1, 1, 1, 0));
        assert!(every15.matches(45, 1, 1, 1, 0));
        assert!(!every15.matches(20, 1, 1, 1, 0));

        let ranged_step = parse_ok("1-10/3 * * * *");
        assert!(ranged_step.matches(1, 0, 1, 1, 0));
        assert!(ranged_step.matches(4, 0, 1, 1, 0));
        assert!(ranged_step.matches(7, 0, 1, 1, 0));
        assert!(ranged_step.matches(10, 0, 1, 1, 0));
        assert!(!ranged_step.matches(2, 0, 1, 1, 0));
    }

    #[test]
    fn sunday_can_be_zero_or_seven() {
        let zero = parse_ok("0 0 * * 0");
        let seven = parse_ok("0 0 * * 7");
        // 2020-01-05 was a Sunday (dow = 0).
        assert!(zero.matches(0, 0, 5, 1, 0));
        assert!(seven.matches(0, 0, 5, 1, 0));
        assert!(!zero.matches(0, 0, 6, 1, 1));
    }

    #[test]
    fn dom_dow_either_rule_when_both_restricted() {
        let spec = parse_ok("0 0 13 * 5");
        // Either the 13th of the month or a Friday matches.
        assert!(spec.matches(0, 0, 13, 1, 1)); // 13th, not Friday
        assert!(spec.matches(0, 0, 14, 1, 5)); // Friday, not 13th
        assert!(!spec.matches(0, 0, 14, 1, 1)); // neither
    }

    #[test]
    fn dom_star_uses_dow_only() {
        let spec = parse_ok("0 0 * * 1");
        assert!(spec.matches(0, 0, 13, 1, 1)); // Monday regardless of dom
        assert!(!spec.matches(0, 0, 13, 1, 2));
    }

    #[test]
    fn invalid_expressions_are_rejected() {
        assert!(parse("").is_err());
        assert!(parse("* * * *").is_err()); // too few fields
        assert!(parse("* * * * * *").is_err()); // too many fields
        assert!(parse("60 * * * *").is_err()); // minute out of range
        assert!(parse("* 24 * * *").is_err()); // hour out of range
        assert!(parse("* * 0 * *").is_err()); // dom starts at 1
        assert!(parse("* * * 0 *").is_err()); // month starts at 1
        assert!(parse("* * * * 8").is_err()); // dow out of range
        assert!(parse("* * * * */0").is_err()); // zero step
        assert!(parse("* * * * *").is_ok());
    }

    #[test]
    fn next_after_crosses_hour_boundary() {
        // Daily at 04:30.
        let spec = parse_ok("30 4 * * *");
        // 2020-01-01 00:00:00 UTC = 1577836800; 04:30 = +16200.
        assert_eq!(spec.next_after(1_577_836_800), Some(1_577_836_800 + 16_200));
        // From 04:30 exactly -> next day 04:30.
        assert_eq!(
            spec.next_after(1_577_836_800 + 16_200),
            Some(1_577_836_800 + 16_200 + 86_400)
        );
    }

    #[test]
    fn next_after_crosses_day_and_year_boundary() {
        // Jan 1 at 04:30.
        let spec = parse_ok("30 4 1 1 *");
        // 2020-01-01 00:00:00 UTC.
        assert_eq!(spec.next_after(1_577_836_800), Some(1_577_836_800 + 16_200));
        // From after that minute: next is 2021-01-01 04:30 (leap year 2020).
        let next_year = 1_609_459_200 + 4 * 3600 + 30 * 60;
        assert_eq!(spec.next_after(1_577_836_800 + 16_200), Some(next_year));
        assert_eq!(next_year, 1_609_475_400);
    }

    #[test]
    fn next_after_dow_uses_utc_weekday() {
        // Sunday at midnight. 2020-01-01 was a Wednesday; first Sunday is 01-05.
        let spec = parse_ok("0 0 * * 0");
        let sun = 1_577_836_800 + 4 * 86_400; // 2020-01-05 00:00:00 UTC
        assert_eq!(spec.next_after(1_577_836_800), Some(sun));
    }

    #[test]
    fn next_after_strictly_after_input() {
        let spec = parse_ok("0 0 * * *");
        // Input exactly on the minute boundary must not return that same minute.
        assert_eq!(spec.next_after(1_577_836_800), Some(1_577_836_800 + 86_400));
    }

    #[test]
    fn format_utc_renders_readable_timestamp() {
        assert_eq!(format_utc(0), "1970-01-01 00:00:00 UTC");
        assert_eq!(format_utc(1_577_836_800), "2020-01-01 00:00:00 UTC");
        assert_eq!(
            format_utc(1_577_836_800 + 16_200),
            "2020-01-01 04:30:00 UTC"
        );
    }

    #[test]
    fn load_jobs_missing_file_is_empty() {
        let dir = std::env::temp_dir().join("dingo-schedule-load-missing");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join(".dingo")).expect("create .dingo");
        let jobs = load_jobs(&dir).expect("load jobs");
        assert!(jobs.is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_jobs_parses_optional_fields() {
        let dir = std::env::temp_dir().join("dingo-schedule-load-parse");
        let _ = fs::remove_dir_all(&dir);
        let dingo_dir = dir.join(".dingo");
        fs::create_dir_all(&dingo_dir).expect("create .dingo");
        let raw = r#"
[[job]]
name = "nightly"
cron = "0 2 * * *"
prompt = "run nightly cleanup"
role = "worker"
worker = "claude"
"#;
        fs::write(dingo_dir.join("schedules.toml"), raw).expect("write schedules");
        let jobs = load_jobs(&dir).expect("load jobs");
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].name, "nightly");
        assert_eq!(jobs[0].cron, "0 2 * * *");
        assert_eq!(jobs[0].role.as_deref(), Some("worker"));
        assert_eq!(jobs[0].worker.as_deref(), Some("claude"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn due_jobs_respects_check_window() {
        let job = Job {
            name: "hourly".to_owned(),
            cron: "0 * * * *".to_owned(),
            prompt: "tick".to_owned(),
            role: None,
            worker: None,
        };
        let jobs = [job];
        // Window [100, 3600]: next top-of-hour after 100 is 3600 (inclusive).
        let due = due_jobs(&jobs, 100, 3600);
        assert_eq!(due.len(), 1);
        // Window [100, 3599]: no top-of-hour inside -> not due.
        assert!(due_jobs(&jobs, 100, 3599).is_empty());
        // last-check exactly at the boundary -> not due in the following minute.
        assert!(due_jobs(&jobs, 3600, 3600).is_empty());
    }

    #[test]
    fn collect_due_jobs_initializes_checkpoint_and_advances() {
        let base = std::env::temp_dir().join(format!("dingo-sched-{}", uuid::Uuid::new_v4()));
        let data_dir = base.join("data");
        let project = base.join("proj");
        fs::create_dir_all(project.join(".dingo")).expect("create .dingo");
        fs::write(
            project.join(".dingo/schedules.toml"),
            "[[job]]\nname = \"hourly\"\ncron = \"0 * * * *\"\nprompt = \"ping\"\n",
        )
        .expect("write schedules");

        // First call initializes checkpoint at 100s without firing historic jobs.
        let first = collect_due_jobs_for_projects(&data_dir, std::slice::from_ref(&project), 100);
        assert!(first.is_empty());
        assert_eq!(read_last_check(&data_dir), Some(100));

        // Second call crosses 3600s, but nobody approved the repo's schedule.
        let unapproved =
            collect_due_jobs_for_projects(&data_dir, std::slice::from_ref(&project), 3601);
        assert!(unapproved.is_empty(), "a repo schedule needs approval");
        write_last_check(&data_dir, 100).expect("rewind checkpoint");
        crate::trust::approve_project_file(&data_dir, TrustKind::Schedules, &project, None, 1)
            .expect("approve schedules");

        // Once approved, the hourly job fires once.
        let second = collect_due_jobs_for_projects(&data_dir, std::slice::from_ref(&project), 3605);
        assert_eq!(second.len(), 1);
        assert_eq!(second[0].1.name, "hourly");
        assert_eq!(read_last_check(&data_dir), Some(3605));

        // Third call within the same hour -> no duplicate dispatch.
        let third = collect_due_jobs_for_projects(&data_dir, &[project], 3660);
        assert!(third.is_empty());

        let _ = fs::remove_dir_all(&base);
    }
}
