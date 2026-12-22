//! Canonical user-facing and internal role IDs for Dingo's built-in roles.
//!
//! Built-in roles use Pack IDs (`alpha`, `hunter`, `scout`, `watchdog`) everywhere.
//! Legacy names (`orchestrator`, `worker`, `planner`, `reviewer`) are accepted only
//! as read/input aliases and normalized through [`role_id_for_name`] and [`role_display_name`].

/// Returns the display name for `role_id`.
///
/// Built-in Pack IDs and legacy aliases map case-insensitively to their Pack names.
/// Custom and unknown roles keep their original name (trimmed) so user-defined identities
/// remain recognizable. Empty or whitespace-only input returns an empty string.
pub fn role_display_name(role_id: &str) -> String {
    let trimmed = role_id.trim();
    let canonical = match trimmed.to_ascii_lowercase().as_str() {
        "alpha" | "orchestrator" => "Alpha",
        "scout" | "planner" => "Scout",
        "hunter" | "worker" => "Hunter",
        "watchdog" | "reviewer" => "Watchdog",
        _ => return trimmed.to_owned(),
    };
    canonical.to_owned()
}

/// Resolves a Pack name or legacy role alias to its canonical Pack role ID
/// (`alpha`, `hunter`, `scout`, `watchdog`). Custom names pass through trimmed.
pub fn role_id_for_name(role_name: &str) -> String {
    let trimmed = role_name.trim();
    match trimmed.to_ascii_lowercase().as_str() {
        "alpha" | "orchestrator" => "alpha".to_owned(),
        "hunter" | "worker" => "hunter".to_owned(),
        "scout" | "planner" => "scout".to_owned(),
        "watchdog" | "reviewer" => "watchdog".to_owned(),
        _ => trimmed.to_owned(),
    }
}

/// Returns the legacy alias for a canonical Pack role ID, used only when reading
/// older user-authored config files (`.dingo/config.toml` or `.dingo/roles/*.md`).
pub fn legacy_role_alias(role_id: &str) -> Option<&'static str> {
    match role_id.trim().to_ascii_lowercase().as_str() {
        "alpha" => Some("orchestrator"),
        "hunter" => Some("worker"),
        "scout" => Some("planner"),
        "watchdog" => Some("reviewer"),
        _ => None,
    }
}

/// Format role metadata for display without changing the tags used for recall.
pub fn display_tags(tags: &[String]) -> String {
    tags.iter()
        .map(|tag| match tag.strip_prefix("role:") {
            Some(id) => format!("role:{}", role_display_name(id)),
            None => tag.clone(),
        })
        .collect::<Vec<_>>()
        .join(", ")
}

#[cfg(test)]
pub(crate) fn assert_alpha_label(text: &str) {
    assert!(text.contains("Alpha"), "{text}");
    let lower = text.to_lowercase();
    for forbidden in ["orchestrator", "orkestrat"] {
        assert!(
            !lower.contains(forbidden),
            "unexpected {forbidden} in {text}"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::{legacy_role_alias, role_display_name, role_id_for_name};

    #[test]
    fn maps_builtin_roles_to_pack_names() {
        assert_eq!(role_display_name("alpha"), "Alpha");
        assert_eq!(role_display_name("scout"), "Scout");
        assert_eq!(role_display_name("hunter"), "Hunter");
        assert_eq!(role_display_name("watchdog"), "Watchdog");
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
        assert_eq!(role_display_name("  HUNTER "), "Hunter");
    }

    #[test]
    fn resolves_pack_names_and_legacy_aliases_to_canonical_ids() {
        assert_eq!(role_id_for_name("Alpha"), "alpha");
        assert_eq!(role_id_for_name("Hunter"), "hunter");
        assert_eq!(role_id_for_name(" Scout "), "scout");
        assert_eq!(role_id_for_name("WATCHDOG"), "watchdog");
        assert_eq!(role_id_for_name("orchestrator"), "alpha");
        assert_eq!(role_id_for_name("worker"), "hunter");
        assert_eq!(role_id_for_name("planner"), "scout");
        assert_eq!(role_id_for_name("reviewer"), "watchdog");
        assert_eq!(role_id_for_name("designer"), "designer");
    }

    #[test]
    fn returns_legacy_aliases_for_canonical_ids() {
        assert_eq!(legacy_role_alias("alpha"), Some("orchestrator"));
        assert_eq!(legacy_role_alias("hunter"), Some("worker"));
        assert_eq!(legacy_role_alias("scout"), Some("planner"));
        assert_eq!(legacy_role_alias("watchdog"), Some("reviewer"));
        assert_eq!(legacy_role_alias("designer"), None);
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
