//! The slash commands and skills that a CLI knows by itself, such as `/code-review` of Claude or a
//! command that the user wrote for it. Each CLI lists them when it starts, and Dingo keeps the
//! list, so that the message box can offer them before the next start.

use crate::adapter::ProviderId;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentCommand {
    pub name: String,
    #[serde(default)]
    pub description: String,
    /// The file of a skill, for a CLI that wants to be told.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
}

pub type ByAgent = BTreeMap<String, Vec<AgentCommand>>;

/// By project, and under [`ANY_PROJECT`] what each CLI listed last.
type Lists = BTreeMap<String, ByAgent>;

/// A project that no agent has worked in yet gets this list. Most commands are of the user, and
/// the same everywhere.
const ANY_PROJECT: &str = "*";

fn file(data_dir: &Path) -> PathBuf {
    data_dir.join("agent-commands.json")
}

fn read(data_dir: &Path) -> Lists {
    let text = std::fs::read_to_string(file(data_dir)).unwrap_or_default();
    serde_json::from_str(&text).unwrap_or_default()
}

/// Keeps what `cli` listed in the project of the present run.
pub(crate) fn remember(cli: ProviderId, mut commands: Vec<AgentCommand>) {
    static WRITING: Mutex<()> = Mutex::new(());
    let Some(run) = crate::tools::current_run_context() else {
        return;
    };
    // A private session has no commands, and the list of the others is not from there.
    if !crate::sandbox::global_sandbox().private.is_empty() {
        return;
    }
    // `/clear` would take the conversation away from the session that shows it.
    commands.retain(|command| command.name != "clear" && !command.name.starts_with("__"));
    let _writing = WRITING.lock().unwrap_or_else(|p| p.into_inner());
    let mut lists = read(&run.data_dir);
    let project = run.project_root.to_string_lossy().into_owned();
    let mut changed = false;
    for key in [project.as_str(), ANY_PROJECT] {
        let list = lists.entry(key.to_owned()).or_default();
        let before = list.insert(cli.name().to_owned(), commands.clone());
        changed |= before.as_ref() != Some(&commands);
    }
    if changed {
        lists.retain(|project, _| project == ANY_PROJECT || Path::new(project).is_dir());
        let text = serde_json::to_vec(&lists).unwrap_or_default();
        // Without the list the commands are only not offered.
        let _ = crate::trust::write_atomic(&file(&run.data_dir), &text);
    }
}

/// The commands of every CLI in this project.
pub fn known(data_dir: &Path, project_root: &Path) -> ByAgent {
    let mut lists = read(data_dir);
    let mut found = lists.remove(ANY_PROJECT).unwrap_or_default();
    found.extend(
        lists
            .remove(&*project_root.to_string_lossy())
            .unwrap_or_default(),
    );
    found
}

/// The command of `cli` that `text` calls, and what comes after its name.
pub(crate) fn called(
    data_dir: &Path,
    project_root: &Path,
    cli: ProviderId,
    text: &str,
) -> Option<(AgentCommand, String)> {
    let call = text.trim().strip_prefix('/')?;
    let (name, rest) = call.split_once(char::is_whitespace).unwrap_or((call, ""));
    let commands = known(data_dir, project_root).remove(cli.name())?;
    let command = commands.into_iter().find(|command| command.name == name)?;
    Some((command, rest.trim().to_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_message_is_a_command_only_when_the_cli_knows_it() {
        let dir = std::env::temp_dir().join(format!("dingo-commands-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let lists = r#"{"*":{"claude":[{"name":"mine"}],"codex":[{"name":"review"}]},
            "/a":{"claude":[{"name":"of:a","description":"d"}]}}"#;
        std::fs::write(file(&dir), lists).unwrap();
        let find = |project: &str, cli, text: &str| {
            let found = called(&dir, Path::new(project), cli, text);
            found.map(|(command, rest)| format!("{}|{rest}", command.name))
        };
        let (claude, codex) = (ProviderId::CLAUDE, ProviderId::CODEX);
        assert_eq!(
            find("/a", claude, " /of:a  x y\nz ").as_deref(),
            Some("of:a|x y\nz")
        );
        assert_eq!(find("/a", codex, "/review").as_deref(), Some("review|"));
        assert_eq!(
            find("/a", claude, "/mine"),
            None,
            "/a has a list of its own"
        );
        assert_eq!(find("/new", claude, "/mine").as_deref(), Some("mine|"));
        for text in ["mine", "/mine/b", "say /mine", "/", "/other"] {
            assert_eq!(find("/new", claude, text), None, "{text}");
        }
        std::fs::remove_dir_all(dir).unwrap();
    }
}
