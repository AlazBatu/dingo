//! P0 agent recovery: resume an interrupted run without repeating applied side effects.
//!
//! A run is a stream of [`EventRecord`]s persisted by [`crate::store::SqliteStore`]. Tool calls
//! and their results arrive as separate events, so recovery must pair them:
//!
//! * a [`AgentEvent::ToolCall`] followed by a successful [`AgentEvent::ToolResult`] is a
//!   [`VerifiedStep`];
//! * a tool call whose result reports `is_error` is a failed step and is never verified;
//! * a tool call with no result at the end of the stream is still in flight.
//!
//! Only verified calls from the tool families listed in [`MUTATING_TOOL_NAMES`] can produce a
//! [`SideEffectRecord`]; a `bash` call qualifies only when it runs `git commit` or `git merge`. A
//! side effect is identified by `kind` plus `target` (a file path, the commit message, the merged
//! branch, or the dispatch target). [`SideEffectRecord`]s are deduplicated by that pair, and
//! [`is_side_effect_already_applied`] answers the question the resuming agent actually asks:
//! "did this already happen?"
//!
//! [`plan_recovery`] projects a checkpoint into a resume point, and [`build_recovery_prompt`]
//! renders the instruction the next agent receives. Both functions are pure; nothing here reads
//! the filesystem, the clock, or the store.

use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt::Write as _;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::adapter::AgentEvent;

/// Persisted event row consumed by recovery.
///
/// The store names this type [`crate::store::StoredEvent`]; the alias keeps the recovery API
/// readable at call sites that already use the "event record" vocabulary.
pub type EventRecord = crate::store::StoredEvent;

pub const SIDE_EFFECT_FILE_WRITE: &str = "file_write";
pub const SIDE_EFFECT_FILE_EDIT: &str = "file_edit";
pub const SIDE_EFFECT_GIT_COMMIT: &str = "git_commit";
pub const SIDE_EFFECT_GIT_MERGE: &str = "git_merge";
pub const SIDE_EFFECT_DISPATCH: &str = "dispatch";

/// Tool names whose successful execution is treated as a mutating side effect.
pub const MUTATING_TOOL_NAMES: &[&str] = &[
    "write",
    "edit",
    "bash",
    "dispatch",
    "spawn_subagent",
    "run_workflow",
    "git_commit",
    "git_merge",
    "merge",
];

const MAX_TARGET_CHARS: usize = 240;
const MAX_DETAIL_CHARS: usize = 240;

/// Evidence that one side effect reached the workspace.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SideEffectRecord {
    pub seq: i64,
    pub kind: String,
    pub target: String,
    pub occurred_at_ms: i64,
}

/// A tool call that completed successfully and can be trusted as already applied.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VerifiedStep {
    pub seq: i64,
    pub role: String,
    pub tool_name: String,
    #[serde(default)]
    pub target: Option<String>,
    #[serde(default)]
    pub side_effect: Option<SideEffectRecord>,
    pub completed_at_ms: i64,
}

/// Lifecycle state of a tool call that is not verified.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StepState {
    InFlight,
    Failed,
}

/// A tool call that is either still running or known to have failed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StepAttempt {
    pub seq: i64,
    pub role: String,
    pub tool_name: String,
    #[serde(default)]
    pub target: Option<String>,
    pub state: StepState,
    #[serde(default)]
    pub detail: Option<String>,
}

/// Recovery view of a run's persisted event stream.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecoveryCheckpoint {
    pub run_id: String,
    #[serde(default)]
    pub verified_steps: Vec<VerifiedStep>,
    #[serde(default)]
    pub side_effects: Vec<SideEffectRecord>,
    #[serde(default)]
    pub in_flight_steps: Vec<StepAttempt>,
    #[serde(default)]
    pub failed_steps: Vec<StepAttempt>,
    #[serde(default)]
    pub last_verified_seq: Option<i64>,
    #[serde(default)]
    pub last_event_seq: Option<i64>,
    #[serde(default)]
    pub completed: bool,
    #[serde(default)]
    pub failed: bool,
    #[serde(default)]
    pub interrupted: bool,
}

impl RecoveryCheckpoint {
    /// Returns the most recent verified step, if any.
    #[must_use]
    pub fn last_verified_step(&self) -> Option<&VerifiedStep> {
        self.verified_steps.last()
    }

    /// Returns `true` when the run recorded no usable progress.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.verified_steps.is_empty()
            && self.in_flight_steps.is_empty()
            && self.failed_steps.is_empty()
    }
}

/// Actionable resume state derived from a [`RecoveryCheckpoint`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecoveryPlan {
    pub run_id: String,
    pub resume_from_seq: i64,
    #[serde(default)]
    pub last_verified_seq: Option<i64>,
    #[serde(default)]
    pub completed_side_effects: Vec<SideEffectRecord>,
    #[serde(default)]
    pub in_flight_steps: Vec<StepAttempt>,
    #[serde(default)]
    pub failed_steps: Vec<StepAttempt>,
    #[serde(default)]
    pub interrupted: bool,
    #[serde(default)]
    pub completed: bool,
}

struct OpenCall {
    seq: i64,
    role: String,
    tool_name: String,
    target: Option<String>,
    effect: Option<(String, String)>,
}

/// Extracts the recovery checkpoint from a run's persisted events.
///
/// Events are paired per `(role, tool_name)` in arrival order. A result with no matching call is
/// ignored: without the call input there is no reliable target, so it cannot be deduplicated.
#[must_use]
pub fn extract_recovery_checkpoint(run_id: &str, events: &[EventRecord]) -> RecoveryCheckpoint {
    let mut checkpoint = RecoveryCheckpoint {
        run_id: run_id.to_owned(),
        ..RecoveryCheckpoint::default()
    };
    let mut open_calls: HashMap<(String, String), VecDeque<OpenCall>> = HashMap::new();
    let mut seen_effects: HashSet<(String, String)> = HashSet::new();
    let mut saw_completed = false;
    let mut saw_failed = false;

    for record in events {
        checkpoint.last_event_seq = checkpoint.last_event_seq.max(Some(record.seq));

        match &record.event {
            AgentEvent::ToolCall { name, input } => {
                let call = OpenCall {
                    seq: record.seq,
                    role: record.role.clone(),
                    tool_name: name.clone(),
                    target: call_target(name, input),
                    effect: side_effect_for_call(name, input),
                };
                open_calls
                    .entry((record.role.clone(), name.clone()))
                    .or_default()
                    .push_back(call);
            }
            AgentEvent::ToolResult {
                name,
                output,
                is_error,
            } => {
                let key = (record.role.clone(), name.clone());
                let Some(call) = open_calls.get_mut(&key).and_then(VecDeque::pop_front) else {
                    continue;
                };

                if *is_error {
                    checkpoint.failed_steps.push(StepAttempt {
                        seq: call.seq,
                        role: call.role,
                        tool_name: call.tool_name,
                        target: call.target,
                        state: StepState::Failed,
                        detail: clip_detail(output),
                    });
                    continue;
                }

                let side_effect = call.effect.map(|(kind, target)| SideEffectRecord {
                    seq: call.seq,
                    kind,
                    target,
                    occurred_at_ms: record.created_at_ms,
                });

                if let Some(effect) = &side_effect {
                    let key = (effect.kind.clone(), effect.target.clone());
                    if seen_effects.insert(key) {
                        checkpoint.side_effects.push(effect.clone());
                    }
                }

                checkpoint.last_verified_seq = checkpoint.last_verified_seq.max(Some(call.seq));
                checkpoint.verified_steps.push(VerifiedStep {
                    seq: call.seq,
                    role: call.role,
                    tool_name: call.tool_name,
                    target: call.target,
                    side_effect,
                    completed_at_ms: record.created_at_ms,
                });
            }
            AgentEvent::Completed { .. } => saw_completed = true,
            AgentEvent::Failed { .. } => saw_failed = true,
            AgentEvent::Started { .. }
            | AgentEvent::TextDelta { .. }
            | AgentEvent::Thinking { .. }
            | AgentEvent::Usage { .. }
            | AgentEvent::Unknown => {}
        }
    }

    let mut still_open: Vec<OpenCall> = open_calls.into_values().flatten().collect();
    still_open.sort_by_key(|call| call.seq);
    checkpoint.in_flight_steps = still_open
        .into_iter()
        .map(|call| StepAttempt {
            seq: call.seq,
            role: call.role,
            tool_name: call.tool_name,
            target: call.target,
            state: StepState::InFlight,
            detail: None,
        })
        .collect();

    checkpoint.verified_steps.sort_by_key(|step| step.seq);
    checkpoint.completed = saw_completed;
    checkpoint.failed = saw_failed;
    checkpoint.interrupted = !checkpoint.in_flight_steps.is_empty()
        || (!saw_completed && !saw_failed && checkpoint.last_event_seq.is_some());
    checkpoint
}

/// Returns `true` when `kind`/`target` already appears among the checkpoint's side effects.
///
/// `kind` is compared case-insensitively. `target` is compared after trimming and after applying
/// the same clipping the extractor uses, so a caller can pass the full path or command.
#[must_use]
pub fn is_side_effect_already_applied(
    checkpoint: &RecoveryCheckpoint,
    kind: &str,
    target: &str,
) -> bool {
    let kind = kind.trim();
    let target = clip(target, MAX_TARGET_CHARS);
    if kind.is_empty() || target.is_empty() {
        return false;
    }
    checkpoint
        .side_effects
        .iter()
        .any(|effect| effect.kind.eq_ignore_ascii_case(kind) && effect.target == target)
}

/// Projects a checkpoint into the resume point and the lists the next agent needs.
#[must_use]
pub fn plan_recovery(checkpoint: &RecoveryCheckpoint) -> RecoveryPlan {
    RecoveryPlan {
        run_id: checkpoint.run_id.clone(),
        resume_from_seq: checkpoint
            .last_event_seq
            .map_or(0, |seq| seq.saturating_add(1)),
        last_verified_seq: checkpoint.last_verified_seq,
        completed_side_effects: checkpoint.side_effects.clone(),
        in_flight_steps: checkpoint.in_flight_steps.clone(),
        failed_steps: checkpoint.failed_steps.clone(),
        interrupted: checkpoint.interrupted,
        completed: checkpoint.completed,
    }
}

/// Builds the instruction a resuming agent receives.
///
/// The prompt keeps the original task verbatim, states the resume point, and lists every
/// completed side effect that must not be repeated. In-flight and failed steps are separated
/// because their correct handling differs: inspect versus diagnose.
#[must_use]
pub fn build_recovery_prompt(plan: &RecoveryPlan, original_prompt: &str) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "You are resuming an interrupted Dingo run (`{}`).",
        plan.run_id
    );
    let _ = writeln!(out);

    let _ = writeln!(out, "## Original task");
    let original = original_prompt.trim();
    if original.is_empty() {
        let _ = writeln!(out, "(no original prompt was recorded)");
    } else {
        let _ = writeln!(out, "{original}");
    }
    let _ = writeln!(out);

    let _ = writeln!(out, "## Recovery point");
    if plan.completed {
        let _ = writeln!(
            out,
            "The recorded stream already contains a completion event. Do not start over; continue \
             only if the task still has outstanding work."
        );
    } else if plan.interrupted {
        let _ = writeln!(
            out,
            "The previous attempt stopped before reporting completion."
        );
    } else {
        let _ = writeln!(out, "The previous attempt has no recorded terminal event.");
    }
    match plan.last_verified_seq {
        Some(seq) => {
            let _ = writeln!(
                out,
                "Last verified step: event sequence {seq}. Resume writing at sequence {}.",
                plan.resume_from_seq
            );
        }
        None => {
            let _ = writeln!(
                out,
                "No tool step was verified. Begin from the start of the task; the next free event \
                 sequence is {}.",
                plan.resume_from_seq
            );
        }
    }
    let _ = writeln!(out);

    let _ = writeln!(out, "## Completed side effects: do not repeat");
    if plan.completed_side_effects.is_empty() {
        let _ = writeln!(
            out,
            "None were recorded. No side effect needs to be suppressed."
        );
    } else {
        let _ = writeln!(
            out,
            "These effects are already applied. Do not perform them again:"
        );
        for (index, effect) in plan.completed_side_effects.iter().enumerate() {
            let _ = writeln!(
                out,
                "{}. {} -> {} (step seq {})",
                index + 1,
                effect.kind,
                display_target(&effect.target),
                effect.seq
            );
        }
    }
    let _ = writeln!(out);

    let _ = writeln!(out, "## In-flight steps: inspect before retrying");
    if plan.in_flight_steps.is_empty() {
        let _ = writeln!(out, "None.");
    } else {
        let _ = writeln!(
            out,
            "These calls started but never returned a result. Check the workspace first; retry \
             only if the effect is absent:"
        );
        for step in &plan.in_flight_steps {
            let _ = writeln!(
                out,
                "- {} on {} (step seq {})",
                step.tool_name,
                display_option_target(step.target.as_deref()),
                step.seq
            );
        }
    }
    let _ = writeln!(out);

    let _ = writeln!(out, "## Failed steps: not verified");
    if plan.failed_steps.is_empty() {
        let _ = writeln!(out, "None.");
    } else {
        let _ = writeln!(
            out,
            "These calls failed, so their effects are not assumed. Fix the cause before retrying:"
        );
        for step in &plan.failed_steps {
            let target = display_option_target(step.target.as_deref());
            match step.detail.as_deref().filter(|detail| !detail.is_empty()) {
                Some(detail) => {
                    let _ = writeln!(
                        out,
                        "- {} on {} (step seq {}): {}",
                        step.tool_name,
                        target,
                        step.seq,
                        display_target(detail)
                    );
                }
                None => {
                    let _ = writeln!(
                        out,
                        "- {} on {} (step seq {})",
                        step.tool_name, target, step.seq
                    );
                }
            }
        }
    }
    let _ = writeln!(out);

    let _ = writeln!(out, "## Instructions");
    let _ = writeln!(
        out,
        "Continue from the last verified step and finish the original task. Before each tool \
         call, consult the lists above: do not repeat a completed side effect, inspect an \
         in-flight one, and diagnose a failed one. When you finish, state which recovery point \
         you resumed from."
    );

    out
}

fn call_target(tool_name: &str, input: &Value) -> Option<String> {
    match tool_name {
        "write" | "edit" | "read" | "list_dir" | "grep" => file_target(input),
        "bash" => {
            string_field(input, &["command", "cmd"]).map(|command| clip(command, MAX_TARGET_CHARS))
        }
        "dispatch" | "spawn_subagent" | "run_workflow" => dispatch_target(input),
        "git_commit" => string_field(input, &["message", "commit_message", "command", "cmd"])
            .map(|value| clip(value, MAX_TARGET_CHARS)),
        "git_merge" | "merge" => string_field(input, &["branch", "ref", "name", "command", "cmd"])
            .map(|value| clip(value, MAX_TARGET_CHARS)),
        _ => None,
    }
}

fn side_effect_for_call(tool_name: &str, input: &Value) -> Option<(String, String)> {
    match tool_name {
        "write" => file_target(input).map(|target| (SIDE_EFFECT_FILE_WRITE.to_owned(), target)),
        "edit" => file_target(input).map(|target| (SIDE_EFFECT_FILE_EDIT.to_owned(), target)),
        "bash" => bash_side_effect(input),
        "dispatch" | "spawn_subagent" | "run_workflow" => {
            dispatch_target(input).map(|target| (SIDE_EFFECT_DISPATCH.to_owned(), target))
        }
        "git_commit" => {
            call_target(tool_name, input).map(|target| (SIDE_EFFECT_GIT_COMMIT.to_owned(), target))
        }
        "git_merge" | "merge" => {
            call_target(tool_name, input).map(|target| (SIDE_EFFECT_GIT_MERGE.to_owned(), target))
        }
        _ => None,
    }
}

fn file_target(input: &Value) -> Option<String> {
    string_field(input, &["file_path", "path", "file"])
        .map(|target| clip(target, MAX_TARGET_CHARS))
        .filter(|target| !target.is_empty())
}

fn dispatch_target(input: &Value) -> Option<String> {
    const KEYS: [&str; 7] = [
        "role", "agent", "name", "workflow", "target", "task", "prompt",
    ];
    if let Some(target) = string_field(input, &KEYS) {
        let target = target.trim();
        if !target.is_empty() {
            return Some(clip(target, MAX_TARGET_CHARS));
        }
    }
    if input.is_null() || input.as_object().is_some_and(|object| object.is_empty()) {
        None
    } else {
        Some(clip(&input.to_string(), MAX_TARGET_CHARS))
    }
}

fn bash_side_effect(input: &Value) -> Option<(String, String)> {
    let command = string_field(input, &["command", "cmd"])?;
    for line in command.lines() {
        let tokens = shlex::split(line)
            .unwrap_or_else(|| line.split_whitespace().map(ToOwned::to_owned).collect());
        if let Some(effect) = git_side_effect(&tokens) {
            return Some(effect);
        }
    }
    None
}

fn git_side_effect(tokens: &[String]) -> Option<(String, String)> {
    tokens
        .split(|token| matches!(token.as_str(), "&&" | "||" | ";" | "|" | "&" | "\n"))
        .find_map(git_side_effect_in_segment)
}

fn git_side_effect_in_segment(tokens: &[String]) -> Option<(String, String)> {
    let start = tokens.iter().position(|token| {
        !is_env_assignment(token)
            && !matches!(token.as_str(), "sudo" | "command" | "exec" | "nohup")
    })?;
    let program = &tokens[start];
    if program != "git" && !program.ends_with("/git") {
        return None;
    }

    let args = &tokens[start + 1..];
    let mut index = 0;
    while index < args.len() {
        let token = args[index].as_str();
        if token.starts_with('-') {
            let takes_value = matches!(
                token,
                "-C" | "-c" | "--git-dir" | "--work-tree" | "--namespace"
            );
            index += if takes_value { 2 } else { 1 };
            continue;
        }
        return match token {
            "commit" => Some((
                SIDE_EFFECT_GIT_COMMIT.to_owned(),
                commit_target(&args[index + 1..]),
            )),
            "merge" => Some((
                SIDE_EFFECT_GIT_MERGE.to_owned(),
                merge_target(&args[index + 1..]),
            )),
            _ => None,
        };
    }
    None
}

fn commit_target(args: &[String]) -> String {
    let mut index = 0;
    while index < args.len() {
        let token = args[index].as_str();
        if matches!(token, "-m" | "--message") {
            if let Some(message) = args
                .get(index + 1)
                .map(|value| value.trim())
                .filter(|value| !value.is_empty())
            {
                return clip(message, MAX_TARGET_CHARS);
            }
            index += 2;
            continue;
        }
        if let Some(message) = token
            .strip_prefix("--message=")
            .or_else(|| token.strip_prefix("-m"))
            .filter(|value| !value.trim().is_empty())
        {
            return clip(message, MAX_TARGET_CHARS);
        }
        index += 1;
    }
    fallback_args_target(args)
}

fn merge_target(args: &[String]) -> String {
    let mut index = 0;
    while index < args.len() {
        let token = args[index].as_str();
        if token.starts_with('-') {
            let takes_value = matches!(
                token,
                "-m" | "--message" | "-s" | "--strategy" | "-X" | "--strategy-option"
            );
            index += if takes_value { 2 } else { 1 };
            continue;
        }
        return clip(token, MAX_TARGET_CHARS);
    }
    fallback_args_target(args)
}

fn fallback_args_target(args: &[String]) -> String {
    let joined = args.join(" ");
    if joined.trim().is_empty() {
        "HEAD".to_owned()
    } else {
        clip(&joined, MAX_TARGET_CHARS)
    }
}

fn is_env_assignment(token: &str) -> bool {
    let Some((name, _value)) = token.split_once('=') else {
        return false;
    };
    !name.is_empty()
        && !name.starts_with('-')
        && name
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || character == '_')
}

fn string_field<'a>(input: &'a Value, keys: &[&str]) -> Option<&'a str> {
    keys.iter()
        .find_map(|key| input.get(*key).and_then(Value::as_str))
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

fn clip_detail(output: &str) -> Option<String> {
    let clipped = clip(output, MAX_DETAIL_CHARS);
    if clipped.is_empty() {
        None
    } else {
        Some(clipped)
    }
}

fn clip(text: &str, max_chars: usize) -> String {
    let text = text.trim();
    if text.chars().count() <= max_chars {
        return text.to_owned();
    }
    let mut clipped: String = text.chars().take(max_chars.saturating_sub(1)).collect();
    clipped.push('…');
    clipped
}

fn display_target(target: &str) -> String {
    let flattened = target.split_whitespace().collect::<Vec<_>>().join(" ");
    if flattened.is_empty() {
        "(unspecified)".to_owned()
    } else {
        flattened
    }
}

fn display_option_target(target: Option<&str>) -> String {
    target.map_or_else(|| "(unspecified)".to_owned(), display_target)
}

#[cfg(test)]
mod tests {
    use super::{
        build_recovery_prompt, extract_recovery_checkpoint, is_side_effect_already_applied,
        plan_recovery, EventRecord, StepState, SIDE_EFFECT_FILE_EDIT, SIDE_EFFECT_FILE_WRITE,
        SIDE_EFFECT_GIT_COMMIT, SIDE_EFFECT_GIT_MERGE,
    };
    use crate::adapter::AgentEvent;
    use serde_json::{json, Value};

    fn event(seq: i64, role: &str, event: AgentEvent) -> EventRecord {
        EventRecord {
            seq,
            role: role.to_owned(),
            event,
            created_at_ms: seq.saturating_mul(1_000),
        }
    }

    fn call(seq: i64, name: &str, input: Value) -> EventRecord {
        event(
            seq,
            "worker",
            AgentEvent::ToolCall {
                name: name.to_owned(),
                input,
            },
        )
    }

    fn result(seq: i64, name: &str, output: &str, is_error: bool) -> EventRecord {
        event(
            seq,
            "worker",
            AgentEvent::ToolResult {
                name: name.to_owned(),
                output: output.to_owned(),
                is_error,
            },
        )
    }

    fn completed(seq: i64) -> EventRecord {
        event(
            seq,
            "worker",
            AgentEvent::Completed {
                summary: Some("done".to_owned()),
            },
        )
    }

    #[test]
    fn completed_write_is_verified_and_deduplicated() {
        let events = vec![
            call(
                0,
                "write",
                json!({"file_path": "src/lib.rs", "content": "x"}),
            ),
            result(1, "write", "wrote src/lib.rs", false),
            call(2, "write", json!({"path": "src/lib.rs", "content": "y"})),
            result(3, "write", "wrote src/lib.rs", false),
            completed(4),
        ];

        let checkpoint = extract_recovery_checkpoint("run-1", &events);

        assert_eq!(checkpoint.run_id, "run-1");
        assert_eq!(checkpoint.verified_steps.len(), 2);
        assert_eq!(checkpoint.side_effects.len(), 1);
        assert_eq!(checkpoint.side_effects[0].kind, SIDE_EFFECT_FILE_WRITE);
        assert_eq!(checkpoint.side_effects[0].target, "src/lib.rs");
        assert_eq!(checkpoint.last_verified_seq, Some(2));
        assert!(checkpoint.completed);
        assert!(!checkpoint.interrupted);
        assert!(is_side_effect_already_applied(
            &checkpoint,
            SIDE_EFFECT_FILE_WRITE,
            "src/lib.rs"
        ));
        assert!(!is_side_effect_already_applied(
            &checkpoint,
            SIDE_EFFECT_FILE_EDIT,
            "src/lib.rs"
        ));
    }

    #[test]
    fn interrupted_mid_turn_call_stays_in_flight() {
        let events = vec![
            call(0, "write", json!({"file_path": "src/a.rs"})),
            result(1, "write", "ok", false),
            call(2, "write", json!({"file_path": "src/b.rs"})),
        ];

        let checkpoint = extract_recovery_checkpoint("run-2", &events);

        assert_eq!(checkpoint.verified_steps.len(), 1);
        assert_eq!(checkpoint.side_effects.len(), 1);
        assert_eq!(checkpoint.in_flight_steps.len(), 1);
        assert_eq!(checkpoint.in_flight_steps[0].seq, 2);
        assert_eq!(checkpoint.in_flight_steps[0].state, StepState::InFlight);
        assert_eq!(
            checkpoint.in_flight_steps[0].target.as_deref(),
            Some("src/b.rs")
        );
        assert!(checkpoint.interrupted);
        assert!(!is_side_effect_already_applied(
            &checkpoint,
            SIDE_EFFECT_FILE_WRITE,
            "src/b.rs"
        ));

        let plan = plan_recovery(&checkpoint);
        assert_eq!(plan.resume_from_seq, 3);
        assert_eq!(plan.in_flight_steps.len(), 1);
        let prompt = build_recovery_prompt(&plan, "Finish the feature.");
        assert!(prompt.contains("In-flight steps"));
        assert!(prompt.contains("src/b.rs"));
        assert!(prompt.contains("Finish the feature."));
    }

    #[test]
    fn failed_tool_call_is_not_verified() {
        let events = vec![
            call(
                0,
                "bash",
                json!({"command": "git commit -m \"add recovery\""}),
            ),
            result(1, "bash", "nothing to commit", true),
            completed(2),
        ];

        let checkpoint = extract_recovery_checkpoint("run-3", &events);

        assert!(checkpoint.verified_steps.is_empty());
        assert!(checkpoint.side_effects.is_empty());
        assert_eq!(checkpoint.failed_steps.len(), 1);
        assert_eq!(checkpoint.failed_steps[0].state, StepState::Failed);
        assert_eq!(
            checkpoint.failed_steps[0].detail.as_deref(),
            Some("nothing to commit")
        );
        assert!(!is_side_effect_already_applied(
            &checkpoint,
            SIDE_EFFECT_GIT_COMMIT,
            "add recovery"
        ));
        assert!(!checkpoint.interrupted);
    }

    #[test]
    fn distinct_file_and_edit_effects_are_both_kept() {
        let events = vec![
            call(0, "write", json!({"file_path": "src/a.rs"})),
            result(1, "write", "ok", false),
            call(2, "edit", json!({"file_path": "src/a.rs"})),
            result(3, "edit", "ok", false),
            completed(4),
        ];

        let checkpoint = extract_recovery_checkpoint("run-4", &events);

        assert_eq!(checkpoint.side_effects.len(), 2);
        assert!(is_side_effect_already_applied(
            &checkpoint,
            SIDE_EFFECT_FILE_WRITE,
            "src/a.rs"
        ));
        assert!(is_side_effect_already_applied(
            &checkpoint,
            SIDE_EFFECT_FILE_EDIT,
            "src/a.rs"
        ));
    }

    #[test]
    fn empty_history_is_a_clean_start() {
        let checkpoint = extract_recovery_checkpoint("run-empty", &[]);

        assert!(checkpoint.is_empty());
        assert!(checkpoint.verified_steps.is_empty());
        assert!(checkpoint.side_effects.is_empty());
        assert!(checkpoint.in_flight_steps.is_empty());
        assert!(checkpoint.failed_steps.is_empty());
        assert_eq!(checkpoint.last_verified_seq, None);
        assert_eq!(checkpoint.last_event_seq, None);
        assert!(!checkpoint.completed);
        assert!(!checkpoint.interrupted);

        let plan = plan_recovery(&checkpoint);
        assert_eq!(plan.resume_from_seq, 0);
        assert_eq!(plan.last_verified_seq, None);
        assert!(plan.completed_side_effects.is_empty());

        let prompt = build_recovery_prompt(&plan, "Write the parser.");
        assert!(prompt.contains("Write the parser."));
        assert!(prompt.contains("No tool step was verified"));
        assert!(prompt.contains("None were recorded"));
    }

    #[test]
    fn completion_event_marks_run_finished() {
        let events = vec![
            call(0, "read", json!({"path": "README.md"})),
            result(1, "read", "# dingo", false),
            completed(2),
        ];

        let checkpoint = extract_recovery_checkpoint("run-5", &events);

        assert!(checkpoint.completed);
        assert!(!checkpoint.interrupted);
        assert_eq!(checkpoint.verified_steps.len(), 1);
        assert!(checkpoint.side_effects.is_empty());
        assert_eq!(checkpoint.last_event_seq, Some(2));

        let prompt = build_recovery_prompt(&plan_recovery(&checkpoint), "Read README.");
        assert!(prompt.contains("already contains a completion event"));
    }

    #[test]
    fn git_commit_and_merge_are_recognized_from_bash() {
        let events = vec![
            call(0, "bash", json!({"command": "echo git commit -m nope"})),
            result(1, "bash", "git commit -m nope", false),
            call(
                2,
                "bash",
                json!({"command": "cd repo && git -C . commit -m \"fix parser\""}),
            ),
            result(3, "bash", "committed", false),
            call(4, "bash", json!({"command": "git merge feature/recovery"})),
            result(5, "bash", "merged", false),
            completed(6),
        ];

        let checkpoint = extract_recovery_checkpoint("run-6", &events);

        assert_eq!(checkpoint.side_effects.len(), 2);
        assert!(is_side_effect_already_applied(
            &checkpoint,
            SIDE_EFFECT_GIT_COMMIT,
            "fix parser"
        ));
        assert!(is_side_effect_already_applied(
            &checkpoint,
            SIDE_EFFECT_GIT_MERGE,
            "feature/recovery"
        ));
        assert!(!is_side_effect_already_applied(
            &checkpoint,
            SIDE_EFFECT_GIT_COMMIT,
            "nope"
        ));
    }

    #[test]
    fn prompt_lists_completed_effects_and_failed_steps() {
        let events = vec![
            call(0, "write", json!({"file_path": "src/parser.rs"})),
            result(1, "write", "ok", false),
            call(2, "bash", json!({"command": "cargo test"})),
            result(3, "bash", "error[E0308]", true),
            call(4, "edit", json!({"file_path": "src/parser.rs"})),
            completed(5),
        ];

        let checkpoint = extract_recovery_checkpoint("run-7", &events);
        let prompt = build_recovery_prompt(&plan_recovery(&checkpoint), "Fix the parser.");

        assert!(prompt.contains("You are resuming an interrupted Dingo run (`run-7`)"));
        assert!(prompt.contains("Do not perform them again"));
        assert!(prompt.contains("file_write -> src/parser.rs"));
        assert!(prompt.contains("Failed steps"));
        assert!(prompt.contains("error[E0308]"));
        assert!(prompt.contains("In-flight steps"));
        assert!(prompt.contains("src/parser.rs"));
    }

    #[test]
    fn orphan_result_is_ignored() {
        let events = vec![result(0, "write", "ok", false), completed(1)];

        let checkpoint = extract_recovery_checkpoint("run-8", &events);

        assert!(checkpoint.verified_steps.is_empty());
        assert!(checkpoint.side_effects.is_empty());
        assert!(checkpoint.failed_steps.is_empty());
        assert!(checkpoint.completed);
    }

    #[test]
    fn checkpoint_round_trips_through_json() {
        let events = vec![
            call(0, "write", json!({"file_path": "src/a.rs"})),
            result(1, "write", "ok", false),
            call(2, "bash", json!({"command": "git commit -m done"})),
        ];

        let checkpoint = extract_recovery_checkpoint("run-9", &events);
        let json = serde_json::to_string(&checkpoint).expect("checkpoint serializes");
        let restored: super::RecoveryCheckpoint =
            serde_json::from_str(&json).expect("checkpoint deserializes");

        assert_eq!(restored, checkpoint);
        assert_eq!(restored.side_effects.len(), 1);
        assert_eq!(restored.in_flight_steps.len(), 1);
    }

    #[test]
    fn long_targets_match_after_the_same_clipping() {
        let long_path = format!("src/{}.rs", "a".repeat(400));
        let events = vec![
            call(0, "write", json!({"file_path": long_path.clone()})),
            result(1, "write", "ok", false),
        ];
        let checkpoint = extract_recovery_checkpoint("run-11", &events);

        assert_eq!(checkpoint.side_effects.len(), 1);
        assert_eq!(checkpoint.side_effects[0].target.chars().count(), 240);
        assert!(is_side_effect_already_applied(
            &checkpoint,
            SIDE_EFFECT_FILE_WRITE,
            &long_path
        ));
    }

    #[test]
    fn empty_kind_or_target_never_matches() {
        let events = vec![
            call(0, "write", json!({"file_path": "src/a.rs"})),
            result(1, "write", "ok", false),
        ];
        let checkpoint = extract_recovery_checkpoint("run-10", &events);

        assert!(!is_side_effect_already_applied(&checkpoint, "", "src/a.rs"));
        assert!(!is_side_effect_already_applied(
            &checkpoint,
            SIDE_EFFECT_FILE_WRITE,
            "   "
        ));
        assert!(is_side_effect_already_applied(
            &checkpoint,
            "FILE_WRITE",
            " src/a.rs "
        ));
    }
}
