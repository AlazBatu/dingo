//! Runs that started from the branch of another run, when Dingo forgets that branch.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use crate::store::{SqliteStore, StoreError};
use crate::workspace::{branch_exists, contains_commit, run_git};

/// The branch of a run that is about to be merged, deleted or forgotten, and the runs that count
/// their own work from it.
pub struct Stacked {
    repo: PathBuf,
    branch: String,
    /// What the branch itself was based on.
    base: String,
    /// By the id of each run, the last commit of `branch` that it has.
    starts: HashMap<String, String>,
}

impl Stacked {
    /// To be looked up while `branch` still exists, and before it is rebased.
    pub fn on(store: &SqliteStore, repo: &Path, branch: Option<&str>, base: Option<&str>) -> Self {
        let mut stacked = Self {
            repo: repo.to_path_buf(),
            branch: branch.unwrap_or_default().to_owned(),
            base: base.unwrap_or_default().to_owned(),
            starts: HashMap::new(),
        };
        let runs = store.branches_based_on(&stacked.branch).unwrap_or_default();
        for (run, own) in runs {
            if let Some(start) = stacked.start_of(&own) {
                stacked.starts.insert(run, start);
            }
        }
        stacked
    }

    fn start_of(&self, own: &str) -> Option<String> {
        run_git(&self.repo, &["merge-base", &self.branch, own]).ok()
    }

    /// Clears the worktree and branch of `run_id`, and moves the runs based on it. Both together:
    /// a branch can stay in Git after Dingo forgot it, and what is merged into it reaches nobody.
    pub fn forget(&self, store: &SqliteStore, run_id: &str) -> Result<(), StoreError> {
        store.clear_worktree(run_id)?;
        self.settle(store)
    }

    /// Once no run has the branch any more, gives the runs based on it the base of the branch when
    /// that has everything they started from. After a squash, a rebase or a deletion it has not,
    /// and a run would show and merge commits of the other one as its own: it then counts from the
    /// commit it started at.
    pub fn settle(&self, store: &SqliteStore) -> Result<(), StoreError> {
        if branch_exists(&self.repo, &self.branch) && store.has_run_on_branch(&self.branch)? {
            return Ok(());
        }
        for (run, own) in store.branches_based_on(&self.branch)? {
            // One that was moved here since the look-up has its start in the branch as it is.
            let start = self.starts.get(&run).cloned();
            let Some(start) = start.or_else(|| self.start_of(&own)) else {
                continue;
            };
            let base = match contains_commit(&self.repo, &self.base, &start) {
                true => &self.base,
                false => &start,
            };
            store.move_base_branch(&run, &self.branch, base)?;
        }
        Ok(())
    }
}
