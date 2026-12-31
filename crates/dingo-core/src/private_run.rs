//! Runs in the masked copy of a private session.
//!
//! [`Place::enter`] decides before anything else of a run: whether its folder belongs to a private
//! session, whether this run may work there, and it closes the real files for this thread. The
//! engine needs a [`Place`] for each step that starts something, and nobody else can make one.
//!
//! What comes to a copy on any other way, such as a goal, the learner of skills or a check in the
//! background, meets the second line: [`check_agent`] in front of every agent, [`check_program`]
//! in front of every program and [`check_folder`] in front of Git. They refuse whoever has not
//! closed the folders.
//!
//! No text here has a real name or path in it.

use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::adapter::{AdapterError, ProviderId};
use crate::engine::EngineError;
use crate::private_workspace::{find, Brought, Error, Found, PrivateWorkspaces};
use crate::sandbox::{enter_private_folders, global_sandbox, PrivateFolders, SandboxGuard};

/// The one agent that a private session can have for now. The others start a server that works
/// for several sessions, bring tools that Dingo cannot leave out, or run inside of Dingo.
pub(crate) const AGENT: ProviderId = ProviderId::CLAUDE;

/// Said once when a message has pictures.
pub(crate) const NO_PICTURES: &str = "a private session gets no pictures or attached files, since nothing can hide the names in them. The agent only got your text.";

/// Where a run works. While this lives, the real files of a private session are closed for all that
/// this thread starts, and no other process reads results from the copy.
pub(crate) struct Place {
    session: Option<String>,
    _closed: Option<SandboxGuard>,
    _turn: Option<std::fs::File>,
    notice: Option<String>,
}

/// What wants to start.
pub(crate) struct Start<'a> {
    pub run_id: &'a str,
    pub data_dir: &'a Path,
    pub project_root: &'a Path,
    pub provider: ProviderId,
    pub parent: Option<&'a str>,
    pub trigger: Option<&'a str>,
}

impl Place {
    /// An error means that nothing may start.
    pub fn enter(start: &Start<'_>) -> Result<Self, EngineError> {
        let found = find(Some(start.data_dir), start.project_root).map_err(refused)?;
        let Some(found) = found else {
            return Ok(Self {
                session: None,
                _closed: None,
                _turn: None,
                notice: None,
            });
        };
        start.check()?;
        let notice = bring_added(&found.data, &found.session);
        let turn = PrivateWorkspaces::new(&found.data).begin_turn(&found.session);
        let turn = turn.map_err(refused)?;
        let closed = close(&found, start).map_err(|_| refused(Error::CannotClose))?;
        Ok(Self {
            session: Some(found.session),
            _closed: Some(enter_private_folders(closed)),
            _turn: Some(turn),
            notice,
        })
    }

    /// For a test that begins behind the decision.
    #[cfg(test)]
    pub const fn undecided() -> Self {
        Self {
            session: None,
            _closed: None,
            _turn: None,
            notice: None,
        }
    }

    pub fn is_private(&self) -> bool {
        self.session.is_some()
    }

    /// Count-only notice about files added or waiting before this turn, without real names.
    pub fn added_notice(&self) -> Option<&str> {
        self.notice.as_deref()
    }

    /// Brings what the agent made in this turn back to the folder of the user. Call it when the
    /// turn is over and before anybody sees that. Gives what the user has to hear, without a name:
    /// the names of the files are only for the eyes of the user, see
    /// [`View::turns`](crate::private_view::View::turns).
    pub fn bring_results(&self, data_dir: &Path, run_id: &str, last_seq: i64) -> Option<String> {
        let session = self.session.as_deref()?;
        crate::adapter::kept::end_work(run_id);
        let turn = PrivateWorkspaces::new(data_dir).end_turn(session, run_id, last_seq);
        let why = match turn.map(|turn| turn.brought) {
            Ok(Brought::Back(_)) => return None,
            Ok(Brought::Missing { why }) => why,
            Err(err) => err.to_string(),
        };
        Some(format!(
            "the results of this turn are not in your folder yet. {why} The next turn brings them, or `dingo results {run_id}`"
        ))
    }

    /// Whether `exec_dir` belongs to the same session as the project, or both to none.
    pub fn check_exec_dir(&self, data_dir: &Path, exec_dir: &Path) -> Result<(), EngineError> {
        let found = find(Some(data_dir), exec_dir).map_err(refused)?;
        let is_same = found.map(|found| found.session) == self.session;
        is_same.then_some(()).ok_or_else(|| refused(Error::Unclear))
    }
}

impl Start<'_> {
    fn check(&self) -> Result<(), EngineError> {
        check_provider(self.provider)?;
        let is_of_the_user = matches!(self.trigger, None | Some("user" | "bot_chat"));
        if self.parent.is_some() || !is_of_the_user {
            return Err(EngineError::PrivateFolders(only_the_user("This")));
        }
        Ok(())
    }
}

fn bring_added(data_dir: &Path, session: &str) -> Option<String> {
    match PrivateWorkspaces::new(data_dir).add_new_files(session) {
        Ok(added)
            if added.added.is_empty()
                && added.waiting.is_empty()
                && added.not_added.is_empty() =>
        {
            None
        }
        Ok(added) => Some(format!("{added}.")),
        Err(why) => Some(format!(
            "new files in your folder were not added for this turn: {why} The turn goes on with the old copy."
        )),
    }
}

fn refused(why: Error) -> EngineError {
    EngineError::PrivateFolders(why.to_string())
}

fn only_the_user(what: &str) -> String {
    format!("{what} cannot run in a private session: only you can write there, and nothing else gets to see it. Nothing was started.")
}

fn check_provider(provider: ProviderId) -> Result<(), EngineError> {
    if provider == AGENT {
        return Ok(());
    }
    Err(EngineError::PrivateFolders(format!(
        "A private session works only with Claude Code for now, and not with {provider}. Choose a model of Claude Code for it. Nothing was started."
    )))
}

fn close(found: &Found, start: &Start<'_>) -> Result<PrivateFolders, String> {
    let (closed, open) = records(found, start.run_id);
    for folder in &open {
        // Whoever works there may not make the folders around it.
        std::fs::create_dir_all(folder).map_err(|err| err.to_string())?;
    }
    let folders = PrivateFolders::close(&found.closed)?.with_records(&closed, &open)?;
    folders.check_session(&[start.project_root])?;
    Ok(folders)
}

/// Where copies of the real files can lie, and what the agent needs of it.
///
/// Not closed, since Claude Code does not work without them: `~/.claude.json` and its `backups`
/// (the login and the names of the projects), `plans`, `tasks`, `shell-snapshots`, `sessions` and
/// `session-env`.
fn records(found: &Found, run_id: &str) -> (Vec<PathBuf>, Vec<PathBuf>) {
    // The chats, pictures, backups, worktrees and logs of all sessions. The data of a profile lies
    // in that of the main one.
    let main = found
        .data
        .parent()
        .filter(|folder| folder.ends_with("profiles"));
    let data = main.and_then(Path::parent).unwrap_or(&found.data);
    let own_logs = crate::adapter::kept::job_logs(run_id);
    let mut closed = vec![data.to_owned()];
    closed.extend(own_logs.parent().map(Path::to_owned));
    let mut open = vec![
        found.work.clone(),
        crate::cli_shims::shim_dir(&found.data),
        own_logs,
    ];
    if let Some(claude) = claude_dir() {
        let projects = claude.join("projects");
        open.push(projects.join(claude_name(&found.work)));
        closed.push(projects);
        const OF_ALL_PROJECTS: [&str; 8] = [
            "history.jsonl",
            "file-history",
            "paste-cache",
            "image-cache",
            "uploads",
            "transcripts",
            "todos",
            "debug",
        ];
        closed.extend(OF_ALL_PROJECTS.map(|name| claude.join(name)));
    }
    // The app keeps its page there, and an older one kept in it what the user had typed.
    if let Some(home) = crate::config::user_home_dir() {
        closed.push(home.join("Library/WebKit"));
    }
    // Output of commands that ran in the real folder. Claude makes the folder around it anew, so
    // only this part can be closed.
    #[cfg(unix)]
    for real in &found.closed {
        // SAFETY: this only asks who the user is.
        let user = unsafe { libc::getuid() };
        closed.push(format!("/private/tmp/claude-{user}/{}", claude_name(real)).into());
    }
    (closed, open)
}

fn claude_dir() -> Option<PathBuf> {
    let set = std::env::var_os("CLAUDE_CONFIG_DIR").filter(|dir| !dir.is_empty());
    set.map(PathBuf::from)
        .or_else(|| Some(crate::config::user_home_dir()?.join(".claude")))
}

/// The name that Claude Code gives the folder with the records of a project.
fn claude_name(project: &Path) -> String {
    let real = crate::private_workspace::resolve(project);
    let real = real.unwrap_or_else(|_| project.to_owned());
    // JavaScript counts a letter outside of the first plane as two.
    let units = real.to_string_lossy().encode_utf16().collect::<Vec<_>>();
    let letter = |unit: &u16| u8::try_from(*unit).ok().filter(u8::is_ascii_alphanumeric);
    units
        .iter()
        .map(|unit| letter(unit).map_or('-', char::from))
        .collect()
}

/// Whether this thread works for a session with private folders.
pub(crate) fn is_private() -> bool {
    !global_sandbox().private.is_empty()
}

/// Whether a run belongs to a private session. Nothing of it may reach another session. When
/// nobody can say, it counts as one.
pub(crate) fn is_private_run(data_dir: Option<&Path>, project_root: &Path) -> bool {
    !matches!(find(data_dir, project_root), Ok(None))
}

/// Refuses work on a private session that the user does not follow in its chat.
pub(crate) fn check_side_job(data_dir: &Path, folder: &Path, what: &str) -> Result<(), String> {
    match find(Some(data_dir), folder) {
        Ok(None) => Ok(()),
        Ok(Some(_)) => Err(only_the_user(what)),
        Err(why) => Err(why.to_string()),
    }
}

/// Refuses to give a private session another agent.
pub(crate) fn check_switch(
    data_dir: Option<&Path>,
    folder: &Path,
    provider: ProviderId,
) -> Result<(), EngineError> {
    match find(data_dir, folder).map_err(refused)? {
        Some(_) => check_provider(provider),
        None => Ok(()),
    }
}

/// In front of every agent, on whatever way it was asked.
pub(crate) fn check_agent(provider: ProviderId, folder: &Path) -> Result<(), AdapterError> {
    let failed = |why: String| AdapterError::ExecutionFailed(why);
    if is_closed(folder).map_err(|err| failed(err.to_string()))? {
        check_provider(provider).map_err(|err| failed(err.to_string()))?;
    }
    Ok(())
}

/// In front of every program that has a folder to work in.
pub(crate) fn check_program(cmd: &Command) -> io::Result<()> {
    cmd.get_current_dir().map_or(Ok(()), check_folder)
}

/// In front of Git, which takes settings and repositories from the folders around as well.
pub(crate) fn check_folder(folder: &Path) -> io::Result<()> {
    is_closed(folder).map(drop)
}

/// Whether `folder` belongs to a private session. An error when this thread has not closed the real
/// files of that session.
fn is_closed(folder: &Path) -> io::Result<bool> {
    let data_dir = crate::tools::current_run_context().map(|ctx| ctx.data_dir);
    let found = find(data_dir.as_deref(), folder).map_err(io::Error::other)?;
    let Some(found) = found else {
        return Ok(false);
    };
    let private = global_sandbox().private;
    if found.closed.iter().all(|folder| private.holds(folder)) {
        return Ok(true);
    }
    Err(io::Error::other(
        "This folder belongs to a private session, and its real files are not closed here. Nothing was started.",
    ))
}

/// What the agent of a private session is told. The files of roles and the instructions of other
/// folders can have real names in them, so only those of the copy come along.
pub(crate) fn instructions(work: &Path, role: &str) -> String {
    let part = match crate::role_id_for_name(role).as_str() {
        "scout" => "- You only read here: change no files. Answer with what you found, or with a plan.\n",
        "watchdog" => "- You review the work of another agent. Look for mistakes yourself, and change no files.\n",
        _ => "",
    };
    let mut out = format!(
        "You work for the user in Dingo, in a private session.\n\
         - This folder is a masked copy. Codes such as `Kişi_014` or `Firma_07` stand for real names, and some numbers were changed. The real files are closed for you.\n\
         - Keep each code exactly as it is, also in the files you write: Dingo puts the real names back for the user. Do not guess who is behind a code, and do not look for the real files.\n\
         - Put what you make into this folder. It is no Git repository and needs none.\n\
         - You have no other sessions, no memory and no subagents here.\n\
         {part}\
         - Always answer in the language of the user.\n"
    );
    if let Some(own) = crate::config::load_context_inside(work) {
        out.push_str("\nInstructions in this folder:\n");
        out.push_str(&own);
    }
    out
}

/// `text` without its marks for pictures, and whether there were any. They name files of the user.
pub(crate) fn without_pictures(text: &str) -> (String, bool) {
    const MARK: &str = "[image: ";
    let mut parts = text.split(MARK);
    let mut out = parts.next().unwrap_or_default().to_owned();
    let mut has_any = false;
    for part in parts {
        match part.split_once(']') {
            Some((_, after)) => {
                has_any = true;
                out.push_str(after);
            }
            None => {
                out.push_str(MARK);
                out.push_str(part);
            }
        }
    }
    (out, has_any)
}

#[cfg(all(test, target_os = "macos"))]
pub(crate) mod tests;
