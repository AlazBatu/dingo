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

#[test]
fn toolbar_tools_live_inside_settings_menu() {
    let settings_start = UI.find("id=\"settings-backdrop\"").expect("settings page");
    let settings_end = settings_start
        + UI[settings_start..]
            .find("<!-- First-run Setup Wizard -->")
            .expect("settings page end");
    for id in ["auth-btn", "quota-btn", "merge-queue-btn"] {
        let needle = format!("id=\"{id}\"");
        let at = UI.find(&needle).unwrap_or_else(|| panic!("missing {id}"));
        assert!(
            at > settings_start && at < settings_end,
            "{id} must live inside the settings page"
        );
    }
    assert!(
        !UI.contains("id=\"settings-pop\""),
        "old compact settings popover is gone"
    );
    assert!(!UI.contains("id=\"auth-btn\" class=\"icon-btn\""));
    assert!(!UI.contains("id=\"quota-btn\" class=\"icon-btn\""));
    assert!(!UI.contains("id=\"merge-queue-btn\" class=\"icon-btn\""));
    let span = script();
    assert!(span.contains("function closeSettingsMenu("));
    assert!(span.contains("function openSettingsPage("));
    assert!(span.contains(
        "if (e.key === 'Escape') { e.preventDefault(); closeSettingsMenu(true); return; }"
    ));
    assert!(span.contains("openSettingsPage('providers'"));
    assert!(span.contains("stopAuthPolling();"));
    assert!(!span.contains("openModal('Connections & Logins'"));
    assert!(!span.contains("openModal('Model Usage & Quotas'"));
}

#[test]
fn settings_page_has_left_nav_and_all_sections() {
    assert!(UI.contains("id=\"settings-backdrop\""));
    assert!(UI.contains("role=\"dialog\" aria-modal=\"true\" aria-labelledby=\"settings-title\""));
    assert!(UI.contains("class=\"settings-nav\" role=\"tablist\""));
    assert!(UI.contains("data-settings-section=\"general\""));
    assert!(UI.contains("aria-current=\"page\""));
    for (nav, pane) in [
        ("settings-nav-general", "general"),
        ("auth-btn", "providers"),
        ("quota-btn", "quota"),
        ("settings-nav-mcp", "mcp"),
        ("settings-nav-notifications", "notifications"),
        ("settings-nav-learning", "learning"),
        ("settings-nav-maintenance", "maintenance"),
        ("merge-queue-btn", "merge"),
        ("settings-nav-about", "about"),
    ] {
        assert!(UI.contains(&format!("id=\"{nav}\"")), "missing nav {nav}");
        assert!(
            UI.contains(&format!("id=\"settings-pane-{pane}\"")),
            "missing pane {pane}"
        );
    }
    for pane in [
        "general",
        "providers",
        "quota",
        "mcp",
        "notifications",
        "learning",
        "maintenance",
        "merge",
        "about",
    ] {
        assert!(
            UI.contains(&format!("data-settings-pane=\"{pane}\"")),
            "pane {pane} must be addressable"
        );
    }
    assert!(UI.contains("for=\"perm-mode-select\""));
    assert!(UI.contains("for=\"effort-select\""));
    assert!(UI.contains("for=\"accent-select\""));
    assert!(UI.contains("id=\"settings-setup-wizard-btn\""));
    assert!(UI.contains("id=\"settings-pane-merge\""));
    assert!(
        UI.contains("id=\"settings-maintenance-card\"")
            || script().contains("settings-maintenance-card")
    );
    let span = script();
    assert!(span.contains("function openSettingsPage("));
    assert!(span.contains("function selectSettingsSection("));
    assert!(span.contains("function closeSettingsMenu("));
    assert!(span.contains("function renderQuotaPane("));
    assert!(span.contains("function renderMergeQueuePane("));
    assert!(span.contains("function renderSettingsMaintenance("));
    assert!(span.contains("function renderAboutPane("));
    assert!(span.contains("aria-selected"));
    assert!(span.contains("aria-current"));
    assert!(UI.contains("scrollbar-width: thin"));
    let media = UI
        .find("@media (max-width: 720px) {\n      .settings-backdrop")
        .or_else(|| UI.find(".settings-nav {\n        flex-direction: row"))
        .expect("responsive settings nav collapse");
    assert!(media > 0);
}

#[test]
fn learning_settings_exposes_provider_model_and_save_controls() {
    for needle in [
        "id=\"settings-nav-learning\"",
        "data-settings-section=\"learning\"",
        "id=\"settings-pane-learning\"",
        "data-settings-pane=\"learning\"",
        "<h3>Skill learning</h3>",
        "Model for /learn, /learn explore and background learning.",
        "for=\"learning-worker-select\"",
        "id=\"learning-worker-select\"",
        "Use worker model",
        "id=\"learning-model-select\"",
        "id=\"learning-model-input\"",
        "id=\"learning-save-btn\"",
    ] {
        assert!(
            UI.contains(needle),
            "learning settings must include: {needle}"
        );
    }
    let span = script();
    for needle in [
        "function populateLearningSettings(",
        "function saveLearningSettings(",
        "role_model: { role: 'learner', worker: worker, model: model || null }",
        "toast('Learning model updated', 'success')",
        "state.config.role_routing.learner = {",
    ] {
        assert!(
            span.contains(needle),
            "learning settings script must include: {needle}"
        );
    }
    assert!(
        span.contains("{ cmd: '/learn', insert: '/learn', desc: 'Extract a reusable skill from this session (learn_skill)' }"),
        "/learn command must remain available"
    );
}

#[test]
fn mcp_panel_uses_management_endpoints() {
    let span = script();
    for needle in [
        "/api/mcp?project_root=",
        "encodeURIComponent(root)",
        "apiPost('/api/mcp'",
        "action: 'add'",
        "action: 'toggle'",
        "action: 'remove'",
        "apiPost('/api/mcp/test'",
        "parseMcpArgs",
        "mcp-empty-state",
        "mcp-form-error",
        "data-mcp-test",
        "data-mcp-toggle",
        "data-mcp-remove",
        "data-mcp-remove-confirm",
        "Testing…",
        "Connection failed",
        "function loadMcpServers(",
        "function mcpTestServer(",
    ] {
        assert!(span.contains(needle), "MCP panel must include: {needle}");
    }
    assert!(UI.contains(".mcp-card"));
    assert!(UI.contains(".mcp-form"));
}

#[test]
fn setup_wizard_supports_basic_and_advanced() {
    assert!(UI.contains("id=\"onboarding-backdrop\""));
    assert!(UI.contains("role=\"dialog\" aria-modal=\"true\" aria-labelledby=\"onboarding-title\""));
    let span = script();
    for needle in [
        "apiGet('/api/onboarding')",
        "apiPost('/api/onboarding'",
        "{ complete: true, mode: mode }",
        "{ complete: false, mode: 'basic' }",
        "ONBOARDING_ADAPTERS",
        "ONBOARDING_SCENARIOS",
        "apiPost('/api/providers/login'",
        "apiPost('/api/keys'",
        "apiPost('/api/providers/verify'",
        "function checkOnboarding(",
        "function openOnboardingWizard(",
        "function finishOnboarding(",
        "onboarding-finish-btn",
        "onboarding-skip-btn",
        "onboarding-basic-btn",
        "onboarding-advanced-btn",
        "finishOnboarding('advanced'",
        "draftPrompt",
        "settings-setup-wizard-btn",
    ] {
        assert!(span.contains(needle), "setup wizard must include: {needle}");
    }
    assert!(span.contains("if (onboardingOpen)"));
    assert!(span.contains("onboardingState.complete = (data && typeof data.complete === 'boolean') ? data.complete : true;"));
    assert!(UI.contains(".onboarding-grid"));
    assert!(UI.contains(".onboarding-scenarios"));
}

#[test]
fn update_banner_and_about_surface_update_contract() {
    assert!(UI.contains("id=\"update-banner\""));
    let span = script();
    for needle in [
        "/api/update",
        "/api/update?force=1",
        "Update available:",
        "update_available",
        "checked_at",
        "function loadUpdateInfo(",
        "function renderAboutPane(",
        "about-check-update-btn",
        "update-banner-open",
        "update-banner-dismiss",
        "Checking for updates…",
    ] {
        assert!(span.contains(needle), "update UI must include: {needle}");
    }
    assert!(span.contains("loadUpdateInfo(false);"));
    assert!(span.contains("loadUpdateInfo(true)"));
    assert!(UI.contains(".update-banner"));
}

#[test]
fn auth_badge_uses_theme_tokens() {
    let start = UI.find(".auth-badge {").expect(".auth-badge rule");
    let end = start + UI[start..].find('}').expect("auth-badge rule end");
    let rule = &UI[start..end];
    assert!(
        !rule.contains("var(--green)"),
        "badge must not hard-bind green: {rule}"
    );
    assert!(
        !rule.contains("oklch("),
        "badge must use theme tokens: {rule}"
    );
    assert!(
        rule.contains("var(--accent") || rule.contains("var(--bg-selected-soft)"),
        "badge must follow accent/neutral tokens: {rule}"
    );
    assert!(
        !UI.contains("#22c55e"),
        "no hard-coded bright green fallback"
    );
    assert!(!UI.contains("#f59e0b"), "no hard-coded amber fallback");
}

#[test]
fn merge_queue_modal_scrolls_its_body_only() {
    let span = script();
    assert!(span.contains("box.classList.add('modal-mq')"));
    assert!(span.contains("el('div', 'mq-body')"));
    assert!(span.contains("body.appendChild(list)"));
    let modal_start = UI.find(".modal.modal-mq {").expect("merge modal rule");
    let modal_end = modal_start + UI[modal_start..].find('}').expect("merge modal rule end");
    let modal_rule = &UI[modal_start..modal_end];
    assert!(modal_rule.contains("max-height: 90vh"));
    assert!(modal_rule.contains("overflow: hidden"));
    let body_start = UI.find(".mq-body {").expect("mq-body rule");
    let body_end = body_start + UI[body_start..].find('}').expect("mq-body rule end");
    assert!(UI[body_start..body_end].contains("overflow-y: auto"));
    let list_start = UI.find(".mq-list {").expect("mq-list rule");
    let list_end = list_start + UI[list_start..].find('}').expect("mq-list rule end");
    let list_rule = &UI[list_start..list_end];
    assert!(
        !list_rule.contains("overflow-y: auto"),
        "no nested scroll: {list_rule}"
    );
    assert!(
        !list_rule.contains("max-height"),
        "list must not cap its own height: {list_rule}"
    );
    let branch_start = UI.find(".mq-branch {").expect("mq-branch rule");
    let branch_end = branch_start + UI[branch_start..].find('}').expect("mq-branch rule end");
    let branch_rule = &UI[branch_start..branch_end];
    assert!(branch_rule.contains("white-space: normal"), "{branch_rule}");
    assert!(
        branch_rule.contains("overflow-wrap: anywhere"),
        "{branch_rule}"
    );
    let path_start = UI.find(".mq-group-path {").expect("mq-group-path rule");
    let path_end = path_start + UI[path_start..].find('}').expect("mq-group-path rule end");
    let path_rule = &UI[path_start..path_end];
    assert!(path_rule.contains("white-space: normal"), "{path_rule}");
    assert!(path_rule.contains("overflow-wrap: anywhere"), "{path_rule}");
}

#[test]
fn composer_images_keep_chips_and_insert_inline_path_resolved_references() {
    let span = script();
    assert!(span.contains("function attachmentMarker("));
    assert!(span.contains("return '[image ' + n + ']';"));
    assert!(span.contains("insertAtCaret(textarea, marker);"));
    assert!(span.contains("function removeAttachmentMarker("));
    assert!(span.contains("function resolveAttachmentPrompt("));
    assert!(span.contains("var text = resolveAttachmentPrompt(rawText, attached);"));
    assert!(
        span.contains(r"\[image:\s*([^\]\n]+)\]"),
        "tokenRe must keep rendering backend [image: path] references as chips"
    );
    // Inline markers are numbered by pendingAttachments order and remain previewable at the top.
    let attachments_start = UI
        .find("id=\"composer-attachments\"")
        .expect("composer attachments");
    let input_start = UI.find("id=\"main-input\"").expect("main input");
    assert!(
        attachments_start < input_start,
        "preview chips stay above the composer input"
    );
}

#[test]
fn user_messages_offer_undo_with_revert_files_choice() {
    let span = script();
    assert!(span.contains("undoBtn = el('button', 'undo-text', '↶')"));
    assert!(span.contains("undoBtn.title = 'Undo to this point'"));
    assert!(span.contains("function confirmUndoMessage("));
    assert!(span.contains("openModal('Confirm Undo'"));
    assert!(span.contains("checkbox.id = 'undo-revert-files'"));
    assert!(span.contains("checkbox.checked = true"));
    assert!(span.contains("' Revert file changes'"));
    assert!(span.contains("function rewindStepsForUserTurn("));
    assert!(span.contains("function doUndoToTurn("));
    assert!(span.contains("revert_files: !!revertFiles"));
}

#[test]
fn run_header_uses_dingo_character_instead_of_status_pill() {
    let span = script();
    assert!(!span.contains("el('span', 'status-pill ' + cur.status"));
    assert!(span.contains("renderRunDingo(cur.status)"));
    assert!(span.contains("var RUN_DINGO_RUNNING_FRAMES"));
    assert!(span.contains("RUN_DINGO_POSES[mood]"));
    assert!(span.contains("if (status === 'failed') return 'failed';"));
    assert!(span.contains("if (status === 'cancelled') return 'cancelled';"));
    assert!(span.contains("pet.title = label;"));
    assert!(span.contains("pet.setAttribute('aria-label', label);"));
    assert!(UI.contains(".run-dingo.is-running .run-dingo-frame"));
    assert!(UI.contains("@keyframes dingo-run-frame"));
    assert!(UI.contains(".run-dingo.is-running .run-dingo-frame { animation: none; }"));
}

#[test]
fn run_dingo_is_a_braille_side_profile_animation() {
    let span = script();
    assert!(
        !span.contains('\u{15d2}'),
        "old kaomoji ear glyph must be gone"
    );
    assert!(
        !span.contains('\u{1d25}'),
        "old kaomoji face glyph must be gone"
    );
    assert!(!span.contains(":>"));
    assert!(
        span.contains('\u{2800}'),
        "frames use Braille dot-matrix art"
    );
    let run_start = span
        .find("var RUN_DINGO_RUNNING_FRAMES = [")
        .expect("running frame table");
    let run_end = run_start
        + span[run_start..]
            .find("];")
            .expect("running frame table end");
    let running = &span[run_start..run_end];
    assert_eq!(
        running.matches(".join('\\n')").count(),
        6,
        "running animation ships six frames: {running}"
    );
    let poses = &span[run_end..];
    let poses_end = poses.find("};").expect("pose table end");
    let poses = &poses[..poses_end];
    let waiting_start = poses.find("waiting: [").expect("waiting poses");
    let waiting_end = waiting_start
        + poses[waiting_start..]
            .find("],")
            .expect("waiting poses end");
    let waiting = &poses[waiting_start..waiting_end];
    assert_eq!(
        waiting.matches(".join('\\n')").count(),
        2,
        "idle waiting ships a two-frame sitting tail-wag: {waiting}"
    );
    assert!(UI.contains(".run-dingo.is-waiting .run-dingo-frame"));
    assert!(UI.contains("@keyframes dingo-wag-frame"));
    assert!(UI.contains(".run-dingo.is-waiting .run-dingo-frame { animation: none; }"));
}

#[test]
fn map_source_switch_can_leave_past_workflows_for_live_agents() {
    assert!(UI.contains("id=\"map-source-bar\""));
    assert!(UI.contains("id=\"map-source-agents\""));
    assert!(UI.contains("id=\"map-source-workflow\""));
    assert!(UI.contains("id=\"map-workflow-select\""));
    let span = script();
    for needle in [
        "workflowRunsBySession:",
        "workflowSource: 'auto'",
        "function extractWorkflowSnapshots(",
        "function selectWorkflowSnapshot(",
        "function workflowIsActive(",
        "function liveAgentRunsOutsideWorkflow(",
        "function resolveMapSource(",
        "function renderMapSourceControls(",
        "if (!workflowIsActive(wf)) return 'agents';",
        "if (liveAgentRunsOutsideWorkflow(family, wf).length) return 'agents';",
        "if (wf && (source || resolveMapSource(family)) === 'workflow')",
        "state.workflowSource = 'agents';",
        "state.workflowSource = 'workflow';",
        "state.workflowSelectionPinned = true;",
        "workflowSnapshotsFor(state.selectedId)",
    ] {
        assert!(
            span.contains(needle),
            "map source switch must include: {needle}"
        );
    }
}

#[test]
fn user_facing_role_labels_use_pack_display_names() {
    let span = script();
    for needle in [
        "var PACK_ROLE_LABELS = {",
        "orchestrator: 'Alpha'",
        "worker: 'Hunter'",
        "planner: 'Scout'",
        "reviewer: 'Watchdog'",
        "function packRoleLabel(role)",
        "renderCostBreakdownCard('By Agent', cost.by_agent, true)",
        "packRoleLabel(bucketLabel)",
        "packRoleLabel(r.role_name || 'worker')",
        "packRoleLabel(m.source_run.role || '')",
        "packRoleLabel(role) + ' <backend> [model]`'",
        "packRoleLabel(r.role_name || 'session')",
        "packRoleLabel(m.role || 'msg')",
        "toast('Watchdog worker: '",
    ] {
        assert!(span.contains(needle), "role labels must include: {needle}");
    }
    assert!(UI.contains("for=\"reviewer-worker-select\">Watchdog worker</label>"));
    assert!(UI.contains("assigned to the Watchdog role."));
    assert!(!UI.contains("Reviewer worker"));
    assert!(!UI.contains("reviewer role"));
}

#[test]
fn workflow_modal_runs_live_preflight_and_chat_draft_start() {
    let span = script();
    for needle in [
        "openWorkflowModal(initialTask)",
        "var draftTask = initialTask == null ? '' : String(initialTask);",
        "var mainDraft = document.getElementById('main-input');",
        "taskEl.value = draftTask;",
        "'/api/workflows/preflight'",
        "function loadWorkflowPreflight()",
        "function renderPreflight()",
        "preflightEl.id = 'wf-preflight'",
        "data-testid', 'workflow-preflight'",
        "data-testid', 'workflow-preflight-seat-'",
        "data-testid', 'workflow-preflight-warning'",
        "data-testid', 'workflow-preflight-summary'",
        "data-testid', 'workflow-preflight-retry'",
        "'Live auth preflight'",
        "'Checking provider logins and seat preview…'",
        "'Substituted'",
        "'Skipped'",
        "'blocked by '",
        "seat.substituted_from",
        "data.warnings",
        "data.runnable === false",
        "runBtn.disabled = wfState.launching || !ready;",
        "function applyDetail(name, detail)",
        "renderPreview();\n          loadWorkflowPreflight();",
        "renderPreview();\n            loadWorkflowPreflight();",
        "'/api/workflows/run'",
        "workflow_name: launchName",
        "task: task",
        "parent_run_id: state.selectedId || null",
    ] {
        assert!(
            span.contains(needle),
            "workflow run preflight must include: {needle}"
        );
    }
}

#[test]
fn failed_workflow_steps_offer_in_place_retry() {
    let span = script();
    for needle in [
        "'/api/workflows/retry-step'",
        "function retryWorkflowStep(workflowRunId, stepId, sessionRunId, fromStatus)",
        "step_id: stepId",
        "run_id: workflowRunId",
        "var retryKey = wf.id + ':' + step.step_id;",
        "retryWorkflowStep(wf.id, step.step_id, state.selectedId, step.status);",
        "loadWorkflowGraph(sessionId);",
        "function clearResolvedWorkflowRetries(wf)",
        "list.forEach(clearResolvedWorkflowRetries);",
        "Keep the retry guard until a graph refresh observes the status change.",
        "var retryEntry = { fromStatus: fromStatus || 'failed', sessionId: sessionId };",
        "function sessionCurrent() { return state.selectedId === sessionId; }",
        "if (state.workflowRetrying[key] !== retryEntry || !sessionCurrent()) return;",
        "if (!sessionCurrent()) return;",
        "function finishRetry() {",
        "setTimeout(finishRetry, 12000);",
        "if (state.selectedId !== runId) return;",
        "setTimeout(refreshAfterRetry, 450);",
        "var retryable = step.status === 'failed' || step.status === 'skipped' || step.status === 'cancelled';",
        "el('button', 'wf-node-retry', retrying ? 'Retrying…' : 'Retry step')",
        "data-testid', 'workflow-retry-step-' + step.step_id",
        "workflowRetrying:",
        "ev.stopPropagation();",
        "Retry ' + step.step_id + ' without rerunning completed steps",
    ] {
        assert!(
            span.contains(needle),
            "workflow step retry must include: {needle}"
        );
    }
    assert!(UI.contains(".wf-node-retry"));
    assert!(UI.contains(".wf-preflight"));
}

#[test]
fn workflow_cards_measure_their_own_height_and_step_run_time() {
    let span = script();
    for needle in [
        "entry.card.offsetHeight",
        "entry.h = Math.max(NODE_H, Math.round(measured));",
        "var hasRunMs = step.run_ms != null && step.run_ms !== '';",
        "var runLabel = unstarted ? '—' : formatDurationMs(stepRunMs);",
        "card.dataset.stepRunMs",
        "timingRow.appendChild(el('span', 'wf-timing-pill is-run', 'run ' + runLabel));",
    ] {
        assert!(
            span.contains(needle),
            "workflow card layout must include: {needle}"
        );
    }
    let error_start = UI.find(".wf-node-error {").expect("workflow error rule");
    let error_end = error_start
        + UI[error_start..]
            .find('}')
            .expect("workflow error rule end");
    let rule = &UI[error_start..error_end];
    assert!(rule.contains("white-space: normal"), "{rule}");
    assert!(rule.contains("overflow-wrap: anywhere"), "{rule}");
}

#[test]
fn learn_slash_command_fills_and_sends_prompt_without_writing_files() {
    let span = script();
    for needle in [
        "{ cmd: '/learn', insert: '/learn', desc: 'Extract a reusable skill from this session (learn_skill)' }",
        "{ cmd: '/learn explore', insert: '/learn explore', desc: 'Suggest candidate skills without writing' }",
        "function learnPrompt(rawArgs)",
        "function sendLearnPrompt(rawArgs)",
        "if (cmd === '/learn') {",
        "resolveAttachmentPrompt(learnPrompt(rest), attached)",
        "'Extract a reusable skill from the current session and save it with the `learn_skill` tool.\\n'",
        "steps or gotchas. Do not call `learn_skill` and do not write or edit any files. Recommend the best '",
        "{ title: 'Learn skill', sub: 'Extract a reusable skill from this session', run: function () { sendLearnPrompt(''); } }",
        "{ title: 'Learn skill (explore)', sub: 'Suggest candidate skills without writing', run: function () { sendLearnPrompt('explore'); } }",
    ] {
        assert!(
            span.contains(needle),
            "learn slash command must include: {needle}"
        );
    }
}

#[test]
fn learn_skill_suggestion_card_contract() {
    let span = script();
    for needle in [
        "id=\"skill-candidate-card\"",
        "id=\"skills-scan-btn\"",
        "/api/skills/candidates?project_root=",
        "/api/skills/candidates/approve",
        "/api/skills/candidates/reject",
        "/api/skills/explore",
        "function loadSkillCandidates(",
        "function renderSkillCandidateCard(",
        "function openSkillCandidateModal(",
        "function triggerSkillExplore(",
        "function decideSkillCandidate(",
        "skill önerisi",
        "detay gör",
        "id = 'skill-candidate-open-btn'",
        "id = 'skill-candidate-modal'",
        "id = 'skill-candidate-modal-body'",
        "id = 'skill-candidate-approve-btn'",
        "id = 'skill-candidate-reject-btn'",
        "Dismiss / Reject",
        "Approve",
    ] {
        assert!(
            UI.contains(needle) || span.contains(needle),
            "learn V2b skill suggestion UI must include: {needle}"
        );
    }
    assert!(
        !UI.contains("innerHTML"),
        "learn V2b UI must not use innerHTML"
    );
}

#[test]
fn composer_shows_dismissible_quick_tips_for_real_features() {
    for needle in [
        "id=\"composer-tips\"",
        "id=\"composer-tip-text\"",
        "id=\"composer-tip-dismiss\"",
        "aria-live=\"polite\"",
        "aria-label=\"Dismiss feature tips\"",
    ] {
        assert!(
            UI.contains(needle),
            "composer tips markup must include: {needle}"
        );
    }
    assert!(
        UI.contains(".composer-tip-text { flex: 1; min-width: 0; overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }"),
        "composer tip text must fit narrow screens without overflowing"
    );
    assert!(
        UI.contains("prefers-reduced-motion: reduce"),
        "composer tips must respect reduced-motion preferences"
    );
    let span = script();
    for needle in [
        "var COMPOSER_TIPS = [",
        "Use /learn explore to scan this session for reusable skills",
        "Press Up/Down to browse previous prompts",
        "/workflow starts a DAG workflow",
        "type @file to add context",
        "\u{2318}K opens the command palette",
        "var COMPOSER_TIPS_KEY = 'dingo.composerTips.dismissed';",
        "function updateComposerTips()",
        "function dismissComposerTips()",
        "var show = !typing && !composerTipsDismissed();",
        "function rotateComposerTips()",
        "matchMedia('(prefers-reduced-motion: reduce)')",
        "setInterval(rotateComposerTips, 8000);",
        "composerTipDismiss.addEventListener('click', dismissComposerTips);",
        "localStorage.setItem(COMPOSER_TIPS_KEY, '1');",
    ] {
        assert!(
            span.contains(needle),
            "composer tips script must include: {needle}"
        );
    }
    assert!(
        !UI.contains("composerChatIsEmpty"),
        "composer tips must not gate on an empty chat"
    );
    assert!(
        !UI.contains("innerHTML"),
        "composer tips must not use innerHTML"
    );
}
