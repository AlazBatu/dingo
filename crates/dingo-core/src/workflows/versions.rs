//! Workflow editing, optimistic revision checks, and per-project version history.
//!
//! Editing always writes the project-scoped `.dingo/workflows/<name>.toml`; built-in and
//! global definitions are treated as read-only parents that must be copied explicitly.
//! History is stored outside the project under `data_dir` so a rollback never touches
//! unrelated files and can itself be rolled back ("restore as a new write").

use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::config::{user_home_dir, validate_role_name};

use super::{collect_all_workflows_with, validate_workflow, WorkflowSpec};

/// Maximum number of historical versions retained per workflow.
pub const MAX_WORKFLOW_VERSIONS: usize = 50;
const SOURCE_PROJECT: &str = "project";

/// One historical workflow definition.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkflowVersion {
    pub id: String,
    pub saved_at_ms: u64,
    pub description: String,
}

/// Effective workflow definition plus its source, revision, and history.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkflowDetail {
    pub spec: WorkflowSpec,
    pub source: String,
    pub revision: String,
    pub versions: Vec<WorkflowVersion>,
}

/// Editing errors carrying an HTTP-style status code for CLI/web surfaces.
#[derive(Debug)]
pub enum EditError {
    /// Caller supplied an invalid name, version id, or workflow definition (400).
    Invalid(String),
    /// Workflow or requested version does not exist (404).
    NotFound(String),
    /// Optimistic revision mismatch, missing copy flag, or unsafe existing file (409).
    Conflict(String),
    /// Filesystem or serialization failure (500).
    Internal(String),
}

impl EditError {
    /// HTTP-style status code for this error.
    pub fn status(&self) -> u16 {
        match self {
            Self::Invalid(_) => 400,
            Self::NotFound(_) => 404,
            Self::Conflict(_) => 409,
            Self::Internal(_) => 500,
        }
    }
}

impl fmt::Display for EditError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Invalid(message)
            | Self::NotFound(message)
            | Self::Conflict(message)
            | Self::Internal(message) => f.write_str(message),
        }
    }
}

impl std::error::Error for EditError {}

impl From<std::io::Error> for EditError {
    fn from(err: std::io::Error) -> Self {
        Self::Internal(err.to_string())
    }
}

/// Loads the effective workflow and its history.
///
/// `name` is case-insensitive, matching [`super::load_workflow`]. The `source` field is one of
/// `"built-in"`, `"global"`, or `"project"`. History is scoped to the canonical project path.
pub fn workflow_detail(
    project_root: &Path,
    data_dir: &Path,
    name: &str,
) -> Result<WorkflowDetail, EditError> {
    let name_lower = validated_name(name)?;
    let project = canonical_existing(project_root)?;
    let current = resolve_current(&project, &name_lower)?
        .ok_or_else(|| EditError::NotFound(format!("workflow '{name}' was not found")))?;
    let revision = revision_of(&current.0)?;
    let versions = match canonical_if_exists(data_dir) {
        Some(data) => list_versions(&version_dir(&data, &project, &name_lower))?,
        None => Vec::new(),
    };
    Ok(WorkflowDetail {
        spec: current.0,
        source: current.1,
        revision,
        versions,
    })
}

/// Saves a validated project-scoped workflow.
///
/// The current effective revision must equal `expected_revision` (pass `""` or `"0"` when the
/// workflow does not exist yet). If the effective definition is `built-in` or `global`, the
/// caller must pass `copy_to_project = true` to shadow it; global files are never modified.
/// The previous effective definition is snapshotted into history before writing.
pub fn save_workflow(
    project_root: &Path,
    data_dir: &Path,
    spec: &WorkflowSpec,
    expected_revision: &str,
    copy_to_project: bool,
) -> Result<WorkflowDetail, EditError> {
    validate_spec(spec)?;
    let name_lower = validated_name(&spec.name)?;

    let project = canonical_existing(project_root)?;
    let data = canonical_or_create(data_dir)?;
    let _lock = FileLock::acquire(&lock_path(&data, &project, &name_lower))?;

    let workflows_dir = project.join(".dingo").join("workflows");
    let target = resolve_target_path(&project, &workflows_dir, &name_lower)?;
    let existing = inspect_project_target(&target, &name_lower)?;

    let current = resolve_current(&project, &name_lower)?;
    let current_revision = current
        .as_ref()
        .map(|(spec, _)| revision_of(spec))
        .transpose()?;
    check_expected_revision(current_revision.as_deref(), expected_revision)?;

    if let Some((_, source)) = current.as_ref() {
        if !copy_to_project && source != SOURCE_PROJECT {
            return Err(EditError::Conflict(format!(
                "workflow '{name_lower}' currently comes from {source}; pass copy_to_project=true to override it in this project"
            )));
        }
        if source == SOURCE_PROJECT && existing.is_none() {
            return Err(EditError::Conflict(format!(
                "workflow '{name_lower}' resolved to a project file that could not be read safely"
            )));
        }
    }

    if let Some((prior, _)) = current.as_ref() {
        store_version(&data, &project, &name_lower, prior)?;
    }

    let body = toml::to_string_pretty(spec)
        .map_err(|err| EditError::Internal(format!("failed to serialize workflow TOML: {err}")))?;
    write_atomic(&target, &body)?;

    build_detail(&project, Some(&data), &name_lower)
}

/// Restores `version` as a new project write while keeping the current definition in history.
///
/// `expected_revision` guards against restoring over a definition the caller has not seen.
pub fn revert_workflow(
    project_root: &Path,
    data_dir: &Path,
    name: &str,
    expected_revision: &str,
    version: &str,
) -> Result<WorkflowDetail, EditError> {
    let name_lower = validated_name(name)?;
    let version = validated_version_id(version)?;

    let project = canonical_existing(project_root)?;
    let data = canonical_or_create(data_dir)?;
    let _lock = FileLock::acquire(&lock_path(&data, &project, &name_lower))?;

    let workflows_dir = project.join(".dingo").join("workflows");
    let target = resolve_target_path(&project, &workflows_dir, &name_lower)?;
    let existing = inspect_project_target(&target, &name_lower)?;

    let current = resolve_current(&project, &name_lower)?
        .ok_or_else(|| EditError::NotFound(format!("workflow '{name_lower}' was not found")))?;
    let revision = revision_of(&current.0)?;
    check_expected_revision(Some(&revision), expected_revision)?;

    if current.1 == SOURCE_PROJECT && existing.is_none() {
        return Err(EditError::Conflict(format!(
            "workflow '{name_lower}' resolved to a project file that could not be read safely"
        )));
    }

    let dir = version_dir(&data, &project, &name_lower);
    reject_symlink_ancestors(&data, &dir)?;
    let version_path = dir.join(format!("{version}.toml"));
    match fs::symlink_metadata(&version_path) {
        Ok(meta) if meta.file_type().is_symlink() => {
            return Err(EditError::Invalid(format!(
                "refusing to read symlinked workflow version '{}'",
                version_path.display()
            )));
        }
        Ok(_) => {}
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Err(EditError::NotFound(format!(
                "workflow version '{version}' was not found"
            )));
        }
        Err(err) => return Err(EditError::Internal(err.to_string())),
    }

    let raw = fs::read_to_string(&version_path)?;
    let restored = toml::from_str::<WorkflowSpec>(&raw).map_err(|err| {
        EditError::Conflict(format!(
            "stored workflow version '{version}' is invalid: {err}"
        ))
    })?;
    validate_workflow(&restored).map_err(|err| {
        EditError::Conflict(format!(
            "stored workflow version '{version}' is invalid: {err}"
        ))
    })?;
    if !restored.name.trim().eq_ignore_ascii_case(&name_lower) {
        return Err(EditError::Conflict(format!(
            "stored workflow version '{version}' belongs to '{}'",
            restored.name
        )));
    }

    store_version(&data, &project, &name_lower, &current.0)?;
    let body = toml::to_string_pretty(&restored)
        .map_err(|err| EditError::Internal(format!("failed to serialize workflow TOML: {err}")))?;
    write_atomic(&target, &body)?;

    build_detail(&project, Some(&data), &name_lower)
}

fn build_detail(
    project: &Path,
    data: Option<&Path>,
    name_lower: &str,
) -> Result<WorkflowDetail, EditError> {
    let current = resolve_current(project, name_lower)?
        .ok_or_else(|| EditError::NotFound(format!("workflow '{name_lower}' was not found")))?;
    let revision = revision_of(&current.0)?;
    let versions = match data {
        Some(data) => list_versions(&version_dir(data, project, name_lower))?,
        None => Vec::new(),
    };
    Ok(WorkflowDetail {
        spec: current.0,
        source: current.1,
        revision,
        versions,
    })
}

fn validated_name(name: &str) -> Result<String, EditError> {
    validate_role_name(name)
        .map(|name| name.to_ascii_lowercase())
        .map_err(|_| {
            EditError::Invalid(format!(
                "invalid workflow identifier '{name}': use ASCII letters, digits, '-' or '_'"
            ))
        })
}

fn validated_version_id(version: &str) -> Result<String, EditError> {
    let trimmed = version.trim();
    let valid = !trimmed.is_empty()
        && trimmed.len() <= 128
        && trimmed
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.'))
        && trimmed != "."
        && trimmed != "..";
    if valid {
        Ok(trimmed.to_owned())
    } else {
        Err(EditError::Invalid(format!(
            "invalid workflow version id '{version}'"
        )))
    }
}

fn validate_spec(spec: &WorkflowSpec) -> Result<(), EditError> {
    validate_workflow(spec).map_err(|err| EditError::Invalid(err.to_string()))
}

fn check_expected_revision(current: Option<&str>, expected: &str) -> Result<(), EditError> {
    let expected = expected.trim();
    match (current, expected) {
        (Some(revision), expected) if expected == revision => Ok(()),
        (Some(revision), _) => Err(EditError::Conflict(format!(
            "stale workflow revision: expected '{expected}', current is '{revision}'"
        ))),
        // A missing workflow has no revision; accept the two conventional "new" sentinels.
        (None, "" | "0") => Ok(()),
        (None, _) => Err(EditError::Conflict(format!(
            "stale workflow revision: expected '{expected}', but the workflow does not exist"
        ))),
    }
}

fn resolve_current(
    project_root: &Path,
    name_lower: &str,
) -> Result<Option<(WorkflowSpec, String)>, EditError> {
    let home = user_home_dir();
    let mut map = collect_all_workflows_with(project_root, home.as_deref());
    Ok(map
        .remove(name_lower)
        .map(|(spec, summary)| (spec, summary.source)))
}

fn revision_of(spec: &WorkflowSpec) -> Result<String, EditError> {
    let body = toml::to_string(spec).map_err(|err| {
        EditError::Internal(format!("failed to serialize workflow for revision: {err}"))
    })?;
    Ok(fnv1a_hex(body.as_bytes()))
}

fn canonical_existing(path: &Path) -> Result<PathBuf, EditError> {
    fs::canonicalize(path).map_err(|err| {
        EditError::Internal(format!(
            "failed to resolve directory '{}': {err}",
            path.display()
        ))
    })
}

fn canonical_if_exists(path: &Path) -> Option<PathBuf> {
    fs::canonicalize(path).ok()
}

fn canonical_or_create(path: &Path) -> Result<PathBuf, EditError> {
    fs::create_dir_all(path)?;
    canonical_existing(path)
}

fn fnv1a_hex(bytes: &[u8]) -> String {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{hash:016x}")
}

fn project_key(project: &Path) -> String {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        fnv1a_hex(project.as_os_str().as_bytes())
    }
    #[cfg(not(unix))]
    {
        fnv1a_hex(project.to_string_lossy().as_bytes())
    }
}

fn version_dir(data_dir: &Path, project: &Path, name_lower: &str) -> PathBuf {
    data_dir
        .join("workflow_versions")
        .join(project_key(project))
        .join(name_lower)
}

fn lock_path(data_dir: &Path, project: &Path, name_lower: &str) -> PathBuf {
    data_dir
        .join("workflow_locks")
        .join(format!("{}-{name_lower}.lock", project_key(project)))
}

fn resolve_target_path(
    project: &Path,
    workflows_dir: &Path,
    name_lower: &str,
) -> Result<PathBuf, EditError> {
    // Check the whole chain even when `.dingo` does not exist yet.
    reject_symlink_ancestors(project, &workflows_dir.join(format!("{name_lower}.toml")))?;
    if let Some(existing) = find_project_file(workflows_dir, name_lower)? {
        reject_symlink_ancestors(project, &existing)?;
        return Ok(existing);
    }
    Ok(workflows_dir.join(format!("{name_lower}.toml")))
}

fn find_project_file(workflows_dir: &Path, name_lower: &str) -> Result<Option<PathBuf>, EditError> {
    let entries = match fs::read_dir(workflows_dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(EditError::Internal(err.to_string())),
    };
    let mut found: Option<PathBuf> = None;
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(err) => return Err(EditError::Internal(err.to_string())),
        };
        let path = entry.path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("toml") {
            continue;
        }
        let Some(stem) = path.file_stem().and_then(|stem| stem.to_str()) else {
            continue;
        };
        if !stem.eq_ignore_ascii_case(name_lower) {
            continue;
        }
        if found.is_some() {
            return Err(EditError::Conflict(format!(
                "multiple project files match workflow '{name_lower}' (case-insensitive); remove the duplicate"
            )));
        }
        found = Some(path);
    }
    Ok(found)
}

fn inspect_project_target(
    path: &Path,
    name_lower: &str,
) -> Result<Option<WorkflowSpec>, EditError> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => {
            return Err(EditError::Invalid(format!(
                "refusing to overwrite symlinked workflow '{}'",
                path.display()
            )));
        }
        Ok(meta) if !meta.file_type().is_file() => {
            return Err(EditError::Conflict(format!(
                "workflow path '{}' is not a regular file",
                path.display()
            )));
        }
        Ok(_) => {}
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(EditError::Internal(err.to_string())),
    }

    let raw = fs::read_to_string(path)?;
    let spec = toml::from_str::<WorkflowSpec>(&raw).map_err(|err| {
        EditError::Conflict(format!(
            "refusing to overwrite invalid workflow '{}': {err}",
            path.display()
        ))
    })?;
    validate_workflow(&spec).map_err(|err| {
        EditError::Conflict(format!(
            "refusing to overwrite invalid workflow '{}': {err}",
            path.display()
        ))
    })?;
    if !spec.name.trim().eq_ignore_ascii_case(name_lower) {
        return Err(EditError::Conflict(format!(
            "refusing to overwrite unrelated file '{}' (defines workflow '{}')",
            path.display(),
            spec.name
        )));
    }
    Ok(Some(spec))
}

fn store_version(
    data_dir: &Path,
    project: &Path,
    name_lower: &str,
    spec: &WorkflowSpec,
) -> Result<(), EditError> {
    let dir = version_dir(data_dir, project, name_lower);
    reject_symlink_ancestors(data_dir, &dir)?;
    fs::create_dir_all(&dir)?;
    let id = next_version_id(&dir)?;
    let body = toml::to_string_pretty(spec).map_err(|err| {
        EditError::Internal(format!("failed to serialize workflow version: {err}"))
    })?;
    write_atomic(&dir.join(format!("{id}.toml")), &body)?;
    prune_versions(&dir)?;
    Ok(())
}

fn next_version_id(dir: &Path) -> Result<String, EditError> {
    let millis = now_millis()?;
    for seq in 0u32..1_000_000 {
        let id = format!("{millis:020}-{seq:06}");
        if fs::symlink_metadata(dir.join(format!("{id}.toml"))).is_err() {
            return Ok(id);
        }
    }
    Err(EditError::Internal(
        "too many workflow versions in the same millisecond".to_owned(),
    ))
}

fn now_millis() -> Result<u64, EditError> {
    let duration = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|err| EditError::Internal(format!("system clock error: {err}")))?;
    Ok(duration.as_millis() as u64)
}

fn version_id_millis(id: &str) -> Option<u64> {
    id.split_once('-')?.0.parse::<u64>().ok()
}

fn list_versions(dir: &Path) -> Result<Vec<WorkflowVersion>, EditError> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(EditError::Internal(err.to_string())),
    };
    let mut versions = Vec::new();
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(err) => return Err(EditError::Internal(err.to_string())),
        };
        let path = entry.path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("toml") {
            continue;
        }
        let Some(id) = path.file_stem().and_then(|stem| stem.to_str()) else {
            continue;
        };
        let Some(saved_at_ms) = version_id_millis(id) else {
            continue;
        };
        let Ok(raw) = fs::read_to_string(&path) else {
            continue;
        };
        let Ok(spec) = toml::from_str::<WorkflowSpec>(&raw) else {
            continue;
        };
        if validate_workflow(&spec).is_err() {
            continue;
        }
        versions.push(WorkflowVersion {
            id: id.to_owned(),
            saved_at_ms,
            description: version_description(&spec),
        });
    }
    versions.sort_by(|a, b| {
        b.saved_at_ms
            .cmp(&a.saved_at_ms)
            .then_with(|| b.id.cmp(&a.id))
    });
    versions.truncate(MAX_WORKFLOW_VERSIONS);
    Ok(versions)
}

fn version_description(spec: &WorkflowSpec) -> String {
    let description = spec.description.trim();
    if description.is_empty() {
        format!("version of '{}'", spec.name)
    } else {
        description.to_owned()
    }
}

fn prune_versions(dir: &Path) -> Result<(), EditError> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(EditError::Internal(err.to_string())),
    };
    let mut versions: Vec<(u64, String, PathBuf)> = Vec::new();
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(err) => return Err(EditError::Internal(err.to_string())),
        };
        let path = entry.path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("toml") {
            continue;
        }
        let Some(id) = path.file_stem().and_then(|stem| stem.to_str()) else {
            continue;
        };
        let Some(millis) = version_id_millis(id) else {
            continue;
        };
        versions.push((millis, id.to_owned(), path));
    }
    if versions.len() <= MAX_WORKFLOW_VERSIONS {
        return Ok(());
    }
    versions.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    let excess = versions.len() - MAX_WORKFLOW_VERSIONS;
    for (_, _, path) in versions.into_iter().take(excess) {
        fs::remove_file(&path)?;
    }
    Ok(())
}

/// Rejects writes whose path would pass through an existing symlink below `base`.
pub(super) fn reject_symlink_ancestors(base: &Path, target: &Path) -> Result<(), EditError> {
    let relative = target.strip_prefix(base).map_err(|_| {
        EditError::Invalid(format!(
            "path '{}' escapes '{}'",
            target.display(),
            base.display()
        ))
    })?;
    let mut current = base.to_path_buf();
    for component in relative.components() {
        current.push(component);
        match fs::symlink_metadata(&current) {
            Ok(meta) if meta.file_type().is_symlink() => {
                return Err(EditError::Invalid(format!(
                    "refusing to write through symlink '{}'",
                    current.display()
                )));
            }
            Ok(_) => {}
            Err(_) => break,
        }
    }
    Ok(())
}

/// Writes a file atomically via a sibling temp file plus rename.
pub(super) fn write_atomic(path: &Path, contents: &str) -> Result<(), std::io::Error> {
    let parent = path.parent().ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("path '{}' has no parent directory", path.display()),
        )
    })?;
    fs::create_dir_all(parent)?;
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("workflow");
    let temp = parent.join(format!(".{file_name}.tmp-{}", uuid::Uuid::new_v4()));
    let result = (|| {
        let mut handle = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp)?;
        handle.write_all(contents.as_bytes())?;
        handle.sync_all()?;
        fs::rename(&temp, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result
}

struct FileLock {
    _file: File,
}

impl FileLock {
    fn acquire(path: &Path) -> Result<Self, EditError> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        if let Ok(meta) = fs::symlink_metadata(path) {
            if meta.file_type().is_symlink() {
                return Err(EditError::Internal(format!(
                    "refusing to use symlinked lock '{}'",
                    path.display()
                )));
            }
        }
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)?;
        #[cfg(unix)]
        {
            use std::os::unix::io::AsRawFd;
            let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) };
            if rc != 0 {
                return Err(EditError::Internal(format!(
                    "failed to lock '{}': {}",
                    path.display(),
                    std::io::Error::last_os_error()
                )));
            }
        }
        Ok(Self { _file: file })
    }
}

impl Drop for FileLock {
    fn drop(&mut self) {
        #[cfg(unix)]
        {
            use std::os::unix::io::AsRawFd;
            unsafe {
                libc::flock(self._file.as_raw_fd(), libc::LOCK_UN);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workflows::{load_workflow, WorkflowStep};
    use std::env;

    struct TempDirGuard(PathBuf);

    impl TempDirGuard {
        fn new(prefix: &str) -> Self {
            let dir = env::temp_dir().join(format!("{prefix}-{}", uuid::Uuid::new_v4()));
            fs::create_dir_all(&dir).expect("create temp dir");
            Self(dir)
        }
    }

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn step(id: &str) -> WorkflowStep {
        WorkflowStep {
            id: id.to_owned(),
            role: "worker".to_owned(),
            prompt_template: format!("Do {id}: {{task}}"),
            depends_on: Vec::new(),
            worker: None,
            no_review: true,
            isolated: false,
        }
    }

    fn spec(name: &str, description: &str) -> WorkflowSpec {
        WorkflowSpec {
            name: name.to_owned(),
            description: description.to_owned(),
            steps: vec![step("only")],
        }
    }

    #[test]
    fn save_new_workflow_then_detail_tracks_revision_and_history() {
        let project = TempDirGuard::new("dingo-wf-edit-proj");
        let data = TempDirGuard::new("dingo-wf-edit-data");
        let name = format!("edit-{}", uuid::Uuid::new_v4().simple());

        let saved = save_workflow(&project.0, &data.0, &spec(&name, "first"), "", false)
            .expect("create workflow");
        assert_eq!(saved.source, SOURCE_PROJECT);
        assert!(saved.versions.is_empty());

        let detail = workflow_detail(&project.0, &data.0, &name).expect("detail");
        assert_eq!(detail.spec.description, "first");
        assert_eq!(detail.revision, saved.revision);

        let stale = save_workflow(
            &project.0,
            &data.0,
            &spec(&name, "stale"),
            "deadbeef",
            false,
        )
        .expect_err("stale revision must fail");
        assert_eq!(stale.status(), 409);

        let updated = save_workflow(
            &project.0,
            &data.0,
            &spec(&name, "second"),
            &detail.revision,
            false,
        )
        .expect("update workflow");
        assert_eq!(updated.spec.description, "second");
        assert_eq!(updated.versions.len(), 1);
        assert_eq!(updated.versions[0].description, "first");
        assert_ne!(updated.revision, detail.revision);

        let loaded = load_workflow(&project.0, &name).expect("load saved workflow");
        assert_eq!(loaded.description, "second");
    }

    #[test]
    fn overriding_builtin_requires_copy_flag_and_preserves_builtin() {
        let project = TempDirGuard::new("dingo-wf-builtin-proj");
        let data = TempDirGuard::new("dingo-wf-builtin-data");

        let detail = workflow_detail(&project.0, &data.0, "egm").expect("builtin detail");
        assert_eq!(detail.source, "built-in");
        assert!(detail.versions.is_empty());

        let override_spec = WorkflowSpec {
            name: "egm".to_owned(),
            description: "Project-specific EGM".to_owned(),
            steps: vec![step("lite")],
        };
        let err = save_workflow(&project.0, &data.0, &override_spec, &detail.revision, false)
            .expect_err("builtin override requires explicit copy flag");
        assert_eq!(err.status(), 409);

        let saved = save_workflow(&project.0, &data.0, &override_spec, &detail.revision, true)
            .expect("copy builtin into project");
        assert_eq!(saved.source, SOURCE_PROJECT);
        assert_eq!(saved.spec.description, "Project-specific EGM");
        assert_eq!(saved.versions.len(), 1);
        assert_eq!(saved.versions[0].description, detail.spec.description);

        let other_project = TempDirGuard::new("dingo-wf-builtin-other");
        let untouched = workflow_detail(&other_project.0, &data.0, "egm").expect("builtin");
        assert_eq!(untouched.source, "built-in");
        assert_eq!(untouched.spec.description, detail.spec.description);
    }

    #[test]
    fn revert_restores_old_spec_as_new_write_and_keeps_history() {
        let project = TempDirGuard::new("dingo-wf-revert-proj");
        let data = TempDirGuard::new("dingo-wf-revert-data");
        let name = format!("revert-{}", uuid::Uuid::new_v4().simple());

        let v1 =
            save_workflow(&project.0, &data.0, &spec(&name, "v1"), "", false).expect("save v1");
        let v2 = save_workflow(&project.0, &data.0, &spec(&name, "v2"), &v1.revision, false)
            .expect("save v2");
        assert_eq!(v2.versions.len(), 1);
        let previous = v2.versions[0].id.clone();

        let restored = revert_workflow(&project.0, &data.0, &name, &v2.revision, &previous)
            .expect("revert to v1");
        assert_eq!(restored.spec.description, "v1");
        assert_eq!(restored.source, SOURCE_PROJECT);
        assert_eq!(restored.versions.len(), 2);
        assert_eq!(restored.versions[0].description, "v2");
        assert_eq!(restored.versions[1].description, "v1");
        assert_ne!(restored.revision, v2.revision);
        assert_eq!(restored.revision, v1.revision);

        let stale = revert_workflow(&project.0, &data.0, &name, &v2.revision, &previous)
            .expect_err("stale revert must fail");
        assert_eq!(stale.status(), 409);

        let missing = revert_workflow(&project.0, &data.0, &name, &restored.revision, "nope")
            .expect_err("unknown version");
        assert_eq!(missing.status(), 404);
    }

    #[test]
    fn version_history_is_capped_and_newest_first() {
        let project = TempDirGuard::new("dingo-wf-cap-proj");
        let data = TempDirGuard::new("dingo-wf-cap-data");
        let name = format!("cap-{}", uuid::Uuid::new_v4().simple());

        let mut detail =
            save_workflow(&project.0, &data.0, &spec(&name, "v0"), "", false).expect("save v0");
        for index in 1..=(MAX_WORKFLOW_VERSIONS + 5) {
            detail = save_workflow(
                &project.0,
                &data.0,
                &spec(&name, &format!("v{index}")),
                &detail.revision,
                false,
            )
            .expect("save iteration");
        }
        assert_eq!(detail.versions.len(), MAX_WORKFLOW_VERSIONS);
        for pair in detail.versions.windows(2) {
            assert!(pair[0].saved_at_ms >= pair[1].saved_at_ms);
        }
        assert_eq!(
            detail.versions.first().map(|v| v.description.as_str()),
            Some(format!("v{}", MAX_WORKFLOW_VERSIONS + 4).as_str())
        );
    }

    #[test]
    fn rejects_invalid_names_and_unrelated_files() {
        let project = TempDirGuard::new("dingo-wf-invalid-proj");
        let data = TempDirGuard::new("dingo-wf-invalid-data");

        let bad_name = save_workflow(&project.0, &data.0, &spec("../escape", "bad"), "", false)
            .expect_err("path traversal name");
        assert_eq!(bad_name.status(), 400);

        let mut empty = spec("valid-name", "bad");
        empty.steps.clear();
        let bad_spec =
            save_workflow(&project.0, &data.0, &empty, "", false).expect_err("empty workflow");
        assert_eq!(bad_spec.status(), 400);

        let name = format!("unrelated-{}", uuid::Uuid::new_v4().simple());
        let dir = project.0.join(".dingo").join("workflows");
        fs::create_dir_all(&dir).expect("workflows dir");
        let target = dir.join(format!("{name}.toml"));
        let unrelated = spec("someone-else", "not ours");
        fs::write(&target, toml::to_string_pretty(&unrelated).unwrap()).expect("write unrelated");

        let err = save_workflow(&project.0, &data.0, &spec(&name, "ours"), "", false)
            .expect_err("must not overwrite unrelated file");
        assert_eq!(err.status(), 409);
        let raw = fs::read_to_string(&target).expect("read unrelated");
        assert!(raw.contains("someone-else"));
    }

    #[test]
    fn detail_and_revert_report_missing_workflows() {
        let project = TempDirGuard::new("dingo-wf-missing-proj");
        let data = TempDirGuard::new("dingo-wf-missing-data");

        let detail = workflow_detail(&project.0, &data.0, "definitely-not-a-workflow")
            .expect_err("missing detail");
        assert_eq!(detail.status(), 404);

        let revert = revert_workflow(
            &project.0,
            &data.0,
            "definitely-not-a-workflow",
            "",
            "00000000000000000000-000000",
        )
        .expect_err("missing revert");
        assert_eq!(revert.status(), 404);
    }

    #[cfg(unix)]
    #[test]
    fn rejects_writes_through_symlinked_project_directory() {
        use std::os::unix::fs::symlink;

        let project = TempDirGuard::new("dingo-wf-symlink-proj");
        let data = TempDirGuard::new("dingo-wf-symlink-data");
        let outside = TempDirGuard::new("dingo-wf-symlink-outside");
        symlink(&outside.0, project.0.join(".dingo")).expect("create symlink");

        let name = format!("symlink-{}", uuid::Uuid::new_v4().simple());
        let err = save_workflow(&project.0, &data.0, &spec(&name, "escaped"), "", false)
            .expect_err("symlinked .dingo must be rejected");
        assert_eq!(err.status(), 400);
        assert!(!outside
            .0
            .join("workflows")
            .join(format!("{name}.toml"))
            .exists());
    }
}
