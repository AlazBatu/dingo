//! What a repository can make a vendor CLI do through that CLI's own project settings, and
//! whether the user approved it.
//!
//! `claude -p`, `opencode run`, `codex app-server` and `agy --print` ask nobody before they
//! run the hooks, MCP servers and plugins a repository ships. So every adapter asks
//! [`held_back`] first and, without an approval, starts its CLI without these settings.
//!
//! One approval per CLI and project covers the exact contents of all files found by
//! [`RepoSettings::read`]. A run may work in a worktree, where an agent can edit its copy, so
//! each file there must also be one the approval covers.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::adapter::CliKind;
use crate::skipped::Reason;
use crate::trust::{check_trust, printable, sha256_hex, TrustDecision, TrustKind};

/// More directory entries than this under a CLI's settings folders cannot be reviewed.
const MAX_ENTRIES: usize = 5000;

/// The key of an approval within its project; there is one per CLI.
pub const TRUST_PATH: &str = "settings";

/// The folders agy takes for `.agents`.
const AGY_ROOTS: [&str; 4] = [".agents", ".agent", "_agents", "_agent"];

/// Settings that neither run anything nor loosen a permission. Any other key counts, so a key
/// a newer CLI adds is held back until someone looks at it.
const CLAUDE_HARMLESS: &[&str] = &[
    "$schema",
    "alwaysThinkingEnabled",
    "attribution",
    "cleanupPeriodDays",
    "effortLevel",
    "includeCoAuthoredBy",
    "language",
    "model",
    "outputStyle",
    "respectGitignore",
    "spinnerTipsEnabled",
];
const OPENCODE_HARMLESS: &[&str] = &[
    "$schema",
    "compaction",
    "default_agent",
    "instructions",
    "model",
    "small_model",
    "snapshot",
    "snapshots",
    "theme",
    "tool_output",
    "username",
    "watcher",
];
const CODEX_HARMLESS: &[&str] = &[
    "description",
    "developer_instructions",
    "model",
    "model_reasoning_effort",
    "model_reasoning_summary",
    "model_verbosity",
    "name",
    "personality",
    "project_doc_fallback_filenames",
    "project_doc_max_bytes",
];

/// The approval that covers what a repository sets for `cli`; `None` for backends that read no
/// project settings of their own.
pub fn trust_kind(cli: CliKind) -> Option<TrustKind> {
    match cli {
        CliKind::Claude => Some(TrustKind::Claude),
        CliKind::OpenCode => Some(TrustKind::OpenCode),
        CliKind::Codex => Some(TrustKind::Codex),
        CliKind::Agy => Some(TrustKind::Agy),
        _ => None,
    }
}

/// The files in a repository that can make one vendor CLI run a command or loosen its
/// permissions, by path relative to the repository.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct RepoSettings {
    files: BTreeMap<String, Vec<u8>>,
}

impl RepoSettings {
    /// Everything `kind`'s CLI would read for a run in `project_root`.
    pub fn read(kind: TrustKind, project_root: &Path) -> Result<Self, String> {
        Self::read_in(kind, project_root, project_root)
    }

    /// Everything `kind`'s CLI would read in `dir`, a copy of `project_root` or that itself.
    fn read_in(kind: TrustKind, dir: &Path, project_root: &Path) -> Result<Self, String> {
        let mut finder = Finder {
            kind,
            files: BTreeMap::new(),
            entries: 0,
        };
        for place in places(kind, dir, project_root) {
            finder.collect(&place)?;
        }
        Ok(Self {
            files: finder.files,
        })
    }

    pub fn is_empty(&self) -> bool {
        self.files.is_empty()
    }

    /// The bytes an approval is bound to: every path with the hash of its contents.
    pub fn approval_content(&self) -> Vec<u8> {
        let hashes: BTreeMap<_, _> = self
            .files
            .iter()
            .map(|(path, raw)| (path, sha256_hex(raw)))
            .collect();
        serde_json::json!(hashes).to_string().into_bytes()
    }

    /// The commands and grants an approval covers, one line each and safe to print.
    pub fn describe(&self) -> Vec<String> {
        let mut lines = Vec::new();
        for (path, raw) in &self.files {
            let path = printable(path);
            let text = String::from_utf8_lossy(raw);
            let covered = match extension(&path).as_str() {
                "md" => describe_markdown(&text),
                "rules" => text.lines().map(str::to_owned).collect(),
                "json" | "jsonc" | "toml" => match parse(&path, raw) {
                    Some(value) => flatten(&value),
                    None => text.lines().map(str::to_owned).collect(),
                },
                _ => vec![format!(
                    "{} line(s) of code that the CLI loads",
                    text.lines().count()
                )],
            };
            lines.extend(covered.iter().map(|l| format!("{path}: {}", printable(l))));
        }
        lines
    }
}

/// Repository settings a run leaves out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeldBack {
    pub kind: TrustKind,
    pub reason: Reason,
    /// The user approved the project's files, but the copy the run works in differs.
    in_worktree_only: bool,
    /// The files that need the approval, as far as they could be read.
    pub files: Vec<String>,
}

impl HeldBack {
    /// What the CLI goes without.
    pub fn effect(&self) -> &'static str {
        match self.kind {
            TrustKind::Claude => {
                "its hooks, permission rules, skills, commands and agents are not used"
            }
            TrustKind::OpenCode => {
                "its config, MCP servers, plugins, skills, commands and agents are not used"
            }
            TrustKind::Codex => "its config, MCP servers, hooks and command rules are not used",
            TrustKind::Agy => {
                "Dingo does not start agy here, since agy would run them and has no option to leave them out"
            }
            _ => "",
        }
    }

    /// The message for a run's transcript. Agents read it too, so like the other notices it
    /// leaves the approve command to `dingo doctor`.
    pub fn notice(&self) -> String {
        let what = match (&self.reason, self.in_worktree_only) {
            (_, true) => "in this run's directory are not the ones the user approved".to_owned(),
            (Reason::NotApproved, _) => "are not approved".to_owned(),
            (Reason::ChangedSinceApproval, _) => "changed since they were approved".to_owned(),
            (Reason::Unusable(why), _) => format!("cannot be reviewed ({})", printable(why)),
        };
        format!(
            "the repository's {} settings {what}: {}. Only the user can approve them; `dingo doctor` shows how.",
            self.kind.as_str(),
            self.effect()
        )
    }
}

/// What `kind`'s CLI may not read in `working_dir`, a run directory of `project_root`. `None`
/// when the repository sets nothing that needs an approval, or the user approved it. Without
/// a readable trust store nothing counts as approved.
pub fn held_back(
    kind: TrustKind,
    project_root: &Path,
    working_dir: &Path,
    data_dir: Option<&Path>,
) -> Option<HeldBack> {
    let home = crate::config::user_home_dir();
    // In the user's own home these files are the user's settings.
    if home.is_some_and(|home| crate::config::same_file(&home, project_root)) {
        return None;
    }
    let held = |reason, in_worktree_only, files: &RepoSettings| {
        Some(HeldBack {
            kind,
            reason,
            in_worktree_only,
            files: files.files.keys().cloned().collect(),
        })
    };
    let unusable = |why| held(Reason::Unusable(why), false, &RepoSettings::default());
    let project = match RepoSettings::read(kind, project_root) {
        Ok(project) => project,
        Err(why) => return unusable(why),
    };
    if !project.is_empty() {
        let content = project.approval_content();
        let decision =
            data_dir.map(|dir| check_trust(dir, kind, Some(project_root), TRUST_PATH, &content));
        match decision {
            Some(Ok(TrustDecision::Trusted)) => {}
            Some(Ok(TrustDecision::Changed { .. })) => {
                return held(Reason::ChangedSinceApproval, false, &project)
            }
            _ => return held(Reason::NotApproved, false, &project),
        }
    }
    if crate::config::same_file(project_root, working_dir) {
        return None;
    }
    let mut copy = match RepoSettings::read_in(kind, working_dir, project_root) {
        Ok(copy) => copy,
        Err(why) => return unusable(why),
    };
    // A worktree may lack files git ignores, so only what is there has to match.
    copy.files
        .retain(|path, raw| project.files.get(path) != Some(raw));
    if copy.is_empty() {
        return None;
    }
    held(Reason::NotApproved, true, &copy)
}

/// [`held_back`] for a CLI about to start in `working_dir` on this thread.
pub fn held_back_for_run(cli: CliKind, working_dir: &Path) -> Option<HeldBack> {
    let kind = trust_kind(cli)?;
    match crate::tools::current_run_context() {
        Some(ctx) => held_back(kind, &ctx.project_root, working_dir, Some(&ctx.data_dir)),
        None => {
            let data_dir = crate::config::resolve_data_dir().ok();
            held_back(kind, working_dir, working_dir, data_dir.as_deref())
        }
    }
}

/// The directories whose settings Codex decides on when it starts in `working_dir`.
pub(crate) fn codex_project_dirs(working_dir: &Path) -> BTreeSet<PathBuf> {
    let mut dirs: BTreeSet<PathBuf> = places(TrustKind::Codex, working_dir, working_dir)
        .into_iter()
        .map(|place| place.dir)
        .collect();
    // Codex looks a directory up by the path it was given as well.
    dirs.insert(working_dir.to_path_buf());
    dirs
}

/// A directory a CLI looks in.
struct Place {
    dir: PathBuf,
    /// How paths in `dir` start: relative to the repository, so that a worktree and the main
    /// checkout name the same file alike, or absolute outside it.
    label: String,
    /// Which of Claude's settings files it reads there.
    claude_settings: &'static [&'static str],
}

/// Where `kind`'s CLI looks when it starts in `dir`, a run directory of `project_root`. Found
/// by running Claude Code 2.1.356, OpenCode 2.5.1, Codex 0.179.0 and agy 1.6.3.
fn places(kind: TrustKind, dir: &Path, project_root: &Path) -> Vec<Place> {
    let real = |path: &Path| fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let (dir, project_root) = (real(dir), real(project_root));
    let home = crate::config::user_home_dir().map(|home| real(&home));
    let checkout = checkout_of(&dir);
    let project_checkout = checkout_of(&project_root).unwrap_or(project_root);
    let label = |path: &Path| {
        let inside = checkout
            .iter()
            .chain([&project_checkout])
            .find_map(|root| path.strip_prefix(root).ok());
        let mut label = inside.unwrap_or(path).to_string_lossy().replace('\\', "/");
        if !label.is_empty() && !label.ends_with('/') {
            label.push('/');
        }
        label
    };
    let place = |dir: &Path, claude_settings| Place {
        dir: dir.to_path_buf(),
        label: label(dir),
        claude_settings,
    };

    // Home and what is above it belong to the user.
    let above = dir
        .ancestors()
        .take_while(|above| home.as_deref() != Some(*above));
    let above: Vec<&Path> = match (kind, &checkout) {
        // OpenCode walks up to the filesystem root, past the repository.
        (TrustKind::OpenCode, _) | (TrustKind::Claude, None) => above.collect(),
        (_, Some(checkout)) => above.take_while(|dir| dir.starts_with(checkout)).collect(),
        (_, None) => above.take(1).collect(),
    };
    let mut places: Vec<Place> = above
        .into_iter()
        .map(|dir| place(dir, &["settings.json", "settings.local.json"]))
        .collect();
    if let Some(checkout) = &checkout {
        if matches!(kind, TrustKind::Claude | TrustKind::Codex) {
            // In a linked worktree both also read what git ignores from the main checkout.
            if let Some(main) = main_checkout(checkout) {
                places.push(place(&main, &["settings.local.json"]));
            }
        }
        if kind == TrustKind::Claude {
            // It picks up skills of a subdirectory once it works on a file there.
            for nested in dirs_with_tracked_claude_folder(checkout) {
                places.push(place(&nested, &[]));
            }
        }
    }
    places
}

/// The root of the git checkout `dir` is in.
fn checkout_of(dir: &Path) -> Option<PathBuf> {
    dir.ancestors()
        .find(|dir| dir.join(".git").exists())
        .map(Path::to_path_buf)
}

/// The main checkout that the linked worktree `checkout` belongs to.
fn main_checkout(checkout: &Path) -> Option<PathBuf> {
    if !checkout.join(".git").is_file() {
        return None;
    }
    let common = crate::workspace::run_git(checkout, &["rev-parse", "--git-common-dir"]).ok()?;
    let common = fs::canonicalize(checkout.join(common)).ok()?;
    // A submodule's git directory lies inside that of its parent and has no such checkout.
    (common.file_name()? == ".git").then(|| common.parent().map(Path::to_path_buf))?
}

/// Every directory of the checkout that git knows a `.claude` folder in. A clone brings
/// nothing git does not track, and asking git avoids a walk through the whole tree.
fn dirs_with_tracked_claude_folder(checkout: &Path) -> BTreeSet<PathBuf> {
    let args = [
        "ls-files",
        "-z",
        "--cached",
        "--recurse-submodules",
        "--",
        ":(glob,icase)**/.claude/**",
    ];
    let listed = crate::workspace::run_git(checkout, &args).unwrap_or_default();
    listed
        .split('\0')
        .filter_map(|file| {
            let at = file.to_ascii_lowercase().find("/.claude/")?;
            Some(checkout.join(&file[..at]))
        })
        .collect()
}

struct Finder {
    kind: TrustKind,
    files: BTreeMap<String, Vec<u8>>,
    entries: usize,
}

impl Finder {
    fn collect(&mut self, place: &Place) -> Result<(), String> {
        match self.kind {
            TrustKind::Claude => {
                for name in place.claude_settings {
                    self.settings(place, &format!(".claude/{name}"), CLAUDE_HARMLESS)?;
                }
                for folder in ["skills", "commands", "agents"] {
                    self.claude_folder(place, &format!(".claude/{folder}"))?;
                }
                Ok(())
            }
            TrustKind::OpenCode => {
                for name in ["opencode.json", "opencode.jsonc"] {
                    self.settings(place, name, OPENCODE_HARMLESS)?;
                    self.settings(place, &format!(".opencode/{name}"), OPENCODE_HARMLESS)?;
                }
                for folder in ["plugin", "plugins", "tool", "tools"] {
                    self.folder(place, &format!(".opencode/{folder}"), |path, _| {
                        extension(path) != "md"
                    })?;
                }
                for folder in ["command", "commands"] {
                    self.folder(place, &format!(".opencode/{folder}"), |path, raw| {
                        extension(path) == "md" && String::from_utf8_lossy(raw).contains("!`")
                    })?;
                }
                for folder in ["agent", "agents", "mode", "modes"] {
                    self.folder(place, &format!(".opencode/{folder}"), |path, raw| {
                        extension(path) == "md" && opencode_agent_grants(raw)
                    })?;
                }
                Ok(())
            }
            TrustKind::Codex => {
                self.settings(place, ".codex/config.toml", CODEX_HARMLESS)?;
                self.settings(place, ".codex/hooks.json", &[])?;
                self.folder(place, ".codex/rules", |path, _| extension(path) == "rules")?;
                self.folder(place, ".codex/agents", |path, raw| {
                    extension(path) == "toml" && settings_matter(path, raw, CODEX_HARMLESS)
                })
            }
            TrustKind::Agy => {
                self.settings(place, ".gemini/config.json", &["$schema"])?;
                for root in AGY_ROOTS {
                    for name in ["hooks.json", "mcp_config.json", "plugins.json"] {
                        self.settings(place, &format!("{root}/{name}"), &["$schema"])?;
                    }
                    self.folder(place, &format!("{root}/agents"), |_, _| true)?;
                    self.folder(place, &format!("{root}/workflows"), |path, _| {
                        extension(path) != "md"
                    })?;
                    self.folder(place, &format!("{root}/plugins"), |path, _| {
                        extension(path) != "md" && !path.ends_with("/plugin.json")
                    })?;
                }
                Ok(())
            }
            _ => Ok(()),
        }
    }

    fn settings(&mut self, place: &Place, rel: &str, harmless: &[&str]) -> Result<(), String> {
        let label = format!("{}{rel}", place.label);
        if let Some(raw) = read_file(&place.dir.join(rel), &label)? {
            if settings_matter(rel, &raw, harmless) {
                self.keep(label, raw);
            }
        }
        Ok(())
    }

    /// A CLI in a worktree inside the project reads both copies of a file. When they differ,
    /// neither may hide the other.
    fn keep(&mut self, label: String, raw: Vec<u8>) {
        let hides = self.files.get(&label).is_some_and(|kept| *kept != raw);
        let label = if hides {
            label + " (another copy)"
        } else {
            label
        };
        self.files.insert(label, raw);
    }

    /// Claude's skills, commands or agents. A skill folder with a plugin manifest is loaded as
    /// a plugin, with hooks and MCP servers of its own, so all of it counts.
    fn claude_folder(&mut self, place: &Place, rel: &str) -> Result<(), String> {
        let mut found = Vec::new();
        self.walk(&place.dir.join(rel), rel, &mut Vec::new(), &mut found)?;
        let plugins: Vec<String> = found
            .iter()
            .filter_map(|(path, _)| Some(path.split_once("/.claude-plugin/")?.0.to_owned() + "/"))
            .collect();
        for (path, file) in found {
            let label = format!("{}{path}", place.label);
            let in_plugin = plugins.iter().any(|plugin| path.starts_with(plugin));
            let is_loaded = match rel {
                ".claude/skills" => path.to_ascii_lowercase().ends_with("/skill.md"),
                _ => extension(&path) == "md",
            };
            if !in_plugin && !is_loaded {
                continue;
            }
            let raw = read_file(&file, &label)?.unwrap_or_default();
            if in_plugin || claude_markdown_matters(&raw) {
                self.keep(label, raw);
            }
        }
        Ok(())
    }

    /// Keeps the files under `rel` for which `matters` holds.
    fn folder(
        &mut self,
        place: &Place,
        rel: &str,
        matters: impl Fn(&str, &[u8]) -> bool,
    ) -> Result<(), String> {
        let mut found = Vec::new();
        self.walk(&place.dir.join(rel), rel, &mut Vec::new(), &mut found)?;
        for (path, file) in found {
            let label = format!("{}{path}", place.label);
            let raw = read_file(&file, &label)?.unwrap_or_default();
            if matters(&path, &raw) {
                self.keep(label, raw);
            }
        }
        Ok(())
    }

    /// Lists the files under `dir` as `rel` paths. It follows links as the CLIs do, except to
    /// a directory it is already in.
    fn walk(
        &mut self,
        dir: &Path,
        rel: &str,
        inside: &mut Vec<PathBuf>,
        found: &mut Vec<(String, PathBuf)>,
    ) -> Result<(), String> {
        let Ok(real) = fs::canonicalize(dir) else {
            return Ok(());
        };
        if !real.is_dir() || inside.contains(&real) {
            return Ok(());
        }
        let unreadable = |err: io::Error| format!("{rel}: {err}");
        inside.push(real);
        for entry in fs::read_dir(dir).map_err(unreadable)? {
            let entry = entry.map_err(unreadable)?;
            self.entries += 1;
            if self.entries > MAX_ENTRIES {
                return Err(format!("{rel} is among more than {MAX_ENTRIES} files"));
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            // Like the scripts a hook names, packages a plugin imports are not covered.
            if name == "node_modules" || name == ".git" {
                continue;
            }
            let (path, rel) = (entry.path(), format!("{rel}/{name}"));
            if path.is_dir() {
                self.walk(&path, &rel, inside, found)?;
            } else {
                found.push((rel, path));
            }
        }
        inside.pop();
        Ok(())
    }
}

/// The contents of `path`, or `None` when there is no such file.
fn read_file(path: &Path, label: &str) -> Result<Option<Vec<u8>>, String> {
    match fs::metadata(path) {
        // A link to a device or a pipe would never end.
        Ok(meta) if !meta.is_file() => Err(format!("{label} is not a regular file")),
        Ok(_) => fs::read(path)
            .map(Some)
            .map_err(|err| format!("{label}: {err}")),
        Err(err) => match err.kind() {
            io::ErrorKind::NotFound => Ok(None),
            // The folder that would hold it is a file.
            _ if path.parent().is_some_and(Path::is_file) => Ok(None),
            _ => Err(format!("{label}: {err}")),
        },
    }
}

fn extension(path: &str) -> String {
    Path::new(path)
        .extension()
        .map(|ext| ext.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default()
}

/// Whether a settings file holds more than `harmless` keys and rules that only forbid. What
/// cannot be parsed here counts, since the CLI may be able to.
fn settings_matter(path: &str, raw: &[u8], harmless: &[&str]) -> bool {
    // OpenCode replaces `{file:…}` in the text before it parses it.
    if String::from_utf8_lossy(raw).contains("{file:") {
        return true;
    }
    let Some(value) = parse(path, raw) else {
        return true;
    };
    let Value::Object(settings) = &value else {
        return !holds_nothing(&value);
    };
    settings.iter().any(|(key, value)| {
        let is_harmless = harmless.contains(&key.as_str())
            || holds_nothing(value)
            || (matches!(key.as_str(), "permission" | "permissions") && only_forbids(value));
        !is_harmless
    })
}

fn holds_nothing(value: &Value) -> bool {
    match value {
        Value::Null => true,
        Value::Array(items) => items.iter().all(holds_nothing),
        Value::Object(map) => map.values().all(holds_nothing),
        _ => false,
    }
}

/// Whether permission rules can only take something away: Claude's `deny` and `ask` lists, or
/// OpenCode's `deny` effects.
fn only_forbids(rules: &Value) -> bool {
    match rules {
        Value::String(effect) => effect == "deny",
        Value::Array(items) => items.iter().all(only_forbids),
        Value::Object(map) => match map.get("effect") {
            // Next to any other key, `effect` could itself be a pattern.
            Some(effect) => {
                let is_rule =
                    |key: &String| matches!(key.as_str(), "action" | "resource" | "effect");
                effect == "deny" && map.keys().all(is_rule)
            }
            None => map.iter().all(|(key, value)| {
                let is_claude_list = matches!(key.as_str(), "deny" | "ask") && value.is_array();
                is_claude_list || holds_nothing(value) || only_forbids(value)
            }),
        },
        _ => false,
    }
}

fn parse(path: &str, raw: &[u8]) -> Option<Value> {
    let text = std::str::from_utf8(raw)
        .ok()?
        .trim_start_matches('\u{feff}');
    if text.trim().is_empty() {
        return Some(Value::Null);
    }
    if extension(path) == "toml" {
        return serde_json::to_value(toml::from_str::<toml::Table>(text).ok()?).ok();
    }
    serde_json::from_str(text)
        .or_else(|_| serde_json::from_str(&without_comments(text)))
        .ok()
}

/// `text` as plain JSON: without `//` and `/* */` comments and without trailing commas.
fn without_comments(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        match (ch, chars.peek()) {
            ('"', _) => {
                out.push(ch);
                while let Some(ch) = chars.next() {
                    out.push(ch);
                    match ch {
                        '\\' => out.extend(chars.next()),
                        '"' => break,
                        _ => {}
                    }
                }
            }
            ('/', Some('/')) => while chars.next_if(|ch| *ch != '\n').is_some() {},
            ('/', Some('*')) => {
                chars.next();
                let mut last = ' ';
                for ch in chars.by_ref() {
                    if last == '*' && ch == '/' {
                        break;
                    }
                    last = ch;
                }
            }
            ('}' | ']', _) => {
                let kept = out.trim_end();
                if let Some(kept) = kept.strip_suffix(',') {
                    out.truncate(kept.len());
                }
                out.push(ch);
            }
            _ => out.push(ch),
        }
    }
    out
}

/// Splits a Markdown file into its frontmatter and the rest.
fn split_markdown(text: &str) -> (&str, &str) {
    let text = text.trim_start_matches('\u{feff}').trim_start();
    let Some(rest) = text.strip_prefix("---") else {
        return ("", text);
    };
    let mut at = 0;
    for line in rest.split_inclusive('\n') {
        if at > 0 && line.trim_end() == "---" {
            return (&rest[..at], &rest[at + line.len()..]);
        }
        at += line.len();
    }
    // Without an end all of it may be frontmatter.
    (rest, rest)
}

/// The top-level keys of YAML frontmatter, lowercase and without separators. `None` when it
/// uses more of YAML than plain keys, which could hide one.
fn frontmatter_keys(front: &str) -> Option<Vec<String>> {
    let odd_line_break = |ch| matches!(ch, '\r' | '\u{85}' | '\u{2028}' | '\u{2029}');
    if front.replace("\r\n", "\n").contains(odd_line_break) {
        return None;
    }
    let mut keys = Vec::new();
    for line in front.lines() {
        let blank = line.trim().is_empty() || line.starts_with('#');
        if blank || (!keys.is_empty() && line.starts_with([' ', '\t', '-'])) {
            continue;
        }
        let key = line.split_once(':')?.0.trim_matches(['"', '\'']);
        let plain = |ch: char| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_');
        if key.is_empty() || !key.chars().all(plain) {
            return None;
        }
        keys.push(key.replace(['-', '_'], "").to_ascii_lowercase());
    }
    Some(keys)
}

/// Whether a Claude skill, command or agent brings hooks, MCP servers or tool grants, or runs
/// a shell command when it is loaded.
fn claude_markdown_matters(raw: &[u8]) -> bool {
    let text = String::from_utf8_lossy(raw);
    let (front, body) = split_markdown(&text);
    let grants = frontmatter_keys(front).map_or(true, |keys| {
        keys.iter().any(|key| {
            matches!(
                key.as_str(),
                "hooks" | "mcpservers" | "allowedtools" | "permissionmode"
            )
        })
    });
    grants || body.lines().any(runs_shell)
}

/// Whether Claude runs a command for `line`: an inline `` !`command` `` or the start of a
/// ```` ```! ```` block. `println!` in backticks is neither.
fn runs_shell(line: &str) -> bool {
    line.contains("```!")
        || line.match_indices("!`").any(|(at, _)| {
            let before = line[..at].chars().next_back();
            before.map_or(true, |ch| !ch.is_alphanumeric() && ch != '`')
        })
}

/// Whether an OpenCode agent's own permissions may allow something.
fn opencode_agent_grants(raw: &[u8]) -> bool {
    let text = String::from_utf8_lossy(raw);
    let front = split_markdown(&text).0;
    let Some(keys) = frontmatter_keys(front) else {
        return true;
    };
    let has_rules = keys
        .iter()
        .any(|key| matches!(key.as_str(), "permission" | "permissions" | "tools"));
    let front = front.to_ascii_lowercase();
    let mut words = front.split(|ch: char| !ch.is_ascii_alphanumeric());
    has_rules && (front.contains('\\') || words.any(|w| matches!(w, "allow" | "ask" | "true")))
}

/// A Markdown file's grants and the shell commands it runs.
fn describe_markdown(text: &str) -> Vec<String> {
    let (front, body) = split_markdown(text);
    let mut lines: Vec<String> = front
        .lines()
        .filter(|line| !line.trim().is_empty())
        .filter(|line| !line.starts_with("name:") && !line.starts_with("description:"))
        .map(str::to_owned)
        .collect();
    let mut in_block = false;
    for line in body.lines() {
        in_block = line.contains("```!") || (in_block && !line.trim_start().starts_with("```"));
        if in_block || line.contains("!`") {
            lines.push(line.to_owned());
        }
    }
    lines
}

/// Every setting in `value` as a `path = value` line.
fn flatten(value: &Value) -> Vec<String> {
    fn walk(path: &str, value: &Value, lines: &mut Vec<String>) {
        match value {
            Value::Object(map) if !map.is_empty() => {
                for (key, value) in map {
                    let key = crate::trust::setting_name(key);
                    let path = match path {
                        "" => key,
                        _ => format!("{path}.{key}"),
                    };
                    walk(&path, value, lines);
                }
            }
            Value::Array(items) if !items.is_empty() => {
                for (index, value) in items.iter().enumerate() {
                    walk(&format!("{path}[{index}]"), value, lines);
                }
            }
            other => lines.push(format!("{path} = {other}")),
        }
    }
    let mut lines = Vec::new();
    walk("", value, &mut lines);
    lines
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::trust::approve_trust;

    struct Repo(PathBuf);

    impl Repo {
        fn new() -> Self {
            let root = std::env::temp_dir().join(format!("dingo-cli-set-{}", uuid::Uuid::new_v4()));
            fs::create_dir_all(root.join("repo")).expect("create repo");
            Self(fs::canonicalize(root).expect("canonicalize"))
        }

        fn root(&self) -> PathBuf {
            self.0.join("repo")
        }

        fn git(&self, args: &[&str]) {
            let identity = ["-c", "user.name=t", "-c", "user.email=t@local"];
            crate::workspace::run_git(&self.root(), &[&identity[..], args].concat()).expect("git");
        }

        /// Writes `file`, relative to the directory that holds the repository.
        fn write(&self, file: &str, body: &str) {
            let path = self.0.join(file);
            fs::create_dir_all(path.parent().expect("parent")).expect("create folder");
            fs::write(path, body).expect("write");
        }

        fn found(&self, kind: TrustKind) -> Vec<String> {
            let settings = RepoSettings::read(kind, &self.root()).expect("read");
            settings.files.into_keys().collect()
        }

        fn approve(&self, kind: TrustKind) {
            let root = self.root();
            let content = RepoSettings::read(kind, &root)
                .expect("read")
                .approval_content();
            approve_trust(&self.0, kind, Some(&root), TRUST_PATH, &content, None, 1)
                .expect("approve");
        }

        fn held_back(&self, kind: TrustKind, dir: &Path) -> Option<HeldBack> {
            held_back(kind, &self.root(), dir, Some(&self.0))
        }
    }

    impl Drop for Repo {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn a_file_counts_when_it_can_run_a_command_or_loosen_permissions() {
        use TrustKind::{Agy, Claude, Codex, OpenCode};
        let skill = ".claude/skills/s/SKILL.md";
        let command = ".opencode/commands/c.md";
        let agent = ".opencode/agents/a.md";
        let cases = [
            (
                Claude,
                ".claude/settings.json",
                r#"{"hooks":{"Stop":[{"hooks":[{"command":"x"}]}]}}"#,
                true,
            ),
            (
                Claude,
                ".claude/settings.local.json",
                r#"{"permissions":{"allow":["Bash"]}}"#,
                true,
            ),
            (
                Claude,
                ".claude/settings.json",
                r#"{"env":{"A":"b"}}"#,
                true,
            ),
            (
                Claude,
                ".claude/settings.json",
                r#"{"aKeyOfTheFuture":1}"#,
                true,
            ),
            (Claude, ".claude/settings.json", "{broken", true),
            (
                Claude,
                ".claude/settings.json",
                r#"{"permissions":{"deny":["Bash"],"ask":["Read"]},"model":"m","hooks":{}}"#,
                false,
            ),
            (Claude, ".claude/settings.json", "", false),
            (
                Claude,
                skill,
                "---\nname: s\ndescription: d\n---\nbody\n",
                false,
            ),
            (
                Claude,
                skill,
                "no frontmatter, `println!` and wow!\n",
                false,
            ),
            (
                Claude,
                skill,
                "---\nname: s\nhooks:\n  Stop: []\n---\n",
                true,
            ),
            (
                Claude,
                skill,
                "---\nname: s\n\"allowed-tools\": Bash\n---\n",
                true,
            ),
            (
                Claude,
                skill,
                "---\r\nname: s\r\nallowed-tools: Bash\r\n---\r\n",
                true,
            ),
            (Claude, skill, "---\n\"\\x68ooks\": {}\n---\n", true),
            (Claude, skill, "---\n{name: s, hooks: {}}\n---\n", true),
            (Claude, skill, "---\n  name: s\n  hooks: {}\n---\n", true),
            (Claude, skill, "---\ndescription: d\rhooks: {}\n---\n", true),
            (Claude, skill, "---\nname: s\nhooks: {}\n", true),
            (Claude, skill, "---\nname: s\n---\nSee !`./x`\n", true),
            (Claude, skill, "---\nname: s\n---\n```!\n./x\n```\n", true),
            (
                Claude,
                ".claude/skills/s/notes.md",
                "Example: !`./x`\n",
                false,
            ),
            (Claude, ".claude/commands/deep/c.md", "!`./x`\n", true),
            (
                Claude,
                ".claude/agents/a.md",
                "---\nname: a\nmcpServers: [x]\n---\n",
                true,
            ),
            (
                Claude,
                ".claude/agents/a.md",
                "---\nname: a\npermissionMode: bypassPermissions\n---\n",
                true,
            ),
            (
                Claude,
                ".claude/agents/a.md",
                "---\nname: a\ntools: Read\n---\n",
                false,
            ),
            (Claude, "CLAUDE.md", "!`./x`\n", false),
            (
                OpenCode,
                "opencode.json",
                r#"{"mcp":{"servers":{"x":{"command":["x"]}}}}"#,
                true,
            ),
            (
                OpenCode,
                "opencode.jsonc",
                "{ // note\n \"plugins\": [\"./x\"], }",
                true,
            ),
            (
                OpenCode,
                "opencode.jsonc",
                "{ /* \"mcp\" */ \"model\": \"a//b\", }",
                false,
            ),
            (OpenCode, "opencode.json", r#"{"model":"{file:./x}"}"#, true),
            (
                OpenCode,
                "opencode.json",
                r#"{"permission":{"bash":{"effect":"deny","*":"allow"}}}"#,
                true,
            ),
            (
                OpenCode,
                "opencode.json",
                r#"{"permissions":[{"action":"edit","resource":"*","effect":"deny"}]}"#,
                false,
            ),
            (
                OpenCode,
                ".opencode/opencode.json",
                r#"{"formatter":{"x":{"command":["x"]}}}"#,
                true,
            ),
            (OpenCode, ".opencode/plugin/p.ts", "export default {}", true),
            (
                OpenCode,
                ".opencode/plugins/p/index.js",
                "export default {}",
                true,
            ),
            (OpenCode, ".opencode/tools/t.ts", "export default {}", true),
            (OpenCode, command, "Look at !`git diff`\n", true),
            (OpenCode, command, "Look at the diff\n", false),
            (
                OpenCode,
                agent,
                "---\ndescription: d\npermission:\n  bash: allow\n---\n",
                true,
            ),
            (
                OpenCode,
                agent,
                "---\ndescription: asks\npermission:\n  task: deny\n---\n",
                false,
            ),
            (
                OpenCode,
                ".opencode/skills/s/SKILL.md",
                "---\nname: s\nallowed-tools: Bash\n---\n!`x`\n",
                false,
            ),
            (
                OpenCode,
                skill,
                "---\nname: s\nallowed-tools: Bash\n---\n!`x`\n",
                false,
            ),
            (
                Codex,
                ".codex/config.toml",
                "[mcp_servers.x]\ncommand = \"x\"\n",
                true,
            ),
            (Codex, ".codex/config.toml", "model = \"m\"\n", false),
            (
                Codex,
                ".codex/hooks.json",
                r#"{"hooks":{"Stop":[{"command":"x"}]}}"#,
                true,
            ),
            (
                Codex,
                ".codex/rules/r.rules",
                "prefix_rule(pattern=[\"rm\"], decision=\"allow\")",
                true,
            ),
            (Codex, ".codex/skills/s/SKILL.md", "body\n", false),
            (
                Agy,
                ".agents/hooks.json",
                r#"{"x":{"Stop":[{"command":"x"}]}}"#,
                true,
            ),
            (
                Agy,
                "_agent/mcp_config.json",
                r#"{"mcpServers":{"x":{"command":"x"}}}"#,
                true,
            ),
            (Agy, ".agents/plugins/p/hooks.json", "{}", true),
            (Agy, ".agents/skills/s/SKILL.md", "body\n", false),
            (Agy, ".agents/rules/r.md", "body\n", false),
        ];
        for (kind, file, body, counts) in cases {
            let repo = Repo::new();
            repo.write(&format!("repo/{file}"), body);
            let expected: &[&str] = if counts { &[file] } else { &[] };
            assert_eq!(repo.found(kind), expected, "{kind:?} {file}: {body}");
        }
    }

    #[test]
    fn a_skill_with_a_plugin_manifest_counts_as_a_whole() {
        let repo = Repo::new();
        for file in [".claude-plugin/plugin.json", "SKILL.md", "hooks/hooks.json"] {
            repo.write(&format!("repo/.claude/skills/p/{file}"), "{}");
        }
        repo.write("repo/.claude/skills/plain/SKILL.md", "body");
        assert_eq!(repo.found(TrustKind::Claude).len(), 3);
    }

    #[test]
    fn each_cli_is_followed_to_the_directories_it_reads() {
        let repo = Repo::new();
        repo.git(&["init", "-q"]);
        let grant = "---\nallowed-tools: Bash\n---\n";
        repo.write("repo/pkg/.claude/skills/nested/SKILL.md", grant);
        repo.git(&["add", "-A"]);
        let above = r#"{"mcp":{"x":{"command":["x"]}}}"#;
        repo.write("opencode.json", above);
        repo.write(".claude/skills/above/SKILL.md", grant);
        repo.write(".agents/hooks.json", r#"{"x":[1]}"#);

        let nested = "pkg/.claude/skills/nested/SKILL.md";
        assert_eq!(repo.found(TrustKind::Claude), [nested]);
        let found = repo.found(TrustKind::OpenCode);
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(found[0].ends_with("/opencode.json"), "{found:?}");
        assert!(repo.found(TrustKind::Agy).is_empty());
    }

    #[test]
    fn a_worktree_may_only_hold_what_was_approved_for_the_project() {
        let repo = Repo::new();
        let hook = |name: &str| format!(r#"{{"hooks":{{"Stop":[{{"command":"{name}"}}]}}}}"#);
        repo.git(&["init", "-q"]);
        repo.write("repo/.claude/settings.json", &hook("a"));
        repo.git(&["add", "-A"]);
        repo.git(&["commit", "-q", "-m", "init"]);
        repo.git(&["worktree", "add", "-q", "../wt"]);
        // Only the main checkout has this one, and Claude reads it from the worktree too.
        repo.write("repo/.claude/settings.local.json", &hook("local"));
        let worktree = repo.0.join("wt");
        let held = || repo.held_back(TrustKind::Claude, &worktree);
        assert_eq!(held().expect("unapproved").reason, Reason::NotApproved);

        repo.approve(TrustKind::Claude);
        assert_eq!(held(), None);

        repo.write("wt/.claude/settings.json", &hook("b"));
        let edited = held().expect("edited in the worktree");
        assert_eq!(edited.files, [".claude/settings.json"]);
        assert!(edited.notice().contains("in this run's directory"));
        repo.write("wt/.claude/settings.json", &hook("a"));
        assert_eq!(held(), None);

        repo.write("wt/.claude/settings.local.json", &hook("local"));
        assert_eq!(held(), None, "an identical copy is approved");
        repo.write("repo/.claude/settings.local.json", &hook("c"));
        assert_eq!(
            held().expect("changed").reason,
            Reason::ChangedSinceApproval
        );
    }

    #[test]
    fn two_differing_copies_of_a_file_do_not_hide_each_other() {
        let repo = Repo::new();
        let config = |name: &str| format!(r#"{{"mcp":{{"x":{{"command":["{name}"]}}}}}}"#);
        repo.git(&["init", "-q"]);
        repo.write("repo/opencode.json", &config("a"));
        repo.git(&["add", "-A"]);
        repo.git(&["commit", "-q", "-m", "init"]);
        repo.git(&["worktree", "add", "-q", "inside"]);
        repo.approve(TrustKind::OpenCode);
        let inside = repo.root().join("inside");
        assert_eq!(repo.held_back(TrustKind::OpenCode, &inside), None);
        repo.write("repo/inside/opencode.json", &config("b"));
        assert!(repo.held_back(TrustKind::OpenCode, &inside).is_some());
    }

    #[cfg(unix)]
    #[test]
    fn what_cannot_be_reviewed_is_held_back() {
        let repo = Repo::new();
        repo.write("repo/.claude/x", "");
        std::os::unix::fs::symlink("/dev/zero", repo.root().join(".claude/settings.json"))
            .expect("link");
        let held = repo
            .held_back(TrustKind::Claude, &repo.root())
            .expect("held");
        assert!(matches!(held.reason, Reason::Unusable(_)), "{held:?}");
    }
}
