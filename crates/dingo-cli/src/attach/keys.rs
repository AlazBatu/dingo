//! What each key does. [`super::view::KEYS`] tells the person the same.

use super::*;

/// Tries to attach a clipboard image to the message.
///
/// Returns `false` when the clipboard holds no image, so that the caller can say so.
pub(crate) fn trigger_paste_image(state: &mut AttachState) -> bool {
    let Some(data_dir) = state
        .data_dir
        .clone()
        .or_else(|| dingo_core::config::resolve_data_dir().ok())
    else {
        return false;
    };
    let run_key = state
        .selected_run_id()
        .filter(|_| !state.new_session_draft)
        .unwrap_or_else(|| "draft".to_owned());
    let Ok(path) = attach_clipboard_image(&data_dir, &run_key) else {
        return false;
    };
    state.history_idx = None;
    state.reset_suggestions();
    state
        .input_buf
        .insert_str(&format!("[image: {}] ", path.display()));
    state.banner = Some("The picture is part of your message".to_owned());
    true
}

pub(crate) fn open_changes(state: &mut AttachState, writer: &mut LocalStream) {
    let Some(run_id) = state.selected_run_id().filter(|_| !state.new_session_draft) else {
        state.banner = Some("Open a session first".to_owned());
        return;
    };
    state.change_file = 0;
    state.change_scroll = 0;
    state.open_screen(Screen::Changes);
    state.send_or_warn(writer, &ClientRequest::GetDiff { run_id });
}

pub(crate) fn can_merge(run: &RunRecord) -> bool {
    matches!(run.status, RunStatus::ReadyForMerge | RunStatus::Completed)
        && run.branch_name.is_some()
}

pub(crate) fn ask(state: &mut AttachState, question: Question) {
    state.question = Some(question);
    state.question_pick = 0;
    state.dirty = true;
}

/// Asks before merging. `squash` starts with "as one commit" chosen.
pub(crate) fn trigger_merge_confirm(state: &mut AttachState, squash: bool) {
    let Some(run) = state.selected_run().cloned() else {
        state.banner = Some("Open a session first".to_owned());
        return;
    };
    if state.active_run_ids.contains(&run.id) {
        state.banner = Some("The agent still works. Merge when it is done.".to_owned());
    } else if can_merge(&run) {
        ask(state, Question::Merge { run_id: run.id });
        state.question_pick = usize::from(squash);
    } else {
        state.banner = Some("This session has no changes of its own to merge".to_owned());
    }
}

pub(crate) fn trigger_delete_confirm(state: &mut AttachState) {
    let Some(run) = state.selected_run().cloned() else {
        state.banner = Some("Open a session first".to_owned());
        return;
    };
    ask_delete(state, &run);
}

fn ask_delete(state: &mut AttachState, run: &RunRecord) {
    if state.active_run_ids.contains(&run.id) {
        state.banner = Some("The agent still works. Stop it first with Esc.".to_owned());
        return;
    }
    let run_id = run.id.clone();
    ask(state, Question::Delete { run_id });
}

pub(crate) fn trigger_refresh(state: &mut AttachState, writer: &mut LocalStream) {
    state.send_or_warn(
        writer,
        &ClientRequest::Snapshot {
            limit: Some(SESSION_LIMIT),
        },
    );
    if let Some(run_id) = state.selected_run_id() {
        state.send_or_warn(writer, &ClientRequest::GetEvents { run_id });
    }
}

/// Whether the run, or a subagent of it, starts by itself later.
fn waits(state: &AttachState, id: &str) -> bool {
    let mut waiting = (state.all_runs.iter()).filter(|run| run.status == RunStatus::Waiting);
    waiting.any(|run| run.id == id || run.parent_run_id.as_deref() == Some(id))
}

/// Stops the agent of the open session. Returns `false` when none runs.
fn stop_turn(state: &mut AttachState, writer: &mut LocalStream) -> bool {
    let Some(run_id) = state.selected_run_id().filter(|id| {
        !state.new_session_draft && (state.active_run_ids.contains(id) || waits(state, id))
    }) else {
        return false;
    };
    if state.send_or_warn(writer, &ClientRequest::Cancel { run_id }) {
        state.banner = Some("Stopping the agent".to_owned());
    }
    true
}

/// Answers the approval on screen. If the answer cannot be sent, the approval stays.
fn answer_approval(state: &mut AttachState, approved: bool, writer: &mut LocalStream) {
    let Some(request_id) = state
        .pending_approvals
        .front()
        .map(|request| request.request_id.clone())
    else {
        return;
    };
    let request = ClientRequest::Approve {
        request_id,
        approved,
    };
    if state.send_or_warn(writer, &request) {
        state.pending_approvals.pop_front();
        state.approval_changed();
        state.transcript_version = state.transcript_version.wrapping_add(1);
    }
}

fn answer_question(state: &mut AttachState, writer: &mut LocalStream) {
    let Some(question) = state.question.take() else {
        return;
    };
    let pick = state.question_pick;
    match question {
        Question::Merge { run_id } if pick < 2 => {
            let squash = pick == 1;
            if state.send_or_warn(writer, &ClientRequest::Merge { run_id, squash }) {
                state.banner = Some("Merging".to_owned());
                state.open_screen(Screen::Chat);
            }
        }
        Question::Delete { run_id } if pick == 1 => {
            state.send_or_warn(
                writer,
                &ClientRequest::DeleteRun {
                    run_id,
                    force: false,
                },
            );
        }
        Question::Rewind { run_id, steps } if pick == 1 => {
            state.send_or_warn(
                writer,
                &ClientRequest::Rewind {
                    run_id,
                    steps,
                    revert_files: true,
                },
            );
        }
        Question::Permissions => {
            let mode = PERMISSION_CHOICES[pick.min(2)];
            if state.send_or_warn(writer, &ClientRequest::SetPermissionMode { mode }) {
                state.permission_mode = mode;
                state.load_page();
            }
        }
        _ => {}
    }
}

/// The permissions in the order of [`Question::answers`], strictest first.
pub(crate) const PERMISSION_CHOICES: [PermissionMode; 3] = [
    PermissionMode::ReadOnly,
    PermissionMode::Ask,
    PermissionMode::Auto,
];

/// Ctrl+C takes back one thing at a time: a question, the draft, the running turn. With
/// nothing left it closes the window on the second press. Returns `true` to close.
fn handle_ctrl_c(state: &mut AttachState, writer: &mut LocalStream) -> bool {
    const AGAIN: Duration = Duration::from_secs(2);
    let armed = state.quit_armed.take();
    if state.login.is_some() {
        handle_login_ctrl_c(state);
    } else if state.question.take().is_some() {
    } else if state.screen != Screen::Chat {
        state.open_screen(Screen::Chat);
    } else if state.questions.noting.is_some() {
        state.close_note();
    } else if !state.input_buf.is_empty() {
        let draft = state.input_buf.take();
        state.record_prompt_history(&draft);
        state.reset_suggestions();
        state.banner = Some("Draft cleared. ↑ brings it back.".to_owned());
    } else if state.pending_approvals.front().is_some() {
        answer_approval(state, false, writer);
    } else if armed.is_some_and(|at| at.elapsed() < AGAIN) {
        return true;
    } else if !stop_turn(state, writer) {
        state.quit_armed = Some(Instant::now());
        state.banner = Some("Press Ctrl+C again to close. Sessions keep working.".to_owned());
    }
    false
}

/// Moves a choice left or right without wrapping.
fn step_pick(pick: usize, code: KeyCode, answers: usize) -> usize {
    match code {
        KeyCode::Left => pick.saturating_sub(1),
        _ => (pick + 1).min(answers - 1),
    }
}

/// Handles one key. Returns `true` when the window should close.
pub(crate) fn handle_key_event(
    key: KeyEvent,
    state: &mut AttachState,
    writer: &mut LocalStream,
) -> bool {
    if key.kind == crossterm::event::KeyEventKind::Release {
        return false;
    }
    state.dirty = true;
    state.selection = None;
    // The draft belongs to the open session, before any key can change which one that is.
    state.bind_draft_key();
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let letter = match key.code {
        KeyCode::Char(ch) if ctrl => ch.to_ascii_lowercase(),
        _ => '\0',
    };
    if letter == 'c' {
        return handle_ctrl_c(state, writer);
    }
    state.quit_armed = None;
    if letter == 'q' {
        return true;
    }
    if state.login.is_some() {
        handle_login_key(key, state);
        return false;
    }
    if state.question.is_some() {
        let answers = state.question.as_ref().map_or(1, |q| q.answers().len());
        match key.code {
            KeyCode::Left | KeyCode::Right => {
                state.question_pick = step_pick(state.question_pick, key.code, answers);
            }
            KeyCode::Enter => answer_question(state, writer),
            KeyCode::Esc => state.question = None,
            _ => {}
        }
        return false;
    }
    match letter {
        'n' => {
            state.open_new_session_draft();
            return false;
        }
        'd' if state.screen == Screen::Changes => {
            state.open_screen(Screen::Chat);
            return false;
        }
        'd' => {
            open_changes(state, writer);
            return false;
        }
        'p' => {
            state.open_page(PageKind::Index);
            return false;
        }
        't' => {
            let next = if state.screen == Screen::Agents {
                Screen::Chat
            } else {
                Screen::Agents
            };
            state.open_screen(next);
            return false;
        }
        'o' => {
            state.show_steps = !state.show_steps;
            return false;
        }
        'r' => {
            trigger_refresh(state, writer);
            return false;
        }
        _ => {}
    }
    if key.code == KeyCode::F(1) {
        let next = if state.screen == Screen::Help {
            Screen::Chat
        } else {
            Screen::Help
        };
        state.open_screen(next);
        return false;
    }
    match state.screen {
        Screen::Chat => return handle_chat_key(key, state, writer),
        Screen::Sessions => handle_sessions_key(key, letter, state, writer),
        Screen::Changes => handle_changes_key(key, state),
        Screen::Agents => match key.code {
            KeyCode::Up => state.list_sel = state.list_sel.saturating_sub(1),
            KeyCode::Down => state.list_sel += 1,
            KeyCode::Enter => open_list_entry(state, state.list_sel, writer),
            KeyCode::Tab => state.open_screen(Screen::Sessions),
            KeyCode::Esc => state.open_screen(Screen::Chat),
            _ => {}
        },
        Screen::Page => handle_page_key(key, state),
        Screen::Help => match key.code {
            KeyCode::Up => state.list_top = state.list_top.saturating_sub(1),
            KeyCode::Down => state.list_top += 1,
            KeyCode::Tab => state.open_screen(Screen::Sessions),
            KeyCode::Esc => state.open_screen(Screen::Chat),
            _ => {}
        },
    }
    false
}

/// Starts a message about the file on screen. A draft that is already there stays.
fn comment_on_file(state: &mut AttachState) {
    let path = state
        .selected_run_id()
        .and_then(|id| state.diffs.get(&id))
        .and_then(|diff| parse_diff(diff).into_iter().nth(state.change_file))
        .map(|file| file.path);
    let Some(path) = path else {
        return;
    };
    if !state.input_buf.is_empty() {
        state.input_buf.insert_char('\n');
    }
    state.input_buf.insert_str(&format!("In {path}: "));
    state.open_screen(Screen::Chat);
}

fn handle_changes_key(key: KeyEvent, state: &mut AttachState) {
    let file = state.change_file;
    match key.code {
        KeyCode::Up | KeyCode::Char('k') => {
            state.change_scroll = state.change_scroll.saturating_sub(1);
        }
        KeyCode::Down | KeyCode::Char('j') => state.change_scroll += 1,
        KeyCode::PageUp => state.change_scroll = state.change_scroll.saturating_sub(15),
        KeyCode::PageDown | KeyCode::Char(' ') => state.change_scroll += 15,
        KeyCode::Home => state.change_scroll = 0,
        KeyCode::End => state.change_scroll = usize::MAX,
        KeyCode::Left => state.change_file = file.saturating_sub(1),
        KeyCode::Right => state.change_file = file + 1,
        KeyCode::Char('m') => trigger_merge_confirm(state, false),
        KeyCode::Char('c') => comment_on_file(state),
        KeyCode::Tab => state.open_screen(Screen::Sessions),
        KeyCode::Esc => state.open_screen(Screen::Chat),
        _ => {}
    }
    if state.change_file != file {
        state.change_scroll = 0;
    }
}

fn handle_sessions_key(
    key: KeyEvent,
    letter: char,
    state: &mut AttachState,
    writer: &mut LocalStream,
) {
    match (letter, key.code) {
        ('a', _) => state.toggle_all_projects(writer),
        ('x', _) => {
            if let Some(ListEntry::Session(item)) = list_entries(state).get(state.list_sel) {
                let run = state.runs[item.run_idx].clone();
                ask_delete(state, &run);
            }
        }
        (_, KeyCode::Up) => state.list_sel = state.list_sel.saturating_sub(1),
        (_, KeyCode::Down) => state.list_sel += 1,
        (_, KeyCode::PageUp) => state.list_sel = state.list_sel.saturating_sub(10),
        (_, KeyCode::PageDown) => state.list_sel += 10,
        (_, KeyCode::Enter) => open_list_entry(state, state.list_sel, writer),
        (_, KeyCode::Esc) if !state.session_query.is_empty() => {
            state.session_query.clear();
            search_changed(state);
        }
        (_, KeyCode::Esc | KeyCode::Tab) => state.open_screen(Screen::Chat),
        _ => {
            let before = state.session_query.as_str().to_owned();
            if key.code == KeyCode::Backspace {
                state.session_query.backspace();
            } else if let Some(ch) = typed_char(&key) {
                state.session_query.insert_char(ch);
            } else {
                handle_text_edit(&mut state.session_query, key, 500);
            }
            if state.session_query.as_str() != before {
                search_changed(state);
            }
        }
    }
}

pub(crate) fn search_changed(state: &mut AttachState) {
    state.list_sel = 0;
    state.list_top = 0;
    sync_session_search(state);
}

/// Opens what stands at `idx` of the Sessions, Agents or Changes list.
pub(crate) fn open_list_entry(state: &mut AttachState, idx: usize, writer: &mut LocalStream) {
    match state.screen {
        Screen::Sessions => match list_entries(state).get(idx) {
            Some(ListEntry::Session(item)) => {
                select_run_idx(state, item.run_idx, writer);
                state.session_query.clear();
                sync_session_search(state);
                state.open_screen(Screen::Chat);
            }
            Some(ListEntry::Command(command)) => {
                let command = command.insert_text.clone();
                state.session_query.clear();
                sync_session_search(state);
                state.write_command(&command);
            }
            None => {}
        },
        Screen::Agents => {
            let Some(agent) = session_agents(state).into_iter().nth(idx) else {
                return;
            };
            if let Some(run_idx) = state.runs.iter().position(|run| run.id == agent.run_id) {
                select_run_idx(state, run_idx, writer);
                state.open_screen(Screen::Chat);
            }
        }
        Screen::Changes => {
            state.change_file = idx;
            state.change_scroll = 0;
        }
        Screen::Page => open_page_row(state, idx),
        Screen::Chat | Screen::Help => {}
    }
}

/// Opens another session with its own draft, at its newest text.
pub(crate) fn select_run_idx(state: &mut AttachState, run_idx: usize, writer: &mut LocalStream) {
    if run_idx >= state.runs.len() {
        return;
    }
    state.bind_draft_key();
    state.selection = None;
    state.selected_idx = run_idx;
    state.new_session_draft = false;
    state.sync_draft_key();
    state.reset_suggestions();
    state.auto_scroll = true;
    state.unseen_below = false;
    state.ensure_selected_loaded(writer);
    state.dirty = true;
}

pub(crate) fn typed_char(key: &KeyEvent) -> Option<char> {
    match key.code {
        // Ctrl and Alt together are AltGr on Windows, which types letters.
        KeyCode::Char(ch)
            if key.modifiers.contains(KeyModifiers::CONTROL)
                == key.modifiers.contains(KeyModifiers::ALT) =>
        {
            Some(ch)
        }
        _ => None,
    }
}

fn scroll_page(state: &mut AttachState, up: bool) {
    let page = 15;
    state.scroll_chat_by(if up { -page } else { page });
}

fn handle_chat_key(key: KeyEvent, state: &mut AttachState, writer: &mut LocalStream) -> bool {
    let width = state.last_input_width as usize;
    // Another session shows another question. Nobody has read that one yet.
    state.approval_changed();
    let suggestions = state.open_suggestions();
    let has_list = !suggestions.is_empty();
    let newline = key.code == KeyCode::Enter
        && key
            .modifiers
            .intersects(KeyModifiers::ALT | KeyModifiers::SHIFT | KeyModifiers::CONTROL)
        || key.code == KeyCode::Char('j') && key.modifiers.contains(KeyModifiers::CONTROL);
    if newline {
        if let Some(note) = state.note_input() {
            note.insert_char('\n');
            return false;
        }
        state.history_idx = None;
        state.input_buf.insert_char('\n');
        return false;
    }
    if state.questions.noting.is_some() {
        match key.code {
            KeyCode::PageUp => scroll_page(state, true),
            KeyCode::PageDown => scroll_page(state, false),
            _ => handle_note_key(key, state),
        }
        return false;
    }
    // An approval takes only these keys, and only while the message box is empty.
    if state.input_buf.is_empty() && !state.pending_approvals.is_empty() {
        match key.code {
            KeyCode::Left | KeyCode::Right => {
                let answers = APPROVAL_ANSWERS.len();
                state.approval_pick = step_pick(state.approval_pick, key.code, answers);
                return false;
            }
            KeyCode::Up if state.approval_rest + state.approval_scroll > 0 => {
                state.approval_scroll = state.approval_scroll.saturating_sub(1);
                return false;
            }
            KeyCode::Down if state.approval_rest + state.approval_scroll > 0 => {
                state.approval_scroll += state.approval_rest.min(1);
                return false;
            }
            // Nobody can allow what they have not seen. Enter turns the page instead.
            KeyCode::Enter if state.approval_pick == 0 && state.approval_rest > 0 => {
                if state.approval_is_live() {
                    state.approval_scroll += state.approval_rest.min(state.approval_page);
                    state.approval_since = Some(Instant::now());
                }
                return false;
            }
            KeyCode::Enter => {
                if state.approval_is_live() {
                    answer_approval(state, state.approval_pick == 0, writer);
                }
                return false;
            }
            _ => {}
        }
    }
    if state.input_buf.is_empty() && handle_decision_key(key, state) {
        return false;
    }
    match key.code {
        KeyCode::BackTab => state.plan_first = !state.plan_first,
        KeyCode::Tab if has_list => {
            let idx = state.slash_selected_idx.min(suggestions.len() - 1);
            state
                .input_buf
                .set_text(suggestions[idx].insert_text.clone());
            state.reset_suggestions();
        }
        KeyCode::Tab => state.open_screen(Screen::Sessions),
        KeyCode::Esc => {
            if has_list {
                state.slash_dismissed = true;
            } else if !state.input_buf.is_empty() {
                // A half-written message is worth more than a quick way out.
                state.banner = Some("Ctrl+C clears the message".to_owned());
            } else if stop_turn(state, writer) {
            } else if state.plan_first {
                state.plan_first = false;
            } else if state.new_session_draft && !state.runs.is_empty() {
                state.new_session_draft = false;
                state.sync_draft_key();
            } else if let Some(parent) = state.selected_run().and_then(|run| {
                let parent = run.parent_run_id.as_deref()?;
                state.runs.iter().position(|other| other.id == parent)
            }) {
                select_run_idx(state, parent, writer);
            }
        }
        KeyCode::PageUp => scroll_page(state, true),
        KeyCode::PageDown => scroll_page(state, false),
        KeyCode::Up if has_list => {
            let last = suggestions.len() - 1;
            state.slash_selected_idx = match state.slash_selected_idx {
                0 => last,
                idx => idx - 1,
            };
        }
        KeyCode::Down if has_list => {
            state.slash_selected_idx = (state.slash_selected_idx + 1) % suggestions.len();
        }
        KeyCode::Up => {
            // ↑ walks the lines of the message before it touches earlier messages.
            if state.history_idx.is_none() && state.input_buf.move_line_up(width) {
                return false;
            }
            if state.input_buf.is_empty() {
                if let Some(text) = state.unqueue_message() {
                    state.input_buf.set_text(text);
                    return false;
                }
            }
            if state.input_buf.is_empty() || state.history_idx.is_some() {
                let next = match state.history_idx {
                    Some(idx) => idx.checked_sub(1),
                    None => state.prompt_history.len().checked_sub(1),
                };
                if let Some(next) = next {
                    state.history_idx = Some(next);
                    let text = state.prompt_history[next].clone();
                    state.input_buf.set_text(text);
                    // A list over an old command would catch the next ↑.
                    state.slash_dismissed = true;
                }
            }
        }
        KeyCode::Down => {
            let Some(idx) = state.history_idx else {
                state.input_buf.move_line_down(width);
                return false;
            };
            match state.prompt_history.get(idx + 1).cloned() {
                Some(text) => {
                    state.history_idx = Some(idx + 1);
                    state.input_buf.set_text(text);
                }
                None => {
                    state.history_idx = None;
                    state.input_buf.clear();
                }
            }
        }
        KeyCode::Backspace => {
            state.history_idx = None;
            state.reset_suggestions();
            state.input_buf.backspace();
        }
        KeyCode::Enter => return submit(state, &suggestions, writer),
        KeyCode::End if state.input_buf.is_empty() => {
            state.auto_scroll = true;
            state.unseen_below = false;
        }
        KeyCode::Char('v') if key.modifiers.contains(KeyModifiers::CONTROL) => {
            if !trigger_paste_image(state) {
                state.banner = Some("There is no picture on the clipboard".to_owned());
            }
        }
        _ => {
            if let Some(ch) = typed_char(&key) {
                state.history_idx = None;
                state.reset_suggestions();
                state.input_buf.insert_char(ch);
            } else {
                handle_text_edit(&mut state.input_buf, key, width);
            }
        }
    }
    false
}

/// Sends the message box: a message, or commands separated by `;`. Returns `true` to close.
fn submit(
    state: &mut AttachState,
    suggestions: &[SlashSuggestion],
    writer: &mut LocalStream,
) -> bool {
    if let Some(accepted) = accept_slash_suggestion(
        state.input_buf.as_str(),
        suggestions,
        state.slash_selected_idx,
    ) {
        state.input_buf.set_text(accepted);
        state.reset_suggestions();
        if state.input_buf.ends_with(' ') {
            // The command needs more text.
            return false;
        }
    }
    state.history_idx = None;
    state.reset_suggestions();
    state.auto_scroll = true;
    let raw = state.input_buf.take();
    state.record_prompt_history(&raw);
    for segment in split_chained_commands(&raw) {
        let segment = segment.trim();
        if segment.is_empty() {
            continue;
        }
        let selected = state.selected_run_id().filter(|_| !state.new_session_draft);
        let action = parse_input_action(
            segment,
            selected.as_deref(),
            &state.project_root,
            state.default_provider,
        );
        let stop = matches!(action, InputAction::Notice(_));
        state.prompt_send_failed = false;
        state.typed = Some(segment.to_owned());
        let closes = execute_input_action(action, state, writer);
        state.typed = None;
        if closes {
            return true;
        }
        if state.prompt_send_failed && !raw.trim().is_empty() {
            // What could not be sent goes back into the message box, so that Enter tries again.
            state.input_buf.set_text(raw);
            return false;
        }
        if stop {
            break;
        }
    }
    false
}

/// Moves the cursor or deletes text. Returns `false` for any other key.
pub(crate) fn handle_text_edit(input: &mut TextInput, key: KeyEvent, width: usize) -> bool {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let alt = key.modifiers.contains(KeyModifiers::ALT);
    match key.code {
        KeyCode::Left if alt || ctrl => input.move_word_left(),
        KeyCode::Right if alt || ctrl => input.move_word_right(),
        // What terminals on macOS send for Option+← and Option+→.
        KeyCode::Char('b') if alt => input.move_word_left(),
        KeyCode::Char('f') if alt => input.move_word_right(),
        KeyCode::Left => input.move_left(),
        KeyCode::Right => input.move_right(),
        KeyCode::Home => input.move_home(),
        KeyCode::End => input.move_end(),
        KeyCode::Char('a' | 'A') if ctrl => input.move_home(),
        KeyCode::Char('e' | 'E') if ctrl => input.move_end(),
        KeyCode::Char('w' | 'W') if ctrl => {
            input.delete_word_before();
        }
        KeyCode::Char('u' | 'U') if ctrl => {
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
