use super::*;

/// Tries to attach a clipboard image to the active prompt.
///
/// Returns `false` when the clipboard holds no image (or no data directory is
/// available) so the caller keeps the plain text-paste behavior untouched.
pub(crate) fn trigger_paste_image(state: &mut AttachState) -> bool {
    if !state.pending_approvals.is_empty()
        || state.confirm_merge.is_some()
        || state.confirm_delete.is_some()
        || state.confirm_rewind.is_some()
    {
        return false;
    }
    let Some(data_dir) = state
        .data_dir
        .clone()
        .or_else(|| dingo_core::config::resolve_data_dir().ok())
    else {
        return false;
    };
    let run_key = if state.new_session_draft {
        None
    } else {
        state.selected_run_id()
    };
    let run_key = run_key.as_deref().unwrap_or("draft");
    let Ok(path) = attach_clipboard_image(&data_dir, run_key) else {
        return false;
    };

    let reference = format!("[image: {}] ", path.display());
    state.history_idx = None;
    state.slash_selected_idx = 0;
    state.slash_dismissed = false;
    match state.focus {
        FocusPane::Subagent => state.subagent_input.insert_str(&reference),
        _ => state.input_buf.insert_str(&reference),
    }
    state.banner = Some(format!("image attached: {}", path.display()));
    true
}

pub(crate) fn trigger_diff_toggle(state: &mut AttachState, writer: &mut LocalStream) {
    state.right_mode = match state.right_mode {
        RightMode::Chat | RightMode::Commits => {
            if let Some(run_id) = state.selected_run_id() {
                state.send_or_warn(writer, &ClientRequest::GetDiff { run_id });
            }
            RightMode::Diff
        }
        RightMode::Diff => RightMode::Chat,
    };
}

pub(crate) fn trigger_commits_toggle(state: &mut AttachState, writer: &mut LocalStream) {
    state.right_mode = match state.right_mode {
        RightMode::Chat | RightMode::Diff => {
            if let Some(run_id) = state.selected_run_id() {
                state.send_or_warn(
                    writer,
                    &ClientRequest::GetCommits {
                        run_id,
                        limit: Some(25),
                    },
                );
            }
            RightMode::Commits
        }
        RightMode::Commits => RightMode::Chat,
    };
}

pub(crate) fn trigger_merge_confirm(state: &mut AttachState, squash: bool) {
    if let Some(run) = state.selected_run() {
        if !state.active_run_ids.contains(&run.id)
            && matches!(run.status, RunStatus::ReadyForMerge | RunStatus::Completed)
            && run.branch_name.is_some()
        {
            state.confirm_merge = Some((run.id.clone(), squash));
        } else {
            state.banner = Some(format!(
                "Run {} is '{}', not a finished run with a worktree branch",
                short_id(&run.id),
                run.status.as_str()
            ));
        }
    }
}

pub(crate) fn trigger_delete_confirm(state: &mut AttachState) {
    let Some(run) = state.selected_run() else {
        state.banner = Some("No session selected to delete".to_owned());
        return;
    };
    if state.active_run_ids.contains(&run.id) {
        let label = state.run_label(&run.id);
        state.banner = Some(format!(
            "Run {label} is active; cancel it (Ctrl+C or /cancel) before deleting"
        ));
        return;
    }
    state.confirm_delete = Some(run.id.clone());
}

pub(crate) fn trigger_refresh(state: &mut AttachState, writer: &mut LocalStream) {
    state.send_or_warn(writer, &ClientRequest::Snapshot { limit: Some(200) });
    if let Some(run_id) = state.selected_run_id() {
        state.send_or_warn(writer, &ClientRequest::GetEvents { run_id });
    }
}

pub(crate) fn trigger_cancel_selected(state: &mut AttachState, writer: &mut LocalStream) {
    let Some(run_id) = state.selected_run_id() else {
        state.banner = Some("No active run to cancel".to_owned());
        return;
    };
    if !state.active_run_ids.contains(&run_id) {
        state.banner = Some("No active run to cancel".to_owned());
        return;
    }
    if state.send_or_warn(
        writer,
        &ClientRequest::Cancel {
            run_id: run_id.clone(),
        },
    ) {
        state.banner = Some(format!("Cancelling {}...", short_id(&run_id)));
    }
}

/// Cancels the selected active run, or dismisses an open confirm/approval modal.
///
/// `Ctrl+C` must never quit the TUI and must never be trapped by a modal.
pub(crate) fn handle_ctrl_c(state: &mut AttachState, writer: &mut LocalStream) {
    // Denies only the shown request, then advances to the next queued one. A failed write
    // leaves it queued so the modal does not vanish without an answer reaching the daemon.
    if let Some(request_id) = state
        .pending_approvals
        .front()
        .map(|req| req.request_id.clone())
    {
        if state.send_or_warn(
            writer,
            &ClientRequest::Approve {
                request_id,
                approved: false,
            },
        ) {
            state.pending_approvals.pop_front();
            let queued = state.pending_approvals.len();
            state.banner = Some(if queued > 0 {
                format!("Denied pending approval (Ctrl+C, {queued} queued)")
            } else {
                "Denied pending approval (Ctrl+C)".to_owned()
            });
        }
        return;
    }
    if state.confirm_merge.take().is_some() {
        state.banner = Some("Merge cancelled".to_owned());
        return;
    }
    if state.confirm_delete.take().is_some() {
        state.banner = Some("Delete cancelled".to_owned());
        return;
    }
    if state.confirm_rewind.take().is_some() {
        state.banner = Some("Rewind cancelled".to_owned());
        return;
    }
    trigger_cancel_selected(state, writer);
}

pub(crate) fn handle_key_event(
    key: KeyEvent,
    state: &mut AttachState,
    writer: &mut LocalStream,
) -> bool {
    if key.kind != crossterm::event::KeyEventKind::Press {
        return false;
    }
    state.dirty = true;
    // Bind the composer to the selected session before any key can change the selection.
    state.bind_draft_key();

    // Ctrl+C cancels/dismisses; it must be handled before modals so they cannot trap it.
    if key.modifiers.contains(KeyModifiers::CONTROL)
        && matches!(key.code, KeyCode::Char('c') | KeyCode::Char('C'))
    {
        if state.login.is_some() {
            handle_login_ctrl_c(state);
        } else {
            handle_ctrl_c(state, writer);
        }
        return false;
    }

    // The Connections overlay is topmost: it owns every key while open.
    if state.login.is_some() {
        handle_login_key(key, state);
        return false;
    }

    if !state.pending_approvals.is_empty() {
        let decision = match key.code {
            KeyCode::Char('y') | KeyCode::Char('Y') => Some(true),
            KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Esc => Some(false),
            _ => None,
        };
        // Only the front request may be answered; queued ones wait their turn.
        if let Some(decision) = decision {
            // Peek first: if the write fails, the request stays queued and the user can retry.
            let Some(request_id) = state
                .pending_approvals
                .front()
                .map(|req| req.request_id.clone())
            else {
                return false;
            };
            if state.send_or_warn(
                writer,
                &ClientRequest::Approve {
                    request_id,
                    approved: decision,
                },
            ) {
                state.pending_approvals.pop_front();
                let queued = state.pending_approvals.len();
                let base = if decision {
                    "Sent approval"
                } else {
                    "Sent denial"
                };
                state.banner = Some(if queued > 0 {
                    format!("{base} ({queued} queued)")
                } else {
                    base.to_owned()
                });
            }
        }
        return false;
    }

    if let Some((run_id, squash)) = state.confirm_merge.take() {
        if matches!(key.code, KeyCode::Char('y') | KeyCode::Char('Y')) {
            state.send_or_warn(writer, &ClientRequest::Merge { run_id, squash });
        } else {
            state.banner = Some("Merge cancelled".to_owned());
        }
        return false;
    }

    if let Some((run_id, steps)) = state.confirm_rewind.take() {
        if matches!(key.code, KeyCode::Char('y') | KeyCode::Char('Y')) {
            if state.send_or_warn(
                writer,
                &ClientRequest::Rewind {
                    run_id: run_id.clone(),
                    steps,
                    revert_files: true,
                },
            ) {
                state.banner = Some(format!(
                    "Rewinding {} to checkpoint {steps}...",
                    short_id(&run_id)
                ));
            }
        } else {
            state.banner = Some("Rewind cancelled".to_owned());
        }
        return false;
    }

    if let Some(run_id) = state.confirm_delete.take() {
        if matches!(key.code, KeyCode::Char('y') | KeyCode::Char('Y')) {
            state.send_or_warn(
                writer,
                &ClientRequest::DeleteRun {
                    run_id,
                    force: false,
                },
            );
        } else {
            state.banner = Some("Delete cancelled".to_owned());
        }
        return false;
    }

    if state.select_mode && key.code == KeyCode::Esc {
        state.toggle_select_mode();
        return false;
    }

    if key.modifiers.contains(KeyModifiers::CONTROL) {
        match key.code {
            KeyCode::Char('q') | KeyCode::Char('Q') => {
                return true;
            }
            KeyCode::Char('d') | KeyCode::Char('D') => {
                trigger_diff_toggle(state, writer);
                return false;
            }
            KeyCode::Char('l') | KeyCode::Char('L') => {
                trigger_commits_toggle(state, writer);
                return false;
            }
            KeyCode::Char('f') | KeyCode::Char('F') => {
                state.role_filter = state.role_filter.next();
                state.auto_scroll = true;
                return false;
            }
            KeyCode::Char('g') | KeyCode::Char('G') => {
                state.toggle_subagent_pane();
                return false;
            }
            KeyCode::Char('o') | KeyCode::Char('O') => {
                state.toggle_sidebar();
                return false;
            }
            KeyCode::Char('m') | KeyCode::Char('M') => {
                // Legacy terminals emit Ctrl+M identically to Enter, so never
                // bind merge to it; use `m` in the Sessions pane or /merge.
                return false;
            }
            KeyCode::Char('n') | KeyCode::Char('N') => {
                state.open_new_session_draft();
                return false;
            }
            KeyCode::Char('s') | KeyCode::Char('S') => {
                state.toggle_select_mode();
                return false;
            }
            KeyCode::Char('r') | KeyCode::Char('R') => {
                trigger_refresh(state, writer);
                return false;
            }
            KeyCode::Char('x') | KeyCode::Char('X') => {
                trigger_delete_confirm(state);
                return false;
            }
            KeyCode::Char('v') | KeyCode::Char('V') => {
                // Chat panes try an image first; Sessions keeps text-only paste
                // (search box included) by falling through.
                if state.focus != FocusPane::Sessions {
                    let chat_input = state.focus == FocusPane::Chat
                        || matches!(state.subagent_view, SubagentViewMode::Chat(_));
                    if chat_input {
                        trigger_paste_image(state);
                    }
                    return false;
                }
            }
            _ => {}
        }
    }

    if state.focus == FocusPane::Sessions && state.session_search_editing {
        handle_session_search_key(state, key, writer);
        return false;
    }

    match state.focus {
        FocusPane::Sessions => match key.code {
            KeyCode::Esc if !state.session_query.is_empty() => {
                state.session_query.clear();
                sync_session_search(state);
                state.reveal_selected_project();
                state.dirty = true;
            }
            KeyCode::Enter | KeyCode::Tab => {
                state.focus = FocusPane::Chat;
                state.banner = None;
            }
            KeyCode::Char('i') => {
                state.focus = FocusPane::Chat;
                state.banner = None;
            }
            KeyCode::Char('/') => {
                state.session_search_editing = true;
                state.banner = None;
                state.dirty = true;
            }
            KeyCode::Char('f') => {
                state.role_filter = state.role_filter.next();
                state.auto_scroll = true;
            }
            KeyCode::Char('d') => trigger_diff_toggle(state, writer),
            KeyCode::Char('g') => state.toggle_subagent_pane(),
            KeyCode::Char('[') => state.toggle_sidebar(),
            KeyCode::Char('a') => state.toggle_all_projects(writer),
            KeyCode::Char('p') => toggle_project_collapse(state, writer),
            KeyCode::Char('P') => expand_all_projects(state),
            KeyCode::Char('O') => expand_next_collapsed_project(state, writer),
            KeyCode::Char('m') => trigger_merge_confirm(state, false),
            KeyCode::Char('x') => trigger_delete_confirm(state),
            KeyCode::Char('r') => trigger_refresh(state, writer),
            KeyCode::Up | KeyCode::Char('k') => {
                step_tree_selection(state, -1, writer);
            }
            KeyCode::Down | KeyCode::Char('j') => {
                step_tree_selection(state, 1, writer);
            }
            KeyCode::Left | KeyCode::Char('h') => {
                apply_branch_action(state, BranchAction::Collapse, writer);
            }
            KeyCode::Right | KeyCode::Char('l') => {
                apply_branch_action(state, BranchAction::Expand, writer);
            }
            KeyCode::Char(' ') => {
                apply_branch_action(state, BranchAction::Toggle, writer);
            }
            KeyCode::PageUp => {
                state.auto_scroll = false;
                state.scroll = state.scroll.saturating_sub(10);
            }
            KeyCode::PageDown => {
                state.scroll = state.scroll.saturating_add(10);
                if state.scroll >= state.last_max_scroll {
                    state.auto_scroll = true;
                }
            }
            _ => {}
        },
        FocusPane::Chat => {
            let width = state.last_input_width as usize;
            let active_suggestions = if !state.slash_dismissed {
                compute_input_suggestions(
                    &state.input_buf,
                    state.quota_snapshot.as_ref(),
                    &state.skills,
                )
            } else {
                Vec::new()
            };
            match key.code {
                KeyCode::Esc => {
                    if !active_suggestions.is_empty() {
                        state.slash_dismissed = true;
                    } else if state.new_session_draft {
                        state.new_session_draft = false;
                        state.sync_draft_key();
                        state.banner = Some("New session draft cancelled".to_owned());
                    } else if state.show_sidebar {
                        state.focus = FocusPane::Sessions;
                    } else if state.is_subagent_pane_visible(state.last_terminal_width) {
                        state.focus = FocusPane::Subagent;
                    }
                }
                KeyCode::Tab => {
                    if !active_suggestions.is_empty() {
                        let idx = state.slash_selected_idx.min(active_suggestions.len() - 1);
                        state
                            .input_buf
                            .set_text(active_suggestions[idx].insert_text.clone());
                        state.slash_selected_idx = 0;
                        state.slash_dismissed = false;
                    } else {
                        state.cycle_focus();
                    }
                }
                KeyCode::PageUp => {
                    state.auto_scroll = false;
                    state.scroll = state.scroll.saturating_sub(10);
                }
                KeyCode::PageDown => {
                    state.scroll = state.scroll.saturating_add(10);
                    if state.scroll >= state.last_max_scroll {
                        state.auto_scroll = true;
                    }
                }
                KeyCode::Up => {
                    if !active_suggestions.is_empty() {
                        state.slash_selected_idx = if state.slash_selected_idx == 0 {
                            active_suggestions.len() - 1
                        } else {
                            state.slash_selected_idx - 1
                        };
                    } else if state.input_buf.move_line_up(width) {
                        // Wrapped input: ↑ walks visual lines before it touches history.
                    } else if (state.input_buf.is_empty() || state.history_idx.is_some())
                        && !state.prompt_history.is_empty()
                    {
                        let next_idx = match state.history_idx {
                            Some(idx) => idx.saturating_sub(1),
                            None => state.prompt_history.len() - 1,
                        };
                        let text = state.prompt_history[next_idx].clone();
                        state.history_idx = Some(next_idx);
                        state.input_buf.set_text(text);
                    } else if state.input_buf.is_empty() {
                        state.auto_scroll = false;
                        state.scroll = state.scroll.saturating_sub(1);
                    }
                }
                KeyCode::Down => {
                    if !active_suggestions.is_empty() {
                        state.slash_selected_idx =
                            (state.slash_selected_idx + 1) % active_suggestions.len();
                    } else if state.input_buf.move_line_down(width) {
                        // Wrapped input: ↓ walks visual lines before it touches history.
                    } else if let Some(idx) = state.history_idx {
                        if idx + 1 < state.prompt_history.len() {
                            let next_idx = idx + 1;
                            let text = state.prompt_history[next_idx].clone();
                            state.history_idx = Some(next_idx);
                            state.input_buf.set_text(text);
                        } else {
                            state.history_idx = None;
                            state.input_buf.clear();
                        }
                    } else if state.input_buf.is_empty() {
                        state.scroll = state.scroll.saturating_add(1);
                        if state.scroll >= state.last_max_scroll {
                            state.auto_scroll = true;
                        }
                    }
                }
                KeyCode::Backspace => {
                    state.history_idx = None;
                    state.slash_selected_idx = 0;
                    state.slash_dismissed = false;
                    state.input_buf.backspace();
                }
                KeyCode::Enter => {
                    state.history_idx = None;
                    if let Some(accepted) = accept_slash_suggestion(
                        &state.input_buf,
                        &active_suggestions,
                        state.slash_selected_idx,
                    ) {
                        state.slash_selected_idx = 0;
                        state.slash_dismissed = false;
                        state.input_buf.set_text(accepted);
                        if state.input_buf.ends_with(' ') {
                            // The suggestion needs more input: keep editing.
                            return false;
                        }
                    }
                    state.slash_selected_idx = 0;
                    state.slash_dismissed = false;
                    let raw = state.input_buf.take();
                    state.record_prompt_history(&raw);
                    let segments = split_chained_commands(&raw);
                    let mut restore_after_failure = false;
                    for segment in segments {
                        let trimmed = segment.trim();
                        if trimmed.is_empty() {
                            continue;
                        }
                        let selected_id = if state.new_session_draft {
                            None
                        } else {
                            state.selected_run_id()
                        };
                        let action = parse_input_action(
                            trimmed,
                            selected_id.as_deref(),
                            &state.project_root,
                            state.default_worker,
                        );
                        let is_error = matches!(action, InputAction::Notice(_));
                        state.prompt_send_failed = false;
                        if execute_input_action(action, state, writer) {
                            return true;
                        }
                        if state.prompt_send_failed {
                            restore_after_failure = true;
                            break;
                        }
                        if is_error {
                            break;
                        }
                    }
                    if restore_after_failure && !raw.trim().is_empty() {
                        // A dead socket or daemon reject must not eat the typed prompt: put it
                        // back with the cursor at the end so Enter retries it verbatim.
                        state.input_buf.set_text(raw);
                    }
                }
                KeyCode::End if state.input_buf.is_empty() => {
                    state.auto_scroll = true;
                    state.unseen_below = false;
                }
                _ => {
                    if handle_text_edit(&mut state.input_buf, key, width) {
                        // Cursor movement / deletion keeps the current suggestion popup.
                    } else if let KeyCode::Char(ch) = key.code {
                        if !key.modifiers.contains(KeyModifiers::ALT)
                            && !key.modifiers.contains(KeyModifiers::CONTROL)
                        {
                            state.history_idx = None;
                            state.slash_selected_idx = 0;
                            state.slash_dismissed = false;
                            state.input_buf.insert_char(ch);
                        }
                    }
                }
            }
        }
        FocusPane::Subagent => {
            if key.code == KeyCode::Tab {
                state.cycle_focus();
                return false;
            }
            match state.subagent_view.clone() {
                SubagentViewMode::Graph => {
                    let descendants = collect_root_and_descendants(&state.runs, state.selected_idx)
                        .map(|(_, d)| d)
                        .unwrap_or_default();
                    match key.code {
                        KeyCode::Esc => {
                            state.focus = FocusPane::Chat;
                        }
                        KeyCode::Char('g') => {
                            state.subagent_pane_override = Some(false);
                            state.focus = FocusPane::Chat;
                        }
                        KeyCode::Up | KeyCode::Char('k') => {
                            step_graph_selection(state, -1);
                        }
                        KeyCode::Down | KeyCode::Char('j') => {
                            step_graph_selection(state, 1);
                        }
                        KeyCode::Enter => {
                            if let Some(&(run_idx, _)) = descendants.get(state.graph_selected_idx) {
                                let child_id = state.runs[run_idx].id.clone();
                                state.subagent_view = SubagentViewMode::Chat(child_id.clone());
                                state.subagent_scroll = 0;
                                state.subagent_auto_scroll = true;
                                if !state.loaded_runs.contains(&child_id) {
                                    state.loaded_runs.insert(child_id.clone());
                                    state.send_or_warn(
                                        writer,
                                        &ClientRequest::GetEvents { run_id: child_id },
                                    );
                                }
                            }
                        }
                        _ => {}
                    }
                }
                SubagentViewMode::Chat(child_id) => {
                    handle_subagent_chat_key(state, key, &child_id, writer);
                }
            }
        }
    }
    false
}

pub(crate) fn visible_session_rows(state: &AttachState) -> Vec<SessionRow> {
    build_session_rows_filtered(
        &state.runs,
        &state.expanded_runs,
        state.selected_idx,
        &state.project_root,
        &state.collapsed_projects,
        &state.session_query,
        &state.session_event_hits,
    )
}

/// Recomputes the event-text (FTS5) hit set when the Sessions search text changed.
///
/// The cache is keyed by the exact query string, so rendering never touches SQLite. A missing
/// `data_dir` or store error leaves the hits empty and the filter falls back to run fields.
pub(crate) fn sync_session_search(state: &mut AttachState) {
    let query = state.session_query.as_str().to_owned();
    if state.session_fts_query.as_deref() == Some(query.as_str()) {
        return;
    }
    state.session_event_hits = fts_session_hits(state.data_dir.as_deref(), &query);
    state.session_fts_query = Some(query);
}

/// After the Sessions filter changes, moves the selection to the first match if the current
/// selection was filtered out.
pub(crate) fn snap_selection_to_filter(state: &mut AttachState, writer: &mut LocalStream) {
    sync_session_search(state);
    // Clearing the filter re-applies project collapse; keep the selected run rendered.
    state.reveal_selected_project();
    let order = selectable_run_order(&visible_session_rows(state));
    if let Some(&first) = order.first() {
        if !order.contains(&state.selected_idx) {
            select_run_idx(state, first, writer);
        }
    }
    state.dirty = true;
}

/// Editing keys shared by the chat, subagent and Sessions search fields.
///
/// Returns `true` when the key moved the cursor or deleted text, so the caller can skip its
/// pane-specific fallback (history, list navigation, transcript scroll).
fn handle_text_edit(input: &mut TextInput, key: KeyEvent, width: usize) -> bool {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let alt = key.modifiers.contains(KeyModifiers::ALT);
    match key.code {
        KeyCode::Left if alt => input.move_word_left(),
        KeyCode::Right if alt => input.move_word_right(),
        KeyCode::Left => input.move_left(),
        KeyCode::Right => input.move_right(),
        KeyCode::Home => input.move_home(),
        KeyCode::End => input.move_end(),
        KeyCode::Char('a') | KeyCode::Char('A') if ctrl => input.move_home(),
        KeyCode::Char('e') | KeyCode::Char('E') if ctrl => input.move_end(),
        KeyCode::Char('w') | KeyCode::Char('W') if ctrl => {
            input.delete_word_before();
        }
        KeyCode::Char('u') | KeyCode::Char('U') if ctrl => {
            input.delete_to_start();
        }
        KeyCode::Delete => {
            input.delete();
        }
        KeyCode::Up => return input.move_line_up(width),
        KeyCode::Down => return input.move_line_down(width),
        _ => return false,
    }
    true
}

/// Keys while the Sessions search box is capturing input.
fn handle_session_search_key(state: &mut AttachState, key: KeyEvent, writer: &mut LocalStream) {
    let width = state.last_input_width as usize;
    match key.code {
        KeyCode::Esc => {
            state.session_query.clear();
            sync_session_search(state);
            state.reveal_selected_project();
            state.session_search_editing = false;
            state.dirty = true;
        }
        KeyCode::Enter => {
            state.session_search_editing = false;
            state.dirty = true;
        }
        KeyCode::Tab => {
            state.session_search_editing = false;
            state.cycle_focus();
        }
        KeyCode::Backspace => {
            state.session_query.backspace();
            snap_selection_to_filter(state, writer);
        }
        KeyCode::Up => {
            if !handle_text_edit(&mut state.session_query, key, width) {
                step_tree_selection(state, -1, writer);
            }
        }
        KeyCode::Down => {
            if !handle_text_edit(&mut state.session_query, key, width) {
                step_tree_selection(state, 1, writer);
            }
        }
        _ => {
            if handle_text_edit(&mut state.session_query, key, width) {
                snap_selection_to_filter(state, writer);
            } else if let KeyCode::Char(ch) = key.code {
                if !key.modifiers.contains(KeyModifiers::ALT)
                    && !key.modifiers.contains(KeyModifiers::CONTROL)
                {
                    state.session_query.insert_char(ch);
                    snap_selection_to_filter(state, writer);
                }
            }
        }
    }
}

/// Keys in the subagent chat column: typing composes a follow-up for that subagent.
fn handle_subagent_chat_key(
    state: &mut AttachState,
    key: KeyEvent,
    child_id: &str,
    writer: &mut LocalStream,
) {
    let width = state.last_input_width as usize;
    match key.code {
        KeyCode::Esc => {
            if state.subagent_input.is_empty() {
                state.subagent_view = SubagentViewMode::Graph;
            } else {
                state.subagent_input.clear();
            }
        }
        KeyCode::Up => {
            if !handle_text_edit(&mut state.subagent_input, key, width) {
                state.subagent_auto_scroll = false;
                state.subagent_scroll = state.subagent_scroll.saturating_sub(1);
            }
        }
        KeyCode::Down => {
            if !handle_text_edit(&mut state.subagent_input, key, width) {
                state.subagent_scroll = state.subagent_scroll.saturating_add(1);
                if state.subagent_scroll >= state.subagent_last_max_scroll {
                    state.subagent_auto_scroll = true;
                }
            }
        }
        KeyCode::PageUp => {
            state.subagent_auto_scroll = false;
            state.subagent_scroll = state.subagent_scroll.saturating_sub(10);
        }
        KeyCode::PageDown => {
            state.subagent_scroll = state.subagent_scroll.saturating_add(10);
            if state.subagent_scroll >= state.subagent_last_max_scroll {
                state.subagent_auto_scroll = true;
            }
        }
        KeyCode::Backspace => {
            state.subagent_input.backspace();
        }
        KeyCode::Enter => {
            let text = state.subagent_input.trim().to_owned();
            if text.is_empty() {
                return;
            }
            if text.starts_with('/') {
                state.banner =
                    Some("Slash commands run in the main chat; send plain text here".to_owned());
                return;
            }
            state.subagent_input.clear();
            state.subagent_auto_scroll = true;
            execute_input_action(
                InputAction::Follow {
                    run_id: child_id.to_owned(),
                    prompt: text,
                    draft: FollowDraft::Subagent,
                },
                state,
                writer,
            );
        }
        KeyCode::End if state.subagent_input.is_empty() => {
            state.subagent_auto_scroll = true;
            state.subagent_unseen_below = false;
        }
        _ => {
            if !handle_text_edit(&mut state.subagent_input, key, width) {
                if let KeyCode::Char(ch) = key.code {
                    if !key.modifiers.contains(KeyModifiers::ALT)
                        && !key.modifiers.contains(KeyModifiers::CONTROL)
                    {
                        state.subagent_input.insert_char(ch);
                    }
                }
            }
        }
    }
}

/// Moves the subagent map's selected node by `delta`, clamped without wrapping.
///
/// Shared by `↑/↓` and the mouse wheel in the Graph view.
pub(crate) fn step_graph_selection(state: &mut AttachState, delta: isize) {
    let descendants = collect_root_and_descendants(&state.runs, state.selected_idx)
        .map(|(_, d)| d)
        .unwrap_or_default();
    let Some(next) = stepped_index(state.graph_selected_idx, delta, descendants.len()) else {
        return;
    };
    if next != state.graph_selected_idx {
        state.graph_selected_idx = next;
        state.dirty = true;
    }
}

/// Moves the Sessions selection to `run_idx`, resetting the subagent map when the root changes.
pub(crate) fn select_run_idx(state: &mut AttachState, run_idx: usize, writer: &mut LocalStream) {
    if run_idx == state.selected_idx || run_idx >= state.runs.len() {
        return;
    }
    // File the outgoing composer under the run the user was typing for.
    state.bind_draft_key();
    let prev_root = collect_root_and_descendants(&state.runs, state.selected_idx).map(|(r, _)| r);
    state.selected_idx = run_idx;
    state.new_session_draft = false;
    state.sync_draft_key();
    let next_root = collect_root_and_descendants(&state.runs, state.selected_idx).map(|(r, _)| r);
    if prev_root != next_root {
        state.graph_selected_idx = 0;
        state.subagent_view = SubagentViewMode::Graph;
        state.subagent_scroll = 0;
        state.subagent_auto_scroll = true;
    }
    state.auto_scroll = true;
    state.ensure_selected_loaded(writer);
    match state.right_mode {
        RightMode::Diff => {
            if let Some(run_id) = state.selected_run_id() {
                state.send_or_warn(writer, &ClientRequest::GetDiff { run_id });
            }
        }
        RightMode::Commits => {
            if let Some(run_id) = state.selected_run_id() {
                state.send_or_warn(
                    writer,
                    &ClientRequest::GetCommits {
                        run_id,
                        limit: Some(25),
                    },
                );
            }
        }
        RightMode::Chat => {}
    }
    state.dirty = true;
}

pub(crate) fn step_tree_selection(state: &mut AttachState, delta: isize, writer: &mut LocalStream) {
    let order = selectable_run_order(&visible_session_rows(state));
    let current_pos = order
        .iter()
        .position(|idx| *idx == state.selected_idx)
        .unwrap_or(0);
    let Some(next_pos) = stepped_index(current_pos, delta, order.len()) else {
        return;
    };
    if next_pos != current_pos {
        select_run_idx(state, order[next_pos], writer);
    }
}

/// Moves `current` by `delta` inside `0..len`, clamped without wrapping.
///
/// Returns `None` for an empty list. Shared by keyboard and mouse wheel navigation.
pub(crate) fn stepped_index(current: usize, delta: isize, len: usize) -> Option<usize> {
    if len == 0 {
        return None;
    }
    let last = len - 1;
    let current = current.min(last);
    let next = if delta < 0 {
        current.saturating_sub(delta.unsigned_abs())
    } else {
        current.saturating_add(delta as usize)
    };
    Some(next.min(last))
}

/// `O` in the Sessions pane: reopens the first collapsed project group.
///
/// Collapsed headings are not selectable, so `P` reopens everything; this lets keyboard users
/// reopen groups one at a time instead.
fn expand_next_collapsed_project(state: &mut AttachState, writer: &mut LocalStream) {
    let mut collapsed: Vec<PathBuf> = state.collapsed_projects.iter().cloned().collect();
    if collapsed.is_empty() {
        state.banner = Some("no collapsed project groups".to_owned());
        return;
    }
    collapsed.sort();
    let group = collapsed.remove(0);
    toggle_project_group(state, &group, writer);
    if !state.collapsed_projects.is_empty() {
        if let Some(banner) = state.banner.as_mut() {
            banner.push_str(&format!(
                " ({} still collapsed, O for next)",
                state.collapsed_projects.len()
            ));
        }
    }
}

/// `P` in the Sessions pane: reopens every collapsed project group.
///
/// `p` only acts on the selected run's group, and a collapsed group has no selectable runs left,
/// so this is the escape hatch that cannot get stuck after persistence restores a collapse.
fn expand_all_projects(state: &mut AttachState) {
    if state.collapsed_projects.is_empty() {
        state.banner = Some("no collapsed project groups".to_owned());
        return;
    }
    let count = state.collapsed_projects.len();
    state.collapsed_projects.clear();
    state.persist_collapsed_projects();
    state.banner = Some(format!("expanded {count} project group(s)"));
    state.dirty = true;
}

/// `p` in the Sessions pane: collapses/expands the project group that owns the selected run.
///
/// The group keeps its heading with a collapsed marker and its runs disappear. Because the
/// selected run may vanish with them, the selection snaps to the nearest visible row by list
/// position. Collapse only exists when headings render (more than one project) and is ignored
/// while a Sessions filter is active, so search matches stay visible.
fn toggle_project_collapse(state: &mut AttachState, writer: &mut LocalStream) {
    if !state.session_query.is_empty() {
        state.banner = Some("clear the Sessions filter to fold project groups".to_owned());
        return;
    }
    let Some(group) = state.project_group_of(state.selected_idx) else {
        return;
    };
    toggle_project_group(state, &group, writer);
}

/// Collapses/expands the project group rooted at `group` and keeps the selection visible.
///
/// Shared by `p` (selected run's group) and a click on a group heading in the Sessions list.
pub(crate) fn toggle_project_group(
    state: &mut AttachState,
    group: &Path,
    writer: &mut LocalStream,
) {
    let rows = visible_session_rows(state);
    if !rows
        .iter()
        .any(|row| matches!(row, SessionRow::Header { .. }))
    {
        state.banner = Some("single project: no group to collapse".to_owned());
        return;
    }
    let order_before = selectable_run_order(&rows);
    let pos = order_before
        .iter()
        .position(|idx| *idx == state.selected_idx)
        .unwrap_or(0);

    let collapsed = state.toggle_collapsed_project(group);
    state.persist_collapsed_projects();

    let order_after = selectable_run_order(&visible_session_rows(state));
    if collapsed && order_after.is_empty() {
        // Never leave the list as headings only: the last open group stays expanded.
        state.toggle_collapsed_project(group);
        state.persist_collapsed_projects();
        state.banner = Some("last open project group stays expanded".to_owned());
        return;
    }
    if !order_after.contains(&state.selected_idx) {
        if let Some(target) = order_after.get(pos.min(order_after.len().saturating_sub(1))) {
            select_run_idx(state, *target, writer);
        }
    }
    let label = project_label(group);
    state.banner = Some(format!(
        "{} project {label}",
        if collapsed { "collapsed" } else { "expanded" }
    ));
    state.dirty = true;
}

/// How a Sessions key acts on the selected run's subagent branch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BranchAction {
    /// Collapse an open branch; otherwise jump to the parent session.
    Collapse,
    /// Expand a closed branch; otherwise step into the first child.
    Expand,
    /// Flip between collapsed and expanded.
    Toggle,
}

/// Collapses or expands the selected session's subagents (tree-style navigation).
pub(crate) fn apply_branch_action(
    state: &mut AttachState,
    action: BranchAction,
    writer: &mut LocalStream,
) {
    let rows = visible_session_rows(state);
    let Some(row) = rows.iter().find_map(|r| match r {
        SessionRow::Run(run) if run.run_idx == state.selected_idx => Some(run.clone()),
        _ => None,
    }) else {
        return;
    };
    let Some(selected_id) = state.selected_run_id() else {
        return;
    };
    match action {
        BranchAction::Collapse if row.has_children && !row.collapsed => {
            state.expanded_runs.remove(&selected_id);
            state.dirty = true;
        }
        BranchAction::Collapse => {
            let parent_idx = state.selected_run().and_then(|run| {
                let pid = run.parent_run_id.as_deref()?;
                state.runs.iter().position(|r| r.id == pid)
            });
            if let Some(parent_idx) = parent_idx {
                select_run_idx(state, parent_idx, writer);
            }
        }
        BranchAction::Expand if row.collapsed => {
            state.expanded_runs.insert(selected_id);
            state.dirty = true;
        }
        BranchAction::Expand if row.has_children => {
            let order = selectable_run_order(&rows);
            if let Some(pos) = order.iter().position(|i| *i == state.selected_idx) {
                if let Some(next) = order.get(pos + 1).copied() {
                    select_run_idx(state, next, writer);
                }
            }
        }
        BranchAction::Expand => {}
        BranchAction::Toggle if row.collapsed => {
            state.expanded_runs.insert(selected_id);
            state.dirty = true;
        }
        BranchAction::Toggle if row.has_children => {
            state.expanded_runs.remove(&selected_id);
            state.dirty = true;
        }
        BranchAction::Toggle => {}
    }
}
