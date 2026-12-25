//! What a repository sets for the vendor CLIs, and whether the user approved it.
//!
//! `claude -p`, `opencode run`, `codex app-server` and `agy --print` ask nobody before they
//! run the hooks, MCP servers and plugins a repository ships. So the adapters start claude,
//! opencode and codex without the repository's settings unless [`held_back`] finds an
//! approval. That does not depend on what this module recognises in a file: a file it misjudges
//! costs a missing message, not a command that runs.
//!
//! agy has no such start. It starts only when its folders hold nothing but plain text (see
//! [`is_plain_text`]) or the user approved them.
//!
//! The settings that are left out may also forbid something. The module `rules` passes on the
//! part of them that can only take something away.
//!
//! One approval per CLI and project covers the exact contents of every file in the places that
//! CLI reads, except plain text. A run may work in a worktree, where an agent can edit its copy,
//! so each file there must also be one the approval covers.

mod rules;

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use self::rules::RepoRules;
use crate::adapter::CliKind;
use crate::skipped::Reason;
use crate::trust::{check_trust, printable, sha256_hex, TrustDecision, TrustKind};

/// More files or bytes than this in the places a CLI reads cannot be reviewed.
const MAX_ENTRIES: usize = 5000;
const MAX_BYTES: u64 = 128 * 1024 * 1024;
/// More files than this in a project without git are not searched.
const MAX_PROJECT_ENTRIES: usize = 100_000;

/// The key of an approval within its project; there is one per CLI.
pub const TRUST_PATH: &str = "settings";

/// Frontmatter that only names or places a text. Any other key may grant or run something.
const PLAIN_KEYS: [&str; 13] = [
    "argument-hint",
    "author",
    "compatibility",
    "description",
    "globs",
    "license",
    "metadata",
    "name",
    "paths",
    "tags",
    "trigger",
    "version",
    "when_to_use",
];

/// Folders whose Markdown files define something the CLI offers, even when they are plain text.
const DEFINITIONS: [&str; 7] = [
    "agent",
    "agents",
    "command",
    "commands",
    "mode",
    "modes",
    "output-styles",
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

/// The files and folders `kind`'s CLI takes settings from in each directory it looks in. Found
/// by tracing the file reads of Claude Code 2.1.356, OpenCode 2.5.1, Codex 0.179.0 and agy
/// 1.6.3. Codex reads `.agents/skills` as well, with or without an approval.
fn settings_of(kind: TrustKind) -> &'static [&'static str] {
    match kind {
        TrustKind::Claude => &[".claude"],
        TrustKind::OpenCode => &[
            "opencode.json",
            "opencode.jsonc",
            ".opencode",
            ".claude/skills",
            ".agents/skills",
        ],
        TrustKind::Codex => &[".codex"],
        TrustKind::Agy => &[
            ".agents",
            ".agent",
            "_agents",
            "_agent",
            ".gemini/config.json",
        ],
        _ => &[],
    }
}

/// What a repository sets for one vendor CLI: the files an approval covers, by path relative to
/// the repository.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct RepoSettings {
    files: BTreeMap<String, Vec<u8>>,
    /// How many plain text files were left out.
    pub plain_files: usize,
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
            found: Self::default(),
            entries: 0,
            bytes: 0,
        };
        for place in places(kind, dir, project_root)? {
            for rel in settings_of(kind) {
                let label = format!("{}{rel}", place.label);
                finder.collect(&place.dir.join(rel), rel, &label, &mut Vec::new())?;
            }
        }
        Ok(finder.found)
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

    /// Every covered file with the lines that can run or allow something, safe to print.
    pub fn describe(&self) -> Vec<String> {
        let mut lines = Vec::new();
        for (path, raw) in &self.files {
            let text = String::from_utf8_lossy(raw);
            let total = text.lines().count();
            let shown = match extension(path).as_str() {
                "md" => markdown_lines_that_matter(&text),
                "json" | "jsonc" | "toml" | "yaml" | "yml" | "rules" => text.lines().collect(),
                _ => Vec::new(),
            };
            let shown: Vec<_> = shown
                .iter()
                .filter(|line| !line.trim().is_empty())
                .collect();
            let path = printable(path);
            lines.push(match shown.len() {
                0 => format!("{path}: {total} line(s), {}", &sha256_hex(raw)[..12]),
                _ => format!("{path}: {total} line(s)"),
            });
            lines.extend(shown.iter().map(|line| format!("  {}", printable(line))));
        }
        lines
    }

    /// The files whose absence a user may notice. Scripts and data of a skill change nothing
    /// for a CLI that got the skill as plain instructions.
    fn missed(&self, kind: TrustKind) -> Vec<String> {
        let is_skill_data =
            |path: &str| path.contains("/skills/") && !matches!(&*extension(path), "md" | "json");
        self.files
            .keys()
            .filter(|path| kind == TrustKind::Agy || !is_skill_data(path))
            .cloned()
            .collect()
    }
}

/// Whose files are held back.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Origin {
    Project,
    /// The user approved the project's files, or it has none, but the copy the run works in
    /// differs.
    Worktree,
    /// The user's own home, where no approval helps.
    Home,
}

/// Repository settings a run leaves out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeldBack {
    pub kind: TrustKind,
    pub reason: Reason,
    origin: Origin,
    /// The files that need the approval, as far as they could be read.
    pub files: Vec<String>,
    /// The rules that apply all the same.
    pub(crate) rules: RepoRules,
}

impl HeldBack {
    /// Whether the repository sets anything at all. Without that there is nothing to report.
    pub fn is_noticeable(&self) -> bool {
        !self.files.is_empty() || matches!(self.reason, Reason::Unusable(_))
    }

    /// What the CLI goes without, and what still applies.
    pub fn effect(&self) -> String {
        let effect = match self.kind {
            TrustKind::Claude if self.origin == Origin::Home => {
                "its hooks, model, environment variables and allow rules do not apply"
            }
            TrustKind::Claude => {
                "its hooks, model, environment variables, allow rules, commands and agents are not used, and its skills only as plain instructions"
            }
            TrustKind::OpenCode => {
                "its config with the model, providers and allow rules, its MCP servers, plugins, commands and agents are not used, and its skills only as plain instructions"
            }
            TrustKind::Codex => {
                "its config with the model and environment variables, its MCP servers, and its hooks and command rules, also those that block a command, are not used"
            }
            TrustKind::Agy => {
                "Dingo does not start agy here, since agy would run them and has no option to leave them out"
            }
            _ => "",
        };
        let remarks = self.rules.remarks();
        [&[effect.to_owned()][..], &remarks].concat().join("; ")
    }

    /// Whether the user can approve what is held back.
    pub fn can_be_approved(&self) -> bool {
        self.origin != Origin::Home
    }

    /// The message for a run's transcript. Agents read it too, so like the other notices it
    /// leaves the approve command to `dingo doctor`.
    pub fn notice(&self) -> String {
        let what = match (self.origin, &self.reason) {
            (Origin::Home, _) => {
                return format!(
                    "Claude Code does not use {} when Dingo starts it in the home folder: {}. The user can move settings to .claude/settings.json there, which stays in use.",
                    self.files.join(" and "),
                    self.effect()
                )
            }
            (Origin::Worktree, _) => {
                "in this run's directory are not the ones the user approved".to_owned()
            }
            (_, Reason::NotApproved) => "are not approved".to_owned(),
            (_, Reason::ChangedSinceApproval) => "changed since they were approved".to_owned(),
            (_, Reason::Unusable(why)) => format!("cannot be reviewed ({})", printable(why)),
        };
        format!(
            "the repository's {} settings {what}: {}. Only the user can approve them; `dingo doctor` shows how.",
            self.kind.as_str(),
            self.effect()
        )
    }
}

/// What `kind`'s CLI has to leave out in `working_dir`, a run directory of `project_root`.
/// `None` only when the user approved what the repository sets, or in the user's own home.
/// A repository that sets nothing is held back too, since a file could appear while the CLI
/// runs. Without a readable trust store nothing counts as approved.
pub fn held_back(
    kind: TrustKind,
    project_root: &Path,
    working_dir: &Path,
    data_dir: Option<&Path>,
) -> Option<HeldBack> {
    if is_home(project_root) {
        // There these files are the user's settings. Claude Code reads them as such, but also
        // those of a repository somewhere below once it works on a file there.
        let local = ".claude/settings.local.json";
        let is_there = project_root.join(local).is_file();
        return (kind == TrustKind::Claude).then(|| HeldBack {
            kind,
            reason: Reason::NotApproved,
            origin: Origin::Home,
            files: is_there.then(|| local.to_owned()).into_iter().collect(),
            rules: RepoRules::read(kind, working_dir, project_root),
        });
    }
    let held = |reason, origin, settings: &RepoSettings| {
        Some(HeldBack {
            kind,
            reason,
            origin,
            files: settings.missed(kind),
            rules: RepoRules::read(kind, working_dir, project_root),
        })
    };
    let unusable = |why| {
        let nothing = RepoSettings::default();
        held(Reason::Unusable(why), Origin::Project, &nothing)
    };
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
                return held(Reason::ChangedSinceApproval, Origin::Project, &project)
            }
            _ => return held(Reason::NotApproved, Origin::Project, &project),
        }
    }
    if !crate::config::same_file(project_root, working_dir) {
        let mut copy = match RepoSettings::read_in(kind, working_dir, project_root) {
            Ok(copy) => copy,
            Err(why) => return unusable(why),
        };
        // A worktree may lack files git ignores, so only what is there has to match.
        copy.files
            .retain(|path, raw| project.files.get(path) != Some(raw));
        if !copy.is_empty() {
            return held(Reason::NotApproved, Origin::Worktree, &copy);
        }
    }
    if project.is_empty() {
        return held(Reason::NotApproved, Origin::Project, &project);
    }
    None
}

fn is_home(dir: &Path) -> bool {
    crate::config::user_home_dir().is_some_and(|home| crate::config::same_file(&home, dir))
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

/// The directories whose settings Codex decides on when it starts in `working_dir`, in each
/// way it may write them.
pub(crate) fn codex_project_dirs(working_dir: &Path) -> BTreeSet<String> {
    let places = places(TrustKind::Codex, working_dir, working_dir).unwrap_or_default();
    let found = places.into_iter().map(|place| place.dir);
    found
        .chain([working_dir.to_path_buf()])
        .flat_map(|dir| {
            let dir = dir.to_string_lossy().into_owned();
            [without_verbatim_prefix(&dir), dir]
        })
        .collect()
}

/// A Windows path as users write it, without the `\\?\` that `fs::canonicalize` puts in front.
/// A path with neither a drive letter nor a share, as on a volume without one, needs it.
pub(crate) fn without_verbatim_prefix(path: &str) -> String {
    match path.strip_prefix(r"\\?\") {
        Some(rest) => match rest.strip_prefix(r"UNC\") {
            Some(share) => format!(r"\\{share}"),
            None if rest.as_bytes().get(1) == Some(&b':') => rest.to_owned(),
            None => path.to_owned(),
        },
        None => path.to_owned(),
    }
}

/// [`without_verbatim_prefix`] for a path that is stored and later given to other programs:
/// `cmd.exe` and some versions of Git refuse the `\\?\` form.
pub(crate) fn plain_path(path: PathBuf) -> PathBuf {
    match path.to_str() {
        Some(text) if text.starts_with(r"\\?\") => without_verbatim_prefix(text).into(),
        _ => path,
    }
}

/// Instruction files and skills below `working_dir` that Claude Code reads by itself only while
/// the repository's settings are on, relative to `working_dir`. See
/// [`claude_instructions_above`] for those above it.
pub(crate) fn instructions_claude_skips(working_dir: &Path) -> Vec<String> {
    let patterns = [
        ":(glob)**/CLAUDE.md",
        ":(glob)**/CLAUDE.local.md",
        ":(glob).claude/rules/**/*.md",
        ":(glob)*/**/.claude/skills/*/SKILL.md",
    ];
    // A home under git would take long to search.
    let mut files = match is_home(working_dir) {
        true => BTreeSet::new(),
        false => git_files(working_dir, &patterns).unwrap_or_default(),
    };
    // Git usually ignores this one.
    if working_dir.join("CLAUDE.local.md").is_file() {
        files.insert("CLAUDE.local.md".to_owned());
    }
    // It still reads these, and every rule that is not limited to some paths.
    files.retain(|file| match file.as_str() {
        "CLAUDE.md" | ".claude/CLAUDE.md" => false,
        rule if rule.starts_with(".claude/rules/") => fs::read_to_string(working_dir.join(rule))
            .is_ok_and(|text| text.starts_with("---") && text.contains("paths:")),
        _ => true,
    });
    files.into_iter().collect()
}

/// `dir` and the ones above it for which `is_wanted`, each with how a path from `dir` to it
/// starts.
fn dirs_up<'a>(
    dir: &'a Path,
    is_wanted: impl Fn(&Path) -> bool + 'a,
) -> impl Iterator<Item = (String, &'a Path)> {
    let up = dir.ancestors().enumerate();
    up.take_while(move |(_, dir)| is_wanted(dir))
        .map(|(level, dir)| ("../".repeat(level), dir))
}

/// The text of the instruction files above `working_dir` that Claude Code reads only while the
/// repository's settings are on. It does not stop at the repository. Dingo stops at the home
/// folder, and passes on the `CLAUDE.md` files within the repository itself.
pub(crate) fn claude_instructions_above(working_dir: &Path, home: Option<&Path>) -> Option<String> {
    let working_dir = real(working_dir);
    let repo = repo_root_of(&working_dir);
    let home = home.map(real);
    let is_users = |dir: &Path| {
        let below_home = |home: &PathBuf| dir != home && dir.starts_with(home);
        home.as_ref().is_some_and(below_home)
    };
    let mut files = Vec::new();
    for (up, dir) in dirs_up(&working_dir, |dir| dir.starts_with(repo) || is_users(dir)).skip(1) {
        if dir.starts_with(repo) {
            files.push(format!("{up}.claude/CLAUDE.md"));
            let rules = git_files(dir, &[":(glob).claude/rules/**/*.md"]).unwrap_or_default();
            files.extend(rules.into_iter().map(|rule| up.clone() + &rule));
        } else {
            files.push(format!("{up}CLAUDE.md"));
        }
        files.push(format!("{up}CLAUDE.local.md"));
    }
    crate::config::join_instruction_files(&working_dir, &files)
}

/// The text of the `AGENTS.override.md` files that apply in `working_dir`. Only Codex knows
/// them, and it reads them only in a repository it trusts.
pub(crate) fn codex_overrides(working_dir: &Path) -> Option<String> {
    let repo = repo_root_of(working_dir);
    let dirs = dirs_up(working_dir, |dir| dir.starts_with(repo));
    let files: Vec<_> = dirs.map(|(up, _)| up + "AGENTS.override.md").collect();
    crate::config::join_instruction_files(working_dir, &files)
}

/// The folders above `working_dir` with skills that Dingo names in its prompt, as rules that
/// let Claude Code read them. It asks before it reads anything outside of `working_dir`.
pub(crate) fn claude_may_read_skills_above(working_dir: &Path) -> Vec<String> {
    let working_dir = real(working_dir);
    let repo = repo_root_of(&working_dir);
    let mut rules = Vec::new();
    for (_, dir) in dirs_up(&working_dir, |dir| dir.starts_with(repo)).skip(1) {
        let folders = crate::skills::PROJECT_FOLDERS.map(|folder| dir.join(folder).join("skills"));
        let folders = folders.iter().filter(|folder| folder.is_dir());
        rules.extend(folders.filter_map(|dir| claude_read_rule(dir)));
    }
    rules
}

/// The rule that lets Claude Code read everything in `dir` without asking.
pub(crate) fn claude_read_rule(dir: &Path) -> Option<String> {
    rules::claude_path(&dir.to_string_lossy()).map(|path| format!("Read({path}/**)"))
}

/// A directory a CLI looks in.
struct Place {
    dir: PathBuf,
    /// How paths in `dir` start: relative to the repository, so that a worktree and the main
    /// checkout name the same file alike, or absolute outside it.
    label: String,
}

fn real(path: &Path) -> PathBuf {
    fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// Where `kind`'s CLI looks when it starts in `dir`, a run directory of `project_root`.
fn places(kind: TrustKind, dir: &Path, project_root: &Path) -> Result<Vec<Place>, String> {
    let (dir, project_root) = (real(dir), real(project_root));
    let home = crate::config::user_home_dir().map(|home| real(&home));
    let checkout = checkout_of(&dir);
    let project_checkout = checkout_of(&project_root).unwrap_or(project_root);

    // Home and what is above it belong to the user.
    let above = dir
        .ancestors()
        .take_while(|above| home.as_deref() != Some(*above));
    let mut dirs: Vec<PathBuf> = match (kind, &checkout) {
        // OpenCode walks up to the filesystem root, past the repository.
        (TrustKind::OpenCode, _) | (TrustKind::Claude, None) => {
            above.map(Path::to_path_buf).collect()
        }
        (_, Some(checkout)) => above
            .take_while(|dir| dir.starts_with(checkout))
            .map(Path::to_path_buf)
            .collect(),
        (_, None) => vec![dir.clone()],
    };
    if let Some(checkout) = &checkout {
        if matches!(kind, TrustKind::Claude | TrustKind::Codex) {
            // In a linked worktree both also read what git ignores from the main checkout.
            dirs.extend(main_checkout(checkout));
        }
        if kind == TrustKind::Claude {
            // It picks up skills of a subdirectory once it works on a file there. A home under
            // git would take long to search.
            let holds_home = home.is_some_and(|home| home.starts_with(checkout));
            let searched = if holds_home { &dir } else { checkout };
            dirs.extend(dirs_with_claude_folder(searched)?);
        }
    } else if kind == TrustKind::Claude && dirs.iter().any(|dir| dir.join(".claude").exists()) {
        find_claude_folders(&dir, &mut 0, &mut dirs)?;
    }
    let mut seen = BTreeSet::new();
    dirs.retain(|dir| seen.insert(dir.clone()));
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
    let places = dirs.into_iter().map(|dir| Place {
        label: label(&dir),
        dir,
    });
    Ok(places.collect())
}

/// The root of the git checkout `dir` is in.
pub(crate) fn checkout_of(dir: &Path) -> Option<PathBuf> {
    dir.ancestors()
        .find(|dir| dir.join(".git").exists())
        .map(Path::to_path_buf)
}

/// The root of the repository that `project` is in, or `project` itself without one. A home
/// under git is no repository of the projects in it.
pub(crate) fn repo_root_of(project: &Path) -> &Path {
    let checkout = project.ancestors().find(|dir| dir.join(".git").exists());
    checkout
        .filter(|dir| !crate::config::user_home_dir().is_some_and(|home| home.starts_with(dir)))
        .unwrap_or(project)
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

/// Every directory of the checkout with a `.claude` folder, or a link by that name.
fn dirs_with_claude_folder(checkout: &Path) -> Result<BTreeSet<PathBuf>, String> {
    let patterns = [":(glob,icase)**/.claude/**", ":(glob,icase)**/.claude"];
    let is_claude = |path: &&Path| {
        path.file_name()
            .is_some_and(|name| name.eq_ignore_ascii_case(".claude"))
    };
    let files = git_files(checkout, &patterns)?;
    Ok(files
        .iter()
        .flat_map(|file| Path::new(file).ancestors().filter(is_claude))
        .filter_map(|folder| Some(checkout.join(folder.parent()?)))
        .collect())
}

/// Adds every directory below `dir` with a `.claude` folder to `found`, for a project without
/// git. `entries` counts what was looked at.
fn find_claude_folders(
    dir: &Path,
    entries: &mut usize,
    found: &mut Vec<PathBuf>,
) -> Result<(), String> {
    for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
        *entries += 1;
        if *entries > MAX_PROJECT_ENTRIES {
            return Err(format!(
                "the project has no git repository and more than {MAX_PROJECT_ENTRIES} files, too many to look for .claude folders in"
            ));
        }
        if entry.file_name().eq_ignore_ascii_case(".claude") {
            found.push(dir.to_path_buf());
        } else if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            find_claude_folders(&entry.path(), entries, found)?;
        }
    }
    Ok(())
}

/// The files under `dir` that match `patterns` and that git tracks or would track, relative to
/// `dir`. Asking git avoids a walk through build output and installed packages.
fn git_files(dir: &Path, patterns: &[&str]) -> Result<BTreeSet<String>, String> {
    let mut files = BTreeSet::new();
    for which in [
        &["--cached", "--recurse-submodules"][..],
        &["--others", "--exclude-standard"],
    ] {
        let args = [&["ls-files", "-z"], which, &["--"], patterns].concat();
        let listed = crate::workspace::run_git_raw(dir, &args).map_err(|err| err.to_string())?;
        if listed.contains(char::REPLACEMENT_CHARACTER) {
            return Err("a file name is not valid UTF-8".to_owned());
        }
        files.extend(
            listed
                .split('\0')
                .filter(|f| !f.is_empty())
                .map(str::to_owned),
        );
    }
    Ok(files)
}

struct Finder {
    kind: TrustKind,
    found: RepoSettings,
    entries: usize,
    bytes: u64,
}

impl Finder {
    /// Reads the file at `path`, or every file below it. `rel` is its path within the place and
    /// `label` its name for messages. Links are followed as the CLIs do, except to a directory
    /// in `inside`, the ones it is already in.
    fn collect(
        &mut self,
        path: &Path,
        rel: &str,
        label: &str,
        inside: &mut Vec<PathBuf>,
    ) -> Result<(), String> {
        // Claude Code keeps its own checkouts here and reads no settings from it. A tracked
        // `.claude` folder further down is a place of its own.
        if rel == ".claude/worktrees" {
            return Ok(());
        }
        if !path.is_dir() {
            if let Some(raw) = self.read_file(path, label)? {
                self.keep(rel, label, raw);
            }
            return Ok(());
        }
        let unreadable = |err: io::Error| format!("{label}: {err}");
        let real = fs::canonicalize(path).map_err(unreadable)?;
        if inside.contains(&real) {
            return Ok(());
        }
        inside.push(real);
        let entries: io::Result<Vec<_>> = fs::read_dir(path).map_err(unreadable)?.collect();
        let mut names: Vec<_> = entries
            .map_err(unreadable)?
            .into_iter()
            .map(|entry| entry.file_name())
            .collect();
        self.entries += names.len();
        if self.entries > MAX_ENTRIES {
            return Err(format!(
                "{label} is among more than {MAX_ENTRIES} files, too many to review"
            ));
        }
        // In a fixed order, so that `keep` numbers copies alike each time.
        names.sort();
        for name in names {
            let shown = name.to_string_lossy();
            let (rel, label) = (format!("{rel}/{shown}"), format!("{label}/{shown}"));
            self.collect(&path.join(&name), &rel, &label, inside)?;
        }
        inside.pop();
        Ok(())
    }

    /// The contents of `path`, or `None` when there is no such file.
    fn read_file(&mut self, path: &Path, label: &str) -> Result<Option<Vec<u8>>, String> {
        let meta = match fs::metadata(path) {
            Ok(meta) => meta,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
            // The folder that would hold it is a file.
            Err(_) if path.parent().is_some_and(Path::is_file) => return Ok(None),
            Err(err) => return Err(format!("{label}: {err}")),
        };
        // A link to a device or a pipe would never end.
        if !meta.is_file() {
            return Err(format!("{label} is not a regular file"));
        }
        self.bytes += meta.len();
        if self.bytes > MAX_BYTES {
            let limit = MAX_BYTES / 1024 / 1024;
            return Err(format!(
                "{label} is among more than {limit} MiB, too much to review"
            ));
        }
        fs::read(path)
            .map(Some)
            .map_err(|err| format!("{label}: {err}"))
    }

    fn keep(&mut self, rel: &str, label: &str, raw: Vec<u8>) {
        if is_made_by_the_system(rel, &raw) {
            return;
        }
        let folder = rel.split('/').nth(1).unwrap_or_default();
        let is_definition = self.kind != TrustKind::Agy && DEFINITIONS.contains(&folder);
        if extension(rel) == "md" && !is_definition && is_plain_text(&raw) {
            self.found.plain_files += 1;
            return;
        }
        // A CLI in a worktree inside the project reads both copies of a file, and two names may
        // look alike as text. When the contents differ, neither may hide the other.
        let mut name = label.to_owned();
        let mut copy = 1;
        while self.found.files.get(&name).is_some_and(|kept| *kept != raw) {
            copy += 1;
            name = format!("{label} (copy {copy})");
        }
        self.found.files.insert(name, raw);
    }
}

fn extension(path: &str) -> String {
    Path::new(path)
        .extension()
        .map(|ext| ext.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default()
}

/// Whether macOS or Windows put the file there to remember how a folder looks. The contents
/// have to match the name, so that no script or plugin can hide behind it.
fn is_made_by_the_system(path: &str, raw: &[u8]) -> bool {
    match path.rsplit('/').next().unwrap_or_default() {
        ".DS_Store" => raw.starts_with(b"\0\0\0\x01Bud1"),
        "Thumbs.db" => raw.starts_with(b"\xd0\xcf\x11\xe0\xa1\xb1\x1a\xe1"),
        name if name.starts_with("._") => raw.starts_with(b"\0\x05\x16\x07"),
        _ => false,
    }
}

/// Whether a Markdown file is a text and nothing else: no shell command, no character that some
/// parser takes for a line break, and frontmatter with [`PLAIN_KEYS`] only. It lists what is
/// known to be harmless, so anything unusual counts as a setting.
fn is_plain_text(raw: &[u8]) -> bool {
    let Ok(text) = std::str::from_utf8(raw) else {
        return false;
    };
    let text = text.trim_start_matches('\u{feff}').replace("\r\n", "\n");
    let is_odd = |ch: char| {
        (ch.is_control() && !matches!(ch, '\n' | '\t')) || matches!(ch, '\u{2028}' | '\u{2029}')
    };
    if text.contains(is_odd) || text.lines().any(runs_shell) {
        return false;
    }
    let Some(front) = text.trim_start().strip_prefix("---") else {
        return true;
    };
    let mut in_value = false;
    for (index, line) in front.lines().enumerate() {
        let continues = line.trim().is_empty() || (in_value && line.starts_with([' ', '\t', '-']));
        match (index, line.trim_end()) {
            // `---js` would name another language.
            (0, "") => {}
            (0, _) => return false,
            (_, "---") => return true,
            _ if continues => {}
            _ => match line.split_once(':') {
                Some((key, _)) if PLAIN_KEYS.contains(&key) => in_value = true,
                _ => return false,
            },
        }
    }
    false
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

/// The frontmatter of a Markdown file and the shell commands in it.
fn markdown_lines_that_matter(text: &str) -> Vec<&str> {
    let start = text.trim_start_matches('\u{feff}').trim_start();
    let mut in_front = start.starts_with("---");
    let mut in_block = false;
    let mut shown = Vec::new();
    for (index, line) in start.lines().enumerate() {
        let is_fence = line.trim_start().starts_with("```");
        in_block = line.contains("```!") || (in_block && !is_fence);
        if in_front || in_block || runs_shell(line) {
            shown.push(line);
        }
        in_front = in_front && (index == 0 || line.trim_end() != "---");
    }
    shown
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

    /// Files that hold a skill's text, each with what else is in them.
    const NOT_PLAIN: [&str; 17] = [
        "---\nname: s\nhooks:\n  Stop: []\n---\n",
        "---\nname: s\n\"allowed-tools\": Bash\n---\n",
        "---\r\nname: s\r\nallowed-tools: Bash\r\n---\r\n",
        "---\n\"\\x68ooks\": {}\n---\n",
        "---\n{name: s, hooks: {}}\n---\n",
        "---\n  name: s\n  hooks: {}\n---\n",
        "---\ndescription: d\rhooks: {}\n---\n",
        "---\ndescription: d\u{85}hooks: {}\n---\n",
        "---\ndescription: d\u{2028}hooks: {}\n---\n",
        "---\nname: s\nhooks: {}\n",
        "---js\nname: s\n---\n",
        "\u{feff}\n---\nname: s\naKeyOfTheFuture: 1\n---\n",
        "---\nname: s\n---\nSee !`./x`\n",
        "---\nname: s\n---\n```!\n./x\n```\n",
        "---\nname: s\ndescription: a---\n!`./x`\n---\n",
        "no frontmatter\n!`./x`\n",
        "\u{1b}[2K",
    ];
    const PLAIN: [&str; 5] = [
        "",
        "---\nname: s\nmetadata:\n  hooks: x\ncompatibility: any\ntags: [a]\n---\n",
        "no frontmatter, `println!` and wow!\n",
        "---\nname: s\ndescription: runs hooks: no\n---\nbody \u{26a0}\u{fe0f}\n",
        "\u{feff}---\r\nname: s\r\ndescription: >\r\n  hooks: {}\r\n---\r\nbody\r\n",
    ];

    #[test]
    fn an_approval_covers_every_file_but_plain_text() {
        use TrustKind::{Agy, Claude, Codex, OpenCode};
        let covered = [
            (Claude, ".claude/settings.json", r#"{"model":"m"}"#),
            (Claude, ".claude/settings.local.json", ""),
            (Claude, ".claude/aFileOfTheFuture", "x"),
            (Claude, ".claude/hooks/check.sh", "exit 0"),
            (Claude, ".claude/agents/a.md", "body"),
            (Claude, ".claude/commands/deep/c.md", "body"),
            (Claude, ".claude/skills/s/run.py", "x"),
            (Claude, ".claude/skills/node_modules/hooks/hooks.json", "{}"),
            (OpenCode, "opencode.json", r#"{"formatter":{}}"#),
            (OpenCode, "opencode.jsonc", ""),
            (OpenCode, ".opencode/plugins/node_modules/index.ts", "x"),
            (OpenCode, ".opencode/command/c.md", "body"),
            (OpenCode, ".agents/skills/s/run.py", "x"),
            (Codex, ".codex/config.toml", "model = \"m\"\n"),
            (Codex, ".codex/.git/x", "x"),
            (Agy, ".agents/hooks.json", "{}"),
            (Agy, ".agents/skills.json", "{}"),
            (Agy, "_agent/plugins/p/plugin.json", "{}"),
            (Agy, ".agents/skills/s/run.py", "x"),
            (Agy, ".gemini/config.json", "{}"),
        ];
        let not_covered = [
            (Claude, "CLAUDE.md", "!`./x`\n"),
            (Claude, ".claude/CLAUDE.md", "body"),
            (
                Claude,
                ".claude/rules/r.md",
                "---\npaths: [\"a\"]\n---\nbody",
            ),
            (Claude, ".claude/worktrees/w/x.json", "{}"),
            (Codex, ".agents/skills/s/run.py", "x"),
            (Agy, ".agents/agents/a.md", "body"),
            (Agy, ".gemini/settings.json", "{}"),
        ];
        let mut cases = Vec::new();
        cases.extend(covered.map(|(kind, file, body)| (kind, file, body, true)));
        cases.extend(not_covered.map(|(kind, file, body)| (kind, file, body, false)));
        for (kind, file) in [
            (Claude, ".claude/skills/s/SKILL.md"),
            (OpenCode, ".opencode/skills/s/SKILL.md"),
            (Agy, ".agents/rules/r.md"),
        ] {
            cases.extend(NOT_PLAIN.map(|body| (kind, file, body, true)));
            cases.extend(PLAIN.map(|body| (kind, file, body, false)));
        }
        for (kind, file, body, counts) in cases {
            let repo = Repo::new();
            repo.write(&format!("repo/{file}"), body);
            let expected: &[&str] = if counts { &[file] } else { &[] };
            assert_eq!(repo.found(kind), expected, "{kind:?} {file}: {body:?}");
        }
    }

    #[test]
    fn each_cli_is_followed_to_the_directories_it_reads() {
        let repo = Repo::new();
        let nested = [
            " a/.claude/skills/s/SKILL.md",
            "pkg/.claude/skills/s/SKILL.md",
        ];
        for file in nested {
            repo.write(&format!("repo/{file}"), NOT_PLAIN[0]);
        }
        repo.write("repo/.claude/settings.json", "{}");
        let all = [nested[0], ".claude/settings.json", nested[1]];
        assert_eq!(repo.found(TrustKind::Claude), all, "without git");
        repo.git(&["init", "-q"]);
        assert_eq!(repo.found(TrustKind::Claude), all, "untracked");
        repo.git(&["add", "-A"]);
        assert_eq!(repo.found(TrustKind::Claude), all, "tracked");

        repo.write("opencode.json", "{}");
        repo.write(".claude/settings.json", "{}");
        repo.write(".agents/hooks.json", "{}");
        assert_eq!(repo.found(TrustKind::Claude), all, "not past the checkout");
        let found = repo.found(TrustKind::OpenCode);
        assert!(found[0].ends_with("/opencode.json"), "{found:?}");
        assert!(repo.found(TrustKind::Agy).is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn a_claude_folder_that_is_a_link_is_followed() {
        let repo = Repo::new();
        repo.write("repo/pkg/a.txt", "");
        repo.write("repo/shared/settings.json", "{}");
        std::os::unix::fs::symlink("../shared", repo.root().join("pkg/.claude")).expect("link");
        repo.git(&["init", "-q"]);
        repo.git(&["add", "-A"]);
        assert_eq!(repo.found(TrustKind::Claude), ["pkg/.claude/settings.json"]);
    }

    #[test]
    fn a_repository_that_sets_nothing_is_held_back_without_a_word() {
        let repo = Repo::new();
        repo.write("repo/CLAUDE.md", "body");
        for kind in TrustKind::VENDOR_CLIS {
            let held = repo.held_back(kind, &repo.root()).expect("held");
            assert!(!held.is_noticeable(), "{held:?}");
        }
    }

    #[test]
    fn a_worktree_may_only_hold_what_was_approved_for_the_project() {
        let repo = Repo::new();
        let hook = |name: &str| format!(r#"{{"hooks":{{"Stop":[{{"command":"{name}"}}]}}}}"#);
        repo.git(&["init", "-q"]);
        repo.write("repo/.claude/settings.json", &hook("a"));
        repo.write("repo/.claude/skills/s/SKILL.md", PLAIN[3]);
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
        assert!(edited.notice().contains("in this run's directory"));
        repo.write("wt/.claude/settings.json", &hook("a"));
        assert_eq!(held(), None);

        for checkout in ["wt", "repo"] {
            let skill = format!("{checkout}/.claude/skills/s/SKILL.md");
            repo.write(&skill, "another text");
            assert_eq!(held(), None, "a plain skill may change");
            repo.write(&skill, NOT_PLAIN[0]);
            assert!(held().is_some(), "unless it gains a hook");
            repo.write(&skill, PLAIN[3]);
        }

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
        repo.git(&["init", "-q"]);
        repo.write("repo/opencode.json", r#"{"model":"a"}"#);
        repo.git(&["add", "-A"]);
        repo.git(&["commit", "-q", "-m", "init"]);
        repo.git(&["worktree", "add", "-q", "inside"]);
        repo.approve(TrustKind::OpenCode);
        let inside = repo.root().join("inside");
        assert_eq!(repo.held_back(TrustKind::OpenCode, &inside), None);
        repo.write("repo/inside/opencode.json", r#"{"model":"b"}"#);
        assert!(repo.held_back(TrustKind::OpenCode, &inside).is_some());
    }

    #[test]
    fn files_whose_names_look_alike_are_all_kept() {
        let mut finder = Finder {
            kind: TrustKind::OpenCode,
            found: RepoSettings::default(),
            entries: 0,
            bytes: 0,
        };
        for body in ["a", "b", "c", "b"] {
            finder.keep(".opencode/x.ts", ".opencode/x.ts", body.into());
        }
        let bodies: Vec<_> = finder.found.files.into_values().collect();
        assert_eq!(bodies, [b"a", b"b", b"c"]);
    }

    #[test]
    fn what_cannot_be_reviewed_is_held_back() {
        let repo = Repo::new();
        for file in 0..=MAX_ENTRIES {
            repo.write(&format!("repo/.opencode/plugins/p/{file}"), "");
        }
        let held = repo
            .held_back(TrustKind::OpenCode, &repo.root())
            .expect("held");
        assert!(held.is_noticeable());
        assert!(held.notice().contains("too many to review"), "{held:?}");

        #[cfg(unix)]
        {
            repo.write("repo/.claude/x", "");
            let settings = repo.root().join(".claude/settings.json");
            std::os::unix::fs::symlink("/dev/zero", settings).expect("link");
            let held = repo.held_back(TrustKind::Claude, &repo.root());
            let reason = held.expect("held").reason;
            assert!(matches!(reason, Reason::Unusable(_)), "{reason:?}");
        }
    }

    #[test]
    fn claude_is_told_which_instructions_it_does_not_load() {
        let repo = Repo::new();
        repo.git(&["init", "-q"]);
        repo.write("repo/.gitignore", "CLAUDE.local.md\n");
        for file in [
            "CLAUDE.md",
            "CLAUDE.local.md",
            ".claude/CLAUDE.md",
            ".claude/rules/always.md",
            ".claude/skills/s/SKILL.md",
            "pkg/CLAUDE.md",
            "pkg/.claude/skills/s/SKILL.md",
        ] {
            repo.write(&format!("repo/{file}"), "body");
        }
        let limited = "---\npaths: [\"src/**\"]\n---\nbody";
        repo.write("repo/.claude/rules/some.md", limited);
        assert_eq!(
            instructions_claude_skips(&repo.root()),
            [
                ".claude/rules/some.md",
                "CLAUDE.local.md",
                "pkg/.claude/skills/s/SKILL.md",
                "pkg/CLAUDE.md",
            ]
        );
    }

    #[test]
    fn codex_gets_windows_paths_in_both_spellings() {
        assert_eq!(without_verbatim_prefix(r"\\?\C:\repo"), r"C:\repo");
        assert_eq!(
            without_verbatim_prefix(r"\\?\UNC\host\repo"),
            r"\\host\repo"
        );
        assert_eq!(without_verbatim_prefix("/repo"), "/repo");
        let volume = r"\\?\Volume{0a1b}\repo";
        assert_eq!(without_verbatim_prefix(volume), volume);
    }

    #[cfg(unix)]
    #[test]
    fn claude_in_a_subfolder_gets_the_instructions_and_skills_above() {
        let repo = Repo::new();
        repo.git(&["init", "-q"]);
        repo.write("repo/.claude/CLAUDE.md", "one");
        repo.write("repo/.claude/rules/r.md", "two");
        repo.write("repo/apps/CLAUDE.local.md", "three");
        repo.write("repo/.claude/skills/s/SKILL.md", "body");
        repo.write("CLAUDE.md", "above the repository");
        repo.write("repo/apps/web/a.txt", "");
        let web = repo.root().join("apps/web");
        let inside = "## ../CLAUDE.local.md\nthree\n\n## ../../.claude/CLAUDE.md\none\n\n## ../../.claude/rules/r.md\ntwo";
        let above = |dir: &Path, home| claude_instructions_above(dir, home);
        assert_eq!(above(&web, None).as_deref(), Some(inside));
        assert_eq!(above(&repo.root(), None), None);
        assert_eq!(above(&repo.root(), Some(&repo.0)), None, "the home itself");
        let home = repo.0.parent().expect("parent");
        assert_eq!(
            above(&repo.root(), Some(home)).as_deref(),
            Some("## ../CLAUDE.md\nabove the repository")
        );
        let skills = repo.root().join(".claude/skills");
        let may_read = format!("Read(/{}/**)", skills.display());
        assert_eq!(claude_may_read_skills_above(&web), [may_read]);
        assert!(claude_may_read_skills_above(&repo.root()).is_empty());
    }
}
