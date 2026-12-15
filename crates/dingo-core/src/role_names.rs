//! Canonical user-facing display names for Dingo's built-in roles.
//!
//! Raw role IDs (`orchestrator`, `planner`, `worker`, `reviewer`) stay in the
//! database, config files, API payloads and wire protocol. Only user-facing
//! surfaces translate them through [`role_display_name`].

/// Returns the display name for `role_id`.
///
/// Built-in role IDs map case-insensitively to their Pack names. Custom and
/// unknown roles keep their original name (trimmed) so user-defined identities
/// remain recognizable. Empty or whitespace-only input returns an empty string.
pub fn role_display_name(role_id: &str) -> String {
    let trimmed = role_id.trim();
    let canonical = match trimmed.to_ascii_lowercase().as_str() {
        "orchestrator" => "Alpha",
        "planner" => "Scout",
        "worker" => "Hunter",
        "reviewer" => "Watchdog",
        _ => return trimmed.to_owned(),
    };
    canonical.to_owned()
}

#[cfg(test)]
mod tests {
    use super::role_display_name;

    #[test]
    fn maps_builtin_roles_to_pack_names() {
        assert_eq!(role_display_name("orchestrator"), "Alpha");
        assert_eq!(role_display_name("planner"), "Scout");
        assert_eq!(role_display_name("worker"), "Hunter");
        assert_eq!(role_display_name("reviewer"), "Watchdog");
    }

    #[test]
    fn builtin_matching_is_case_insensitive_and_trims() {
        assert_eq!(role_display_name("ORCHESTRATOR"), "Alpha");
        assert_eq!(role_display_name("  Worker "), "Hunter");
        assert_eq!(role_display_name("Planner"), "Scout");
        assert_eq!(role_display_name("Reviewer"), "Watchdog");
    }

    #[test]
    fn preserves_custom_and_unknown_roles() {
        assert_eq!(role_display_name("designer"), "designer");
        assert_eq!(role_display_name("sonnet-worker"), "sonnet-worker");
        assert_eq!(role_display_name("  custom-role  "), "custom-role");
        assert_eq!(role_display_name(""), "");
        assert_eq!(role_display_name("   "), "");
    }
}
