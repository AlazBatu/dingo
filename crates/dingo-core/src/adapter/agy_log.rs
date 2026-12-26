//! What agy does not say over ACP: what a search or a subagent gave, that its service does not answer
//! and that it shortened the conversation. Its log of the conversation has that.

use super::live::{keeps_trying, shortened, STILL_WORKS};
use super::AgentEvent;
use serde_json::Value;
use std::collections::HashSet;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// A long conversation has a long log, and a result is near its end.
const TAIL: u64 = 2 * 1024 * 1024;
const AGY: &str = "Antigravity";
/// agy writes a result shortly after it says that the call is done.
const PATIENCE: Duration = Duration::from_millis(600);

pub(super) struct AgyLog {
    file: PathBuf,
    /// The steps up to here are of earlier work.
    from: Option<u64>,
    taken: HashSet<u64>,
    subagents: Vec<Subagent>,
    /// The length of the log and its last step when [`Self::news`] last read it.
    read: (u64, Option<u64>),
}

/// A call that started subagents, and has its result when they answered.
struct Subagent {
    /// The name of the tool in the chat.
    tool: String,
    ids: Vec<String>,
}

impl AgyLog {
    /// The log of `session`, whose name becomes a part of the path.
    pub(super) fn of(session: &str) -> Option<Self> {
        let plain = |c: char| c.is_ascii_alphanumeric() || c == '-';
        if session.is_empty() || !session.chars().all(plain) {
            return None;
        }
        let home = crate::config::user_home_dir()?;
        let folder = home.join(".gemini/antigravity-cli/brain").join(session);
        Some(Self::at(
            &folder.join(".system_generated/logs/transcript_full.jsonl"),
        ))
    }

    fn at(file: &Path) -> Self {
        let mut log = Self {
            file: file.to_owned(),
            from: None,
            taken: HashSet::new(),
            subagents: Vec::new(),
            read: (0, None),
        };
        log.from = log.steps().last().and_then(number);
        log.read.1 = log.from;
        log
    }

    fn steps(&self) -> Vec<Value> {
        let read = || -> std::io::Result<Vec<u8>> {
            let mut file = std::fs::File::open(&self.file)?;
            let length = file.metadata()?.len();
            file.seek(SeekFrom::Start(length.saturating_sub(TAIL)))?;
            let mut bytes = Vec::new();
            file.take(TAIL).read_to_end(&mut bytes)?;
            Ok(bytes)
        };
        // The first line can be cut off, and agy can still be writing the last one.
        String::from_utf8_lossy(&read().unwrap_or_default())
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .filter(|step| number(step) > self.from)
            .collect()
    }

    /// What the tool `name` gave for `input`. A result is one step, in the order of the calls of
    /// the answer before it.
    fn find(&mut self, name: &str, input: &Value) -> Option<String> {
        let steps = self.steps();
        for answer in &steps {
            let calls = answer["tool_calls"].as_array().into_iter().flatten();
            for (at, call) in (1..).zip(calls) {
                let Some(wanted) = number(answer).map(|step| step + at) else {
                    continue;
                };
                if call["name"] != name || call["args"] != *input || self.taken.contains(&wanted) {
                    continue;
                }
                let step = steps.iter().find(|step| number(step) == Some(wanted))?;
                self.taken.insert(wanted);
                return Some(without_times(step["content"].as_str()?).to_owned());
            }
        }
        None
    }

    /// As [`Self::find`], and waits a moment for agy to write it. `None` when the answer of a
    /// subagent comes later, through [`Self::answered`].
    pub(super) fn result(&mut self, tool: &str, name: &str, input: &Value) -> Option<String> {
        let end = Instant::now() + PATIENCE;
        let found = loop {
            match self.find(name, input) {
                None if Instant::now() < end && self.file.exists() => {
                    std::thread::sleep(Duration::from_millis(30));
                }
                found => break found.unwrap_or_default(),
            }
        };
        let ids = started(&found);
        if ids.is_empty() {
            return Some(found);
        }
        self.subagents.push(Subagent {
            tool: tool.to_owned(),
            ids,
        });
        None
    }

    /// What the user should know since the last time. Reads the log only when it has grown.
    pub(super) fn news(&mut self) -> Vec<AgentEvent> {
        let length = std::fs::metadata(&self.file).map_or(0, |file| file.len());
        if length == self.read.0 {
            return Vec::new();
        }
        let mut steps = self.steps();
        steps.retain(|step| number(step) > self.read.1);
        let last = steps.last();
        self.read = (length, last.and_then(number).or(self.read.1));
        let made_room = steps.iter().any(|step| step["type"] == "CHECKPOINT");
        // agy often gets through at once, and nobody has to know.
        let refused = last.filter(|step| failed_attempts(step) > 1).map(|step| {
            let status = step["error_code"].as_u64().filter(|code| *code >= 400);
            keeps_trying(AGY, status, step["error"].as_str().unwrap_or_default())
        });
        let made_room = made_room.then(|| shortened(AGY));
        made_room.into_iter().chain(refused).collect()
    }

    /// Forgets the subagents of a turn that did not come to its end.
    pub(super) fn forget(&mut self) {
        self.subagents.clear();
    }

    /// The tools whose subagents all answered, with the answers, in the order of the calls. At the end of a turn also those
    /// that still work.
    pub(super) fn answered(&mut self, at_the_end: bool) -> Vec<(String, String)> {
        if self.subagents.is_empty() {
            return Vec::new();
        }
        let messages: Vec<(String, String)> = self
            .steps()
            .iter()
            .filter(|step| step["type"] == "SYSTEM_MESSAGE")
            .flat_map(|step| said(step["content"].as_str().unwrap_or_default()))
            .collect();
        let answer = |id: &String| {
            let mut of_it = messages.iter().rev().filter(|(sender, _)| sender == id);
            of_it.next().map(|(_, text)| text.as_str())
        };
        // The chat gives a result to the oldest open call of its tool.
        let mut done = Vec::new();
        while let Some(subagent) = self.subagents.first() {
            let answers: Vec<Option<&str>> = subagent.ids.iter().map(answer).collect();
            if !at_the_end && answers.iter().any(Option::is_none) {
                break;
            }
            let texts = answers.into_iter().map(|text| text.unwrap_or(STILL_WORKS));
            let text = texts.collect::<Vec<_>>().join("\n\n");
            done.push((self.subagents.remove(0).tool, text));
        }
        done
    }
}

/// How often in a row the service failed, when `step` says that it did.
fn failed_attempts(step: &Value) -> u64 {
    let error = step["error"].as_str().unwrap_or_default();
    let count = error.strip_prefix("API error (attempt ");
    let count = count.and_then(|rest| rest.split(')').next()?.parse().ok());
    count
        .filter(|_| step["type"] == "ERROR_MESSAGE")
        .unwrap_or(0)
}

fn number(step: &Value) -> Option<u64> {
    step["step_index"].as_u64()
}

/// A result begins with two lines about when the tool ran.
fn without_times(content: &str) -> &str {
    let mut rest = content;
    for label in ["Created At: ", "Completed At: "] {
        if rest.starts_with(label) {
            rest = rest.split_once('\n').map_or("", |(_, rest)| rest);
        }
    }
    rest
}

/// The conversations that a call of `invoke_subagent` began.
fn started(result: &str) -> Vec<String> {
    if !result.starts_with("Created the following subagent") {
        return Vec::new();
    }
    result
        .split("\"conversationId\":")
        .skip(1)
        .filter_map(|rest| rest.split('"').nth(1))
        .map(str::to_owned)
        .collect()
}

/// Who wrote what, in a message that agy hands to the model.
fn said(content: &str) -> Vec<(String, String)> {
    content
        .split("[Message] timestamp=")
        .skip(1)
        .filter_map(|message| {
            let (_, rest) = message.split_once("sender=")?;
            let (sender, rest) = rest.split_once(' ')?;
            let (_, text) = rest.split_once("content=")?;
            let text = text.split("\n</SYSTEM_MESSAGE>").next()?;
            Some((sender.to_owned(), text.trim().to_owned()))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn log_file() -> PathBuf {
        std::env::temp_dir().join(format!("dingo-agy-log-{}", uuid::Uuid::new_v4()))
    }

    fn write(file: &Path, steps: &[Value]) {
        let lines: Vec<String> = steps.iter().map(Value::to_string).collect();
        std::fs::write(file, lines.join("\n")).unwrap();
    }

    fn search(query: &str) -> Value {
        json!({"name":"search_web","args":{"query":query}})
    }

    fn gave(step: u64, content: &str) -> Value {
        let content = format!("Created At: 1\nCompleted At: 2\n{content}");
        json!({"step_index":step,"type":"GENERIC","content":content})
    }

    #[test]
    fn each_call_gets_its_own_result_and_an_older_one_counts_for_nothing() {
        let file = log_file();
        let mut steps = vec![
            json!({"step_index":1,"tool_calls":[search("rust")]}),
            gave(2, "old"),
        ];
        write(&file, &steps);
        let mut log = AgyLog::at(&file);
        steps.extend([
            json!({"step_index":3,"tool_calls":[search("rust"),search("zig"),search("rust")]}),
            gave(4, "one"),
            gave(5, "two"),
            gave(6, "three"),
        ]);
        write(&file, &steps);
        let mut result = |query: &str| log.result("id", "search_web", &json!({"query":query}));
        assert_eq!(result("zig").as_deref(), Some("two"));
        assert_eq!(result("rust").as_deref(), Some("one"));
        assert_eq!(result("rust").as_deref(), Some("three"));
        assert_eq!(result("rust").as_deref(), Some(""));
        std::fs::remove_file(file).unwrap();
    }

    #[test]
    fn a_subagent_has_its_result_when_it_answered() {
        let file = log_file();
        let mut log = AgyLog::at(&file);
        let ask = |text: &str| json!({"name":"invoke_subagent","args":{"Prompt":text}});
        let began = |id: &str| {
            format!(
                "Created the following subagent:\n{{\n  \"conversationId\":  \"{id}\"\n}}\nWait."
            )
        };
        let mut steps = vec![
            json!({"step_index":1,"tool_calls":[ask("a"),ask("b")]}),
            gave(2, &began("a-1")),
            gave(3, &began("b-1")),
        ];
        write(&file, &steps);
        for name in ["a", "b"] {
            assert_eq!(
                log.result(name, "invoke_subagent", &json!({"Prompt":name})),
                None
            );
        }
        assert!(log.answered(false).is_empty());
        steps.push(json!({"step_index":4,"type":"SYSTEM_MESSAGE","content":
            "<SYSTEM_MESSAGE>\n[Message] timestamp=1 sender=b-1 priority=HIGH content=PONG\nand more\n</SYSTEM_MESSAGE>"}));
        write(&file, &steps);
        let pair = |call: &str, text: &str| (call.to_owned(), text.to_owned());
        assert!(
            log.answered(false).is_empty(),
            "the answer of b is not for a"
        );
        assert_eq!(
            log.answered(true),
            [pair("a", STILL_WORKS), pair("b", "PONG\nand more")]
        );
        assert!(log.answered(true).is_empty());
        std::fs::remove_file(file).unwrap();
    }

    #[test]
    fn the_user_hears_that_agy_waits_or_shortened_the_conversation() {
        let file = log_file();
        let failed = |step: u64, attempt: u64, code: u64, why: &str| {
            let error = format!("API error (attempt {attempt}): {why}");
            json!({"step_index":step,"type":"ERROR_MESSAGE","error":error,"error_code":code})
        };
        let mut steps = vec![failed(1, 3, 503, "old"), json!({"step_index":2})];
        write(&file, &steps);
        let mut log = AgyLog::at(&file);
        let mut news = |step: Value| {
            steps.push(step);
            write(&file, &steps);
            let texts = log.news().into_iter().map(|event| match event {
                AgentEvent::Notice { text, .. } => text,
                other => format!("{other:?}"),
            });
            texts.collect::<Vec<_>>().join("|")
        };
        assert_eq!(news(failed(3, 1, 503, "Overloaded")), "");
        assert_eq!(
            news(failed(4, 2, 503, "Error 503")),
            "The service of Antigravity is overloaded. Antigravity keeps trying, and goes on by itself."
        );
        // 2 is a code of agy, and no status of a service.
        assert!(news(failed(5, 3, 2, "request failed")).contains("does not answer"));
        assert_eq!(news(json!({"step_index":6,"type":"PLANNER_RESPONSE"})), "");
        assert!(news(json!({"step_index":7,"type":"CHECKPOINT"})).contains("shortened"));
        assert!(log.news().is_empty());
        std::fs::remove_file(file).unwrap();
    }

    #[test]
    fn a_session_name_cannot_lead_to_another_folder() {
        assert!(AgyLog::of("../../x").is_none());
        assert!(AgyLog::of("").is_none());
    }
}
