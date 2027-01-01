//! Commit messages for Dingo worktree commits: either a `COMMIT: <title>` aside answer or file names.

use regex::Regex;
use std::sync::OnceLock;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileChangeKind {
    Added,
    Deleted,
    Updated,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChangedFile {
    pub path: String,
    pub kind: FileChangeKind,
}

fn commit_line_regex() -> &'static Regex {
    static LINE: OnceLock<Regex> = OnceLock::new();
    LINE.get_or_init(|| Regex::new(r"^[*_`]*COMMIT[*_`]*:[*_`]*\s*(.*)$").expect("regex"))
}

pub fn is_commit_line(line: &str) -> bool {
    commit_line_regex().is_match(line.trim())
}

pub(crate) fn without_answers(text: &str) -> String {
    text.split_inclusive('\n')
        .filter(|line| !is_commit_line(line.trim_end()))
        .collect()
}

fn is_valid_title(title: &str) -> bool {
    (3..=72).contains(&title.chars().count())
        && !title.chars().any(char::is_control)
        && title.chars().any(char::is_alphanumeric)
}

/// Accepts exactly one non-empty `COMMIT: <title>` line with 3..=72 printable chars.
pub fn parse_commit_title(answer: &str) -> Option<String> {
    let mut lines = answer.lines().map(str::trim).filter(|l| !l.is_empty());
    let line = lines.next()?;
    if lines.next().is_some() {
        return None;
    }
    let title = commit_line_regex().captures(line)?.get(1)?.as_str().trim();
    is_valid_title(title).then(|| title.to_owned())
}

fn list_section(p: &mut String, head: &str, items: &[&str], max: usize) {
    if items.is_empty() {
        return;
    }
    p.push_str(head);
    for s in items.iter().take(max) {
        p.push_str("\n- ");
        p.push_str(s);
    }
    if items.len() > max {
        p.push_str(&format!("\nand {} more", items.len() - max));
    }
}

pub fn ask_for_commit_title(recent_titles: &[String], files: &[ChangedFile]) -> String {
    let mut prompt = String::from(
        "[Dingo asks this. The user sees neither the question nor your answer.]\n\
         Write a one-line commit title for the uncommitted changes listed below, in the language and style of the project's earlier commits.\n\
         Answer with one line and nothing else:\nCOMMIT: <title>\n\
         At most 72 characters after `COMMIT: `. Use no tool and go on with nothing.",
    );
    let recent: Vec<&str> = recent_titles.iter().map(String::as_str).collect();
    let paths: Vec<&str> = files.iter().map(|f| f.path.as_str()).collect();
    list_section(
        &mut prompt,
        "\n\nRecent commits on the base branch:",
        &recent,
        5,
    );
    list_section(&mut prompt, "\n\nFiles in this commit:", &paths, 20);
    prompt
}

fn file_basename(path: &str) -> String {
    let t = path.trim_end_matches('/');
    let n = if t.is_empty() {
        path
    } else {
        t.rsplit('/').next().unwrap_or(t)
    };
    n.replace(['\0', '\r', '\n'], " ")
}

pub fn plain_title(files: &[ChangedFile]) -> String {
    let Some(first) = files.first() else {
        return "Update files".to_owned();
    };
    let verb = if files.iter().all(|f| f.kind == FileChangeKind::Added) {
        "Add"
    } else if files.iter().all(|f| f.kind == FileChangeKind::Deleted) {
        "Delete"
    } else {
        "Update"
    };
    let n = file_basename(&first.path);
    match files.len() {
        1 => format!("{verb} {n}"),
        2 => format!("{verb} {n} and {}", file_basename(&files[1].path)),
        c => format!("{verb} {n} and {} more files", c - 1),
    }
}

pub fn build_commit_message(
    title: Option<&str>,
    files: &[ChangedFile],
    verified: &[String],
) -> String {
    let header = title
        .map(str::trim)
        .filter(|t| is_valid_title(t))
        .map_or_else(|| plain_title(files), ToOwned::to_owned);
    let mut body: Vec<String> = files
        .iter()
        .take(6)
        .map(|f| format!("- {}", f.path))
        .collect();
    if files.len() > 6 {
        body.push(format!("and {} more", files.len() - 6));
    }
    if !verified.is_empty() {
        let mut cmds: Vec<String> = verified
            .iter()
            .take(3)
            .map(|c| format!("`{}`", c.trim().chars().take(40).collect::<String>()))
            .collect();
        if verified.len() > 3 {
            cmds.push(format!("and {} more", verified.len() - 3));
        }
        body.push(format!("Verified: {}", cmds.join(", ")));
    }
    if body.is_empty() {
        header
    } else {
        format!("{header}\n\n{}", body.join("\n"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_plain_body_prompt_and_strip() {
        use FileChangeKind::*;
        let f = |p: &str, kind| ChangedFile {
            path: p.into(),
            kind,
        };
        assert_eq!(
            parse_commit_title("COMMIT: Fix crash"),
            Some("Fix crash".into())
        );
        assert_eq!(
            parse_commit_title("**COMMIT:** Türkçe başlık"),
            Some("Türkçe başlık".into())
        );
        assert_eq!(
            parse_commit_title(&format!("COMMIT: {}", "a".repeat(72))),
            Some("a".repeat(72))
        );
        for bad in [
            "",
            "COMMIT: ab",
            &format!("COMMIT: {}", "a".repeat(73)),
            "COMMIT: A\nCOMMIT: B",
            "Karar: RED",
            "Individual quota reached",
            "commit: low",
            "- COMMIT: x",
            "COMMIT: ***",
            "COMMIT: a\u{7}b",
        ] {
            assert_eq!(parse_commit_title(bad), None, "{bad:?}");
        }
        assert_eq!(plain_title(&[f("a/b.rs", Added)]), "Add b.rs");
        assert_eq!(
            plain_title(&[f("a.rs", Deleted), f("b.rs", Deleted)]),
            "Delete a.rs and b.rs"
        );
        assert_eq!(
            plain_title(&[f("a.rs", Updated), f("b.rs", Added), f("c.rs", Updated)]),
            "Update a.rs and 2 more files"
        );
        let files: Vec<_> = ('a'..='h')
            .map(|c| f(&format!("src/{c}.rs"), Added))
            .collect();
        let ver = vec![
            "cargo test -p dingo-core".into(),
            "cargo clippy".into(),
            "cargo fmt --check".into(),
            "extra".into(),
        ];
        assert_eq!(build_commit_message(Some("Add"), &files, &ver), "Add\n\n- src/a.rs\n- src/b.rs\n- src/c.rs\n- src/d.rs\n- src/e.rs\n- src/f.rs\nand 2 more\nVerified: `cargo test -p dingo-core`, `cargo clippy`, `cargo fmt --check`, and 1 more");
        assert!(ask_for_commit_title(&["fix: old".into()], &files).contains("COMMIT: <title>"));
        assert_eq!(without_answers("COMMIT: Fix\nVisible\n"), "Visible\n");
    }
}
