//! The agent that Dingo leads itself, for every provider that offers a model behind an address.
//!
//! There is one loop: ask the model, show what it writes, run the tools it calls, ask again. How
//! a provider wants its messages is the business of a [`Talk`].
mod chat;
mod cloud_code;
mod messages;
mod stream;

use crate::adapter::live::{as_base64, pictures, pictures_anywhere, Pieces};
use crate::adapter::{AdapterError, AdapterRequest, AgentEvent, CliAdapter};
use crate::config::{EffortLevel, TimeoutsConfig};
use crate::credentials::{
    api_sessions_dir, load_api_session_history, save_api_session_history, truncate_tool_output,
    validate_session_id, ApiSessionHistory, MAX_TOOL_OUTPUT_BYTES,
};
use crate::permissions::PermissionMode;
use crate::providers::modes::Mode;
use crate::providers::{Provider, ProviderId, Wire};
use crate::tools::{current_run_context, enter_run_context, execute_tool, is_run_cancelled};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const SYSTEM_PROMPT: &str = "You are a coding agent. You work in the folder of a project with the tools you are given. \
Read before you change, keep each change to what the request needs, and check it with the tests or the build before you finish. \
Start a server or another command that does not end by itself with `background`. \
When you are done, say in a few plain sentences what you did and what you could not do.";

/// More rounds than the budget of tool calls allows, so that the model can still sum up.
const GRACE: usize = 8;
const ROUNDS_WITHOUT_RUN: usize = 88;
const ROUNDS_WITHOUT_BUDGET: usize = 1000;
/// How often an answer that reached its length limit goes on.
const MAX_CONTINUATIONS: usize = 3;
/// How often one request is sent again after a failure that passes.
const MAX_RETRIES: u32 = 3;

type Picture = (&'static str, PathBuf);
type Emit<'a> = dyn FnMut(AgentEvent) + 'a;

/// A tool that the model wants to run.
#[derive(Debug, Clone, PartialEq)]
struct Call {
    id: String,
    name: String,
    /// `Err` when what the model wrote is not JSON.
    input: Result<Value, String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum End {
    /// The model has said what it wants to say, or calls tools.
    Turn,
    /// The answer reached its length limit.
    CutOff,
    /// The provider wants to be asked again with the same conversation.
    Paused,
    Refused,
}

/// What the model answered.
struct Reply {
    /// As it goes back to the provider with the next request.
    message: Value,
    text: String,
    calls: Vec<Call>,
    end: End,
    /// The size of the conversation so far, in tokens.
    size: u64,
}

struct Question<'a> {
    system: &'a str,
    history: &'a [Value],
}

/// How a provider wants to be spoken to.
trait Talk {
    /// The model that answers.
    fn model(&self) -> &str;

    /// The address, the headers and the body of a request.
    fn request(&self, question: &Question) -> Result<stream::Post, AdapterError>;

    /// Adds one event of a streamed answer to `body`, which grows into the answer that the
    /// provider would send at once. Text goes to `pieces` as it comes.
    fn event(&self, body: &mut Value, event: &Value, pieces: &mut Pieces, emit: &mut Emit);

    /// Whether the streamed answer says that it is complete.
    fn is_complete(&self, body: &Value) -> bool;

    /// Reads a whole answer. `shown` says that its text has reached the user already.
    fn reply(&self, body: Value, shown: bool, emit: &mut Emit) -> Result<Reply, AdapterError>;

    /// A message of the user.
    fn user(&self, text: &str, pictures: &[(&'static str, String)]) -> Value;

    /// What the tools gave back.
    fn results(&self, results: &[(&Call, String, bool)]) -> Vec<Value>;

    fn holds_results(&self, message: &Value) -> bool;
}

/// Where a request goes, when it is not where the provider says.
#[derive(Debug, Clone, Default)]
pub struct Route {
    pub address: Option<String>,
    pub key: Option<String>,
}

#[derive(Debug, Clone)]
pub struct NativeAgent {
    provider: &'static Provider,
    model: Option<String>,
    effort: Option<EffortLevel>,
    connect: Duration,
    read: Duration,
    route: Route,
    sessions: Option<PathBuf>,
}

impl NativeAgent {
    pub fn new(provider: ProviderId, model: Option<&str>, timeouts: &TimeoutsConfig) -> Self {
        Self {
            provider: provider.provider(),
            model: model
                .map(str::trim)
                .filter(|model| !model.is_empty())
                .map(str::to_owned),
            effort: None,
            connect: Duration::from_secs(timeouts.http_connect_secs.max(1)),
            read: Duration::from_secs(timeouts.http_read_secs.max(1)),
            route: Route::default(),
            sessions: None,
        }
    }

    pub fn with_effort(mut self, effort: Option<EffortLevel>) -> Self {
        self.effort = effort;
        self
    }

    /// Sends the requests somewhere else, with another key.
    pub fn with_route(mut self, route: Route) -> Self {
        self.route = route;
        self
    }

    /// Keeps the conversations in `folder`.
    pub fn with_sessions(mut self, folder: PathBuf) -> Self {
        self.sessions = Some(folder);
        self
    }

    fn talk(&self) -> Result<Box<dyn Talk>, AdapterError> {
        let wire = self.provider.api().map_or(Wire::Chat, |api| api.speaks);
        Ok(match wire {
            Wire::Chat => Box::new(chat::Chat::new(self)?),
            Wire::Messages => Box::new(messages::Messages::new(self)?),
            Wire::CloudCode => Box::new(cloud_code::CloudCode::new(self)?),
        })
    }

    fn address(&self) -> String {
        let own = self.route.address.clone();
        own.unwrap_or_else(|| {
            self.provider
                .api()
                .map_or(String::new(), |api| api.address())
        })
    }

    fn key(&self) -> Result<Option<String>, AdapterError> {
        if let Some(key) = &self.route.key {
            return Ok(Some(key.clone()));
        }
        let Some(env) = self.provider.key_env() else {
            return Ok(None);
        };
        let id = self.provider.id;
        match self.provider.key() {
            Some(key) => Ok(Some(key)),
            None if env.is_empty() => Err(self.failure("this provider is no longer set up")),
            None => Err(self.failure(&format!(
                "missing API key: set {env} or run /key {id} <api-key>"
            ))),
        }
    }

    fn failure(&self, message: &str) -> AdapterError {
        AdapterError::ProcessFailed {
            binary: self.provider.id.name().to_owned(),
            exit_code: None,
            signal: None,
            stderr: message.to_owned(),
        }
    }

    /// The size of the model's context, when it is known.
    fn window(&self, model: &str) -> Option<u64> {
        crate::model_catalog::model_info(self.provider.id, model).and_then(|info| info.context)
    }

    /// Asks once more after a failure that passes when the turn has done something already, as long
    /// as the user has seen nothing of the answer.
    fn ask(
        &self,
        talk: &dyn Talk,
        system: &str,
        history: &mut [Value],
        underway: bool,
        emit: &mut Emit,
    ) -> Result<Reply, AdapterError> {
        let mut retries = if underway { 0 } else { MAX_RETRIES };
        let mut shortened = false;
        loop {
            let post = talk.request(&Question { system, history })?;
            let mut said = false;
            let asked = Instant::now();
            let answer = {
                let mut hear = |event| {
                    said = true;
                    emit(event);
                };
                stream::answer(self, talk, post, &mut hear)
            };
            let err = match answer {
                Ok(reply) => return Ok(reply),
                Err(err) if said || is_run_cancelled() => return Err(err),
                Err(err) => err,
            };
            let wait = match &err {
                AdapterError::Transient(_) => Duration::from_secs(1 << retries),
                AdapterError::RateLimited { retry_after, .. } => match retry_after {
                    Some(wait) => *wait,
                    // The engine waits as well, but would begin the turn anew.
                    None if underway => Duration::from_secs(4 << retries),
                    None => return Err(err),
                },
                AdapterError::ProcessFailed { stderr, .. } if !shortened && too_long(stderr) => {
                    shortened = true;
                    forget_old_results(talk, history, 2);
                    continue;
                }
                AdapterError::ProcessFailed { stderr, .. } if refuses_pictures(stderr) => {
                    if !drop_pictures(history) {
                        return Err(err);
                    }
                    continue;
                }
                _ => return Err(err),
            };
            // The engine tries the first request of a turn again itself, says so, and can take
            // another provider. That is also better than to wait for a server that hangs.
            let slow = asked.elapsed() > Duration::from_secs(20);
            if retries >= MAX_RETRIES || wait > Duration::from_secs(20) || slow {
                return Err(err);
            }
            retries += 1;
            if wait >= Duration::from_secs(4) {
                let text = format!(
                    "{} does not answer for the moment. Dingo tries again by itself.",
                    self.provider.label
                );
                emit(AgentEvent::Notice { text, again: true });
            }
            stream::sleep(wait)?;
        }
    }
}

impl CliAdapter for NativeAgent {
    /// The conversation is a file, and only old results of tools are ever cut from it.
    fn keeps_context(&self, session_id: &str, _live: bool) -> bool {
        let folder = self.sessions.clone().or_else(|| api_sessions_dir(None));
        let provider = self.provider.id.name();
        folder.is_some_and(|dir| load_api_session_history(&dir, session_id, provider).is_some())
    }

    fn kind(&self) -> ProviderId {
        self.provider.id
    }

    fn run(
        &self,
        request: &AdapterRequest,
        on_event: &mut dyn FnMut(AgentEvent),
    ) -> Result<(), AdapterError> {
        self.run_with_session(request, None, on_event)
    }

    fn run_with_session(
        &self,
        request: &AdapterRequest,
        resume_session_id: Option<&str>,
        on_event: &mut dyn FnMut(AgentEvent),
    ) -> Result<(), AdapterError> {
        crate::private_run::check_agent(self.kind(), &request.working_dir)?;
        if is_run_cancelled() {
            return Err(AdapterError::Cancelled);
        }
        let talk = self.talk()?;
        let talk = &*talk;
        let mut session = Session::open(self, resume_session_id);
        let context = current_run_context();
        let mode = context
            .as_ref()
            .map(|ctx| crate::providers::modes::for_run(ctx, self.provider.id));
        let _rules = context.clone().zip(mode).map(|(mut ctx, mode)| {
            ctx.permission_policy.never_asks = mode == Mode::Full;
            if mode == Mode::Ask {
                ctx.permission_policy.mode = PermissionMode::Ask;
            }
            enter_run_context(ctx)
        });
        let readable = context
            .as_ref()
            .map(crate::adapter::attachment_folders)
            .unwrap_or_default();
        on_event(AgentEvent::Started {
            cli: self.provider.id,
            model: Some(talk.model().to_owned()),
            session_id: Some(session.id.clone()),
        });
        let system = match request.role_instructions.as_deref().map(str::trim) {
            Some(role) if !role.is_empty() => {
                format!("{SYSTEM_PROMPT}\n\nRole instructions:\n{role}")
            }
            _ => SYSTEM_PROMPT.to_owned(),
        };
        let first = talk.user(
            &request.prompt,
            &encoded(&pictures(&request.prompt, &readable)),
        );
        session.begin(first);
        let window = self.window(talk.model());
        let budget = context.as_ref().map(|ctx| ctx.max_tool_calls as usize);
        let rounds = match budget {
            Some(0) => ROUNDS_WITHOUT_BUDGET,
            Some(calls) => calls.saturating_add(GRACE),
            None => ROUNDS_WITHOUT_RUN,
        };
        let mut said = String::new();
        let mut continued = 0;
        for round in 0..rounds {
            session.save();
            if is_run_cancelled() {
                return Err(AdapterError::Cancelled);
            }
            let answer = self.ask(talk, &system, &mut session.history, round > 0, on_event);
            if round == 0 && matches!(answer, Err(AdapterError::ProcessFailed { .. })) {
                // The provider does not take this message. It would not take it later either.
                session.take_back();
            }
            let reply = answer?;
            if !reply.text.trim().is_empty() {
                said = reply.text.trim().to_owned();
            }
            if reply.end == End::Refused {
                return Err(AdapterError::ExecutionFailed(
                    "Model refused the request".to_owned(),
                ));
            }
            if !reply.message.is_null() {
                session.history.push(reply.message);
            }
            if !reply.calls.is_empty() {
                let (results, seen) = run_tools(&request.working_dir, &reply.calls, on_event);
                let results: Vec<_> = reply
                    .calls
                    .iter()
                    .zip(results)
                    .map(|(call, (output, failed))| (call, output, failed))
                    .collect();
                session.history.extend(talk.results(&results));
                if !seen.is_empty() {
                    let note = "The pictures you read:";
                    session.history.push(talk.user(note, &encoded(&seen)));
                }
            }
            let mut goes_on = !reply.calls.is_empty() || reply.end == End::Paused;
            if reply.end == End::CutOff && reply.calls.is_empty() && continued < MAX_CONTINUATIONS {
                continued += 1;
                goes_on = true;
                let note = "Your answer was cut off. Go on exactly where it stopped.";
                session.history.push(talk.user(note, &[]));
            }
            for text in heard() {
                goes_on = true;
                let pictures = encoded(&pictures(&text, &readable));
                session.history.push(talk.user(&text, &pictures));
            }
            if !goes_on {
                session.open_since = None;
                session.save();
                on_event(AgentEvent::Completed {
                    summary: Some(said).filter(|text| !text.is_empty()),
                });
                return Ok(());
            }
            if window.is_some_and(|window| reply.size > window / 4 * 3) {
                forget_old_results(talk, &mut session.history, 6);
            }
        }
        session.save();
        on_event(AgentEvent::Failed {
            message: format!(
                "tool loop exceeded {rounds} turns (raise [defaults].max_tool_calls to allow more)"
            ),
        });
        Ok(())
    }
}

/// What each call gave back, with whether it failed, and the pictures that were read.
type Results = (Vec<(String, bool)>, Vec<Picture>);

/// Runs the calls one after the other. Each has a result in the end, also when the user stops, or
/// the provider would refuse the conversation from then on. Several subagents of one answer work at
/// the same time.
fn run_tools(folder: &Path, calls: &[Call], emit: &mut Emit) -> Results {
    let waits = |call: &Call| {
        call.name == SPAWN
            && call
                .input
                .as_ref()
                .is_ok_and(|input| input["wait"] != false)
    };
    let together = calls.iter().filter(|call| waits(call)).count() > 1;
    let mut results: Vec<Option<(String, bool)>> = vec![None; calls.len()];
    let mut started = Vec::new();
    let mut seen = Vec::new();
    for (at, call) in calls.iter().enumerate() {
        if is_run_cancelled() {
            results[at] = Some(("The user stopped before this ran.".to_owned(), true));
            continue;
        }
        emit(AgentEvent::ToolCall {
            name: call.name.clone(),
            input: call
                .input
                .clone()
                .unwrap_or_else(|raw| json!({ "input": raw })),
        });
        let (output, is_error) = match &call.input {
            Ok(input) if together && waits(call) => {
                let mut input = input.clone();
                input["wait"] = json!(false);
                let start = execute_tool(folder, SPAWN, &input);
                let answer: Value = serde_json::from_str(&start.output).unwrap_or_default();
                if let Some(id) = answer["child_run_id"].as_str().filter(|_| !start.is_error) {
                    started.push((at, id.to_owned()));
                    continue;
                }
                (start.output, start.is_error)
            }
            Ok(input) => {
                let result = execute_tool(folder, &call.name, input);
                // Only what the tool itself says, not a file that says the same.
                let is_picture = result.output.starts_with("[image: ");
                if call.name == "read" && !result.is_error && is_picture {
                    seen.extend(pictures_anywhere(&result.output));
                }
                (result.output, result.is_error)
            }
            Err(_) => (
                "This call did not run: its arguments are not valid JSON. Send it again, with less text if it was long.".to_owned(),
                true,
            ),
        };
        results[at] = Some(finish(&call.name, &output, is_error, emit));
    }
    for (at, id) in started {
        let result = wait_for(folder, &id);
        results[at] = Some(finish(SPAWN, &result.output, result.is_error, emit));
    }
    (results.into_iter().flatten().collect(), seen)
}

const SPAWN: &str = "spawn_subagent";

/// Shows the result of a call, and returns it as the model gets it.
fn finish(name: &str, output: &str, is_error: bool, emit: &mut Emit) -> (String, bool) {
    let output = truncate_tool_output(output, MAX_TOOL_OUTPUT_BYTES);
    emit(AgentEvent::ToolResult {
        name: name.to_owned(),
        output: output.clone(),
        is_error,
    });
    (output, is_error)
}

/// The result of a subagent that is at work.
fn wait_for(folder: &Path, id: &str) -> crate::tools::ToolOutput {
    // One call waits ten minutes at most.
    const CALLS: usize = 12;
    let ask = || {
        execute_tool(
            folder,
            "wait_subagent",
            &json!({"run_id":id,"timeout_secs":600}),
        )
    };
    let mut last = ask();
    for _ in 1..CALLS {
        let answer: Value = serde_json::from_str(&last.output).unwrap_or_default();
        if last.is_error || answer["timed_out"] != true {
            break;
        }
        last = ask();
    }
    last
}

fn encoded(pictures: &[Picture]) -> Vec<(&'static str, String)> {
    let encode = |(kind, path): &Picture| Some((*kind, as_base64(path)?));
    pictures.iter().filter_map(encode).collect()
}

/// What the user wrote since the last round. The chat shows it where it was heard.
fn heard() -> Vec<String> {
    let Some(ctx) = current_run_context() else {
        return Vec::new();
    };
    let messages = crate::inbox::take_from_user(&ctx.data_dir, &ctx.run_id);
    let texts: Vec<String> = messages.into_iter().map(|message| message.body).collect();
    for text in &texts {
        crate::adapter::show_as_the_users(&ctx, text);
    }
    texts
}

struct Session {
    id: String,
    provider: &'static str,
    folder: Option<PathBuf>,
    history: Vec<Value>,
    /// Where the present turn begins, until it has come to its end.
    open_since: Option<usize>,
}

impl Session {
    fn open(agent: &NativeAgent, resume: Option<&str>) -> Self {
        // Without a run nobody comes back to the conversation.
        let folder = match &agent.sessions {
            Some(folder) => Some(folder.clone()),
            None => current_run_context().and_then(|_| api_sessions_dir(None)),
        };
        let provider = agent.provider.id.name();
        let resume = resume.and_then(validate_session_id);
        let saved = resume
            .zip(folder.as_deref())
            .and_then(|(id, folder)| load_api_session_history(folder, id, provider));
        Self {
            id: resume.map_or_else(|| format!("api-{}", uuid::Uuid::new_v4()), str::to_owned),
            provider,
            folder,
            open_since: saved.as_ref().and_then(|saved| saved.open_since),
            history: saved.map(|saved| saved.messages).unwrap_or_default(),
        }
    }

    /// Adds the message of a turn. A second try of a turn that did not come to its end goes on
    /// where it stood.
    fn begin(&mut self, message: Value) {
        let again = self
            .open_since
            .is_some_and(|at| self.history.get(at) == Some(&message));
        if !again {
            self.open_since = Some(self.history.len());
            self.history.push(message);
        }
    }

    /// Forgets the present turn.
    fn take_back(&mut self) {
        if let Some(at) = self.open_since.take() {
            self.history.truncate(at);
            self.save();
        }
    }

    fn save(&self) {
        if let Some(folder) = &self.folder {
            let saved = ApiSessionHistory {
                provider: self.provider.to_owned(),
                messages: self.history.clone(),
                open_since: self.open_since,
            };
            let _ = save_api_session_history(folder, &self.id, &saved);
        }
    }
}

const LEFT_OUT: &str = "[older output left out]";

/// Makes room in a long conversation: what tools gave back a while ago is the largest part of it
/// and the least useful. The last `keep` messages stay as they are.
fn forget_old_results(talk: &dyn Talk, history: &mut [Value], keep: usize) {
    fn shorten(value: &mut Value) {
        const ENOUGH: usize = 400;
        match value {
            Value::String(text) if text.len() > ENOUGH && !text.ends_with(LEFT_OUT) => {
                let end = (0..=ENOUGH).rev().find(|at| text.is_char_boundary(*at));
                text.truncate(end.unwrap_or(0));
                text.push_str(LEFT_OUT);
            }
            Value::Array(items) => items.iter_mut().for_each(shorten),
            Value::Object(fields) => fields.values_mut().for_each(shorten),
            _ => {}
        }
    }
    let old = history.len().saturating_sub(keep);
    let results = history[..old].iter_mut().filter(|m| talk.holds_results(m));
    results.for_each(shorten);
}

fn too_long(message: &str) -> bool {
    let message = message.to_ascii_lowercase();
    [
        "context length",
        "context_length",
        "context window",
        "too many tokens",
        "prompt is too long",
        "maximum context",
        "maximum number of tokens",
    ]
    .iter()
    .any(|sign| message.contains(sign))
}

fn refuses_pictures(message: &str) -> bool {
    let message = message.to_ascii_lowercase();
    ["image", "vision", "multimodal"]
        .iter()
        .any(|sign| message.contains(sign))
}

/// Takes the pictures out for a model that cannot see. `false` when there were none.
fn drop_pictures(history: &mut [Value]) -> bool {
    let mut dropped = false;
    for message in history {
        for key in ["content", "parts"] {
            if message.get(key).is_none() {
                continue;
            }
            for part in message[key].as_array_mut().into_iter().flatten() {
                if part["type"] == "image_url" || part["type"] == "image" {
                    *part = json!({"type":"text","text":"[a picture that this model cannot see]"});
                    dropped = true;
                } else if part.get("inlineData").is_some() {
                    *part = json!({"text":"[a picture that this model cannot see]"});
                    dropped = true;
                }
            }
        }
    }
    dropped
}

#[cfg(test)]
pub(crate) mod tests;
