//! The names Dingo no longer uses, and what they became.
//!
//! Nothing outside this file may know them; `tests/old_names.rs` checks that. The database and
//! `role-routing.json` are converted once. Files the user or a repo wrote are never rewritten:
//! [`settings`] reads the old names in them as the new ones.

use std::borrow::Cow;
use std::path::Path;

use rusqlite::{params, Connection};
use serde_json::Value;

use super::{table_columns, StoreError};

/// Old role names with the role IDs since database version 14.
const ROLES: [(&str, &str); 4] = [
    ("orchestrator", "alpha"),
    ("worker", "hunter"),
    ("planner", "scout"),
    ("reviewer", "watchdog"),
];

/// Old names of settings, JSON fields and database columns.
const FIELDS: [(&str, &str); 4] = [
    ("worker", "provider"),
    ("workers", "providers"),
    ("reviewer", "watchdog"),
    ("fallback_workers", "fallback_providers"),
];

/// What nobody may read instead of Alpha.
#[cfg(test)]
pub(crate) const OF_ALPHA: [&str; 2] = ["orchestrator", "orkestrat"];

fn new_name<'a>(names: &[(&'a str, &'a str)], name: &str) -> Option<&'a str> {
    names
        .iter()
        .find(|(old, _)| old.eq_ignore_ascii_case(name.trim()))
        .map(|(_, new)| *new)
}

/// The ID of a role by the name it had before version 14.
pub(super) fn role(name: &str) -> String {
    new_name(&ROLES, name).map_or_else(|| crate::role_id_for_name(name), str::to_owned)
}

/// The current name of a field in the head of a role file.
pub(crate) fn field(name: &str) -> &str {
    new_name(&FIELDS, name).unwrap_or(name)
}

/// SQL for the new ID of the role in `column`, and the condition that it has an old one.
pub(super) fn role_sql(column: &str) -> (String, String) {
    let cases: String = ROLES
        .iter()
        .map(|(old, new)| format!("WHEN '{old}' THEN '{new}' "))
        .collect();
    let old = ROLES.map(|(old, _)| format!("'{old}'")).join(",");
    (
        format!("CASE LOWER(TRIM({column})) {cases}ELSE {column} END"),
        format!("LOWER(TRIM({column})) IN ({old})"),
    )
}

/// Renames the columns and JSON fields of a database from before version 25. The first step of
/// a migration, so that every other step finds only the new names.
pub(super) fn convert_database(tx: &Connection) -> Result<(), StoreError> {
    for table in ["runs", "bots"] {
        let columns = table_columns(tx, table)?;
        for (old, new) in FIELDS {
            if columns.contains(old) && !columns.contains(new) {
                tx.execute_batch(&format!("ALTER TABLE {table} RENAME COLUMN {old} TO {new}"))?;
            }
        }
    }
    for (table, key, column) in [
        ("runs", "id", "routing_json"),
        ("bot_revisions", "id", "config_json"),
    ] {
        if !table_columns(tx, table)?.contains(column) {
            continue;
        }
        let rows: Vec<(rusqlite::types::Value, String)> = tx
            .prepare(&format!(
                "SELECT {key}, {column} FROM {table} WHERE {column} IS NOT NULL"
            ))?
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<Result<_, _>>()?;
        for (id, raw) in rows {
            if let Some(new) = json(&raw) {
                tx.execute(
                    &format!("UPDATE {table} SET {column} = ?2 WHERE {key} = ?1"),
                    params![id, new],
                )?;
            }
        }
    }
    Ok(())
}

/// Keeps the database as it is before version 25, which older versions of Dingo cannot read. The
/// conversion is one transaction, so without the space for a copy it goes on.
pub(super) fn keep_a_copy(conn: &Connection, database: &Path) {
    let Some(data_dir) = database.parent() else {
        return;
    };
    let folder = data_dir.join("backups");
    // Two processes can open the database at once, and one copy is enough.
    let minute = super::now_ms() / 60_000;
    let copy = folder.join(format!("before-v25-{minute}.db"));
    if copy.exists() {
        return;
    }
    let part = folder.join(format!("before-v25-{minute}-{}.part", std::process::id()));
    let made = std::fs::create_dir_all(&folder)
        .map_err(StoreError::from)
        .and_then(|()| {
            conn.execute("VACUUM INTO ?1", [part.to_string_lossy()])?;
            Ok(std::fs::rename(&part, &copy)?)
        });
    if let Err(err) = made {
        let _ = std::fs::remove_file(&part);
        eprintln!("dingo: no copy of the database was made before its conversion: {err}");
    }
    let routing = data_dir.join("role-routing.json");
    let _ = std::fs::copy(routing, copy.with_extension("role-routing.json"));
}

/// Converts `role-routing.json` next to the database.
pub(super) fn convert_routing_file(data_dir: &Path) {
    let path = data_dir.join("role-routing.json");
    let Ok(raw) = std::fs::read_to_string(&path) else {
        return;
    };
    let Some(new) = json(&raw) else { return };
    let part = path.with_extension("json.new");
    if std::fs::write(&part, new).is_ok() {
        let _ = std::fs::rename(&part, &path);
    }
}

/// `raw` with new names, or `None` if it has no old ones.
fn json(raw: &str) -> Option<String> {
    let mut value: Value = serde_json::from_str(raw).ok()?;
    rename(&mut value).then(|| value.to_string())
}

fn rename(value: &mut Value) -> bool {
    match value {
        Value::Array(items) => items.iter_mut().fold(false, |any, item| rename(item) | any),
        Value::Object(map) => {
            let mut any = false;
            for (old, inner) in std::mem::take(map) {
                let mut inner = inner;
                any |= rename(&mut inner);
                // A role holds settings or a list of choices, a field only one value.
                let names: &[_] = match inner {
                    Value::Object(_) | Value::Array(_) if !old.ends_with('s') => &ROLES,
                    _ => &FIELDS,
                };
                if old == "role" {
                    if let Some(new) = inner.as_str().and_then(|name| new_name(&ROLES, name)) {
                        inner = new.into();
                        any = true;
                    }
                }
                match new_name(names, &old) {
                    // What already has the new name is newer.
                    Some(new) => {
                        any = true;
                        map.entry(new).or_insert(inner);
                    }
                    None => {
                        map.insert(old, inner);
                    }
                }
            }
            any
        }
        _ => false,
    }
}

/// A TOML settings file with new names. Lines keep their number, for error messages.
pub(crate) fn settings(raw: &str) -> Cow<'_, str> {
    if !ROLES.iter().any(|(old, _)| raw.contains(old)) {
        return Cow::Borrowed(raw);
    }
    let mut in_text = false;
    let lines: Vec<Cow<str>> = raw
        .split('\n')
        .map(|line| {
            let inside = in_text;
            if (line.matches("\"\"\"").count() + line.matches("'''").count()) % 2 == 1 {
                in_text = !in_text;
            }
            match inside {
                true => Cow::Borrowed(line),
                false => settings_line(line),
            }
        })
        .collect();
    Cow::Owned(lines.join("\n"))
}

fn settings_line(line: &str) -> Cow<'_, str> {
    if let Some((head, rest)) = line
        .split_once("[roles.")
        .filter(|(head, _)| head.trim().is_empty())
    {
        let end = rest.find(']').unwrap_or(rest.len());
        return match new_name(&ROLES, &rest[..end]) {
            Some(new) => format!("{head}[roles.{new}{}", &rest[end..]).into(),
            None => line.into(),
        };
    }
    let Some((key, value)) = line.split_once('=') else {
        return line.into();
    };
    let name = key.trim();
    if name == "role" {
        let quoted = value.trim().trim_matches(['"', '\'']);
        return match new_name(&ROLES, quoted) {
            Some(new) => format!("{key}={}", value.replacen(quoted, new, 1)).into(),
            None => line.into(),
        };
    }
    let is_list = value.trim_start().starts_with('[');
    let names: &[_] = match is_list && !name.ends_with('s') {
        true => &ROLES,
        false => &FIELDS,
    };
    match new_name(names, name) {
        Some(new) => format!("{}={value}", key.replacen(name, new, 1)).into(),
        None => line.into(),
    }
}

/// What to use instead of an option that no longer exists.
pub fn replaced_option(argument: &str) -> Option<String> {
    let name = argument.strip_prefix("--")?.split('=').next()?;
    new_name(&FIELDS, name).map(|new| format!("--{name} is now --{new}"))
}

/// `sql` as an older version would have written it.
#[cfg(test)]
pub(super) fn before(sql: &str) -> String {
    sql.replace("provider", "worker")
        .replace("watchdog", "reviewer")
}

#[cfg(test)]
mod tests {
    use super::super::{set_user_version, SqliteStore, CURRENT_SCHEMA_VERSION};
    use super::*;
    use std::{env, fs};
    use uuid::Uuid;

    #[test]
    fn stored_json_gets_new_names_once() {
        let old = serde_json::json!({"reviewer": {"worker": "claude", "model": "worker-1"}, "worker": {"worker": null},
            "routing": {"worker": "codex"}, "role": "planner", "name": "worker"});
        let new = json(&old.to_string()).expect("has old names");
        assert_eq!(
            serde_json::from_str::<Value>(&new).unwrap(),
            serde_json::json!({"watchdog": {"provider": "claude", "model": "worker-1"}, "hunter": {"provider": null},
                "routing": {"provider": "codex"}, "role": "scout", "name": "worker"})
        );
        assert_eq!(json(&new), None, "nothing left to do");
        let both = json(r#"{"worker":{"model":"old"},"hunter":{"model":"new"}}"#).unwrap();
        assert_eq!(both, r#"{"hunter":{"model":"new"}}"#);
    }

    #[test]
    fn settings_files_keep_working_and_keep_their_lines() {
        let old = "[defaults]\nworker = \"claude\"\nfallback_workers = [\"codex\"]\n[roles.worker]\nworker = \"agy\"\n\
            [defaults.role_fallbacks]\nreviewer = [\"claude\"]\n[[steps]]\nrole = \"planner\"\nprompt = \"\"\"\nworker = x\n\"\"\"\n";
        let new = "[defaults]\nprovider = \"claude\"\nfallback_providers = [\"codex\"]\n[roles.hunter]\nprovider = \"agy\"\n\
            [defaults.role_fallbacks]\nwatchdog = [\"claude\"]\n[[steps]]\nrole = \"scout\"\nprompt = \"\"\"\nworker = x\n\"\"\"\n";
        assert_eq!(settings(old), new);
        assert_eq!(settings(new), new);
    }

    #[test]
    fn an_old_option_names_the_new_one() {
        assert_eq!(
            replaced_option("--worker=claude").as_deref(),
            Some("--worker is now --provider")
        );
        assert_eq!(
            replaced_option("--reviewer").as_deref(),
            Some("--reviewer is now --watchdog")
        );
        assert_eq!(replaced_option("--provider"), None);
        assert_eq!(replaced_option("worker"), None);
    }

    #[test]
    fn an_old_database_gets_the_new_names() {
        let dir = env::temp_dir().join(format!("dingo-v13-{}", Uuid::new_v4()));
        let db_path = dir.join("state.db");
        {
            let store = SqliteStore::open(&db_path).unwrap();
            let conn = store.lock_conn().unwrap();
            conn.execute_batch(
                "ALTER TABLE runs RENAME COLUMN provider TO worker;
                 ALTER TABLE runs RENAME COLUMN watchdog TO reviewer;
                 ALTER TABLE bots RENAME COLUMN provider TO worker;
                 INSERT INTO runs (id, role_name, project_root, prompt, worker, status, merge_policy, created_at_ms, updated_at_ms)
                 VALUES
                   ('r-alpha', 'orchestrator', '/tmp/p', 'lead', 'opencode', 'completed', 'manual_approval', 1, 1),
                   ('r-hunter', 'worker', '/tmp/p', 'build', 'codex', 'completed', 'manual_approval', 2, 2),
                   ('r-scout', 'planner', '/tmp/p', 'plan', 'opencode', 'completed', 'manual_approval', 3, 3),
                   ('r-watchdog', 'reviewer', '/tmp/p', 'review', 'claude', 'completed', 'manual_approval', 4, 4);
                 INSERT INTO events (run_id, seq, role, event_type, payload_json, created_at_ms)
                 VALUES
                   ('r-hunter', 1, 'worker', 'text_delta', '{\"type\":\"text_delta\",\"text\":\"hi\"}', 1),
                   ('r-hunter', 2, 'reviewer', 'text_delta', '{\"type\":\"text_delta\",\"text\":\"ok\"}', 2);
                 INSERT INTO run_conversations (run_id, role, messages_json, updated_at_ms)
                 VALUES
                   ('r-hunter', 'worker', '[]', 1),
                   ('r-hunter', 'hunter', '[{\"role\":\"user\"}]', 2),
                   ('r-scout', 'planner', '[]', 1);
                 INSERT INTO workflow_runs (id, workflow_name, task, project_root, status, created_at_ms)
                 VALUES ('wf-1', 'egm', 't', '/tmp/p', 'completed', 1);
                 INSERT INTO workflow_step_runs (workflow_run_id, step_id, role, status, queued_at_ms)
                 VALUES ('wf-1', 's1', 'planner', 'completed', 1), ('wf-1', 's2', 'reviewer', 'completed', 2);
                 UPDATE bots SET role_id = 'orchestrator' WHERE id = 'alpha';
                 UPDATE bots SET role_id = 'worker' WHERE id = 'hunter';
                 UPDATE bots SET role_id = 'planner' WHERE id = 'scout';
                 UPDATE bots SET role_id = 'reviewer' WHERE id = 'watchdog';
                 UPDATE bot_revisions SET config_json = REPLACE(config_json, '\"role\":\"hunter\"', '\"role\":\"worker\"') WHERE bot_id = 'hunter';
                 UPDATE runs SET reviewer = 'claude', routing_json = '{\"worker\":\"codex\",\"model\":\"m\"}' WHERE id = 'r-hunter';
                 INSERT INTO memories (project_root, kind, title, body, tags_json, files_json, pinned, created_at_ms, updated_at_ms)
                 VALUES ('/tmp/p', 'observation', 't', 'b', '[\"role:orchestrator\",\"role:alpha\",\"keep\"]', '[]', 0, 1, 1);",
            )
            .unwrap();
            set_user_version(&conn, 13).unwrap();
        }

        let store = SqliteStore::open(&db_path).unwrap();
        assert_eq!(store.schema_version().unwrap(), CURRENT_SCHEMA_VERSION);
        assert_eq!(
            store.get_run("r-alpha").unwrap().unwrap().role_name,
            "alpha"
        );
        assert_eq!(
            store.get_run("r-hunter").unwrap().unwrap().role_name,
            "hunter"
        );
        assert_eq!(
            store.get_run("r-scout").unwrap().unwrap().role_name,
            "scout"
        );
        assert_eq!(
            store.get_run("r-watchdog").unwrap().unwrap().role_name,
            "watchdog"
        );

        let run = store.get_run("r-hunter").unwrap().unwrap();
        assert_eq!(run.provider, crate::adapter::ProviderId::CODEX);
        assert_eq!(run.watchdog, Some(crate::adapter::ProviderId::CLAUDE));
        assert_eq!(
            run.routing.as_ref().unwrap().provider,
            Some(crate::adapter::ProviderId::CODEX)
        );
        assert_eq!(run.routing.as_ref().unwrap().model.as_deref(), Some("m"));

        let evs = store.list_events("r-hunter").unwrap();
        assert_eq!(evs[0].role, "hunter");
        assert_eq!(evs[1].role, "watchdog");

        let conv = store
            .load_conversation_history("r-hunter", "hunter")
            .unwrap();
        assert_eq!(conv.as_deref(), Some("[{\"role\":\"user\"}]"));
        assert_eq!(
            store
                .load_conversation_history("r-scout", "scout")
                .unwrap()
                .as_deref(),
            Some("[]")
        );

        let conn = store.lock_conn().unwrap();
        let step_roles: Vec<String> = {
            let mut stmt = conn
                .prepare("SELECT role FROM workflow_step_runs WHERE workflow_run_id='wf-1' ORDER BY step_id")
                .unwrap();
            stmt.query_map([], |r| r.get(0))
                .unwrap()
                .map(Result::unwrap)
                .collect()
        };
        assert_eq!(step_roles, vec!["scout", "watchdog"]);

        let bot_roles: Vec<(String, String)> = {
            let mut stmt = conn
                .prepare("SELECT id, role_id FROM bots ORDER BY id")
                .unwrap();
            stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
                .unwrap()
                .map(Result::unwrap)
                .collect()
        };
        assert_eq!(
            bot_roles,
            vec![
                ("alpha".to_owned(), "alpha".to_owned()),
                ("hunter".to_owned(), "hunter".to_owned()),
                ("scout".to_owned(), "scout".to_owned()),
                ("watchdog".to_owned(), "watchdog".to_owned()),
            ]
        );
        drop(conn);

        let hunter = store.bot_snapshot("hunter", None).unwrap();
        assert_eq!(hunter.profile.role, "hunter");

        let conn = store.lock_conn().unwrap();
        let tags: String = conn
            .query_row("SELECT tags_json FROM memories WHERE title='t'", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(tags, "[\"role:alpha\",\"keep\"]");
        drop(conn);
        drop(store);
        // The old one is still there, for the version before.
        let copies: Vec<_> = fs::read_dir(dir.join("backups")).unwrap().collect();
        assert_eq!(copies.len(), 1, "{copies:?}");
        let copy = Connection::open(copies[0].as_ref().unwrap().path()).unwrap();
        assert_eq!(super::super::read_user_version(&copy).unwrap(), 13);
        assert!(table_columns(&copy, "runs").unwrap().contains("worker"));
        let _ = fs::remove_dir_all(&dir);
    }
}
