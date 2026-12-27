//! Makes a new worktree ready to work in: Git gives it the last commit and nothing else.

use std::collections::BTreeSet;
use std::fs;
use std::io::{self, Write};
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use crate::config::ProjectConfig;
use crate::skipped::clip;
use crate::trust::printable;
use crate::workspace::{
    git_command, run_git, run_git_raw, run_verification_commands_with_options_in_project,
    WorkspaceError,
};

/// Names the ignored files that a new worktree gets too, in the syntax of `.gitignore`.
const INCLUDE_FILE: &str = ".worktreeinclude";
pub(crate) const MAX_COPIED_BYTES: u64 = 50 * 1024 * 1024;
/// What a file takes on the disk at least, so that very many small ones count as well.
const MIN_FILE_BYTES: u64 = 4096;
const MAX_NAMED: usize = 20;
const MAX_NAME_CHARS: usize = 120;
const MAX_OUTPUT_CHARS: usize = 2000;

/// Copies the files that `.worktreeinclude` of `repo_root` names into `worktree`. Returns what the
/// agent and the user should know about the ones left out.
pub(crate) fn copy_included_files(repo_root: &Path, worktree: &Path) -> Option<String> {
    let patterns = fs::read_to_string(repo_root.join(INCLUDE_FILE)).ok()?;
    let mut left_out: Vec<String> = patterns
        .lines()
        .map(str::trim)
        .filter(|line| !line.starts_with('#') && leads_up(line))
        .map(|line| format!("{} (outside the repository)", name(line)))
        .collect();
    match copy_matching(repo_root, worktree, &mut left_out) {
        Ok(()) if left_out.is_empty() => None,
        Ok(()) => Some(format!(
            "Not copied into this worktree, although {INCLUDE_FILE} names it: {}.",
            some_of(&left_out)
        )),
        Err(why) => Some(format!(
            "The files that {INCLUDE_FILE} names are not in this worktree: {why}."
        )),
    }
}

fn leads_up(pattern: &str) -> bool {
    let mut parts = Path::new(pattern).components();
    parts.any(|part| part == Component::ParentDir)
}

fn copy_matching(
    repo_root: &Path,
    worktree: &Path,
    left_out: &mut Vec<String>,
) -> Result<(), String> {
    let text = |err: &dyn std::fmt::Display| err.to_string();
    let repo = repo_root.canonicalize().map_err(|err| text(&err))?;
    let copy = worktree.canonicalize().map_err(|err| text(&err))?;
    let from = format!("--exclude-from={INCLUDE_FILE}");
    let listed = ["ls-files", "--others", "--ignored", &from, "-z"];
    let listed = run_git_raw(&repo, &listed).map_err(|err| text(&err))?;
    // A name with a slash at the end is another repository.
    let listed = listed.split('\0').filter(|file| !file.ends_with('/'));
    let listed: Vec<&str> = listed.filter(|file| !file.is_empty()).collect();
    if listed.is_empty() {
        return Ok(());
    }

    let ignored = ignored_in(&copy, &listed).map_err(|err| text(&err))?;
    let mut files = Vec::new();
    let mut bytes = 0;
    for file in listed {
        // The commit can have an older `.gitignore` than the project folder.
        if !ignored.contains(file) {
            let why = "the last commit does not ignore it, so it could get into a commit";
            left_out.push(format!("{} ({why})", name(file)));
            continue;
        }
        match inside(&repo, file) {
            Ok((path, size)) => {
                bytes += size.max(MIN_FILE_BYTES);
                files.push((file, path));
            }
            Err(why) => left_out.push(format!("{} ({why})", name(file))),
        }
    }
    if bytes > MAX_COPIED_BYTES {
        let mb = |bytes: u64| bytes.div_ceil(1024 * 1024);
        return Err(format!(
            "together they take {} MB, and {} MB is the limit",
            mb(bytes),
            mb(MAX_COPIED_BYTES)
        ));
    }
    for (file, path) in files {
        if let Err(err) = copy_into(&copy, &path, file) {
            left_out.push(format!("{} ({err})", name(file)));
        }
    }
    Ok(())
}

/// Those of `files` that Git ignores in `worktree`.
fn ignored_in(worktree: &Path, files: &[&str]) -> Result<BTreeSet<String>, WorkspaceError> {
    let mut git = git_command()?
        .args(["check-ignore", "-z", "--stdin"])
        .current_dir(worktree)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let stdin = git.stdin.take();
    // Git answers while it reads, and would wait for a reader.
    let output = std::thread::scope(|scope| {
        scope.spawn(move || {
            let mut stdin = stdin?;
            stdin.write_all(files.join("\0").as_bytes()).ok()
        });
        git.wait_with_output()
    })?;
    // 1 means that it ignores none of them.
    if !matches!(output.status.code(), Some(0 | 1)) {
        return Err(WorkspaceError::GitFailed {
            action: "check-ignore".to_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).trim().to_owned(),
        });
    }
    let answer = String::from_utf8_lossy(&output.stdout);
    Ok(answer.split_terminator('\0').map(str::to_owned).collect())
}

/// Where the content of `file` is, and its size. Follows a link only within `repo`.
fn inside(repo: &Path, file: &str) -> Result<(PathBuf, u64), String> {
    let path = repo.join(file);
    let real = path.canonicalize().map_err(|err| err.to_string())?;
    if !real.starts_with(repo) {
        return Err("a link that leads out of the repository".to_owned());
    }
    let meta = fs::metadata(&real).map_err(|err| err.to_string())?;
    if !meta.is_file() {
        return Err("not a file".to_owned());
    }
    Ok((real, meta.len()))
}

fn copy_into(worktree: &Path, source: &Path, file: &str) -> io::Result<()> {
    let target = worktree.join(file);
    let folder = target.parent().unwrap_or(worktree);
    // The commit can have a link where the project has a folder.
    let there = folder
        .ancestors()
        .find(|dir| dir.symlink_metadata().is_ok());
    if !there
        .unwrap_or(worktree)
        .canonicalize()?
        .starts_with(worktree)
    {
        return Err(io::Error::other("a link in the commit leads it elsewhere"));
    }
    if target.symlink_metadata().is_ok() {
        return Ok(());
    }
    fs::create_dir_all(folder)?;
    fs::copy(source, &target).map(drop)
}

/// Runs the approved setup command in a new worktree. Returns what went wrong.
pub(crate) fn run_setup_command(
    config: &ProjectConfig,
    project_root: &Path,
    worktree: &Path,
    cancel_flag: Option<&Arc<AtomicBool>>,
) -> Option<String> {
    let command = config.worktree.setup.clone()?;
    let results = run_verification_commands_with_options_in_project(
        worktree,
        project_root,
        &[command],
        Duration::from_secs(config.timeouts.setup_secs),
        cancel_flag,
    );
    let failed = results.into_iter().find(|result| !result.passed)?;
    if cancel_flag.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
        return None;
    }
    let said = format!("{}\n{}", failed.stdout.trim(), failed.stderr.trim());
    let said = said.replace("verification command", "the command");
    let skip = said.chars().count().saturating_sub(MAX_OUTPUT_CHARS);
    let end: String = said.chars().skip(skip).collect();
    let code = match failed.exit_code {
        code @ 0.. => format!(" with exit code {code}"),
        _ => String::new(),
    };
    Some(format!(
        "The setup command of this worktree, `{}`, failed{code}, so something it installs can be missing. Its last output:\n{}",
        clip(&printable(&failed.command), MAX_NAME_CHARS),
        end.trim()
    ))
}

/// Told to the agent alone: the user reads which settings of the repository do not apply.
pub(crate) fn setup_not_approved(config: &ProjectConfig) -> Option<String> {
    config.worktree.unapproved.as_ref().map(|_| {
        "The setup command of this repository did not run in this worktree, because the user has not approved .dingo/config.toml. Something it installs can be missing."
            .to_owned()
    })
}

/// The changes that `folder` has and a copy made from `commit` has not, committed or not.
pub(crate) struct NotInCopy {
    folder: PathBuf,
    commit: String,
    files: Vec<String>,
}

impl NotInCopy {
    /// Only reads: the index of `folder` stays as it is.
    pub fn find(folder: &Path, commit: &str) -> Option<Self> {
        let folder = PathBuf::from(run_git(folder, &["rev-parse", "--show-toplevel"]).ok()?);
        let shared = run_git(&folder, &["merge-base", "HEAD", commit]).ok()?;
        let changed = [
            "--no-optional-locks",
            "diff",
            "--name-only",
            "-z",
            &shared,
            "--",
        ];
        let new = ["ls-files", "--others", "--exclude-standard", "-z"];
        let files: BTreeSet<String> = [run_git_raw(&folder, &changed), run_git_raw(&folder, &new)]
            .into_iter()
            .flatten()
            .flat_map(|names| {
                let names = names.split('\0').filter(|name| !name.is_empty());
                names.map(name).collect::<Vec<_>>()
            })
            .collect();
        (!files.is_empty()).then(|| Self {
            folder,
            commit: commit.chars().take(12).collect(),
            files: files.into_iter().collect(),
        })
    }

    pub fn for_the_subagent(&self) -> String {
        format!(
            "You work in a copy made from commit {}. It does not have these changes in `{}`: {}. If your task builds on them, read them there and say so in your answer. Do not repeat them in your copy: they are somebody else's work, and would be committed with yours.",
            self.commit,
            self.folder.display(),
            some_of(&self.files)
        )
    }

    pub fn for_its_lead(&self) -> String {
        format!(
            "The subagent works in a copy made from commit {}. It does not have these changes in `{}`: {}. Tell it what it has to know about them, or finish what builds on them yourself.",
            self.commit,
            self.folder.display(),
            some_of(&self.files)
        )
    }
}

fn name(file: &str) -> String {
    clip(&printable(file), MAX_NAME_CHARS)
}

fn some_of(names: &[String]) -> String {
    let shown = names[..names.len().min(MAX_NAMED)].join(", ");
    match names.len().saturating_sub(MAX_NAMED) {
        0 => shown,
        more => format!("{shown} and {more} more"),
    }
}
