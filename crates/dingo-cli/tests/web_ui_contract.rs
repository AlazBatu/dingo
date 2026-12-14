//! Contract tests for the embedded single-file Web UI (`src/web/index.html`).
//!
//! The UI ships as inline HTML/JS without a JavaScript test runner, so these
//! tests pin the rendering contracts that the UX review called out: merge-ready
//! work is not live execution, unchanged transcripts are not rebuilt, external
//! subagents are named, errors lead with recovery, and completed agents fold.

const UI: &str = include_str!("../src/web/index.html");

fn script() -> &'static str {
    let start = UI.find("<script>").expect("inline script start") + "<script>".len();
    let end = UI[start..].find("</script>").expect("inline script end") + start;
    &UI[start..end]
}

fn assignment_line(name: &str) -> &'static str {
    script()
        .lines()
        .find(|line| line.trim_start().starts_with(&format!("var {name} =")))
        .unwrap_or_else(|| panic!("{name} assignment"))
}

#[test]
fn merge_ready_is_not_live_execution() {
    let live = assignment_line("ACTIVE_STATUSES");
    assert!(
        !live.contains("ready_for_merge"),
        "ready_for_merge must not tick a clock or own a spinner: {live}"
    );
    let span = script();
    assert!(span.contains("else if (r.status === 'ready_for_merge') counts.ready++;"));
    assert!(span.contains("' merge ready'"));
}

#[test]
fn merge_ready_rows_stop_their_clock_and_say_so() {
    let span = script();
    assert!(span.contains("function endOf(r)"));
    assert!(span.contains("ACTIVE_STATUSES[r.status] ? Date.now()"));
    assert!(
        span.contains("'waiting · ' + secs + 's'"),
        "a merge-ready bar must read as waiting, not running"
    );
}

#[test]
fn chat_render_skips_unchanged_transcripts() {
    let span = script();
    assert!(span.contains("function transcriptSignature("));
    assert!(span.contains("container.__sig === sig"));
}

#[test]
fn sidebar_and_header_renders_are_guarded() {
    let span = script();
    assert!(span.contains("renderSidebar.__sig === sidebarSig"));
    assert!(span.contains("hdr.__sig === headerSig"));
}

#[test]
fn error_leads_with_recovery_and_keeps_diagnostics_collapsed() {
    let span = script();
    assert!(span.contains("function buildErrorBlock("));
    assert!(span.contains("el('details', 'err-detail')"));
    assert!(span.contains("No start event was recorded"));
    assert!(span.contains("navigator.clipboard.writeText(raw)"));
    assert!(span.contains("filter === 'errors' ? false"));
}

#[test]
fn external_subagent_spawns_are_named_as_untracked() {
    let span = script();
    assert!(span.contains("EXTERNAL_SPAWN_TOOLS"));
    assert!(span.contains("Subagent not tracked"));
    assert!(span.contains("Spawn via Dingo"));
    assert!(span.contains("Tracked agents"));
}

#[test]
fn completed_agents_can_be_folded_away() {
    let span = script();
    assert!(span.contains("mapHideDone"));
    assert!(span.contains("function visibleAgentMembers("));
    assert!(span.contains("done hidden"));
    assert!(span.contains("childrenOf[target].push(m.run)"));
    assert!(span.contains("state.mapMode !== 'chat' && state.mapHideDone"));
}

#[test]
fn timeline_rows_lead_with_the_task_and_label_tokens() {
    let span = script();
    assert!(span.contains("function taskSummary("));
    assert!(span.contains("swimlane-summary"));
    assert!(span.contains("formatTokens(tok) + ' tokens'"));
}

#[test]
fn dynamic_text_never_goes_through_inner_html() {
    assert!(
        !UI.contains("innerHTML"),
        "render dynamic text with textContent"
    );
}
