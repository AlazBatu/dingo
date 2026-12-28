//! The parts of a long meeting before the session that gets them exists.
//!
//! They wait in `attachments/<draft>`, a folder with a random name that no agent may read. When
//! the message goes out they move to `attachments/<run>`, as if they had been written there: only
//! that session reads them, and they go when it is deleted.

use std::fs;
use std::path::{Path, PathBuf};

use uuid::Uuid;

use crate::store::SqliteStore;

fn folder(data_dir: &Path, id: &str) -> PathBuf {
    data_dir.join("attachments").join(id)
}

/// Whether `id` can name a draft. It comes from outside and becomes a folder name, so only the
/// exact form that Dingo writes passes, and never the ID of a session.
pub fn is_draft(store: &SqliteStore, id: &str) -> bool {
    Uuid::parse_str(id).is_ok_and(|uuid| uuid.to_string() == id)
        && matches!(store.get_run(id), Ok(None))
}

/// Gives the parts of `draft` to `run_id` and returns `prompt` with their new paths. The draft
/// stays until [`forget`], so a message that could not be sent can go out again.
pub(crate) fn hand_over(
    store: &SqliteStore,
    data_dir: &Path,
    draft: &str,
    run_id: &str,
    prompt: &str,
) -> Result<String, String> {
    if !is_draft(store, draft) {
        return Err("The meeting in this message is not valid. Attach it again.".to_owned());
    }
    let from = folder(data_dir, draft);
    copy_files(&from, &folder(data_dir, run_id)).map_err(|err| {
        forget(data_dir, run_id);
        // The copy can also miss its own folder, so the error alone does not say what is gone.
        if matches!(from.try_exists(), Ok(false)) {
            "The files of the meeting are not there any more. Attach it again.".to_owned()
        } else {
            format!(
                "The files of the meeting could not be copied. Check that the disk has free space, \
                 then send the message again. ({err})"
            )
        }
    })?;
    Ok(prompt.replace(draft, run_id))
}

fn copy_files(from: &Path, to: &Path) -> std::io::Result<()> {
    let files = fs::read_dir(from)?.collect::<Result<Vec<_>, _>>()?;
    fs::create_dir_all(to)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(to, fs::Permissions::from_mode(0o700))?;
    }
    for file in files {
        if file.file_type()?.is_file() {
            fs::copy(file.path(), to.join(file.file_name()))?;
        }
    }
    Ok(())
}

/// Deletes the files that wait for, or belong to, `id`.
pub(crate) fn forget(data_dir: &Path, id: &str) {
    let _ = fs::remove_dir_all(folder(data_dir, id));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_draft_is_only_the_exact_name_of_a_folder_that_no_session_has() {
        let dir = std::env::temp_dir().join(format!("dingo-draft-parts-{}", Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        let store = SqliteStore::open(&dir.join("state.db")).unwrap();
        let draft = Uuid::new_v4().to_string();
        assert!(is_draft(&store, &draft));
        let upper = draft.to_uppercase();
        let bare = draft.replace('-', "");
        let around = format!("../attachments/{draft}");
        for id in ["", "draft", "..", "../..", &upper, &bare, &around] {
            assert!(!is_draft(&store, id), "{id}");
            assert!(hand_over(&store, &dir, id, "run", "text").is_err(), "{id}");
        }
        // Without its files the message would name files that are not there.
        let gone = hand_over(&store, &dir, &draft, "run", "text").unwrap_err();
        assert!(gone.contains("not there any more"), "{gone}");
        assert!(!folder(&dir, "run").exists());

        // They are there, but a file stands where the session gets its folder.
        fs::create_dir_all(folder(&dir, &draft)).unwrap();
        fs::write(folder(&dir, &draft).join("1.md"), "Part 1").unwrap();
        fs::write(folder(&dir, "run"), "").unwrap();
        let failed = hand_over(&store, &dir, &draft, "run", "text").unwrap_err();
        assert!(failed.contains("could not be copied"), "{failed}");
        assert!(!failed.contains("not there any more"), "{failed}");
        assert!(folder(&dir, &draft).join("1.md").exists());
        drop(store);
        let _ = fs::remove_dir_all(&dir);
    }
}
