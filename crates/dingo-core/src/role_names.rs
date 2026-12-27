//! Canonical user-facing and internal role IDs for Dingo's built-in roles.
//!
//! Built-in roles use Pack IDs (`alpha`, `hunter`, `scout`, `watchdog`) everywhere.

/// Returns the display name for `role_id`.
///
/// Built-in Pack IDs map case-insensitively to their Pack names.
/// Custom and unknown roles keep their original name (trimmed) so user-defined identities
/// remain recognizable. Empty or whitespace-only input returns an empty string.
pub fn role_display_name(role_id: &str) -> String {
    let trimmed = role_id.trim();
    let canonical = match trimmed.to_ascii_lowercase().as_str() {
        "alpha" => "Alpha",
        "scout" => "Scout",
        "hunter" => "Hunter",
        "watchdog" => "Watchdog",
        _ => return trimmed.to_owned(),
    };
    canonical.to_owned()
}

/// Resolves a Pack name to its canonical Pack role ID
/// (`alpha`, `hunter`, `scout`, `watchdog`). Custom names pass through trimmed.
pub fn role_id_for_name(role_name: &str) -> String {
    let trimmed = role_name.trim();
    match trimmed.to_ascii_lowercase().as_str() {
        "alpha" => "alpha".to_owned(),
        "hunter" => "hunter".to_owned(),
        "scout" => "scout".to_owned(),
        "watchdog" => "watchdog".to_owned(),
        _ => trimmed.to_owned(),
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
    for forbidden in crate::store::old_names::OF_ALPHA {
        assert!(
            !lower.contains(forbidden),
            "unexpected {forbidden} in {text}"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::{role_display_name, role_id_for_name};

    #[test]
    fn maps_builtin_roles_to_pack_names() {
        assert_eq!(role_display_name("alpha"), "Alpha");
        assert_eq!(role_display_name("scout"), "Scout");
        assert_eq!(role_display_name("hunter"), "Hunter");
        assert_eq!(role_display_name("watchdog"), "Watchdog");
        assert_eq!(role_display_name("scout"), "Scout");
        assert_eq!(role_display_name("watchdog"), "Watchdog");
    }

    #[test]
    fn builtin_matching_is_case_insensitive_and_trims() {
        assert_eq!(role_display_name("ALPHA"), "Alpha");
        assert_eq!(role_display_name("Scout"), "Scout");
        assert_eq!(role_display_name("Watchdog"), "Watchdog");
        assert_eq!(role_display_name("  HUNTER "), "Hunter");
    }

    #[test]
    fn resolves_pack_names_to_canonical_ids() {
        assert_eq!(role_id_for_name("Alpha"), "alpha");
        assert_eq!(role_id_for_name("Hunter"), "hunter");
        assert_eq!(role_id_for_name(" Scout "), "scout");
        assert_eq!(role_id_for_name("WATCHDOG"), "watchdog");
        assert_eq!(role_id_for_name("scout"), "scout");
        assert_eq!(role_id_for_name("watchdog"), "watchdog");
        assert_eq!(role_id_for_name("designer"), "designer");
    }

    #[test]
    fn preserves_custom_and_unknown_roles() {
        assert_eq!(role_display_name("designer"), "designer");
        assert_eq!(role_display_name("sonnet-role"), "sonnet-role");
        assert_eq!(role_display_name("  custom-role  "), "custom-role");
        assert_eq!(role_display_name(""), "");
        assert_eq!(role_display_name("   "), "");
    }
}
