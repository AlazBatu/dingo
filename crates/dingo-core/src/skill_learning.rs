//! Idle-session skill exploration (`Hermes-like Learn V2a`).
//!
//! Background learning only inspects completed root runs that have been idle for a
//! configurable number of hours and have not been scanned before. The learner role
//! produces strict JSON skill candidates which are stored as inert `pending` records
//! under `<data_dir>/skill-candidates.json`; nothing is written into project skills.
//! Scan progress is tracked in `<data_dir>/skill-learning-state.json` so a failed
//! adapter call never marks runs as scanned.
//!
//! The daemon starts passes on its own through [`run_due_idle_explore`]. Each one spends
//! model quota, so a project gets at most one per [`AUTO_EXPLORE_INTERVAL_MS`].

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;
use uuid::Uuid;

use crate::actor::ActorContext;
use crate::adapter::{adapter_for, adapter_for_with_model, AdapterRequest, AgentEvent, CliAdapter};
use crate::config::{load_persisted_role_overrides, resolve_role_with_overrides, ProjectConfig};
use crate::engine::RunStatus;
use crate::permissions::load_permission_policy;
use crate::process::lock_file_exclusive;
use crate::skills::discover_skills;
use crate::store::{RunRecord, SqliteStore};
use crate::tools::{enter_run_context, ToolRunContext};

/// Maximum number of pending candidates kept per project.
pub const MAX_PENDING_CANDIDATES: usize = 50;
const MAX_SLUG_LEN: usize = 64;
const MAX_TITLE_CHARS: usize = 80;
const MAX_DESCRIPTION_CHARS: usize = 200;
const MAX_PROMPT_CHARS: usize = 320;
const MAX_SUMMARY_CHARS: usize = 320;
const MAX_EVIDENCE_TOOLS: usize = 12;
const MAX_EVIDENCE_FILES: usize = 12;
const HOUR_MS: i64 = 3_600_000;
/// Minimum gap between a project's last scan or attempt and its next automatic one.
/// Failed attempts count, so a broken provider costs one call per interval.
pub const AUTO_EXPLORE_INTERVAL_MS: i64 = 24 * HOUR_MS;

/// Short system/role instruction prepended by the learner adapter.
pub const LEARNER_ROLE_INSTRUCTIONS: &str = "You are Dingo's background skill learner. \
Analyze the supplied idle session evidence and return only the strict JSON array requested. \
Do not modify files, run commands, or call tools.";

const CANDIDATES_FILE: &str = "skill-candidates.json";
const STATE_FILE: &str = "skill-learning-state.json";
const LOCK_FILE: &str = "skill-learning.lock";

fn default_confidence() -> f64 {
    0.5
}

fn deserialize_confidence<'de, D>(deserializer: D) -> Result<f64, D::Error>
where
    D: Deserializer<'de>,
{
    let value = Value::deserialize(deserializer)?;
    Ok(parse_confidence_value(&value))
}

fn parse_confidence_value(value: &Value) -> f64 {
    match value {
        Value::Number(num) => num.as_f64().map(clamp_confidence).unwrap_or(0.5),
        Value::String(text) => parse_confidence_text(text),
        _ => 0.5,
    }
}

fn parse_confidence_text(text: &str) -> f64 {
    let trimmed = text.trim().to_ascii_lowercase();
    match trimmed.as_str() {
        "high" => 0.85,
        "medium" | "med" => 0.6,
        "low" => 0.3,
        _ => trimmed.parse::<f64>().map(clamp_confidence).unwrap_or(0.5),
    }
}

fn clamp_confidence(value: f64) -> f64 {
    if value.is_finite() {
        value.clamp(0.0, 1.0)
    } else {
        0.5
    }
}

/// Lifecycle state of a background skill candidate.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum SkillCandidateStatus {
    #[default]
    Pending,
}

impl SkillCandidateStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
        }
    }
}

/// A pending skill candidate produced by idle session exploration.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SkillCandidate {
    pub id: String,
    pub slug: String,
    pub title: String,
    pub one_line_description: String,
    #[serde(default)]
    pub source_run_ids: Vec<String>,
    #[serde(
        default = "default_confidence",
        deserialize_with = "deserialize_confidence"
    )]
    pub confidence: f64,
    pub created_at_ms: i64,
    #[serde(default)]
    pub status: SkillCandidateStatus,
    #[serde(default)]
    pub detail: Option<String>,
}

/// One candidate parsed from learner model output.
#[derive(Debug, Clone, PartialEq)]
pub struct ParsedExploreCandidate {
    pub slug: String,
    pub title: String,
    pub one_line_description: String,
    pub source_run_ids: Vec<String>,
    pub confidence: f64,
}

/// Per-project scan progress persisted in `<data_dir>/skill-learning-state.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct LearningState {
    #[serde(default)]
    pub scanned_run_ids: Vec<String>,
    #[serde(default)]
    pub last_scan_ms: i64,
    /// When the daemon last started an automatic scan, whether or not it succeeded.
    #[serde(default)]
    pub last_auto_attempt_ms: i64,
}

/// Summary of one idle explore pass.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct IdleExploreResult {
    pub scanned_runs: usize,
    pub scanned_run_ids: Vec<String>,
    pub new_candidates: Vec<SkillCandidate>,
    pub merged_candidates: usize,
    pub skipped: usize,
    pub dry_run: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prompt: Option<String>,
}

/// Extra evidence gathered from the store for one run.
#[derive(Debug, Clone, Default)]
struct RunEvidence {
    verification_summary: String,
    changed_files: Vec<String>,
    tool_summary: Vec<String>,
}

fn canonical_project_key(project_root: &Path) -> String {
    fs::canonicalize(project_root)
        .unwrap_or_else(|_| project_root.to_path_buf())
        .display()
        .to_string()
}

fn candidates_path(data_dir: &Path) -> PathBuf {
    data_dir.join(CANDIDATES_FILE)
}

fn state_path(data_dir: &Path) -> PathBuf {
    data_dir.join(STATE_FILE)
}

fn load_candidate_map(data_dir: &Path) -> BTreeMap<String, Vec<SkillCandidate>> {
    fs::read_to_string(candidates_path(data_dir))
        .ok()
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or_default()
}

fn load_state_map(data_dir: &Path) -> BTreeMap<String, LearningState> {
    fs::read_to_string(state_path(data_dir))
        .ok()
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or_default()
}

/// Loads pending skill candidates for `project_root`. Corrupt files read as empty.
pub fn load_skill_candidates(data_dir: &Path, project_root: &Path) -> Vec<SkillCandidate> {
    let key = canonical_project_key(project_root);
    load_candidate_map(data_dir)
        .remove(&key)
        .unwrap_or_default()
}

/// Persists skill candidates for `project_root` atomically with `0600` permissions.
pub fn save_skill_candidates(
    data_dir: &Path,
    project_root: &Path,
    candidates: &[SkillCandidate],
) -> Result<(), String> {
    let mut map = load_candidate_map(data_dir);
    map.insert(canonical_project_key(project_root), candidates.to_vec());
    let json = serde_json::to_string_pretty(&map).map_err(|e| e.to_string())?;
    write_private_atomic(&candidates_path(data_dir), &json)
}

/// Loads scan state for `project_root`. Missing or corrupt files read as default.
pub fn load_learning_state(data_dir: &Path, project_root: &Path) -> LearningState {
    let key = canonical_project_key(project_root);
    load_state_map(data_dir).remove(&key).unwrap_or_default()
}

/// Persists scan state for `project_root` atomically with `0600` permissions.
pub fn save_learning_state(
    data_dir: &Path,
    project_root: &Path,
    state: &LearningState,
) -> Result<(), String> {
    let mut map = load_state_map(data_dir);
    map.insert(canonical_project_key(project_root), state.clone());
    let json = serde_json::to_string_pretty(&map).map_err(|e| e.to_string())?;
    write_private_atomic(&state_path(data_dir), &json)
}

fn write_private_atomic(path: &Path, contents: &str) -> Result<(), String> {
    let parent = path
        .parent()
        .ok_or_else(|| format!("cannot write {}: missing parent directory", path.display()))?;
    fs::create_dir_all(parent)
        .map_err(|e| format!("cannot create data directory {}: {e}", parent.display()))?;
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("skill-learning");
    let temp = parent.join(format!(".{file_name}.{}.tmp", Uuid::new_v4()));
    let result = (|| -> Result<(), String> {
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut file = opts
            .open(&temp)
            .map_err(|e| format!("cannot create {}: {e}", temp.display()))?;
        file.write_all(contents.as_bytes())
            .map_err(|e| format!("cannot write {}: {e}", temp.display()))?;
        file.sync_all()
            .map_err(|e| format!("cannot sync {}: {e}", temp.display()))?;
        drop(file);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&temp, fs::Permissions::from_mode(0o600))
                .map_err(|e| format!("cannot chmod {}: {e}", temp.display()))?;
        }
        fs::rename(&temp, path).map_err(|e| format!("cannot replace {}: {e}", path.display()))?;
        #[cfg(unix)]
        {
            if let Ok(dir) = fs::File::open(parent) {
                let _ = dir.sync_all();
            }
        }
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result
}

/// Holds the one scan slot of a data directory until dropped, across processes.
fn lock_exploration(data_dir: &Path) -> Result<fs::File, String> {
    let path = data_dir.join(LOCK_FILE);
    fs::create_dir_all(data_dir)
        .and_then(|()| {
            OpenOptions::new()
                .create(true)
                .truncate(false)
                .write(true)
                .open(&path)
        })
        .and_then(|file| lock_file_exclusive(&file).map(|()| file))
        .map_err(|e| format!("cannot lock {}: {e}", path.display()))
}

fn idle_cutoff_ms(now_ms: i64, idle_after_hours: u64) -> i64 {
    let idle_ms = i64::try_from(idle_after_hours)
        .unwrap_or(i64::MAX)
        .saturating_mul(HOUR_MS);
    now_ms.saturating_sub(idle_ms)
}

/// Returns complete root runs that are idle, unscanned, and eligible for exploration.
///
/// Any active run (`queued`, `running`, `verifying`, or `reviewing`) in the project
/// suppresses scanning.
/// Only `completed` root runs updated at or before `now_ms - idle_after_hours` qualify,
/// newest first, capped at `limit`. Scan state is read from the store's data directory
/// when available.
pub fn idle_eligible_runs(
    store: &SqliteStore,
    project_root: &Path,
    now_ms: i64,
    idle_after_hours: u64,
    limit: usize,
) -> Result<Vec<RunRecord>, String> {
    let state = store
        .data_dir()
        .map(|dir| load_learning_state(dir, project_root))
        .unwrap_or_default();
    idle_eligible_runs_excluding(
        store,
        project_root,
        &state.scanned_run_ids,
        now_ms,
        idle_after_hours,
        limit,
    )
}

/// Like [`idle_eligible_runs`] but with an explicit scanned-run exclusion list.
pub fn idle_eligible_runs_excluding(
    store: &SqliteStore,
    project_root: &Path,
    scanned_run_ids: &[String],
    now_ms: i64,
    idle_after_hours: u64,
    limit: usize,
) -> Result<Vec<RunRecord>, String> {
    eligible_runs_excluding(
        store,
        project_root,
        scanned_run_ids,
        now_ms,
        idle_after_hours,
        limit,
        false,
    )
}

#[allow(clippy::too_many_arguments)]
fn eligible_runs_excluding(
    store: &SqliteStore,
    project_root: &Path,
    scanned_run_ids: &[String],
    now_ms: i64,
    idle_after_hours: u64,
    limit: usize,
    allow_active: bool,
) -> Result<Vec<RunRecord>, String> {
    if limit == 0 || crate::private_run::is_private_run(store.data_dir(), project_root) {
        return Ok(Vec::new());
    }
    let runs = store
        .list_runs_for_project(project_root)
        .map_err(|e| e.to_string())?;
    if !allow_active
        && runs.iter().any(|run| {
            matches!(
                run.status,
                RunStatus::Queued
                    | RunStatus::Running
                    | RunStatus::Verifying
                    | RunStatus::Reviewing
            )
        })
    {
        return Ok(Vec::new());
    }
    let scanned: HashSet<&str> = scanned_run_ids.iter().map(String::as_str).collect();
    let cutoff = idle_cutoff_ms(now_ms, idle_after_hours);
    let mut eligible: Vec<RunRecord> = runs
        .into_iter()
        .filter(|run| run.parent_run_id.is_none())
        .filter(|run| matches!(run.status, RunStatus::Completed))
        .filter(|run| run.updated_at_ms <= cutoff)
        .filter(|run| !scanned.contains(run.id.as_str()))
        .collect();
    eligible.sort_by(|left, right| {
        right
            .updated_at_ms
            .cmp(&left.updated_at_ms)
            .then_with(|| right.id.cmp(&left.id))
    });
    eligible.truncate(limit);
    Ok(eligible)
}

fn single_line(raw: &str) -> String {
    raw.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn truncate_chars(raw: &str, max_chars: usize) -> String {
    let mut chars = raw.chars();
    let short: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{short}…")
    } else {
        short
    }
}

fn title_from_slug(slug: &str) -> String {
    let mut title = String::new();
    for word in slug.split(['-', '_']).filter(|word| !word.is_empty()) {
        if !title.is_empty() {
            title.push(' ');
        }
        let mut chars = word.chars();
        if let Some(first) = chars.next() {
            title.extend(first.to_uppercase());
            title.push_str(chars.as_str());
        }
    }
    if title.is_empty() {
        slug.to_owned()
    } else {
        title
    }
}

/// Normalizes a candidate slug to lowercase `[a-z0-9-_]`, max 64 characters.
pub fn normalize_slug(raw: &str) -> String {
    let mut out = String::new();
    let mut last_sep = false;
    for ch in raw.trim().chars() {
        let lower = ch.to_ascii_lowercase();
        if lower.is_ascii_lowercase() || lower.is_ascii_digit() || lower == '_' {
            out.push(lower);
            last_sep = false;
        } else if lower == '-' || lower == ' ' || lower == '.' || lower == '/' {
            if !out.is_empty() && !last_sep {
                out.push('-');
                last_sep = true;
            }
        } else if !out.is_empty() && !last_sep {
            out.push('-');
            last_sep = true;
        }
        if out.len() >= MAX_SLUG_LEN {
            break;
        }
    }
    while out.ends_with('-') {
        out.pop();
    }
    out.truncate(MAX_SLUG_LEN);
    out
}

fn skill_slug(name: &str) -> String {
    normalize_slug(name)
}

/// Builds the compact learner prompt from run records.
pub fn build_explore_prompt(runs: &[RunRecord], existing_skill_names: &[String]) -> String {
    let evidence: HashMap<String, RunEvidence> = HashMap::new();
    format_explore_prompt(runs, &evidence, existing_skill_names)
}

fn format_explore_prompt(
    runs: &[RunRecord],
    evidence: &HashMap<String, RunEvidence>,
    existing_skill_names: &[String],
) -> String {
    let mut out = String::new();
    out.push_str(
        "Analyze the completed idle sessions below and propose reusable skills.\n\
         Existing skills (do NOT duplicate these slugs): ",
    );
    if existing_skill_names.is_empty() {
        out.push_str("(none)\n");
    } else {
        let mut names: Vec<String> = existing_skill_names
            .iter()
            .map(|name| name.trim().to_owned())
            .filter(|name| !name.is_empty())
            .collect();
        names.sort();
        names.dedup();
        out.push_str(&names.join(", "));
        out.push('\n');
    }
    out.push_str(
        "Return ONLY a strict JSON array (no prose, no markdown, no code fences) of objects:\n\
         [{\"slug\":\"lowercase-slug\",\"title\":\"Short title\",\"description\":\"One sentence, <=200 chars\",\"source_run_ids\":[\"run-id\"],\"confidence\":0.0}]\n\
         Rules: slug uses only [a-z0-9-_] (<=64 chars); description is a single sentence <=200 chars; \
         source_run_ids must cite the supporting sessions below; confidence is 0..1. \
         If nothing is worth learning, return [].\n\n\
         Session evidence:\n",
    );
    for run in runs {
        let ev = evidence.get(&run.id);
        let prompt = truncate_chars(&single_line(&run.prompt), MAX_PROMPT_CHARS);
        let summary = truncate_chars(
            &single_line(run.summary.as_deref().unwrap_or("(no summary)")),
            MAX_SUMMARY_CHARS,
        );
        let role = if run.role_name.trim().is_empty() {
            "hunter"
        } else {
            run.role_name.trim()
        };
        out.push_str(&format!(
            "- run_id: {}\n  name: {}\n  role: {}\n  prompt: {}\n  summary: {}\n",
            run.id,
            run.display_name(),
            crate::role_display_name(role),
            prompt,
            summary
        ));
        let verification = ev
            .map(|e| e.verification_summary.as_str())
            .filter(|s| !s.is_empty())
            .unwrap_or("(none recorded)");
        let changed_files = ev
            .map(|e| e.changed_files.join(", "))
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "(none recorded)".to_owned());
        let tools = ev
            .map(|e| e.tool_summary.join(", "))
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "(none recorded)".to_owned());
        out.push_str(&format!(
            "  verification: {verification}\n  changed_files: {changed_files}\n  tools: {tools}\n"
        ));
    }
    out
}

fn collect_run_evidence(store: &SqliteStore, runs: &[RunRecord]) -> HashMap<String, RunEvidence> {
    let mut map = HashMap::new();
    for run in runs {
        let mut evidence = RunEvidence::default();
        let mut tools: BTreeMap<String, usize> = BTreeMap::new();
        let mut files: Vec<String> = Vec::new();
        if let Ok(events) = store.list_events(&run.id) {
            for stored in events {
                if let AgentEvent::ToolCall { name, input } = stored.event {
                    *tools.entry(name.clone()).or_insert(0) += 1;
                    if is_file_mutation_tool(&name) {
                        if let Some(path) = extract_tool_path(&input) {
                            if !files.iter().any(|existing| existing == &path) {
                                files.push(path);
                            }
                        }
                    }
                }
            }
        }
        evidence.tool_summary = tools
            .into_iter()
            .take(MAX_EVIDENCE_TOOLS)
            .map(|(name, count)| format!("{name}x{count}"))
            .collect();
        evidence.changed_files = files
            .into_iter()
            .take(MAX_EVIDENCE_FILES)
            .map(|path| truncate_chars(&path, 120))
            .collect();
        if let Ok(verifications) = store.list_verifications(&run.id) {
            evidence.verification_summary = verifications
                .iter()
                .take(5)
                .map(|v| {
                    format!(
                        "{}:{}",
                        truncate_chars(&single_line(&v.command), 80),
                        if v.passed {
                            "passed".to_owned()
                        } else if v.not_run {
                            "not run".to_owned()
                        } else {
                            format!("failed(exit {})", v.exit_code)
                        }
                    )
                })
                .collect::<Vec<_>>()
                .join("; ");
        }
        map.insert(run.id.clone(), evidence);
    }
    map
}

fn is_file_mutation_tool(name: &str) -> bool {
    matches!(
        name,
        "write" | "edit" | "patch" | "multi_edit" | "apply_patch" | "create"
    )
}

fn extract_tool_path(input: &Value) -> Option<String> {
    for key in ["path", "file_path", "file", "filename"] {
        if let Some(path) = input.get(key).and_then(Value::as_str) {
            let trimmed = path.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_owned());
            }
        }
    }
    None
}

/// Extracts a JSON array from model text that may include prose and code fences.
pub fn parse_explore_candidates(text: &str) -> Vec<ParsedExploreCandidate> {
    let Some(array) = extract_json_array(text) else {
        return Vec::new();
    };
    let Ok(Value::Array(items)) = serde_json::from_str::<Value>(array) else {
        return Vec::new();
    };
    let mut parsed = Vec::new();
    for item in items {
        let Some(object) = item.as_object() else {
            continue;
        };
        let Some(raw_slug) = object.get("slug").and_then(Value::as_str) else {
            continue;
        };
        let slug = normalize_slug(raw_slug);
        if slug.is_empty() {
            continue;
        }
        let raw_description = object
            .get("description")
            .or_else(|| object.get("one_line_description"))
            .and_then(Value::as_str)
            .map(single_line)
            .unwrap_or_default();
        if raw_description.is_empty() {
            continue;
        }
        let description: String = raw_description
            .chars()
            .take(MAX_DESCRIPTION_CHARS)
            .collect();
        let raw_title = object
            .get("title")
            .and_then(Value::as_str)
            .map(single_line)
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| title_from_slug(&slug));
        let title: String = raw_title.chars().take(MAX_TITLE_CHARS).collect();
        let mut source_run_ids = Vec::new();
        if let Some(values) = object.get("source_run_ids").and_then(Value::as_array) {
            for value in values {
                if let Some(id) = value.as_str() {
                    let trimmed = id.trim();
                    if !trimmed.is_empty() && !source_run_ids.iter().any(|x| x == trimmed) {
                        source_run_ids.push(trimmed.to_owned());
                    }
                }
            }
        }
        let confidence = object
            .get("confidence")
            .map(parse_confidence_value)
            .unwrap_or(default_confidence());
        parsed.push(ParsedExploreCandidate {
            slug,
            title,
            one_line_description: description,
            source_run_ids,
            confidence,
        });
    }
    parsed
}

fn extract_json_array(text: &str) -> Option<&str> {
    let trimmed = text.trim();
    if serde_json::from_str::<Value>(trimmed).is_ok() {
        return Some(trimmed);
    }
    let bytes = text.as_bytes();
    for start in 0..bytes.len() {
        if bytes[start] != b'[' {
            continue;
        }
        let mut depth = 0usize;
        let mut in_string = false;
        let mut escaped = false;
        for (offset, &byte) in bytes[start..].iter().enumerate() {
            if in_string {
                if escaped {
                    escaped = false;
                } else if byte == b'\\' {
                    escaped = true;
                } else if byte == b'"' {
                    in_string = false;
                }
                continue;
            }
            match byte {
                b'"' => in_string = true,
                b'[' => depth += 1,
                b']' => {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        let end = start + offset + 1;
                        let candidate = &text[start..end];
                        if serde_json::from_str::<Value>(candidate).is_ok() {
                            return Some(candidate);
                        }
                        break;
                    }
                }
                _ => {}
            }
        }
    }
    None
}

/// Resolves the `learner` role provider/model and builds its adapter.
pub fn resolve_learner_adapter(data_dir: &Path, project_root: &Path) -> Box<dyn CliAdapter> {
    let config = ProjectConfig::load_from_dir(project_root)
        .ok()
        .flatten()
        .unwrap_or_default();
    let overrides = load_persisted_role_overrides(data_dir);
    let (kind, model) = resolve_role_with_overrides(&config, project_root, &overrides, "learner");
    match model
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        Some(model) => adapter_for_with_model(kind, Some(model)),
        None => adapter_for(kind),
    }
}

fn run_adapter(
    adapter: &dyn CliAdapter,
    prompt: &str,
    data_dir: &Path,
    project_root: &Path,
) -> Result<String, String> {
    let config =
        ProjectConfig::load_for_new_run(project_root, data_dir).map_err(|e| e.to_string())?;
    let _sandbox = config.defaults.enter_sandbox(data_dir);
    // The prompt quotes past sessions and nobody watches the scan, so the learner must not
    // be able to edit files or write a skill itself.
    let _read_only = enter_run_context(ToolRunContext {
        run_id: format!("skill-learning-{}", Uuid::new_v4()),
        data_dir: data_dir.to_path_buf(),
        project_root: project_root.to_path_buf(),
        read_only: true,
        actor: ActorContext::user(),
        max_tool_calls: ProjectConfig::default().defaults.max_tool_calls,
        cancel_flag: None,
        permission_policy: load_permission_policy(project_root, data_dir),
        approval_handler: None,
    });
    let request = AdapterRequest {
        prompt: prompt.to_owned(),
        working_dir: project_root.to_path_buf(),
        role_instructions: Some(LEARNER_ROLE_INSTRUCTIONS.to_owned()),
    };
    let mut text = String::new();
    let mut failure: Option<String> = None;
    let result = adapter.run(&request, &mut |event| match event {
        AgentEvent::TextDelta { text: delta } => text.push_str(&delta),
        AgentEvent::Completed {
            summary: Some(summary),
        } => {
            let trimmed = summary.trim();
            if !trimmed.is_empty() && !text.trim().is_empty() {
                if !text.contains(trimmed) {
                    text.push('\n');
                    text.push_str(&summary);
                }
            } else if text.trim().is_empty() {
                text.push_str(&summary);
            }
        }
        AgentEvent::Failed { message } => failure = Some(message),
        _ => {}
    });
    if let Err(err) = result {
        return Err(format!("learner adapter failed: {err}"));
    }
    if let Some(message) = failure {
        return Err(format!("learner adapter failed: {message}"));
    }
    if text.trim().is_empty() {
        return Err("learner adapter returned no output".to_owned());
    }
    Ok(text)
}

/// Runs one idle exploration pass for `project_root`.
///
/// When `adapter` is `None`, the `learner` role is resolved from project config and
/// persisted role-routing overrides. With `dry_run`, no files are written and the adapter
/// is not called; only eligible runs and the prompt are reported. Adapter errors return
/// `Err` without advancing scan state.
pub fn run_idle_explore(
    store: &SqliteStore,
    data_dir: &Path,
    project_root: &Path,
    adapter: Option<&dyn CliAdapter>,
    now_ms: i64,
    dry_run: bool,
) -> Result<IdleExploreResult, String> {
    run_idle_explore_with_options(
        store,
        data_dir,
        project_root,
        adapter,
        now_ms,
        dry_run,
        None,
        None,
    )
}

/// Like [`run_idle_explore`] with optional config overrides for the idle window and limit.
#[allow(clippy::too_many_arguments)]
pub fn run_idle_explore_with_options(
    store: &SqliteStore,
    data_dir: &Path,
    project_root: &Path,
    adapter: Option<&dyn CliAdapter>,
    now_ms: i64,
    dry_run: bool,
    idle_after_hours_override: Option<u64>,
    limit_override: Option<usize>,
) -> Result<IdleExploreResult, String> {
    run_explore_with_options(
        store,
        data_dir,
        project_root,
        adapter,
        now_ms,
        dry_run,
        idle_after_hours_override,
        limit_override,
        false,
    )
}

/// Like [`run_idle_explore_with_options`] but ignores active runs, scanning completed
/// eligible runs for explicit user-triggered exploration.
#[allow(clippy::too_many_arguments)]
pub fn run_manual_explore_with_options(
    store: &SqliteStore,
    data_dir: &Path,
    project_root: &Path,
    adapter: Option<&dyn CliAdapter>,
    now_ms: i64,
    dry_run: bool,
    idle_after_hours_override: Option<u64>,
    limit_override: Option<usize>,
) -> Result<IdleExploreResult, String> {
    run_explore_with_options(
        store,
        data_dir,
        project_root,
        adapter,
        now_ms,
        dry_run,
        idle_after_hours_override,
        limit_override,
        true,
    )
}

/// Runs one automatic pass for the first of `projects` that is due, if any.
///
/// Nothing runs while any session in the store is active. The attempt is recorded before
/// the model is called, so a failure or crash waits out [`AUTO_EXPLORE_INTERVAL_MS`] too.
pub fn run_due_idle_explore(
    store: &SqliteStore,
    data_dir: &Path,
    projects: &[PathBuf],
    adapter: Option<&dyn CliAdapter>,
    now_ms: i64,
) -> Result<Option<(PathBuf, IdleExploreResult)>, String> {
    let _slot = lock_exploration(data_dir)?;
    if store.has_active_runs().map_err(|e| e.to_string())? {
        return Ok(None);
    }
    let Some(project_root) = projects
        .iter()
        .find(|project| auto_explore_due(store, data_dir, project, now_ms))
    else {
        return Ok(None);
    };
    let mut state = load_learning_state(data_dir, project_root);
    state.last_auto_attempt_ms = now_ms;
    save_learning_state(data_dir, project_root, &state)?;
    explore(
        store,
        data_dir,
        project_root,
        adapter,
        now_ms,
        false,
        None,
        None,
        false,
    )
    .map(|result| Some((project_root.clone(), result)))
    .map_err(|e| format!("{}: {e}", project_root.display()))
}

/// Whether `project_root` may be scanned automatically at `now_ms`: idle learning is on, the
/// last scan or attempt is old enough, no session changed within `idle_after_hours`, and at
/// least one session is unscanned. Unreadable settings count as "off".
fn auto_explore_due(
    store: &SqliteStore,
    data_dir: &Path,
    project_root: &Path,
    now_ms: i64,
) -> bool {
    let state = load_learning_state(data_dir, project_root);
    let last_ms = state.last_scan_ms.max(state.last_auto_attempt_ms);
    if now_ms.saturating_sub(last_ms) < AUTO_EXPLORE_INTERVAL_MS {
        return false;
    }
    let Ok(config) = ProjectConfig::load_from_dir(project_root) else {
        return false;
    };
    let skills = config.unwrap_or_default().skills;
    if !skills.idle_learn {
        return false;
    }
    let cutoff = idle_cutoff_ms(now_ms, skills.idle_after_hours);
    let quiet = store
        .list_runs_for_project(project_root)
        .is_ok_and(|runs| runs.iter().all(|run| run.updated_at_ms <= cutoff));
    quiet
        && idle_eligible_runs_excluding(
            store,
            project_root,
            &state.scanned_run_ids,
            now_ms,
            skills.idle_after_hours,
            skills.idle_explore_limit,
        )
        .is_ok_and(|runs| !runs.is_empty())
}

#[allow(clippy::too_many_arguments)]
fn run_explore_with_options(
    store: &SqliteStore,
    data_dir: &Path,
    project_root: &Path,
    adapter: Option<&dyn CliAdapter>,
    now_ms: i64,
    dry_run: bool,
    idle_after_hours_override: Option<u64>,
    limit_override: Option<usize>,
    allow_active: bool,
) -> Result<IdleExploreResult, String> {
    let _slot = if dry_run {
        None
    } else {
        Some(lock_exploration(data_dir)?)
    };
    explore(
        store,
        data_dir,
        project_root,
        adapter,
        now_ms,
        dry_run,
        idle_after_hours_override,
        limit_override,
        allow_active,
    )
}

/// One pass over `project_root`. Unless `dry_run`, the caller holds [`lock_exploration`].
#[allow(clippy::too_many_arguments)]
fn explore(
    store: &SqliteStore,
    data_dir: &Path,
    project_root: &Path,
    adapter: Option<&dyn CliAdapter>,
    now_ms: i64,
    dry_run: bool,
    idle_after_hours_override: Option<u64>,
    limit_override: Option<usize>,
    allow_active: bool,
) -> Result<IdleExploreResult, String> {
    let project_config = ProjectConfig::load_from_dir(project_root)
        .ok()
        .flatten()
        .unwrap_or_default();
    let idle_after_hours =
        idle_after_hours_override.unwrap_or(project_config.skills.idle_after_hours);
    let limit = limit_override.unwrap_or(project_config.skills.idle_explore_limit);
    let state = load_learning_state(data_dir, project_root);
    let eligible = eligible_runs_excluding(
        store,
        project_root,
        &state.scanned_run_ids,
        now_ms,
        idle_after_hours,
        limit,
        allow_active,
    )?;
    let scanned_run_ids: Vec<String> = eligible.iter().map(|run| run.id.clone()).collect();
    if eligible.is_empty() {
        return Ok(IdleExploreResult {
            scanned_runs: 0,
            scanned_run_ids,
            new_candidates: Vec::new(),
            merged_candidates: 0,
            skipped: 0,
            dry_run,
            prompt: None,
        });
    }

    let existing_skill_names: Vec<String> = discover_skills(project_root)
        .into_iter()
        .map(|skill| skill.name)
        .collect();
    let evidence = collect_run_evidence(store, &eligible);
    let prompt = format_explore_prompt(&eligible, &evidence, &existing_skill_names);

    if dry_run {
        return Ok(IdleExploreResult {
            scanned_runs: eligible.len(),
            scanned_run_ids,
            new_candidates: Vec::new(),
            merged_candidates: 0,
            skipped: 0,
            dry_run: true,
            prompt: Some(prompt),
        });
    }

    let resolved_adapter;
    let active_adapter: &dyn CliAdapter = match adapter {
        Some(adapter) => adapter,
        None => {
            resolved_adapter = resolve_learner_adapter(data_dir, project_root);
            resolved_adapter.as_ref()
        }
    };
    let output = run_adapter(active_adapter, &prompt, data_dir, project_root)?;
    let parsed = parse_explore_candidates(&output);

    let existing_slugs: HashSet<String> = discover_skills(project_root)
        .into_iter()
        .map(|skill| skill_slug(&skill.name))
        .filter(|slug| !slug.is_empty())
        .collect();
    let scanned_set: HashSet<&str> = scanned_run_ids.iter().map(String::as_str).collect();
    let mut candidates = load_skill_candidates(data_dir, project_root);
    let mut new_candidates = Vec::new();
    let mut merged_candidates = 0usize;
    let mut skipped = 0usize;

    for proposal in parsed {
        if existing_slugs.contains(&proposal.slug) {
            skipped += 1;
            continue;
        }
        let mut source_ids: Vec<String> = proposal
            .source_run_ids
            .into_iter()
            .filter(|id| scanned_set.contains(id.as_str()))
            .collect();
        dedupe_preserve_order(&mut source_ids);
        if source_ids.is_empty() {
            source_ids = scanned_run_ids.clone();
        }
        if let Some(existing) = candidates
            .iter_mut()
            .find(|candidate| candidate.slug == proposal.slug)
        {
            let before = existing.source_run_ids.len();
            existing.source_run_ids.extend(source_ids);
            dedupe_preserve_order(&mut existing.source_run_ids);
            if existing.source_run_ids.len() > before {
                merged_candidates += 1;
            } else {
                skipped += 1;
            }
            if proposal.confidence > existing.confidence {
                existing.confidence = proposal.confidence;
            }
            if existing.title.trim().is_empty() {
                existing.title = proposal.title.clone();
            }
            if existing.one_line_description.trim().is_empty() {
                existing.one_line_description = proposal.one_line_description.clone();
            }
            continue;
        }
        let pending_count = candidates
            .iter()
            .filter(|candidate| candidate.status == SkillCandidateStatus::Pending)
            .count();
        if pending_count >= MAX_PENDING_CANDIDATES {
            skipped += 1;
            continue;
        }
        let candidate = SkillCandidate {
            id: format!("cand-{}", Uuid::new_v4()),
            slug: proposal.slug,
            title: proposal.title,
            one_line_description: proposal.one_line_description,
            source_run_ids: source_ids,
            confidence: proposal.confidence,
            created_at_ms: now_ms,
            status: SkillCandidateStatus::Pending,
            detail: None,
        };
        candidates.push(candidate.clone());
        new_candidates.push(candidate);
    }

    let mut next_state = state;
    next_state.scanned_run_ids.extend(scanned_run_ids.clone());
    dedupe_preserve_order(&mut next_state.scanned_run_ids);
    next_state.last_scan_ms = now_ms;

    if !new_candidates.is_empty() || merged_candidates > 0 {
        save_skill_candidates(data_dir, project_root, &candidates)?;
    }
    save_learning_state(data_dir, project_root, &next_state)?;

    Ok(IdleExploreResult {
        scanned_runs: eligible.len(),
        scanned_run_ids,
        new_candidates,
        merged_candidates,
        skipped,
        dry_run: false,
        prompt: Some(prompt),
    })
}

fn dedupe_preserve_order(values: &mut Vec<String>) {
    let mut seen = HashSet::new();
    values.retain(|value| seen.insert(value.clone()));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapter::AdapterError;
    use crate::workspace::MergePolicy;
    use crate::workspace::VerificationResult;
    use std::cell::RefCell;
    use std::env;
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;

    struct ScriptedAdapter {
        responses: RefCell<Vec<Vec<AgentEvent>>>,
        requests: RefCell<Vec<AdapterRequest>>,
        read_only: RefCell<Vec<bool>>,
        fail: bool,
    }

    impl ScriptedAdapter {
        fn new(responses: Vec<Vec<AgentEvent>>) -> Self {
            Self {
                responses: RefCell::new(responses),
                requests: RefCell::new(Vec::new()),
                read_only: RefCell::new(Vec::new()),
                fail: false,
            }
        }

        fn failing() -> Self {
            Self {
                responses: RefCell::new(Vec::new()),
                requests: RefCell::new(Vec::new()),
                read_only: RefCell::new(Vec::new()),
                fail: true,
            }
        }
    }

    impl CliAdapter for ScriptedAdapter {
        fn kind(&self) -> crate::adapter::ProviderId {
            crate::adapter::ProviderId::OPENCODE
        }

        fn run(
            &self,
            request: &AdapterRequest,
            on_event: &mut dyn FnMut(AgentEvent),
        ) -> Result<(), AdapterError> {
            self.requests.borrow_mut().push(request.clone());
            self.read_only
                .borrow_mut()
                .push(crate::tools::current_run_context().is_some_and(|ctx| ctx.read_only));
            if self.fail {
                return Err(AdapterError::Cancelled);
            }
            let batch = {
                let mut queue = self.responses.borrow_mut();
                if queue.is_empty() {
                    Vec::new()
                } else {
                    queue.remove(0)
                }
            };
            for event in batch {
                on_event(event);
            }
            Ok(())
        }
    }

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

    fn run_record(
        id: &str,
        project_root: &Path,
        status: RunStatus,
        updated_at_ms: i64,
    ) -> RunRecord {
        RunRecord {
            routing: None,
            bot_id: None,
            bot_revision_id: None,
            project_id: None,
            trigger: None,
            id: id.to_owned(),
            parent_run_id: None,
            role_name: "hunter".to_owned(),
            project_root: project_root.to_path_buf(),
            prompt: format!("Implement feature {id}"),
            provider: crate::adapter::ProviderId::OPENCODE,
            watchdog: None,
            status,
            merge_policy: MergePolicy::ManualApproval,
            input_tokens: 0,
            output_tokens: 0,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
            session_id: None,
            compacted_context: None,
            context_used: None,
            end: None,
            waits_until_ms: None,
            created_at_ms: updated_at_ms,
            updated_at_ms,
            summary: Some(format!("Completed {id}")),
            error: None,
            worktree_path: None,
            branch_name: None,
            base_branch: None,
            name: Some(format!("Name-{id}")),
        }
    }

    fn store_in(dir: &Path) -> SqliteStore {
        SqliteStore::open(&dir.join("state.db")).expect("open store")
    }

    const NOW: i64 = 1_800_000_000_000;
    const IDLE_MS: i64 = 6 * HOUR_MS;

    fn candidate_json(slug: &str, run_id: &str) -> String {
        format!(
            "Here are candidates:\n```json\n[{{\"slug\":\"{slug}\",\"title\":\"Auto learn\",\"description\":\"A reusable workflow for tests.\",\"source_run_ids\":[\"{run_id}\"],\"confidence\":\"high\"}}]\n```"
        )
    }

    #[test]
    fn successful_scan_saves_candidate_and_second_call_skips_scanned_run() {
        let tmp = TempDirGuard::new("dingo-skill-learn");
        let project = tmp.0.join("project");
        fs::create_dir_all(&project).unwrap();
        let data_dir = tmp.0.join("data");
        let store = store_in(&data_dir);
        store
            .insert_run(&run_record(
                "run-1",
                &project,
                RunStatus::Completed,
                NOW - IDLE_MS - 1,
            ))
            .unwrap();

        let adapter = ScriptedAdapter::new(vec![vec![
            AgentEvent::TextDelta {
                text: candidate_json("auto-learn", "run-1"),
            },
            AgentEvent::Completed { summary: None },
        ]]);
        let result = run_idle_explore(&store, &data_dir, &project, Some(&adapter), NOW, false)
            .expect("scan succeeds");
        assert_eq!(result.scanned_runs, 1);
        assert_eq!(result.new_candidates.len(), 1);
        assert_eq!(result.new_candidates[0].slug, "auto-learn");
        assert_eq!(result.new_candidates[0].source_run_ids, vec!["run-1"]);
        assert_eq!(
            result.new_candidates[0].status,
            SkillCandidateStatus::Pending
        );
        assert_eq!(result.new_candidates[0].detail, None);
        assert!((result.new_candidates[0].confidence - 0.85).abs() < 1e-6);
        assert_eq!(adapter.requests.borrow().len(), 1);
        let request = &adapter.requests.borrow()[0];
        assert_eq!(request.working_dir, project);
        assert_eq!(
            request.role_instructions.as_deref(),
            Some(LEARNER_ROLE_INSTRUCTIONS)
        );
        assert!(request.prompt.contains("run-1"));
        assert!(request.prompt.contains("strict JSON array"));

        let stored = load_skill_candidates(&data_dir, &project);
        assert_eq!(stored.len(), 1);
        let state = load_learning_state(&data_dir, &project);
        assert_eq!(state.scanned_run_ids, vec!["run-1"]);
        assert_eq!(state.last_scan_ms, NOW);

        let second = run_idle_explore(&store, &data_dir, &project, Some(&adapter), NOW, false)
            .expect("second scan");
        assert_eq!(second.scanned_runs, 0);
        assert!(second.new_candidates.is_empty());
        assert_eq!(adapter.requests.borrow().len(), 1);
    }

    #[test]
    fn manual_scan_ignores_active_run_and_scans_completed_run() {
        let tmp = TempDirGuard::new("dingo-skill-learn-manual");
        let project = tmp.0.join("project");
        fs::create_dir_all(&project).unwrap();
        let data_dir = tmp.0.join("data");
        let store = store_in(&data_dir);
        store
            .insert_run(&run_record(
                "completed-run",
                &project,
                RunStatus::Completed,
                NOW - 1_000,
            ))
            .unwrap();
        store
            .insert_run(&run_record(
                "active-run",
                &project,
                RunStatus::Running,
                NOW - 500,
            ))
            .unwrap();
        // Idle path stays suppressed while a run is active.
        let idle =
            run_idle_explore(&store, &data_dir, &project, None, NOW, true).expect("idle dry run");
        assert_eq!(idle.scanned_runs, 0);

        let adapter = ScriptedAdapter::new(vec![vec![
            AgentEvent::TextDelta {
                text: candidate_json("manual-skill", "completed-run"),
            },
            AgentEvent::Completed { summary: None },
        ]]);
        let manual = run_manual_explore_with_options(
            &store,
            &data_dir,
            &project,
            Some(&adapter),
            NOW,
            false,
            Some(0),
            Some(10),
        )
        .expect("manual scan succeeds");
        assert_eq!(manual.scanned_runs, 1);
        assert_eq!(manual.scanned_run_ids, vec!["completed-run"]);
        assert_eq!(manual.new_candidates.len(), 1);
        assert_eq!(manual.new_candidates[0].slug, "manual-skill");
        assert_eq!(
            manual.new_candidates[0].source_run_ids,
            vec!["completed-run"]
        );
        assert_eq!(adapter.requests.borrow().len(), 1);
        let stored = load_skill_candidates(&data_dir, &project);
        assert_eq!(stored.len(), 1);
        assert_eq!(
            load_learning_state(&data_dir, &project).scanned_run_ids,
            vec!["completed-run"]
        );
    }

    #[test]
    fn active_run_suppresses_idle_scan() {
        let tmp = TempDirGuard::new("dingo-skill-learn-active");
        let project = tmp.0.join("project");
        fs::create_dir_all(&project).unwrap();
        let data_dir = tmp.0.join("data");
        let store = store_in(&data_dir);
        store
            .insert_run(&run_record(
                "old",
                &project,
                RunStatus::Completed,
                NOW - IDLE_MS - 10_000,
            ))
            .unwrap();
        for status in [RunStatus::Running, RunStatus::Queued, RunStatus::Reviewing] {
            let id = format!("active-{}", status.as_str());
            store
                .insert_run(&run_record(&id, &project, status, NOW - 1_000))
                .unwrap();
            let eligible = idle_eligible_runs(&store, &project, NOW, 6, 10).unwrap();
            assert!(
                eligible.is_empty(),
                "status {:?} should suppress scan",
                status
            );
        }
    }

    #[test]
    fn newer_than_idle_window_is_skipped() {
        let tmp = TempDirGuard::new("dingo-skill-learn-new");
        let project = tmp.0.join("project");
        fs::create_dir_all(&project).unwrap();
        let data_dir = tmp.0.join("data");
        let store = store_in(&data_dir);
        store
            .insert_run(&run_record(
                "fresh",
                &project,
                RunStatus::Completed,
                NOW - IDLE_MS + 1,
            ))
            .unwrap();
        store
            .insert_run(&run_record(
                "exactly-idle",
                &project,
                RunStatus::Completed,
                NOW - IDLE_MS,
            ))
            .unwrap();
        let eligible = idle_eligible_runs(&store, &project, NOW, 6, 10).unwrap();
        let ids: Vec<&str> = eligible.iter().map(|run| run.id.as_str()).collect();
        assert_eq!(ids, vec!["exactly-idle"]);
    }

    #[test]
    fn failed_cancelled_and_child_runs_are_skipped() {
        let tmp = TempDirGuard::new("dingo-skill-learn-status");
        let project = tmp.0.join("project");
        fs::create_dir_all(&project).unwrap();
        let data_dir = tmp.0.join("data");
        let store = store_in(&data_dir);
        let old = NOW - IDLE_MS - 50_000;
        store
            .insert_run(&run_record("failed", &project, RunStatus::Failed, old))
            .unwrap();
        store
            .insert_run(&run_record(
                "cancelled",
                &project,
                RunStatus::Cancelled,
                old,
            ))
            .unwrap();
        let mut child = run_record("child", &project, RunStatus::Completed, old);
        child.parent_run_id = Some("failed".to_owned());
        store.insert_run(&child).unwrap();
        store
            .insert_run(&run_record(
                "completed",
                &project,
                RunStatus::Completed,
                old,
            ))
            .unwrap();
        let eligible = idle_eligible_runs(&store, &project, NOW, 6, 10).unwrap();
        let ids: Vec<&str> = eligible.iter().map(|run| run.id.as_str()).collect();
        assert_eq!(ids, vec!["completed"]);
    }

    #[test]
    fn limit_keeps_newest_runs_first() {
        let tmp = TempDirGuard::new("dingo-skill-learn-limit");
        let project = tmp.0.join("project");
        fs::create_dir_all(&project).unwrap();
        let data_dir = tmp.0.join("data");
        let store = store_in(&data_dir);
        for (id, age) in [
            ("old", 30 * HOUR_MS),
            ("mid", 20 * HOUR_MS),
            ("new", 10 * HOUR_MS),
        ] {
            store
                .insert_run(&run_record(id, &project, RunStatus::Completed, NOW - age))
                .unwrap();
        }
        let eligible = idle_eligible_runs(&store, &project, NOW, 6, 2).unwrap();
        let ids: Vec<&str> = eligible.iter().map(|run| run.id.as_str()).collect();
        assert_eq!(ids, vec!["new", "mid"]);
    }

    #[test]
    fn duplicate_slug_merges_source_run_ids_and_existing_skill_is_skipped() {
        let tmp = TempDirGuard::new("dingo-skill-learn-dedupe");
        let project = tmp.0.join("project");
        fs::create_dir_all(&project).unwrap();
        let data_dir = tmp.0.join("data");
        let store = store_in(&data_dir);
        let old = NOW - IDLE_MS - 100_000;
        store
            .insert_run(&run_record("run-a", &project, RunStatus::Completed, old))
            .unwrap();
        let adapter = ScriptedAdapter::new(vec![
            vec![AgentEvent::TextDelta {
                text: candidate_json("dup-skill", "run-a"),
            }],
            vec![AgentEvent::TextDelta {
                text: candidate_json("dup-skill", "run-b"),
            }],
        ]);
        let first = run_idle_explore(&store, &data_dir, &project, Some(&adapter), NOW, false)
            .expect("first");
        assert_eq!(first.new_candidates.len(), 1);

        store
            .insert_run(&run_record(
                "run-b",
                &project,
                RunStatus::Completed,
                NOW - IDLE_MS - 50_000,
            ))
            .unwrap();
        let second = run_idle_explore(&store, &data_dir, &project, Some(&adapter), NOW, false)
            .expect("second");
        assert!(second.new_candidates.is_empty());
        assert_eq!(second.merged_candidates, 1);
        let stored = load_skill_candidates(&data_dir, &project);
        assert_eq!(stored.len(), 1);
        assert_eq!(stored[0].source_run_ids, vec!["run-a", "run-b"]);

        // A slug already matching an installed skill is never added.
        let skill_dir = project.join(".dingo/skills/existing-skill");
        fs::create_dir_all(&skill_dir).unwrap();
        fs::write(
            skill_dir.join("SKILL.md"),
            "---\nname: existing-skill\ndescription: Existing skill\n---\nBody\n",
        )
        .unwrap();
        store
            .insert_run(&run_record("run-c", &project, RunStatus::Completed, old))
            .unwrap();
        let adapter = ScriptedAdapter::new(vec![vec![AgentEvent::TextDelta {
            text: candidate_json("existing-skill", "run-c"),
        }]]);
        let third = run_idle_explore(&store, &data_dir, &project, Some(&adapter), NOW, false)
            .expect("third");
        assert!(third.new_candidates.is_empty());
        assert_eq!(third.skipped, 1);
    }

    #[test]
    fn corrupt_json_files_are_treated_as_empty_and_rewritten() {
        let tmp = TempDirGuard::new("dingo-skill-learn-corrupt");
        let project = tmp.0.join("project");
        fs::create_dir_all(&project).unwrap();
        let data_dir = tmp.0.join("data");
        fs::create_dir_all(&data_dir).unwrap();
        fs::write(candidates_path(&data_dir), "{broken").unwrap();
        fs::write(state_path(&data_dir), "not json").unwrap();
        assert!(load_skill_candidates(&data_dir, &project).is_empty());
        let state = load_learning_state(&data_dir, &project);
        assert!(state.scanned_run_ids.is_empty());
        assert_eq!(state.last_scan_ms, 0);

        let store = store_in(&data_dir);
        store
            .insert_run(&run_record(
                "run-1",
                &project,
                RunStatus::Completed,
                NOW - IDLE_MS - 1,
            ))
            .unwrap();
        let adapter = ScriptedAdapter::new(vec![vec![AgentEvent::TextDelta {
            text: candidate_json("recovered", "run-1"),
        }]]);
        let result =
            run_idle_explore(&store, &data_dir, &project, Some(&adapter), NOW, false).unwrap();
        assert_eq!(result.new_candidates.len(), 1);
        assert_eq!(load_skill_candidates(&data_dir, &project).len(), 1);
        assert_eq!(
            load_learning_state(&data_dir, &project).scanned_run_ids,
            vec!["run-1"]
        );
    }

    #[test]
    fn parse_handles_code_fence_prose_and_invalid_items() {
        let text = "Some intro\n```json\n[\n  {\"slug\":\"  My Skill!! \",\"title\":\"  Hello   World  \",\"description\":\"  First line.   Second line.  \",\"source_run_ids\":[\"r1\",\"r1\",\"\"],\"confidence\":\"0.8\"},\n  {\"slug\":\"\",\"title\":\"bad\",\"description\":\"no slug\"},\n  {\"slug\":\"no-desc\",\"title\":\"bad\"},\n  {\"slug\":\"str-conf\",\"description\":\"desc\",\"confidence\":\"low\"}\n]\n```\nThanks";
        let parsed = parse_explore_candidates(text);
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].slug, "my-skill");
        assert_eq!(parsed[0].title, "Hello World");
        assert_eq!(parsed[0].one_line_description, "First line. Second line.");
        assert_eq!(parsed[0].source_run_ids, vec!["r1"]);
        assert!((parsed[0].confidence - 0.8).abs() < 1e-6);
        assert_eq!(parsed[1].slug, "str-conf");
        assert_eq!(parsed[1].title, "Str Conf");
        assert!((parsed[1].confidence - 0.3).abs() < 1e-6);
        assert!(parse_explore_candidates("nothing here").is_empty());
        let long = format!(
            "[{{\"slug\":\"{}\",\"description\":\"{}\"}}]",
            "a".repeat(100),
            "x".repeat(300)
        );
        let parsed = parse_explore_candidates(&long);
        assert_eq!(parsed[0].slug.len(), 64);
        assert_eq!(parsed[0].one_line_description.chars().count(), 200);
    }

    #[test]
    fn dry_run_reports_runs_and_prompt_without_writing() {
        let tmp = TempDirGuard::new("dingo-skill-learn-dry");
        let project = tmp.0.join("project");
        fs::create_dir_all(&project).unwrap();
        let data_dir = tmp.0.join("data");
        let store = store_in(&data_dir);
        store
            .insert_run(&run_record(
                "run-1",
                &project,
                RunStatus::Completed,
                NOW - IDLE_MS - 1,
            ))
            .unwrap();
        let adapter = ScriptedAdapter::new(vec![vec![AgentEvent::TextDelta {
            text: candidate_json("auto-learn", "run-1"),
        }]]);
        let result = run_idle_explore(&store, &data_dir, &project, Some(&adapter), NOW, true)
            .expect("dry run");
        assert!(result.dry_run);
        assert_eq!(result.scanned_runs, 1);
        assert_eq!(result.scanned_run_ids, vec!["run-1"]);
        assert!(result.new_candidates.is_empty());
        let prompt = result.prompt.expect("prompt");
        assert!(prompt.contains("run-1"));
        assert!(prompt.contains("strict JSON array"));
        assert_eq!(adapter.requests.borrow().len(), 0);
        assert!(!candidates_path(&data_dir).exists());
        assert!(!state_path(&data_dir).exists());
    }

    #[test]
    fn state_and_candidates_are_atomic_private_0600_and_adapter_failure_preserves_state() {
        let tmp = TempDirGuard::new("dingo-skill-learn-atomic");
        let project = tmp.0.join("project");
        fs::create_dir_all(&project).unwrap();
        let data_dir = tmp.0.join("data");
        let store = store_in(&data_dir);
        store
            .insert_run(&run_record(
                "run-1",
                &project,
                RunStatus::Completed,
                NOW - IDLE_MS - 1,
            ))
            .unwrap();

        let failing = ScriptedAdapter::failing();
        let err = run_idle_explore(&store, &data_dir, &project, Some(&failing), NOW, false)
            .expect_err("adapter failure must surface");
        assert!(err.contains("learner adapter failed"));
        assert!(!state_path(&data_dir).exists());
        assert_eq!(
            idle_eligible_runs(&store, &project, NOW, 6, 10)
                .unwrap()
                .len(),
            1
        );

        let adapter = ScriptedAdapter::new(vec![vec![AgentEvent::Completed {
            summary: Some(candidate_json("atomic-skill", "run-1")),
        }]]);
        run_idle_explore(&store, &data_dir, &project, Some(&adapter), NOW, false).unwrap();
        #[cfg(unix)]
        for path in [state_path(&data_dir), candidates_path(&data_dir)] {
            let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "{} should be 0600", path.display());
        }
        for entry in fs::read_dir(&data_dir).unwrap() {
            let name = entry.unwrap().file_name().to_string_lossy().to_string();
            assert!(!name.ends_with(".tmp"), "leftover temp file {name}");
        }
    }

    #[test]
    fn build_explore_prompt_includes_evidence_existing_skills_and_json_contract() {
        let tmp = TempDirGuard::new("dingo-skill-learn-prompt");
        let project = tmp.0.join("project");
        fs::create_dir_all(&project).unwrap();
        let run = run_record("run-1", &project, RunStatus::Completed, NOW);
        let prompt = build_explore_prompt(
            std::slice::from_ref(&run),
            &["existing-a".to_owned(), "existing-b".to_owned()],
        );
        assert!(prompt.contains("existing-a, existing-b"));
        assert!(prompt.contains("run-1"));
        assert!(prompt.contains("Name-run-1"));
        assert!(prompt.contains("Hunter"));
        assert!(prompt.contains("Implement feature run-1"));
        assert!(prompt.contains("Completed run-1"));
        assert!(prompt.contains("\"slug\""));
        assert!(prompt.contains("source_run_ids"));
        assert!(prompt.contains("<=200"));
        assert!(prompt.contains("return []"));

        let data_dir = tmp.0.join("data");
        let store = store_in(&data_dir);
        store.insert_run(&run).unwrap();
        store
            .record_verification(
                "run-1",
                &VerificationResult {
                    command: "cargo test".to_owned(),
                    exit_code: 0,
                    stdout: String::new(),
                    stderr: String::new(),
                    passed: true,
                    not_run: false,
                },
            )
            .unwrap();
        store
            .append_event(
                "run-1",
                1,
                "hunter",
                &AgentEvent::ToolCall {
                    name: "edit".to_owned(),
                    input: serde_json::json!({"path": "src/lib.rs"}),
                },
            )
            .unwrap();
        let evidence = collect_run_evidence(
            &store,
            &[run_record("run-1", &project, RunStatus::Completed, NOW)],
        );
        let enriched = format_explore_prompt(
            &[run_record("run-1", &project, RunStatus::Completed, NOW)],
            &evidence,
            &[],
        );
        assert!(enriched.contains("cargo test:passed"));
        assert!(enriched.contains("src/lib.rs"));
        assert!(enriched.contains("editx1"));
    }

    /// A data directory plus projects, driven the way the daemon drives idle learning.
    struct AutoLearning {
        tmp: TempDirGuard,
        store: SqliteStore,
    }

    impl AutoLearning {
        fn new() -> Self {
            let tmp = TempDirGuard::new("dingo-auto-learn");
            let store = store_in(&tmp.0.join("data"));
            Self { tmp, store }
        }

        fn data_dir(&self) -> PathBuf {
            self.tmp.0.join("data")
        }

        fn project(&self, name: &str) -> PathBuf {
            let root = self.tmp.0.join(name);
            fs::create_dir_all(&root).unwrap();
            root
        }

        fn configure(&self, project: &Path, toml: &str) {
            fs::create_dir_all(project.join(".dingo")).unwrap();
            fs::write(project.join(".dingo").join("config.toml"), toml).unwrap();
        }

        fn session(&self, id: &str, project: &Path, status: RunStatus, updated_at_ms: i64) {
            self.store
                .insert_run(&run_record(id, project, status, updated_at_ms))
                .unwrap();
        }

        /// Runs one automatic round and returns the ids of the sessions it scanned.
        fn round(
            &self,
            projects: &[&Path],
            adapter: &ScriptedAdapter,
            now_ms: i64,
        ) -> Result<Vec<String>, String> {
            let projects: Vec<PathBuf> = projects.iter().map(|p| p.to_path_buf()).collect();
            run_due_idle_explore(
                &self.store,
                &self.data_dir(),
                &projects,
                Some(adapter),
                now_ms,
            )
            .map(|scan| scan.map_or_else(Vec::new, |(_, result)| result.scanned_run_ids))
        }
    }

    fn learns(slug: &str, run_id: &str) -> Vec<AgentEvent> {
        vec![AgentEvent::Completed {
            summary: Some(candidate_json(slug, run_id)),
        }]
    }

    const NOTHING: Vec<String> = Vec::new();

    #[test]
    fn auto_learning_stays_off_when_disabled_or_settings_are_unreadable() {
        let env = AutoLearning::new();
        let project = env.project("project");
        env.session("old", &project, RunStatus::Completed, NOW - IDLE_MS);
        let adapter = ScriptedAdapter::new(vec![learns("a-skill", "old")]);

        env.configure(&project, "[skills]\nidle_learn = false\n");
        assert_eq!(env.round(&[&project], &adapter, NOW), Ok(NOTHING));
        env.configure(&project, "[skills\nidle_learn = false\n");
        assert_eq!(env.round(&[&project], &adapter, NOW), Ok(NOTHING));
        assert!(adapter.requests.borrow().is_empty());

        env.configure(&project, "[skills]\nidle_learn = true\n");
        assert_eq!(
            env.round(&[&project], &adapter, NOW),
            Ok(vec!["old".to_owned()])
        );
    }

    #[test]
    fn auto_learning_waits_until_the_whole_project_has_been_idle_long_enough() {
        let env = AutoLearning::new();
        let project = env.project("project");
        env.configure(&project, "[skills]\nidle_after_hours = 2\n");
        env.session("old", &project, RunStatus::Completed, NOW - IDLE_MS);
        env.session("recent", &project, RunStatus::Failed, NOW);
        let adapter = ScriptedAdapter::new(vec![learns("a-skill", "old")]);

        let idle_at = NOW + 2 * HOUR_MS;
        assert_eq!(env.round(&[&project], &adapter, idle_at - 1), Ok(NOTHING));
        assert!(adapter.requests.borrow().is_empty());
        assert_eq!(
            env.round(&[&project], &adapter, idle_at),
            Ok(vec!["old".to_owned()])
        );
    }

    #[test]
    fn auto_learning_waits_for_active_sessions_in_any_project() {
        for status in [
            RunStatus::Queued,
            RunStatus::Running,
            RunStatus::Verifying,
            RunStatus::Reviewing,
        ] {
            let env = AutoLearning::new();
            let project = env.project("project");
            let other = env.project("other");
            env.session("old", &project, RunStatus::Completed, NOW - IDLE_MS);
            env.session("busy", &other, status, NOW - 2 * IDLE_MS);
            let adapter = ScriptedAdapter::new(Vec::new());
            assert_eq!(env.round(&[&project], &adapter, NOW), Ok(NOTHING));
            assert!(adapter.requests.borrow().is_empty(), "{status:?}");
        }
    }

    #[test]
    fn auto_learning_scans_each_session_once_and_each_project_once_a_day() {
        let env = AutoLearning::new();
        let project = env.project("project");
        env.session("first", &project, RunStatus::Completed, NOW - IDLE_MS);
        let adapter = ScriptedAdapter::new(vec![
            learns("a-skill", "first"),
            learns("b-skill", "second"),
        ]);
        assert_eq!(
            env.round(&[&project], &adapter, NOW),
            Ok(vec!["first".to_owned()])
        );

        let next_day = NOW + AUTO_EXPLORE_INTERVAL_MS;
        assert_eq!(env.round(&[&project], &adapter, next_day), Ok(NOTHING));

        env.session("second", &project, RunStatus::Completed, NOW + 1);
        assert_eq!(env.round(&[&project], &adapter, next_day - 1), Ok(NOTHING));
        assert_eq!(adapter.requests.borrow().len(), 1);
        assert_eq!(
            env.round(&[&project], &adapter, next_day),
            Ok(vec!["second".to_owned()])
        );
    }

    #[test]
    fn auto_learning_waits_a_day_after_a_failure_then_retries_the_same_session() {
        let env = AutoLearning::new();
        let broken = env.project("broken");
        let healthy = env.project("healthy");
        env.session("lost", &broken, RunStatus::Completed, NOW - IDLE_MS);
        env.session("fine", &healthy, RunStatus::Completed, NOW - IDLE_MS);

        let failing = ScriptedAdapter::failing();
        let error = env.round(&[&broken], &failing, NOW).unwrap_err();
        assert!(error.contains("learner adapter failed"), "{error}");
        let almost = NOW + AUTO_EXPLORE_INTERVAL_MS - 1;
        assert_eq!(env.round(&[&broken], &failing, almost), Ok(NOTHING));
        assert_eq!(failing.requests.borrow().len(), 1);

        let adapter = ScriptedAdapter::new(vec![learns("a-skill", "fine"), learns("b", "lost")]);
        assert_eq!(
            env.round(&[&broken, &healthy], &adapter, almost),
            Ok(vec!["fine".to_owned()]),
            "a failed project must not hold back the others"
        );
        assert_eq!(
            env.round(&[&broken], &adapter, almost + 1),
            Ok(vec!["lost".to_owned()])
        );
    }

    #[test]
    fn auto_learning_is_read_only_and_leaves_only_pending_candidates() {
        let env = AutoLearning::new();
        let project = env.project("project");
        env.session("old", &project, RunStatus::Completed, NOW - IDLE_MS);
        let adapter = ScriptedAdapter::new(vec![learns("a-skill", "old")]);
        env.round(&[&project], &adapter, NOW).unwrap();

        assert_eq!(*adapter.read_only.borrow(), vec![true]);
        let candidates = load_skill_candidates(&env.data_dir(), &project);
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].status, SkillCandidateStatus::Pending);
        assert_eq!(fs::read_dir(&project).unwrap().count(), 0);
    }

    #[test]
    fn overlapping_scans_take_turns_and_never_share_a_session() {
        struct SlowAdapter<'a> {
            running: &'a std::sync::atomic::AtomicBool,
            calls: &'a std::sync::atomic::AtomicUsize,
        }
        impl CliAdapter for SlowAdapter<'_> {
            fn kind(&self) -> crate::adapter::ProviderId {
                crate::adapter::ProviderId::OPENCODE
            }
            fn run(
                &self,
                _request: &AdapterRequest,
                on_event: &mut dyn FnMut(AgentEvent),
            ) -> Result<(), AdapterError> {
                use std::sync::atomic::Ordering::SeqCst;
                assert!(!self.running.swap(true, SeqCst), "two scans at once");
                self.calls.fetch_add(1, SeqCst);
                std::thread::sleep(std::time::Duration::from_millis(100));
                self.running.store(false, SeqCst);
                on_event(AgentEvent::Completed {
                    summary: Some("[]".to_owned()),
                });
                Ok(())
            }
        }

        let env = AutoLearning::new();
        let project = env.project("project");
        env.session("old", &project, RunStatus::Completed, NOW - IDLE_MS);
        let running = std::sync::atomic::AtomicBool::new(false);
        let calls = std::sync::atomic::AtomicUsize::new(0);
        let data_dir = env.data_dir();
        std::thread::scope(|scope| {
            for _ in 0..2 {
                scope.spawn(|| {
                    let store = store_in(&data_dir);
                    let adapter = SlowAdapter {
                        running: &running,
                        calls: &calls,
                    };
                    run_manual_explore_with_options(
                        &store,
                        &data_dir,
                        &project,
                        Some(&adapter),
                        NOW,
                        false,
                        None,
                        None,
                    )
                    .unwrap();
                });
            }
        });
        assert_eq!(calls.into_inner(), 1);
    }
}
