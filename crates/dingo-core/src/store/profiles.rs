//! Versioned bot definitions. The configuration snapshot owns project links too.
use super::*;
use crate::actor::ActorContext;
use crate::bots::{authorize_bot_edit, EditDecision, EditField};
use crate::config::RoleModelConfig;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(default, deny_unknown_fields)]
pub struct Binding {
    pub root: PathBuf,
    pub instructions: String,
    pub skills: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Profile {
    pub name: String,
    pub role: String,
    #[serde(default)]
    pub avatar: String,
    #[serde(default)]
    pub color: String,
    #[serde(default)]
    pub instructions: String,
    #[serde(default)]
    pub soul: String,
    #[serde(default)]
    pub skills: Vec<String>,
    #[serde(default)]
    pub routing: RoleModelConfig,
    #[serde(default)]
    pub ask: bool,
    #[serde(default)]
    pub read_only: bool,
    #[serde(default)]
    pub projects: Vec<Binding>,
    #[serde(default)]
    pub archived: bool,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Revision {
    pub id: i64,
    pub bot_id: String,
    pub version: i64,
    pub author: String,
    pub status: String,
    pub profile: Profile,
    pub created_at_ms: i64,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub enum BotChange {
    Save {
        id: String,
        base: Option<i64>,
        profile: Box<Profile>,
    },
    Revert {
        id: String,
        base: i64,
        revision: i64,
    },
    Review {
        id: String,
        revision: i64,
        approve: bool,
    },
    Delete {
        id: String,
    },
}

fn invalid(msg: &str) -> StoreError {
    StoreError::InvalidData(msg.into())
}

pub(super) fn revision(row: &rusqlite::Row<'_>) -> rusqlite::Result<Revision> {
    let json: String = row.get("config_json")?;
    Ok(Revision {
        id: row.get("id")?,
        bot_id: row.get("bot_id")?,
        version: row.get("version")?,
        status: row.get("status")?,
        author: row.get("author")?,
        created_at_ms: row.get("created_at_ms")?,
        profile: serde_json::from_str(&json).map_err(|e| {
            rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Text, Box::new(e))
        })?,
    })
}

/// Coat colours a new bot can be born with; the web UI offers the same swatches.
const COAT_COLORS: [&str; 8] = [
    "#f2b43c", "#4a9eff", "#a876ff", "#2eb8a6", "#ff7d54", "#6ecf63", "#f27aa8", "#d9a26a",
];

/// A random look for a bot nobody dressed by hand, as `(avatar, color)`.
///
/// The avatar is `seed:<n>`: the web UI turns the number into head, ears, coat and
/// accessories, so the face stays the same without the store knowing about its parts.
pub fn random_look() -> (String, String) {
    let bits = uuid::Uuid::new_v4().as_u128();
    let color = COAT_COLORS[(bits >> 64) as usize % COAT_COLORS.len()];
    (format!("seed:{}", bits as u32), color.to_owned())
}

const DEFAULT_PACK_BOTS: [(&str, &str, &str, &str, &str, &str); 4] = [
    (
        "alpha",
        "Alpha",
        "alpha",
        "#2eb8a6",
        "none",
        "Coordinates the pack, delegates scoped work, and guards merges.",
    ),
    (
        "hunter",
        "Hunter",
        "hunter",
        "#4a9eff",
        "visor",
        "Ships focused implementation slices in isolated worktrees with clean checks.",
    ),
    (
        "scout",
        "Scout",
        "scout",
        "#a876ff",
        "cap",
        "Maps architecture, compares tradeoffs, and drafts concise implementation specs.",
    ),
    (
        "watchdog",
        "Watchdog",
        "watchdog",
        "#f2b43c",
        "glasses",
        "Reviews diffs for regressions, security boundaries, accessibility, and test coverage.",
    ),
];

pub(super) fn bootstrap(tx: &Connection) -> Result<(), StoreError> {
    let total_bots: i64 = tx.query_row("SELECT COUNT(*) FROM bots", [], |r| r.get(0))?;
    let total_revs: i64 = tx.query_row("SELECT COUNT(*) FROM bot_revisions", [], |r| r.get(0))?;
    let alpha_exists: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM bots WHERE id='alpha')",
        [],
        |r| r.get(0),
    )?;
    let user = ActorContext::user();

    if !alpha_exists {
        for (id, name, role, color, avatar, instructions) in DEFAULT_PACK_BOTS {
            let exists: bool =
                tx.query_row("SELECT EXISTS(SELECT 1 FROM bots WHERE id=?1)", [id], |r| {
                    r.get(0)
                })?;
            if exists {
                continue;
            }
            let profile = Profile {
                name: name.into(),
                role: role.into(),
                avatar: avatar.into(),
                color: color.into(),
                instructions: instructions.into(),
                soul: String::new(),
                skills: Vec::new(),
                routing: RoleModelConfig::default(),
                ask: false,
                read_only: matches!(role, "scout" | "watchdog"),
                projects: Vec::new(),
                archived: false,
            };
            save(tx, &user, id, None, profile)?;
        }
        return Ok(());
    }

    // Upgrade a virgin phase-3 store (only untouched default alpha v1) to the 4-bot pack.
    if total_bots == 1 && total_revs == 1 {
        if let Some(alpha) = tx
            .query_row(
                "SELECT * FROM bot_revisions WHERE bot_id='alpha' AND status='active'",
                [],
                revision,
            )
            .optional()?
        {
            if alpha.profile.color.is_empty() && alpha.profile.avatar.is_empty() {
                let mut updated = alpha.profile.clone();
                updated.color = "#2eb8a6".into();
                updated.avatar = "none".into();
                if updated.instructions.is_empty() {
                    updated.instructions = DEFAULT_PACK_BOTS[0].5.into();
                }
                let _ = save(tx, &user, "alpha", Some(alpha.id), updated)?;
            }
        }
        for (id, name, role, color, avatar, instructions) in &DEFAULT_PACK_BOTS[1..] {
            let profile = Profile {
                name: (*name).into(),
                role: (*role).into(),
                avatar: (*avatar).into(),
                color: (*color).into(),
                instructions: (*instructions).into(),
                soul: String::new(),
                skills: Vec::new(),
                routing: RoleModelConfig::default(),
                ask: false,
                read_only: matches!(*role, "scout" | "watchdog"),
                projects: Vec::new(),
                archived: false,
            };
            save(tx, &user, id, None, profile)?;
        }
    }
    Ok(())
}

fn save(
    tx: &Connection,
    actor: &ActorContext,
    id: &str,
    base: Option<i64>,
    mut p: Profile,
) -> Result<i64, StoreError> {
    if id.is_empty()
        || id.len() > 64
        || !id
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
    {
        return Err(invalid("invalid bot id"));
    }
    p.name = p.name.trim().into();
    p.role = crate::role_id_for_name(&p.role);
    if p.name.is_empty()
        || p.role.is_empty()
        || (id == "alpha" && (p.archived || p.role != "alpha"))
        || (id != "alpha" && p.role == "alpha")
    {
        return Err(invalid("invalid bot name, role or status"));
    }
    let mut seen = HashSet::new();
    for link in &mut p.projects {
        if !link.root.is_absolute() {
            return Err(invalid("absolute project path required"));
        }
        link.root = link.root.canonicalize()?;
        if !link.root.is_dir() || !seen.insert(link.root.clone()) {
            return Err(invalid("invalid or duplicate project"));
        }
    }
    let active = tx
        .query_row(
            "SELECT * FROM bot_revisions WHERE bot_id=? AND status='active'",
            [id],
            revision,
        )
        .optional()?;
    if active.as_ref().map(|r| r.id) != base {
        return Err(invalid("stale bot revision"));
    }
    let field = if let Some(old) = &active {
        let mut comparable = p.clone();
        comparable
            .instructions
            .clone_from(&old.profile.instructions);
        comparable.ask = old.profile.ask;
        comparable.read_only = old.profile.read_only;
        if comparable == old.profile {
            EditField::Prompt
        } else {
            EditField::Config
        }
    } else {
        EditField::Config
    };
    let decision = authorize_bot_edit(actor, id, field);
    if decision == EditDecision::Deny {
        return Err(invalid("bot edit forbidden"));
    }
    let ts = now_ms();
    if active.is_none() {
        tx.execute(
            "INSERT INTO bots(id,name,role_id,created_at_ms,updated_at_ms) VALUES(?1,?2,?3,?4,?4)",
            params![id, p.name, p.role, ts],
        )?;
    }
    tx.execute("INSERT INTO bot_revisions(bot_id,version,config_json,author,parent_revision,base_revision,created_at_ms)
        SELECT ?1,COALESCE(MAX(version),0)+1,?2,?3,?4,?4,?5 FROM bot_revisions WHERE bot_id=?1",
        params![id,serde_json::to_string(&p)?,if actor.is_bot(){"alpha"}else{"user"},base,ts])?;
    let rev = tx.last_insert_rowid();
    if decision == EditDecision::Apply {
        activate(tx, id, rev, base, &p)?;
    }
    Ok(rev)
}

fn activate(
    tx: &Connection,
    id: &str,
    rev: i64,
    base: Option<i64>,
    p: &Profile,
) -> Result<(), StoreError> {
    let ts = now_ms();
    let changed=tx.execute("UPDATE bots SET name=?,role_id=?,worker=?,model=?,effort=?,soul=?,approval_mode=?,status=?,active_revision=?,updated_at_ms=? WHERE id=? AND active_revision IS ?",
        params![p.name,p.role,p.routing.worker.map(|w|w.binary_name()),p.routing.model,p.routing.effort.map(|e|e.as_str()),p.soul,if p.ask{"ask"}else{"auto"},if p.archived{"archived"}else{"active"},rev,ts,id,base])?;
    if changed != 1 {
        return Err(invalid("stale bot revision"));
    }
    tx.execute("UPDATE bot_revisions SET status='superseded' WHERE bot_id=? AND status IN ('active','pending')",[id])?;
    tx.execute("UPDATE bot_revisions SET status='active' WHERE id=?", [rev])?;
    tx.execute("DELETE FROM bot_projects WHERE bot_id=?", [id])?;
    for binding in &p.projects {
        let root = canonical_project_key(&binding.root);
        tx.execute(
            "INSERT OR IGNORE INTO projects(root,name,created_at_ms) VALUES(?,?,?)",
            params![
                root,
                binding
                    .root
                    .file_name()
                    .unwrap_or_default()
                    .to_string_lossy(),
                ts
            ],
        )?;
        tx.execute("INSERT INTO bot_projects(bot_id,project_id,created_at_ms) SELECT ?,id,? FROM projects WHERE root=?",params![id,ts,root])?;
    }
    Ok(())
}

impl SqliteStore {
    pub fn bot_revisions(&self, id: Option<&str>) -> Result<Vec<Revision>, StoreError> {
        let conn = self.lock_conn()?;
        let mut stmt=conn.prepare("SELECT * FROM bot_revisions WHERE (?1 IS NULL AND status='active') OR bot_id=?1 ORDER BY version DESC,bot_id")?;
        let rows = stmt.query_map([id], revision)?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    pub fn change_bot(
        &self,
        actor: &ActorContext,
        change: BotChange,
    ) -> Result<Revision, StoreError> {
        let mut conn = self.lock_conn()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let rev = match change {
            BotChange::Save { id, base, profile } => save(&tx, actor, &id, base, *profile)?,
            BotChange::Revert {
                id,
                base,
                revision: target,
            } => {
                let old = tx.query_row(
                    "SELECT * FROM bot_revisions WHERE bot_id=? AND id=?",
                    params![id, target],
                    revision,
                )?;
                save(&tx, actor, &id, Some(base), old.profile)?
            }
            BotChange::Review {
                id,
                revision: target,
                approve,
            } => {
                if actor.is_bot() || !actor.has(crate::actor::Capability::Admin) {
                    return Err(invalid("user approval required"));
                }
                let (pending, base) = tx.query_row(
                    "SELECT * FROM bot_revisions WHERE bot_id=? AND id=? AND status='pending'",
                    params![id, target],
                    |r| Ok((revision(r)?, r.get("base_revision")?)),
                )?;
                if approve {
                    activate(&tx, &id, target, base, &pending.profile)?;
                } else {
                    tx.execute(
                        "UPDATE bot_revisions SET status='rejected' WHERE id=?",
                        [target],
                    )?;
                }
                target
            }
            BotChange::Delete { id } => {
                if !crate::bots::can_delete_bot(actor, &id) {
                    return Err(invalid("bot deletion forbidden"));
                }
                let mut current = tx
                    .query_row(
                        "SELECT * FROM bot_revisions WHERE bot_id=? AND status='active'",
                        [&id],
                        revision,
                    )
                    .optional()?
                    .ok_or_else(|| invalid("unknown bot"))?;
                tx.execute("DELETE FROM bots WHERE id=?", [&id])?;
                tx.commit()?;
                current.status = "deleted".into();
                return Ok(current);
            }
        };
        let result = tx.query_row("SELECT * FROM bot_revisions WHERE id=?", [rev], revision)?;
        tx.commit()?;
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn random_looks_differ_and_use_known_colors() {
        let looks: Vec<_> = (0..40).map(|_| random_look()).collect();
        assert!(looks.iter().all(|(face, color)| {
            face.strip_prefix("seed:")
                .is_some_and(|n| n.parse::<u32>().is_ok())
                && COAT_COLORS.contains(&color.as_str())
        }));
        assert_ne!(looks[0].0, looks[1].0);
        assert!(looks.iter().any(|(_, color)| *color != looks[0].1));
    }

    #[test]
    fn stale_changes_and_pending_edits_cannot_overwrite_another_revision() {
        let store = SqliteStore::open_in_memory().unwrap();
        let bots = store.bot_revisions(None).unwrap();
        assert_eq!(bots.len(), 4);
        let alpha = bots.into_iter().find(|r| r.bot_id == "alpha").unwrap();
        assert_eq!(alpha.profile.color, "#2eb8a6");
        assert_eq!(alpha.profile.avatar, "none");
        let mut p = alpha.profile.clone();
        p.instructions = "new".into();
        let change = || BotChange::Save {
            id: "alpha".into(),
            base: Some(alpha.id),
            profile: Box::new(p.clone()),
        };
        let pending = store.change_bot(&ActorContext::alpha(), change()).unwrap();
        assert_eq!(pending.status, "pending");
        let user = ActorContext::user();
        let saved = store.change_bot(&user, change()).unwrap();
        assert!(store.change_bot(&user, change()).is_err());
        assert!(store
            .change_bot(
                &user,
                BotChange::Review {
                    id: "alpha".into(),
                    revision: pending.id,
                    approve: true
                }
            )
            .is_err());
        let restored = store
            .change_bot(
                &user,
                BotChange::Revert {
                    id: "alpha".into(),
                    base: saved.id,
                    revision: alpha.id,
                },
            )
            .unwrap();
        assert_eq!(restored.profile, alpha.profile);
        assert!(restored.version > saved.version);
    }

    #[test]
    fn default_pack_bootstraps_four_bots_and_supports_create_edit_delete() {
        let store = SqliteStore::open_in_memory().unwrap();
        let ids: Vec<String> = store
            .bot_revisions(None)
            .unwrap()
            .into_iter()
            .map(|r| r.bot_id)
            .collect();
        for expected in ["alpha", "hunter", "scout", "watchdog"] {
            assert!(ids.contains(&expected.to_owned()), "missing {expected}");
        }
        let user = ActorContext::user();
        assert!(store
            .change_bot(&user, BotChange::Delete { id: "alpha".into() })
            .is_err());
        let created = store
            .change_bot(
                &user,
                BotChange::Save {
                    id: "keeper".into(),
                    base: None,
                    profile: Box::new(Profile {
                        name: "Keeper".into(),
                        role: "hunter".into(),
                        avatar: "ear-clip".into(),
                        color: "#f06e5c".into(),
                        instructions: "Maintains docs and release notes.".into(),
                        soul: String::new(),
                        skills: Vec::new(),
                        routing: RoleModelConfig::default(),
                        ask: false,
                        read_only: false,
                        projects: Vec::new(),
                        archived: false,
                    }),
                },
            )
            .unwrap();
        assert_eq!(created.profile.avatar, "ear-clip");
        let alpha = ActorContext::alpha();
        assert!(store
            .change_bot(&alpha, BotChange::Delete { id: "alpha".into() })
            .is_err());
        assert!(store
            .change_bot(
                &ActorContext::child_of(&alpha),
                BotChange::Delete {
                    id: "keeper".into()
                }
            )
            .is_err());
        let deleted = store
            .change_bot(
                &user,
                BotChange::Delete {
                    id: "keeper".into(),
                },
            )
            .unwrap();
        assert_eq!(deleted.status, "deleted");
        assert!(store
            .bot_revisions(None)
            .unwrap()
            .into_iter()
            .all(|r| r.bot_id != "keeper"));
    }

    #[test]
    fn v12_store_with_only_alpha_migrates_to_four_default_bots() {
        let db_path =
            std::env::temp_dir().join(format!("dingo-v12-bots-{}.db", uuid::Uuid::new_v4()));
        {
            let store = SqliteStore::open(&db_path).unwrap();
            let conn = store.lock_conn().unwrap();
            conn.execute_batch(
                "DELETE FROM bots WHERE id != 'alpha';
                 DELETE FROM bot_revisions WHERE bot_id != 'alpha';
                 DELETE FROM bot_revisions WHERE bot_id = 'alpha' AND version > 1;",
            )
            .unwrap();
            let virgin_alpha = Profile {
                name: "Alpha".into(),
                role: "orchestrator".into(),
                avatar: String::new(),
                color: String::new(),
                instructions: String::new(),
                soul: String::new(),
                skills: Vec::new(),
                routing: RoleModelConfig::default(),
                ask: false,
                read_only: false,
                projects: Vec::new(),
                archived: false,
            };
            conn.execute(
                "UPDATE bot_revisions SET config_json = ?1, status = 'active' WHERE bot_id = 'alpha'",
                [serde_json::to_string(&virgin_alpha).unwrap()],
            )
            .unwrap();
            conn.execute(
                "UPDATE bots SET active_revision = (SELECT id FROM bot_revisions WHERE bot_id = 'alpha' LIMIT 1) WHERE id = 'alpha'",
                [],
            )
            .unwrap();
            set_user_version(&conn, 12).unwrap();
        }

        let reopened = SqliteStore::open(&db_path).unwrap();
        let version: i32 = reopened
            .lock_conn()
            .unwrap()
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(version, CURRENT_SCHEMA_VERSION);
        assert_eq!(version, crate::store::CURRENT_SCHEMA_VERSION);

        let bots = reopened.bot_revisions(None).unwrap();
        let ids: Vec<&str> = bots.iter().map(|r| r.bot_id.as_str()).collect();
        for expected in ["alpha", "hunter", "scout", "watchdog"] {
            assert!(ids.contains(&expected), "missing {expected} after v12->v13");
        }
        let alpha = bots.iter().find(|r| r.bot_id == "alpha").unwrap();
        assert_eq!(alpha.profile.color, "#2eb8a6");
        assert_eq!(alpha.profile.avatar, "none");
        drop(reopened);
        let _ = std::fs::remove_file(&db_path);
    }
}
