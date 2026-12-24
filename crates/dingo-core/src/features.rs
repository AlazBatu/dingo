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

pub const FEATURES: &[FeatureDef] = &[
    FeatureDef {
        id: COMPACT,
        title: "Shorten long sessions",
        about: "Before your next message, Dingo replaces a long history with a summary, so each step uses fewer tokens. Details can get lost. When off, it waits until the model is nearly full.",
        options: &[OptionDef {
            key: "tokens",
            title: "When the history reaches",
            choices: &[
                ("200000", "200,000 tokens"),
                ("100000", "100,000 tokens"),
                ("150000", "150,000 tokens"),
                ("300000", "300,000 tokens"),
                ("500000", "500,000 tokens"),
            ],
        }],
    },
    FeatureDef {
        id: QUESTIONS,
        title: "Questions from agents",
        about: "An agent can ask you to choose, and shows what each choice changes.",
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
        title: "Assumptions",
        about: "Agents list what they decided without asking, so you can correct it.",
        options: &[],
    },
    FeatureDef {
        id: FILES,
        title: "File preview",
        about: "Opens what a session made or used, such as Word, Excel, PDF and images.",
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
        options: &[],
    },
    FeatureDef {
        id: PROOF,
        title: "Proof of the result",
        about: "One line under a finished session: checks that passed, pictures and changed files.",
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
        options: &[OptionDef {
            key: "after",
            title: "Counts as away after",
            choices: &[("60", "1 hour"), ("15", "15 minutes"), ("480", "8 hours")],
        }],
    },
    FeatureDef {
        id: LOAD,
        title: "CPU and RAM",
        about: "Shows how full this computer is. The number changes color when it gets high.",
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

    /// How many tokens of history a session may carry into its next turn. `None` leaves it to
    /// the share of the model's window that `auto_compact_threshold_pct` names.
    pub fn compact_at(&self, project: Option<&str>) -> Option<u64> {
        self.enabled(COMPACT, project)
            .then(|| self.option(COMPACT, "tokens", project).parse().ok())
            .flatten()
    }

    /// Applies one change from Settings. `reset` drops what the project chose for itself.
    pub fn change(&mut self, change: &Change) -> Result<(), String> {
        let feature = def(&change.id)?;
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
                json!({"id": f.id, "title": f.title, "about": f.about, "options": options,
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
    fn a_long_history_has_a_limit_until_it_is_switched_off() {
        let mut f = Features::default();
        assert_eq!(f.compact_at(None), Some(200_000));
        for (value, _) in def(COMPACT).unwrap().options[0].choices {
            f.change(&change(json!({"id":"compact","options":{"tokens":value}})))
                .unwrap();
            assert_eq!(f.compact_at(None), value.parse().ok());
        }
        f.change(&change(
            json!({"id":"compact","project":"/a","enabled":false}),
        ))
        .unwrap();
        assert_eq!(f.compact_at(Some("/a")), None);
        assert_eq!(f.compact_at(Some("/b")), Some(500_000));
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
