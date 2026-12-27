//! Identity and authority carried by a run. Never accept capabilities from tool arguments.
use crate::store::{RunRecord, SqliteStore};
use std::collections::BTreeSet;
use std::path::Path;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ActorKind {
    User,
    Bot { id: String },
}

/// Ranked capabilities. Ordering is only used for set ordering, not for authority.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Capability {
    Read,
    WriteWorkspace,
    RunBash,
    Spawn,
    Admin,
}

/// The identity and authority of the actor driving a run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ActorContext {
    pub kind: ActorKind,
    pub bot_id: Option<String>,
    pub bot_revision_id: Option<i64>,
    pub project_id: Option<i64>,
    pub trigger: Option<String>,
    pub capabilities: BTreeSet<Capability>,
    pub delegate_only: bool,
    /// Alpha at the top of a session, which looks after the other bots. Its subagents do not.
    pub lead: bool,
    /// Judges the work of another agent in the same session, and must not share its conversation.
    pub reviews: bool,
}

impl ActorContext {
    /// A human operator: every capability, no delegation lock.
    pub fn user() -> Self {
        use Capability::*;
        Self {
            kind: ActorKind::User,
            bot_id: None,
            bot_revision_id: None,
            project_id: None,
            trigger: None,
            capabilities: BTreeSet::from([Read, WriteWorkspace, RunBash, Spawn, Admin]),
            delegate_only: false,
            lead: false,
            reviews: false,
        }
    }

    /// The built-in Alpha bot. Delegate-only: it can read, run a restricted
    /// bash, and spawn subagents, but never mutate the workspace itself and never hold `Admin`.
    pub fn alpha() -> Self {
        let id = "alpha".to_owned();
        Self {
            kind: ActorKind::Bot { id: id.clone() },
            bot_id: Some(id),
            bot_revision_id: None,
            project_id: None,
            trigger: None,
            capabilities: BTreeSet::from([
                Capability::Read,
                Capability::RunBash,
                Capability::Spawn,
            ]),
            delegate_only: true,
            lead: true,
            reviews: false,
        }
    }

    pub fn has(&self, capability: Capability) -> bool {
        self.capabilities.contains(&capability)
    }

    pub fn is_bot(&self) -> bool {
        matches!(self.kind, ActorKind::Bot { .. })
    }

    /// Strips `Admin` and `WriteWorkspace` and marks the actor delegate-only.
    pub(crate) fn delegate(mut self) -> Self {
        self.delegate_only = true;
        self.capabilities.remove(&Capability::Admin);
        self.capabilities.remove(&Capability::WriteWorkspace);
        self
    }

    /// A child subagent of `parent`. Children never gain `Admin`; identity fields are
    /// inherited. A delegate-only parent that can spawn grants the child workspace writes
    /// so Alpha can delegate edits it may not perform itself.
    pub fn child_of(parent: &Self) -> Self {
        let mut child = parent.clone();
        child.delegate_only = false;
        child.lead = false;
        child.capabilities.remove(&Capability::Admin);
        if parent.delegate_only && parent.has(Capability::Spawn) {
            child.capabilities.insert(Capability::WriteWorkspace);
        }
        child
    }

    /// Solo mode unlocks workspace edits for Alpha while retaining bot restrictions.
    pub(crate) fn for_execution(run: &RunRecord, delegate_only: bool) -> Self {
        let actor = Self::from_run(run);
        if delegate_only {
            actor.delegate()
        } else if actor.delegate_only && crate::role_id_for_name(&run.role_name) == "alpha" {
            Self {
                lead: true,
                reviews: false,
                ..Self::child_of(&actor)
            }
        } else {
            actor
        }
    }

    /// Reconstructs the actor for a persisted run. Legacy rows (`bot_id == NULL`) map to
    /// the user/legacy identity.
    pub fn from_run(run: &RunRecord) -> Self {
        let mut actor = Self::user();
        if let Some(id) = &run.bot_id {
            actor.kind = ActorKind::Bot { id: id.clone() };
            actor.bot_id = Some(id.clone());
            actor.capabilities.remove(&Capability::Admin);
            if id == "alpha" && run.parent_run_id.is_none() {
                actor = Self {
                    lead: true,
                    reviews: false,
                    ..actor.delegate()
                };
            }
        }
        if run.parent_run_id.is_some() {
            actor = Self::child_of(&actor);
        }
        actor.bot_revision_id = run.bot_revision_id;
        actor.project_id = run.project_id;
        actor.trigger = run.trigger.clone();
        actor
    }
}

impl ActorContext {
    /// Actor for a run started under `parent_run_id`: a [`child_of`](Self::child_of) the
    /// persisted parent, or the user when there is no parent. A parent that cannot be loaded
    /// still yields a child (never `Admin`).
    pub fn for_parent_run(data_dir: &Path, parent_run_id: Option<&str>) -> Self {
        let Some(parent_id) = parent_run_id else {
            return Self::user();
        };
        let parent = SqliteStore::open(&data_dir.join("state.db"))
            .ok()
            .and_then(|store| store.get_run(parent_id).ok().flatten());
        match parent {
            Some(run) => Self::child_of(&Self::from_run(&run)),
            None => Self::child_of(&Self::user()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn user_holds_full_authority() {
        let user = ActorContext::user();
        for cap in [
            Capability::Read,
            Capability::WriteWorkspace,
            Capability::RunBash,
            Capability::Spawn,
            Capability::Admin,
        ] {
            assert!(user.has(cap));
        }
        assert!(!user.delegate_only);
        assert!(matches!(user.kind, ActorKind::User));
        assert!(user.bot_id.is_none());
    }

    #[test]
    fn alpha_is_delegate_only_without_admin_or_workspace_write() {
        let alpha = ActorContext::alpha();
        assert!(alpha.delegate_only);
        assert!(alpha.has(Capability::Read));
        assert!(alpha.has(Capability::RunBash));
        assert!(alpha.has(Capability::Spawn));
        assert!(!alpha.has(Capability::WriteWorkspace));
        assert!(!alpha.has(Capability::Admin));
        assert_eq!(alpha.bot_id.as_deref(), Some("alpha"));
        assert!(alpha.is_bot());
    }

    #[test]
    fn children_inherit_scope_and_cannot_administer() {
        let mut parent = ActorContext::alpha();
        parent.bot_revision_id = Some(42);
        parent.project_id = Some(7);
        assert!(!parent.has(Capability::WriteWorkspace));
        let child = ActorContext::child_of(&parent);
        assert_eq!(child.bot_id, parent.bot_id);
        assert_eq!(child.bot_revision_id, Some(42));
        assert_eq!(child.project_id, Some(7));
        assert!(child.has(Capability::WriteWorkspace));
        assert!(!child.has(Capability::Admin));
        assert!(!child.delegate_only);

        let mut user = ActorContext::user();
        user.capabilities.remove(&Capability::RunBash);
        let child = ActorContext::child_of(&user);
        assert!(!child.has(Capability::Admin));
        assert!(!child.has(Capability::RunBash));
    }

    #[test]
    fn children_of_users_never_gain_admin() {
        let child = ActorContext::child_of(&ActorContext::user());
        assert!(child.has(Capability::WriteWorkspace));
        assert!(child.has(Capability::Spawn));
        assert!(!child.has(Capability::Admin));
        assert!(!child.delegate_only);
    }

    #[test]
    fn from_run_maps_legacy_null_to_user() {
        let run = RunRecord {
            routing: None,
            bot_id: None,
            bot_revision_id: None,
            project_id: None,
            trigger: None,
            id: "r1".to_owned(),
            parent_run_id: None,
            role_name: "alpha".to_owned(),
            project_root: Default::default(),
            prompt: String::new(),
            provider: crate::adapter::ProviderId::OPENCODE,
            watchdog: None,
            status: crate::engine::RunStatus::Queued,
            merge_policy: crate::workspace::MergePolicy::ManualApproval,
            input_tokens: 0,
            output_tokens: 0,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
            session_id: None,
            compacted_context: None,
            context_used: None,
            end: None,
            waits_until_ms: None,
            created_at_ms: 0,
            updated_at_ms: 0,
            summary: None,
            error: None,
            worktree_path: None,
            branch_name: None,
            base_branch: None,
            name: None,
        };
        let actor = ActorContext::from_run(&run);
        assert!(matches!(actor.kind, ActorKind::User));
        assert!(actor.has(Capability::Admin));
        assert!(!actor.delegate_only);
    }

    #[test]
    fn from_run_maps_alpha_top_level_to_delegate_only() {
        let run = RunRecord {
            routing: None,
            bot_id: Some("alpha".to_owned()),
            bot_revision_id: Some(3),
            project_id: Some(9),
            trigger: None,
            id: "r2".to_owned(),
            parent_run_id: None,
            role_name: "alpha".to_owned(),
            project_root: Default::default(),
            prompt: String::new(),
            provider: crate::adapter::ProviderId::OPENCODE,
            watchdog: None,
            status: crate::engine::RunStatus::Queued,
            merge_policy: crate::workspace::MergePolicy::ManualApproval,
            input_tokens: 0,
            output_tokens: 0,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
            session_id: None,
            compacted_context: None,
            context_used: None,
            end: None,
            waits_until_ms: None,
            created_at_ms: 0,
            updated_at_ms: 0,
            summary: None,
            error: None,
            worktree_path: None,
            branch_name: None,
            base_branch: None,
            name: None,
        };
        let actor = ActorContext::from_run(&run);
        assert_eq!(actor.bot_id.as_deref(), Some("alpha"));
        assert_eq!(actor.bot_revision_id, Some(3));
        assert_eq!(actor.project_id, Some(9));
        assert!(actor.delegate_only);
        assert!(!actor.has(Capability::Admin));
        let solo = ActorContext::for_execution(&run, false);
        assert!(solo.has(Capability::WriteWorkspace));
        assert!(!solo.has(Capability::Admin));
        assert!(!solo.delegate_only);
        assert!(!actor.has(Capability::WriteWorkspace));
    }
}
