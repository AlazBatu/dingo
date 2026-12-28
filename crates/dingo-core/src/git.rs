//! How Dingo starts git.
//!
//! A repository's own settings can name programs for git to run, and whoever made the folder, or
//! an agent that works in it, wrote those settings. [`command`] is the only way Dingo starts git,
//! so reading a repository runs none of them. What the user keeps in their own settings stays in
//! force everywhere.

use std::collections::BTreeSet;
use std::io;
use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::rewind::to_path;
use crate::workspace::git_is_apple_stub;

/// Which programs of the repository a git subcommand may run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Runs {
    /// None: it reads, or writes what only Dingo uses.
    Nothing,
    /// Those that convert files, such as Git LFS.
    Filters,
    /// Hooks, filters, signing and credentials too: the user works with this repository.
    Everything,
}

impl Runs {
    fn of(subcommand: &str, args: &[&str]) -> Self {
        match subcommand {
            "add" => Self::Filters,
            // A hook may guard the user's branches, but not the refs Dingo keeps for itself.
            "update-ref" if args.iter().any(|arg| arg.starts_with("refs/dingo/")) => Self::Nothing,
            "branch" | "checkout" | "commit" | "merge" | "push" | "rebase" | "reset"
            | "update-ref" | "worktree" => Self::Everything,
            _ => Self::Nothing,
        }
    }
}

/// Subcommands that compare no files. They start nothing once fsmonitor, hooks and fetching are
/// off, so Dingo saves itself a look at the settings.
const NEEDS_NO_LOOK: [&str; 14] = [
    "check-ignore",
    "commit-tree",
    "config",
    "for-each-ref",
    "ls-tree",
    "merge-base",
    "read-tree",
    "rev-list",
    "rev-parse",
    "show-ref",
    "symbolic-ref",
    "update-index",
    "update-ref",
    "write-tree",
];

/// Options with which `ls-files` compares no files either.
const LISTS_ONLY: [&str; 7] = [
    "--",
    "--cached",
    "--exclude-standard",
    "--others",
    "--recurse-submodules",
    "-s",
    "-z",
];

/// What `git lfs install --local` writes. The repository chooses nothing in these.
const GIT_LFS: [&str; 3] = [
    "git-lfs clean -- %f",
    "git-lfs filter-process",
    "git-lfs filter-process --skip",
];

/// A command that runs git with `args` in `dir`, or an error when git would only open Apple's
/// install dialog.
pub fn command(dir: &Path, args: &[&str]) -> io::Result<Command> {
    command_on_index(dir, None, args)
}

/// As [`command`], on the index file `index` instead of the one of the repository.
pub(crate) fn command_on_index(
    dir: &Path,
    index: Option<&Path>,
    args: &[&str],
) -> io::Result<Command> {
    build(dir, index, args, None)
}

/// As [`command`], for a `status` that decides about a commit or a merge. Those run the filters
/// of the repository anyway, and without them a file it stores in another form looks changed.
pub(crate) fn command_with_filters(dir: &Path, args: &[&str]) -> io::Result<Command> {
    build(dir, None, args, Some(Runs::Filters))
}

/// Has git look once more at the files that Dingo just had it write in `dir`.
///
/// Git compares the content of a file as old as its index, because a change within the same
/// second would not show. A command that only reads leaves the repository's filters out, so it
/// would call such a file changed. Takes up to a second, and only where there are such filters.
pub(crate) fn settle(dir: &Path) -> io::Result<()> {
    if filters_off(&settings_of(dir, None, None)?)?.is_empty() {
        return Ok(());
    }
    let now = SystemTime::now().duration_since(UNIX_EPOCH);
    let into_the_second = now.unwrap_or_default().subsec_millis();
    std::thread::sleep(Duration::from_millis(1010 - u64::from(into_the_second)));
    done(command_with_filters(dir, &["status", "--porcelain"])?.output()?).map(drop)
}

fn build(
    dir: &Path,
    index: Option<&Path>,
    args: &[&str],
    runs: Option<Runs>,
) -> io::Result<Command> {
    if git_is_apple_stub() {
        let missing = "git needs Apple's command line developer tools";
        return Err(io::Error::new(io::ErrorKind::NotFound, missing));
    }
    let (options, rest) = args.split_at(subcommand_at(args));
    let subcommand = rest.first().copied().unwrap_or_default();
    let runs = runs.unwrap_or_else(|| Runs::of(subcommand, rest));
    let mut git = bare(dir, index)?;
    let mut flags = rest.iter().skip(1).filter(|arg| arg.starts_with('-'));
    if NEEDS_NO_LOOK.contains(&subcommand)
        || (subcommand == "ls-files" && flags.all(|flag| LISTS_ONLY.contains(flag)))
    {
        git.args(["-c", "core.fsmonitor=false"]);
        git.env("GIT_ALLOW_PROTOCOL", "none");
    } else {
        let settings = settings_of(dir, index, None)?;
        if settings.iter().any(Setting::is_foreign_fsmonitor) {
            git.args(["-c", "core.fsmonitor=false"]);
        }
        if runs == Runs::Nothing {
            for setting in filters_off(&settings)? {
                git.args(["-c", &setting]);
            }
            git.args(["-c", "log.showSignature=false"]);
            git.args(["-c", "diff.submodule=short"]);
            if settings.iter().any(Setting::is_foreign_transport) {
                // Git fetches what a partial clone lacks when a command needs it.
                git.env("GIT_ALLOW_PROTOCOL", "none");
            }
        }
    }
    // `rev-parse --git-path hooks` has to name the real folder.
    if runs != Runs::Everything && subcommand != "rev-parse" {
        git.args(["-c", "core.hooksPath=/dev/null"]);
    }
    git.args(options).args(rest.first());
    if matches!(subcommand, "diff" | "log" | "show") {
        git.args(["--no-ext-diff", "--no-textconv"]);
    }
    git.args(rest.iter().skip(1));
    Ok(git)
}

fn bare(dir: &Path, index: Option<&Path>) -> io::Result<Command> {
    crate::private_run::check_folder(dir)?;
    let mut git = crate::sandbox::confined(Command::new("git"))?;
    git.current_dir(dir);
    if let Some(index) = index {
        git.env("GIT_INDEX_FILE", index);
    }
    Ok(git)
}

/// Where the subcommand stands in `args`, after git's own options.
fn subcommand_at(args: &[&str]) -> usize {
    let mut at = 0;
    while let Some(option) = args.get(at).filter(|arg| arg.starts_with('-')) {
        at += if matches!(*option, "-c" | "-C") { 2 } else { 1 };
    }
    at.min(args.len())
}

/// A setting that git reads in a repository or in one of its submodules.
#[derive(Debug)]
struct Setting {
    /// From the user or the system, and not from the repository.
    is_users: bool,
    /// Git writes the first and the last part in lower case.
    key: String,
    /// Without a value, a setting is on.
    value: Option<String>,
}

impl Setting {
    /// The section, what stands between, and the name.
    fn parts(&self) -> (&str, &str, &str) {
        let (section, rest) = self.key.split_once('.').unwrap_or((&self.key, ""));
        let (between, name) = rest.rsplit_once('.').unwrap_or(("", rest));
        (section, between, name)
    }

    fn text(&self) -> &str {
        self.value.as_deref().unwrap_or_default()
    }

    /// Whether the repository names a program that tells git which files changed. A plain
    /// "on" is git's own.
    fn is_foreign_fsmonitor(&self) -> bool {
        const PLAIN: [&str; 7] = ["", "true", "yes", "on", "false", "no", "off"];
        let value = self.text().to_ascii_lowercase();
        let plain = PLAIN.contains(&value.as_str()) || value.parse::<i64>().is_ok();
        !self.is_users && self.key == "core.fsmonitor" && !plain
    }

    /// Whether the repository names a program that git runs to reach another repository.
    fn is_foreign_transport(&self) -> bool {
        let named = matches!(
            self.parts(),
            ("core", "", "sshcommand" | "gitproxy" | "askpass")
                | ("credential", _, "helper")
                | ("remote", _, "uploadpack")
                | ("protocol", _, "allow")
        );
        !self.is_users && named
    }
}

/// The settings that git reads in `dir` and in the submodules below, which `git status` enters.
/// `git_dir` is set for a submodule, so that git does not look for a repository further up.
fn settings_of(
    dir: &Path,
    index: Option<&Path>,
    git_dir: Option<&str>,
) -> io::Result<Vec<Setting>> {
    let git = |args: &[&str]| {
        let mut git = bare(dir, index)?;
        git.args([
            "-c",
            "core.fsmonitor=false",
            "-c",
            "core.hooksPath=/dev/null",
        ]);
        git.args(args).env("GIT_ALLOW_PROTOCOL", "none");
        if let Some(git_dir) = git_dir {
            git.env("GIT_DIR", git_dir);
        }
        git.stdin(Stdio::null());
        git.stdout(Stdio::piped()).stderr(Stdio::piped());
        git.spawn()
    };
    let config = git(&["config", "--list", "--show-scope", "-z"])?;
    let files = git(&["ls-files", "--stage", "-z", "--", ":/"])?.wait_with_output()?;
    let config = done(config.wait_with_output()?)?;
    let mut settings = parse(&config);
    if !files.status.success() {
        let found = git(&["rev-parse", "--git-dir"])?.wait_with_output()?;
        if !found.status.success() {
            // Not a repository: git says so itself, and does not enter such a submodule.
            return Ok(settings);
        }
    }
    let files = done(files)?;
    let modules = files.split(|byte| *byte == 0).filter_map(|record| {
        let tab = record.iter().position(|byte| *byte == b'\t')?;
        record.starts_with(b"160000 ").then(|| &record[tab + 1..])
    });
    for module in modules {
        let module = dir.join(to_path(module));
        let is_folder = module.symlink_metadata().is_ok_and(|meta| meta.is_dir());
        if is_folder && module.join(".git").exists() {
            settings.extend(settings_of(&module, None, Some(".git"))?);
        }
    }
    Ok(settings)
}

fn done(output: Output) -> io::Result<Vec<u8>> {
    if output.status.success() {
        return Ok(output.stdout);
    }
    let why = String::from_utf8_lossy(&output.stderr);
    Err(io::Error::other(why.trim().to_owned()))
}

/// Reads what `git config --list --show-scope -z` prints.
fn parse(list: &[u8]) -> Vec<Setting> {
    let list = String::from_utf8_lossy(list);
    let mut fields = list.split_terminator('\0');
    let mut settings = Vec::new();
    while let (Some(scope), Some(setting)) = (fields.next(), fields.next()) {
        let (key, value) = match setting.split_once('\n') {
            Some((key, value)) => (key, Some(value.to_owned())),
            None => (setting, None),
        };
        settings.push(Setting {
            is_users: matches!(scope, "system" | "global" | "command"),
            key: key.to_owned(),
            value,
        });
    }
    settings
}

/// Settings that switch off the filters whose program the repository chooses. A filter of the
/// same name in the user's own settings takes over.
fn filters_off(settings: &[Setting]) -> io::Result<Vec<String>> {
    // An extension is a program that Git LFS runs.
    let lfs_is_safe = !settings.iter().any(|setting| {
        let is_extension = matches!(setting.parts(), ("lfs", between, "clean") if between.starts_with("extension."));
        !setting.is_users && is_extension
    });
    let is_allowed = |setting: &Setting| {
        let program = setting.text();
        (setting.is_users || program.is_empty() || GIT_LFS.contains(&program))
            && (lfs_is_safe || !program.contains("lfs"))
    };
    let drivers: BTreeSet<&str> = settings
        .iter()
        .filter(|setting| !is_allowed(setting))
        .filter_map(|setting| match setting.parts() {
            ("filter", driver, "clean" | "process") => Some(driver),
            _ => None,
        })
        .collect();
    let mut off = Vec::new();
    for driver in drivers {
        if driver.contains(['=', char::REPLACEMENT_CHARACTER]) {
            // `git -c` would read another name.
            let why = format!("the repository has a filter that Dingo cannot switch off: {driver}");
            return Err(io::Error::other(crate::trust::printable(&why)));
        }
        for (name, without) in [("clean", ""), ("process", ""), ("required", "false")] {
            let key = format!("filter.{driver}.{name}");
            let users = settings
                .iter()
                .rev()
                .find(|setting| setting.is_users && setting.key == key && is_allowed(setting));
            let value = users.map_or(without, |setting| {
                setting.value.as_deref().unwrap_or("true")
            });
            off.push(format!("{key}={value}"));
        }
    }
    Ok(off)
}

#[cfg(all(test, unix))]
mod tests;
