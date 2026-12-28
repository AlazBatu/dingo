//! Shows a file a session made or used, without the program that belongs to it.
//!
//! A damaged document can crash or stall its reader. So every document is converted by a
//! short-lived `dingo preview-helper` process: at worst the preview fails, never Dingo.
mod helper;
mod numfmt;

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;
use std::time::Duration;

use dingo_core::adapter::AgentEvent;
use dingo_core::process::{run_command_capture, RunCommandOptions};
use dingo_core::store::{RunRecord, SqliteStore, StoredEvent};
use serde_json::{json, Value};

pub use helper::{limit_memory, run as run_helper};

const MAX_TEXT_BYTES: u64 = 2 * 1024 * 1024;
const MAX_MEDIA_BYTES: u64 = 256 * 1024 * 1024;
const MAX_DOCUMENT_BYTES: u64 = 100 * 1024 * 1024;
const MAX_HELPER_OUTPUT: usize = 48 * 1024 * 1024;
const HELPER_TIME: Duration = Duration::from_secs(20);
/// Megabytes a document may take while it is read.
pub const HELPER_MEMORY_MB: u64 = 1024;
const MAX_LISTED_FILES: usize = 200;

/// How a file is shown, told by its extension.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// The browser draws the bytes itself. Carries the content type.
    Media(&'static str),
    /// Read as text. The name says how the page lays it out.
    Text(&'static str),
    /// Converted by the helper.
    Document(&'static str),
}

impl Kind {
    pub fn of(path: &Path) -> Option<Self> {
        let ext = path.extension()?.to_str()?.to_ascii_lowercase();
        Some(match ext.as_str() {
            "png" => Self::Media("image/png"),
            "jpg" | "jpeg" => Self::Media("image/jpeg"),
            "gif" => Self::Media("image/gif"),
            "webp" => Self::Media("image/webp"),
            "avif" => Self::Media("image/avif"),
            "bmp" => Self::Media("image/bmp"),
            "ico" => Self::Media("image/x-icon"),
            "svg" => Self::Media("image/svg+xml"),
            "mp3" => Self::Media("audio/mpeg"),
            "wav" => Self::Media("audio/wav"),
            "m4a" => Self::Media("audio/mp4"),
            "ogg" => Self::Media("audio/ogg"),
            "mp4" | "m4v" => Self::Media("video/mp4"),
            "mov" => Self::Media("video/quicktime"),
            "webm" => Self::Media("video/webm"),
            "docx" | "doc" | "pptx" | "ppt" => Self::Document("office"),
            "xlsx" | "xlsm" | "xls" | "xlsb" | "ods" => Self::Document("sheet"),
            "csv" | "tsv" => Self::Document("csv"),
            "pdf" => Self::Document("pdf"),
            "mmd" | "mermaid" => Self::Document("mermaid"),
            "md" | "markdown" => Self::Text("markdown"),
            "html" | "htm" => Self::Text("html"),
            "ipynb" => Self::Text("notebook"),
            "excalidraw" => Self::Text("excalidraw"),
            "txt" | "log" | "json" | "jsonl" | "yaml" | "yml" | "toml" | "ini" | "xml" | "sql"
            | "rs" | "py" | "js" | "mjs" | "ts" | "tsx" | "jsx" | "css" | "scss" | "go"
            | "java" | "kt" | "swift" | "c" | "h" | "cpp" | "hpp" | "cs" | "rb" | "php" | "sh"
            | "ps1" | "lua" | "r" | "diff" | "patch" | "tex" | "vue" | "svelte" => {
                Self::Text("code")
            }
            _ => return None,
        })
    }

    fn name(self) -> &'static str {
        match self {
            Self::Media(t) if t.starts_with("image/") => "image",
            Self::Media(t) if t.starts_with("audio/") => "audio",
            Self::Media(_) => "video",
            Self::Text(name) | Self::Document(name) => name,
        }
    }
}

/// Folders a session works in, the most specific first.
pub fn roots(run: &RunRecord) -> Vec<PathBuf> {
    run.worktree_path
        .iter()
        .chain([&run.project_root])
        .filter_map(|p| p.canonicalize().ok())
        .collect()
}

/// Whether the file is a page that a browser runs.
pub fn is_page(path: &Path) -> bool {
    Kind::of(path) == Some(Kind::Text("html"))
}

/// Finds the file `named` by an agent, which may be relative to either folder.
fn locate(named: &str, roots: &[PathBuf]) -> Option<PathBuf> {
    let named = named.strip_prefix("file://").unwrap_or(named);
    // `file:///C:/a.txt` names a drive, not a folder called `C:`.
    let drive = |s: &&str| s.as_bytes().get(1) == Some(&b':');
    let named = named.strip_prefix('/').filter(drive).unwrap_or(named);
    let path = Path::new(named);
    let found = if path.is_absolute() {
        path.canonicalize().ok()
    } else if let Ok(rest) = path.strip_prefix("~") {
        dingo_core::config::user_home_dir()?
            .join(rest)
            .canonicalize()
            .ok()
    } else {
        roots.iter().find_map(|r| r.join(path).canonicalize().ok())
    }?;
    found.is_file().then_some(found)
}

/// Every path-like word in `text`: whole quoted parts first, since a name may hold spaces.
fn words(text: &str) -> impl Iterator<Item = &str> {
    let quoted = text.split(['`', '"', '\'', '\n']);
    let single = text.split(|c: char| c.is_whitespace() || "`\"'()[]<>|;,=".contains(c));
    quoted
        .chain(single)
        .map(|w| w.trim().trim_end_matches(['.', ':', '!', '?']))
        .filter(|w| w.len() < 400 && Kind::of(Path::new(w)).is_some())
}

#[derive(Debug, Default, Clone)]
struct Mentions {
    written: BTreeSet<String>,
    seen: BTreeSet<String>,
}

/// What the events of `run` name. Events are only ever added, so each one is read once.
fn mentions_of(store: &SqliteStore, run: &RunRecord) -> Result<Mentions, String> {
    type Key = (String, PathBuf, i64);
    static READ: Mutex<BTreeMap<Key, (i64, Mentions)>> = Mutex::new(BTreeMap::new());
    const KEPT: usize = 64;
    let key = (run.id.clone(), run.project_root.clone(), run.created_at_ms);
    let mut read = READ.lock().unwrap_or_else(|e| e.into_inner());
    if read.len() >= KEPT && !read.contains_key(&key) {
        read.clear();
    }
    let (last, known) = read.entry(key).or_insert((-1, Mentions::default()));
    let events = store
        .list_events_after(&run.id, *last)
        .map_err(|e| e.to_string())?;
    if let Some(event) = events.last() {
        *last = event.seq;
        collect_mentions(&events, known);
    }
    Ok(known.clone())
}

fn collect_mentions(events: &[StoredEvent], out: &mut Mentions) {
    for stored in events {
        match &stored.event {
            AgentEvent::ToolCall { name, input } => {
                let name = name.to_ascii_lowercase();
                let writes = ["write", "edit", "patch", "create"]
                    .iter()
                    .any(|w| name.contains(w));
                for key in ["path", "file_path", "filePath", "Path", "file"] {
                    if let Some(path) = input[key].as_str() {
                        let set = if writes {
                            &mut out.written
                        } else {
                            &mut out.seen
                        };
                        set.insert(path.to_owned());
                    }
                }
                // Codex names the changed files as keys.
                if let Some(changes) = input["changes"].as_object() {
                    out.written.extend(changes.keys().cloned());
                }
                for key in ["command", "cmd", "CommandLine", "code"] {
                    if let Some(command) = input[key].as_str() {
                        out.seen.extend(words(command).map(str::to_owned));
                    }
                }
            }
            AgentEvent::TextDelta { text } if stored.role != "system" => {
                out.seen.extend(words(text).map(str::to_owned));
            }
            _ => {}
        }
    }
}

/// Files that differ from the branch the session started on, or are new.
fn changed_in(root: &Path, base: Option<&str>) -> Option<HashSet<PathBuf>> {
    let git = |args: &[&str]| {
        let out = dingo_core::git::command(root, args).ok()?.output().ok()?;
        out.status.success().then_some(out.stdout)
    };
    let mut names = git(&[
        "ls-files",
        "-z",
        "--others",
        "--modified",
        "--exclude-standard",
    ])?;
    if let Some(base) = base.filter(|b| !b.starts_with('-')) {
        let range = format!("{base}...HEAD");
        names.extend(git(&["diff", "-z", "--name-only", "--relative", &range]).unwrap_or_default());
    }
    Some(
        names
            .split(|b| *b == 0)
            .filter(|n| !n.is_empty())
            .filter_map(|n| {
                root.join(String::from_utf8_lossy(n).as_ref())
                    .canonicalize()
                    .ok()
            })
            .collect(),
    )
}

/// The files of a session and what happened to them: `made` or `used`.
fn session_files(store: &SqliteStore, run: &RunRecord) -> Result<BTreeMap<PathBuf, bool>, String> {
    let mut family = vec![run.clone()];
    family.extend(store.list_children(&run.id).map_err(|e| e.to_string())?);
    let mut files: BTreeMap<PathBuf, bool> = BTreeMap::new();
    for run in &family {
        let roots = roots(run);
        let mentions = mentions_of(store, run)?;
        for name in &mentions.written {
            if let Some(path) = locate(name, &roots) {
                files.insert(path, true);
            }
        }
        // Scripts write files no tool call names, so for the rest the disk decides.
        let changed = roots
            .first()
            .filter(|_| run.worktree_path.is_some())
            .and_then(|root| Some((root, changed_in(root, run.base_branch.as_deref())?)));
        for name in &mentions.seen {
            let Some(path) = locate(name, &roots) else {
                continue;
            };
            let made = match &changed {
                Some((root, changed)) if path.starts_with(root) => changed.contains(&path),
                _ => modified_ms(&path).is_some_and(|at| at >= run.created_at_ms),
            };
            *files.entry(path).or_default() |= made;
        }
    }
    files.retain(|path, _| Kind::of(path).is_some());
    Ok(files)
}

fn modified_ms(path: &Path) -> Option<i64> {
    let at = path.metadata().ok()?.modified().ok()?;
    let since = at.duration_since(std::time::UNIX_EPOCH).ok()?;
    i64::try_from(since.as_millis()).ok()
}

/// How a person would name the file: from the session's folder, or from home.
fn shown(path: &Path, roots: &[PathBuf]) -> String {
    if let Some(rest) = roots.iter().find_map(|r| path.strip_prefix(r).ok()) {
        return rest.display().to_string();
    }
    let home = dingo_core::config::user_home_dir().and_then(|h| h.canonicalize().ok());
    match home.and_then(|h| path.strip_prefix(h).ok().map(Path::to_owned)) {
        Some(rest) => format!("~/{}", rest.display()),
        None => path.display().to_string(),
    }
}

pub fn list(store: &SqliteStore, run: &RunRecord) -> Result<Value, String> {
    let roots = roots(run);
    let mut files: Vec<(PathBuf, bool, i64)> = session_files(store, run)?
        .into_iter()
        .map(|(path, made)| {
            let at = modified_ms(&path).unwrap_or(0);
            (path, made, at)
        })
        .collect();
    files.sort_by_key(|(_, made, at)| (!made, -at));
    let more = files.len().saturating_sub(MAX_LISTED_FILES);
    let rows: Vec<Value> = files
        .iter()
        .take(MAX_LISTED_FILES)
        .map(|(path, made, at)| {
            json!({"path": path, "shown": shown(path, &roots), "made": made, "modified_ms": at,
                   "size": path.metadata().map(|m| m.len()).unwrap_or(0),
                   "kind": Kind::of(path).map(Kind::name)})
        })
        .collect();
    Ok(json!({"files": rows, "more": more}))
}

fn in_git(path: &Path) -> bool {
    path.components()
        .any(|c| c == Component::Normal(".git".as_ref()))
}

/// The user edits only where the session works. A file elsewhere may be read, because the
/// session named it, but an agent's words must not open the rest of the disk for writing.
pub fn may_edit(run: &RunRecord, path: &Path) -> bool {
    roots(run).first().is_some_and(|r| path.starts_with(r)) && !in_git(path)
}

/// Only files inside the session's folders, or that the session itself names, can be opened.
pub fn open_path(store: &SqliteStore, run: &RunRecord, named: &str) -> Result<PathBuf, String> {
    let roots = roots(run);
    let path = locate(named, &roots).ok_or("This file is no longer there.")?;
    if in_git(&path) {
        return Err("Git's own files cannot be shown.".into());
    }
    if roots.iter().any(|r| path.starts_with(r)) || session_files(store, run)?.contains_key(&path) {
        return Ok(path);
    }
    Err("This file does not belong to the session.".into())
}

/// Changes whenever the file does, so an edit never replaces something newer.
pub fn version(path: &Path) -> String {
    let len = path.metadata().map(|m| m.len()).unwrap_or(0);
    format!("{}-{len}", modified_ms(path).unwrap_or(0))
}

fn at_most(path: &Path, max: u64) -> Result<(), String> {
    let len = path.metadata().map_err(|e| e.to_string())?.len();
    if len > max {
        return Err(format!(
            "This file is too large to show ({} MB, the limit is {} MB).",
            len / 1_048_576,
            max / 1_048_576
        ));
    }
    Ok(())
}

/// What the page needs to draw `path`. `part` picks a sheet or page, `from` a first row.
pub fn show(path: &Path, part: usize, from: usize) -> Result<Value, String> {
    let kind = Kind::of(path).ok_or("There is no preview for this kind of file.")?;
    // Before the text, so that an edit is refused when the file changes while it is read.
    let version = version(path);
    let mut out = match kind {
        Kind::Media(_) => {
            at_most(path, MAX_MEDIA_BYTES)?;
            json!({})
        }
        Kind::Text(_) => {
            at_most(path, MAX_TEXT_BYTES)?;
            let bytes = std::fs::read(path).map_err(|e| e.to_string())?;
            match String::from_utf8(bytes) {
                Ok(text) => json!({"text": text, "editable": true}),
                Err(e) => json!({"text": String::from_utf8_lossy(e.as_bytes()), "editable": false}),
            }
        }
        Kind::Document(format) => {
            at_most(path, MAX_DOCUMENT_BYTES)?;
            convert(format, path, part, from)?
        }
    };
    out["kind"] = json!(kind.name());
    out["version"] = json!(version);
    Ok(out)
}

fn convert(format: &str, path: &Path, part: usize, from: usize) -> Result<Value, String> {
    let mut cmd = Command::new(std::env::current_exe().map_err(|e| e.to_string())?);
    cmd.arg("preview-helper")
        .args(["--part", &part.to_string(), "--from", &from.to_string()])
        .arg(format)
        .arg(path);
    let options = RunCommandOptions {
        wall_timeout: Some(HELPER_TIME),
        max_output_bytes: MAX_HELPER_OUTPUT,
        ..Default::default()
    };
    let out = run_command_capture(cmd, &options, None).map_err(|e| e.to_string())?;
    if out.timed_out {
        return Err("This file took too long to open.".into());
    }
    if out.stdout_truncated {
        return Err("This file has too much content to show.".into());
    }
    if out.exit_code == Some(helper::OUT_OF_MEMORY) {
        return Err("This file needs too much memory to show.".into());
    }
    if !out.success() {
        return Err(
            "This file cannot be opened. It may be damaged or locked with a password.".into(),
        );
    }
    serde_json::from_str(&out.stdout).map_err(|e| e.to_string())
}

pub fn media(path: &Path) -> Result<(&'static str, Vec<u8>), String> {
    let Some(Kind::Media(content_type)) = Kind::of(path) else {
        return Err("There is no preview for this kind of file.".into());
    };
    at_most(path, MAX_MEDIA_BYTES)?;
    Ok((
        content_type,
        std::fs::read(path).map_err(|e| e.to_string())?,
    ))
}

/// The picture as it was on the branch the session started from.
pub fn before(run: &RunRecord, path: &Path) -> Result<(&'static str, Vec<u8>), String> {
    let base = run.base_branch.as_deref().unwrap_or("HEAD");
    media_before(&roots(run), base, path)
}

fn media_before(
    roots: &[PathBuf],
    base: &str,
    path: &Path,
) -> Result<(&'static str, Vec<u8>), String> {
    const NONE: &str = "There is no earlier version.";
    let Some(Kind::Media(content_type)) = Kind::of(path) else {
        return Err(NONE.into());
    };
    let (root, inside) = roots
        .iter()
        .find_map(|r| Some((r, path.strip_prefix(r).ok()?.to_str()?)))
        .filter(|_| !base.starts_with('-'))
        .ok_or(NONE)?;
    let object = format!("{base}:./{}", inside.replace('\\', "/"));
    let out = dingo_core::git::command(root, &["show", &object])
        .and_then(|mut git| git.output())
        .map_err(|e| e.to_string())?;
    if !out.status.success() || out.stdout.len() as u64 > MAX_MEDIA_BYTES {
        return Err(NONE.into());
    }
    Ok((content_type, out.stdout))
}

fn check_seen(path: &Path, seen: &str) -> Result<(), String> {
    if !matches!(Kind::of(path), Some(Kind::Text(_))) {
        return Err("Only text files can be edited here.".into());
    }
    if version(path) != seen {
        return Err("The file changed meanwhile. Open it again before you edit it.".into());
    }
    Ok(())
}

/// The text that the user saw as `seen`, before their edit replaces it.
pub fn read_seen(path: &Path, seen: &str) -> Result<String, String> {
    check_seen(path, seen)?;
    at_most(path, MAX_TEXT_BYTES)?;
    let bytes = std::fs::read(path).map_err(|e| e.to_string())?;
    check_seen(path, seen)?;
    String::from_utf8(bytes)
        .map_err(|_| "This file is not saved as UTF-8, so it cannot be edited here.".into())
}

/// Replaces a text file, unless someone changed it since `seen` was read.
pub fn save(path: &Path, text: &str, seen: &str) -> Result<String, String> {
    check_seen(path, seen)?;
    let meta = path.metadata().map_err(|e| e.to_string())?;
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let part = path.with_file_name(format!(".{name}.{}.part", uuid::Uuid::new_v4()));
    let written = std::fs::write(&part, text)
        .and_then(|()| std::fs::set_permissions(&part, meta.permissions()))
        .and_then(|()| std::fs::rename(&part, path));
    if let Err(e) = written {
        let _ = std::fs::remove_file(&part);
        return Err(e.to_string());
    }
    Ok(version(path))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event(role: &str, event: AgentEvent) -> StoredEvent {
        StoredEvent {
            seq: 1,
            role: role.into(),
            event,
            created_at_ms: 1,
        }
    }

    #[test]
    fn paths_are_found_in_calls_commands_and_answers() {
        let call = |name: &str, input: Value| {
            let name = name.into();
            event("assistant", AgentEvent::ToolCall { name, input })
        };
        let text =
            |role: &str, text: &str| event(role, AgentEvent::TextDelta { text: text.into() });
        let mut found = Mentions::default();
        let events = [
            call("Write", json!({"file_path":"out/report.md"})),
            call("apply_patch", json!({"changes":{"src/a.rs":{}}})),
            call("Read", json!({"file_path":"data.csv"})),
            call(
                "bash",
                json!({"command":"python make.py > 'My Report.xlsx'"}),
            ),
            text(
                "assistant",
                "Done: see `Yeni teklif.docx`, and out/chart.png.",
            ),
            text("system", "secret.txt"),
        ];
        collect_mentions(&events, &mut found);
        let written: Vec<_> = found.written.iter().map(String::as_str).collect();
        assert_eq!(written, ["out/report.md", "src/a.rs"]);
        for name in [
            "data.csv",
            "make.py",
            "My Report.xlsx",
            "Yeni teklif.docx",
            "out/chart.png",
        ] {
            assert!(found.seen.contains(name), "{name} missing: {found:?}");
        }
        assert!(!found.seen.contains("secret.txt"));
    }

    #[test]
    fn a_changed_picture_can_be_compared_with_the_one_before() {
        let dir = std::env::temp_dir().join(format!("dingo-before-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(dir.join("img")).unwrap();
        let git = |args: &[&str]| {
            let who = ["-c", "user.name=t", "-c", "user.email=t@t"];
            let args = [&who[..], args].concat();
            let out = dingo_core::git::command(&dir, &args)
                .unwrap()
                .output()
                .unwrap();
            assert!(out.status.success(), "{args:?}");
        };
        std::fs::write(dir.join("img/a.png"), "old").unwrap();
        git(&["init", "-q", "-b", "main"]);
        git(&["add", "."]);
        git(&["commit", "-qm", "one"]);
        for name in ["img/a.png", "img/new.png"] {
            std::fs::write(dir.join(name), "new").unwrap();
        }
        let root = dir.canonicalize().unwrap();
        let before =
            |name: &str| media_before(std::slice::from_ref(&root), "main", &root.join(name));
        assert_eq!(before("img/a.png").unwrap().1, b"old");
        assert!(before("img/new.png").is_err());
        assert!(media_before(
            std::slice::from_ref(&root),
            "--output=x",
            &root.join("img/a.png")
        )
        .is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn an_edit_never_replaces_a_newer_file() {
        let dir = std::env::temp_dir().join(format!("dingo-preview-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("notes.md");
        std::fs::write(&file, "one").unwrap();
        let seen = version(&file);
        std::fs::write(&file, "someone else").unwrap();
        assert!(save(&file, "mine", &seen).is_err());
        let seen = version(&file);
        save(&file, "mine", &seen).unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "mine");
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        assert!(save(&dir.join("a.xlsx"), "x", "").is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
