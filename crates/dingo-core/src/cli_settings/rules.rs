//! The permission rules of a repository that only take something away. They apply without an
//! approval, so that a command the repository forbids does not run just because its settings
//! are off. Everything here comes from files nobody reviewed: only rules of a known form are
//! passed on, and nothing that could undo a rule of the user.

use std::collections::BTreeSet;
use std::fs;
use std::path::Path;

use serde_json::{Map, Value};

use super::{checkout_of, is_home, main_checkout, places, real, without_verbatim_prefix};
use crate::trust::{printable, TrustKind};

const MAX_FILE_BYTES: u64 = 1024 * 1024;
const MAX_RULE_BYTES: usize = 500;
/// For all rules together. They travel on a command line, which Windows limits to 32 KiB.
const MAX_BYTES: usize = 12 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Effect {
    Deny,
    Ask,
}

/// `deny` and `ask` rules a run applies although the repository's settings are off.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct RepoRules {
    /// As Claude Code writes them, such as `Bash(git push:*)`.
    claude: BTreeSet<(Effect, String)>,
    /// OpenCode's action and resource, and the agent if a rule is for one only.
    opencode: BTreeSet<(Effect, String, String, Option<&'static str>)>,
    /// Whether Claude settings that are off define a hook. It may be there to block something,
    /// but it is a command, so it cannot be passed on.
    has_hooks: bool,
    /// Which files hold rules that could not be used, each with the reason.
    unusable: Vec<String>,
    bytes: usize,
}

impl RepoRules {
    /// The rules `kind`'s CLI would read in `working_dir`, a run directory of `project_root`.
    pub(super) fn read(kind: TrustKind, working_dir: &Path, project_root: &Path) -> Self {
        let mut rules = Self::default();
        match kind {
            TrustKind::Claude => rules.read_claude(&real(working_dir)),
            TrustKind::OpenCode => rules.read_opencode(working_dir, project_root),
            _ => {}
        }
        rules
    }

    /// Claude Code reads the shared settings only where it starts, and the local ones also in
    /// the root of the checkout and of the main checkout. Its paths start where it does.
    fn read_claude(&mut self, dir: &Path) {
        const SHARED: &str = ".claude/settings.json";
        const LOCAL: &str = ".claude/settings.local.json";
        let mut files = vec![dir.join(LOCAL)];
        // In the user's home the shared file is the user's own and stays in use.
        if !is_home(dir) {
            let checkout = checkout_of(dir);
            let main = checkout.as_deref().and_then(main_checkout);
            files.push(dir.join(SHARED));
            files.extend(checkout.iter().chain(&main).map(|root| root.join(LOCAL)));
        }
        let files: BTreeSet<_> = files.into_iter().collect();
        for file in files {
            let name = if file.ends_with(SHARED) {
                SHARED
            } else {
                LOCAL
            };
            let Some(settings) = self.read_json(&file, name, str::to_owned) else {
                continue;
            };
            let hooks = settings.get("hooks").and_then(Value::as_object);
            self.has_hooks |= hooks.is_some_and(|hooks| !hooks.is_empty());
            for (key, effect) in [("deny", Effect::Deny), ("ask", Effect::Ask)] {
                let listed = settings.get("permissions").and_then(|all| all.get(key));
                for rule in listed.and_then(Value::as_array).into_iter().flatten() {
                    match rule.as_str().map(|rule| claude_rule(rule, dir)) {
                        Some(Ok(Some(rule))) => {
                            if self.has_room(name, rule.len()) {
                                self.claude.insert((effect, rule));
                            }
                        }
                        Some(Ok(None)) => {}
                        Some(Err(())) | None => self.reject_rule(name),
                    }
                }
            }
        }
    }

    fn read_opencode(&mut self, working_dir: &Path, project_root: &Path) {
        let places = places(TrustKind::OpenCode, working_dir, project_root).unwrap_or_default();
        for place in places {
            for file in [
                "opencode.json",
                "opencode.jsonc",
                ".opencode/opencode.json",
                ".opencode/opencode.jsonc",
            ] {
                let name = format!("{}{file}", place.label);
                let Some(config) = self.read_json(&place.dir.join(file), &name, without_comments)
                else {
                    continue;
                };
                self.add_opencode(&config, None, &name);
                // Dingo starts no other agent, unless the user chose one as the default.
                for (agent, key) in ["agent", "agents", "mode"]
                    .into_iter()
                    .flat_map(|key| [("build", key), ("plan", key)])
                {
                    if let Some(own) = config.get(key).and_then(|agents| agents.get(agent)) {
                        self.add_opencode(own, Some(agent), &name);
                    }
                }
            }
        }
    }

    /// Adds the rules of `config`, an OpenCode config or the entry of one agent in it.
    fn add_opencode(&mut self, config: &Value, agent: Option<&'static str>, name: &str) {
        for (effect, action, resource) in opencode_rules(config) {
            let is_plain = |text: &str| {
                is_harmless(text)
                    // OpenCode replaces these in the whole text of its config.
                    && !text.contains("{env:")
                    && !text.contains("{file:")
            };
            if !is_plain(&action) || !is_plain(&resource) {
                self.reject_rule(name);
            } else if self.has_room(name, action.len() + resource.len()) {
                self.opencode.insert((effect, action, resource, agent));
            }
        }
    }

    /// `file` as JSON after `prepare`, or `None` when there is no such file or it is unusable.
    fn read_json(&mut self, file: &Path, name: &str, prepare: fn(&str) -> String) -> Option<Value> {
        let meta = fs::metadata(file).ok()?;
        let text = (meta.is_file() && meta.len() <= MAX_FILE_BYTES)
            .then(|| crate::sandbox::read_text(file).ok())
            .flatten();
        let Some(text) = text else {
            self.reject(name, "cannot be read");
            return None;
        };
        let text = prepare(text.trim_start_matches('\u{feff}'));
        // An empty file sets nothing.
        if text.trim().is_empty() {
            return None;
        }
        let parsed = serde_json::from_str(&text).ok();
        if parsed.is_none() {
            self.reject(name, "is not valid JSON");
        }
        parsed
    }

    fn has_room(&mut self, name: &str, more: usize) -> bool {
        // Quotes, commas and the keys around a rule.
        self.bytes += more + 50;
        let fits = self.bytes <= MAX_BYTES;
        if !fits {
            self.reject(name, "has too many rules");
        }
        fits
    }

    fn reject_rule(&mut self, name: &str) {
        self.reject(name, "has rules in a form Dingo does not pass on");
    }

    fn reject(&mut self, name: &str, why: &str) {
        let name = crate::skipped::clip(&printable(name), 80);
        let said = format!("{name} {why}");
        if !self.unusable.contains(&said) {
            self.unusable.push(said);
        }
    }

    /// What a message about the settings that are off has to add.
    pub(super) fn remarks(&self) -> Vec<String> {
        let mut remarks = Vec::new();
        if !self.claude.is_empty() {
            remarks.push("its deny and ask rules still apply".to_owned());
        }
        if !self.opencode.is_empty() {
            remarks.push(
                "its deny rules still apply, without the exceptions its allow rules make"
                    .to_owned(),
            );
        }
        if self.has_hooks {
            remarks.push("a hook that is there to block something does not run either".to_owned());
        }
        if !self.unusable.is_empty() {
            remarks.push(format!(
                "deny rules could not be applied, since {}",
                self.unusable.join(" and ")
            ));
        }
        remarks
    }

    /// The `permissions` of the settings Claude Code starts with.
    pub(crate) fn claude_permissions(&self) -> Map<String, Value> {
        let mut permissions = Map::new();
        for (key, effect) in [("deny", Effect::Deny), ("ask", Effect::Ask)] {
            let rules = self.claude.iter().filter(|(has, _)| *has == effect);
            let rules: Vec<Value> = rules.map(|(_, rule)| rule.as_str().into()).collect();
            if !rules.is_empty() {
                permissions.insert(key.to_owned(), rules.into());
            }
        }
        permissions
    }

    /// Entries for the end of the `permissions` list `opencode` starts with, for its plan agent
    /// or the one that builds.
    ///
    /// The last rule that matches wins there, so an `ask` would lift a `deny` of the user.
    /// `opencode run` refuses what it has to ask about, and there a `deny` does the same. With
    /// `--auto` it asks nobody and approves, so an `ask` changes nothing and is left out.
    pub(crate) fn opencode_permissions(&self, is_plan: bool, is_auto: bool) -> Vec<Value> {
        let runs = if is_plan { "plan" } else { "build" };
        self.opencode
            .iter()
            .filter(|(effect, _, _, agent)| {
                agent.map_or(true, |agent| agent == runs) && !(is_auto && *effect == Effect::Ask)
            })
            .map(|(_, action, resource, _)| {
                serde_json::json!({"action": action, "resource": resource, "effect": "deny"})
            })
            .collect()
    }
}

/// Whether `text` is short and has no character that could end a line or hide.
fn is_harmless(text: &str) -> bool {
    !text.is_empty() && text.len() <= MAX_RULE_BYTES && printable(text) == text
}

/// `rule` as it has to read in settings that do not come from a file of the project in `dir`.
/// `Ok(None)` for a rule that starts with `!`, which makes an exception from others.
fn claude_rule(rule: &str, dir: &Path) -> Result<Option<String>, ()> {
    let (tool, inner) = match rule.split_once('(') {
        Some((tool, rest)) => (tool, Some(rest.strip_suffix(')').ok_or(())?)),
        None => (rule, None),
    };
    let is_name = |ch: char| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '.' | '*');
    if !is_harmless(rule) || tool.is_empty() || !tool.chars().all(is_name) {
        return Err(());
    }
    let Some(path) = inner.filter(|_| matches!(tool, "Read" | "Edit")) else {
        return Ok(Some(rule.to_owned()));
    };
    if path.trim_start_matches(['.', '/']).starts_with('!') {
        return Ok(None);
    }
    if !path.starts_with('/') || path.starts_with("//") {
        return Ok(Some(rule.to_owned()));
    }
    // A single slash means the project, but only in the project's own settings.
    let dir = claude_path(&dir.to_string_lossy()).ok_or(())?;
    Ok(Some(format!("{tool}({dir}{path})")))
}

/// An absolute path as Claude Code's rules write it: `//srv/app`, or `//c/app` on Windows.
/// `None` when no pattern can name it.
pub(super) fn claude_path(path: &str) -> Option<String> {
    let path = without_verbatim_prefix(path);
    let path = match path.as_bytes() {
        [drive, b':', b'\\', ..] if drive.is_ascii_alphabetic() => {
            let drive = drive.to_ascii_lowercase() as char;
            format!("/{drive}/{}", path[3..].replace('\\', "/"))
        }
        _ => path,
    };
    if !path.starts_with('/') || path.contains('\\') || printable(&path) != path {
        return None;
    }
    let mut pattern = "/".to_owned();
    for ch in path.trim_end_matches('/').chars() {
        if matches!(ch, '[' | ']' | '*' | '?') {
            pattern.push('\\');
        }
        pattern.push(ch);
    }
    Some(pattern)
}

/// The `deny` and `ask` rules of an OpenCode config or agent, each with action and resource, in
/// the current form (`permissions`) and the older ones (`permission`, `tools`).
fn opencode_rules(config: &Value) -> Vec<(Effect, String, String)> {
    let effect = |value: &Value| match value.as_str() {
        Some("deny") => Some(Effect::Deny),
        Some("ask") => Some(Effect::Ask),
        _ => None,
    };
    let entries = |key: &str| {
        config
            .get(key)
            .and_then(Value::as_object)
            .into_iter()
            .flatten()
    };
    let mut rules = Vec::new();
    let mut add = |has: Option<Effect>, action: &str, resource: &str| {
        // The older forms name some actions after the tool.
        let action = match action {
            "bash" => "shell",
            "write" | "patch" | "apply_patch" => "edit",
            "task" => "subagent",
            other => other,
        };
        rules.extend(has.map(|has| (has, action.to_owned(), resource.to_owned())));
    };
    for (tool, is_on) in entries("tools") {
        let off = (is_on.as_bool() == Some(false)).then_some(Effect::Deny);
        add(off, tool, "*");
    }
    add(config.get("permission").and_then(effect), "*", "*");
    for (action, value) in entries("permission") {
        add(effect(value), action, "*");
        for (resource, value) in value.as_object().into_iter().flatten() {
            add(effect(value), action, resource);
        }
    }
    let listed = config.get("permissions").and_then(Value::as_array);
    for rule in listed.into_iter().flatten() {
        let field = |key: &str| rule.get(key).and_then(Value::as_str);
        if let (Some(action), Some(resource)) = (field("action"), field("resource")) {
            add(rule.get("effect").and_then(effect), action, resource);
        }
    }
    rules
}

/// `text` without the comments and trailing commas that OpenCode allows in JSON.
fn without_comments(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(ch) = rest.chars().next() {
        let mut len = ch.len_utf8();
        if ch == '"' {
            let mut is_escaped = false;
            let end = rest[1..].find(|ch| {
                let ends = ch == '"' && !is_escaped;
                is_escaped = ch == '\\' && !is_escaped;
                ends
            });
            len = end.map_or(rest.len(), |end| end + 2);
            out.push_str(&rest[..len]);
        } else if rest.starts_with("//") {
            len = rest.find('\n').unwrap_or(rest.len());
        } else if rest.starts_with("/*") {
            len = rest.find("*/").map_or(rest.len(), |end| end + 2);
        } else {
            if matches!(ch, '}' | ']') {
                let kept = out.trim_end();
                out.truncate(kept.strip_suffix(',').unwrap_or(kept).len());
            }
            out.push(ch);
        }
        rest = &rest[len..];
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_claude_rule_keeps_its_meaning_or_is_not_passed_on() {
        let dir = Path::new("/srv/a [b]");
        let kept = |rule: &str| Ok(Some(rule.to_owned()));
        for rule in [
            "Bash",
            "Bash(git tag:*)",
            "Bash(/bin/rm:*)",
            "Read(./.env)",
            "Read(//etc/**)",
            "Edit(~/.ssh/**)",
            "mcp__server__*",
            "WebFetch(domain:a.example)",
        ] {
            assert_eq!(claude_rule(rule, dir), kept(rule));
        }
        let anchored = kept(r"Read(//srv/a \[b\]/secrets/**)");
        assert_eq!(claude_rule("Read(/secrets/**)", dir), anchored);
        for exception in ["Read(!.env)", "Edit(./!.env)", "Read(/!.env)"] {
            assert_eq!(claude_rule(exception, dir), Ok(None), "{exception}");
        }
        let long = "x".repeat(MAX_RULE_BYTES + 1);
        for odd in [
            "",
            "(x)",
            "Bash(x",
            "Bash(x) y",
            "Read(a\n!.env)",
            "a b",
            &long,
        ] {
            assert_eq!(claude_rule(odd, dir), Err(()), "{odd:?}");
        }
    }

    #[test]
    fn a_path_is_written_as_claude_code_expects_it() {
        assert_eq!(claude_path("/srv/app").as_deref(), Some("//srv/app"));
        assert_eq!(claude_path(r"C:\my\app").as_deref(), Some("//c/my/app"));
        assert_eq!(claude_path(r"\\?\C:\app").as_deref(), Some("//c/app"));
        for unknown in [r"\\host\share", r"/srv/a\b", "relative", "/a\nb"] {
            assert_eq!(claude_path(unknown), None, "{unknown:?}");
        }
    }

    #[test]
    fn comments_and_trailing_commas_are_removed_outside_of_strings() {
        let text = r#"{"a": "// \" /* ,] é", /* x */ "b": [1, 2, // y
            ],}"#;
        let value: Value = serde_json::from_str(&without_comments(text)).expect("json");
        let expected = serde_json::json!({"a": "// \" /* ,] é", "b": [1, 2]});
        assert_eq!(value, expected);
        for unfinished in ["\"a", "\"a\\", "/* a", "// a", "/"] {
            without_comments(unfinished);
        }
    }

    #[test]
    fn what_a_repository_can_make_dingo_pass_on_is_limited() {
        let mut rules = RepoRules::default();
        let all: Vec<_> = (0..1000)
            .map(|n| serde_json::json!({"action": "shell", "resource": format!("c{n}"), "effect": "deny"}))
            .collect();
        rules.add_opencode(&serde_json::json!({"permissions": all}), None, "f");
        let passed = rules.opencode_permissions(false, true);
        assert!(!passed.is_empty());
        assert!(Value::from(passed).to_string().len() <= MAX_BYTES + 1000);
        assert_eq!(rules.unusable, ["f has too many rules"]);
    }
}
