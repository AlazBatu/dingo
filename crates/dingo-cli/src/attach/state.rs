use super::*;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RoleFilter {
    All,
    Worker,
    Reviewer,
    Verify,
}

impl RoleFilter {
    pub fn next(self) -> Self {
        match self {
            Self::All => Self::Worker,
            Self::Worker => Self::Reviewer,
            Self::Reviewer => Self::Verify,
            Self::Verify => Self::All,
        }
    }

    pub fn label(self) -> String {
        match self {
            Self::All => "All".to_owned(),
            Self::Worker => dingo_core::role_display_name("hunter"),
            Self::Reviewer => dingo_core::role_display_name("watchdog"),
            Self::Verify => "Verify".to_owned(),
        }
    }

    pub(crate) fn matches(&self, entry: &ChatEntry) -> bool {
        match self {
            Self::All => true,
            Self::Worker => match entry {
                ChatEntry::User(_) | ChatEntry::Status { .. } => true,
                ChatEntry::AgentText { role, .. } | ChatEntry::Tool { role, .. } => {
                    dingo_core::role_id_for_name(role) != "watchdog"
                }
                ChatEntry::Verify { .. } => false,
            },
            Self::Reviewer => match entry {
                ChatEntry::AgentText { role, .. } | ChatEntry::Tool { role, .. } => {
                    dingo_core::role_id_for_name(role) == "watchdog"
                }
                ChatEntry::Status {
                    tag: StatusTag::Error,
                    ..
                } => true,
                _ => false,
            },
            Self::Verify => matches!(
                entry,
                ChatEntry::Verify { .. }
                    | ChatEntry::Status {
                        tag: StatusTag::Error,
                        ..
                    }
            ),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RightMode {
    Chat,
    Diff,
    Commits,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FocusPane {
    Sessions,
    Chat,
    Subagent,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SubagentViewMode {
    Graph,
    Chat(String),
}

/// Returns `true` when `prompt` contains a `/key <provider> <secret>` command that must never
/// be persisted in plaintext prompt history.
pub(crate) fn contains_secret_command(prompt: &str) -> bool {
    for segment in split_chained_commands(prompt) {
        let trimmed = segment.trim();
        let Some(rest) = trimmed.strip_prefix("/key ") else {
            continue;
        };
        let mut parts = rest.split_whitespace();
        let Some(_provider) = parts.next() else {
            continue;
        };
        let Some(value) = parts.next() else {
            continue;
        };
        if !matches!(
            value.to_ascii_lowercase().as_str(),
            "clear" | "delete" | "remove" | "unset"
        ) {
            return true;
        }
    }
    false
}

/// Returns `true` when `run_root` resolves to the same directory as `active_root`.
pub fn runs_match_project(run_root: &Path, active_root: &Path) -> bool {
    if run_root == active_root {
        return true;
    }
    let left = fs::canonicalize(run_root).unwrap_or_else(|_| run_root.to_path_buf());
    let right = fs::canonicalize(active_root).unwrap_or_else(|_| active_root.to_path_buf());
    left == right
}

/// How long a one-line banner stays visible before the event loop clears it.
pub(crate) const BANNER_TTL: Duration = Duration::from_secs(8);

/// Cached rendered transcript lines for one `(run_id, role_filter, version)` key.
pub(crate) struct RenderCache {
    pub(crate) run_id: String,
    pub(crate) filter: RoleFilter,
    pub(crate) version: u64,
    pub(crate) lines: Vec<Line<'static>>,
}

/// FIFO queue of approval requests waiting for a decision in the TUI.
///
/// Requests are keyed by `request_id`: a replay of an id that is already queued
/// updates the existing entry in place instead of appending a duplicate. The
/// daemon re-sends still-pending approvals after a reconnect and with parallel
/// runs, so deduping keeps one modal per request.
#[derive(Debug, Default)]
pub(crate) struct ApprovalQueue {
    entries: VecDeque<ApprovalRequest>,
    /// Requests already answered from the current batch (drives "N of M").
    resolved: usize,
}

impl ApprovalQueue {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn front(&self) -> Option<&ApprovalRequest> {
        self.entries.front()
    }

    /// Requests in FIFO order (front first); tests inspect the exact ordering.
    #[cfg(test)]
    pub(crate) fn iter(&self) -> impl Iterator<Item = &ApprovalRequest> {
        self.entries.iter()
    }

    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// 1-based position of the front request within the current batch.
    pub(crate) fn position(&self) -> usize {
        self.resolved + 1
    }

    /// Number of requests seen in the current batch (answered + queued).
    pub(crate) fn total(&self) -> usize {
        self.resolved + self.entries.len()
    }

    /// Appends `request` to the back; a known id refreshes its entry in place
    /// without changing its position.
    pub(crate) fn push(&mut self, request: ApprovalRequest) {
        if let Some(slot) = self
            .entries
            .iter_mut()
            .find(|entry| entry.request_id == request.request_id)
        {
            *slot = request;
        } else {
            self.entries.push_back(request);
        }
    }

    /// Takes the front request, advancing the batch position.
    pub(crate) fn pop_front(&mut self) -> Option<ApprovalRequest> {
        let request = self.entries.pop_front()?;
        self.resolved += 1;
        self.reset_when_empty();
        Some(request)
    }

    /// Removes a request by id (resolved elsewhere). Removing the front counts
    /// as answering it, so the position advances.
    pub(crate) fn remove(&mut self, request_id: &str) -> bool {
        let Some(idx) = self
            .entries
            .iter()
            .position(|entry| entry.request_id == request_id)
        else {
            return false;
        };
        self.entries.remove(idx);
        if idx == 0 {
            self.resolved += 1;
        }
        self.reset_when_empty();
        true
    }

    /// Drops every request owned by `run_id` (cancelled run) and returns how
    /// many entries were removed.
    pub(crate) fn remove_run(&mut self, run_id: &str) -> usize {
        let mut removed = 0;
        let mut front_removed = false;
        let mut idx = 0;
        while idx < self.entries.len() {
            if self.entries[idx].run_id == run_id {
                self.entries.remove(idx);
                if idx == 0 && !front_removed {
                    front_removed = true;
                    self.resolved += 1;
                }
                removed += 1;
            } else {
                idx += 1;
            }
        }
        self.reset_when_empty();
        removed
    }

    /// Removes every pending approval (used on reconnect before the daemon replays live ones).
    pub(crate) fn clear(&mut self) {
        self.entries.clear();
        self.resolved = 0;
    }

    fn reset_when_empty(&mut self) {
        if self.entries.is_empty() {
            self.resolved = 0;
        }
    }
}

pub(crate) struct AttachState {
    pub(crate) project_root: PathBuf,
    pub(crate) data_dir: Option<PathBuf>,
    pub(crate) preferred_run_id: Option<String>,
    pub(crate) effort: Option<dingo_core::config::EffortLevel>,
    pub(crate) default_worker: CliKind,
    pub(crate) worker_override: Option<CliKind>,
    pub(crate) role_models: HashMap<String, (Option<CliKind>, Option<String>)>,
    pub(crate) slash_selected_idx: usize,
    pub(crate) slash_dismissed: bool,
    /// `Ctrl+N` draft: the next plain message starts a new session instead of following one.
    pub(crate) new_session_draft: bool,
    /// Preserved `(run_id, prompt, message_id)` for retrying a failed follow-up with the same receipt id.
    pub(crate) pending_follow_id: Option<(String, String, String)>,
    /// Set by `Start`/`Spawn`/`RunGoal` when the daemon write fails so the caller can put the
    /// typed prompt back into the composer instead of losing it.
    pub(crate) prompt_send_failed: bool,
    /// `Ctrl+S` select mode: mouse capture is off so the terminal can select text.
    pub(crate) select_mode: bool,
    pub(crate) quota_snapshot: Option<QuotaSnapshot>,
    pub(crate) quota_display_pending: bool,
    pub(crate) all_runs: Vec<RunRecord>,
    pub(crate) show_all_projects: bool,
    /// Parent runs whose child subagents are expanded in the Sessions list (default: collapsed).
    pub(crate) expanded_runs: HashSet<String>,
    /// Project roots whose Sessions group is collapsed (`p` in the Sessions pane).
    pub(crate) collapsed_projects: HashSet<PathBuf>,
    pub(crate) runs: Vec<RunRecord>,
    pub(crate) active_run_ids: HashSet<String>,
    pub(crate) selected_idx: usize,
    pub(crate) has_initial_snapshot: bool,
    pub(crate) loaded_runs: HashSet<String>,
    pub(crate) buffers: HashMap<String, Vec<ChatEntry>>,
    pub(crate) draft_entries: Vec<ChatEntry>,
    pub(crate) skills: Vec<dingo_core::skills::SkillSummary>,
    /// Least-recently-used order of run buffers (most recent last).
    pub(crate) buffer_lru: Vec<String>,
    pub(crate) diffs: HashMap<String, String>,
    pub(crate) commits: HashMap<String, String>,
    pub(crate) todos_by_run: HashMap<String, Vec<dingo_core::store::TodoItem>>,
    pub(crate) right_mode: RightMode,
    pub(crate) role_filter: RoleFilter,
    pub(crate) focus: FocusPane,
    pub(crate) show_sidebar: bool,
    pub(crate) subagent_pane_override: Option<bool>,
    pub(crate) subagent_view: SubagentViewMode,
    pub(crate) graph_selected_idx: usize,
    pub(crate) subagent_scroll: usize,
    pub(crate) subagent_last_max_scroll: usize,
    pub(crate) subagent_auto_scroll: bool,
    /// Passive updates arrived in the subagent chat while the user was scrolled up.
    pub(crate) subagent_unseen_below: bool,
    pub(crate) last_terminal_width: u16,
    pub(crate) last_activity: HashMap<String, String>,
    /// Latest checklist/steps line per run (`update_steps` / `todo_write`).
    pub(crate) live_steps: HashMap<String, String>,
    /// Latest tool-call summary per run (`read: server.rs`).
    pub(crate) live_tool: HashMap<String, String>,
    pub(crate) confirm_merge: Option<(String, bool)>,
    pub(crate) confirm_delete: Option<String>,
    /// Pending `/rewind` confirmation: `(run_id, steps)`.
    pub(crate) confirm_rewind: Option<(String, usize)>,
    /// `/login` Connections overlay (adapter status + API keys); `None` when closed.
    pub(crate) login: Option<LoginState>,
    pub(crate) pending_approvals: ApprovalQueue,
    pub(crate) permission_mode: PermissionMode,
    /// Chat prompt field; the cursor can sit anywhere, not just at the end.
    pub(crate) input_buf: TextInput,
    /// Per-session prompt drafts keyed by the selected run id (`None` = the new-session draft).
    /// Keeping them apart stops text typed for session A from being sent to session B.
    pub(crate) session_drafts: HashMap<Option<String>, TextInput>,
    /// Key [`Self::input_buf`] is currently bound to; see [`Self::draft_key_current`].
    pub(crate) draft_key: Option<String>,
    /// Last non-empty draft stashed by `Ctrl+N`, so no keystrokes are silently discarded.
    pub(crate) last_stashed_draft: Option<String>,
    /// Draft message for the subagent chat column.
    pub(crate) subagent_input: TextInput,
    /// Sessions filter text (`/` in the Sessions pane); empty means no filter.
    pub(crate) session_query: TextInput,
    /// Run ids matched by event text (FTS5) for [`Self::session_fts_query`].
    pub(crate) session_event_hits: HashSet<String>,
    /// Query string the current `session_event_hits` were computed for; `None` means never synced.
    pub(crate) session_fts_query: Option<String>,
    /// Inner width of the message box from the last draw; keys use it for wrapped-line moves.
    pub(crate) last_input_width: u16,
    /// Last drawn Sessions list rect (borders included); `None` when hidden or in select mode.
    pub(crate) last_sessions_area: Option<Rect>,
    /// First visible Sessions row from the last list render (mouse scroll offset).
    pub(crate) last_sessions_offset: usize,
    /// Last drawn main chat rect; `None` when hidden.
    pub(crate) last_chat_area: Option<Rect>,
    /// Last drawn subagent column rect (todos included); `None` when hidden.
    pub(crate) last_subagent_area: Option<Rect>,
    /// Last drawn message box rect and the pane that owned it.
    pub(crate) last_input_area: Option<Rect>,
    pub(crate) last_input_focus: FocusPane,
    /// The Sessions search box is capturing keystrokes.
    pub(crate) session_search_editing: bool,
    pub(crate) prompt_history: Vec<String>,
    pub(crate) history_idx: Option<usize>,
    pub(crate) context_window_tokens: u64,
    /// Cached `(run_id, role_name, transcript_version, used_tokens, window_tokens)` so the
    /// header `ctx%` and `/context` share one estimate instead of re-reading role/MCP files.
    pub(crate) context_usage_cache: Option<(String, String, u64, u64, u64)>,
    pub(crate) scroll: usize,
    pub(crate) last_max_scroll: usize,
    pub(crate) auto_scroll: bool,
    /// Passive updates arrived while the user was scrolled up (shown as a "new below" hint).
    pub(crate) unseen_below: bool,
    pub(crate) banner: Option<String>,
    /// When the current banner was raised; drives the 8-second TTL.
    pub(crate) banner_set_at: Option<Instant>,
    /// Banner text already stamped in [`Self::banner_set_at`]; a direct `banner = Some(..)`
    /// assignment is detected here and gets its own TTL window on the next tick.
    pub(crate) banner_seen: Option<String>,
    pub(crate) status_msg: Option<String>,
    pub(crate) connected: bool,
    pub(crate) reconnecting: bool,
    /// Advances only while at least one run is active (drives the header spinner).
    pub(crate) spinner_frame: u32,
    /// Advances slowly (~700ms) for subtle sleeping/peeking pup animations.
    pub(crate) mascot_frame: u32,
    /// Set whenever observable state changes; drives redraw-on-demand.
    pub(crate) dirty: bool,
    /// Monotonic counter bumped whenever any run transcript buffer changes.
    pub(crate) transcript_version: u64,
    /// Cached rendered lines for the currently visible transcript.
    pub(crate) render_cache: Option<RenderCache>,
}

impl AttachState {
    pub(crate) fn new(project_root: PathBuf, default_worker: CliKind) -> Self {
        let skills = discover_skills(&project_root);
        let context_window_tokens = ProjectConfig::load_from_dir(&project_root)
            .ok()
            .flatten()
            .unwrap_or_default()
            .defaults
            .context_window_tokens;
        Self {
            project_root,
            data_dir: None,
            preferred_run_id: None,
            effort: None,
            default_worker,
            worker_override: None,
            role_models: HashMap::new(),
            slash_selected_idx: 0,
            slash_dismissed: false,
            new_session_draft: false,
            pending_follow_id: None,
            prompt_send_failed: false,
            select_mode: false,
            quota_snapshot: None,
            quota_display_pending: false,
            all_runs: Vec::new(),
            show_all_projects: false,
            expanded_runs: HashSet::new(),
            collapsed_projects: HashSet::new(),
            runs: Vec::new(),
            active_run_ids: HashSet::new(),
            selected_idx: 0,
            has_initial_snapshot: false,
            loaded_runs: HashSet::new(),
            buffers: HashMap::new(),
            draft_entries: Vec::new(),
            skills,
            buffer_lru: Vec::new(),
            diffs: HashMap::new(),
            commits: HashMap::new(),
            todos_by_run: HashMap::new(),
            right_mode: RightMode::Chat,
            role_filter: RoleFilter::All,
            focus: FocusPane::Sessions,
            show_sidebar: true,
            subagent_pane_override: None,
            subagent_view: SubagentViewMode::Graph,
            graph_selected_idx: 0,
            subagent_scroll: 0,
            subagent_last_max_scroll: 0,
            subagent_auto_scroll: true,
            subagent_unseen_below: false,
            last_terminal_width: 140,
            last_activity: HashMap::new(),
            live_steps: HashMap::new(),
            live_tool: HashMap::new(),
            confirm_merge: None,
            confirm_delete: None,
            confirm_rewind: None,
            login: None,
            pending_approvals: ApprovalQueue::new(),
            permission_mode: PermissionMode::default(),
            input_buf: TextInput::new(),
            session_drafts: HashMap::new(),
            draft_key: None,
            last_stashed_draft: None,
            subagent_input: TextInput::new(),
            session_query: TextInput::new(),
            session_event_hits: HashSet::new(),
            session_fts_query: None,
            last_input_width: 80,
            last_sessions_area: None,
            last_sessions_offset: 0,
            last_chat_area: None,
            last_subagent_area: None,
            last_input_area: None,
            last_input_focus: FocusPane::Sessions,
            session_search_editing: false,
            prompt_history: Vec::new(),
            history_idx: None,
            context_window_tokens,
            context_usage_cache: None,
            scroll: 0,
            last_max_scroll: 0,
            auto_scroll: true,
            unseen_below: false,
            banner: None,
            banner_set_at: None,
            banner_seen: None,
            status_msg: None,
            connected: true,
            reconnecting: false,
            spinner_frame: 0,
            mascot_frame: 0,
            dirty: true,
            transcript_version: 0,
            render_cache: None,
        }
    }

    pub(crate) fn selected_run(&self) -> Option<&RunRecord> {
        self.runs.get(self.selected_idx)
    }

    /// Raises a banner and starts its [`BANNER_TTL`] window.
    pub(crate) fn set_banner(&mut self, msg: impl Into<String>) {
        let msg = msg.into();
        self.banner = Some(msg.clone());
        self.banner_seen = Some(msg);
        self.banner_set_at = Some(Instant::now());
        self.dirty = true;
    }

    /// Clears a banner older than [`BANNER_TTL`]. Call sites that assign
    /// `banner = Some(..)` directly get their TTL stamped here on the next tick.
    pub(crate) fn expire_banner_if_stale(&mut self, now: Instant) -> bool {
        if self.banner_seen.as_deref() != self.banner.as_deref() {
            self.banner_set_at = Some(now);
            self.banner_seen = self.banner.clone();
            return false;
        }
        let Some(set_at) = self.banner_set_at else {
            return false;
        };
        if self.banner.is_none() || now.duration_since(set_at) < BANNER_TTL {
            return false;
        }
        self.banner = None;
        self.banner_seen = None;
        self.banner_set_at = None;
        self.dirty = true;
        true
    }

    /// Mirrors a daemon error into the active chat so it outlives the banner TTL.
    pub(crate) fn push_error_entry(&mut self, message: &str) {
        let text = if message.starts_with("goal ") {
            message.to_owned()
        } else {
            format!("daemon error: {message}")
        };
        let entry = ChatEntry::Status {
            tag: StatusTag::Error,
            text,
        };
        match self.selected_run_id().filter(|_| !self.new_session_draft) {
            Some(run_id) => {
                self.buffers.entry(run_id).or_default().push(entry);
            }
            None => self.draft_entries.push(entry),
        }
        self.auto_scroll = true;
    }

    /// Sends `req` to the daemon, surfacing failures in the UI instead of
    /// silently dropping them. A broken pipe flips the client into the
    /// reconnect state.
    pub(crate) fn send_or_warn(&mut self, writer: &mut LocalStream, req: &ClientRequest) -> bool {
        match send_request_checked(writer, req) {
            Ok(()) => {
                if self.status_msg.take().is_some() {
                    self.dirty = true;
                }
                true
            }
            Err(failure) => {
                self.status_msg = Some(failure.message.clone());
                self.set_banner(failure.message);
                if failure.broken {
                    self.connected = false;
                    self.reconnecting = true;
                }
                self.dirty = true;
                false
            }
        }
    }

    /// Marks `run_id` as the most recently used transcript buffer.
    pub(crate) fn touch_buffer(&mut self, run_id: &str) {
        self.buffer_lru.retain(|id| id != run_id);
        self.buffer_lru.push(run_id.to_owned());
    }

    /// A streamed or background update reached the visible chat. It never re-locks the view
    /// to the bottom: a user who scrolled up keeps their reading position and sees a hint.
    pub(crate) fn note_passive_update(&mut self) {
        if !self.auto_scroll {
            self.unseen_below = true;
        }
    }

    /// Same contract as [`Self::note_passive_update`] for the subagent chat column.
    pub(crate) fn note_passive_subagent_update(&mut self) {
        if !self.subagent_auto_scroll {
            self.subagent_unseen_below = true;
        }
    }

    /// Enforces the per-run entry cap and the global buffer LRU cap.
    pub(crate) fn enforce_buffers(&mut self) {
        for buffer in self.buffers.values_mut() {
            enforce_chat_cap(buffer);
        }
        if self.buffers.len() <= MAX_CACHED_RUN_BUFFERS {
            return;
        }

        let selected = self.selected_run_id();
        let mut candidates: Vec<String> = Vec::new();
        for id in &self.buffer_lru {
            if self.buffers.contains_key(id) && Some(id.as_str()) != selected.as_deref() {
                candidates.push(id.clone());
            }
        }
        for id in self.buffers.keys() {
            if Some(id.as_str()) != selected.as_deref()
                && !candidates.iter().any(|candidate| candidate == id)
            {
                candidates.push(id.clone());
            }
        }

        for id in candidates {
            if self.buffers.len() <= MAX_CACHED_RUN_BUFFERS {
                break;
            }
            self.buffers.remove(&id);
            self.diffs.remove(&id);
            self.loaded_runs.remove(&id);
            self.buffer_lru.retain(|candidate| candidate != &id);
            let cache_matches = self
                .render_cache
                .as_ref()
                .is_some_and(|cache| cache.run_id == id);
            if cache_matches {
                self.render_cache = None;
            }
        }
    }

    /// Rebuilds the cached rendered lines for `run_id` when the transcript
    /// version or role filter changed.
    pub(crate) fn ensure_chat_cache(&mut self, run_id: Option<&str>) {
        let Some(id) = run_id else {
            self.render_cache = None;
            return;
        };
        let filter = self.role_filter;
        let version = self.transcript_version;
        let fresh = self.render_cache.as_ref().is_some_and(|cache| {
            cache.run_id == id && cache.filter == filter && cache.version == version
        });
        if fresh {
            return;
        }
        let entries = self.buffers.get(id).map(Vec::as_slice).unwrap_or(&[]);
        let lines = render_chat_entries(entries, filter);
        self.render_cache = Some(RenderCache {
            run_id: id.to_owned(),
            filter,
            version,
            lines,
        });
    }

    pub(crate) fn selected_run_id(&self) -> Option<String> {
        self.selected_run().map(|r| r.id.clone())
    }

    pub(crate) fn run_label(&self, run_id: &str) -> String {
        self.runs
            .iter()
            .find(|r| r.id == run_id)
            .map(RunRecord::display_name)
            .unwrap_or_else(|| short_id(run_id).to_owned())
    }

    pub(crate) fn is_subagent_pane_visible(&self, width: u16) -> bool {
        let has_children = collect_root_and_descendants(&self.runs, self.selected_idx)
            .is_some_and(|(_, desc)| !desc.is_empty());
        self.subagent_pane_override
            .unwrap_or(has_children && width >= 120)
    }

    pub(crate) fn toggle_subagent_pane(&mut self) {
        let next = !self.is_subagent_pane_visible(self.last_terminal_width);
        self.subagent_pane_override = Some(next);
        if !next && self.focus == FocusPane::Subagent {
            self.focus = FocusPane::Chat;
        }
    }

    /// Draft key the composer should be bound to: the selected run, or `None` for a new session.
    pub(crate) fn draft_key_current(&self) -> Option<String> {
        if self.new_session_draft {
            None
        } else {
            self.selected_run_id()
        }
    }

    /// Adopts the current selection as the draft key without touching the typed text.
    ///
    /// Call before mutating `selected_idx` so the outgoing composer is filed under the run
    /// the user was actually typing for.
    pub(crate) fn bind_draft_key(&mut self) {
        if self.draft_key.is_none() && !self.new_session_draft {
            self.draft_key = self.selected_run_id();
        }
    }

    /// Files the composer under its current key, then loads `next`'s draft (text + cursor).
    pub(crate) fn switch_draft_key(&mut self, next: Option<String>) {
        if self.draft_key == next {
            return;
        }
        let prev = self.draft_key.take();
        if self.input_buf.is_empty() {
            self.session_drafts.remove(&prev);
        } else {
            self.session_drafts.insert(prev, self.input_buf.clone());
        }
        self.history_idx = None;
        self.input_buf = self.session_drafts.get(&next).cloned().unwrap_or_default();
        self.draft_key = next;
        self.dirty = true;
    }

    /// Rebinds the composer to the current selection after a selection change.
    pub(crate) fn sync_draft_key(&mut self) {
        let next = self.draft_key_current();
        self.switch_draft_key(next);
    }

    /// Opens an empty new-session draft: commands still work, the first plain message starts it.
    ///
    /// Text typed for the selected session is stashed under its own key first, so `Ctrl+N`
    /// never destroys a prompt; switching back restores text and cursor position.
    pub(crate) fn open_new_session_draft(&mut self) {
        let has_text = !self.input_buf.is_empty();
        if has_text {
            let stashed = self.input_buf.as_str().to_owned();
            self.session_drafts
                .insert(self.draft_key.clone(), self.input_buf.clone());
            self.last_stashed_draft = Some(stashed);
            self.set_banner("Draft saved — press Ctrl+N again to clear");
        } else {
            self.banner = None;
            self.banner_seen = None;
            self.banner_set_at = None;
        }
        self.new_session_draft = true;
        self.focus = FocusPane::Chat;
        self.slash_selected_idx = 0;
        self.slash_dismissed = false;
        self.history_idx = None;
        self.draft_entries.clear();
        if self.draft_key.is_some() {
            self.switch_draft_key(None);
        } else if has_text {
            // Already composing the new-session draft: the text is stashed under `None`, so a
            // second `Ctrl+N` hands back a clean field without losing it.
            self.input_buf.clear();
        }
        self.dirty = true;
    }

    /// Backend and model the next new Alpha session will use.
    pub(crate) fn new_session_target_label(&self) -> String {
        let (worker, model) = self
            .role_models
            .get("alpha")
            .or_else(|| self.role_models.get("orchestrator"))
            .cloned()
            .unwrap_or((None, None));
        let worker = worker.unwrap_or(self.default_worker);
        match model {
            Some(model) => format!("{worker}/{model}"),
            None => worker.to_string(),
        }
    }

    /// Turns mouse capture off so the terminal can select and copy text, or back on.
    pub(crate) fn toggle_select_mode(&mut self) {
        self.select_mode = !self.select_mode;
        let result = if self.select_mode {
            crossterm::execute!(std::io::stdout(), crossterm::event::DisableMouseCapture)
        } else {
            crossterm::execute!(std::io::stdout(), crossterm::event::EnableMouseCapture)
        };
        if let Err(err) = result {
            self.banner = Some(format!("mouse capture toggle failed: {err}"));
        }
    }

    pub(crate) fn toggle_sidebar(&mut self) {
        self.show_sidebar = !self.show_sidebar;
        if !self.show_sidebar && self.focus == FocusPane::Sessions {
            self.focus = FocusPane::Chat;
        }
    }

    pub(crate) fn cycle_focus(&mut self) {
        let has_sub = self.is_subagent_pane_visible(self.last_terminal_width);
        self.focus = match self.focus {
            FocusPane::Sessions => FocusPane::Chat,
            FocusPane::Chat => {
                if has_sub {
                    FocusPane::Subagent
                } else if self.show_sidebar {
                    FocusPane::Sessions
                } else {
                    FocusPane::Chat
                }
            }
            FocusPane::Subagent => {
                if self.show_sidebar {
                    FocusPane::Sessions
                } else {
                    FocusPane::Chat
                }
            }
        };
    }

    /// Attaches `data_dir` for persistent prompt history (`prompt-history.jsonl`),
    /// last-selected session restoration (`ui-state.json`), and the trust approvals that
    /// decide the project's permission mode.
    pub(crate) fn with_data_dir(mut self, data_dir: PathBuf) -> Self {
        self.permission_mode = load_permission_policy(&self.project_root, &data_dir).mode;
        self.prompt_history = load_prompt_history(&data_dir);
        self.preferred_run_id = load_last_selected_run(&data_dir, &self.project_root);
        self.collapsed_projects = super::theme::load_collapsed_projects(&data_dir);
        if let Some(theme) = super::theme::load_theme(&data_dir) {
            super::theme::set_current(theme);
        }
        self.data_dir = Some(data_dir);
        self
    }

    pub(crate) fn record_prompt_history(&mut self, prompt: &str) {
        let trimmed = prompt.trim();
        if trimmed.is_empty() || contains_secret_command(trimmed) {
            return;
        }
        if self.prompt_history.last().map(String::as_str) != Some(trimmed) {
            self.prompt_history.push(trimmed.to_owned());
            if self.prompt_history.len() > 200 {
                let excess = self.prompt_history.len() - 200;
                self.prompt_history.drain(..excess);
            }
            if let Some(ref data_dir) = self.data_dir {
                append_prompt_history(data_dir, trimmed);
            }
        }
    }

    pub(crate) fn persist_selected_run(&self) {
        let (Some(ref data_dir), Some(run_id)) = (&self.data_dir, self.selected_run_id()) else {
            return;
        };
        save_last_selected_run(data_dir, &self.project_root, &run_id);
    }

    pub(crate) fn ensure_selected_loaded(&mut self, writer: &mut LocalStream) {
        if let Some(run_id) = self.selected_run_id() {
            self.persist_selected_run();
            self.touch_buffer(&run_id);
            if !self.loaded_runs.contains(&run_id) {
                self.loaded_runs.insert(run_id.clone());
                self.send_or_warn(
                    writer,
                    &ClientRequest::GetEvents {
                        run_id: run_id.clone(),
                    },
                );
                self.send_or_warn(writer, &ClientRequest::GetTodos { run_id });
            }
        }
    }

    pub(crate) fn rebuild_visible_runs(&mut self, writer: &mut LocalStream) {
        self.bind_draft_key();
        let prev_id = self
            .selected_run_id()
            .or_else(|| self.preferred_run_id.take());
        self.runs = if self.show_all_projects {
            self.all_runs.clone()
        } else {
            let mut included: HashSet<String> = self
                .all_runs
                .iter()
                .filter(|r| runs_match_project(&r.project_root, &self.project_root))
                .map(|r| r.id.clone())
                .collect();
            // Always keep descendant subagents of any visible parent even if spawned from a worktree.
            loop {
                let mut added = false;
                for r in &self.all_runs {
                    if !included.contains(&r.id) {
                        if let Some(ref pid) = r.parent_run_id {
                            if included.contains(pid) {
                                included.insert(r.id.clone());
                                added = true;
                            }
                        }
                    }
                }
                if !added {
                    break;
                }
            }
            self.all_runs
                .iter()
                .filter(|r| included.contains(&r.id))
                .cloned()
                .collect()
        };

        if let Some(id) = prev_id {
            if let Some(idx) = self.runs.iter().position(|r| r.id == id) {
                self.selected_idx = idx;
            } else {
                self.selected_idx = 0;
            }
        } else {
            self.selected_idx = 0;
        }
        // A restored selection can point into a collapsed project group; reopen it so the
        // selection never lands on a hidden run.
        self.reveal_selected_project();
        self.sync_draft_key();
        self.ensure_selected_loaded(writer);
    }

    /// Project root that owns `run_idx` in the Sessions grouping: subagents stay with their root
    /// even when spawned from a worktree.
    pub(crate) fn project_group_of(&self, run_idx: usize) -> Option<PathBuf> {
        let (root_idx, _) = collect_root_and_descendants(&self.runs, run_idx)?;
        self.runs.get(root_idx).map(|run| run.project_root.clone())
    }

    /// `true` when the Sessions group for `root` is collapsed.
    pub(crate) fn project_is_collapsed(&self, root: &Path) -> bool {
        self.collapsed_projects
            .iter()
            .any(|entry| runs_match_project(entry, root))
    }

    /// Flips the collapsed state of the group owning `root`; returns whether it is collapsed now.
    pub(crate) fn toggle_collapsed_project(&mut self, root: &Path) -> bool {
        if self.remove_collapsed_project(root) {
            false
        } else {
            self.collapsed_projects.insert(root.to_path_buf());
            true
        }
    }

    /// Removes every entry matching `root`; returns `true` when something was removed.
    fn remove_collapsed_project(&mut self, root: &Path) -> bool {
        let before = self.collapsed_projects.len();
        self.collapsed_projects
            .retain(|entry| !runs_match_project(entry, root));
        self.collapsed_projects.len() != before
    }

    /// Persists [`Self::collapsed_projects`] to `ui-state.json` (no-op without a data dir).
    pub(crate) fn persist_collapsed_projects(&self) {
        if let Some(ref data_dir) = self.data_dir {
            super::theme::save_collapsed_projects(data_dir, &self.collapsed_projects);
        }
    }

    /// Reopens the selected run's project group when collapse (or a filter clear) hid it, so
    /// the selection never points at a row that is not rendered.
    pub(crate) fn reveal_selected_project(&mut self) {
        let Some(group) = self.project_group_of(self.selected_idx) else {
            return;
        };
        if self.project_is_collapsed(&group)
            && !selectable_run_order(&visible_session_rows(self)).contains(&self.selected_idx)
        {
            self.remove_collapsed_project(&group);
            self.persist_collapsed_projects();
        }
    }

    /// Drops the event-text hit cache when a Sessions filter is active, so events persisted by a
    /// run that just finished become searchable without retyping the query. Called once per
    /// terminal transition, never per event.
    fn refresh_session_search_after_run_change(&mut self) {
        if self.session_query.is_empty() {
            return;
        }
        self.session_fts_query = None;
        super::keys::sync_session_search(self);
    }

    pub(crate) fn toggle_all_projects(&mut self, writer: &mut LocalStream) {
        self.show_all_projects = !self.show_all_projects;
        self.rebuild_visible_runs(writer);
        let dir_name = self
            .project_root
            .file_name()
            .and_then(|s| s.to_str())
            .filter(|s| !s.is_empty())
            .unwrap_or("project");
        self.banner = Some(if self.show_all_projects {
            format!("Showing sessions across all projects ({})", self.runs.len())
        } else {
            format!(
                "Showing sessions for '{dir_name}' ({}/{})",
                self.runs.len(),
                self.all_runs.len()
            )
        });
    }

    pub(crate) fn apply_server_message(&mut self, msg: ServerMessage, writer: &mut LocalStream) {
        match msg {
            ServerMessage::SessionToolResult { .. }
            | ServerMessage::Pong
            | ServerMessage::Version { .. }
            | ServerMessage::Started { .. }
            | ServerMessage::CompactThresholdChanged { .. } => {}
            ServerMessage::EffortChanged { effort, role } => {
                let label = effort.map(|e| e.as_str()).unwrap_or("default");
                match role {
                    Some(role) => {
                        let display = dingo_core::role_display_name(&role);
                        self.banner = Some(format!("Effort for {display} set to {label}"));
                    }
                    None => {
                        self.effort = effort;
                        self.banner = Some(format!("Effort level set to {label}"));
                    }
                }
            }
            ServerMessage::Commits { run_id, commits } => {
                self.commits.insert(run_id, commits);
            }
            ServerMessage::Snapshot {
                runs,
                active_run_ids,
            } => {
                self.all_runs = runs;
                self.active_run_ids = active_run_ids.into_iter().collect();
                self.rebuild_visible_runs(writer);

                if !self.has_initial_snapshot {
                    self.has_initial_snapshot = true;
                    self.focus = if self.runs.is_empty() {
                        FocusPane::Chat
                    } else {
                        FocusPane::Sessions
                    };
                }
            }
            ServerMessage::Events {
                run_id,
                events,
                verifications,
            } => {
                self.loaded_runs.insert(run_id.clone());
                let mut entries = Vec::new();
                if let Some(run) = self.runs.iter().find(|r| r.id == run_id) {
                    entries.push(ChatEntry::User(run.prompt.clone()));
                }
                for StoredEvent { role, event, .. } in events {
                    push_agent_event(&mut entries, &role, &event);
                }
                for ver in verifications {
                    push_verification(&mut entries, &ver);
                }
                enforce_chat_cap(&mut entries);
                self.buffers.insert(run_id.clone(), entries);
                self.touch_buffer(&run_id);
            }
            ServerMessage::Diff { run_id, diff } => {
                self.diffs.insert(run_id, diff);
                self.scroll = 0;
            }
            ServerMessage::Progress { run_id, progress } => {
                let entries = self.buffers.entry(run_id.clone()).or_default();
                apply_progress_to_entries(entries, &progress);
                enforce_chat_cap(entries);
                self.update_run_from_progress(&run_id, &progress);
                let became_terminal = self
                    .all_runs
                    .iter()
                    .chain(self.runs.iter())
                    .find(|run| run.id == run_id)
                    .is_some_and(|run| run.status.is_terminal());
                if became_terminal {
                    self.refresh_session_search_after_run_change();
                }
                self.touch_buffer(&run_id);
                if self.selected_run_id().as_deref() == Some(run_id.as_str()) {
                    self.note_passive_update();
                }
                if matches!(self.subagent_view, SubagentViewMode::Chat(ref id) if id == &run_id) {
                    self.note_passive_subagent_update();
                }
            }
            ServerMessage::RunCompleted { run } => {
                self.active_run_ids.remove(&run.id);
                self.pending_approvals.remove_run(&run.id);
                self.last_activity.remove(&run.id);
                self.live_steps.remove(&run.id);
                self.live_tool.remove(&run.id);
                let label = run.display_name();
                self.banner = Some(format!("Run {label} finished ({})", run.status.as_str()));
                if let Some(slot) = self.all_runs.iter_mut().find(|r| r.id == run.id) {
                    *slot = run;
                } else {
                    self.all_runs.insert(0, run);
                }
                self.rebuild_visible_runs(writer);
                self.refresh_session_search_after_run_change();
            }
            ServerMessage::Merged { run_id, message } => {
                self.banner = Some(format!("{message} ({})", short_id(&run_id)));
                self.diffs.remove(&run_id);
                self.send_or_warn(writer, &ClientRequest::Snapshot { limit: Some(200) });
            }
            ServerMessage::MergeQueuePreview { .. } => {}
            ServerMessage::MergeQueueCompleted { summary } => {
                self.banner = Some(summary);
                self.send_or_warn(writer, &ClientRequest::Snapshot { limit: Some(200) });
            }
            ServerMessage::Compacted { run_id, summary } => {
                let entries = self.buffers.entry(run_id.clone()).or_default();
                entries.push(ChatEntry::Status {
                    tag: StatusTag::Info,
                    text: format!("compacted context: {}", truncate(&summary, 120)),
                });
                if self.selected_run_id().as_deref() == Some(run_id.as_str()) {
                    self.note_passive_update();
                }
                self.banner = Some(format!("Compacted {}", short_id(&run_id)));
            }
            ServerMessage::Checkpoints { run_id, items } => {
                let entries = self.buffers.entry(run_id.clone()).or_default();
                for text in checkpoint_lines(&items, dingo_core::store::now_ms()) {
                    entries.push(ChatEntry::Status {
                        tag: StatusTag::Info,
                        text,
                    });
                }
                if self.selected_run_id().as_deref() == Some(run_id.as_str()) {
                    self.auto_scroll = true;
                }
                self.banner = Some(format!(
                    "{} checkpoint(s) for {}",
                    items.len(),
                    short_id(&run_id)
                ));
            }
            ServerMessage::Rewound {
                run_id,
                commit_sha,
                label,
            } => {
                let entries = self.buffers.entry(run_id.clone()).or_default();
                entries.push(ChatEntry::Status {
                    tag: StatusTag::Info,
                    text: format!("rewound to {label} ({})", short_id(&commit_sha)),
                });
                if self.selected_run_id().as_deref() == Some(run_id.as_str()) {
                    self.auto_scroll = true;
                }
                self.banner = Some(format!("Rewound {} to {label}", short_id(&run_id)));
                self.send_or_warn(writer, &ClientRequest::Snapshot { limit: Some(200) });
            }
            ServerMessage::Cancelled { run_id } => {
                // The daemon answers dropped approvals with `false` internally but
                // broadcasts no `ApprovalResolved`, so drop this run's entries here.
                self.pending_approvals.remove_run(&run_id);
                let entries = self.buffers.entry(run_id.clone()).or_default();
                entries.push(ChatEntry::Status {
                    tag: StatusTag::Error,
                    text: "cancel requested by user".to_owned(),
                });
                if self.selected_run_id().as_deref() == Some(run_id.as_str()) {
                    self.auto_scroll = true;
                }
                self.banner = Some(format!("Cancelling {}...", short_id(&run_id)));
            }
            ServerMessage::Deleted { run_id, name } => {
                self.all_runs.retain(|r| r.id != run_id);
                self.buffers.remove(&run_id);
                self.diffs.remove(&run_id);
                self.loaded_runs.remove(&run_id);
                self.active_run_ids.remove(&run_id);
                self.pending_approvals.remove_run(&run_id);
                self.session_drafts.remove(&Some(run_id.clone()));
                if self.confirm_delete.as_deref() == Some(run_id.as_str()) {
                    self.confirm_delete = None;
                }
                if self.confirm_rewind.as_ref().map(|(id, _)| id.as_str()) == Some(run_id.as_str())
                {
                    self.confirm_rewind = None;
                }
                if matches!(self.subagent_view, SubagentViewMode::Chat(ref id) if id == &run_id) {
                    self.subagent_view = SubagentViewMode::Graph;
                }
                self.rebuild_visible_runs(writer);
                self.banner = Some(format!("Deleted session {name}"));
            }
            ServerMessage::ApprovalRequested { request } => {
                let entries = self.buffers.entry(request.run_id.clone()).or_default();
                entries.push(ChatEntry::Status {
                    tag: StatusTag::Info,
                    text: format!("approval requested: {}", request.summary),
                });
                if self.selected_run_id().as_deref() == Some(request.run_id.as_str()) {
                    self.auto_scroll = true;
                }
                let summary = request.summary.clone();
                self.pending_approvals.push(request);
                let queued = self.pending_approvals.len();
                self.banner = Some(if queued > 1 {
                    format!("approval requested ({queued} queued)")
                } else {
                    format!("Approve {summary}? (y/n)")
                });
            }
            ServerMessage::ApprovalResolved {
                request_id,
                approved,
            } => {
                self.pending_approvals.remove(&request_id);
                self.banner = Some(if approved {
                    "Approved tool execution".to_owned()
                } else {
                    "Denied tool execution".to_owned()
                });
            }
            ServerMessage::PermissionModeChanged { mode } => {
                self.permission_mode = mode;
                self.banner = Some(format!("Permission mode set to {mode}"));
            }
            ServerMessage::RoleModelChanged {
                role,
                worker,
                model,
            } => {
                let role_key = dingo_core::role_id_for_name(&role).to_ascii_lowercase();
                self.role_models
                    .insert(role_key.clone(), (worker, model.clone()));
                if role_key == "alpha" {
                    if let Some(w) = worker {
                        self.default_worker = w;
                        self.worker_override = None;
                    }
                }
                let w = worker
                    .map(|k| k.to_string())
                    .unwrap_or_else(|| "default".to_owned());
                let m = model.as_deref().unwrap_or("default");
                let display = dingo_core::role_display_name(&role);
                self.banner = Some(format!("Role '{display}' set to {w} ({m})"));
            }
            ServerMessage::Forked {
                source_run_id,
                new_run,
            } => {
                let new_id = new_run.id.clone();
                if let Some(entries) = self.buffers.get_mut(&source_run_id) {
                    entries.push(ChatEntry::Status {
                        tag: StatusTag::Info,
                        text: format!("forked into session {}", short_id(&new_id)),
                    });
                }
                self.all_runs.retain(|r| r.id != new_id);
                self.all_runs.insert(0, new_run);
                self.rebuild_visible_runs(writer);
                if let Some(pos) = self.runs.iter().position(|r| r.id == new_id) {
                    self.selected_idx = pos;
                }
                self.sync_draft_key();
                self.auto_scroll = true;
                self.banner = Some(format!(
                    "Forked {} -> {}",
                    short_id(&source_run_id),
                    short_id(&new_id)
                ));
                self.send_or_warn(writer, &ClientRequest::GetEvents { run_id: new_id });
            }
            ServerMessage::SearchResults { query, runs } => {
                if runs.is_empty() {
                    self.banner = Some(format!("No sessions matched '{query}'"));
                } else {
                    let preview: Vec<String> = runs
                        .iter()
                        .take(4)
                        .map(|r| short_id(&r.id).to_owned())
                        .collect();
                    self.banner = Some(format!(
                        "Search '{query}' ({} hits): {}",
                        runs.len(),
                        preview.join(", ")
                    ));
                    if let Some(selected_id) = self.selected_run_id() {
                        let entries = self.buffers.entry(selected_id).or_default();
                        entries.push(ChatEntry::Status {
                            tag: StatusTag::Info,
                            text: format!("search '{query}' -> {} match(es)", runs.len()),
                        });
                        for r in runs {
                            entries.push(ChatEntry::Status {
                                tag: StatusTag::Info,
                                text: format!(
                                    "  {} [{} / {}] {}",
                                    r.display_name(),
                                    dingo_core::role_display_name(&r.role_name),
                                    r.status.as_str(),
                                    truncate(&r.prompt, 70)
                                ),
                            });
                        }
                        self.auto_scroll = true;
                    }
                }
            }
            ServerMessage::Renamed { run_id, name } => {
                if let Some(run) = self.all_runs.iter_mut().find(|r| r.id == run_id) {
                    run.name = Some(name.clone());
                }
                if let Some(run) = self.runs.iter_mut().find(|r| r.id == run_id) {
                    run.name = Some(name.clone());
                }
                self.banner = Some(format!("Renamed {} -> {name}", short_id(&run_id)));
            }
            ServerMessage::WorkflowCompleted {
                workflow_name,
                succeeded,
                summary,
            } => {
                self.banner = Some(summary.clone());
                if let Some(selected_id) = self.selected_run_id() {
                    let entries = self.buffers.entry(selected_id).or_default();
                    entries.push(ChatEntry::Status {
                        tag: if succeeded {
                            StatusTag::Info
                        } else {
                            StatusTag::Error
                        },
                        text: format!("[workflow {workflow_name}] {summary}"),
                    });
                    self.note_passive_update();
                }
            }
            ServerMessage::GoalIteration {
                parent_run_id,
                iteration,
                max_iterations,
                run_id,
                callsign,
                status,
                verify_passed,
                remaining_todos,
                made_progress,
                summary,
                verify_error,
                ..
            } => {
                let outcome = GoalIterationOutcome {
                    iteration,
                    run_id,
                    callsign: callsign.clone(),
                    status,
                    verify_passed,
                    remaining_todos,
                    made_progress,
                    summary,
                    verify_error,
                };
                let formatted = format_goal_iteration_summary(&outcome, max_iterations);
                let verify_lbl = if verify_passed { "ok" } else { "fail" };
                self.banner = Some(format!(
                    "Goal iter {iteration}/{max_iterations} ({callsign}): verify={verify_lbl} · todos_left={remaining_todos}"
                ));
                if let Some(target_id) = parent_run_id.or_else(|| self.selected_run_id()) {
                    let entries = self.buffers.entry(target_id.clone()).or_default();
                    entries.push(ChatEntry::AgentText {
                        role: "goal".to_owned(),
                        text: formatted,
                    });
                    if self.selected_run_id().as_deref() == Some(target_id.as_str()) {
                        self.note_passive_update();
                    }
                }
            }
            ServerMessage::GoalCompleted {
                parent_run_id,
                goal,
                succeeded,
                stop_reason,
                iterations,
            } => {
                let status_label = if succeeded { "DONE" } else { "STOPPED" };
                let msg =
                    format!("[goal {status_label} in {iterations} iter(s)] {stop_reason} — {goal}");
                self.banner = Some(msg.clone());
                if let Some(target_id) = parent_run_id.or_else(|| self.selected_run_id()) {
                    let entries = self.buffers.entry(target_id.clone()).or_default();
                    entries.push(ChatEntry::Status {
                        tag: if succeeded {
                            StatusTag::Info
                        } else {
                            StatusTag::Error
                        },
                        text: msg,
                    });
                    if self.selected_run_id().as_deref() == Some(target_id.as_str()) {
                        self.note_passive_update();
                    }
                }
            }
            ServerMessage::Todos { run_id, items } => {
                let done = items
                    .iter()
                    .filter(|t| t.status == TodoStatus::Completed)
                    .count();
                self.todos_by_run.insert(run_id.clone(), items.clone());
                self.banner = Some(format!(
                    "Checklist ({}): {done}/{} completed",
                    short_id(&run_id),
                    items.len()
                ));
                let entries = self.buffers.entry(run_id.clone()).or_default();
                if items.is_empty() {
                    entries.push(ChatEntry::Status {
                        tag: StatusTag::Info,
                        text: "Checklist is empty".to_owned(),
                    });
                } else {
                    entries.push(ChatEntry::Status {
                        tag: StatusTag::Info,
                        text: format!("Checklist ({done}/{} completed):", items.len()),
                    });
                    for item in items {
                        let mark = match item.status {
                            TodoStatus::Completed => "[x]",
                            TodoStatus::InProgress => "[~]",
                            TodoStatus::Cancelled => "[-]",
                            TodoStatus::Pending => "[ ]",
                        };
                        entries.push(ChatEntry::Status {
                            tag: StatusTag::Info,
                            text: format!("  {mark} ({}) {}", item.id, item.content),
                        });
                    }
                }
                if self.selected_run_id().as_deref() == Some(run_id.as_str()) {
                    self.note_passive_update();
                }
            }
            ServerMessage::Memories { query, entries } => {
                let heading = match query.as_deref() {
                    Some(q) => format!("Memory search '{q}' ({} hit(s))", entries.len()),
                    None => format!("Project memory ({} entry(s))", entries.len()),
                };
                self.banner = Some(heading.clone());
                if let Some(selected_id) = self.selected_run_id() {
                    let buf = self.buffers.entry(selected_id).or_default();
                    buf.push(ChatEntry::Status {
                        tag: StatusTag::Info,
                        text: heading,
                    });
                    for e in entries {
                        let pin = if e.pinned { "*" } else { "" };
                        buf.push(ChatEntry::Status {
                            tag: StatusTag::Info,
                            text: format!("  #{} [{}{}] {}", e.id, e.kind.as_str(), pin, e.title),
                        });
                    }
                    self.auto_scroll = true;
                }
            }
            ServerMessage::MemorySaved { entry } => {
                let msg = format!(
                    "Saved memory #{} [{}] {}",
                    entry.id,
                    entry.kind.as_str(),
                    entry.title
                );
                self.banner = Some(msg.clone());
                if let Some(selected_id) = self.selected_run_id() {
                    let buf = self.buffers.entry(selected_id).or_default();
                    buf.push(ChatEntry::Status {
                        tag: StatusTag::Info,
                        text: msg,
                    });
                    self.auto_scroll = true;
                }
            }
            ServerMessage::Quota { snapshot } => {
                let badge = format_header_quota_badge(&snapshot);
                self.quota_snapshot = Some(snapshot.clone());
                if self.quota_display_pending {
                    self.quota_display_pending = false;
                    self.banner = Some(
                        badge
                            .clone()
                            .unwrap_or_else(|| "Quota & model catalog refreshed".to_owned()),
                    );
                    if let Some(selected_id) = self.selected_run_id() {
                        let buf = self.buffers.entry(selected_id).or_default();
                        for line in format_quota_lines(&snapshot) {
                            buf.push(ChatEntry::Status {
                                tag: StatusTag::Info,
                                text: line,
                            });
                        }
                        self.auto_scroll = true;
                    }
                }
            }
            ServerMessage::Usage { scope, rows } => push_usage_lines(self, scope, &rows),
            ServerMessage::Error { message } => {
                self.set_banner(format!("Error: {message}"));
                self.push_error_entry(&message);
            }
        }

        self.transcript_version = self.transcript_version.wrapping_add(1);
        self.enforce_buffers();
        if let Some(selected_id) = self.selected_run_id() {
            self.touch_buffer(&selected_id);
        }
        self.dirty = true;
    }

    /// One-line live status for an active run: checklist progress plus the latest tool call.
    pub(crate) fn live_status_line(&self, run_id: &str) -> Option<String> {
        if !self.active_run_ids.contains(run_id) {
            return None;
        }
        let steps = self.live_steps.get(run_id);
        let tool = self.live_tool.get(run_id);
        match (steps, tool) {
            (Some(s), Some(t)) => Some(format!("{s} · {t}")),
            (Some(s), None) => Some(s.clone()),
            (None, Some(t)) => Some(t.clone()),
            (None, None) => None,
        }
    }

    pub(crate) fn update_run_from_progress(&mut self, run_id: &str, progress: &RunProgress) {
        match progress {
            RunProgress::RunStarted {
                parent_run_id,
                role_name,
                worker,
                reviewer,
                prompt,
                name,
                ..
            } => {
                self.active_run_ids.insert(run_id.to_owned());
                self.loaded_runs.insert(run_id.to_owned());
                self.live_steps.remove(run_id);
                self.live_tool.remove(run_id);
                if !self.all_runs.iter().any(|r| r.id == run_id) {
                    let created = RunRecord {
                        routing: None,
                        bot_id: None,
                        bot_revision_id: None,
                        project_id: None,
                        trigger: None,
                        id: run_id.to_owned(),
                        project_root: self.project_root.clone(),
                        parent_run_id: parent_run_id.clone(),
                        role_name: role_name.clone(),
                        prompt: prompt.clone(),
                        worker: *worker,
                        reviewer: *reviewer,
                        status: RunStatus::Running,
                        merge_policy: dingo_core::workspace::MergePolicy::ManualApproval,
                        input_tokens: 0,
                        output_tokens: 0,
                        cache_read_tokens: 0,
                        cache_write_tokens: 0,
                        session_id: None,
                        compacted_context: None,
                        context_used: None,
                        created_at_ms: 0,
                        updated_at_ms: 0,
                        summary: None,
                        error: None,
                        worktree_path: None,
                        branch_name: None,
                        base_branch: None,
                        name: name.clone(),
                    };
                    self.all_runs.insert(0, created.clone());
                    if !self.runs.iter().any(|r| r.id == run_id) {
                        let had_selection = !self.runs.is_empty();
                        self.runs.insert(0, created);
                        if parent_run_id.is_some() && had_selection {
                            // A spawned subagent must not hijack the user's current chat selection.
                            self.selected_idx =
                                self.selected_idx.saturating_add(1).min(self.runs.len() - 1);
                        } else {
                            self.selected_idx = 0;
                        }
                    }
                    self.sync_draft_key();
                } else {
                    if let Some(run) = self.all_runs.iter_mut().find(|r| r.id == run_id) {
                        run.worker = *worker;
                        run.reviewer = *reviewer;
                        run.status = RunStatus::Running;
                    }
                    if let Some(run) = self.runs.iter_mut().find(|r| r.id == run_id) {
                        run.worker = *worker;
                        run.reviewer = *reviewer;
                        run.status = RunStatus::Running;
                    }
                }
            }
            RunProgress::StatusChanged { status, .. } => {
                self.last_activity
                    .insert(run_id.to_owned(), status.as_str().to_owned());
                if let Some(run) = self.all_runs.iter_mut().find(|r| r.id == run_id) {
                    run.status = *status;
                }
                if let Some(run) = self.runs.iter_mut().find(|r| r.id == run_id) {
                    run.status = *status;
                }
            }
            RunProgress::Agent {
                event: AgentEvent::ToolCall { name, input },
                ..
            } => {
                self.last_activity.insert(run_id.to_owned(), name.clone());
                if let Some(steps) = live_steps_label(name, input) {
                    self.live_steps.insert(run_id.to_owned(), steps);
                } else {
                    self.live_tool
                        .insert(run_id.to_owned(), format_tool_call_summary(name, input));
                }
            }
            RunProgress::WorktreeCreated { path, branch } => {
                if let Some(run) = self.all_runs.iter_mut().find(|r| r.id == run_id) {
                    run.worktree_path = Some(path.clone());
                    run.branch_name = Some(branch.clone());
                }
                if let Some(run) = self.runs.iter_mut().find(|r| r.id == run_id) {
                    run.worktree_path = Some(path.clone());
                    run.branch_name = Some(branch.clone());
                }
            }
            RunProgress::Agent {
                event:
                    AgentEvent::Usage {
                        input_tokens,
                        output_tokens,
                        cache_read_tokens,
                        cache_write_tokens,
                        ..
                    },
                ..
            } => {
                for list in [&mut self.all_runs, &mut self.runs] {
                    if let Some(run) = list.iter_mut().find(|r| r.id == run_id) {
                        run.input_tokens = run.input_tokens.saturating_add(*input_tokens);
                        run.output_tokens = run.output_tokens.saturating_add(*output_tokens);
                        run.cache_read_tokens =
                            run.cache_read_tokens.saturating_add(*cache_read_tokens);
                        run.cache_write_tokens =
                            run.cache_write_tokens.saturating_add(*cache_write_tokens);
                    }
                }
            }
            _ => {}
        }
    }
}

fn prompt_history_path(data_dir: &Path) -> PathBuf {
    data_dir.join("prompt-history.jsonl")
}

pub(crate) fn load_prompt_history(data_dir: &Path) -> Vec<String> {
    let Ok(raw) = fs::read_to_string(prompt_history_path(data_dir)) else {
        return Vec::new();
    };
    let mut items: Vec<String> = raw
        .lines()
        .filter_map(|line| {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                return None;
            }
            serde_json::from_str::<serde_json::Value>(trimmed)
                .ok()
                .and_then(|v| {
                    v.get("prompt")
                        .and_then(|p| p.as_str())
                        .map(ToOwned::to_owned)
                })
        })
        .collect();
    if items.len() > 200 {
        let excess = items.len() - 200;
        items.drain(..excess);
    }
    items
}

pub(crate) fn append_prompt_history(data_dir: &Path, prompt: &str) {
    use std::io::Write as _;
    let path = prompt_history_path(data_dir);
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    let line = serde_json::json!({ "ts_ms": ts, "prompt": prompt }).to_string();
    if let Ok(mut file) = fs::OpenOptions::new().create(true).append(true).open(&path) {
        let _ = writeln!(file, "{line}");
    }
}

pub(crate) fn load_last_selected_run(data_dir: &Path, project_root: &Path) -> Option<String> {
    let map = super::theme::read_ui_state(data_dir);
    let key = fs::canonicalize(project_root)
        .unwrap_or_else(|_| project_root.to_path_buf())
        .display()
        .to_string();
    map.get(&key)
        .or_else(|| map.get(&project_root.display().to_string()))
        .and_then(|v| v.as_str())
        .map(ToOwned::to_owned)
}

pub(crate) fn save_last_selected_run(data_dir: &Path, project_root: &Path, run_id: &str) {
    let key = fs::canonicalize(project_root)
        .unwrap_or_else(|_| project_root.to_path_buf())
        .display()
        .to_string();
    super::theme::update_ui_state(data_dir, &key, serde_json::Value::String(run_id.to_owned()));
}
