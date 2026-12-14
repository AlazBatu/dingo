//! Shared subprocess management: process groups, wall/idle timeouts,
//! cancellation, bounded head+tail output capture, and PID liveness checks.

use std::io::{self, Read};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Default grace period between SIGTERM and SIGKILL when terminating a process group.
pub const DEFAULT_KILL_GRACE: Duration = Duration::from_millis(500);

/// Default maximum time to wait when joining output reader threads after process exit/kill.
pub const DEFAULT_READER_JOIN_TIMEOUT: Duration = Duration::from_secs(2);

/// Result of running a captured command with wall-clock/idle timeout and cancellation support.
#[derive(Debug, Clone)]
pub struct CommandOutput {
    pub exit_code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
    pub timed_out: bool,
    pub idle_timed_out: bool,
    pub cancelled: bool,
    pub stdout_truncated: bool,
    pub stderr_truncated: bool,
    pub duration: Duration,
}

impl CommandOutput {
    pub fn success(&self) -> bool {
        !self.timed_out && !self.idle_timed_out && !self.cancelled && self.exit_code == Some(0)
    }
}

/// Options controlling `run_command_capture`.
#[derive(Debug, Clone)]
pub struct RunCommandOptions {
    pub wall_timeout: Option<Duration>,
    pub idle_timeout: Option<Duration>,
    pub max_output_bytes: usize,
    pub kill_grace: Duration,
    pub reader_join_timeout: Duration,
}

impl Default for RunCommandOptions {
    fn default() -> Self {
        Self {
            wall_timeout: Some(Duration::from_secs(120)),
            idle_timeout: None,
            max_output_bytes: 64 * 1024,
            kill_grace: DEFAULT_KILL_GRACE,
            reader_join_timeout: DEFAULT_READER_JOIN_TIMEOUT,
        }
    }
}

/// Configures a `Command` so that on Unix it starts in its own process group (`setpgid(0, 0)`).
/// This guarantees that grandchildren spawned by shells/CLIs can be terminated together.
pub fn configure_process_group(cmd: &mut Command) {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // SAFETY: `setpgid(0, 0)` is async-signal-safe and sets the child's PGID to its own PID.
        unsafe {
            cmd.pre_exec(|| {
                if libc::setpgid(0, 0) != 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }
    #[cfg(not(unix))]
    {
        let _ = cmd;
    }
}

/// Sends SIGTERM to the entire process group (`-pid`), waits up to `grace`, then escalates to SIGKILL.
pub fn terminate_process_group(pid: u32, grace: Duration) {
    #[cfg(unix)]
    {
        let pgid = -(pid as libc::pid_t);
        let raw_pid = pid as libc::pid_t;
        // SAFETY: sending signals to a known process group and pid.
        unsafe {
            libc::kill(pgid, libc::SIGTERM);
            libc::kill(raw_pid, libc::SIGTERM);
        }
        let deadline = Instant::now() + grace;
        while Instant::now() < deadline {
            if !is_process_group_alive(pid) {
                return;
            }
            thread::sleep(Duration::from_millis(25));
        }
        // SAFETY: escalating to SIGKILL on the process group and pid after grace elapsed.
        unsafe {
            libc::kill(pgid, libc::SIGKILL);
            libc::kill(raw_pid, libc::SIGKILL);
        }
    }
    #[cfg(not(unix))]
    {
        let _ = (pid, grace);
    }
}

/// Sends SIGKILL immediately to the entire process group (`-pid`) and pid.
pub fn kill_process_group_immediate(pid: u32) {
    #[cfg(unix)]
    {
        let pgid = -(pid as libc::pid_t);
        let raw_pid = pid as libc::pid_t;
        // SAFETY: sending SIGKILL to process group and pid.
        unsafe {
            libc::kill(pgid, libc::SIGKILL);
            libc::kill(raw_pid, libc::SIGKILL);
        }
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
    }
}

/// Checks whether a specific PID is still alive (exists and is not a reaped process).
pub fn is_process_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    #[cfg(unix)]
    {
        // SAFETY: `kill(pid, 0)` performs existence/permission check without sending a signal.
        let rc = unsafe { libc::kill(pid as libc::pid_t, 0) };
        if rc == 0 {
            return true;
        }
        matches!(
            io::Error::last_os_error().raw_os_error(),
            Some(code) if code == libc::EPERM
        )
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
        true
    }
}

#[cfg(unix)]
fn is_process_group_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    let pgid = -(pid as libc::pid_t);
    // SAFETY: `kill(-pid, 0)` checks whether any process remains in the group.
    let rc = unsafe { libc::kill(pgid, 0) };
    if rc == 0 {
        return true;
    }
    matches!(io::Error::last_os_error().raw_os_error(), Some(code) if code == libc::EPERM)
}

/// Guard that ensures a spawned `Child` process group is terminated and reaped on drop
/// if not explicitly waited to completion.
pub struct ChildProcessGroupGuard {
    child: Option<Child>,
    grace: Duration,
}

impl ChildProcessGroupGuard {
    pub fn new(child: Child) -> Self {
        Self {
            child: Some(child),
            grace: DEFAULT_KILL_GRACE,
        }
    }

    pub fn with_grace(mut self, grace: Duration) -> Self {
        self.grace = grace;
        self
    }

    pub fn id(&self) -> Option<u32> {
        self.child.as_ref().map(Child::id)
    }

    pub fn child_mut(&mut self) -> Option<&mut Child> {
        self.child.as_mut()
    }

    pub fn wait(&mut self) -> io::Result<ExitStatus> {
        if let Some(mut child) = self.child.take() {
            child.wait()
        } else {
            Err(io::Error::other("child already consumed"))
        }
    }

    pub fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        if let Some(child) = self.child.as_mut() {
            let status = child.try_wait()?;
            if status.is_some() {
                self.child = None;
            }
            Ok(status)
        } else {
            Ok(None)
        }
    }

    pub fn terminate_and_wait(&mut self) -> Option<ExitStatus> {
        if let Some(mut child) = self.child.take() {
            let pid = child.id();
            terminate_process_group(pid, self.grace);
            let _ = child.kill();
            child.wait().ok()
        } else {
            None
        }
    }
}

impl Drop for ChildProcessGroupGuard {
    fn drop(&mut self) {
        let _ = self.terminate_and_wait();
    }
}

/// Captures a bounded head+tail slice from a reader stream while updating an activity timestamp.
pub struct BoundedStreamResult {
    pub text: String,
    pub truncated: bool,
}

fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn spawn_bounded_reader<R: Read + Send + 'static>(
    mut reader: R,
    max_bytes: usize,
    last_activity_ms: Arc<AtomicU64>,
) -> JoinHandle<BoundedStreamResult> {
    thread::spawn(move || {
        let max_bytes = max_bytes.max(64);
        let head_budget = max_bytes / 2;
        let tail_budget = max_bytes - head_budget;

        let mut head = Vec::with_capacity(head_budget.min(8192));
        let mut tail = Vec::with_capacity(tail_budget.min(8192));
        let mut truncated = false;
        let mut buf = [0u8; 4096];

        loop {
            match reader.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    last_activity_ms.store(now_epoch_ms(), Ordering::Relaxed);
                    let chunk = &buf[..n];
                    if !truncated && head.len() + chunk.len() <= head_budget {
                        head.extend_from_slice(chunk);
                    } else if !truncated {
                        let remaining_head = head_budget.saturating_sub(head.len());
                        head.extend_from_slice(&chunk[..remaining_head]);
                        let overflow = &chunk[remaining_head..];
                        if tail_budget > 0 {
                            if overflow.len() >= tail_budget {
                                tail.clear();
                                tail.extend_from_slice(&overflow[overflow.len() - tail_budget..]);
                                truncated = true;
                            } else {
                                tail.extend_from_slice(overflow);
                                if tail.len() > tail_budget {
                                    let drop_len = tail.len() - tail_budget;
                                    tail.drain(..drop_len);
                                    truncated = true;
                                }
                            }
                        } else {
                            truncated = true;
                        }
                    } else if tail_budget > 0 {
                        if chunk.len() >= tail_budget {
                            tail.clear();
                            tail.extend_from_slice(&chunk[chunk.len() - tail_budget..]);
                        } else {
                            tail.extend_from_slice(chunk);
                            if tail.len() > tail_budget {
                                let drop_len = tail.len() - tail_budget;
                                tail.drain(..drop_len);
                            }
                        }
                    }
                }
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }

        let text = if truncated {
            let head_str = String::from_utf8_lossy(&head);
            let tail_str = String::from_utf8_lossy(&tail);
            format!("{head_str}\n...[output truncated]...\n{tail_str}")
        } else {
            let mut combined = head;
            combined.extend_from_slice(&tail);
            String::from_utf8_lossy(&combined).into_owned()
        };

        BoundedStreamResult { text, truncated }
    })
}

fn join_reader_with_timeout(
    handle: JoinHandle<BoundedStreamResult>,
    timeout: Duration,
) -> BoundedStreamResult {
    let (tx, rx) = std::sync::mpsc::channel();
    thread::spawn(move || {
        let res = handle.join().unwrap_or(BoundedStreamResult {
            text: String::new(),
            truncated: false,
        });
        let _ = tx.send(res);
    });
    rx.recv_timeout(timeout).unwrap_or(BoundedStreamResult {
        text: String::new(),
        truncated: true,
    })
}

/// Runs a `Command` in its own process group with stdin nulled, bounded stdout/stderr capture,
/// wall-clock timeout, optional idle timeout (no output for `idle_timeout`), and cancel support.
pub fn run_command_capture(
    mut cmd: Command,
    options: &RunCommandOptions,
    cancel_flag: Option<&Arc<AtomicBool>>,
) -> io::Result<CommandOutput> {
    let start = Instant::now();
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    configure_process_group(&mut cmd);

    let mut child = cmd.spawn()?;
    let pid = child.id();
    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();

    let last_activity_ms = Arc::new(AtomicU64::new(now_epoch_ms()));
    let stdout_handle = stdout_pipe
        .map(|r| spawn_bounded_reader(r, options.max_output_bytes, Arc::clone(&last_activity_ms)));
    let stderr_handle = stderr_pipe
        .map(|r| spawn_bounded_reader(r, options.max_output_bytes, Arc::clone(&last_activity_ms)));

    let mut guard = ChildProcessGroupGuard::new(child).with_grace(options.kill_grace);
    let exit_status: Option<ExitStatus>;
    let mut timed_out = false;
    let mut idle_timed_out = false;
    let mut cancelled = false;

    loop {
        if let Some(status) = guard.try_wait()? {
            exit_status = Some(status);
            break;
        }
        if let Some(flag) = cancel_flag {
            if flag.load(Ordering::Relaxed) {
                cancelled = true;
                exit_status = guard.terminate_and_wait();
                break;
            }
        }
        if let Some(wall) = options.wall_timeout {
            if start.elapsed() >= wall {
                timed_out = true;
                exit_status = guard.terminate_and_wait();
                break;
            }
        }
        if let Some(idle) = options.idle_timeout {
            let last_ms = last_activity_ms.load(Ordering::Relaxed);
            let elapsed_idle_ms = now_epoch_ms().saturating_sub(last_ms);
            if Duration::from_millis(elapsed_idle_ms) >= idle {
                idle_timed_out = true;
                exit_status = guard.terminate_and_wait();
                break;
            }
        }
        thread::sleep(Duration::from_millis(20));
    }

    // Ensure no orphaned grandchildren remain holding pipes open if the leader exited
    // after timeout/cancel.
    if timed_out || idle_timed_out || cancelled {
        kill_process_group_immediate(pid);
    }

    let stdout_res = stdout_handle
        .map(|h| join_reader_with_timeout(h, options.reader_join_timeout))
        .unwrap_or(BoundedStreamResult {
            text: String::new(),
            truncated: false,
        });
    let stderr_res = stderr_handle
        .map(|h| join_reader_with_timeout(h, options.reader_join_timeout))
        .unwrap_or(BoundedStreamResult {
            text: String::new(),
            truncated: false,
        });

    Ok(CommandOutput {
        exit_code: exit_status.and_then(|s| s.code()),
        stdout: stdout_res.text,
        stderr: stderr_res.text,
        timed_out,
        idle_timed_out,
        cancelled,
        stdout_truncated: stdout_res.truncated,
        stderr_truncated: stderr_res.truncated,
        duration: start.elapsed(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wall_timeout_kills_process_group_with_background_grandchild() {
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "sleep 30 & sleep 30"]);
        let opts = RunCommandOptions {
            wall_timeout: Some(Duration::from_millis(200)),
            idle_timeout: None,
            max_output_bytes: 4096,
            kill_grace: Duration::from_millis(100),
            reader_join_timeout: Duration::from_millis(500),
        };
        let out = run_command_capture(cmd, &opts, None).expect("run command");
        assert!(out.timed_out);
        assert!(!out.success());
        assert!(out.duration < Duration::from_secs(3));
    }

    #[test]
    fn idle_timeout_triggers_when_no_output() {
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "echo hi; sleep 10"]);
        let opts = RunCommandOptions {
            wall_timeout: Some(Duration::from_secs(10)),
            idle_timeout: Some(Duration::from_millis(250)),
            max_output_bytes: 4096,
            kill_grace: Duration::from_millis(100),
            reader_join_timeout: Duration::from_millis(500),
        };
        let out = run_command_capture(cmd, &opts, None).expect("run command");
        assert!(out.idle_timed_out);
        assert!(out.stdout.contains("hi"));
        assert!(out.duration < Duration::from_secs(3));
    }

    #[test]
    fn cancel_flag_terminates_process() {
        let flag = Arc::new(AtomicBool::new(false));
        let flag_clone = Arc::clone(&flag);
        thread::spawn(move || {
            thread::sleep(Duration::from_millis(150));
            flag_clone.store(true, Ordering::Relaxed);
        });
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "sleep 30"]);
        let opts = RunCommandOptions {
            wall_timeout: Some(Duration::from_secs(10)),
            idle_timeout: None,
            max_output_bytes: 4096,
            kill_grace: Duration::from_millis(100),
            reader_join_timeout: Duration::from_millis(500),
        };
        let out = run_command_capture(cmd, &opts, Some(&flag)).expect("run command");
        assert!(out.cancelled);
        assert!(out.duration < Duration::from_secs(3));
    }

    #[test]
    fn bounded_output_keeps_head_and_tail() {
        let mut cmd = Command::new("sh");
        cmd.args([
            "-c",
            "printf 'START_MARKER\\n'; i=0; while [ $i -lt 500 ]; do printf 'line-%04d\\n' $i; i=$((i+1)); done; printf 'END_MARKER\\n'",
        ]);
        let opts = RunCommandOptions {
            wall_timeout: Some(Duration::from_secs(5)),
            idle_timeout: None,
            max_output_bytes: 256,
            kill_grace: Duration::from_millis(100),
            reader_join_timeout: Duration::from_millis(500),
        };
        let out = run_command_capture(cmd, &opts, None).expect("run command");
        assert!(out.success());
        assert!(out.stdout_truncated);
        assert!(out.stdout.contains("START_MARKER"));
        assert!(out.stdout.contains("END_MARKER"));
    }

    #[test]
    fn is_process_alive_detects_current_pid() {
        assert!(is_process_alive(std::process::id()));
        assert!(!is_process_alive(0));
    }
}
