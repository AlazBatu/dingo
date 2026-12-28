//! Notices an agent that goes in circles: the same call with the same error again and again, or
//! two calls that take turns and never give anything new.
use super::AgentEvent;
use serde_json::Value;
use std::hash::{DefaultHasher, Hash, Hasher};

/// After so many equal errors in a row the agent hears of it, and after so many its turn ends.
const ERRORS: Limits = Limits { warn: 2, stop: 4 };
/// The same for rounds of two calls.
const ROUNDS: Limits = Limits { warn: 2, stop: 4 };

struct Limits {
    warn: usize,
    stop: usize,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Brake {
    Warn(String),
    Stop(String),
}

struct Step {
    call: u64,
    result: u64,
    is_error: bool,
    says_nothing: bool,
    shown: String,
}

impl Step {
    fn is(&self, other: &Self) -> bool {
        (self.call, self.result, self.is_error) == (other.call, other.result, other.is_error)
    }
}

#[derive(Default)]
pub(super) struct Circles {
    open: Vec<(String, Value)>,
    done: Vec<Step>,
}

impl Circles {
    pub(super) fn see(&mut self, event: &AgentEvent) -> Option<Brake> {
        match event {
            AgentEvent::ToolCall { name, input } => {
                self.open.push((name.clone(), input.clone()));
                None
            }
            AgentEvent::ToolResult {
                name,
                output,
                is_error,
            } => {
                let at = self.open.iter().position(|(open, _)| open == name);
                let call = at.map(|at| self.open.remove(at));
                // Waiting is the reason for doing the same again.
                let Some((name, input)) = call.filter(|(name, input)| !waits(name, input)) else {
                    self.done.clear();
                    return None;
                };
                self.done.push(Step {
                    call: hash(&(&name, input.to_string())),
                    result: hash(output),
                    is_error: *is_error,
                    says_nothing: output.trim().is_empty(),
                    shown: shown(&name, &input),
                });
                let extra = self.done.len().saturating_sub(2 * ROUNDS.stop);
                self.done.drain(..extra);
                self.judge()
            }
            _ => None,
        }
    }

    fn judge(&self) -> Option<Brake> {
        let mut back = self.done.iter().rev();
        let last = back.next()?;
        if last.is_error {
            let errors = 1 + back.take_while(|step| step.is(last)).count();
            if errors >= ERRORS.warn {
                let what = format!("{} gave the same error {errors} times in a row", last.shown);
                return brake(errors, true, &ERRORS, &what);
            }
        }
        let steps = &self.done;
        let before = &steps[steps.len().checked_sub(2)?];
        // Some CLIs do not pass on what a call gave, so it may have been something new.
        if last.call == before.call || (last.says_nothing && before.says_nothing) {
            return None;
        }
        let pairs = steps.iter().rev().zip(steps.iter().rev().skip(2));
        let calls = 2 + pairs.take_while(|(late, early)| late.is(early)).count();
        let what = format!(
            "{} and {} take turns and gave the same results {} times",
            before.shown,
            last.shown,
            calls / 2
        );
        brake(calls / 2, calls % 2 == 0, &ROUNDS, &what)
    }
}

/// `whole` is false in the middle of a round, which was judged at its beginning.
fn brake(times: usize, whole: bool, limits: &Limits, what: &str) -> Option<Brake> {
    if times >= limits.stop {
        Some(Brake::Stop(format!(
            "Dingo stopped the agent because it went in circles: {what}."
        )))
    } else if whole && times == limits.warn {
        Some(Brake::Warn(format!(
            "Dingo noticed that you go in circles: {what}. Find out why before you try again, take another way, or say what stops you. Dingo ends your turn if this goes on."
        )))
    } else {
        None
    }
}

fn hash(value: &impl Hash) -> u64 {
    let mut hasher = DefaultHasher::new();
    value.hash(&mut hasher);
    hasher.finish()
}

fn command(input: &Value) -> Option<String> {
    let command = ["command", "cmd", "CommandLine"]
        .iter()
        .map(|key| &input[*key])
        .find(|value| !value.is_null())?;
    let words = command.as_array().into_iter().flatten();
    let words: Vec<&str> = words.filter_map(Value::as_str).collect();
    Some(command.as_str().map_or(words.join(" "), str::to_owned))
}

fn shown(name: &str, input: &Value) -> String {
    const MAX: usize = 100;
    let input = command(input).unwrap_or_else(|| input.to_string());
    let mut short = crate::output_spill::first_chars(&input, MAX).to_owned();
    if short.len() < input.len() {
        short.push('…');
    }
    format!("`{name}` ({})", crate::security::redact_secrets(&short))
}

/// Whether a call waits for something or looks how it stands.
fn waits(name: &str, input: &Value) -> bool {
    const LOOKS: [&str; 10] = [
        "read_subagent",
        "list_runs",
        "read_run_logs",
        "read_board",
        "read_decisions",
        "bashoutput",
        "taskoutput",
        "taskget",
        "tasklist",
        "write_stdin",
    ];
    const WORDS: [&str; 6] = ["sleep", "wait", "watch", "poll", "until", "monitor"];
    let name = name.to_ascii_lowercase();
    let tool = name.rsplit("__").next().unwrap_or(&name);
    let in_command = |command: String| {
        command
            .split(|c: char| !(c.is_alphanumeric() || c == '_' || c == '-'))
            .any(|word| WORDS.contains(&word.trim_start_matches('-')))
    };
    LOOKS.iter().any(|look| tool.ends_with(look))
        || WORDS.iter().any(|word| tool.contains(word))
        || tool.ends_with("status")
        || command(input).is_some_and(in_command)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// What the brake says to these calls, one after the other: `-`, `warn` or `stop`.
    fn seen(calls: &[(&str, Value, &str, bool)]) -> Vec<&'static str> {
        let mut circles = Circles::default();
        let mut said = Vec::new();
        for (name, input, output, is_error) in calls {
            let name = (*name).to_owned();
            let input = input.clone();
            let call = AgentEvent::ToolCall {
                name: name.clone(),
                input,
            };
            assert_eq!(circles.see(&call), None);
            let result = AgentEvent::ToolResult {
                name,
                output: (*output).to_owned(),
                is_error: *is_error,
            };
            said.push(match circles.see(&result) {
                None => "-",
                Some(Brake::Warn(_)) => "warn",
                Some(Brake::Stop(_)) => "stop",
            });
        }
        said
    }

    fn shell(command: &str) -> Value {
        json!({ "command": command })
    }

    #[test]
    fn the_same_error_warns_and_then_stops() {
        let fails = ("Bash", shell("cargo test"), "error[E0432]", true);
        let calls = vec![fails.clone(); 4];
        assert_eq!(seen(&calls), ["-", "warn", "-", "stop"]);

        let mut helped = calls[..3].to_vec();
        helped.push(("Edit", json!({"file_path":"a.rs"}), "ok", false));
        helped.extend(vec![fails; 2]);
        assert_eq!(seen(&helped), ["-", "warn", "-", "-", "-", "warn"]);
    }

    #[test]
    fn two_calls_in_turn_warn_and_then_stop() {
        let one = ("Read", json!({"file_path":"a.rs"}), "fn a() {}", false);
        let two = ("Bash", shell("cargo check"), "error[E0432]", true);
        let calls: Vec<_> = (0..4).flat_map(|_| [one.clone(), two.clone()]).collect();
        let expected = ["-", "-", "-", "warn", "-", "-", "-", "stop"];
        assert_eq!(seen(&calls), expected);
    }

    #[test]
    fn what_changes_or_waits_is_no_circle() {
        let numbers: Vec<String> = (0..12).map(|n| format!("{n} of 12 done")).collect();
        let quiet = |calls: Vec<(&str, Value, &str, bool)>| {
            let said = seen(&calls);
            assert!(said.iter().all(|said| *said == "-"), "{said:?}");
        };
        // The error is another one each time, or the input is.
        quiet(
            numbers
                .iter()
                .map(|n| ("Bash", shell("make"), n.as_str(), true))
                .collect(),
        );
        quiet(
            numbers
                .iter()
                .map(|n| ("Bash", shell(n), "failed", true))
                .collect(),
        );
        // One of the two in turn gives something new.
        let turns = |other: (&'static str, Value, &'static str, bool)| {
            let test = |n| ("Bash", shell("cargo test"), n, false);
            let numbers = numbers.iter().map(String::as_str);
            numbers
                .flat_map(|n| [other.clone(), test(n)])
                .collect::<Vec<_>>()
        };
        quiet(turns(("Read", json!({"file_path":"a.rs"}), "same", false)));
        // The same call can succeed as often as it likes.
        quiet(vec![("Bash", shell("git status"), "clean", false); 12]);

        for waiting in [
            ("mcp__dingo_session__wait_subagent", json!({"run_id":"x"})),
            ("wait_agent", json!({})),
            ("BashOutput", json!({"bash_id":"1"})),
            ("bash", shell("sleep 5; curl -s localhost:3000")),
            (
                "bash",
                json!({"command":["bash","-lc","gh pr checks --watch"]}),
            ),
            ("command_status", json!({"id":"1"})),
        ] {
            let look = |is_error| (waiting.0, waiting.1.clone(), "not yet", is_error);
            quiet(vec![look(true); 12]);
            let other = ("Read", json!({"file_path":"log"}), "empty", false);
            quiet((0..6).flat_map(|_| [look(false), other.clone()]).collect());
        }
        // A CLI that does not say what its calls gave.
        let silent = |path: &str| ("read", json!({ "path": path }), "", false);
        quiet((0..6).flat_map(|_| [silent("a"), silent("b")]).collect());
    }

    #[test]
    fn calls_that_run_at_the_same_time_keep_their_results() {
        let mut circles = Circles::default();
        for _ in 0..3 {
            for path in ["a", "b", "c"] {
                circles.see(&AgentEvent::ToolCall {
                    name: "Read".to_owned(),
                    input: json!({ "path": path }),
                });
            }
            for path in ["a", "b", "c"] {
                let said = circles.see(&AgentEvent::ToolResult {
                    name: "Read".to_owned(),
                    output: format!("no file {path}"),
                    is_error: true,
                });
                assert_eq!(said, None);
            }
        }
    }
}
