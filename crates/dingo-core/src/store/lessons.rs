//! Durable, local-only extraction. A status update enqueues the exact event interval.
//! A crash before the write transaction commits leaves the interval available to retry.
use super::*;
pub(super) const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS lesson_outbox(
 id INTEGER PRIMARY KEY, run_id TEXT NOT NULL REFERENCES runs(id) ON DELETE CASCADE,
 lo INTEGER NOT NULL, hi INTEGER NOT NULL, status TEXT NOT NULL, error TEXT,
 done INTEGER NOT NULL DEFAULT 0, UNIQUE(run_id,hi));
CREATE INDEX IF NOT EXISTS lesson_pending ON lesson_outbox(done,id);
CREATE TRIGGER IF NOT EXISTS enqueue_lessons AFTER UPDATE OF status ON runs
WHEN NEW.status IN ('failed','cancelled','completed','ready_for_merge')
 AND OLD.status != NEW.status AND OLD.status != 'ready_for_merge'
BEGIN
 INSERT OR IGNORE INTO lesson_outbox(run_id,lo,hi,status,error)
 SELECT NEW.id,COALESCE((SELECT MAX(hi) FROM lesson_outbox WHERE run_id=NEW.id),-1),
 COALESCE(MAX(seq),-1),NEW.status,NEW.error FROM events WHERE run_id=NEW.id;
END;
"#;

impl SqliteStore {
    pub(super) fn schedule_lessons(&self) {
        if self.data_dir.is_none() {
            return;
        }
        let db = self.clone();
        let _ = std::thread::Builder::new()
            .name("dingo-lessons".into())
            .spawn(move || {
                if let Err(e) = db.process_lessons() {
                    eprintln!("Dingo lessons: {e}");
                }
            });
    }

    /// May run concurrently on several connections. The conditional claim and memory
    /// writes share a transaction. Processing does not hold the write lock during analysis.
    pub fn process_lessons(&self) -> Result<(), StoreError> {
        loop {
            let job = {
                let conn = self.lock_conn()?;
                conn.query_row("SELECT id,run_id,lo,hi,status,error FROM lesson_outbox WHERE done=0 ORDER BY id LIMIT 1",[],|r|Ok((r.get::<_,i64>(0)?,r.get::<_,String>(1)?,r.get::<_,i64>(2)?,r.get::<_,i64>(3)?,r.get::<_,String>(4)?,r.get::<_,Option<String>>(5)?))).optional()?
            };
            let Some((id, rid, lo, hi, status, error)) = job else {
                return Ok(());
            };
            let Some(mut run) = self.get_run(&rid)? else {
                continue;
            };
            run.error = error;
            run.status =
                RunStatus::from_str(&status).map_err(|e| StoreError::InvalidData(e.to_string()))?;
            let cfg = crate::config::ProjectConfig::load_from_dir(&run.project_root)
                .ok()
                .flatten()
                .unwrap_or_default();
            let mut lessons = Vec::new();
            if cfg.memory.enabled && cfg.memory.auto_capture {
                let mut events = self.list_events_before(&rid, hi.saturating_add(1), 256)?;
                events.retain(|e| e.seq > lo);
                let review = crate::retrospective::generate_retrospective(&run, &events);
                if review.worth_saving {
                    lessons = review.lessons;
                }
            }
            let mut conn = self.lock_conn()?;
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            if tx.execute(
                "UPDATE lesson_outbox SET done=1,error=NULL WHERE id=? AND done=0",
                [id],
            )? == 0
            {
                continue;
            }
            let project = canonical_project_key(&run.project_root);
            for raw in lessons.iter().take(3) {
                let body = crate::security::redact_secrets(raw);
                let title: String = body.chars().take(84).collect();
                if body.is_empty()
                    || !crate::security::scan_untrusted_text(&body).is_empty()
                    || crate::memory::validate_memory_write(&title, &body).is_err()
                {
                    continue;
                }
                let exists:bool=tx.query_row("SELECT EXISTS(SELECT 1 FROM memories WHERE project_root=? AND bot_id IS ? AND (title=? OR body=?))",params![project,run.bot_id,title,body],|r|r.get(0))?;
                if !exists {
                    add_memory_conn(
                        &tx,
                        &run.project_root,
                        Some(&rid),
                        "auto_lesson",
                        MemoryKind::Gotcha,
                        &title,
                        &body,
                        &["learned".to_string()],
                        &[],
                        false,
                    )?;
                }
            }
            let cap = cfg.memory.curated_budget_chars;
            if cap > 0 && !lessons.is_empty() {
                tx.execute("UPDATE memories SET source='archived' WHERE id IN (
                    SELECT id FROM (SELECT id,SUM(length(title)+length(body)) OVER(ORDER BY updated_at_ms DESC,id DESC) AS used
                    FROM memories WHERE project_root=? AND bot_id IS ? AND source='auto_lesson' AND pinned=0)
                    WHERE used>?)",params![project,run.bot_id,cap])?;
            }
            tx.commit()?;
        }
    }
}
