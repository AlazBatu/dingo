//! What the CLIs that keep a conversation open over stdin and stdout have in common: a question of
//! the CLI reaches the user, and the turn goes on with the answer.
use super::{AdapterError, AgentEvent, ProviderId};
use crate::agent_commands::AgentCommand;
use crate::permissions::{ApprovalRequest, EffectClass, PermissionDecision};
use crate::providers::modes::Mode;
use crate::security::redact_secrets;
use crate::tools::{current_run_context, ToolRunContext};
use base64::Engine as _;
use serde_json::{json, Value};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::ChildStdin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Sender};
use std::time::Duration;

/// One message to an agent, with the settings that a running conversation can still change.
#[derive(Clone)]
pub(super) struct Ask {
    pub prompt: String,
    pub pictures: Vec<(&'static str, PathBuf)>,
    pub mode: Mode,
    pub model: Option<String>,
    pub effort: Option<String>,
    /// The command of the CLI that the prompt calls, and what comes after its name.
    pub command: Option<(AgentCommand, String)>,
}

pub(super) trait Dialog {
    /// Starts the conversation. [`Self::ask`] came before.
    fn open(&mut self, input: Input) -> Result<(), AdapterError>;

    /// The next message. Goes out at once when the conversation is open.
    fn ask(&mut self, ask: Ask);

    /// Passes on what the user writes while the agent works. `false` when the CLI cannot take it
    /// before its turn ends.
    fn add(&mut self, _text: &str) -> bool {
        false
    }

    /// The session of the CLI, once it has named it.
    fn session(&self) -> Option<&str>;

    /// Says goodbye, so that the CLI ends by itself.
    fn close(&mut self);

    /// A line that came while no message was open.
    fn between(&mut self, _line: String) {}

    /// Whether the CLI has begun a turn that nobody asked for. Its lines wait.
    fn began_by_itself(&self) -> bool {
        false
    }

    /// The lines of that turn so far.
    fn waiting_lines(&mut self) -> Vec<String> {
        Vec::new()
    }

    /// How long the CLI is silent at the end of a turn that it does not say has ended.
    fn ends_with_silence(&self) -> Option<Duration> {
        None
    }

    /// Nothing came for a moment, which can have a reason that the CLI writes elsewhere.
    fn quiet(&mut self, _emit: &mut dyn FnMut(AgentEvent)) {}

    /// Whether the CLI says that something still runs in the background.
    fn has_work(&self) -> bool {
        false
    }

    /// Handles one line. `true` when the turn is over. `waiting` is set while the user has a
    /// question in front of them, which counts against no time limit.
    fn receive(
        &mut self,
        line: &str,
        waiting: &AtomicBool,
        emit: &mut dyn FnMut(AgentEvent),
    ) -> Result<bool, AdapterError>;
}

/// The stdin of the CLI, one JSON message per line. A thread writes them, since the CLI may write a
/// lot itself before it reads. Dropping this closes the stdin.
pub(super) struct Input(Sender<String>);

impl Input {
    pub(super) fn new(mut stdin: ChildStdin) -> Self {
        let (lines, queue) = channel::<String>();
        std::thread::spawn(move || {
            for line in queue {
                if stdin
                    .write_all(line.as_bytes())
                    .and_then(|()| stdin.flush())
                    .is_err()
                {
                    break;
                }
            }
        });
        Self(lines)
    }

    /// A CLI that has ended reads nothing any more, which the end of its output says better.
    pub(super) fn send(&mut self, message: &Value) {
        let _ = self.0.send(format!("{message}\n"));
    }
}

pub(super) fn mode(cli: ProviderId) -> Mode {
    match current_run_context() {
        Some(ctx) => crate::providers::modes::for_run(&ctx, cli),
        None => Mode::Ask,
    }
}

/// A call the CLI wants a yes for.
pub(super) struct Call<'a> {
    /// The name in Dingo's own terms, so that the rules of the project apply.
    pub name: &'a str,
    pub input: Value,
    /// What the user reads.
    pub summary: String,
    pub shown: Value,
    /// The CLI weighed the call by its own rules first, so what it asks about is for the user.
    pub judged: bool,
}

/// Whether this call may run. The CLI has decided to ask, so the user decides, except where a rule
/// of the project or Dingo's own protection already says no.
pub(super) fn allowed(
    call: Call<'_>,
    mode: Mode,
    cwd: &Path,
    waiting: &AtomicBool,
) -> Result<(), String> {
    let ctx = current_run_context().ok_or("there is no run")?;
    if let Some(reason) = refused(&ctx, call.name, &call.input, cwd) {
        return Err(reason);
    }
    let effect = crate::permissions::effect_class(call.name, &call.input, Some(cwd));
    let listed =
        || crate::permissions::matches_ask_rule(&ctx.permission_policy, call.name, &call.input);
    let asks = match mode {
        Mode::Plan if effect != EffectClass::Read => {
            return Err("This session may only read.".to_owned())
        }
        Mode::Full => false,
        _ if call.judged || listed() => true,
        Mode::Plan => false,
        Mode::Ask => !crate::permissions::only_looks_around(call.name, &call.input, cwd),
        Mode::Auto | Mode::Edits => !matches!(effect, EffectClass::Read | EffectClass::LocalWrite),
    };
    if !asks {
        return Ok(());
    }
    let handler = ctx
        .approval_handler
        .as_ref()
        .ok_or("nobody is there to approve this")?;
    waiting.store(true, Ordering::Release);
    let yes = handler(ApprovalRequest {
        request_id: uuid::Uuid::new_v4().to_string(),
        run_id: ctx.run_id,
        tool_name: call.name.to_owned(),
        summary: redact_secrets(&call.summary),
        input_preview: redact_secrets(&call.shown.to_string()),
        input_json: call.input.to_string(),
    });
    waiting.store(false, Ordering::Release);
    if yes {
        Ok(())
    } else {
        Err("The user said no.".to_owned())
    }
}

/// The path of an edit that needs the most care, since only one is judged.
pub(super) fn riskiest<'a>(paths: &[&'a str], cwd: &Path) -> Option<&'a str> {
    let plain = |path: &&str| {
        let input = json!({ "path": path });
        crate::permissions::effect_class("edit", &input, Some(cwd)) == EffectClass::LocalWrite
            && current_run_context().is_some_and(|ctx| refused(&ctx, "edit", &input, cwd).is_none())
    };
    let risky = paths.iter().find(|path| !plain(path));
    risky.or(paths.first()).copied()
}

/// What no answer of the user can allow.
fn refused(ctx: &ToolRunContext, name: &str, input: &Value, cwd: &Path) -> Option<String> {
    let control = crate::permissions::ControlPaths::new(
        &ctx.data_dir,
        &ctx.project_root,
        crate::config::user_home_dir().as_deref(),
    );
    let policy = &ctx.permission_policy;
    crate::permissions::actor_tool_denial(&ctx.actor, policy, cwd, &control, name, input).or_else(
        || match crate::permissions::evaluate_permission_in_workspace(policy, cwd, name, input) {
            // `Mode` covers a read-only run, and knows which calls only read.
            PermissionDecision::Deny(_)
                if policy.mode == crate::permissions::PermissionMode::ReadOnly =>
            {
                None
            }
            PermissionDecision::Deny(reason) => Some(reason),
            _ => None,
        },
    )
}

/// The pictures that `prompt` names as `[image: path]`, as long as they came with a message.
pub(crate) fn pictures(prompt: &str, readable: &[PathBuf]) -> Vec<(&'static str, PathBuf)> {
    let readable = readable.iter().filter_map(|dir| dir.canonicalize().ok());
    let readable: Vec<PathBuf> = readable.collect();
    let mut found = pictures_anywhere(prompt);
    found.retain(|(_, path)| readable.iter().any(|dir| path.starts_with(dir)));
    found
}

/// The pictures that `text` names, wherever they are. Only for the output of a tool that may read
/// them. There is no folder that holds them all: on Windows each drive has a root of its own.
pub(crate) fn pictures_anywhere(text: &str) -> Vec<(&'static str, PathBuf)> {
    const MAX_BYTES: u64 = 5 * 1024 * 1024;
    text.split("[image: ")
        .skip(1)
        .filter_map(|rest| rest.split_once(']'))
        .filter_map(|(path, _)| {
            let path = std::fs::canonicalize(path.trim()).ok()?;
            let kind = match path.extension()?.to_str()?.to_ascii_lowercase().as_str() {
                "png" => "image/png",
                "jpg" | "jpeg" => "image/jpeg",
                "gif" => "image/gif",
                "webp" => "image/webp",
                _ => return None,
            };
            if std::fs::metadata(&path).ok()?.len() > MAX_BYTES {
                return None;
            }
            Some((kind, path))
        })
        .collect()
}

/// What a CLI lists as its commands.
pub(super) fn listed_commands<'a>(
    listed: impl IntoIterator<Item = &'a Value>,
) -> Vec<AgentCommand> {
    let text = |value: &Value| value.as_str().map(str::to_owned);
    listed
        .into_iter()
        .filter_map(|command| {
            Some(AgentCommand {
                name: text(&command["name"])?,
                description: text(&command["description"]).unwrap_or_default(),
                path: text(&command["path"]),
            })
        })
        .collect()
}

const SHORTENED: &str = "shortened what it remembers of it.";

/// Tells the user that the CLI made room in its context, since it can forget details.
pub fn shortened(who: &str) -> AgentEvent {
    AgentEvent::Notice {
        text: format!("The conversation became long, so {who} {SHORTENED}"),
        again: true,
    }
}

/// Whether `event` is [`shortened`].
pub(crate) fn is_shortened(event: &AgentEvent) -> bool {
    matches!(event, AgentEvent::Notice { text, .. } if text.ends_with(SHORTENED))
}

/// Tells the user why nothing happens while the CLI asks its service again. `said` is the error in
/// the words of the CLI.
pub(super) fn keeps_trying(who: &str, status: Option<u64>, said: &str) -> AgentEvent {
    let trouble = match status {
        _ if said.to_lowercase().contains("overloaded") => "is overloaded".to_owned(),
        Some(503 | 529) => "is overloaded".to_owned(),
        Some(429) => "takes no more requests for the moment".to_owned(),
        Some(status) => format!("answers with error {status}"),
        None => "does not answer".to_owned(),
    };
    AgentEvent::Notice {
        text: format!("The service of {who} {trouble}. {who} keeps trying, and goes on by itself."),
        again: true,
    }
}

/// The result of a subagent that works on when its lead has ended the answer.
pub(super) const STILL_WORKS: &str = "Still at work when this answer ended.";

/// Shows the list of steps an agent keeps for itself.
pub(super) fn todo_list(todos: Vec<Value>, emit: &mut dyn FnMut(AgentEvent)) {
    let name = "todo_write".to_owned();
    emit(AgentEvent::ToolCall {
        name: name.clone(),
        input: json!({ "todos": todos }),
    });
    emit(AgentEvent::ToolResult {
        name,
        output: String::new(),
        is_error: false,
    });
}

/// Copies a picture that an agent made to the other pictures of its run. The page shows only
/// those, and deleting the run deletes them.
pub(super) fn keep_picture(made: &Path) -> Option<PathBuf> {
    let run = crate::tools::current_run_context()?;
    let kind = made.extension()?.to_str()?.to_ascii_lowercase();
    let folder = run.data_dir.join("attachments").join(&run.run_id);
    let kept = folder.join(format!("made-{}.{kind}", uuid::Uuid::new_v4().simple()));
    std::fs::create_dir_all(&folder).ok()?;
    crate::sandbox::copy_file(made, &kept).ok()?;
    Some(kept)
}

pub(crate) fn as_base64(picture: &Path) -> Option<String> {
    let bytes = crate::sandbox::read_file(picture).ok()?;
    Some(base64::engine::general_purpose::STANDARD.encode(bytes))
}

/// Keeps what the user wrote for the next turn, when the CLI could not take it in this one.
pub(super) fn later(text: &str) {
    let Some(ctx) = current_run_context() else {
        return;
    };
    let _ = crate::inbox::enqueue_message_with_status(
        &ctx.data_dir,
        &ctx.run_id,
        &format!("unheard-{}", uuid::Uuid::new_v4()),
        crate::inbox::DeliveryLane::Steer,
        &format!("The user wrote while you were working:\n{text}"),
        true,
        crate::clock::now_ms(),
    );
}

/// Text that arrives a few letters at a time, put together so that the chat does not store a row
/// for each piece.
#[derive(Default)]
pub(crate) struct Pieces {
    text: String,
    thought: String,
}

impl Pieces {
    /// Some providers send the end of a thought after the first word of the answer, which must
    /// not tear that word apart.
    pub(crate) fn add(&mut self, text: &str, thinking: bool, emit: &mut dyn FnMut(AgentEvent)) {
        const ENOUGH: usize = 80;
        if thinking {
            self.thought.push_str(text);
            return;
        }
        self.text.push_str(text);
        if self.text.len() >= ENOUGH || self.text.ends_with('\n') {
            self.flush(emit);
        }
    }

    pub(crate) fn flush(&mut self, emit: &mut dyn FnMut(AgentEvent)) {
        let thought = std::mem::take(&mut self.thought);
        if !thought.is_empty() {
            emit(AgentEvent::Thinking { text: thought });
        }
        let text = std::mem::take(&mut self.text);
        if !text.is_empty() {
            emit(AgentEvent::TextDelta { text });
        }
    }
}

/// Puts the questions an agent asked in front of the user and waits for the answers.
pub(super) fn answers(questions: &Value, waiting: &AtomicBool) -> Result<Value, String> {
    let ctx = current_run_context().ok_or("there is no run")?;
    if ctx.approval_handler.is_none() {
        return Err("Nobody is there to answer. Decide yourself and say so.".to_owned());
    }
    waiting.store(true, Ordering::Release);
    let answers = crate::store::decisions::ask_and_wait(&ctx, questions);
    waiting.store(false, Ordering::Release);
    answers.map(|answers| json!(answers))
}

const YES: &str = "Yes";
const NO: &str = "No";

/// Answers a form that an agent or one of its MCP servers put up. Each field becomes a question.
pub(super) fn form(params: &Value, waiting: &AtomicBool) -> Value {
    const OWN_WORDS: &str = "_custom";
    let Some(fields) = params["requestedSchema"]["properties"].as_object() else {
        return json!({"action":"decline"});
    };
    let message = params["message"].as_str().unwrap_or_default().trim();
    if fields.is_empty() {
        let question = json!([{"question":message,"options":[{"label":YES},{"label":NO}]}]);
        let said = answers(&question, waiting).unwrap_or_default();
        return if !message.is_empty() && said[message] == YES {
            json!({"action":"accept","content":{}})
        } else {
            json!({"action":"decline"})
        };
    }
    // OpenCode has a second field for an answer in the user's own words.
    let own_words =
        |key: &str| Some(format!("{key}{OWN_WORDS}")).filter(|key| fields.contains_key(key));
    let mut questions = Vec::new();
    for (key, field) in fields {
        let base = key.strip_suffix(OWN_WORDS);
        if base.is_some_and(|base| fields.contains_key(base)) {
            continue;
        }
        let many = field["type"] == "array";
        let list = if many { &field["items"] } else { field };
        let mut options: Vec<Value> = ["oneOf", "anyOf", "enum"]
            .iter()
            .find_map(|kind| list[*kind].as_array())
            .into_iter()
            .flatten()
            .map(|choice| {
                let value = choice["const"].as_str().or_else(|| choice.as_str());
                json!({"label":value,"description":choice["description"].as_str().unwrap_or_default()})
            })
            .collect();
        if field["type"] == "boolean" {
            options = vec![json!({ "label": YES }), json!({ "label": NO })];
        }
        let text = ["description", "title"]
            .iter()
            .find_map(|k| field[*k].as_str())
            .unwrap_or(key);
        // What the form is about belongs to its first question.
        let text = if questions.is_empty() && !message.is_empty() && message != text {
            format!("{message}\n\n{text}")
        } else {
            text.to_owned()
        };
        questions.push(json!({"key":key,"question":text,"options":options,"multiSelect":many}));
    }
    let Ok(said) = answers(&json!(questions), waiting) else {
        return json!({"action":"decline"});
    };
    let mut content = serde_json::Map::new();
    for question in &questions {
        let key = question["key"].as_str().unwrap_or_default();
        let answer = said[question["question"].as_str().unwrap_or_default()]
            .as_str()
            .unwrap_or_default();
        let options = question["options"].as_array().into_iter().flatten();
        let labels: Vec<&str> = options.filter_map(|o| o["label"].as_str()).collect();
        let value = match fields[key]["type"].as_str() {
            Some("array") => json!(answer.split(", ").collect::<Vec<_>>()),
            Some("boolean") => json!(answer == YES),
            Some("integer") => json!(answer.trim().parse::<i64>().ok()),
            Some("number") => json!(answer.trim().parse::<f64>().ok()),
            _ => json!(answer),
        };
        if value.is_null() {
            return json!({"action":"decline"});
        }
        match own_words(key) {
            Some(other) if !labels.contains(&answer) && question["multiSelect"] != true => {
                content.insert(other, value);
            }
            _ => {
                content.insert(key.to_owned(), value);
            }
        }
    }
    json!({"action":"accept","content":content})
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_pictures_that_came_with_a_message_are_sent() {
        let dir = std::env::temp_dir().join(format!("dingo-pictures-{}", uuid::Uuid::new_v4()));
        let mine = dir.join("mine");
        std::fs::create_dir_all(&mine).unwrap();
        std::fs::write(mine.join("a.png"), "foo").unwrap();
        std::fs::write(mine.join("notes.txt"), "foo").unwrap();
        std::fs::write(dir.join("other.png"), "foo").unwrap();
        let at = |name: &str| format!("[image: {}]", dir.join(name).display());
        let prompt = [
            at("mine/a.png"),
            at("mine/notes.txt"),
            at("other.png"),
            at("mine/../other.png"),
        ]
        .join(" ");
        assert_eq!(
            pictures(&prompt, std::slice::from_ref(&mine)),
            [(
                "image/png",
                std::fs::canonicalize(mine.join("a.png")).unwrap()
            )]
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn pieces_become_lines() {
        let mut events = Vec::new();
        let mut pieces = Pieces::default();
        for (text, thinking) in [
            ("so ", true),
            ("the", true),
            ("Hel", false),
            ("n", true),
            ("lo\n", false),
            ("end", false),
        ] {
            pieces.add(text, thinking, &mut |event| events.push(event));
        }
        pieces.flush(&mut |event| events.push(event));
        let text = |text: &str| AgentEvent::TextDelta { text: text.into() };
        let thought = AgentEvent::Thinking {
            text: "so then".into(),
        };
        assert_eq!(events, [thought, text("Hello\n"), text("end")]);
    }
}
