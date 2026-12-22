//! Authorization for changes to bot definitions.
use crate::actor::{ActorContext, ActorKind, Capability};

/// Which part of a bot definition an edit targets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EditField {
    Prompt,
    Permission,
    ApprovalMode,
    Config,
}

/// The outcome of authorizing a bot edit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EditDecision {
    Apply,
    NeedsUserApproval,
    Deny,
}

/// Pure guard for bot-definition edits.
///
/// * A human with `Admin` may edit anything.
/// * Delegate-only Alpha may freely edit *other* bots (that is its job), but editing its
///   own prompt / permission / approval-mode requires a human, and it may never edit its own
///   config.
/// * Anyone else (worker children, non-Alpha bots, Admin-less users) is denied.
pub fn authorize_bot_edit(
    actor: &ActorContext,
    target_bot_id: &str,
    field_class: EditField,
) -> EditDecision {
    match &actor.kind {
        ActorKind::User if actor.has(Capability::Admin) => EditDecision::Apply,
        ActorKind::Bot { id } if id == "alpha" && actor.delegate_only => {
            if id.eq_ignore_ascii_case(target_bot_id) {
                match field_class {
                    EditField::Config => EditDecision::Deny,
                    _ => EditDecision::NeedsUserApproval,
                }
            } else {
                EditDecision::Apply
            }
        }
        _ => EditDecision::Deny,
    }
}

/// Deletion follows profile configuration authority, except Alpha is permanent.
pub(crate) fn can_delete_bot(actor: &ActorContext, id: &str) -> bool {
    !id.trim().is_empty()
        && !id.trim().eq_ignore_ascii_case("alpha")
        && authorize_bot_edit(actor, id, EditField::Config) == EditDecision::Apply
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_alpha_can_propose_its_own_changes() {
        let alpha = ActorContext::alpha();
        for field in [
            EditField::Prompt,
            EditField::Permission,
            EditField::ApprovalMode,
        ] {
            assert_eq!(
                authorize_bot_edit(&alpha, "alpha", field),
                EditDecision::NeedsUserApproval
            );
            assert_eq!(
                authorize_bot_edit(&alpha, "helper", field),
                EditDecision::Apply
            );
            assert_eq!(
                authorize_bot_edit(&ActorContext::child_of(&alpha), "helper", field),
                EditDecision::Deny
            );
        }
    }

    #[test]
    fn alpha_cannot_edit_its_own_config_but_may_edit_others() {
        let alpha = ActorContext::alpha();
        assert_eq!(
            authorize_bot_edit(&alpha, "alpha", EditField::Config),
            EditDecision::Deny
        );
        assert_eq!(
            authorize_bot_edit(&alpha, "helper", EditField::Config),
            EditDecision::Apply
        );
    }

    #[test]
    fn admin_user_may_edit_anything_and_children_cannot() {
        let user = ActorContext::user();
        for field in [
            EditField::Prompt,
            EditField::Permission,
            EditField::ApprovalMode,
            EditField::Config,
        ] {
            assert_eq!(
                authorize_bot_edit(&user, "alpha", field),
                EditDecision::Apply
            );
            assert_eq!(
                authorize_bot_edit(&ActorContext::child_of(&user), "alpha", field),
                EditDecision::Deny
            );
        }
    }
}
