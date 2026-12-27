//! The parts of Dingo a person can switch off, place and tune, each declared once.
//!
//! Settings draws itself from [`FEATURES`], so a new part needs one entry here and no new
//! settings screen. A project may override what the user chose for every project.
use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

const FILE: &str = "features.json";

/// One question a feature asks in Settings. The first choice is the default.
pub struct OptionDef {
    pub key: &'static str,
    pub title: &'static str,
    pub choices: &'static [(&'static str, &'static str)],
}

pub struct FeatureDef {
    pub id: &'static str,
    pub title: &'static str,
    pub about: &'static str,
    /// Whether it can be off. If not, Settings shows only its option.
    pub switch: bool,
    pub options: &'static [OptionDef],
}

pub const QUESTIONS: &str = "questions";
pub const ASSUMPTIONS: &str = "assumptions";
pub const FILES: &str = "files";
pub const DIFF_GROUPS: &str = "diff_groups";
pub const PROOF: &str = "proof";
pub const AWAY: &str = "away";
pub const LOAD: &str = "load";
pub const COMPACT: &str = "compact";
pub const NOTIFY: &str = "notify";
pub const RESUME: &str = "resume";
pub const LEAVING: &str = "leaving";

/// What the list of [`ASSUMPTIONS`] is called wherever a person reads it.
pub const DECIDED: &str = "Decided without asking you";

pub const FEATURES: &[FeatureDef] = &[
    FeatureDef {
        id: COMPACT,
        title: "Shorten a long session",
        about: "Dingo replaces the history with a summary before your next message. Sooner uses fewer tokens, later keeps more details. Codex decides this itself.",
        switch: false,
        options: &[OptionDef {
            key: "percent",
            title: "When the model is this full",
            choices: &[
                // No later choice: OpenCode shortens a session itself at 85%.
                ("model", "80% (800k of 1M)"),
                ("60", "60% (600k of 1M)"),
                ("50", "50% (500k of 1M)"),
                ("40", "40% (400k of 1M)"),
                ("30", "30% (300k of 1M)"),
                ("20", "20% (200k of 1M)"),
            ],
        }],
    },
    FeatureDef {
        id: QUESTIONS,
        title: "Questions from agents",
        about: "An agent can ask you to choose, and shows what each choice changes.",
        switch: true,
        options: &[
            OptionDef {
                key: "no_answer",
                title: "When you do not answer",
                choices: &[
                    ("continue", "Continue if it can be undone"),
                    ("wait", "Always wait for me"),
                    ("timeout", "Continue after a while"),
                ],
            },
            OptionDef {
                key: "wait_minutes",
                title: "How long to wait",
                choices: &[
                    ("15", "15 minutes"),
                    ("5", "5 minutes"),
                    ("60", "1 hour"),
                    ("480", "8 hours"),
                ],
            },
        ],
    },
    FeatureDef {
        id: ASSUMPTIONS,
        title: DECIDED,
        about: "Agents list their own decisions, so you can correct them. The Watchdog adds what Hunter did not mention, and Dingo asks Alpha when it forgets, which uses a few tokens.",
        switch: true,
        options: &[],
    },
    FeatureDef {
        id: FILES,
        title: "File preview",
        about: "Opens what a session made or used, such as Word, Excel, PDF and images.",
        switch: true,
        options: &[OptionDef {
            key: "in_chat",
            title: "Files listed under the chat",
            choices: &[
                ("made", "Only what it made"),
                ("all", "What it made and used"),
                ("none", "None"),
            ],
        }],
    },
    FeatureDef {
        id: DIFF_GROUPS,
        title: "Changes by kind",
        about: "Sorts a diff into code, tests, database changes, dependencies and more.",
        switch: true,
        options: &[],
    },
    FeatureDef {
        id: PROOF,
        title: "Proof of the result",
        about: "One line under a finished session: checks that passed, pictures and changed files.",
        switch: true,
        options: &[OptionDef {
            key: "shows",
            title: "How much it shows",
            choices: &[
                ("line", "One line, opens when pressed"),
                ("open", "Everything at once"),
            ],
        }],
    },
    FeatureDef {
        id: AWAY,
        title: "While you were away",
        about: "Lists on the Needs you page what finished since you last looked.",
        switch: true,
        options: &[OptionDef {
            key: "after",
            title: "Counts as away after",
            choices: &[("60", "1 hour"), ("15", "15 minutes"), ("480", "8 hours")],
        }],
    },
    // Windows shows notifications only of apps that registered for them.
    #[cfg(not(windows))]
    FeatureDef {
        id: NOTIFY,
        title: "Notifications",
        about: "Tells you when a session finishes or needs an answer while you look at another app.",
        switch: true,
        options: &[],
    },
    FeatureDef {
        id: RESUME,
        title: "Go on after a restart",
        about: "When Dingo closes in the middle of a task, the session goes on as soon as Dingo runs again.",
        switch: true,
        options: &[],
    },
    FeatureDef {
        id: LEAVING,
        title: "Say what leaves the chat",
        about: "One line under a message you edit or undo, about the messages below it.",
        switch: true,
        options: &[],
    },
    FeatureDef {
        id: LOAD,
        title: "CPU and RAM",
        about: "Shows how full this computer is. The number changes color when it gets high.",
        switch: true,
        options: &[],
    },
];

/// What was chosen for one feature. Absent fields fall through to the next level.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct Choice {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    enabled: Option<bool>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    options: BTreeMap<String, String>,
}

type Choices = BTreeMap<String, Choice>;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Features {
    #[serde(default)]
    everywhere: Choices,
    #[serde(default)]
    projects: BTreeMap<String, Choices>,
}

fn path(data_dir: &Path) -> PathBuf {
    data_dir.join(FILE)
}

fn def(id: &str) -> Result<&'static FeatureDef, String> {
    FEATURES
        .iter()
        .find(|f| f.id == id)
        .ok_or_else(|| format!("Unknown feature: {id}"))
}

impl Features {
    /// A missing file means nobody changed anything yet. A damaged one is an error, so that
    /// saving never replaces choices that could not be read.
    pub fn load(data_dir: &Path) -> io::Result<Self> {
        match std::fs::read(path(data_dir)) {
            Ok(bytes) => serde_json::from_slice(&bytes).map_err(io::Error::other),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e),
        }
    }

    fn levels(&self, id: &str, project: Option<&str>) -> impl Iterator<Item = &Choice> {
        let own = project
            .and_then(|p| self.projects.get(p))
            .and_then(|c| c.get(id));
        own.into_iter().chain(self.everywhere.get(id))
    }

    pub fn enabled(&self, id: &str, project: Option<&str>) -> bool {
        self.levels(id, project)
            .find_map(|c| c.enabled)
            .unwrap_or(true)
    }

    /// The chosen value of a declared option. Panics on an option no feature declares.
    pub fn option(&self, id: &str, key: &str, project: Option<&str>) -> String {
        let option = def(id)
            .ok()
            .and_then(|f| f.options.iter().find(|o| o.key == key))
            .unwrap_or_else(|| panic!("undeclared option {id}.{key}"));
        self.levels(id, project)
            .find_map(|c| c.options.get(key))
            .filter(|v| option.choices.iter().any(|(value, _)| value == v))
            .cloned()
            .unwrap_or_else(|| option.choices[0].0.to_owned())
    }

    /// How full the model may get before a session is shortened, in percent. `None` leaves it
    /// to `auto_compact_threshold_pct`.
    pub fn compact_percent(&self, project: Option<&str>) -> Option<u8> {
        self.option(COMPACT, "percent", project).parse().ok()
    }

    /// Applies one change from Settings. `reset` drops what the project chose for itself.
    pub fn change(&mut self, change: &Change) -> Result<(), String> {
        let feature = def(&change.id)?;
        if change.enabled == Some(false) && !feature.switch {
            return Err(format!("{} cannot be off", feature.title));
        }
        for (key, value) in &change.options {
            let known = feature
                .options
                .iter()
                .any(|o| o.key == key && o.choices.iter().any(|(v, _)| v == value));
            if !known {
                return Err(format!("Unknown choice: {key} = {value}"));
            }
        }
        let level = match &change.project {
            Some(project) => self.projects.entry(project.clone()).or_default(),
            None => &mut self.everywhere,
        };
        if change.reset {
            level.remove(&change.id);
        }
        if change.enabled.is_some() || !change.options.is_empty() {
            let choice = level.entry(change.id.clone()).or_default();
            choice.enabled = change.enabled.or(choice.enabled);
            choice.options.extend(change.options.clone());
        }
        self.projects.retain(|_, choices| !choices.is_empty());
        Ok(())
    }

    pub fn save(&self, data_dir: &Path) -> io::Result<()> {
        std::fs::create_dir_all(data_dir)?;
        let part = data_dir.join(format!("{FILE}.{}.part", uuid::Uuid::new_v4()));
        std::fs::write(&part, serde_json::to_vec_pretty(self)?)?;
        std::fs::rename(&part, path(data_dir)).inspect_err(|_| {
            let _ = std::fs::remove_file(&part);
        })
    }

    /// Everything Settings needs to draw the page for all projects or for one.
    pub fn describe(&self, project: Option<&str>) -> Value {
        let features: Vec<Value> = FEATURES
            .iter()
            .map(|f| {
                let options: Vec<Value> = f
                    .options
                    .iter()
                    .map(|o| {
                        let choices: Vec<Value> = o
                            .choices
                            .iter()
                            .map(|(value, label)| json!({"value": value, "label": label}))
                            .collect();
                        json!({"key": o.key, "title": o.title, "choices": choices,
                               "value": self.option(f.id, o.key, project)})
                    })
                    .collect();
                let own = project
                    .and_then(|p| self.projects.get(p))
                    .is_some_and(|c| c.contains_key(f.id));
                json!({"id": f.id, "title": f.title, "about": f.about, "switch": f.switch, "options": options,
                       "enabled": self.enabled(f.id, project), "own": own})
            })
            .collect();
        json!({ "features": features })
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Change {
    pub id: String,
    pub project: Option<String>,
    pub enabled: Option<bool>,
    #[serde(default)]
    pub options: BTreeMap<String, String>,
    #[serde(default)]
    pub reset: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn change(json: Value) -> Change {
        serde_json::from_value(json).unwrap()
    }

    #[test]
    fn a_project_overrides_only_what_it_changed() {
        let mut f = Features::default();
        assert!(f.enabled(QUESTIONS, None));
        assert_eq!(f.option(QUESTIONS, "no_answer", None), "continue");
        f.change(&change(
            json!({"id":"questions","options":{"no_answer":"wait"}}),
        ))
        .unwrap();
        f.change(&change(
            json!({"id":"questions","project":"/a","enabled":false}),
        ))
        .unwrap();
        assert!(!f.enabled(QUESTIONS, Some("/a")));
        assert!(f.enabled(QUESTIONS, Some("/b")));
        assert_eq!(f.option(QUESTIONS, "no_answer", Some("/a")), "wait");
        f.change(&change(
            json!({"id":"questions","project":"/a","reset":true}),
        ))
        .unwrap();
        assert!(f.enabled(QUESTIONS, Some("/a")));
    }

    #[test]
    fn a_session_is_shortened_at_the_chosen_share_of_the_model() {
        let mut f = Features::default();
        assert_eq!(f.compact_percent(None), None);
        f.change(&change(json!({"id":"compact","options":{"percent":"50"}})))
            .unwrap();
        f.change(&change(
            json!({"id":"compact","project":"/a","options":{"percent":"model"}}),
        ))
        .unwrap();
        assert_eq!(f.compact_percent(Some("/a")), None);
        assert_eq!(f.compact_percent(Some("/b")), Some(50));
        assert!(f
            .change(&change(json!({"id":"compact","enabled":false})))
            .is_err());
        // Every choice but the first is a number.
        let choices = def(COMPACT).unwrap().options[0].choices;
        assert!(choices[1..].iter().all(|(v, _)| v.parse::<u8>().is_ok()));
    }

    #[test]
    fn unknown_names_are_refused_and_a_damaged_file_is_kept() {
        let mut f = Features::default();
        assert!(f
            .change(&change(json!({"id":"nope","enabled":true})))
            .is_err());
        assert!(f
            .change(&change(
                json!({"id":"questions","options":{"no_answer":"guess"}})
            ))
            .is_err());
        let dir = std::env::temp_dir().join(format!("dingo-features-{}", uuid::Uuid::new_v4()));
        f.save(&dir).unwrap();
        assert!(Features::load(&dir).is_ok());
        std::fs::write(path(&dir), "{").unwrap();
        assert!(Features::load(&dir).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
