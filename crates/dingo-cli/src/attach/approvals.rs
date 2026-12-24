//! What an agent asks permission for, in full. Nothing the request carries is left out, because
//! the person can only judge what is on screen.

use super::*;
use serde_json::Value;

pub(crate) const APPROVAL_ANSWERS: &[&str] = &["Allow once", "Deny"];

/// Who wants what, for the heading.
pub(crate) fn approval_title(state: &AttachState, request: &ApprovalRequest) -> String {
    let (who, place) = asker(state, &request.run_id, "An agent");
    let what = match step_kind(&request.tool_name) {
        StepKind::Run => "wants to run a command",
        StepKind::Change => "wants to change a file",
        StepKind::Read => "wants to read a file",
        StepKind::Ask => "wants to start another agent",
        _ => "asks for your permission",
    };
    format!("{who} {what}{place}")
}

/// The name of the agent behind `run_id`, and its session if that is not the open one.
pub(crate) fn asker(state: &AttachState, run_id: &str, unknown: &str) -> (String, String) {
    let Some(run) = state.run(run_id) else {
        return (unknown.to_owned(), String::new());
    };
    let here = state.selected_run_id().as_deref() == Some(run_id) && !state.new_session_draft;
    if here && run.parent_run_id.is_none() {
        return (role_label(&run.role_name), String::new());
    }
    let place = if here {
        String::new()
    } else {
        let parent = run.parent_run_id.as_deref().and_then(|id| state.run(id));
        let title = state.run_title(parent.unwrap_or(run));
        format!(" in “{}”", truncate(&title, 30))
    };
    (run.display_name(), place)
}

/// The request itself, line by line.
pub(crate) fn approval_lines(request: &ApprovalRequest) -> Vec<(String, Ink)> {
    let mut lines = Vec::new();
    let mut add = |text: &str, ink: Ink| {
        lines.extend(text.lines().map(|line| (line.replace('\t', "    "), ink)));
    };
    let preview = request.input_preview.trim();
    let Ok(Value::Object(mut fields)) = serde_json::from_str::<Value>(preview) else {
        add(&request.summary, Ink::Text);
        if !preview.is_empty() && !request.summary.contains(preview) {
            add(preview, Ink::Soft);
        }
        if preview.starts_with('{') {
            add(
                "This request is too long for Dingo to show it all. Deny it if you need the rest.",
                Ink::Bad,
            );
        }
        return lines;
    };
    let mut take = |names: &[&str]| {
        names.iter().find_map(|name| match fields.remove(*name)? {
            Value::Null => None,
            Value::String(text) => Some(text),
            // Codex sends a command as a list of words.
            Value::Array(words) if words.iter().all(Value::is_string) => Some(
                words
                    .iter()
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>()
                    .join(" "),
            ),
            other => Some(other.to_string()),
        })
    };
    let command = take(&["command", "cmd", "CommandLine"]);
    let path = take(&["path", "file_path", "filePath", "notebook_path"]);
    let old = take(&["old_string", "old_str", "old_text"]);
    let new = take(&["new_string", "new_str", "new_text", "content", "contents"]);
    let patch = take(&["patch", "diff"]);
    let reason = take(&["reason", "description"]);
    for text in [&command, &path].into_iter().flatten() {
        add(text, Ink::Text);
    }
    for (text, mark, ink) in [(old, "−", Ink::Bad), (new, "+", Ink::Good)] {
        for line in text.iter().flat_map(|text| text.lines()) {
            add(&format!("{mark} {line}"), ink);
        }
    }
    for line in patch.iter().flat_map(|patch| patch.lines()) {
        let ink = match line.as_bytes().first() {
            Some(b'+') => Ink::Good,
            Some(b'-') => Ink::Bad,
            _ => Ink::Soft,
        };
        add(line, ink);
    }
    // The summary of Dingo's own tools repeats the input on one line, cut after a while.
    let said = request
        .summary
        .strip_prefix(&format!("{}:", request.tool_name))
        .unwrap_or(&request.summary)
        .trim();
    let start = said.trim_end_matches("...");
    let one_line = |text: &String| text.split_whitespace().collect::<Vec<_>>().join(" ");
    let repeated = start.starts_with('{')
        || [&command, &path]
            .into_iter()
            .flatten()
            .any(|text| one_line(text).contains(start) || said.contains(text.as_str()));
    if !said.is_empty() && !repeated {
        add(said, Ink::Soft);
    }
    if let Some(reason) = reason {
        add(&format!("Reason: {reason}"), Ink::Soft);
    }
    for (name, value) in fields {
        let value = match value {
            Value::Null => continue,
            Value::String(text) => text,
            other => other.to_string(),
        };
        let name = match name.as_str() {
            "cwd" => "Folder",
            "networkApprovalContext" => "Network",
            "additionalPermissions" => "Also asks for",
            other => other,
        };
        add(&format!("{name}: {value}"), Ink::Soft);
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lines(tool: &str, summary: &str, preview: &str) -> Vec<String> {
        approval_lines(&ApprovalRequest {
            request_id: "a".to_owned(),
            run_id: "r".to_owned(),
            tool_name: tool.to_owned(),
            summary: summary.to_owned(),
            input_preview: preview.to_owned(),
            input_json: String::new(),
        })
        .into_iter()
        .map(|(line, _)| line)
        .collect()
    }

    #[test]
    fn a_change_shows_what_changes() {
        let preview = r#"{"file_path":"src/a.rs","old_string":"let a = 1;","new_string":"let a = 2;\nlet b = 3;"}"#;
        assert_eq!(
            lines("edit", "edit: src/a.rs", preview),
            ["src/a.rs", "− let a = 1;", "+ let a = 2;", "+ let b = 3;"]
        );
    }

    #[test]
    fn a_command_shows_its_folder_reason_and_host() {
        let preview = r#"{"command":"curl x","cwd":"/work","reason":"Needs the list",
            "networkApprovalContext":{"host":"example.com"}}"#;
        let shown = lines("bash", "Allow this Codex network request?", preview);
        for wanted in [
            "curl x",
            "Allow this Codex network request?",
            "Reason: Needs the list",
            "Folder: /work",
            r#"Network: {"host":"example.com"}"#,
        ] {
            assert!(
                shown.iter().any(|line| line == wanted),
                "{wanted}: {shown:?}"
            );
        }
    }

    #[test]
    fn a_command_is_not_said_twice() {
        let shown = lines("bash", "bash: git push", r#"{"command":"git push"}"#);
        assert_eq!(shown, ["git push"]);
        let long = format!("echo one\ntwo {}", "x".repeat(300));
        let summary = format!("bash: echo one two {}...", "x".repeat(200));
        let preview = serde_json::json!({ "command": long }).to_string();
        assert_eq!(lines("bash", &summary, &preview).join("\n"), long);
    }

    #[test]
    fn a_request_that_was_cut_says_so() {
        let shown = lines(
            "write",
            "write: a.txt",
            r#"{"path":"a.txt","content":"aaa..."#,
        );
        assert!(shown.last().unwrap().contains("too long"), "{shown:?}");
        let turn = lines("external_cli", "Allow one claude turn in /work?", "/work");
        assert_eq!(turn, ["Allow one claude turn in /work?"]);
    }
}
