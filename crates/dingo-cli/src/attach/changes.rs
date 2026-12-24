//! Changed files of a session, read from its unified diff.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ChangeKind {
    Same,
    Added,
    Removed,
    /// The start of another part of the file.
    Part,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ChangeLine {
    pub(crate) kind: ChangeKind,
    /// Line number in the new file, or in the old one for a removed line.
    pub(crate) number: Option<usize>,
    pub(crate) text: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct ChangedFile {
    pub(crate) path: String,
    /// `new file`, `deleted`, `renamed`, `binary` or nothing.
    pub(crate) note: &'static str,
    pub(crate) added: usize,
    pub(crate) removed: usize,
    pub(crate) lines: Vec<ChangeLine>,
}

/// Total added and removed lines.
pub(crate) fn change_totals(files: &[ChangedFile]) -> (usize, usize) {
    files.iter().fold((0, 0), |(added, removed), file| {
        (added + file.added, removed + file.removed)
    })
}

pub(crate) fn parse_diff(diff: &str) -> Vec<ChangedFile> {
    let mut files: Vec<ChangedFile> = Vec::new();
    // Lines the current part still has, so that a removed line `-- x` is not read as a header.
    let (mut old_left, mut new_left) = (0usize, 0usize);
    let (mut old_at, mut new_at) = (0usize, 0usize);
    for line in diff.lines() {
        if old_left > 0 || new_left > 0 {
            let Some(file) = files.last_mut() else { break };
            let (kind, number) = match line.as_bytes().first() {
                Some(b'+') => (ChangeKind::Added, new_at),
                Some(b'-') => (ChangeKind::Removed, old_at),
                // "\\ No newline at end of file" belongs to no line.
                Some(b'\\') => continue,
                _ => (ChangeKind::Same, new_at),
            };
            if kind != ChangeKind::Added {
                old_left = old_left.saturating_sub(1);
                old_at += 1;
            }
            if kind != ChangeKind::Removed {
                new_left = new_left.saturating_sub(1);
                new_at += 1;
            }
            file.added += usize::from(kind == ChangeKind::Added);
            file.removed += usize::from(kind == ChangeKind::Removed);
            file.lines.push(ChangeLine {
                kind,
                number: Some(number),
                text: line.get(1..).unwrap_or("").replace('\t', "    "),
            });
            continue;
        }
        if let Some(rest) = line.strip_prefix("diff --git ") {
            let path = rest.rsplit_once(" b/").map_or(rest, |(_, path)| path);
            files.push(ChangedFile {
                path: path.trim_matches('"').to_owned(),
                ..ChangedFile::default()
            });
            continue;
        }
        let Some(file) = files.last_mut() else {
            continue;
        };
        if line.starts_with("new file") {
            file.note = "new file";
        } else if line.starts_with("deleted file") {
            file.note = "deleted";
        } else if line.starts_with("rename to ") {
            file.note = "renamed";
        } else if line.starts_with("Binary files") {
            file.note = "binary";
        } else if let Some(((old, old_len), (new, new_len), title)) = parse_part(line) {
            (old_at, old_left, new_at, new_left) = (old, old_len, new, new_len);
            if !file.lines.is_empty() || !title.is_empty() {
                file.lines.push(ChangeLine {
                    kind: ChangeKind::Part,
                    number: None,
                    text: title.to_owned(),
                });
            }
        } else if line.starts_with("[diff truncated") {
            file.lines.push(ChangeLine {
                kind: ChangeKind::Part,
                number: None,
                text: "The rest is too long to show here.".to_owned(),
            });
        }
    }
    files
}

type Span = (usize, usize);

/// Reads `@@ -2,3 +8,7 @@ def drain`.
fn parse_part(line: &str) -> Option<(Span, Span, &str)> {
    let (ranges, title) = line.strip_prefix("@@ -")?.split_once(" @@")?;
    let (old, new) = ranges.split_once(" +")?;
    let span = |text: &str| -> Option<Span> {
        let (start, len) = text.split_once(',').unwrap_or((text, "1"));
        Some((start.parse().ok()?, len.parse().ok()?))
    };
    Some((span(old)?, span(new)?, title.trim()))
}

#[cfg(test)]
mod tests {
    use super::*;

    const DIFF: &str = "diff --git a/src/q.sql b/src/q.sql
index 1..2 100644
--- a/src/q.sql
+++ b/src/q.sql
@@ -1,3 +1,3 @@
 select 1;
--- old comment
+++ new comment
 select 2;
@@ -10 +10,2 @@ create table
 last
+more
\\ No newline at end of file
diff --git a/new.txt b/new.txt
new file mode 100644
--- /dev/null
+++ b/new.txt
@@ -0,0 +1 @@
+hello
";

    #[test]
    fn counts_and_numbers_lines_per_file() {
        let files = parse_diff(DIFF);
        assert_eq!(files.len(), 2);
        assert_eq!(files[0].path, "src/q.sql");
        assert_eq!((files[0].added, files[0].removed), (2, 1));
        // A changed SQL comment looks like a file header, but it is a line.
        assert_eq!(files[0].lines[1].text, "-- old comment");
        assert_eq!(files[0].lines[1].number, Some(2));
        assert_eq!(files[0].lines[2].text, "++ new comment");
        let last = files[0].lines.last().unwrap();
        assert_eq!((last.number, last.text.as_str()), (Some(11), "more"));
        assert_eq!(
            (files[1].path.as_str(), files[1].note),
            ("new.txt", "new file")
        );
        assert_eq!(change_totals(&files), (3, 1));
    }

    #[test]
    fn text_that_is_no_diff_has_no_files() {
        assert!(parse_diff("").is_empty());
        assert!(parse_diff("no changes").is_empty());
    }
}
