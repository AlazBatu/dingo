//! Only the private editor can create rooms or start a discussion.
use super::*;
use dingo_core::store::{rooms::Room, SqliteStore};
use serde_json::{json, Value};

use dingo_core::store::rooms::Action;
fn load(db: &SqliteStore, id: &str) -> Result<Room, String> {
    db.rooms(Some(id))
        .map_err(|e| e.to_string())?
        .pop()
        .ok_or("Room not found".into())
}
pub(super) fn api(dir: &Path, query: &str, body: Option<&str>) -> Result<Value, String> {
    let db = crate::open_store(dir)?;
    let Some(raw) = body else {
        let id = query_param(query, "id");
        let mut rooms = db.rooms(None).map_err(|e| e.to_string())?;
        let mut selected = None;
        let mut items = Vec::new();
        for room in rooms.drain(..) {
            items.push(
                json!({"id":room.id,"name":room.name,"status":room.status,"members":room.members}),
            );
            if id.as_ref() == Some(&room.id) {
                selected = Some(room)
            }
        }
        return Ok(json!({"rooms":items,"room":selected}));
    };
    let action: Action = serde_json::from_str(raw).map_err(|e| e.to_string())?;
    let mut room = match action {
        Action::Create {
            name,
            project,
            members,
        } => return Ok(json!({"room":db.new_room(&name,project,members)?})),
        Action::Send { ref id, .. } | Action::Stop { ref id } | Action::Note { ref id, .. } => {
            load(&db, id)?
        }
    };
    match action {
        Action::Send { text, reply, .. } => room.send(&text, reply)?,
        Action::Stop { .. } => {
            room.queue.clear();
            room.status = "stopped".into();
        }
        Action::Note { text, .. } => {
            if room.status == "running" {
                return Err("Wait for this discussion to finish or stop it first".into());
            }
            let text = text.trim();
            if text.is_empty() || text.chars().count() > 2000 {
                return Err("Use 1–2000 characters".into());
            }
            room.notes.push(text.into());
        }
        Action::Create { .. } => unreachable!(),
    }
    db.save_room(&mut room)?;
    let result = json!({"room":room});
    if room.status == "running" {
        let dir = dir.to_owned();
        thread::spawn(move || {
            while room.status == "running" && db.room_current(&room) {
                if let Err(e) = turn(&dir, &db, &room).and_then(|body| room.receive(&body)) {
                    room.error = Some(e);
                    room.status = "failed".into();
                    room.queue.clear();
                }
                if db.save_room(&mut room).is_err() {
                    break;
                }
            }
        });
    }
    Ok(result)
}

fn turn(dir: &Path, db: &SqliteStore, room: &Room) -> Result<String, String> {
    let bot = room.queue.front().ok_or("No speaker")?;
    let rev = db.bot_snapshot(bot, None).map_err(|e| e.to_string())?;
    if rev.profile.archived {
        return Err("Bot archived".into());
    }
    if let Some(path) = &room.project {
        if !path.is_dir() {
            return Err("Project unavailable".into());
        }
        rev.check_project(path).map_err(|e| e.to_string())?;
    }
    let start = ClientRequest::Start {
        prompt: room.prompt().into(),
        bot_id: Some(bot.clone()),
        role_name: Some(rev.profile.role),
        trigger: Some(
            if room.project.is_some() {
                "room"
            } else {
                "room_chat"
            }
            .into(),
        ),
        project_root: room.project.clone().unwrap_or_default(),
        provider: None,
        watchdog: None,
        no_review: true,
        auto_merge: false,
        parent_run_id: None,
        isolated_worktree: false,
        model: None,
        effort: None,
        soul: None,
        meeting_draft: None,
    };
    let run_id = daemon_call(dir, start, Duration::from_secs(30))?
        .into_iter()
        .find_map(|m| match m {
            ServerMessage::Started { run_id } => Some(run_id),
            _ => None,
        })
        .ok_or("Bot did not start")?;
    let started = Instant::now();
    loop {
        if !db.room_current(room) || started.elapsed() > Duration::from_secs(900) {
            let _ = daemon_call(
                dir,
                ClientRequest::Cancel { run_id },
                Duration::from_secs(10),
            );
            return Err("Room turn interrupted or timed out".into());
        }
        let run = db
            .get_run(&run_id)
            .map_err(|e| e.to_string())?
            .ok_or("Missing room run")?;
        match run.status {
            RunStatus::Completed | RunStatus::ReadyForMerge => {
                return run.summary.ok_or("Bot returned no answer".into())
            }
            RunStatus::Failed | RunStatus::Cancelled => {
                return Err(run.error.unwrap_or_else(|| run.status.as_str().into()))
            }
            _ => thread::sleep(Duration::from_millis(450)),
        }
    }
}
