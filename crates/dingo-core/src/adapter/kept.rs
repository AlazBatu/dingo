//! CLIs that stay open between the messages of a session, as they do in a terminal. A dev server or
//! another command that an agent left running goes on, a turn that the CLI begins by itself when
//! such work ends is shown, and the next message needs no new start.
use super::live::Dialog;
use super::{AdapterError, ProviderId};
use crate::process::{ChildProcessGroupGuard, DEFAULT_KILL_GRACE};
use crate::providers::modes::Mode;
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{channel, Receiver, TryRecvError};
use std::sync::{Arc, Mutex, MutexGuard, Once, OnceLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// How long a CLI without work stays open for the next message, and how many do.
const IDLE: Duration = Duration::from_secs(10 * 60);
const MAX_IDLE: usize = 4;

const BACKGROUND_FILE: &str = "background.json";

/// The text of the message that starts a turn which the CLI has begun by itself.
pub(crate) const BY_ITSELF: &str = "[background work] The agent goes on after its background work.";

/// For a CLI that is no longer the one that went on by itself.
pub(super) const WORK_IS_GONE: &str =
    "Your work in the background has ended, or was ended with Dingo. Go on, or say how it stands.";

/// What `prompt` says besides [`BY_ITSELF`]. `None` when nothing but that woke the session.
pub(super) fn message_beside(prompt: &str) -> Option<String> {
    use crate::engine::{ALPHA_DELEGATE_ONLY_LOCK, NOTICE_HEAD, TURN_CONTEXT};
    if !prompt.contains(BY_ITSELF) {
        return Some(prompt.to_owned());
    }
    let rest = prompt.replace(BY_ITSELF, "");
    let (open, close) = TURN_CONTEXT;
    let said = match (rest.split_once(open), rest.split_once(close)) {
        (Some((before, _)), Some((_, after))) => format!("{before}\n{after}"),
        _ => rest.clone(),
    };
    said.lines()
        .map(str::trim)
        .any(|line| {
            !line.is_empty() && line != ALPHA_DELEGATE_ONLY_LOCK && !line.starts_with(NOTICE_HEAD)
        })
        .then(|| rest.trim().to_owned())
}

/// A running CLI and what it writes.
pub(super) struct Process {
    pub guard: ChildProcessGroupGuard,
    pub pid: u32,
    pub lines: Receiver<std::io::Result<String>>,
    stderr: Arc<Mutex<Vec<u8>>>,
    errors: Option<JoinHandle<()>>,
    pub active_ms: Arc<AtomicU64>,
    /// When the agent made its first call. Older programs belong to the CLI, such as its MCP
    /// servers.
    pub first_call: Option<Instant>,
    /// What was started since then and still runs. All of it ends with the CLI.
    left: HashMap<u32, Left>,
    pub cwd: PathBuf,
    run_id: Option<String>,
    _listed: Option<crate::orphans::Listed>,
}

/// A program that the CLI or its agent left running.
struct Left {
    /// A later program may get the number.
    started: String,
    /// The CLI started it for itself, so nobody waits for it.
    is_watcher: bool,
    /// The next daemon ends it when this one cannot.
    _listed: crate::orphans::Listed,
}

impl Process {
    pub(super) fn watch(
        mut guard: ChildProcessGroupGuard,
        cwd: PathBuf,
    ) -> Result<Self, AdapterError> {
        const MAX_STDERR_BYTES: usize = 256 * 1024;
        let pid = guard.id().unwrap_or(0);
        let missing = || AdapterError::Io(std::io::Error::other("the CLI has no output"));
        let child = guard.child_mut().ok_or_else(missing)?;
        let stdout = child.stdout.take().ok_or_else(missing)?;
        let mut stderr_pipe = child.stderr.take().ok_or_else(missing)?;
        let active_ms = Arc::new(AtomicU64::new(crate::clock::awake_ms()));
        let (send, lines) = channel();
        let active = Arc::clone(&active_ms);
        std::thread::spawn(move || {
            let mut reader = BufReader::new(stdout);
            let mut raw = Vec::new();
            loop {
                raw.clear();
                let line = match reader.read_until(b'\n', &mut raw) {
                    Ok(0) => break,
                    Ok(_) => Ok(String::from_utf8_lossy(&raw).into_owned()),
                    Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(err) => Err(err),
                };
                active.store(crate::clock::awake_ms(), Ordering::Relaxed);
                let failed = line.is_err();
                if send.send(line).is_err() || failed {
                    break;
                }
            }
        });
        let stderr = Arc::new(Mutex::new(Vec::new()));
        let (kept, active) = (Arc::clone(&stderr), Arc::clone(&active_ms));
        let errors = std::thread::spawn(move || {
            let mut chunk = [0u8; 4096];
            loop {
                match stderr_pipe.read(&mut chunk) {
                    Ok(0) => break,
                    Ok(n) => {
                        active.store(crate::clock::awake_ms(), Ordering::Relaxed);
                        let mut kept = kept.lock().unwrap_or_else(|p| p.into_inner());
                        kept.extend_from_slice(&chunk[..n]);
                        // The last words say why it ended.
                        let extra = kept.len().saturating_sub(MAX_STDERR_BYTES);
                        kept.drain(..extra);
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                }
            }
        });
        let context = crate::tools::current_run_context();
        let listed = context
            .as_ref()
            .map(|ctx| crate::orphans::list(&ctx.data_dir, pid));
        Ok(Self {
            guard: guard.with_grace(DEFAULT_KILL_GRACE),
            pid,
            lines,
            stderr,
            errors: Some(errors),
            active_ms,
            first_call: None,
            left: HashMap::new(),
            cwd,
            run_id: context.map(|ctx| ctx.run_id),
            _listed: listed,
        })
    }

    /// How the CLI ended. `None` when it has only closed its output and goes on.
    pub(super) fn status_at_the_end(&mut self) -> Option<std::process::ExitStatus> {
        let deadline = Instant::now() + DEFAULT_KILL_GRACE;
        loop {
            match self.guard.try_wait() {
                Ok(None) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                status => return status.ok().flatten(),
            }
        }
    }

    /// What the CLI wrote to stderr last, once it has ended.
    pub(super) fn stderr_text(&mut self) -> String {
        if let Some(errors) = self.errors.take() {
            let _ = errors.join();
        }
        let bytes = self.stderr.lock().unwrap_or_else(|p| p.into_inner());
        String::from_utf8_lossy(&bytes).into_owned()
    }

    /// Whether something that the agent started still runs.
    fn has_work(&mut self, data_dir: &Path) -> bool {
        if let Some(first_call) = self.first_call {
            // `ps` counts in seconds.
            let newest = first_call.elapsed() + Duration::from_secs(1);
            for found in programs_of(self.pid, self.run_id.as_deref()) {
                if found.age > newest {
                    continue;
                }
                let left = self.left.entry(found.pid).or_insert_with(|| Left {
                    started: crate::process::started_at(found.pid),
                    is_watcher: false,
                    _listed: crate::orphans::list(data_dir, found.pid),
                });
                // For a moment a new program still has the name of the one that started it.
                left.is_watcher |= found.is_watcher;
            }
        }
        self.left.retain(|pid, left| {
            !left.started.is_empty() && crate::process::started_at(*pid) == left.started
        });
        self.left.values().any(|left| !left.is_watcher)
    }

    /// Ends the CLI and what the agent started with it, also what has left its process group.
    fn end(&mut self, data_dir: &Path) {
        self.has_work(data_dir);
        self.guard.terminate_and_wait();
        self.has_work(data_dir);
        for pid in self.left.keys() {
            crate::process::kill_process(*pid);
        }
    }
}

/// Whether `command` watches files for Claude Code. After the first command of its agent it starts
/// `sh -c '<script>' sh git … fsmonitor--daemon run`, and the script has a second shell that ends
/// the watcher when Claude Code has gone. All three run until then.
fn watches_for_the_cli(command: &str) -> bool {
    const SCRIPT: &str = r#" -c exec 3<&0; "$@" & watcher=$!; "#;
    let is = |word: &str, name: &str| !word.contains(' ') && word.rsplit('/').next() == Some(name);
    let Some((shell, rest)) = command.split_once(SCRIPT) else {
        return false;
    };
    let git = rest
        .split_once(" sh ")
        .and_then(|(_, program)| program.split_once(" fsmonitor--daemon run"));
    is(shell, "sh") && git.is_some_and(|(git, _)| git.split(' ').any(|word| is(word, "git")))
}

struct Found {
    pid: u32,
    age: Duration,
    is_watcher: bool,
}

/// Every program that `root` started, itself or through others, with its age. Also one that has
/// detached itself, as with `nohup`, when it tells the session it was started in or shares its
/// process group with one that does. Empty where `ps` is missing.
fn programs_of(root: u32, run_id: Option<&str>) -> Vec<Found> {
    struct Program {
        pid: u32,
        parent: u32,
        group: u32,
        age: Duration,
        /// OpenCode runs its commands below a helper that stays.
        helper: bool,
        is_watcher: bool,
        ours: bool,
    }
    if !cfg!(unix) {
        return Vec::new();
    }
    let mut ps = std::process::Command::new("ps");
    // On macOS `E` adds the environment to the command.
    let all = if cfg!(target_os = "macos") {
        "-axEwwo"
    } else {
        "-axwwo"
    };
    ps.args([all, "pid=,ppid=,pgid=,etime=,stat=,command="]);
    let Ok(output) = crate::process::command_output(ps) else {
        return Vec::new();
    };
    let sign = run_id.map(|id| format!("DINGO_RUN_ID={id}"));
    // Programs of the system hide their environment.
    let noted = run_id.map(|id| crate::sandbox::read_text(job_logs(id).join("detached")));
    let noted = noted.and_then(Result::ok).unwrap_or_default();
    let is_ours = |pid: u32, line: &str| {
        let Some(sign) = &sign else {
            return false;
        };
        if noted.lines().any(|line| line.trim().parse() == Ok(pid)) {
            return true;
        }
        if cfg!(target_os = "linux") {
            let environment = std::fs::read(format!("/proc/{pid}/environ")).unwrap_or_default();
            return environment
                .split(|byte| *byte == 0)
                .any(|entry| entry == sign.as_bytes());
        }
        line.split(' ').any(|word| word == sign)
    };
    let text = String::from_utf8_lossy(&output.stdout);
    let programs: Vec<Program> = text
        .lines()
        .filter_map(|line| {
            let mut parts = line.split_whitespace();
            let pid = parts.next()?.parse().ok()?;
            let parent = parts.next()?.parse().ok()?;
            let group = parts.next()?.parse().ok()?;
            let age = age(parts.next()?)?;
            if parts.next()?.starts_with('Z') {
                return None;
            }
            let words: Vec<&str> = parts.collect();
            let command = words.first().copied().unwrap_or_default();
            // A daemon that a command of the agent started serves everybody.
            let serves =
                command.ends_with("/dingo") && matches!(words.get(1), Some(&("serve" | "web")));
            Some(Program {
                pid,
                parent,
                group,
                age,
                helper: command.contains("/opencode-pty/"),
                is_watcher: watches_for_the_cli(&words.join(" ")),
                ours: !serves && pid != std::process::id() && is_ours(pid, line),
            })
        })
        .collect();
    let mut found: Vec<Found> = Vec::new();
    let detached = |program: &&Program| program.parent == 1 && program.pid != root;
    let groups: Vec<u32> = programs
        .iter()
        .filter(detached)
        .filter(|program| program.ours && program.group != root)
        .map(|program| program.group)
        .collect();
    let apart = programs
        .iter()
        .filter(detached)
        .filter(|program| program.ours || groups.contains(&program.group));
    let as_found = |program: &Program, is_watcher| Found {
        pid: program.pid,
        age: program.age,
        is_watcher,
    };
    // With each program, whether what it starts belongs to a watcher.
    let mut open = vec![(root, false)];
    for program in apart {
        found.push(as_found(program, program.is_watcher));
        open.push((program.pid, program.is_watcher));
    }
    while let Some((above, watches)) = open.pop() {
        for program in programs.iter().filter(|program| program.parent == above) {
            if !found.iter().any(|known| known.pid == program.pid) {
                let is_watcher = watches || program.is_watcher;
                open.push((program.pid, is_watcher));
                if !program.helper {
                    found.push(as_found(program, is_watcher));
                }
            }
        }
    }
    found
}

/// Reads `[[days-]hours:]minutes:seconds`.
fn age(text: &str) -> Option<Duration> {
    let (days, time) = text.split_once('-').unwrap_or(("0", text));
    let mut seconds: u64 = 0;
    for part in time.split(':') {
        seconds = seconds * 60 + part.parse::<u64>().ok()?;
    }
    Some(Duration::from_secs(
        days.parse::<u64>().ok()? * 86_400 + seconds,
    ))
}

/// What has to live as long as the CLI does.
#[derive(Default)]
pub(super) struct Belongings {
    /// The tools of Dingo that it can call.
    pub tools: Option<crate::session_tools::Registration>,
    pub files: Vec<super::InstructionFile>,
}

struct Kept {
    /// How it was started. A turn that would start it in another way needs a new one.
    key: String,
    cli: ProviderId,
    /// What the agent may do, also when it goes on by itself.
    mode: Mode,
    data_dir: PathBuf,
    /// `None` once a turn has taken it.
    open: Option<Open>,
    since: Instant,
    has_work: bool,
    /// The daemon knows that it began a turn by itself.
    announced: bool,
}

impl Drop for Kept {
    fn drop(&mut self) {
        if let Some((process, dialog, _)) = &mut self.open {
            dialog.close();
            process.end(&self.data_dir);
        }
    }
}

fn all() -> MutexGuard<'static, HashMap<String, Kept>> {
    static KEPT: OnceLock<Mutex<HashMap<String, Kept>>> = OnceLock::new();
    KEPT.get_or_init(Mutex::default)
        .lock()
        .unwrap_or_else(|p| p.into_inner())
}

pub(super) type Open = (Process, Box<dyn Dialog + Send>, Belongings);

/// The CLI this session left open, when it still runs, was started the way `key` says and has the
/// conversation that goes on. After an undo or a summary there is none.
pub(super) fn take(run_id: &str, key: &str, conversation: Option<&str>) -> Option<Open> {
    let mut kept = all().remove(run_id)?;
    let (process, dialog, _) = kept.open.as_mut()?;
    let ended = !matches!(process.guard.try_wait(), Ok(None));
    let another = conversation.is_none() || dialog.session() != conversation;
    if ended || another || kept.key != key {
        return None;
    }
    kept.open.take()
}

/// What the user allows every agent at most since the daemon runs, when they changed it.
static LIMIT: Mutex<Mode> = Mutex::new(Mode::Full);

/// Agents that went on with more rights than this end.
pub(crate) fn limit_to(mode: Mode) {
    *LIMIT.lock().unwrap_or_else(|p| p.into_inner()) = mode;
    end_who_may_do_more();
}

fn end_who_may_do_more() {
    let limit = *LIMIT.lock().unwrap_or_else(|p| p.into_inner());
    if limit == Mode::Plan {
        end_jobs(|_, _| true);
    }
    let mut kept = all();
    let ids: Vec<String> = kept
        .iter()
        .filter(|(_, one)| {
            let chosen = crate::providers::modes::chosen(&one.data_dir, one.cli);
            one.mode > chosen.map_or(limit, |chosen| chosen.min(limit))
        })
        .map(|(id, _)| id.clone())
        .collect();
    let ended: Vec<Kept> = ids.iter().filter_map(|id| kept.remove(id)).collect();
    drop(kept);
    drop(ended);
}

pub(super) fn put(
    run_id: &str,
    data_dir: &Path,
    key: String,
    (cli, mode): (ProviderId, Mode),
    mut open: Open,
) {
    let has_work = open.1.has_work() || open.0.has_work(data_dir);
    let kept = Kept {
        key,
        cli,
        mode,
        data_dir: data_dir.to_path_buf(),
        open: Some(open),
        since: Instant::now(),
        has_work,
        announced: false,
    };
    let before = all().insert(run_id.to_owned(), kept);
    drop(before);
    watch();
}

fn watch() {
    static WATCH: Once = Once::new();
    WATCH.call_once(|| {
        std::thread::spawn(|| loop {
            std::thread::sleep(Duration::from_millis(500));
            look_after_jobs();
            end_who_may_do_more();
            look_after_all(IDLE);
            tell_who_works();
        });
    });
}

/// A command that an agent led by Dingo itself left running.
struct Job {
    data_dir: PathBuf,
    cwd: PathBuf,
    command: String,
    log: PathBuf,
    /// The command can put a link in place of its log, and another thread reads that.
    private: crate::sandbox::PrivateFolders,
    guard: ChildProcessGroupGuard,
    _listed: crate::orphans::Listed,
}

fn jobs() -> MutexGuard<'static, HashMap<String, Vec<Job>>> {
    static JOBS: OnceLock<Mutex<HashMap<String, Vec<Job>>>> = OnceLock::new();
    JOBS.get_or_init(Mutex::default)
        .lock()
        .unwrap_or_else(|p| p.into_inner())
}

/// Where the background commands of a session write, and where `nohup` is noted.
pub(crate) fn job_logs(run_id: &str) -> PathBuf {
    std::env::temp_dir().join("dingo-jobs").join(run_id)
}

/// The log of a background command of this session under `path`, which lies outside its project.
pub(crate) fn own_log(run_id: &str, path: &str) -> Option<PathBuf> {
    let folder = std::fs::canonicalize(job_logs(run_id)).ok()?;
    let log = std::fs::canonicalize(path).ok()?;
    (log.parent() == Some(folder.as_path())).then_some(log)
}

pub(crate) fn forget_logs(run_id: &str) {
    let _ = std::fs::remove_dir_all(job_logs(run_id));
}

/// Starts `cmd` and leaves it running for the session. Returns what the agent has to know.
pub(crate) fn run_in_background(
    ctx: &crate::tools::ToolRunContext,
    mut cmd: std::process::Command,
    command: &str,
    cwd: &Path,
) -> Result<String, String> {
    let failed = |err: std::io::Error| format!("cannot start the command: {err}");
    let folder = job_logs(&ctx.run_id);
    std::fs::create_dir_all(&folder).map_err(failed)?;
    let log = folder.join(format!("{}.log", uuid::Uuid::new_v4()));
    let out = std::fs::File::create(&log).map_err(failed)?;
    let errors = out.try_clone().map_err(failed)?;
    crate::process::configure_process_group(&mut cmd);
    let nothing = std::process::Stdio::null();
    let child = crate::process::spawn_command(cmd, nothing, out.into(), errors.into());
    let guard = ChildProcessGroupGuard::try_new(child.map_err(failed)?).map_err(failed)?;
    let pid = guard.id().unwrap_or(0);
    let job = Job {
        data_dir: ctx.data_dir.clone(),
        cwd: cwd.to_path_buf(),
        command: command.to_owned(),
        log: log.clone(),
        private: crate::sandbox::global_sandbox().private,
        guard: guard.with_grace(DEFAULT_KILL_GRACE),
        _listed: crate::orphans::list(&ctx.data_dir, pid),
    };
    jobs().entry(ctx.run_id.clone()).or_default().push(job);
    watch();
    Ok(format!(
        "It runs in the background as process {pid} and writes to {}. Read that file when you need its output. You are told when it ends.",
        log.display()
    ))
}

/// Tells each session about its commands that have ended.
fn look_after_jobs() {
    let mut ended = Vec::new();
    let mut all = jobs();
    for (run_id, list) in &mut *all {
        let mut at = 0;
        while at < list.len() {
            match list[at].guard.try_wait() {
                Ok(None) => at += 1,
                status => {
                    let code = status.ok().flatten().and_then(|status| status.code());
                    ended.push((run_id.clone(), list.remove(at), code));
                }
            }
        }
    }
    all.retain(|_, list| !list.is_empty());
    drop(all);
    for (run_id, job, code) in ended {
        let output = job.private.read(&job.log).unwrap_or_default();
        let output =
            String::from_utf8_lossy(&output[output.len().saturating_sub(2000)..]).into_owned();
        let how = code.map_or("was stopped".to_owned(), |code| {
            format!("ended with exit code {code}")
        });
        let body = format!(
            "Your background command `{}` {how}. The end of its output:\n{}",
            job.command,
            crate::security::redact_secrets(output.trim())
        );
        let told = crate::inbox::enqueue_message_with_status(
            &job.data_dir,
            &run_id,
            &format!("job-{}", uuid::Uuid::new_v4()),
            crate::inbox::DeliveryLane::Steer,
            &body,
            true,
            crate::clock::now_ms(),
        );
        if let (Ok(_), Some(wake)) = (told, WAKE.get()) {
            wake(&run_id);
        }
    }
}

/// Ends the commands that `ends` picks, by session and command.
fn end_jobs(ends: impl Fn(&str, &Job) -> bool) -> bool {
    let mut ended = Vec::new();
    let mut all = jobs();
    for (run_id, list) in &mut *all {
        let (gone, rest) = std::mem::take(list)
            .into_iter()
            .partition(|job| ends(run_id, job));
        *list = rest;
        ended.extend::<Vec<Job>>(gone);
    }
    all.retain(|_, list| !list.is_empty());
    drop(all);
    // Ending one can take a moment.
    !ended.is_empty()
}

/// The sessions whose agent left something running, for other processes of Dingo.
pub fn working_in_the_background(data_dir: &Path) -> Vec<String> {
    crate::sandbox::read_text(data_dir.join(BACKGROUND_FILE))
        .ok()
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or_default()
}

/// A new daemon has ended what the last one left running.
pub(crate) fn nobody_works(data_dir: &Path) {
    let _ = std::fs::remove_file(data_dir.join(BACKGROUND_FILE));
}

fn tell_who_works() {
    static TOLD: Mutex<Option<(PathBuf, Vec<String>)>> = Mutex::new(None);
    let kept = all();
    let mut ids: Vec<String> = Vec::new();
    let mut of_jobs = None;
    for (id, list) in &*jobs() {
        ids.push(id.clone());
        of_jobs = list.first().map(|job| job.data_dir.clone()).or(of_jobs);
    }
    let of_kept = kept.values().next().map(|one| one.data_dir.clone());
    let Some(data_dir) = of_kept.or(of_jobs) else {
        drop(kept);
        if let Some((data_dir, ids)) = TOLD.lock().unwrap_or_else(|p| p.into_inner()).take() {
            if !ids.is_empty() {
                let _ = std::fs::remove_file(data_dir.join(BACKGROUND_FILE));
            }
        }
        return;
    };
    ids.extend(
        kept.iter()
            .filter(|(_, one)| one.has_work)
            .map(|(id, _)| id.clone()),
    );
    drop(kept);
    ids.sort();
    ids.dedup();
    let mut told = TOLD.lock().unwrap_or_else(|p| p.into_inner());
    let news = Some((data_dir.clone(), ids.clone()));
    if *told != news {
        let raw = serde_json::to_vec(&ids).unwrap_or_default();
        let _ = crate::trust::write_atomic(&data_dir.join(BACKGROUND_FILE), &raw);
        *told = news;
    }
}

type Wake = Box<dyn Fn(&str) + Send + Sync>;

static WAKE: OnceLock<Wake> = OnceLock::new();

/// Says how to start the turn of a session whose agent went on by itself.
pub(crate) fn wake_with(wake: impl Fn(&str) + Send + Sync + 'static) {
    let _ = WAKE.set(Box::new(wake));
}

/// Ends the CLIs without work that nobody has needed for longer than `idle_limit`, or that are too many.
fn look_after_all(idle_limit: Duration) {
    let mut ended = Vec::new();
    let mut began = Vec::new();
    let mut kept = all();
    let mut idle: Vec<(Instant, String)> = Vec::new();
    for (run_id, one) in &mut *kept {
        let Some((process, dialog, _)) = &mut one.open else {
            continue;
        };
        loop {
            match process.lines.try_recv() {
                Ok(Ok(line)) => dialog.between(line),
                Err(TryRecvError::Empty) => break,
                Ok(Err(_)) | Err(TryRecvError::Disconnected) => {
                    ended.push(run_id.clone());
                    break;
                }
            }
        }
        if dialog.began_by_itself() && !one.announced {
            let id = format!("by-itself-{}", uuid::Uuid::new_v4());
            let lane = crate::inbox::DeliveryLane::Steer;
            let now = crate::clock::now_ms();
            one.announced = crate::inbox::enqueue_message_with_status(
                &one.data_dir,
                run_id,
                &id,
                lane,
                BY_ITSELF,
                true,
                now,
            )
            .is_ok();
            began.push(run_id.clone());
        }
        let waits = dialog.began_by_itself();
        if one.has_work && !waits && one.since.elapsed().as_secs() % 5 == 0 {
            one.has_work = dialog.has_work() || process.has_work(&one.data_dir);
            if !one.has_work {
                one.since = Instant::now();
            }
        }
        if !one.has_work && !waits {
            idle.push((one.since, run_id.clone()));
        }
    }
    idle.sort_by_key(|(since, _)| std::cmp::Reverse(*since));
    let too_many = idle.iter().skip(MAX_IDLE);
    let too_old = idle
        .iter()
        .filter(|(since, _)| since.elapsed() > idle_limit);
    ended.extend(too_many.chain(too_old).map(|(_, id)| id.clone()));
    let ended: Vec<Kept> = ended.iter().filter_map(|id| kept.remove(id)).collect();
    drop(kept);
    // Ending one can take a moment.
    drop(ended);
    if let Some(wake) = WAKE.get() {
        began.iter().for_each(|run_id| wake(run_id));
    }
}

/// Ends the CLI of a session, with everything it left running.
pub fn end(run_id: &str) -> bool {
    let kept = all().remove(run_id);
    end_jobs(|id, _| id == run_id) || kept.is_some()
}

/// Ends what an agent left running when its turn was over, so that its files are complete. A CLI
/// that only waits for the next message stays.
pub(crate) fn end_work(run_id: &str) {
    end_jobs(|id, _| id == run_id);
    let mut all = all();
    let has_work = all.get(run_id).is_some_and(|kept| kept.has_work);
    let ended = has_work.then(|| all.remove(run_id));
    drop(all);
    // Ending it can take a moment.
    drop(ended);
}

/// Ends every CLI that works in `folder`, before the folder goes away or its files move.
pub(crate) fn end_in(folder: &Path) {
    let folder = std::fs::canonicalize(folder).unwrap_or_else(|_| folder.to_path_buf());
    end_jobs(|_, job| std::fs::canonicalize(&job.cwd).map_or(true, |cwd| cwd.starts_with(&folder)));
    let mut kept = all();
    let ids: Vec<String> = kept
        .iter()
        .filter(|(_, one)| {
            let cwd = one
                .open
                .as_ref()
                .map(|open| std::fs::canonicalize(&open.0.cwd));
            cwd.is_some_and(|cwd| cwd.map_or(true, |cwd| cwd.starts_with(&folder)))
        })
        .map(|(id, _)| id.clone())
        .collect();
    let ended: Vec<Kept> = ids.iter().filter_map(|id| kept.remove(id)).collect();
    drop(kept);
    drop(ended);
}

pub(crate) fn end_all() {
    let kept = std::mem::take(&mut *all());
    drop(kept);
    end_jobs(|_, _| true);
}

#[cfg(all(test, unix))]
mod tests {
    use super::super::{live, AgentEvent};
    use super::*;
    use std::process::{Command, Stdio};
    use std::sync::atomic::AtomicBool;

    /// The words with which Claude Code 2.1 starts its watcher.
    const SCRIPT: &str = r#"exec 3<&0; "$@" & watcher=$!; (read -r _ <&3; kill 0) & stopper=$!; wait $watcher; kill $stopper"#;

    struct Silent;

    impl live::Dialog for Silent {
        fn open(&mut self, _: live::Input) -> Result<(), AdapterError> {
            Ok(())
        }
        fn ask(&mut self, _: live::Ask) {}
        fn session(&self) -> Option<&str> {
            None
        }
        fn close(&mut self) {}
        fn receive(
            &mut self,
            _: &str,
            _: &AtomicBool,
            _: &mut dyn FnMut(AgentEvent),
        ) -> Result<bool, AdapterError> {
            Ok(true)
        }
    }

    struct Desk {
        dir: PathBuf,
        ids: Vec<String>,
    }

    impl Desk {
        /// A CLI that has a watcher as Claude Code does, in its own process group and with a pipe
        /// that closes with the CLI. `starts` is what its agent left running.
        fn cli(&mut self, starts: &str) -> (String, u32) {
            let id = format!("kept-{}", uuid::Uuid::new_v4());
            let program = format!(
                "mkfifo '{id}'; set -m; /bin/sh -c '{SCRIPT}' sh '{git}' -C /tmp fsmonitor--daemon run <'{id}' >/dev/null 2>&1 &\n\
                 exec 4>'{id}'; {starts}\nexec cat",
                git = self.dir.join("git").display(),
            );
            let mut cmd = Command::new("/bin/bash");
            cmd.args(["-c", &program]).current_dir(&self.dir);
            crate::process::configure_process_group(&mut cmd);
            cmd.stdin(Stdio::piped());
            cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
            let guard = ChildProcessGroupGuard::try_new(cmd.spawn().unwrap()).unwrap();
            let mut process = Process::watch(guard, self.dir.clone()).unwrap();
            process.first_call = Some(Instant::now());
            let pid = process.pid;
            let deadline = Instant::now() + Duration::from_secs(10);
            // The shell, the stand-in for git, and the shell that waits for the end of the pipe.
            while started_by(pid).len() < 3 {
                assert!(Instant::now() < deadline, "the watcher did not start");
                std::thread::sleep(Duration::from_millis(50));
            }
            let who = (ProviderId::CLAUDE, Mode::Plan);
            let open: Open = (process, Box::new(Silent), Belongings::default());
            put(&id, &self.dir, String::new(), who, open);
            self.ids.push(id.clone());
            (id, pid)
        }
    }

    impl Drop for Desk {
        fn drop(&mut self) {
            for id in &self.ids {
                end(id);
            }
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    fn started_by(pid: u32) -> Vec<u32> {
        let programs = programs_of(pid, None).into_iter();
        programs.map(|found| found.pid).collect()
    }

    fn is_open(id: &str) -> bool {
        all().contains_key(id)
    }

    #[test]
    fn a_cli_with_only_its_own_watcher_is_idle_and_one_with_work_is_not() {
        let dir = std::env::temp_dir().join(format!("dingo-kept-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let git = dir.join("git");
        std::fs::write(&git, "#!/bin/sh\nwhile :; do sleep 1; done\n").unwrap();
        let mode = std::os::unix::fs::PermissionsExt::from_mode(0o755);
        std::fs::set_permissions(&git, mode).unwrap();
        let mut desk = Desk {
            dir,
            ids: Vec::new(),
        };
        // A dev server, and a watcher that the agent itself started.
        let (server, _) = desk.cli("sleep 300 &");
        let (own_git, _) = desk.cli("./git fsmonitor--daemon run &");
        let idle: Vec<_> = (0..=MAX_IDLE).map(|_| desk.cli("")).collect();
        let left: Vec<Vec<u32>> = idle.iter().map(|(_, pid)| started_by(*pid)).collect();
        assert!(left.iter().all(|pids| pids.len() >= 3), "{left:?}");

        // One is too many: the one that has waited longest.
        look_after_all(IDLE);
        let open = |ids: &[(String, u32)]| ids.iter().filter(|(id, _)| is_open(id)).count();
        assert!(!is_open(&idle[0].0));
        assert_eq!(open(&idle), MAX_IDLE);
        // The rest have waited long enough.
        look_after_all(Duration::ZERO);
        assert_eq!(open(&idle), 0);
        assert!(is_open(&server) && is_open(&own_git));

        for pid in left.iter().flatten() {
            assert!(!crate::process::is_process_working(*pid), "{pid} stays");
        }
    }

    #[test]
    fn only_the_watcher_of_the_cli_is_no_work() {
        let git = "/usr/bin/git --git-dir=/private/tmp/claude-501/bash-edit-diff/a b/.git";
        let watcher = format!("/bin/sh -c {SCRIPT} sh {git} fsmonitor--daemon run");
        assert!(watches_for_the_cli(&watcher));
        assert!(watches_for_the_cli(&format!("{watcher} HOME=/Users/me")));
        for work in [
            "/usr/bin/git fsmonitor--daemon run --detach".to_owned(),
            "sh -c git fsmonitor--daemon run".to_owned(),
            "/bin/sh -c npm run dev & watcher=$!; wait $watcher".to_owned(),
            format!("/bin/sh -c {SCRIPT} sh npm run dev"),
            format!("/bin/sh -c {SCRIPT} sh node server.js --with fsmonitor--daemon run"),
            format!("node run.js {watcher}"),
        ] {
            assert!(!watches_for_the_cli(&work), "{work}");
        }
    }
}
