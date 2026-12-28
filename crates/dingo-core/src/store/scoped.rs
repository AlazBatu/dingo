//! Visibility is resolved in SQL before ranking and limiting results.
//! Empty project keys denote cross-project memory. NULL bot IDs denote shared entries.
use super::*;

#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Scope {
    Global,
    Project,
    Bot,
    BotProject,
}

pub struct Note<'a> {
    pub kind: MemoryKind,
    pub title: &'a str,
    pub body: &'a str,
    pub tags: &'a [String],
    pub files: &'a [String],
    pub pinned: bool,
}

impl SqliteStore {
    pub fn visible_memory(
        &self,
        root: &Path,
        bot: Option<&str>,
        id: i64,
    ) -> Result<Option<MemoryEntry>, StoreError> {
        let conn = self.lock_conn()?;
        let sql=format!("SELECT {MEMORY_SELECT_COLS} FROM memories m WHERE m.id=? AND m.project_root IN ('',?) AND (m.bot_id IS NULL OR m.bot_id=?) AND m.source!='archived'");
        Ok(conn
            .query_row(
                &sql,
                params![id, canonical_project_key(root), bot],
                map_memory_row,
            )
            .optional()?)
    }

    pub fn recall(
        &self,
        root: &Path,
        bot: Option<&str>,
        query: &str,
        kind: Option<MemoryKind>,
        limit: usize,
        index: bool,
    ) -> Result<Vec<MemoryEntry>, StoreError> {
        let conn = self.lock_conn()?;
        let fts = build_fts_match_query(query);
        let join = if fts.is_some() {
            "JOIN memories_fts ON memories_fts.rowid=m.id"
        } else {
            ""
        };
        let filter = if fts.is_some() {
            "memories_fts MATCH ?4"
        } else {
            "(?4='' OR instr(lower(m.title||' '||m.body),lower(?4))>0)"
        };
        let rank = if fts.is_some() {
            "bm25(memories_fts),"
        } else {
            ""
        };
        let visibility = if index {
            CURATED_MEMORY
        } else {
            "m.source!='archived'"
        };
        let sql=format!("SELECT {MEMORY_SELECT_COLS} FROM memories m {join}
           WHERE m.project_root IN ('',?1) AND (m.bot_id IS NULL OR m.bot_id=?2)
           AND (?3 IS NULL OR m.kind=?3) AND {filter} AND {visibility}
           ORDER BY m.pinned DESC,{rank} (m.bot_id IS NOT NULL) DESC,(m.project_root!='') DESC,m.updated_at_ms DESC,m.id DESC LIMIT ?5");
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(
            params![
                canonical_project_key(root),
                bot,
                kind.map(MemoryKind::as_str),
                fts.as_deref().unwrap_or(query),
                limit
            ],
            map_memory_row,
        )?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn write_note(
        &self,
        root: &Path,
        bot: Option<&str>,
        run: Option<&str>,
        scope: Scope,
        note: Note<'_>,
        budget: usize,
        replace: Option<i64>,
    ) -> Result<MemoryEntry, StoreError> {
        self.refuse_to_keep(root, "A note")?;
        let invalid = StoreError::InvalidData;
        crate::memory::validate_memory_write(note.title, note.body).map_err(invalid)?;
        let (title, body) = (&without_secrets(note.title), &without_secrets(note.body));
        let note = Note {
            title,
            body,
            ..note
        };
        // People write their notes without a run.
        let source = if run.is_some() { "agent" } else { "human" };
        let owner = match scope {
            Scope::Bot | Scope::BotProject => {
                Some(bot.ok_or_else(|| invalid("missing bot identity".into()))?)
            }
            _ => None,
        };
        let project = match scope {
            Scope::Global | Scope::Bot => String::new(),
            _ => canonical_project_key(root),
        };
        let mut conn = self.lock_conn()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let id = if let Some(id) = replace {
            let exists:bool=tx.query_row("SELECT EXISTS(SELECT 1 FROM memories WHERE id=? AND project_root=? AND bot_id IS ?)",params![id,project,owner],|r|r.get(0))?;
            if !exists {
                return Err(invalid("memory outside selected scope".into()));
            }
            Some(id)
        } else {
            tx.query_row("SELECT id FROM memories WHERE project_root=? AND bot_id IS ? AND title=? AND body=? AND kind=? AND source!='archived' LIMIT 1",
                params![project,owner,note.title.trim(),note.body.trim(),note.kind.as_str()],|r|r.get(0)).optional()?
        };
        if budget > 0 && note.kind != MemoryKind::Handoff {
            let used:usize=tx.query_row(&format!("SELECT COALESCE(SUM({MEMORY_CHARS}),0) FROM memories m WHERE project_root=? AND bot_id IS ? AND id IS NOT ? AND {CURATED_MEMORY}"),params![project,owner,id],|r|r.get(0))?;
            if used + note.title.trim().chars().count() + note.body.trim().chars().count() > budget
            {
                return Err(invalid("curated memory budget exceeded".into()));
            }
        }
        let id = if let Some(id) = id {
            if replace.is_some() {
                tx.execute("UPDATE memories SET kind=?,title=?,body=?,tags_json=?,files_json=?,pinned=?,updated_at_ms=?,source=? WHERE id=?",params![note.kind.as_str(),note.title.trim(),note.body.trim(),serde_json::to_string(note.tags)?,serde_json::to_string(note.files)?,note.pinned,now_ms(),source,id])?;
                sync_memory_fts(&tx, id, note.title, note.body, note.tags, note.files);
            }
            id
        } else {
            let row = add_memory_conn(
                &tx,
                root,
                run,
                source,
                note.kind,
                note.title,
                note.body,
                note.tags,
                note.files,
                note.pinned,
            )?;
            tx.execute(
                "UPDATE memories SET project_root=?,bot_id=? WHERE id=?",
                params![project, owner, row.id],
            )?;
            row.id
        };
        let saved = get_memory_conn(&tx, id)?.ok_or_else(|| invalid("memory missing".into()))?;
        tx.commit()?;
        Ok(saved)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn scope_applies_before_search_and_limits() {
        let db = SqliteStore::open_in_memory().unwrap();
        let root = Path::new("/repo");
        let mut ids = vec![];
        for scope in [Scope::Global, Scope::Project, Scope::Bot, Scope::BotProject] {
            let save = || {
                db.write_note(
                    root,
                    Some("atlas"),
                    None,
                    scope,
                    Note {
                        kind: MemoryKind::Decision,
                        title: "needle",
                        body: "body",
                        tags: &[],
                        files: &[],
                        pinned: false,
                    },
                    16,
                    None,
                )
                .unwrap()
                .id
            };
            let id = save();
            assert_eq!(id, save());
            ids.push(id);
        }
        for (path, bot, n) in [
            ("/repo", "atlas", 4),
            ("/repo", "beta", 2),
            ("/other", "atlas", 2),
            ("/other", "beta", 1),
        ] {
            assert_eq!(
                db.recall(Path::new(path), Some(bot), "needle", None, 12, false)
                    .unwrap()
                    .len(),
                n
            );
        }
        assert!(db
            .visible_memory(root, Some("beta"), ids[3])
            .unwrap()
            .is_none());
        assert_eq!(
            db.recall(root, Some("beta"), "", None, 1, true).unwrap()[0].id,
            ids[1]
        );
    }
}
