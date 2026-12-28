//! OS-level process sandboxing for shell-spawning tools.
//!
//! - On macOS this wraps commands in `/usr/bin/sandbox-exec` with a Seatbelt profile
//!   that denies all `file-write*` operations except under a small allowlist of scratch
//!   directories, device files, and (in [`SandboxMode::WorkspaceWrite`]) the workspace
//!   root and any extra writable paths.
//! - On Linux [`apply_process_sandbox`] installs a Landlock ABI v1 ruleset in `pre_exec`
//!   (read-only `/` + write allowlist for workspace/extra/scratch paths), degrading cleanly
//!   when the host kernel does not support Landlock (`ENOSYS`/`EOPNOTSUPP`).
//! - On other platforms commands are passed through unchanged.
//!
//! Reading is open to every command, except in the folders of [`PrivateFolders`].
//!
//! The mode is threaded process-wide via [`set_global_sandbox`] rather than through the
//! (large) `RunOptions`/`ToolRunContext` structs. This keeps the change minimal at the
//! cost of a single global value; the daemon re-sets it at the start of each run.

use std::cell::RefCell;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::build_dirs::BuildDirs;

mod private;
pub use private::PrivateFolders;
pub(crate) use private::{confined, copy_file, read_file, read_own_file, read_text, write_file};

/// Path to the macOS Seatbelt profile compiler/runner.
const SANDBOX_EXEC: &str = "/usr/bin/sandbox-exec";

fn sandbox_exec() -> &'static str {
    #[cfg(test)]
    if let Some(stand_in) = STAND_IN
        .with(std::cell::Cell::get)
        .or(STAND_IN_EVERYWHERE.get().copied())
    {
        return stand_in;
    }
    SANDBOX_EXEC
}

/// The same as [`STAND_IN`] for every thread, for a test with a process of its own.
#[cfg(test)]
pub(crate) static STAND_IN_EVERYWHERE: std::sync::OnceLock<&'static str> =
    std::sync::OnceLock::new();

#[cfg(test)]
thread_local! {
    /// Starts programs in place of `sandbox-exec` on this thread. macOS starts no sandbox inside
    /// another, so a test that has to see what a program gets cannot use the real one.
    pub(crate) static STAND_IN: std::cell::Cell<Option<&'static str>> =
        const { std::cell::Cell::new(None) };
}

/// Directories that are always writable even in [`SandboxMode::ReadOnly`] so a shell can
/// still create scratch/temporary files. These are fixed strings (never canonicalized) so
/// the generated profile is deterministic across platforms.
const SCRATCH_DIRS: &[&str] = &["/tmp", "/private/tmp", "/private/var/folders"];

/// Character/device files always writable for normal shell operation.
const DEVICE_FILES: &[&str] = &[
    "/dev/null",
    "/dev/tty",
    "/dev/zero",
    "/dev/random",
    "/dev/urandom",
];

/// Sandbox enforcement level for the `bash` tool and verification commands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum SandboxMode {
    /// No sandboxing; commands run unchanged.
    #[default]
    Off,
    /// Writes are allowed under the workspace root, extra writable paths, and scratch dirs.
    WorkspaceWrite,
    /// No workspace writes; only scratch directories and device files remain writable.
    ReadOnly,
}

/// Network policy applied inside the Seatbelt profile.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum SandboxNetwork {
    /// Network access stays allowed.
    #[default]
    Allow,
    /// All network operations are denied (`(deny network*)`).
    Deny,
}

/// Sandbox configuration for the run executing on the current thread.
#[derive(Debug, Clone, Default)]
pub struct SandboxConfig {
    pub mode: SandboxMode,
    pub extra_writable: Vec<PathBuf>,
    pub network: SandboxNetwork,
    /// Closed whatever the mode is. Only [`enter_private_folders`] changes them.
    pub private: PrivateFolders,
}

thread_local! {
    // Each run executes on its own thread (like the tool run context), so a thread-local keeps
    // concurrent runs with different configs from affecting each other.
    static THREAD_SANDBOX: RefCell<SandboxConfig> = RefCell::new(SandboxConfig::default());
}

/// Sets the sandbox configuration applied to shells spawned from the current thread.
/// Called at the start of every run, so a stale value never carries over between runs. Private
/// folders stay closed: they belong to the session, not to the settings that are read here.
pub fn set_global_sandbox(
    mode: SandboxMode,
    extra_writable: Vec<PathBuf>,
    network: SandboxNetwork,
) {
    THREAD_SANDBOX.with(|cell| {
        let mut config = cell.borrow_mut();
        config.mode = mode;
        config.extra_writable = extra_writable;
        config.network = network;
    });
}

/// RAII guard that installs a thread-local sandbox configuration and restores the previous one
/// on drop, preventing sandbox leakage across requests on shared threads.
pub struct SandboxGuard {
    previous: SandboxConfig,
}

impl Drop for SandboxGuard {
    fn drop(&mut self) {
        THREAD_SANDBOX.with(|cell| {
            *cell.borrow_mut() = self.previous.clone();
        });
    }
}

/// Temporarily installs a sandbox configuration for the current thread until the returned guard
/// is dropped.
pub fn enter_sandbox(
    mode: SandboxMode,
    extra_writable: Vec<PathBuf>,
    network: SandboxNetwork,
) -> SandboxGuard {
    enter_config(SandboxConfig {
        mode,
        extra_writable,
        network,
        private: global_sandbox().private,
    })
}

/// Like [`enter_sandbox`], with everything another thread had.
pub(crate) fn enter_config(config: SandboxConfig) -> SandboxGuard {
    let previous = THREAD_SANDBOX.with(|cell| cell.replace(config));
    SandboxGuard { previous }
}

/// Closes `private` for everything that is started from the current thread, until the returned
/// guard is dropped. Whoever runs a session enters it first, on each thread that works for it.
pub fn enter_private_folders(private: PrivateFolders) -> SandboxGuard {
    enter_config(SandboxConfig {
        private,
        ..global_sandbox()
    })
}

/// Returns the current thread's sandbox configuration (defaults to [`SandboxMode::Off`]).
pub fn global_sandbox() -> SandboxConfig {
    THREAD_SANDBOX.with(|cell| cell.borrow().clone())
}

/// Dependency caches that package managers fill during an ordinary build, as
/// `(directory under home, entries)`. A row applies only when its directory exists.
///
/// Anything a shell, build tool, or updater runs from outside the sandbox must stay off this
/// list: executables (`~/.cargo/bin`, `~/.npm/_npx`, uv tools, mise installs), toolchains
/// (`~/.rustup`, Gradle distributions), and configuration or init scripts. Landlock cannot deny
/// a path inside an allowed directory, so list the cache itself and never its parent.
///
/// Two package managers are missing on purpose. uv runs `uvx` tools out of its cache, so
/// sandboxed commands get a cache of their own ([`UV_CACHE`]). pnpm runs `dlx` and global
/// installs out of its cache and store; it needs neither, because it keeps a store inside the
/// project when it cannot link from the user's (checked with pnpm 9 to 12).
const DEPENDENCY_CACHES: &[(&str, &[&str])] = &[
    (".npm", &["_cacache", "_logs"]),
    (
        ".gradle",
        &[".tmp", "caches", "daemon", "notifications", "providers"],
    ),
    (".m2", &["repository"]),
    (".cache/pypoetry", &["artifacts", "cache"]),
    (
        "Library/Caches",
        &[
            "CocoaPods",
            "Mozilla.sccache",
            "Yarn",
            "ccache",
            "deno",
            "go-build",
            "golangci-lint",
            "node-gyp",
            "org.swift.swiftpm",
            "pip",
        ],
    ),
    ("Library/Caches/pypoetry", &["artifacts", "cache"]),
];

/// Caches in the `~/.cache` that many tools share, as `(program, entry)`. That directory says
/// nothing about which tools exist, so an entry applies when it or its program does.
const SHARED_CACHES: &[(&str, &str)] = &[
    ("ccache", "ccache"),
    ("deno", "deno"),
    ("go", "go-build"),
    ("golangci-lint", "golangci-lint"),
    ("node", "node-gyp"),
    ("python3", "pip"),
    ("sccache", "sccache"),
    ("yarn", "yarn"),
];

/// Dingo's own uv cache for sandboxed commands, relative to its data directory.
const UV_CACHE: &str = "sandbox-cache/uv";

/// Returns the dependency caches a [`SandboxMode::WorkspaceWrite`] command may fill.
pub fn default_toolchain_writable(home: &Path, cargo_home: &Path) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    if let Ok(cargo) = cargo_home.canonicalize() {
        for dir in ["registry", "git"] {
            paths.push(landlock_ready(cargo.join(dir), |p| std::fs::create_dir(p)));
        }
        for lock in [".package-cache", ".package-cache-mutate"] {
            paths.push(landlock_ready(cargo.join(lock), |p| {
                std::fs::File::create_new(p).map(drop)
            }));
        }
    }
    for (dir, entries) in DEPENDENCY_CACHES {
        if let Ok(dir) = home.join(dir).canonicalize() {
            for entry in *entries {
                paths.push(landlock_ready(dir.join(entry), |p| std::fs::create_dir(p)));
            }
        }
    }
    if let Ok(dir) = home.join(".cache").canonicalize() {
        paths.extend(shared_caches(&dir, crate::providers::installed));
    }
    paths.extend(gradle_lock_files(&home.join(".gradle")));
    paths
}

fn shared_caches(dir: &Path, is_installed: impl Fn(&str) -> bool) -> Vec<PathBuf> {
    SHARED_CACHES
        .iter()
        .map(|(program, entry)| (program, dir.join(entry)))
        .filter(|(program, path)| path.exists() || is_installed(program))
        .map(|(_, path)| landlock_ready(path, |p| std::fs::create_dir(p)))
        .collect()
}

/// Landlock grants only paths that exist and the parent stays read-only, so on Linux a missing
/// cache is created here. Seatbelt matches by name and needs nothing on disk.
fn landlock_ready(path: PathBuf, create: impl Fn(&Path) -> std::io::Result<()>) -> PathBuf {
    if cfg!(target_os = "linux") && !path.exists() {
        // A cache that cannot be created is simply not granted.
        let _ = create(&path);
    }
    path
}

/// Gradle locks its installed distribution and native libraries on every start. Granting the
/// existing lock files keeps `./gradlew` working while the files they guard stay read-only.
fn gradle_lock_files(gradle: &Path) -> Vec<PathBuf> {
    fn children(dir: PathBuf) -> impl Iterator<Item = PathBuf> {
        std::fs::read_dir(dir)
            .into_iter()
            .flatten()
            .flatten()
            .map(|entry| entry.path())
    }
    // `wrapper/dists/<version>/<hash>/*.lck` and `native/<hash>/<platform>/*.lock`.
    ["wrapper/dists", "native"]
        .iter()
        .flat_map(|dir| children(gradle.join(dir)))
        .flat_map(children)
        .flat_map(children)
        .filter(|path| path.extension().is_some_and(|e| e == "lck" || e == "lock"))
        .collect()
}

/// The directory `cargo` uses as its home: `CARGO_HOME` when set, `~/.cargo` otherwise.
pub(crate) fn cargo_home(home: &Path) -> PathBuf {
    std::env::var_os("CARGO_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .unwrap_or_else(|| home.join(".cargo"))
}

/// Expands a leading `~` or `~/` to `home`; anything else is returned unchanged.
pub fn expand_tilde(home: &Path, path: &str) -> PathBuf {
    let trimmed = path.trim();
    if trimmed == "~" {
        return home.to_path_buf();
    }
    if let Some(rest) = trimmed.strip_prefix("~/") {
        return home.join(rest);
    }
    PathBuf::from(trimmed)
}

/// Resolves the full extra-writable path list for a run: the user-configured
/// `sandbox_extra_writable` entries (`~` expanded) plus, in [`SandboxMode::WorkspaceWrite`],
/// the built-in dependency caches and the uv cache under `data_dir`, which is created here.
pub fn extra_writable_paths(
    home: &Path,
    data_dir: &Path,
    configured: &[String],
    mode: SandboxMode,
) -> Vec<PathBuf> {
    let mut paths: Vec<PathBuf> = configured.iter().map(|s| expand_tilde(home, s)).collect();
    if mode == SandboxMode::WorkspaceWrite {
        paths.extend(default_toolchain_writable(home, &cargo_home(home)));
        let uv_cache = data_dir.join(UV_CACHE);
        if std::fs::create_dir_all(&uv_cache).is_ok() {
            paths.push(uv_cache);
        }
    }
    paths
}

/// Returns `CARGO_TARGET_DIR` from the current process environment when it is set and non-empty.
fn env_cargo_target_dir() -> Option<PathBuf> {
    std::env::var_os("CARGO_TARGET_DIR")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

/// Returns `extra_writable` plus the process `CARGO_TARGET_DIR` (when set), without duplicates.
///
/// It usually lives outside the workspace, so the sandbox must explicitly allow writes there.
pub fn with_cargo_target_dir_writable(extra_writable: &[PathBuf]) -> Vec<PathBuf> {
    let mut paths = extra_writable.to_vec();
    if let Some(target) = env_cargo_target_dir() {
        if !paths.contains(&target) {
            paths.push(target);
        }
    }
    paths
}

/// The directories a [`SandboxMode::WorkspaceWrite`] command may write to: the workspace,
/// `extra_writable`, and the process `CARGO_TARGET_DIR`.
///
/// A path inside another of them is left out. The outer one covers it, and a command could
/// have replaced a folder on the way to it with a link, so resolving it here could grant any
/// directory. To allow a link's target, list the target itself.
fn writable_roots(workspace_root: &Path, extra_writable: &[PathBuf]) -> Vec<PathBuf> {
    let mut roots = vec![workspace_root.to_path_buf()];
    roots.extend(with_cargo_target_dir_writable(extra_writable));
    let resolved: Vec<PathBuf> = roots.iter().map(|root| canonicalize(root)).collect();
    let is_inside_another = |root: &Path| {
        root.ancestors()
            .skip(1)
            .filter_map(|parent| parent.canonicalize().ok())
            .any(|parent| resolved.iter().any(|other| parent.starts_with(other)))
    };
    roots.retain(|root| !is_inside_another(root));
    roots
}

/// Wraps `program args...` in `sandbox-exec` when sandboxing is available and `mode` is not
/// [`SandboxMode::Off`]. Returns `(program, args)` unchanged otherwise.
pub fn wrap_command(
    mode: SandboxMode,
    network: SandboxNetwork,
    workspace_root: &Path,
    extra_writable: &[PathBuf],
    program: &str,
    args: &[String],
) -> (String, Vec<String>) {
    wrap_command_with_denied_exec(
        mode,
        network,
        workspace_root,
        extra_writable,
        program,
        args,
        &[],
    )
}

/// Like [`wrap_command`], but also denies `process-exec` for every path in
/// `denied_process_exec`. Later rules win in a Seatbelt profile, so these are emitted last.
pub fn wrap_command_with_denied_exec(
    mode: SandboxMode,
    network: SandboxNetwork,
    workspace_root: &Path,
    extra_writable: &[PathBuf],
    program: &str,
    args: &[String],
    denied_process_exec: &[PathBuf],
) -> (String, Vec<String>) {
    if mode == SandboxMode::Off || !sandbox_exec_available() {
        return (program.to_owned(), args.to_vec());
    }

    let profile = build_profile_with_denied_exec(
        mode,
        network,
        workspace_root,
        extra_writable,
        denied_process_exec,
    );
    let mut wrapped = Vec::with_capacity(args.len() + 3);
    wrapped.push("-p".to_owned());
    wrapped.push(profile);
    wrapped.push(program.to_owned());
    wrapped.extend_from_slice(args);
    (sandbox_exec().to_owned(), wrapped)
}

/// Wraps a tool shell (`bash` tool, verification commands) and denies `process-exec` of the
/// real agent CLI binaries, so `claude`/`opencode`/`agy`/`codex` cannot be started by absolute
/// path either. Delegation still works through `dingo dispatch`, whose adapter processes the
/// daemon spawns outside this sandbox.
///
/// Linux note: Landlock (ABI v1) can only allow, not revoke, execute access, so the hard exec
/// boundary currently applies on macOS only; Linux keeps the `PATH` shims.
fn allow_direct_cli_opt_out() -> bool {
    std::env::var(crate::cli_shims::ALLOW_DIRECT_ENV)
        .ok()
        .is_some_and(|v| {
            let trimmed = v.trim();
            !trimmed.is_empty() && trimmed != "0" && !trimmed.eq_ignore_ascii_case("false")
        })
}

/// Returns `Ok(())` when `mode` can be enforced on this platform and an error when
/// sandboxing was explicitly requested but cannot be enforced. Isolation never silently
/// degrades to unsandboxed execution: unsupported platforms and a missing macOS
/// `sandbox-exec` are hard errors.
pub fn ensure_sandbox_supported(mode: SandboxMode) -> Result<(), String> {
    if mode == SandboxMode::Off {
        return Ok(());
    }
    #[cfg(target_os = "macos")]
    {
        if !sandbox_exec_available() {
            return Err(format!(
                "sandbox mode '{}' requested but {SANDBOX_EXEC} is not available",
                mode_str(mode)
            ));
        }
        Ok(())
    }
    #[cfg(target_os = "linux")]
    {
        Ok(())
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        Err(format!(
            "sandbox mode '{}' is not supported on this platform; refusing to run unsandboxed (set sandbox = \"off\" explicitly to opt out)",
            mode_str(mode)
        ))
    }
}

#[cfg(not(target_os = "linux"))]
fn mode_str(mode: SandboxMode) -> &'static str {
    match mode {
        SandboxMode::Off => "off",
        SandboxMode::WorkspaceWrite => "workspace_write",
        SandboxMode::ReadOnly => "read_only",
    }
}

/// Fallible variant of [`wrap_command_with_denied_exec`] that fails closed when isolation
/// cannot be enforced instead of returning the command unchanged.
pub fn try_wrap_command_with_denied_exec(
    mode: SandboxMode,
    network: SandboxNetwork,
    workspace_root: &Path,
    extra_writable: &[PathBuf],
    program: &str,
    args: &[String],
    denied_process_exec: &[PathBuf],
) -> Result<(String, Vec<String>), String> {
    let private = global_sandbox().private;
    let closed = private.rules()?;
    if mode == SandboxMode::Off && !needs_database_guard() && closed.is_empty() {
        return Ok((program.to_owned(), args.to_vec()));
    }
    ensure_sandbox_supported(mode)?;
    #[cfg(target_os = "macos")]
    {
        let mut profile = build_profile_with_denied_exec(
            mode,
            network,
            workspace_root,
            extra_writable,
            denied_process_exec,
        );
        if let Some(ctx) = crate::tools::current_run_context() {
            if !sandbox_exec_available() {
                return Err(
                    "cannot enforce Dingo database isolation: sandbox-exec unavailable".into(),
                );
            }
            protect_database(&mut profile, &ctx.data_dir)?;
        }
        profile.push_str(closed);
        let mut wrapped = Vec::with_capacity(args.len() + 3);
        wrapped.push("-p".to_owned());
        wrapped.push(profile);
        wrapped.push(program.to_owned());
        wrapped.extend_from_slice(args);
        Ok((sandbox_exec().to_owned(), wrapped))
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (workspace_root, extra_writable, denied_process_exec);
        #[cfg(target_os = "linux")]
        if network == SandboxNetwork::Deny {
            return Err(
                "sandbox network deny is not supported on Linux; refusing to run without network isolation"
                    .to_owned(),
            );
        }
        #[cfg(not(target_os = "linux"))]
        let _ = network;
        // Linux Landlock restrictions are installed in `apply_process_sandbox` (pre_exec)
        // and fail closed at spawn time if the kernel cannot enforce them.
        Ok((program.to_owned(), args.to_vec()))
    }
}

// Even with the optional workspace sandbox off, a model-controlled subprocess
// must not inherit the daemon's access to SQLite. Keep the daemon itself outside
// Seatbelt so its scoped session tools can still perform authorized operations.
///
/// macOS cannot start a sandbox inside another one. Codex starts one for every command, so it is
/// not wrapped but gets the same limits as a profile of its own: [`codex_profile`].
pub(crate) fn needs_database_guard() -> bool {
    cfg!(target_os = "macos") && crate::tools::current_run_context().is_some()
}

const STATE_FILES: [&str; 4] = [
    "state.db",
    "state.db-wal",
    "state.db-shm",
    "state.db-journal",
];

pub(crate) fn database_files(
    data_dir: &Path,
) -> Result<std::collections::BTreeSet<PathBuf>, String> {
    let mut roots = vec![data_dir.to_path_buf()];
    if let Ok(base) = crate::config::resolve_data_dir() {
        if base != data_dir && base.is_dir() {
            roots.push(base);
        }
    }
    let mut files = std::collections::BTreeSet::new();
    for root in roots {
        let root = std::fs::canonicalize(&root)
            .map_err(|e| format!("cannot resolve Dingo data directory: {e}"))?;
        for name in STATE_FILES {
            let file = root.join(name);
            files.insert(canonicalize(&file));
            files.insert(file);
        }
    }
    Ok(files)
}

#[cfg(target_os = "macos")]
fn protect_database(profile: &mut String, data_dir: &Path) -> Result<(), String> {
    // Append denies last: worktrees, scratch directories and user write grants
    // may all contain the runtime directory. Include files SQLite creates later.
    for file in database_files(data_dir)? {
        let path = file
            .to_str()
            .filter(|s| !s.chars().any(char::is_control))
            .ok_or("cannot encode Dingo database path in sandbox profile")?;
        profile.push_str(&format!(
            "(deny file-read* file-write* (literal \"{}\"))\n",
            escape_path_str(path)
        ));
    }
    // What the user allows. An agent may read these, but not write itself more rights.
    for name in SETTINGS_OF_THE_USER {
        let path = canonicalize(data_dir).join(name);
        let path = path
            .to_str()
            .filter(|s| !s.chars().any(char::is_control))
            .ok_or("cannot encode Dingo's settings in sandbox profile")?;
        profile.push_str(&format!(
            "(deny file-write* (literal \"{}\"))\n",
            escape_path_str(path)
        ));
    }
    Ok(())
}

#[cfg(target_os = "macos")]
const SETTINGS_OF_THE_USER: [&str; 4] = [
    "provider-modes.json",
    "permission-rules.json",
    "trust.json",
    "role-routing.json",
];

pub fn wrap_shell_command(
    mode: SandboxMode,
    network: SandboxNetwork,
    workspace_root: &Path,
    extra_writable: &[PathBuf],
    program: &str,
    args: &[String],
) -> Result<(String, Vec<String>), String> {
    // Deliberate opt-out: the user exported this in Dingo's own environment. It is checked here,
    // not inside the sandbox, so an agent cannot disable the hard boundary by exporting it in a
    // command of its own.
    if allow_direct_cli_opt_out() {
        return try_wrap_command_with_denied_exec(
            mode,
            network,
            workspace_root,
            extra_writable,
            program,
            args,
            &[],
        );
    }
    let denied = crate::cli_shims::agent_cli_paths();
    try_wrap_command_with_denied_exec(
        mode,
        network,
        workspace_root,
        extra_writable,
        program,
        args,
        &denied,
    )
}

/// Builds a deterministic Seatbelt profile for `mode`.
///
/// The profile starts with `(version 1)` and `(allow default)`, then denies every
/// `file-write*` operation and re-allows writes only under the canonicalized workspace
/// root (plus `extra_writable`) in [`SandboxMode::WorkspaceWrite`], the scratch
/// directories, and the device files. [`SandboxMode::ReadOnly`] omits the workspace and
/// extra writable paths. Quotes in any path are escaped.
pub fn build_profile(
    mode: SandboxMode,
    network: SandboxNetwork,
    workspace_root: &Path,
    extra_writable: &[PathBuf],
) -> String {
    build_profile_with_denied_exec(mode, network, workspace_root, extra_writable, &[])
}

/// Like [`build_profile`], plus `(deny process-exec (literal …))` rules for
/// `denied_process_exec` (each path is canonicalized when possible).
pub fn build_profile_with_denied_exec(
    mode: SandboxMode,
    network: SandboxNetwork,
    workspace_root: &Path,
    extra_writable: &[PathBuf],
    denied_process_exec: &[PathBuf],
) -> String {
    let mut out = String::from("(version 1)\n(allow default)\n");
    if mode == SandboxMode::Off {
        return out;
    }

    out.push_str("(deny file-write*)\n");
    if network == SandboxNetwork::Deny {
        out.push_str("(deny network*)\n");
    }

    let roots = match mode {
        SandboxMode::WorkspaceWrite => writable_roots(workspace_root, extra_writable),
        _ => Vec::new(),
    };
    for root in &roots {
        push_subpath_allow(&mut out, root);
    }
    for dir in SCRATCH_DIRS {
        push_subpath_allow(&mut out, Path::new(dir));
    }
    for root in &roots {
        push_symlink_deny(&mut out, root);
    }
    for dev in DEVICE_FILES {
        out.push_str(&format!(
            "(allow file-write* (literal \"{}\"))\n",
            escape_path_str(dev)
        ));
    }
    for path in denied_process_exec {
        let canonical = canonicalize(path);
        out.push_str(&format!(
            "(deny process-exec (literal \"{}\"))\n",
            escape_path_str(&canonical.to_string_lossy())
        ));
        if canonical != *path {
            out.push_str(&format!(
                "(deny process-exec (literal \"{}\"))\n",
                escape_path_str(&path.to_string_lossy())
            ));
        }
    }

    out
}

/// Canonicalizes `path`, falling back to the input when it does not exist (e.g. a relative
/// or not-yet-created workspace root). Seatbelt matches on resolved paths, so canonicalizing
/// here keeps symlinked workspaces enforceable.
fn canonicalize(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// Escapes backslashes and double quotes so a path can be embedded verbatim in a Seatbelt string literal.
fn escape_path_str(path: &str) -> String {
    path.replace('\\', "\\\\").replace('"', "\\\"")
}

fn push_subpath_allow(out: &mut String, path: &Path) {
    let canonical = canonicalize(path);
    out.push_str(&format!(
        "(allow file-write* (subpath \"{}\"))\n",
        escape_path_str(&canonical.to_string_lossy())
    ));
}

/// Forbids replacing the writable directory `root` with a symlink. Every command builds a new
/// profile from resolved paths, so the link's target would become writable for the next one.
/// Landlock needs no equivalent: it refuses to replace a directory whose parent is read-only,
/// and [`writable_roots`] leaves out any other.
fn push_symlink_deny(out: &mut String, root: &Path) {
    let mut names = std::collections::BTreeSet::from([canonicalize(root)]);
    if let (Some(parent), Some(name)) = (root.parent(), root.file_name()) {
        names.insert(canonicalize(parent).join(name));
    }
    for path in names.iter().filter(|path| path.is_absolute()) {
        out.push_str(&format!(
            "(deny file-write-create (require-all (literal \"{}\") (vnode-type SYMLINK)))\n",
            escape_path_str(&path.to_string_lossy())
        ));
    }
}

fn sandbox_exec_available() -> bool {
    Path::new(sandbox_exec()).exists()
}

/// Returns the deterministic list of writable paths enforced by Linux Landlock for `mode`.
pub fn landlock_writable_paths(
    mode: SandboxMode,
    workspace_root: &Path,
    extra_writable: &[PathBuf],
) -> Vec<PathBuf> {
    if mode == SandboxMode::Off {
        return Vec::new();
    }
    let mut paths = Vec::new();
    if mode == SandboxMode::WorkspaceWrite {
        for root in writable_roots(workspace_root, extra_writable) {
            paths.push(canonicalize(&root));
        }
    }
    for dir in ["/tmp", "/var/tmp"] {
        paths.push(PathBuf::from(dir));
    }
    for dev in DEVICE_FILES {
        paths.push(PathBuf::from(dev));
    }
    paths
}

/// Rules that keep a sandboxed CLI from writing what decides about its rights at a later start:
/// the files that [`crate::permissions`] asks about, in the project it works in and in `home`.
/// Dingo's question does not reach a CLI's own shell, so here the write fails.
///
/// Only the top of the project counts. Packages below it bring files with the same names, and an
/// install has to write those. `~/.claude.json` stays open: Claude Code keeps its sessions there.
/// Landlock cannot take a path back out of a writable folder, so Linux has no such rules.
#[cfg(target_os = "macos")]
fn rights_rules(roots: &[PathBuf], home: Option<&Path>) -> String {
    const CLAUDE: &str = r"\.claude(/settings[^/]*\.json|/hooks(/.*)?)";
    const CODEX: &str = r"\.codex(/config\.toml|/hooks\.json|/(hooks|rules)(/.*)?)";
    const GIT: &str = r"(/hooks(/.*)?|/config|/config\.worktree)";
    let deny = |folder: &Path, names: &str| {
        let folder = any_case(&regex_of(folder));
        let rule = format!("(regex #\"^{folder}{}$\")", any_case(names));
        // A second name for the file would be free of the rule for the first.
        format!("(deny file-write* {rule})\n(deny file-link {rule})\n")
    };
    let mut rules = String::new();
    for root in roots.iter().map(|root| canonicalize(root)) {
        // The folders themselves too: one could be moved away, changed and put back.
        rules += &deny(&root, r"/\.mcp\.json");
        rules += &deny(&root, r"/\.dingo(/.*)?");
        rules += &deny(&root, &format!("/{CLAUDE}?"));
        rules += &deny(&root, &format!("/{CODEX}?"));
        // Without a repository `git init` has to work.
        if let Some(git) = git_folder(&root) {
            rules += &deny(&root, r"/\.git");
            rules += &deny(&git, GIT);
        }
        let itself = escape_path_str(&root.to_string_lossy());
        rules += &format!("(deny file-write-unlink (literal \"{itself}\"))\n");
    }
    if let Some(home) = home.map(canonicalize) {
        for (folder, names) in [(".claude", CLAUDE), (".codex", CODEX)] {
            // A CLI makes its own folder at its first start.
            let optional = if home.join(folder).exists() { "?" } else { "" };
            rules += &deny(&home, &format!("/{names}{optional}"));
        }
        rules += &deny(&home, r"/\.dingo(/.*)?");
        rules += &deny(&home, r"/(\.gitconfig|\.config/git/config)");
    }
    rules
}

/// The folder with the hooks and the configuration of the repository at `root`, which for a
/// linked worktree is that of the main checkout. `None` without a repository.
#[cfg(target_os = "macos")]
fn git_folder(root: &Path) -> Option<PathBuf> {
    let own = root.join(".git");
    let common = crate::workspace::run_git(root, &["rev-parse", "--git-common-dir"]);
    let shared = common.map_or(own.clone(), |dir| canonicalize(&root.join(dir)));
    own.exists().then_some(shared)
}

/// `path` as a pattern that matches only itself. A quote would end the pattern.
#[cfg(target_os = "macos")]
fn regex_of(path: &Path) -> String {
    let mut out = String::new();
    for c in path.to_string_lossy().chars() {
        match c {
            '"' => out.push('.'),
            c if c.is_ascii_punctuation() && !matches!(c, '/' | '-' | '_') => out.extend(['\\', c]),
            c => out.push(c),
        }
    }
    out
}

/// The pattern with each letter in both cases, since the disk of a Mac does not tell them apart.
#[cfg(target_os = "macos")]
fn any_case(pattern: &str) -> String {
    let both = |c: char| match c {
        c if c.is_ascii_alphabetic() => {
            format!("[{}{}]", c.to_ascii_lowercase(), c.to_ascii_uppercase())
        }
        c => c.to_string(),
    };
    pattern.chars().map(both).collect()
}

/// Returns per-vendor CLI state/config/cache directories that external CLI subprocesses
/// need write access to when running inside an OS sandbox.
pub fn cli_state_writable_paths(home: &Path, binary: &str) -> Vec<PathBuf> {
    crate::providers::state_of_program(binary)
        .into_iter()
        .map(|rel| home.join(rel))
        // Landlock can only name what is there. Before its first start a CLI has none of it.
        .filter(|path| cfg!(target_os = "macos") || path.exists())
        .collect()
}

/// Name of the permission profile that Dingo defines for Codex.
pub(crate) const CODEX_PROFILE: &str = "dingo-run";

/// The `-c` values that make Codex on macOS run its commands in a sandbox of its own that also
/// keeps them away from Dingo's database. Without network, the profile closes Dingo's socket
/// too, and like every profile of Codex it protects `.git` and Codex's settings.
#[cfg(target_os = "macos")]
pub(crate) fn codex_profile(
    data_dir: &Path,
    workspace_root: &Path,
    may_write: bool,
    build_dirs: &BuildDirs,
) -> Result<[String; 2], String> {
    let cfg = global_sandbox();
    let may_write = may_write && cfg.mode != SandboxMode::ReadOnly;
    let mut files = std::collections::BTreeMap::new();
    if may_write {
        let home = crate::config::user_home_dir().unwrap_or_default();
        let mut writable = with_cargo_target_dir_writable(&cfg.extra_writable);
        writable.extend(extra_writable_paths(
            &home,
            data_dir,
            &[],
            SandboxMode::WorkspaceWrite,
        ));
        build_dirs.allow_in(&mut writable);
        for path in &writable {
            files.insert(canonicalize(path), "write");
        }
    }
    if may_write && cfg.mode != SandboxMode::Off {
        // What `rights_rules` keeps from the other CLIs and Codex does not protect by itself.
        for name in [".mcp.json", ".claude", ".dingo"] {
            files.insert(canonicalize(workspace_root).join(name), "read");
        }
    }
    for path in database_files(data_dir)? {
        files.insert(path, "deny");
    }
    let mut table = toml::Table::new();
    for (path, access) in files {
        let path = path
            .to_str()
            .ok_or("cannot name a path in the profile for Codex")?;
        table.insert(path.to_owned(), access.into());
    }
    let mut network = toml::Table::new();
    network.insert("enabled".to_owned(), false.into());
    let mut profile = toml::Table::new();
    let base = if may_write {
        ":workspace"
    } else {
        ":read-only"
    };
    profile.insert("extends".to_owned(), base.into());
    profile.insert("filesystem".to_owned(), table.into());
    profile.insert("network".to_owned(), network.into());
    Ok([
        format!("default_permissions={}", toml::Value::from(CODEX_PROFILE)),
        format!(
            "permissions.{CODEX_PROFILE}={}",
            toml::Value::Table(profile)
        ),
    ])
}

/// `-c` values that put the user's MCP servers for Codex behind the database guard. Codex starts
/// them outside its sandbox, and a server that reads files for the model reads any file.
#[cfg(target_os = "macos")]
pub(crate) fn codex_guarded_servers(data_dir: &Path) -> Result<Vec<String>, String> {
    let home = crate::config::user_home_dir().unwrap_or_default();
    let config = std::env::var_os("CODEX_HOME")
        .filter(|value| !value.is_empty())
        .map_or_else(|| home.join(".codex"), PathBuf::from)
        .join("config.toml");
    let servers = std::fs::read_to_string(config)
        .ok()
        .and_then(|text| text.parse::<toml::Table>().ok())
        .and_then(|mut table| table.remove("mcp_servers"));
    let Some(toml::Value::Table(servers)) = servers else {
        return Ok(Vec::new());
    };
    let mut guard = String::from("(version 1)\n(allow default)\n");
    protect_database(&mut guard, data_dir)?;
    let mut out = Vec::new();
    for (name, server) in servers {
        let Some(command) = server.get("command").and_then(toml::Value::as_str) else {
            continue;
        };
        if !(name.chars()).all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_')) {
            return Err(format!(
                "Dingo cannot guard the MCP server '{name}' in Codex's config.toml. Use only letters, digits, - and _ in its name."
            ));
        }
        let args = server.get("args").and_then(toml::Value::as_array);
        let args: Vec<toml::Value> = ["-p", &guard, command]
            .into_iter()
            .map(toml::Value::from)
            .chain(args.into_iter().flatten().cloned())
            .collect();
        out.push(format!(
            "mcp_servers.{name}.command={}",
            toml::Value::from(SANDBOX_EXEC)
        ));
        out.push(format!(
            "mcp_servers.{name}.args={}",
            toml::Value::Array(args)
        ));
    }
    Ok(out)
}

/// Wraps an external CLI `Command` (such as `claude`, `opencode`, `agy`) in the OS sandbox
/// (including mandatory macOS database isolation during runs, except around Codex, which gets
/// [`codex_profile`]), preserving network access, working directory, environment
/// variables, and stdio piping while confining filesystem writes to `workspace_root`,
/// `extra_writable`, and the vendor CLI's own state directories.
pub fn sandbox_external_cli_command(
    mut cmd: std::process::Command,
    binary: &str,
    workspace_root: &Path,
) -> Result<std::process::Command, String> {
    let cfg = global_sandbox();
    let vendor = Path::new(binary).file_name().unwrap_or_default();
    // The rules of a vendor can let a command through that Dingo never hears of. Codex has such a
    // sandbox itself.
    let only_reads = cfg.mode != SandboxMode::ReadOnly
        && vendor != "codex"
        && crate::tools::current_run_context()
            .is_some_and(|ctx| crate::providers::modes::only_reads(&ctx))
        && can_confine();
    let has_private = !cfg.private.is_empty();
    if cfg.mode == SandboxMode::Off && !only_reads && !needs_database_guard() && !has_private {
        return Ok(cmd);
    }
    let own_profile = std::ffi::OsString::from(format!("default_permissions=\"{CODEX_PROFILE}\""));
    let mut first = cmd.get_args();
    if cfg!(target_os = "macos")
        && first.next().is_some_and(|arg| arg == "-c")
        && first.next().is_some_and(|arg| arg == own_profile)
    {
        // Its commands have a sandbox, but Codex itself has none, and macOS cannot start one
        // sandbox in another.
        if has_private {
            return Err("Codex works with private folders only with full access. Then Dingo's own sandbox closes them. In its other modes Codex itself runs outside of a sandbox. Nothing was started. Choose full access for Codex, or another agent.".to_owned());
        }
        return Ok(cmd);
    }
    ensure_sandbox_supported(cfg.mode)?;

    // The CLI still has to keep its session, and its MCP servers use the caches.
    let scratch = std::env::temp_dir();
    let build_dirs = crate::tools::current_run_context()
        .map(|ctx| BuildDirs::of(&ctx.project_root, workspace_root))
        .unwrap_or_default();
    let (mode, workspace_root, mut writable) = if only_reads {
        let home = crate::config::user_home_dir().unwrap_or_default();
        let caches = default_toolchain_writable(&home, &cargo_home(&home));
        (SandboxMode::WorkspaceWrite, scratch.as_path(), caches)
    } else {
        (cfg.mode, workspace_root, cfg.extra_writable.clone())
    };
    build_dirs.allow_in(&mut writable);
    if let Some(home) = crate::config::user_home_dir() {
        let state = cli_state_writable_paths(&home, binary);
        // A CLI makes its own folder at its first start, but not the one around it.
        for folder in state.iter().filter_map(|path| path.parent()) {
            let _ = std::fs::create_dir_all(folder);
        }
        writable.extend(state);
    }

    let program = cmd.get_program().to_string_lossy().into_owned();
    let args: Vec<String> = cmd
        .get_args()
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    #[cfg_attr(not(target_os = "macos"), allow(unused_mut))]
    let (wrapped_prog, mut wrapped_args) = try_wrap_command_with_denied_exec(
        mode,
        SandboxNetwork::Allow,
        workspace_root,
        &writable,
        &program,
        &args,
        &[],
    )?;

    // The profile follows `-p`. With the sandbox off, the CLI's own question to the user counts.
    #[cfg(target_os = "macos")]
    if let (true, Some(profile)) = (mode != SandboxMode::Off, wrapped_args.get_mut(1)) {
        let mut roots = vec![workspace_root.to_path_buf()];
        // The user may have opened a whole repository, such as the one of a worktree.
        let opened = writable.iter().filter(|root| root.join(".git").exists());
        roots.extend(opened.cloned());
        let home = crate::config::user_home_dir();
        profile.push_str(&rights_rules(&roots, home.as_deref()));
    }

    if wrapped_prog != program {
        let mut rebuilt = std::process::Command::new(wrapped_prog);
        rebuilt.args(wrapped_args);
        if let Some(dir) = cmd.get_current_dir() {
            rebuilt.current_dir(dir);
        } else {
            rebuilt.current_dir(workspace_root);
        }
        for (k, v) in cmd.get_envs() {
            match v {
                Some(val) => {
                    rebuilt.env(k, val);
                }
                None => {
                    rebuilt.env_remove(k);
                }
            }
        }
        rebuilt
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        cmd = rebuilt;
    }

    apply_process_sandbox(&mut cmd, mode, workspace_root, &writable);
    Ok(cmd)
}

/// Whether this system can keep a program from writing files.
fn can_confine() -> bool {
    match std::env::consts::OS {
        "macos" => sandbox_exec_available(),
        "linux" => std::fs::read_to_string("/sys/kernel/security/lsm")
            .is_ok_and(|modules| modules.contains("landlock")),
        _ => false,
    }
}

/// One line for the output of a failed command that the sandbox may have blocked, naming the
/// sandbox and the setting that allows more. The OS reports a blocked write like any other
/// permission error, so without it the user has no reason to suspect the sandbox.
pub fn denial_hint(mode: SandboxMode, output: &str) -> Option<&'static str> {
    let output = output.to_ascii_lowercase();
    if !["operation not permitted", "permission denied"]
        .iter()
        .any(|error| output.contains(error))
    {
        return None;
    }
    match mode {
        SandboxMode::Off => None,
        SandboxMode::WorkspaceWrite => Some(
            "[sandbox] Dingo's sandbox may have blocked this: commands can write only to the workspace, temporary files, and dependency caches. The user can allow another path with `sandbox_extra_writable` under [defaults] in ~/.dingo/config.toml.",
        ),
        SandboxMode::ReadOnly => Some(
            "[sandbox] Dingo's sandbox may have blocked this: with `sandbox = \"read_only\"` commands can write only temporary files.",
        ),
    }
}

/// Prepares `cmd` to run in the sandbox: points uv at the cache Dingo keeps for sandboxed
/// commands when `extra_writable` grants it, then applies the restrictions of
/// [`restrict_child`].
pub fn apply_process_sandbox(
    cmd: &mut std::process::Command,
    mode: SandboxMode,
    workspace_root: &Path,
    extra_writable: &[PathBuf],
) {
    if mode == SandboxMode::WorkspaceWrite {
        if let Some(cache) = extra_writable.iter().find(|path| path.ends_with(UV_CACHE)) {
            cmd.env("UV_CACHE_DIR", cache);
        }
    }
    restrict_child(cmd, mode, workspace_root, extra_writable);
}

/// Applies in-process OS sandbox restrictions to `cmd` before `exec`.
///
/// On Linux this installs a Landlock ABI v1 filesystem ruleset (`pre_exec`) and fails the
/// spawn when the kernel cannot enforce it; on macOS sandboxing is already applied via
/// [`wrap_command`] (`sandbox-exec`), so this is a no-op. Other platforms reject sandboxed
/// execution in [`ensure_sandbox_supported`].
#[cfg(not(target_os = "linux"))]
fn restrict_child(
    _cmd: &mut std::process::Command,
    _mode: SandboxMode,
    _workspace_root: &Path,
    _extra_writable: &[PathBuf],
) {
}

#[cfg(target_os = "linux")]
fn restrict_child(
    cmd: &mut std::process::Command,
    mode: SandboxMode,
    workspace_root: &Path,
    extra_writable: &[PathBuf],
) {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::process::CommandExt;

    if mode == SandboxMode::Off {
        return;
    }

    let writable: Vec<(CString, bool)> =
        landlock_writable_paths(mode, workspace_root, extra_writable)
            .into_iter()
            .filter_map(|p| {
                let is_dir = p.is_dir();
                let cstr = CString::new(p.as_os_str().as_bytes()).ok()?;
                Some((cstr, is_dir))
            })
            .collect();
    let root_cstr = CString::new("/").expect("static root path");

    // SAFETY: only async-signal-safe syscalls (prctl, open, syscall, close) run inside pre_exec.
    unsafe {
        cmd.pre_exec(move || linux_landlock::enforce(&root_cstr, &writable));
    }
}

#[cfg(target_os = "linux")]
mod linux_landlock {
    use std::ffi::CStr;

    // Landlock ABI v1 access flags (include/uapi/linux/landlock.h).
    const ACCESS_FS_EXECUTE: u64 = 1 << 0;
    const ACCESS_FS_WRITE_FILE: u64 = 1 << 1;
    const ACCESS_FS_READ_FILE: u64 = 1 << 2;
    const ACCESS_FS_READ_DIR: u64 = 1 << 3;
    const ACCESS_FS_REMOVE_DIR: u64 = 1 << 4;
    const ACCESS_FS_REMOVE_FILE: u64 = 1 << 5;
    const ACCESS_FS_MAKE_CHAR: u64 = 1 << 6;
    const ACCESS_FS_MAKE_DIR: u64 = 1 << 7;
    const ACCESS_FS_MAKE_REG: u64 = 1 << 8;
    const ACCESS_FS_MAKE_SOCK: u64 = 1 << 9;
    const ACCESS_FS_MAKE_FIFO: u64 = 1 << 10;
    const ACCESS_FS_MAKE_BLOCK: u64 = 1 << 11;
    const ACCESS_FS_MAKE_SYM: u64 = 1 << 12;

    const HANDLED_ACCESS_FS_V1: u64 = ACCESS_FS_EXECUTE
        | ACCESS_FS_WRITE_FILE
        | ACCESS_FS_READ_FILE
        | ACCESS_FS_READ_DIR
        | ACCESS_FS_REMOVE_DIR
        | ACCESS_FS_REMOVE_FILE
        | ACCESS_FS_MAKE_CHAR
        | ACCESS_FS_MAKE_DIR
        | ACCESS_FS_MAKE_REG
        | ACCESS_FS_MAKE_SOCK
        | ACCESS_FS_MAKE_FIFO
        | ACCESS_FS_MAKE_BLOCK
        | ACCESS_FS_MAKE_SYM;

    const READ_ONLY_ACCESS: u64 = ACCESS_FS_EXECUTE | ACCESS_FS_READ_FILE | ACCESS_FS_READ_DIR;
    const FILE_WRITE_ACCESS: u64 = ACCESS_FS_READ_FILE | ACCESS_FS_WRITE_FILE | ACCESS_FS_EXECUTE;
    const RULE_PATH_BENEATH: u32 = 1;

    #[repr(C)]
    struct RulesetAttr {
        handled_access_fs: u64,
    }

    #[repr(C, packed)]
    struct PathBeneathAttr {
        allowed_access: u64,
        parent_fd: i32,
    }

    unsafe fn add_path_rule(
        ruleset_fd: i32,
        path: &CStr,
        allowed_access: u64,
    ) -> std::io::Result<()> {
        let fd = libc::open(path.as_ptr(), libc::O_PATH | libc::O_CLOEXEC);
        if fd < 0 {
            // Missing allowlisted paths are harmless (e.g. nonexistent device/scratch path),
            // but the root ruleset path is not a rule and is handled by the caller.
            return Ok(());
        }
        let rule = PathBeneathAttr {
            allowed_access,
            parent_fd: fd,
        };
        let rc = libc::syscall(
            libc::SYS_landlock_add_rule,
            ruleset_fd,
            RULE_PATH_BENEATH,
            &rule as *const PathBeneathAttr,
            0u32,
        );
        let err = if rc == 0 {
            None
        } else {
            Some(std::io::Error::last_os_error())
        };
        libc::close(fd);
        match err {
            Some(err) => Err(err),
            None => Ok(()),
        }
    }

    /// Landlock enforcement used in `pre_exec`. Returns an error instead of degrading to
    /// unsandboxed execution when the kernel cannot enforce the requested ruleset.
    pub(super) unsafe fn enforce(
        root: &CStr,
        writable: &[(std::ffi::CString, bool)],
    ) -> std::io::Result<()> {
        if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0 {
            return Err(sandbox_unavailable_error());
        }
        let attr = RulesetAttr {
            handled_access_fs: HANDLED_ACCESS_FS_V1,
        };
        let ruleset_fd = libc::syscall(
            libc::SYS_landlock_create_ruleset,
            &attr as *const RulesetAttr,
            std::mem::size_of::<RulesetAttr>(),
            0u32,
        ) as i32;
        if ruleset_fd < 0 {
            return Err(sandbox_unavailable_error());
        }
        let mut result = add_path_rule(ruleset_fd, root, READ_ONLY_ACCESS);
        if result.is_ok() {
            for (path, is_dir) in writable {
                let access = if *is_dir {
                    HANDLED_ACCESS_FS_V1
                } else {
                    FILE_WRITE_ACCESS
                };
                if let Err(err) = add_path_rule(ruleset_fd, path, access) {
                    result = Err(err);
                    break;
                }
            }
        }
        if result.is_ok() {
            let rc = libc::syscall(libc::SYS_landlock_restrict_self, ruleset_fd, 0u32);
            if rc != 0 {
                result = Err(std::io::Error::last_os_error());
            }
        }
        libc::close(ruleset_fd);
        result
    }

    unsafe fn sandbox_unavailable_error() -> std::io::Error {
        let err = std::io::Error::last_os_error();
        std::io::Error::new(
            err.kind(),
            format!("required sandbox cannot be enforced (Landlock unavailable): {err}"),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "macos")]
    #[test]
    fn codex_gets_a_profile_that_closes_the_database_and_the_network() {
        let _lock = crate::CARGO_TARGET_ENV_LOCK
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        let _env = CargoTargetEnvGuard::set(None);
        let data = std::env::temp_dir().join(format!("dingo-profile-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&data).unwrap();
        let extra = data.join("extra \"quoted\"");
        std::fs::create_dir_all(&extra).unwrap();
        let project = data.join("project");
        std::fs::write(data.join("Cargo.toml"), "").unwrap();
        let profile = |mode, may_write| {
            let _sandbox = enter_sandbox(mode, vec![extra.clone()], SandboxNetwork::Allow);
            let text = codex_profile(&data, &data, may_write, &BuildDirs::of(&project, &data))
                .unwrap()
                .join("\n");
            let parsed: toml::Table = text.parse().unwrap();
            assert_eq!(parsed["default_permissions"].as_str(), Some(CODEX_PROFILE));
            parsed["permissions"][CODEX_PROFILE].clone()
        };
        let extra = canonicalize(&extra).to_str().unwrap().to_owned();
        let writes = profile(SandboxMode::Off, true);
        assert_eq!(writes["extends"].as_str(), Some(":workspace"));
        assert_eq!(writes["network"]["enabled"].as_bool(), Some(false));
        assert_eq!(writes["filesystem"][&extra].as_str(), Some("write"));
        let target = canonicalize(&data).join("target");
        let target = target.to_str().unwrap().to_owned();
        assert_eq!(writes["filesystem"][&target].as_str(), Some("write"));
        let rights = canonicalize(&data).join(".mcp.json");
        let rights = rights.to_str().unwrap();
        assert!(writes["filesystem"].get(rights).is_none());
        let confined = profile(SandboxMode::WorkspaceWrite, true);
        assert_eq!(confined["filesystem"][rights].as_str(), Some("read"));
        for reads in [
            profile(SandboxMode::Off, false),
            profile(SandboxMode::ReadOnly, true),
        ] {
            assert_eq!(reads["extends"].as_str(), Some(":read-only"));
            assert!(reads["filesystem"].get(&extra).is_none());
            for file in database_files(&data).unwrap() {
                let file = file.to_str().unwrap();
                assert_eq!(reads["filesystem"][file].as_str(), Some("deny"), "{file}");
            }
        }
        std::fs::remove_dir_all(&data).unwrap();
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn the_rules_for_rights_name_the_right_files_and_compile() {
        let base = std::env::temp_dir().join(format!("dingo (rights)+{}", uuid::Uuid::new_v4()));
        let (root, home) = (base.join("my \"proj\""), base.join("home"));
        for dir in [&root, &home.join(".claude")] {
            std::fs::create_dir_all(dir).unwrap();
        }
        let rules_now = || rights_rules(std::slice::from_ref(&root), Some(&home));
        let denied = |rules: &str, path: &Path| {
            rules
                .lines()
                .filter_map(|rule| {
                    rule.strip_prefix("(deny file-write* (regex #\"")?
                        .strip_suffix("\"))")
                })
                .any(|rule| {
                    regex::Regex::new(rule)
                        .unwrap()
                        .is_match(path.to_str().unwrap())
                })
        };
        let (real_root, real_home) = (canonicalize(&root), canonicalize(&home));

        // Before there is a repository, `git init` works. So does the first start of Codex.
        let rules = rules_now();
        for open in [".git", ".git/config", ".git/hooks/pre-commit.sample"] {
            assert!(!denied(&rules, &real_root.join(open)), "{open}");
        }
        assert!(!denied(&rules, &real_home.join(".codex")));
        assert!(denied(&rules, &real_home.join(".codex/config.toml")));

        crate::workspace::run_git(&root, &["init", "-q"]).unwrap();
        let rules = rules_now();
        for file in [
            ".mcp.json",
            ".MCP.json",
            ".claude",
            ".claude/settings.json",
            ".Claude/Settings.local.json",
            ".claude/hooks/a/b.sh",
            ".codex/config.toml",
            ".codex/hooks.json",
            ".codex/rules/default.rules",
            ".dingo/config.toml",
            ".git",
            ".git/config",
            ".git/hooks",
            ".git/hooks/pre-commit",
        ] {
            assert!(denied(&rules, &real_root.join(file)), "{file}");
        }
        for file in [
            "",
            "src/lib.rs",
            "node_modules/x/.claude/settings.json",
            "xmcp.json",
            ".claude/agents/a.md",
            ".gitignore",
            ".git/index.lock",
            ".git/config.lock",
            ".git/HEAD",
            ".git/refs/heads/hooks",
            ".git/worktrees/x/HEAD",
        ] {
            assert!(!denied(&rules, &real_root.join(file)), "{file}");
        }
        for file in [".claude/settings.json", ".gitconfig", ".config/git/config"] {
            assert!(denied(&rules, &real_home.join(file)), "{file}");
        }
        for file in [
            ".claude.json",
            ".claude/projects/x/session.jsonl",
            ".codex/sessions/a",
        ] {
            assert!(!denied(&rules, &real_home.join(file)), "{file}");
        }

        // 65 is a profile that does not compile. Inside another sandbox a good one ends with 71.
        let profile = format!("(version 1)\n(allow default)\n{rules}");
        let tried = std::process::Command::new(SANDBOX_EXEC)
            .args(["-p", &profile, "/usr/bin/true"])
            .output()
            .unwrap();
        assert!(matches!(tried.status.code(), Some(0 | 71)), "{tried:?}");
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn off_profile_is_permissive() {
        let profile = build_profile(
            SandboxMode::Off,
            SandboxNetwork::Allow,
            Path::new("/x"),
            &[],
        );
        assert!(profile.starts_with("(version 1)\n(allow default)\n"));
        assert!(!profile.contains("(deny file-write*)"));
    }

    #[test]
    fn workspace_write_profile_allows_workspace_and_scratch() {
        let profile = build_profile(
            SandboxMode::WorkspaceWrite,
            SandboxNetwork::Allow,
            Path::new("/does/not/exist/ws"),
            &[],
        );
        assert!(profile.contains("(version 1)\n(allow default)\n(deny file-write*)\n"));
        assert!(profile.contains("(allow file-write* (subpath \"/does/not/exist/ws\"))\n"));
        // `/tmp` is a symlink on macOS; the profile always carries the resolved path.
        assert!(profile.contains("(allow file-write* (subpath \"/private/tmp\"))\n"));
        assert!(profile.contains("(allow file-write* (subpath \"/private/var/folders\"))\n"));
        assert!(profile.contains("(allow file-write* (literal \"/dev/null\"))\n"));
        assert!(profile.contains("(allow file-write* (literal \"/dev/tty\"))\n"));
    }

    #[test]
    fn landlock_writable_paths_respect_mode() {
        assert!(landlock_writable_paths(SandboxMode::Off, Path::new("/ws"), &[]).is_empty());

        let ro = landlock_writable_paths(
            SandboxMode::ReadOnly,
            Path::new("/ws"),
            &[PathBuf::from("/extra")],
        );
        assert!(!ro.iter().any(|p| p == Path::new("/ws")));
        assert!(!ro.iter().any(|p| p == Path::new("/extra")));
        assert!(ro.iter().any(|p| p == Path::new("/tmp")));
        assert!(ro.iter().any(|p| p == Path::new("/dev/null")));

        let ww = landlock_writable_paths(
            SandboxMode::WorkspaceWrite,
            Path::new("/does/not/exist/ws"),
            &[PathBuf::from("/does/not/exist/extra")],
        );
        assert!(ww.iter().any(|p| p == Path::new("/does/not/exist/ws")));
        assert!(ww.iter().any(|p| p == Path::new("/does/not/exist/extra")));
        assert!(ww.iter().any(|p| p == Path::new("/tmp")));
    }

    #[test]
    fn a_cli_may_write_its_own_state() {
        let home = std::env::temp_dir().join(format!("dingo-cli-state-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(home.join(".claude")).expect("create .claude");
        std::fs::create_dir_all(home.join(".config/opencode")).expect("create opencode");

        let claude_paths = cli_state_writable_paths(&home, "/usr/local/bin/claude");
        assert!(claude_paths.contains(&home.join(".claude")));

        let opencode_paths = cli_state_writable_paths(&home, "opencode");
        assert!(opencode_paths.contains(&home.join(".config/opencode")));

        assert!(cli_state_writable_paths(&home, "unknown-cli").is_empty());
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn deny_network_profile_includes_deny_network_rule() {
        let profile = build_profile(
            SandboxMode::WorkspaceWrite,
            SandboxNetwork::Deny,
            Path::new("/ws"),
            &[],
        );
        assert!(profile.contains("(deny file-write*)\n(deny network*)\n"));

        let allowed = build_profile(
            SandboxMode::WorkspaceWrite,
            SandboxNetwork::Allow,
            Path::new("/ws"),
            &[],
        );
        assert!(!allowed.contains("(deny network*)"));
    }

    #[test]
    fn read_only_profile_omits_workspace_and_extra_writable() {
        let extra = PathBuf::from("/does/not/exist/extra");
        let profile = build_profile(
            SandboxMode::ReadOnly,
            SandboxNetwork::Allow,
            Path::new("/does/not/exist/ws"),
            &[extra],
        );
        assert!(profile.contains("(deny file-write*)\n"));
        assert!(!profile.contains("/does/not/exist/ws"));
        assert!(!profile.contains("/does/not/exist/extra"));
        assert!(profile.contains("(allow file-write* (subpath \"/private/tmp\"))\n"));
        assert!(profile.contains("(allow file-write* (literal \"/dev/null\"))\n"));
    }

    #[test]
    fn workspace_write_profile_includes_extra_writable() {
        let profile = build_profile(
            SandboxMode::WorkspaceWrite,
            SandboxNetwork::Allow,
            Path::new("/does/not/exist/ws"),
            &[PathBuf::from("/does/not/exist/extra")],
        );
        assert!(profile.contains("(allow file-write* (subpath \"/does/not/exist/extra\"))\n"));
    }

    #[test]
    fn profile_escapes_quotes_in_paths() {
        let profile = build_profile(
            SandboxMode::WorkspaceWrite,
            SandboxNetwork::Allow,
            Path::new("/a\"b"),
            &[PathBuf::from("/c\"d")],
        );
        assert!(profile.contains("(allow file-write* (subpath \"/a\\\"b\"))\n"));
        assert!(profile.contains("(allow file-write* (subpath \"/c\\\"d\"))\n"));
    }

    #[test]
    fn profile_denies_exec_of_agent_cli_paths() {
        let denied = vec![
            PathBuf::from("/does/not/exist/bin/claude"),
            PathBuf::from("/does/not/exist/bin/opencode"),
        ];
        let profile = build_profile_with_denied_exec(
            SandboxMode::WorkspaceWrite,
            SandboxNetwork::Allow,
            Path::new("/ws"),
            &[],
            &denied,
        );
        assert!(profile.contains("(deny process-exec (literal \"/does/not/exist/bin/claude\"))\n"));
        assert!(
            profile.contains("(deny process-exec (literal \"/does/not/exist/bin/opencode\"))\n")
        );
        // The deny must come after `(allow default)`, since the last matching rule wins.
        let allow_at = profile.find("(allow default)").expect("allow default");
        let deny_at = profile
            .find("(deny process-exec")
            .expect("deny process-exec");
        assert!(deny_at > allow_at);

        // No deny rules when the list is empty.
        let plain = build_profile(
            SandboxMode::WorkspaceWrite,
            SandboxNetwork::Allow,
            Path::new("/ws"),
            &[],
        );
        assert!(!plain.contains("(deny process-exec"));
    }

    #[test]
    fn sandbox_off_is_always_supported() {
        assert!(ensure_sandbox_supported(SandboxMode::Off).is_ok());
    }

    #[test]
    fn try_wrap_off_returns_unchanged() {
        let args = vec!["-c".to_owned(), "echo hi".to_owned()];
        let (program, wrapped) = try_wrap_command_with_denied_exec(
            SandboxMode::Off,
            SandboxNetwork::Allow,
            Path::new("/x"),
            &[],
            "sh",
            &args,
            &[],
        )
        .expect("off mode");
        assert_eq!(program, "sh");
        assert_eq!(wrapped, args);
    }

    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    #[test]
    fn required_sandbox_fails_closed_when_platform_unsupported() {
        for mode in [SandboxMode::ReadOnly, SandboxMode::WorkspaceWrite] {
            assert!(ensure_sandbox_supported(mode).is_err());
            assert!(wrap_shell_command(
                mode,
                SandboxNetwork::Allow,
                Path::new("/ws"),
                &[],
                "cmd.exe",
                &["/D".to_owned(), "/C".to_owned(), "echo hi".to_owned()],
            )
            .is_err());
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_network_deny_fails_closed() {
        let err = try_wrap_command_with_denied_exec(
            SandboxMode::ReadOnly,
            SandboxNetwork::Deny,
            Path::new("/ws"),
            &[],
            "sh",
            &["-c".to_owned(), "echo hi".to_owned()],
            &[],
        )
        .expect_err("network deny must not silently degrade on Linux");
        assert!(
            err.contains("network deny is not supported on Linux"),
            "{err}"
        );
    }

    #[test]
    fn wrap_command_off_returns_unchanged() {
        let args = vec!["-c".to_owned(), "echo hi".to_owned()];
        let (program, wrapped) = wrap_command(
            SandboxMode::Off,
            SandboxNetwork::Allow,
            Path::new("/x"),
            &[],
            "sh",
            &args,
        );
        assert_eq!(program, "sh");
        assert_eq!(wrapped, args);
    }

    #[test]
    fn default_toolchain_writable_skips_tools_that_are_not_installed() {
        let home = std::env::temp_dir().join(format!("dingo-sandbox-home-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(home.join(".m2")).expect("create .m2");
        std::fs::create_dir_all(home.join("cargo")).expect("create cargo home");
        let home = home.canonicalize().expect("canonical home");

        assert_eq!(
            default_toolchain_writable(&home, &home.join("cargo")),
            vec![
                home.join("cargo/registry"),
                home.join("cargo/git"),
                home.join("cargo/.package-cache"),
                home.join("cargo/.package-cache-mutate"),
                home.join(".m2/repository"),
            ]
        );

        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn shared_cache_grants_only_what_the_users_tools_need() {
        let dir = std::env::temp_dir().join(format!("dingo-shared-cache-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("ccache")).expect("existing cache");
        assert_eq!(
            shared_caches(&dir, |program| program == "go"),
            vec![dir.join("ccache"), dir.join("go-build")]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn escape_path_str_escapes_backslashes_before_quotes() {
        assert_eq!(
            escape_path_str(r#"/tmp/a\"(allow default)"#),
            r#"/tmp/a\\\"(allow default)"#
        );
        let profile = build_profile(
            SandboxMode::WorkspaceWrite,
            SandboxNetwork::Allow,
            Path::new(r#"/tmp/evil\"(allow file-write*)"#),
            &[],
        );
        assert!(profile.contains(r#"(subpath "/tmp/evil\\\"(allow file-write*)")"#));
    }

    #[test]
    fn enter_sandbox_restores_previous_config_on_drop() {
        set_global_sandbox(SandboxMode::ReadOnly, vec![], SandboxNetwork::Deny);
        {
            let _guard = enter_sandbox(
                SandboxMode::WorkspaceWrite,
                vec![PathBuf::from("/tmp/x")],
                SandboxNetwork::Allow,
            );
            assert_eq!(global_sandbox().mode, SandboxMode::WorkspaceWrite);
            assert_eq!(global_sandbox().network, SandboxNetwork::Allow);
        }
        assert_eq!(global_sandbox().mode, SandboxMode::ReadOnly);
        assert_eq!(global_sandbox().network, SandboxNetwork::Deny);
        set_global_sandbox(SandboxMode::Off, vec![], SandboxNetwork::Allow);
    }

    #[test]
    fn expand_tilde_handles_bare_and_prefixed() {
        let home = Path::new("/Users/alice");
        assert_eq!(expand_tilde(home, "~"), PathBuf::from("/Users/alice"));
        assert_eq!(
            expand_tilde(home, "~/foo/bar"),
            PathBuf::from("/Users/alice/foo/bar")
        );
        assert_eq!(expand_tilde(home, "/abs/path"), PathBuf::from("/abs/path"));
        assert_eq!(expand_tilde(home, "rel/path"), PathBuf::from("rel/path"));
    }

    #[test]
    fn extra_writable_paths_adds_toolchain_only_in_workspace_write() {
        let home = std::env::temp_dir().join(format!("dingo-sandbox-ew-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(home.join(".m2")).expect("create .m2");
        let home = home.canonicalize().expect("canonical home");

        let configured = vec!["~/extra".to_owned(), "/abs/other".to_owned()];
        let ww = extra_writable_paths(
            &home,
            &home.join("data"),
            &configured,
            SandboxMode::WorkspaceWrite,
        );
        assert!(ww.contains(&home.join("extra")));
        assert!(ww.contains(&PathBuf::from("/abs/other")));
        assert!(ww.contains(&home.join(".m2/repository")));

        let ro = extra_writable_paths(
            &home,
            &home.join("data"),
            &configured,
            SandboxMode::ReadOnly,
        );
        assert!(ro.contains(&home.join("extra")));
        assert!(!ro.contains(&home.join(".m2/repository")));

        let _ = std::fs::remove_dir_all(&home);
    }

    struct CargoTargetEnvGuard {
        previous: Option<std::ffi::OsString>,
    }

    impl CargoTargetEnvGuard {
        fn set(value: Option<&str>) -> Self {
            let previous = std::env::var_os("CARGO_TARGET_DIR");
            match value {
                Some(val) => std::env::set_var("CARGO_TARGET_DIR", val),
                None => std::env::remove_var("CARGO_TARGET_DIR"),
            }
            Self { previous }
        }
    }

    impl Drop for CargoTargetEnvGuard {
        fn drop(&mut self) {
            match &self.previous {
                Some(val) => std::env::set_var("CARGO_TARGET_DIR", val),
                None => std::env::remove_var("CARGO_TARGET_DIR"),
            }
        }
    }

    #[test]
    fn sandbox_profile_allows_cargo_target_dir_when_set() {
        let _lock = crate::CARGO_TARGET_ENV_LOCK
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        let target = std::env::temp_dir().join("dingo-shared-cargo-target-test");
        let target_str = target.to_string_lossy().into_owned();
        let _env = CargoTargetEnvGuard::set(Some(&target_str));

        let profile = build_profile(
            SandboxMode::WorkspaceWrite,
            SandboxNetwork::Allow,
            Path::new("/ws"),
            &[],
        );
        let escaped = target_str.replace('\\', r"\\");
        let expected = format!("(allow file-write* (subpath \"{escaped}\"))\n");
        assert!(
            profile.contains(&expected),
            "profile should allow CARGO_TARGET_DIR, got:\n{profile}"
        );

        let landlock = landlock_writable_paths(SandboxMode::WorkspaceWrite, Path::new("/ws"), &[]);
        assert!(landlock.contains(&target));
    }
}
