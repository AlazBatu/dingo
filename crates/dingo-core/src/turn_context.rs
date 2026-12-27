//! What Dingo tells an agent in front of a message: the time, which roles there are, what other
//! sessions do. A CLI keeps every message in its conversation, so what an agent has already heard
//! there and what still holds is not said again.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::adapter::ProviderId;
use crate::engine::TURN_CONTEXT;

struct Section {
    /// What the agent reads when the section is gone.
    name: &'static str,
    text: String,
    /// Stands behind the closing mark, as the words of a bot profile do.
    behind: bool,
}

pub(crate) struct TurnContext {
    time: String,
    sections: Vec<Section>,
}

/// The conversation that has heard something. In any other one nothing is known.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Listener {
    pub session: String,
    pub provider: ProviderId,
    pub model: Option<String>,
}

/// The sections that a conversation has heard, each as the hash of its text.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Heard {
    listener: Listener,
    sections: BTreeMap<String, String>,
}

impl TurnContext {
    pub fn new(time: String) -> Self {
        Self {
            time,
            sections: Vec::new(),
        }
    }

    pub fn push(&mut self, name: &'static str, text: &str) {
        self.add(name, text, false);
    }

    pub fn push_behind(&mut self, name: &'static str, text: &str) {
        self.add(name, text, true);
    }

    fn add(&mut self, name: &'static str, text: &str, behind: bool) {
        let text = text.trim().to_owned();
        if !text.is_empty() {
            self.sections.push(Section { name, text, behind });
        }
    }

    /// Everything, for a conversation that has heard nothing yet.
    pub fn full(&self) -> String {
        self.render(None, |_| true)
    }

    /// The time, and what differs from what the conversation has heard.
    pub fn since(&self, heard: &Heard) -> String {
        let is_new = |section: &Section| {
            heard.sections.get(section.name)
                != Some(&crate::trust::sha256_hex(section.text.as_bytes()))
        };
        let gone: Vec<&str> = heard
            .sections
            .keys()
            .map(String::as_str)
            .filter(|name| self.sections.iter().all(|section| section.name != *name))
            .collect();
        let mut note = if self.sections.iter().any(is_new) {
            "Each part below replaces the earlier one. The rest of the earlier context still holds."
        } else {
            "The earlier context still holds."
        }
        .to_owned();
        if !gone.is_empty() {
            note.push_str(&format!(
                "\nNo longer there, so do not rely on what was said about it: {}.",
                gone.join(", ")
            ));
        }
        self.render(Some(&note), is_new)
    }

    fn render(&self, note: Option<&str>, shows: impl Fn(&Section) -> bool) -> String {
        let shown = |behind: bool| {
            let sections = self.sections.iter().filter(move |s| s.behind == behind);
            sections.filter(|s| shows(s)).map(|s| s.text.as_str())
        };
        let inside: Vec<&str> = std::iter::once(self.time.as_str())
            .chain(note)
            .chain(shown(false))
            .collect();
        let mut out = format!(
            "{}\n{}\n{}",
            TURN_CONTEXT.0,
            inside.join("\n\n"),
            TURN_CONTEXT.1
        );
        for text in shown(true) {
            out.push('\n');
            out.push_str(text);
        }
        out
    }

    pub fn heard_by(&self, listener: Listener) -> Heard {
        let hash = |s: &Section| {
            let hash = crate::trust::sha256_hex(s.text.as_bytes());
            (s.name.to_owned(), hash)
        };
        Heard {
            listener,
            sections: self.sections.iter().map(hash).collect(),
        }
    }
}

impl Heard {
    /// Takes what a conversation of this run has heard. It has to be [kept](Self::keep) again when
    /// the turn ends well, so a turn that fails, is stopped or never ends leaves nothing to rely on.
    pub fn take(data_dir: &Path, run_id: &str) -> Option<Self> {
        let path = file(data_dir, run_id);
        let raw = fs::read(&path).ok()?;
        fs::remove_file(&path).ok()?;
        serde_json::from_slice(&raw).ok()
    }

    pub fn is_of(&self, listener: &Listener) -> bool {
        self.listener == *listener
    }

    /// Without the file the next message says everything, so an error does no harm.
    pub fn keep(&self, data_dir: &Path, run_id: &str) {
        let path = file(data_dir, run_id);
        let folder = path.parent().map_or(Ok(()), fs::create_dir_all);
        if let (Ok(()), Ok(raw)) = (folder, serde_json::to_vec(self)) {
            let _ = fs::write(path, raw);
        }
    }

    pub fn forget(data_dir: &Path, run_id: &str) {
        let _ = fs::remove_file(file(data_dir, run_id));
    }
}

fn file(data_dir: &Path, run_id: &str) -> PathBuf {
    data_dir.join("turn-context").join(format!("{run_id}.json"))
}
