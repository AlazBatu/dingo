//! Which skills and MCP servers sessions really used, read from the recorded tool calls.
use std::collections::{BTreeMap, HashSet};

use serde::Serialize;
use serde_json::Value;

use crate::store::{SqliteStore, StoreError};

#[derive(Debug, Default, Serialize)]
pub struct Used {
    pub calls: u64,
    pub sessions: u64,
    pub last_ms: i64,
}

#[derive(Debug, Default, Serialize)]
pub struct Usage {
    /// Sessions of the period, used or not, so a count can be judged.
    pub sessions: u64,
    /// By lowercase skill name.
    pub skills: BTreeMap<String, Used>,
    pub servers: BTreeMap<String, Used>,
}

/// Every skill one tool call loads. An agent either calls a skill tool or reads `SKILL.md`.
fn skills_in(name: &str, input: &Value) -> HashSet<String> {
    let mut found = HashSet::new();
    if matches!(name.to_ascii_lowercase().as_str(), "skill" | "load_skill") {
        for key in ["skill", "name", "id"] {
            if let Some(skill) = input[key].as_str() {
                // A plugin skill is called `plugin:skill`.
                let skill = skill.rsplit(':').next().unwrap_or(skill);
                found.insert(skill.trim_start_matches('/').to_ascii_lowercase());
                break;
            }
        }
    }
    let Value::Object(fields) = input else {
        return found;
    };
    for text in fields.values().filter_map(Value::as_str) {
        for (at, _) in text.match_indices("/SKILL.md") {
            let folder = text[..at].rsplit(['/', '\\']).next().unwrap_or_default();
            let plain = |c: char| c.is_alphanumeric() || "-_.".contains(c);
            if !folder.is_empty() && folder.chars().all(plain) {
                found.insert(folder.to_ascii_lowercase());
            }
        }
    }
    found
}

fn server_in(name: &str, input: &Value) -> Option<String> {
    if let Some(rest) = name.strip_prefix("mcp__") {
        return rest.split_once("__").map(|(server, _)| server.to_owned());
    }
    if !matches!(name, "mcp_call_tool" | "call_mcp_tool") {
        return None;
    }
    ["server", "server_name", "ServerName"]
        .iter()
        .find_map(|key| input[key].as_str())
        .map(str::to_owned)
}

/// Reads the calls since `since_ms`, in one project or in all of them.
pub fn read(
    store: &SqliteStore,
    since_ms: i64,
    project: Option<&str>,
) -> Result<Usage, StoreError> {
    let mut usage = Usage {
        sessions: store.count_sessions_since(since_ms, project)?,
        ..Default::default()
    };
    let mut seen = HashSet::new();
    let mut count = |map: &mut BTreeMap<String, Used>, group: char, key: String, run: &str, at| {
        let used = map.entry(key.clone()).or_default();
        used.calls += 1;
        used.last_ms = used.last_ms.max(at);
        used.sessions += u64::from(seen.insert((group, key, run.to_owned())));
    };
    store.each_skill_or_server_call(since_ms, project, |run, at, call| {
        let name = call["name"].as_str().unwrap_or_default();
        for skill in skills_in(name, &call["input"]) {
            count(&mut usage.skills, 's', skill, run, at);
        }
        if let Some(server) = server_in(name, &call["input"]) {
            // Dingo's own tools are not something the user installed.
            if server != "dingo_session" {
                count(&mut usage.servers, 'm', server, run, at);
            }
        }
    })?;
    Ok(usage)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapter::AgentEvent;
    use serde_json::json;

    #[test]
    fn skills_and_servers_are_counted_however_an_agent_calls_them() {
        let db = SqliteStore::open_in_memory().unwrap();
        for (id, root) in [("a", "/tmp/one"), ("b", "/tmp/one"), ("c", "/tmp/two")] {
            let mut run = crate::store::tests::sample_run(id, crate::store::now_ms());
            run.project_root = root.into();
            db.insert_run(&run).unwrap();
        }
        let mut seq = 0;
        let mut call = |run: &str, name: &str, input: Value| {
            seq += 1;
            let name = name.to_owned();
            let event = AgentEvent::ToolCall { name, input };
            db.append_event(run, seq, "alpha", &event).unwrap();
        };
        call("a", "Skill", json!({"skill":"pstack:tdd"}));
        call("a", "skill", json!({"id":"tdd"}));
        call(
            "b",
            "read",
            json!({"path":"/home/me/.agents/skills/tdd/SKILL.md"}),
        );
        call(
            "b",
            "bash",
            json!({"command":"cat x/Research/SKILL.md; ls $D/SKILL.md"}),
        );
        call("b", "bash", json!({"command":"cargo test"}));
        call("c", "mcp__docs__search", json!({"skill":"not a skill"}));
        call("c", "mcp_call_tool", json!({"server":"docs","tool":"get"}));
        call("c", "mcp__dingo_session__list_runs", json!({}));

        let all = read(&db, 0, None).unwrap();
        assert_eq!(all.sessions, 3);
        assert_eq!(
            (all.skills["tdd"].calls, all.skills["tdd"].sessions),
            (3, 2)
        );
        assert_eq!(all.skills["research"].calls, 1);
        assert_eq!(all.skills.len(), 2, "{:?}", all.skills);
        assert_eq!(
            (all.servers["docs"].calls, all.servers["docs"].sessions),
            (2, 1)
        );
        assert_eq!(all.servers.len(), 1);

        let two = read(&db, 0, Some("/tmp/two")).unwrap();
        assert_eq!((two.sessions, two.skills.len()), (1, 0));
        assert_eq!(read(&db, i64::MAX, None).unwrap().sessions, 0);
    }
}
