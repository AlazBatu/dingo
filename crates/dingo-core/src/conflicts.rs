//! Cross-run write conflict detection for agents sharing one workspace.
//!
//! Every `write` / `edit` tool call claims its target path for the calling run. A claim by run A
//! is reported as a [`ConflictWarning`] to any other run B that later claims the same path, and
//! stays active until [`WriteConflictRegistry::release_run`] is called when run A finishes.

use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

/// A run's claim on a file it has written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileClaim {
    pub run_id: String,
    pub agent_name: String,
    pub claimed_at_ms: i64,
}

/// Another active run's claim that overlaps a path being written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConflictWarning {
    pub path: PathBuf,
    pub other_run_id: String,
    pub other_agent: String,
    pub claimed_at_ms: i64,
}

type ClaimMap = HashMap<PathBuf, Vec<FileClaim>>;

/// Process-wide registry of active write claims, shared by all runs in the same process.
#[derive(Debug, Clone, Default)]
pub struct WriteConflictRegistry {
    claims: Arc<Mutex<ClaimMap>>,
    labels: Arc<Mutex<HashMap<String, String>>>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

fn normalize_path(path: &Path) -> PathBuf {
    if let Ok(real) = std::fs::canonicalize(path) {
        return real;
    }
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

impl WriteConflictRegistry {
    /// Returns the shared singleton used by the engine and the tool executor.
    pub fn global() -> &'static WriteConflictRegistry {
        static GLOBAL: OnceLock<WriteConflictRegistry> = OnceLock::new();
        GLOBAL.get_or_init(WriteConflictRegistry::default)
    }

    /// Records a human-readable agent name for `run_id` until [`Self::release_run`].
    pub fn register_run_label(&self, run_id: &str, agent_name: &str) {
        lock(&self.labels).insert(run_id.to_owned(), agent_name.to_owned());
    }

    /// The registered agent name for `run_id`, falling back to a short run id prefix.
    pub fn run_label(&self, run_id: &str) -> String {
        lock(&self.labels)
            .get(run_id)
            .cloned()
            .unwrap_or_else(|| run_id.chars().take(8).collect())
    }

    /// Claims `path` for `run_id` and returns active claims held by other runs.
    pub fn claim_write(&self, path: &Path, run_id: &str, agent_name: &str) -> Vec<ConflictWarning> {
        let key = normalize_path(path);
        let mut claims = lock(&self.claims);
        let entry = claims.entry(key.clone()).or_default();
        if !entry.iter().any(|claim| claim.run_id == run_id) {
            entry.push(FileClaim {
                run_id: run_id.to_owned(),
                agent_name: agent_name.to_owned(),
                claimed_at_ms: now_ms(),
            });
        }
        entry
            .iter()
            .filter(|claim| claim.run_id != run_id)
            .map(|claim| ConflictWarning {
                path: key.clone(),
                other_run_id: claim.run_id.clone(),
                other_agent: claim.agent_name.clone(),
                claimed_at_ms: claim.claimed_at_ms,
            })
            .collect()
    }

    /// Drops every claim and label owned by `run_id`.
    pub fn release_run(&self, run_id: &str) {
        let mut claims = lock(&self.claims);
        claims.retain(|_, entry| {
            entry.retain(|claim| claim.run_id != run_id);
            !entry.is_empty()
        });
        drop(claims);
        lock(&self.labels).remove(run_id);
    }

    /// Snapshot of all active claims, sorted by path.
    pub fn active_claims(&self) -> Vec<(PathBuf, Vec<FileClaim>)> {
        let mut all: Vec<_> = lock(&self.claims)
            .iter()
            .map(|(path, entry)| (path.clone(), entry.clone()))
            .collect();
        all.sort_by(|a, b| a.0.cmp(&b.0));
        all
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn single_run_rewrites_do_not_conflict() {
        let reg = WriteConflictRegistry::default();
        let path = Path::new("/ws/a.rs");
        assert!(reg.claim_write(path, "run-1", "Alpha").is_empty());
        assert!(reg.claim_write(path, "run-1", "Alpha").is_empty());
        let claims = reg.active_claims();
        assert_eq!(claims.len(), 1);
        assert_eq!(claims[0].1.len(), 1);
    }

    #[test]
    fn two_runs_writing_same_file_conflict() {
        let reg = WriteConflictRegistry::default();
        let path = Path::new("/ws/a.rs");
        assert!(reg.claim_write(path, "run-1", "Alpha").is_empty());
        let warnings = reg.claim_write(path, "run-2", "Beta");
        assert_eq!(warnings.len(), 1);
        assert_eq!(warnings[0].other_run_id, "run-1");
        assert_eq!(warnings[0].other_agent, "Alpha");
        assert_eq!(warnings[0].path, PathBuf::from("/ws/a.rs"));
        let back = reg.claim_write(path, "run-1", "Alpha");
        assert_eq!(back.len(), 1);
        assert_eq!(back[0].other_run_id, "run-2");
    }

    #[test]
    fn release_run_clears_conflict() {
        let reg = WriteConflictRegistry::default();
        let path = Path::new("/ws/a.rs");
        reg.claim_write(path, "run-1", "Alpha");
        reg.claim_write(path, "run-2", "Beta");
        reg.release_run("run-1");
        assert!(reg.claim_write(path, "run-2", "Beta").is_empty());
        reg.release_run("run-2");
        assert!(reg.active_claims().is_empty());
    }

    #[test]
    fn disjoint_files_do_not_conflict() {
        let reg = WriteConflictRegistry::default();
        assert!(reg
            .claim_write(Path::new("/ws/a.rs"), "run-1", "Alpha")
            .is_empty());
        assert!(reg
            .claim_write(Path::new("/ws/b.rs"), "run-2", "Beta")
            .is_empty());
    }

    #[test]
    fn labels_are_registered_and_released() {
        let reg = WriteConflictRegistry::default();
        assert_eq!(reg.run_label("abcdef0123"), "abcdef01");
        reg.register_run_label("abcdef0123", "Alpha");
        assert_eq!(reg.run_label("abcdef0123"), "Alpha");
        reg.release_run("abcdef0123");
        assert_eq!(reg.run_label("abcdef0123"), "abcdef01");
    }
}
