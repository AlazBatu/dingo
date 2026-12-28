//! Folders that stay closed for everything a session starts, also for reading.
//!
//! [`PrivateFolders`] is the one place that decides. Programs are held back by the operating
//! system, with [`PrivateFolders::rules`]. Dingo's own file tools run inside Dingo, where no such
//! rule holds, and ask [`PrivateFolders::holds`].
//!
//! Only macOS can do it. Landlock on Linux allows folders and cannot take one out of an allowed
//! one, and programs outside of it still answer over their sockets. Windows has nothing like it.
//! There [`PrivateFolders::close`] refuses, so that no such session starts.
//!
//! What this cannot do: copies of the files elsewhere stay readable, also the target of a link
//! that lies in a private folder. And when the user leaves the sandbox off, an agent can still
//! change a file that somebody else runs later, such as `~/.zshrc`.

use std::collections::{BTreeSet, HashMap};
use std::fs;
use std::io::{self, Read, Write as _};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use crate::private_workspace::resolve;

/// Closed folders. Empty unless somebody asks for more.
#[derive(Debug, Clone, Default)]
pub struct PrivateFolders(Arc<Inner>);

#[derive(Debug, Default)]
struct Inner {
    /// Each by the path the system has for it.
    folders: Vec<Closed>,
    records: Records,
    /// The end of every Seatbelt profile.
    rules: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Closed {
    path: PathBuf,
    id: Id,
}

/// Places where a copy of a private file can lie, by the path the system has for each.
#[derive(Debug, Default)]
struct Records {
    /// Files and folders, also some that are not there yet.
    closed: Vec<PathBuf>,
    /// What stays open inside of them.
    open: Vec<PathBuf>,
}

impl Records {
    fn hold(&self, path: &Path) -> bool {
        if self.closed.is_empty() {
            return false;
        }
        let Ok(real) = resolve(path) else {
            return true;
        };
        // The nearest one decides.
        let decides = |place: &Path| {
            let is_open = self.open.iter().any(|open| open == place);
            (is_open || self.closed.iter().any(|closed| closed == place)).then_some(!is_open)
        };
        real.ancestors().find_map(decides).unwrap_or(false)
    }
}

/// The volume and the number of a file on it. Another spelling, a link and a new place of the
/// folder do not change it.
type Id = (u64, u64);

#[cfg(unix)]
fn id_of(meta: &fs::Metadata) -> Id {
    use std::os::unix::fs::MetadataExt;
    (meta.dev(), meta.ino())
}

/// How many names a file has.
#[cfg(unix)]
fn names_of(meta: &fs::Metadata) -> u64 {
    std::os::unix::fs::MetadataExt::nlink(meta)
}

// No folder can be closed there.
#[cfg(not(unix))]
fn id_of(_meta: &fs::Metadata) -> Id {
    (0, 0)
}

#[cfg(not(unix))]
fn names_of(_meta: &fs::Metadata) -> u64 {
    1
}

/// Tools with which an agent has others work for it. Those do not know the closed folders.
const WORK_OF_OTHERS: [&str; 7] = [
    "spawn_subagent",
    "start_session",
    "run_workflow",
    "create_routine",
    "post_board",
    "send_bot_message",
    "respond_request",
];

/// Tools that read or write files of the project by names of their own.
const PROJECT_FILES: [&str; 7] = [
    "load_skill",
    "learn_skill",
    "list_roles",
    "create_role",
    "list_workflows",
    "create_workflow",
    "repo_map",
];

impl PrivateFolders {
    /// Closes `folders` and, with each, the Git history that has its files and the other checkouts
    /// of that repository. Refuses where that cannot be guaranteed, and says why.
    pub fn close(folders: &[PathBuf]) -> Result<Self, String> {
        if folders.is_empty() {
            return Ok(Self::default());
        }
        supported()?;
        Self::find(folders)
    }

    fn find(folders: &[PathBuf]) -> Result<Self, String> {
        let mut closed = Vec::new();
        let mut names = Names::default();
        let mut histories = BTreeSet::new();
        for folder in folders {
            let one = Closed::at(folder)?;
            names.count(&one.path)?;
            histories.extend(history_around(&one.path));
            closed.push(one);
        }
        for repository in &names.repositories {
            histories.extend(history_at(repository));
        }
        for history in histories {
            for checkout in checkouts_of(&history) {
                let around = closed.iter().any(|one| one.path.starts_with(&checkout));
                if !around {
                    closed.push(Closed::at(&checkout)?);
                }
            }
            let history = Closed::at(&history)?;
            if !closed.iter().any(|one| history.path.starts_with(&one.path)) {
                names.count(&history.path)?;
                closed.push(history);
            }
        }
        names.all_inside()?;
        let rules = rules_for(&closed)?;
        Ok(Self(Arc::new(Inner {
            folders: closed,
            records: Records::default(),
            rules,
        })))
    }

    /// Closes `closed` as well, files and folders where copies of a private file can lie, except for
    /// what is in `open`. Only their paths count. Nobody looks for second names of their files or
    /// for Git histories, since Dingo's own data has files of every project.
    pub fn with_records(self, closed: &[PathBuf], open: &[PathBuf]) -> Result<Self, String> {
        let real = |paths: &[PathBuf]| -> Result<Vec<PathBuf>, String> {
            let real = |path: &PathBuf| resolve(path).map_err(|err| cannot_look(path, &err));
            paths.iter().map(real).collect()
        };
        let records = Records {
            closed: real(closed)?,
            open: real(open)?,
        };
        let rules = format!("{}{}", self.rules()?, rules_for_records(&records)?);
        Ok(Self(Arc::new(Inner {
            folders: self.0.folders.clone(),
            records,
            rules,
        })))
    }

    pub fn is_empty(&self) -> bool {
        self.0.folders.is_empty()
    }

    /// Whether `path` is a closed folder or lies below one, however it is written. A path that
    /// cannot be looked at counts as closed.
    pub fn holds(&self, path: &Path) -> bool {
        if self.is_empty() {
            return false;
        }
        if self.0.records.hold(path) {
            return true;
        }
        let mut there = path;
        let real = loop {
            match fs::canonicalize(there) {
                Ok(real) => break real,
                Err(err) if err.kind() == io::ErrorKind::NotFound => match there.parent() {
                    Some(parent) => there = parent,
                    None => return false,
                },
                Err(_) => return true,
            }
        };
        real.ancestors().any(|folder| match fs::metadata(folder) {
            Ok(meta) => self.0.folders.iter().any(|one| one.id == id_of(&meta)),
            Err(_) => true,
        })
    }

    /// For Dingo's own tools: refuses a file that is open but lies in a closed folder. Between the
    /// look at a path and the opening, a command of the agent can put a link into it.
    pub(crate) fn check_open(&self, file: &fs::File) -> io::Result<()> {
        if !self.is_empty() && self.holds(&path_of_open(file)?) {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, CLOSED));
        }
        Ok(())
    }

    /// The content of the file at `path`, for Dingo itself.
    pub(crate) fn read(&self, path: &Path) -> io::Result<Vec<u8>> {
        let mut file = fs::File::open(path)?;
        self.check_open(&file)?;
        let mut content = Vec::new();
        file.read_to_end(&mut content)?;
        Ok(content)
    }

    fn write(&self, path: &Path, content: &[u8]) -> io::Result<()> {
        if self.is_empty() {
            return fs::write(path, content);
        }
        // Through a link to a file that is not there, a new one would come to be.
        let leads_nowhere = path.is_symlink() && !path.exists();
        if leads_nowhere || self.holds(path) {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, CLOSED));
        }
        let mut options = fs::OpenOptions::new();
        let mut file = options
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)?;
        self.check_open(&file)?;
        file.set_len(0)?;
        file.write_all(content)
    }

    /// Refuses `path` for one of Dingo's own tools.
    pub(crate) fn check_path(&self, path: &Path) -> Result<(), String> {
        if self.holds(path) {
            return Err(format!("permission denied: {CLOSED}"));
        }
        Ok(())
    }

    /// Refuses a tool with which a session would leave its limits.
    pub(crate) fn check_tool(&self, name: &str, folders: &[&Path]) -> Result<(), String> {
        if self.is_empty() {
            return Ok(());
        }
        if WORK_OF_OTHERS.contains(&name) {
            return Err(format!(
                "'{name}' is not available in a session with private folders: whoever does the work would not know what is closed. Do it yourself in this session."
            ));
        }
        if PROJECT_FILES.contains(&name) {
            return self.check_links(folders);
        }
        Ok(())
    }

    /// Whether a session may work in `folders`: its project and the folder it works in. Dingo reads
    /// both itself, for the instructions of the agent, and git reads the history they belong to.
    pub(crate) fn check_session(&self, folders: &[&Path]) -> Result<(), String> {
        if self.is_empty() {
            return Ok(());
        }
        for folder in folders {
            if self.holds(folder) {
                return Err(format!(
                    "This session cannot start: {} lies in a private folder. Choose a folder outside of it.",
                    folder.display()
                ));
            }
            let real = fs::canonicalize(folder).map_err(|err| cannot_look(folder, &err))?;
            let closed = |it: &PathBuf| self.holds(it) || self.holds(&it.join("objects"));
            if history_around(&real).iter().any(closed) {
                return Err(format!(
                    "This session cannot start: {} shares its Git history with a private folder, and the history has the real files. A worktree is not enough. Use a folder with a repository of its own (`git init`).",
                    folder.display()
                ));
            }
        }
        self.check_links(folders)
    }

    fn check_links(&self, folders: &[&Path]) -> Result<(), String> {
        for folder in folders {
            let mut found = None;
            walk(folder, &mut |path, meta| {
                if meta.is_symlink() && self.holds(path) {
                    found.get_or_insert_with(|| path.to_path_buf());
                }
                // What is closed is not looked at.
                !(meta.is_dir() && self.0.folders.iter().any(|one| one.id == id_of(meta)))
            })?;
            if let Some(link) = found {
                return Err(format!(
                    "{} leads into a private folder. Remove this link first.",
                    link.display()
                ));
            }
        }
        Ok(())
    }

    /// The end of a Seatbelt profile that closes the folders. The last rule that fits counts, so no
    /// `allow` may follow. Refuses when a folder is no longer where the rules expect it.
    pub(super) fn rules(&self) -> Result<&str, String> {
        for one in self.0.folders.iter() {
            if Closed::at(&one.path).as_ref() != Ok(one) {
                // The user sees this in the session, and so can the agent.
                return Err("A private folder was moved or replaced, so it is no longer closed. Nothing was started. Start the session again.".to_owned());
            }
        }
        Ok(&self.0.rules)
    }

    /// Whether `cmd` starts with the rules above.
    pub(crate) fn check_command(&self, cmd: &Command) -> io::Result<()> {
        // Dingo's own look at the processes. `ps` cannot run in a sandbox.
        if self.is_empty() || cmd.get_program() == "ps" {
            return Ok(());
        }
        let rules = self.rules().map_err(io::Error::other)?;
        let profile = cmd.get_args().nth(1).and_then(|arg| arg.to_str());
        if cmd.get_program() == super::sandbox_exec()
            && profile.is_some_and(|it| it.contains(rules))
        {
            return Ok(());
        }
        Err(io::Error::other(format!(
            "Dingo did not start {}: it would not keep out of the private folders of this session.",
            cmd.get_program().to_string_lossy()
        )))
    }
}

/// Programs outside the sandbox that work for whoever asks. A shared server of OpenCode or agy, tmux,
/// Docker and Dingo itself would read a closed file for the agent, Spotlight tells what is in it,
/// and launchd, cron, the Finder and a terminal run a command outside.
///
/// Names of computers are still looked up. A program that has to be reached on this computer, such
/// as a proxy, needs its port taken out of the rule with `localhost`.
const OTHERS: &str = r#"(deny network-outbound (require-all (remote unix-socket) (require-not (literal "/private/var/run/mDNSResponder"))))
(deny network-outbound (remote ip "localhost:*"))
(deny mach-lookup (global-name-regex #"^com\.apple\.(metadata\.|spotlight|corespotlight|searchd)"))
(deny file-search appleevent-send lsopen job-creation)
(deny file-write* (subpath "/private/var/at"))
"#;

/// Seatbelt compares the path that the system has stored for a file, which is the same for every
/// spelling and every link.
fn rules_for(closed: &[Closed]) -> Result<String, String> {
    use std::fmt::Write;
    let mut rules = String::new();
    let mut around = BTreeSet::new();
    for one in closed {
        let path = quoted(&one.path)?;
        let _ = writeln!(rules, "(deny file* process-exec* (subpath {path}))");
        let parents = one.path.ancestors().skip(1);
        around.extend(parents.filter(|dir| dir.parent().is_some()));
    }
    // Moved or cloned with its parent, a folder would have another path. A clone takes everything
    // below in one call, and nobody is asked about what that is.
    for folder in around {
        let path = quoted(folder)?;
        let _ = writeln!(
            rules,
            "(deny file-write-unlink file-clone (literal {path}))"
        );
    }
    rules.push_str(OTHERS);
    if let Some(home) = crate::config::user_home_dir() {
        let agents = quoted(&super::canonicalize(&home).join("Library/LaunchAgents"))?;
        let _ = writeln!(rules, "(deny file-write* (subpath {agents}))");
    }
    Ok(rules)
}

/// Closes the records, and in those that have something open the way to it as well: a program may
/// ask what these folders are, as it does for each part of a path, but not what else is in them.
fn rules_for_records(records: &Records) -> Result<String, String> {
    use std::fmt::Write;
    let mut rules = String::new();
    for closed in &records.closed {
        let inside = records.open.iter().filter(|open| open.starts_with(closed));
        let mut not = String::new();
        let mut way = BTreeSet::new();
        for open in inside {
            let _ = write!(not, " (require-not (subpath {}))", quoted(open)?);
            let around = open.ancestors().skip(1);
            way.extend(around.take_while(|dir| dir.starts_with(closed)));
        }
        for folder in &way {
            let _ = write!(not, " (require-not (literal {}))", quoted(folder)?);
        }
        let path = quoted(closed)?;
        let _ = writeln!(
            rules,
            "(deny file* process-exec* (require-all (subpath {path}){not}))"
        );
        for folder in way {
            let path = quoted(folder)?;
            let _ = writeln!(
                rules,
                "(deny file-read-data file-read-xattr file-write* file-clone (literal {path}))"
            );
        }
    }
    Ok(rules)
}

const CLOSED: &str = "this lies in a private folder, which is closed for this session";

/// Like [`fs::read`], for a file in Dingo's own data folder, which is closed for a private session
/// itself. Only for what Dingo needs to know, never for the agent.
pub(crate) fn read_own_file(path: impl AsRef<Path>) -> io::Result<Vec<u8>> {
    fs::read(path)
}

/// Like [`fs::read`], for a file that an agent can have replaced with a link: every file of a project.
pub(crate) fn read_file(path: impl AsRef<Path>) -> io::Result<Vec<u8>> {
    super::global_sandbox().private.read(path.as_ref())
}

/// Like [`fs::read_to_string`], for the files of [`read_file`].
pub(crate) fn read_text(path: impl AsRef<Path>) -> io::Result<String> {
    String::from_utf8(read_file(path)?)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "the file is not valid UTF-8"))
}

/// Like [`fs::write`], for the files of [`read_file`].
pub(crate) fn write_file(path: impl AsRef<Path>, content: impl AsRef<[u8]>) -> io::Result<()> {
    let private = super::global_sandbox().private;
    private.write(path.as_ref(), content.as_ref())
}

/// Like [`fs::copy`], when `from` is one of the files of [`read_file`].
pub(crate) fn copy_file(from: &Path, to: &Path) -> io::Result<u64> {
    let private = super::global_sandbox().private;
    if private.is_empty() {
        return fs::copy(from, to);
    }
    let mut file = fs::File::open(from)?;
    private.check_open(&file)?;
    if private.holds(to) {
        return Err(io::Error::new(io::ErrorKind::PermissionDenied, CLOSED));
    }
    let mut copy = fs::File::create(to)?;
    copy.set_permissions(file.metadata()?.permissions())?;
    io::copy(&mut file, &mut copy)
}

/// `cmd` so that it keeps out of the private folders of this thread. For a command that has no
/// other sandbox. Call it before anything but the arguments, the folder and single variables are
/// set: the rest does not come along.
pub(crate) fn confined(cmd: Command) -> io::Result<Command> {
    let private = super::global_sandbox().private;
    let rules = private.rules().map_err(io::Error::other)?;
    if rules.is_empty() {
        return Ok(cmd);
    }
    let mut wrapped = Command::new(super::sandbox_exec());
    wrapped
        .arg("-p")
        .arg(format!("(version 1)\n(allow default)\n{rules}"))
        .arg(cmd.get_program())
        .args(cmd.get_args());
    if let Some(dir) = cmd.get_current_dir() {
        wrapped.current_dir(dir);
    }
    for (key, value) in cmd.get_envs() {
        match value {
            Some(value) => wrapped.env(key, value),
            None => wrapped.env_remove(key),
        };
    }
    Ok(wrapped)
}

fn supported() -> Result<(), String> {
    const NOT_STARTED: &str = "Nothing was started.";
    match std::env::consts::OS {
        "macos" if super::sandbox_exec_available() => Ok(()),
        "macos" => Err(format!(
            "Dingo cannot close a private folder: {} is missing. {NOT_STARTED}",
            super::sandbox_exec()
        )),
        "linux" => Err(format!(
            "Dingo cannot close a private folder on Linux yet: the sandbox there can only allow folders, not close one. {NOT_STARTED}"
        )),
        _ => Err(format!(
            "Dingo cannot close a private folder on this system: it has no sandbox for that. {NOT_STARTED}"
        )),
    }
}

fn cannot_look(path: &Path, err: &dyn std::fmt::Display) -> String {
    format!(
        "Dingo cannot look into {}, so it cannot close private folders: {err}",
        path.display()
    )
}

/// `path` as a string in a Seatbelt profile.
fn quoted(path: &Path) -> Result<String, String> {
    let text = path
        .to_str()
        .filter(|text| !text.chars().any(char::is_control))
        .ok_or_else(|| cannot_look(path, &"its name cannot be written in a sandbox profile"))?;
    Ok(format!("\"{}\"", super::escape_path_str(text)))
}

impl Closed {
    fn at(folder: &Path) -> Result<Self, String> {
        let look = || -> io::Result<Self> {
            let file = fs::File::open(folder)?;
            let meta = file.metadata()?;
            if !meta.is_dir() {
                return Err(io::Error::other("it is not a folder"));
            }
            Ok(Self {
                path: path_of_open(&file)?,
                id: id_of(&meta),
            })
        };
        look().map_err(|err| cannot_look(folder, &err))
    }
}

/// The path that the system has for an open file.
#[cfg(target_os = "macos")]
fn path_of_open(file: &fs::File) -> io::Result<PathBuf> {
    use std::os::fd::AsRawFd;
    use std::os::unix::ffi::OsStringExt;
    let mut path = vec![0u8; libc::PATH_MAX as usize];
    // SAFETY: the descriptor is open, and F_GETPATH writes at most PATH_MAX bytes.
    if unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETPATH, path.as_mut_ptr()) } == -1 {
        return Err(io::Error::last_os_error());
    }
    path.truncate(path.iter().position(|byte| *byte == 0).unwrap_or(0));
    Ok(std::ffi::OsString::from_vec(path).into())
}

#[cfg(all(unix, not(target_os = "macos")))]
fn path_of_open(file: &fs::File) -> io::Result<PathBuf> {
    use std::os::fd::AsRawFd;
    fs::read_link(format!("/proc/self/fd/{}", file.as_raw_fd()))
}

#[cfg(not(unix))]
fn path_of_open(_file: &fs::File) -> io::Result<PathBuf> {
    Err(io::ErrorKind::Unsupported.into())
}

/// Calls `see` for everything below `folder`, and goes into a folder when it says so. Links are not
/// followed.
fn walk(folder: &Path, see: &mut dyn FnMut(&Path, &fs::Metadata) -> bool) -> Result<(), String> {
    let mut left = vec![folder.to_path_buf()];
    while let Some(folder) = left.pop() {
        let entries = fs::read_dir(&folder).map_err(|err| cannot_look(&folder, &err))?;
        for entry in entries {
            let path = entry.map_err(|err| cannot_look(&folder, &err))?.path();
            let meta = match fs::symlink_metadata(&path) {
                Ok(meta) => meta,
                // Deleted since.
                Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
                Err(err) => return Err(cannot_look(&path, &err)),
            };
            if see(&path, &meta) && meta.is_dir() {
                left.push(path);
            }
        }
    }
    Ok(())
}

/// The names of the files in the closed folders. A file can have a second name outside (a hard
/// link), which no rule about the folder closes.
#[derive(Default)]
struct Names {
    /// How many names each file with several still has elsewhere, and one of those seen.
    missing: HashMap<Id, (u64, PathBuf)>,
    /// Every `.git`, a folder or the file of a linked worktree.
    repositories: Vec<PathBuf>,
}

impl Names {
    fn count(&mut self, folder: &Path) -> Result<(), String> {
        walk(folder, &mut |path, meta| {
            if path.file_name().is_some_and(|name| name == ".git") {
                self.repositories.push(path.to_path_buf());
            }
            let names = names_of(meta);
            if meta.is_file() && names > 1 {
                let new = || (names, path.to_path_buf());
                let (missing, _) = self.missing.entry(id_of(meta)).or_insert_with(new);
                *missing = missing.saturating_sub(1);
            }
            true
        })
    }

    fn all_inside(&self) -> Result<(), String> {
        let mut outside = self.missing.values().filter(|(missing, _)| *missing > 0);
        let Some((_, file)) = outside.next() else {
            return Ok(());
        };
        Err(format!(
            "Dingo cannot close the private folder: {} and {} other files have a second name outside of it (a hard link), where they stay readable. Copy the folder and use the copy.",
            file.display(),
            outside.count()
        ))
    }
}

/// The folders with the Git objects that `folder` belongs to, the main one first.
fn history_around(folder: &Path) -> Vec<PathBuf> {
    let nearest = folder.ancestors().map(|dir| dir.join(".git"));
    nearest
        .into_iter()
        .find(|git| git.exists())
        .map(|git| history_at(&git))
        .unwrap_or_default()
}

/// The folders with the objects of the repository that `git`, a `.git`, stands for: its own, which
/// linked worktrees share, and those it borrows from.
fn history_at(git: &Path) -> Vec<PathBuf> {
    let line = |file: PathBuf| {
        let text = fs::read_to_string(file).unwrap_or_default();
        text.trim_end_matches(['\n', '\r']).to_owned()
    };
    let mut own = git.to_path_buf();
    if git.is_file() {
        let said = line(git.to_path_buf());
        let dir = said.strip_prefix("gitdir:").unwrap_or_default().trim();
        own = git.with_file_name(dir);
    }
    let shared = line(own.join("commondir"));
    let common = own.join(shared);
    let mut found: Vec<PathBuf> = fs::canonicalize(common).into_iter().collect();
    let mut at = 0;
    while let Some(folder) = found.get(at).cloned() {
        at += 1;
        // The first one is a `.git`, those it borrows from are the `objects` in another.
        let objects = if at == 1 {
            folder.join("objects")
        } else {
            folder
        };
        for borrowed in line(objects.join("info/alternates")).lines() {
            let borrowed = fs::canonicalize(objects.join(borrowed));
            found.extend(borrowed.ok().filter(|it| !found.contains(it)));
        }
    }
    found
}

/// The folders in which files of the repository with this `.git` lie.
fn checkouts_of(history: &Path) -> Vec<PathBuf> {
    let main = history.parent().filter(|_| history.ends_with(".git"));
    let linked = fs::read_dir(history.join("worktrees"))
        .into_iter()
        .flatten();
    let linked = linked.flatten().filter_map(|entry| {
        let git = fs::read_to_string(entry.path().join("gitdir")).ok()?;
        fs::canonicalize(Path::new(git.trim_end()).parent()?).ok()
    });
    main.map(Path::to_path_buf)
        .into_iter()
        .chain(linked)
        .collect()
}

#[cfg(all(test, unix))]
mod tests;
