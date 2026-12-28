//! A meeting for an agent. It gets the words themselves: the folder of the meetings is often closed
//! to it, as macOS does with `Documents`.
//!
//! Every provider reads a message from stdin or HTTP, so only the context of the model limits its
//! length. A longer meeting goes into files beside the pictures of the chat, which every agent of
//! the session can read, and nobody else. See `dingo_core::draft_parts` for a chat that is not there yet.
use crate::attach::save_attachment;
use std::path::Path;

/// What meetings may take of one message. That is about 80,000 tokens, or four hours of talk, and
/// leaves room in the 128,000 that the smallest current models hold.
const WHOLE_BYTES: usize = 240_000;
/// What the file tools of all agents show in one go. The tightest stops at 50 KB.
const PART_BYTES: usize = 40_000;

/// The text for the message, and the number of files that it names.
pub(super) struct Attached {
    pub text: String,
    pub parts: usize,
}

/// `chat` is the session that the message is for, or the ID of the draft that starts one. `used` is what
/// the other meetings in the message take.
pub(super) fn meeting(
    data_dir: &Path,
    chat: &str,
    content: &str,
    used: usize,
) -> Result<Attached, String> {
    let content = content.trim();
    if used.saturating_add(content.len()) <= WHOLE_BYTES {
        return Ok(Attached {
            text: content.to_owned(),
            parts: 0,
        });
    }
    let parts = split(content, PART_BYTES);
    let count = parts.len();
    let mut files = String::new();
    for (n, part) in parts.iter().enumerate() {
        let text = format!("Part {} of {count} of a meeting.\n\n{part}", n + 1);
        let path =
            save_attachment(data_dir, chat, text.as_bytes(), "md").map_err(|e| e.to_string())?;
        files.push_str(&format!("{}. {}\n", n + 1, path.display()));
    }
    Ok(Attached {
        text: format!(
            "This meeting is too long for one message. All of it is in {count} files, in this order:\n\n\
             {files}\n\
             Read every file before you answer, and leave none out.\n\
             - If you can start subagents, give each file to one of them, a few at a time. Ask each for the decisions, tasks, names, numbers, dates and open questions in its file, with who said it and when. Then work from their answers.\n\
             - If you cannot, read the files yourself, one after the other, and note the same after each.\n\
             If a tool shows only a piece of a file, read the rest of it as well."
        ),
        parts: count,
    })
}

/// Cuts `text` between lines into parts of at most `limit` bytes. A line that is longer is cut too.
fn split(text: &str, limit: usize) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut rest = text;
    while rest.len() > limit {
        let end = (0..=limit).rev().find(|at| rest.is_char_boundary(*at));
        let end = end.filter(|at| *at > 0).unwrap_or(rest.len());
        let cut = rest[..end].rfind('\n').map_or(end, |at| at + 1);
        let (part, after) = rest.split_at(cut);
        parts.push(part);
        rest = after;
    }
    parts.push(rest);
    parts
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Folder(std::path::PathBuf);

    impl Folder {
        fn new() -> Self {
            let name = format!("dingo-meeting-parts-{}", uuid::Uuid::new_v4());
            Self(std::env::temp_dir().join(name))
        }
    }

    impl Drop for Folder {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn talk(lines: usize) -> String {
        let line = |n| {
            format!("- **[{n:04}] Ayşe:** Satır {n}, bütçe ve ölçüm üzerine uzunca bir cümle.\n")
        };
        "# Uzun toplantı\n\n".to_owned() + &(0..lines).map(line).collect::<String>()
    }

    #[test]
    fn a_meeting_of_an_afternoon_goes_whole_into_the_message() {
        let content = talk(2_500);
        assert!(content.len() > 200_000);
        let made = meeting(Path::new("/no/such/folder"), "draft", &content, 0).unwrap();
        assert_eq!((made.text.as_str(), made.parts), (content.trim(), 0));
    }

    #[test]
    fn a_longer_one_goes_into_files_that_hold_every_line() {
        let dir = Folder::new();
        let content = talk(9_000);
        for chat in ["draft", "run-1"] {
            let made = meeting(&dir.0, chat, &content, 0).unwrap();
            let folder = dir.0.join("attachments").join(chat);
            let named: Vec<_> = made
                .text
                .lines()
                .filter_map(|line| line.split_once(". ")?.1.strip_suffix(".md"))
                .map(|path| std::path::PathBuf::from(format!("{path}.md")))
                .collect();
            assert_eq!(named.len(), made.parts);
            assert!(named.iter().all(|path| path.starts_with(&folder)));
            let mut read = String::new();
            for path in &named {
                let part = std::fs::read_to_string(path).unwrap();
                assert!(part.len() <= 50_000, "{}", part.len());
                read.push_str(part.split_once("\n\n").unwrap().1);
            }
            assert_eq!(read, content.trim());
            assert!(made.text.len() < 10_000);
        }
    }

    #[test]
    fn several_meetings_share_the_room_of_one_message() {
        let dir = Folder::new();
        let content = talk(1_500);
        assert_eq!(meeting(&dir.0, "draft", &content, 0).unwrap().parts, 0);
        assert!(meeting(&dir.0, "draft", &content, 200_000).unwrap().parts > 0);
    }

    #[test]
    fn a_cut_loses_nothing_and_breaks_no_letter() {
        for text in [
            "ş".repeat(1000),
            "ab\n".repeat(400),
            "çok uzun\n\nsatır".repeat(90),
        ] {
            let parts = split(&text, 101);
            assert_eq!(parts.concat(), text);
            assert!(parts
                .iter()
                .all(|part| !part.is_empty() && part.len() <= 101));
        }
    }
}
