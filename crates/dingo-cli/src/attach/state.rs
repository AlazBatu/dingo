use super::*;

/// What fills the window. Everything except the conversation closes with Esc.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Screen {
    Chat,
    Sessions,
    Changes,
    Agents,
    Help,
    /// The page in [`AttachState::page`].
    Page,
}

/// A question that has to be answered before anything irreversible happens.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Question {
    Merge {
        run_id: String,
    },
    Delete {
        run_id: String,
    },
    Rewind {
        run_id: String,
        steps: usize,
    },
    /// Which permissions agents get.
    Permissions,
}

impl Question {
    /// The answers in the order they are shown. The first one is chosen at the start, so for
    /// a loss it is the safe one.
    pub(crate) const fn answers(&self) -> &'static [&'static str] {
        match self {
            Self::Merge { .. } => &["Merge", "Merge as one commit", "Cancel"],
            Self::Delete { .. } => &["Keep", "Delete"],
            Self::Rewind { .. } => &["Cancel", "Go back"],
            Self::Permissions => &["Change nothing", "Ask first", "Work on their own"],
        }
    }

    /// The session the question is about.
    pub(crate) fn run_id(&self) -> Option<&str> {
        match self {
            Self::Merge { run_id } | Self::Delete { run_id } | Self::Rewind { run_id, .. } => {
                Some(run_id)
            }
            Self::Permissions => None,
        }
    }
}

/// How long a new approval ignores Enter, so that a message sent at that moment does not
/// answer it.
pub(crate) const APPROVAL_GUARD: Duration = Duration::from_millis(700);

/// Sessions asked from the daemon at once.
pub(crate) const SESSION_LIMIT: usize = 1_000;

/// The daemon sends this many sessions on its own after a turn.
const BROADCAST_LIMIT: usize = 50;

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

/// Key of the waiting messages in `ui-state.json`.
const QUEUE_KEY: &str = "__queued_messages";
/// Key of the drafts, by session id. The draft of a new session has an empty one.
const DRAFTS_KEY: &str = "__drafts";

/// How long a one-line banner stays visible before the event loop clears it.
pub(crate) const BANNER_TTL: Duration = Duration::from_secs(8);

/// Rendered rows of one conversation and everything they depend on.
pub(crate) struct RenderCache {
    pub(crate) run_id: String,
    pub(crate) version: u64,
    pub(crate) width: usize,
    pub(crate) show_steps: bool,
    pub(crate) colors: theme::Colors,
    pub(crate) lines: Vec<Line<'static>>,
    pub(crate) wrapped: HashSet<usize>,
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
    pub(crate) fn iter(&self) -> impl Iterator<Item = &ApprovalRequest> {
        self.entries.iter()
    }

    #[cfg(test)]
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

/// A text of the user on its way to the daemon.
pub(crate) struct Unconfirmed {
    pub(crate) req_id: String,
    /// `None` for a new session.
    pub(crate) run_id: Option<String>,
    /// As the chat shows it, and as the queue would send it again.
    pub(crate) message: Waiting,
    /// The session whose message box had it, or `None` for the box of a new one.
    pub(crate) box_of: Option<String>,
    /// What stood in that box, with the command.
    pub(crate) typed: String,
}

/// A message that waits for its session to be free, and when the person wrote it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Waiting {
    pub(crate) text: String,
    pub(crate) written_ms: i64,
}

impl Waiting {
    pub(crate) fn now(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            written_ms: dingo_core::store::now_ms(),
        }
    }

    fn kept(&self) -> serde_json::Value {
        serde_json::json!({"text": self.text, "written_ms": self.written_ms})
    }

    /// Reads [`Self::kept`]. An older build kept only the text.
    fn read(kept: &serde_json::Value) -> Option<Self> {
        let text = kept.as_str().or_else(|| kept["text"].as_str())?;
        Some(Self {
            text: text.to_owned(),
            written_ms: kept["written_ms"].as_i64().unwrap_or(0),
        })
    }
}

const MAX_UNCONFIRMED: usize = 32;

pub(crate) struct AttachState {
    pub(crate) project_root: PathBuf,
    pub(crate) data_dir: Option<PathBuf>,
    pub(crate) preferred_run_id: Option<String>,
    pub(crate) effort: Option<dingo_core::config::EffortLevel>,
    pub(crate) default_provider: ProviderId,
    pub(crate) provider_override: Option<ProviderId>,
    pub(crate) role_models: HashMap<String, (Option<ProviderId>, Option<String>)>,
    pub(crate) slash_selected_idx: usize,
    pub(crate) slash_dismissed: bool,
    /// `Ctrl+N` draft: the next plain message starts a new session instead of following one.
    pub(crate) new_session_draft: bool,
    /// Preserved `(run_id, prompt, message_id)` for retrying a failed follow-up with the same receipt id.
    pub(crate) pending_follow_id: Option<(String, String, String)>,
    /// Set by `Start`/`Spawn`/`RunGoal` when the daemon write fails so the caller can put the
    /// typed prompt back into the composer instead of losing it.
    pub(crate) prompt_send_failed: bool,
    /// Text marked with the mouse.
    pub(crate) selection: Option<Selection>,
    /// Where the last frame drew text that can be selected.
    pub(crate) text_area: Option<TextArea>,
    /// The rows of the last frame.
    pub(crate) last_screen: Vec<String>,
    /// When and where the button last went down.
    pub(crate) last_press: Option<(Instant, (u16, u16))>,
    pub(crate) quota_snapshot: Option<QuotaSnapshot>,
    pub(crate) quota_display_pending: bool,
    pub(crate) all_runs: Vec<RunRecord>,
    pub(crate) show_all_projects: bool,
    pub(crate) runs: Vec<RunRecord>,
    pub(crate) active_run_ids: HashSet<String>,
    pub(crate) selected_idx: usize,
    pub(crate) has_initial_snapshot: bool,
    pub(crate) loaded_runs: HashSet<String>,
    pub(crate) buffers: HashMap<String, Vec<ChatEntry>>,
    pub(crate) draft_entries: Vec<ChatEntry>,
    pub(crate) skills: Vec<dingo_core::skills::SkillSummary>,
    /// Files of the project, read when the person types `@`.
    pub(crate) project_files: Option<Vec<String>>,
    /// Least-recently-used order of run buffers (most recent last).
    pub(crate) buffer_lru: Vec<String>,
    pub(crate) diffs: HashMap<String, String>,
    pub(crate) todos_by_run: HashMap<String, Vec<dingo_core::store::TodoItem>>,
    pub(crate) screen: Screen,
    pub(crate) page: Option<Page>,
    /// Where pages receive what they asked for in the background.
    pub(crate) page_link: (mpsc::Sender<Loaded>, mpsc::Receiver<Loaded>),
    /// Bot for the next new session: its id and name.
    pub(crate) draft_bot: Option<(String, String)>,
    /// Cursor in the list of the open screen.
    pub(crate) list_sel: usize,
    /// First visible row of that list.
    pub(crate) list_top: usize,
    /// File shown on the Changes screen, and its scroll offset.
    pub(crate) change_file: usize,
    pub(crate) change_scroll: usize,
    /// The steps between two answers are listed one by one.
    pub(crate) show_steps: bool,
    /// This window asked for a new session that the daemon has not announced yet.
    pub(crate) awaiting_start: bool,
    /// The next message asks for a plan and forbids changes.
    pub(crate) plan_first: bool,
    /// Messages waiting for the running turn of their session to end.
    pub(crate) queued: HashMap<String, VecDeque<Waiting>>,
    /// When the turn that runs now was started, as far as this window saw it.
    pub(crate) turn_started: HashMap<String, Instant>,
    /// Ctrl+C was pressed once with nothing to stop.
    pub(crate) quit_armed: Option<Instant>,
    pub(crate) last_activity: HashMap<String, String>,
    /// Latest checklist/steps line per run (`update_steps` / `todo_write`).
    pub(crate) live_steps: HashMap<String, String>,
    /// Latest tool-call summary per run (`read: server.rs`).
    pub(crate) live_tool: HashMap<String, String>,
    pub(crate) question: Option<Question>,
    /// Chosen answer of [`Self::question`].
    pub(crate) question_pick: usize,
    /// Chosen answer of the open approval: 0 allows, 1 denies.
    pub(crate) approval_pick: usize,
    pub(crate) approval_since: Option<Instant>,
    /// The request those two belong to.
    pub(crate) approval_shown: Option<String>,
    /// First line of a long request on screen, the lines below it, and how many fit.
    pub(crate) approval_scroll: usize,
    pub(crate) approval_rest: usize,
    pub(crate) approval_page: usize,
    /// The command or message that is being carried out, as it stood in the message box.
    pub(crate) typed: Option<String>,
    /// The texts that the daemon can still refuse, oldest first.
    pub(crate) unconfirmed: VecDeque<Unconfirmed>,
    /// `/login` Connections overlay (adapter status + API keys); `None` when closed.
    pub(crate) login: Option<LoginState>,
    pub(crate) pending_approvals: ApprovalQueue,
    pub(crate) questions: Questions,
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
    /// What the person typed on the Sessions screen.
    pub(crate) session_query: TextInput,
    /// Run ids matched by event text (FTS5) for [`Self::session_fts_query`].
    pub(crate) session_event_hits: HashSet<String>,
    /// Query string the current `session_event_hits` were computed for; `None` means never synced.
    pub(crate) session_fts_query: Option<String>,
    /// Inner width of the message box from the last draw; keys use it for wrapped-line moves.
    pub(crate) last_input_width: u16,
    /// Screen rows of the open list: `(y, entry)`, for the mouse.
    pub(crate) last_rows: Vec<(u16, usize)>,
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
    /// Set whenever observable state changes; drives redraw-on-demand.
    pub(crate) dirty: bool,
    /// Monotonic counter bumped whenever any run transcript buffer changes.
    pub(crate) transcript_version: u64,
    /// Cached rendered lines for the currently visible transcript.
    pub(crate) render_cache: Option<RenderCache>,
}

impl AttachState {
    pub(crate) fn new(project_root: PathBuf, default_provider: ProviderId) -> Self {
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
            default_provider,
            provider_override: None,
            role_models: HashMap::new(),
            slash_selected_idx: 0,
            slash_dismissed: false,
            new_session_draft: false,
            pending_follow_id: None,
            prompt_send_failed: false,
            selection: None,
            text_area: None,
            last_screen: Vec::new(),
            last_press: None,
            quota_snapshot: None,
            quota_display_pending: false,
            all_runs: Vec::new(),
            show_all_projects: false,
            runs: Vec::new(),
            active_run_ids: HashSet::new(),
            selected_idx: 0,
            has_initial_snapshot: false,
            loaded_runs: HashSet::new(),
            buffers: HashMap::new(),
            draft_entries: Vec::new(),
            skills,
            project_files: None,
            buffer_lru: Vec::new(),
            diffs: HashMap::new(),
            todos_by_run: HashMap::new(),
            screen: Screen::Chat,
            page: None,
            page_link: mpsc::channel(),
            draft_bot: None,
            list_sel: 0,
            list_top: 0,
            change_file: 0,
            change_scroll: 0,
            show_steps: false,
            awaiting_start: false,
            plan_first: false,
            queued: HashMap::new(),
            turn_started: HashMap::new(),
            quit_armed: None,
            last_activity: HashMap::new(),
            live_steps: HashMap::new(),
            live_tool: HashMap::new(),
            question: None,
            question_pick: 0,
            approval_pick: 0,
            approval_since: None,
            approval_shown: None,
            approval_scroll: 0,
            approval_rest: 0,
            approval_page: 0,
            typed: None,
            unconfirmed: VecDeque::new(),
            login: None,
            pending_approvals: ApprovalQueue::new(),
            questions: Questions::default(),
            permission_mode: PermissionMode::default(),
            input_buf: TextInput::new(),
            session_drafts: HashMap::new(),
            draft_key: None,
            last_stashed_draft: None,
            session_query: TextInput::new(),
            session_event_hits: HashSet::new(),
            session_fts_query: None,
            last_input_width: 80,
            last_rows: Vec::new(),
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
        self.send_with_id(writer, req, None)
    }

    /// Sends a request with `text` of the user for `run_id`, or for a new session. If the daemon
    /// refuses this request, the text comes back.
    pub(crate) fn send_text(
        &mut self,
        writer: &mut LocalStream,
        req: &ClientRequest,
        run_id: Option<&str>,
        text: &str,
    ) -> bool {
        let req_id = crate::new_uuid_v4();
        if !self.send_with_id(writer, req, Some(req_id.clone())) {
            return false;
        }
        let run_id = run_id.map(str::to_owned);
        let (box_of, typed) = match &self.typed {
            Some(typed) => (self.draft_key_current(), typed.clone()),
            None => (run_id.clone(), strip_directives(text).0),
        };
        self.unconfirmed.push_back(Unconfirmed {
            req_id,
            run_id,
            message: Waiting {
                text: text.to_owned(),
                written_ms: match req {
                    ClientRequest::FollowOnce {
                        written_ms: Some(ms),
                        ..
                    } => *ms,
                    _ => dingo_core::store::now_ms(),
                },
            },
            box_of,
            typed,
        });
        // The daemon does not confirm a message for an ordinary session.
        if self.unconfirmed.len() > MAX_UNCONFIRMED {
            self.unconfirmed.pop_front();
        }
        true
    }

    fn send_with_id(
        &mut self,
        writer: &mut LocalStream,
        req: &ClientRequest,
        req_id: Option<String>,
    ) -> bool {
        match send_request_checked(writer, req, req_id) {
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

    /// Renders the conversation of `run_id` again when something it depends on has changed.
    pub(crate) fn ensure_chat_cache(&mut self, run_id: Option<&str>, width: usize) {
        let Some(id) = run_id else {
            self.render_cache = None;
            return;
        };
        let (version, show_steps, colors) =
            (self.transcript_version, self.show_steps, theme::colors());
        let fresh = self.render_cache.as_ref().is_some_and(|cache| {
            cache.run_id == id
                && cache.version == version
                && cache.width == width
                && cache.show_steps == show_steps
                && cache.colors == colors
        });
        if fresh {
            return;
        }
        let lane = self
            .run(id)
            .map_or(Ink::Accent, |run| theme::role_ink(&run.role_name));
        let trail = render_trail(&TrailInput {
            entries: self.buffers.get(id).map(Vec::as_slice).unwrap_or(&[]),
            agents: &|agent| self.agent_lines(agent),
            lane,
            width,
            show_steps,
        });
        self.render_cache = Some(RenderCache {
            run_id: id.to_owned(),
            version,
            width,
            show_steps,
            colors,
            lines: trail.lines,
            wrapped: trail.wrapped,
        });
    }

    pub(crate) fn run(&self, run_id: &str) -> Option<&RunRecord> {
        self.all_runs
            .iter()
            .chain(self.runs.iter())
            .find(|run| run.id == run_id)
    }

    /// `run_id` as an agent, followed by the agents it started itself.
    pub(crate) fn agent_lines(&self, run_id: &str) -> Vec<AgentLine> {
        fn visit(state: &AttachState, run_id: &str, depth: usize, out: &mut Vec<AgentLine>) {
            let Some(run) = state.run(run_id) else {
                return;
            };
            if depth > 8 || out.iter().any(|line| line.run_id == run_id) {
                return;
            }
            let (note, tone) = state.run_note(run);
            out.push(AgentLine {
                run_id: run.id.clone(),
                depth,
                name: run.display_name(),
                role: run.role_name.clone(),
                task: strip_directives(&run.prompt).0,
                note,
                tone,
                running: state.active_run_ids.contains(run_id),
            });
            for child in state.children_of(run_id) {
                visit(state, &child, depth + 1, out);
            }
        }
        let mut out = Vec::new();
        visit(self, run_id, 1, &mut out);
        out
    }

    /// Ids of the runs that `run_id` started, oldest first.
    pub(crate) fn children_of(&self, run_id: &str) -> Vec<String> {
        let mut children: Vec<&RunRecord> = self
            .all_runs
            .iter()
            .filter(|run| run.parent_run_id.as_deref() == Some(run_id) && run.id != run_id)
            .collect();
        children.sort_by_key(|run| run.created_at_ms);
        children.into_iter().map(|run| run.id.clone()).collect()
    }

    /// How a run stands, in words for its row in a list.
    pub(crate) fn run_note(&self, run: &RunRecord) -> (String, Ink) {
        if self.waits_for_answer(&run.id) {
            return ("waits for your answer".to_owned(), Ink::Wait);
        }
        if self.active_run_ids.contains(&run.id) {
            let doing = self.live_tool.get(&run.id).cloned();
            return (
                doing.map_or_else(|| "working".to_owned(), |d| truncate(&d, 28)),
                Ink::Accent,
            );
        }
        match run.status {
            RunStatus::ReadyForMerge => ("ready to merge".to_owned(), Ink::Good),
            RunStatus::Completed => ("done".to_owned(), Ink::Good),
            RunStatus::Failed => ("stopped by a problem".to_owned(), Ink::Bad),
            RunStatus::Cancelled => ("stopped".to_owned(), Ink::Mute),
            RunStatus::Waiting => {
                // 2026-12-27T15:00:00+03:00
                let until = run.waits_until_ms.map(dingo_core::clock::iso8601_at);
                let until = until.map(|at| format!("waits until {}", at[5..16].replace('T', " ")));
                (until.unwrap_or_else(|| "waits".to_owned()), Ink::Wait)
            }
            _ => ("waiting to start".to_owned(), Ink::Mute),
        }
    }

    /// The name of a session: the one the person gave it, or its first message.
    pub(crate) fn run_title(&self, run: &RunRecord) -> String {
        if !run.has_generated_name() {
            return run.display_name();
        }
        let text = strip_directives(&run.prompt).0;
        let line = text.lines().find(|line| !line.trim().is_empty());
        line.map_or_else(|| run.display_name(), |line| line.trim().to_owned())
    }

    /// Opens another screen with its list at the top.
    pub(crate) fn open_screen(&mut self, screen: Screen) {
        self.screen = screen;
        self.selection = None;
        self.list_sel = 0;
        self.list_top = 0;
        self.dirty = true;
    }

    /// The list over the message box follows the text again.
    pub(crate) fn reset_suggestions(&mut self) {
        self.slash_selected_idx = 0;
        self.slash_dismissed = false;
    }

    /// Commands, skills or files that continue what stands in the message box.
    pub(crate) fn open_suggestions(&mut self) -> Vec<SlashSuggestion> {
        if self.slash_dismissed || self.login.is_some() || self.question.is_some() {
            return Vec::new();
        }
        let input = self.input_buf.as_str();
        let Some(query) = file_query(input) else {
            self.project_files = None;
            return compute_input_suggestions(input, self.quota_snapshot.as_ref(), &self.skills);
        };
        let files = self
            .project_files
            .get_or_insert_with(|| list_project_files(&self.project_root));
        suggest_files(input, query, files)
    }

    /// Whether the open approval already takes an answer.
    pub(crate) fn approval_is_live(&self) -> bool {
        self.approval_since
            .map_or(true, |since| since.elapsed() >= APPROVAL_GUARD)
    }

    /// Keeps `text` until the running turn of `run_id` ends.
    pub(crate) fn queue_message(&mut self, run_id: &str, text: String) {
        self.queued
            .entry(run_id.to_owned())
            .or_default()
            .push_back(Waiting::now(text));
        self.persist_queue();
    }

    /// Takes the newest waiting message of the open session back into the message box.
    pub(crate) fn unqueue_message(&mut self) -> Option<String> {
        let run_id = self.selected_run_id()?;
        let text = self.queued.get_mut(&run_id)?.pop_back()?.text;
        self.queued.retain(|_, waiting| !waiting.is_empty());
        self.persist_queue();
        Some(text)
    }

    fn persist_queue(&self) {
        if let Some(ref data_dir) = self.data_dir {
            let kept: HashMap<&String, Vec<_>> = self
                .queued
                .iter()
                .filter(|(run_id, _)| self.may_be_kept(run_id))
                .map(|(run_id, waiting)| (run_id, waiting.iter().map(Waiting::kept).collect()))
                .collect();
            theme::update_ui_state(data_dir, QUEUE_KEY, serde_json::json!(kept));
        }
    }

    /// Sends the oldest waiting message of `run_id`, if the session is free.
    pub(crate) fn send_next_queued(&mut self, run_id: &str, writer: &mut LocalStream) {
        if self.active_run_ids.contains(run_id) {
            return;
        }
        let Some(message) = self.queued.get_mut(run_id).and_then(VecDeque::pop_front) else {
            return;
        };
        if !send_follow(self, run_id, &message, writer) {
            self.queued
                .entry(run_id.to_owned())
                .or_default()
                .push_front(message);
        }
        self.queued.retain(|_, waiting| !waiting.is_empty());
        self.persist_queue();
    }

    /// Gives a text back that the daemon did not take. A message for a session that is at work
    /// waits in front of the others. One that a private session refused goes into the message box:
    /// the queue would send it again and again.
    fn take_back(&mut self, sent: Unconfirmed, error: &str) {
        let is_busy = error.contains("already active") || error.contains("cannot be continued");
        let not_sent = error.starts_with(private_chat::NOT_SENT);
        let waits_for = sent.run_id.as_ref().filter(|_| is_busy && !not_sent);
        if !not_sent && waits_for.is_none() {
            return;
        }
        if let Some(entries) = sent.run_id.as_ref().and_then(|id| self.buffers.get_mut(id)) {
            let shown = ChatEntry::User(sent.message.text.clone());
            if let Some(idx) = entries.iter().rposition(|entry| *entry == shown) {
                entries.remove(idx);
            }
        }
        if let Some(run_id) = waits_for {
            let waiting = self.queued.entry(run_id.clone()).or_default();
            waiting.push_front(sent.message);
            self.persist_queue();
            return;
        }
        let mut draft = TextInput::new();
        draft.set_text(&sent.typed);
        if self.draft_key_current() != sent.box_of {
            self.session_drafts.entry(sent.box_of).or_insert(draft);
        } else if self.input_buf.is_empty() {
            self.input_buf = draft;
        } else {
            self.input_buf.insert_str(&format!("\n{}", sent.typed));
        }
    }

    /// Whether what the user writes for `run_id`, or for a new session, may lie on the disk as it
    /// was typed.
    fn may_be_kept(&self, run_id: &str) -> bool {
        let Some(data_dir) = &self.data_dir else {
            return true;
        };
        // Every box can start something in the folder of this window.
        if is_private(data_dir, &self.project_root) {
            return false;
        }
        if run_id.is_empty() {
            return true;
        }
        if let Some(run) = self.all_runs.iter().find(|run| run.id == run_id) {
            return !is_private(data_dir, &run.project_root);
        }
        // Older than the list.
        let run = crate::open_store(data_dir).and_then(|store| {
            let run = store.get_run(run_id);
            run.map_err(|err| err.to_string())
        });
        run.is_ok_and(|run| run.map_or(true, |run| !is_private(data_dir, &run.project_root)))
    }

    /// Fills the message box with a command. A draft that stood there can be brought back.
    pub(crate) fn write_command(&mut self, command: &str) {
        let draft = self.input_buf.take();
        if !draft.trim().is_empty() {
            self.record_prompt_history(&draft);
            self.banner = Some("Your draft is kept. Clear the box and press ↑.".to_owned());
        }
        self.input_buf.set_text(command);
        self.reset_suggestions();
        self.open_screen(Screen::Chat);
    }

    /// Keeps every draft for the next start.
    pub(crate) fn persist_drafts(&mut self) {
        self.bind_draft_key();
        let mut drafts: HashMap<String, &str> = self
            .session_drafts
            .iter()
            .map(|(key, input)| (key.clone().unwrap_or_default(), input.as_str()))
            .collect();
        let open = self.draft_key.clone().unwrap_or_default();
        drafts.insert(open, self.input_buf.as_str());
        // An API key must never reach the disk in plain text.
        drafts.retain(|_, text| !text.trim().is_empty() && !contains_secret_command(text));
        drafts.retain(|run_id, _| self.may_be_kept(run_id));
        if let Some(ref data_dir) = self.data_dir {
            theme::update_ui_state(data_dir, DRAFTS_KEY, serde_json::json!(drafts));
        }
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
            self.set_banner("Your draft stays with its session");
        } else {
            self.banner = None;
            self.banner_seen = None;
            self.banner_set_at = None;
        }
        self.new_session_draft = true;
        self.draft_bot = None;
        self.open_screen(Screen::Chat);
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
        let (provider, model) = self
            .role_models
            .get("alpha")
            .cloned()
            .unwrap_or((None, None));
        let provider = provider.unwrap_or(self.default_provider);
        match model {
            Some(model) => format!("{provider}/{model}"),
            None => provider.to_string(),
        }
    }

    /// Attaches `data_dir` for persistent prompt history (`prompt-history.jsonl`),
    /// last-selected session restoration (`ui-state.json`), and the trust approvals that
    /// decide the project's permission mode.
    pub(crate) fn with_data_dir(mut self, data_dir: PathBuf) -> Self {
        self.permission_mode = load_permission_policy(&self.project_root, &data_dir).mode;
        self.prompt_history = load_prompt_history(&data_dir);
        self.preferred_run_id = load_last_selected_run(&data_dir, &self.project_root);
        self.queued = theme::read_ui_state(&data_dir)
            .get(QUEUE_KEY)
            .and_then(serde_json::Value::as_object)
            .into_iter()
            .flatten()
            .map(|(run_id, kept)| {
                let kept = kept.as_array().into_iter().flatten();
                (run_id.clone(), kept.filter_map(Waiting::read).collect())
            })
            .collect();
        let drafts: HashMap<String, String> = theme::read_ui_state(&data_dir)
            .get(DRAFTS_KEY)
            .and_then(|value| serde_json::from_value(value.clone()).ok())
            .unwrap_or_default();
        for (key, text) in drafts {
            let mut input = TextInput::new();
            input.set_text(text);
            self.session_drafts
                .insert(Some(key).filter(|key| !key.is_empty()), input);
        }
        if let Some(theme) = theme::load_theme(&data_dir) {
            theme::set_current(theme);
        }
        self.data_dir = Some(data_dir);
        self
    }

    /// Remembers what the user wrote for the open session.
    pub(crate) fn record_prompt_history(&mut self, prompt: &str) {
        let is_kept = self.may_be_kept(&self.draft_key_current().unwrap_or_default());
        self.remember_prompt(prompt, is_kept);
    }

    /// Remembers a note for a question that is gone, and with it the session it was for.
    pub(crate) fn remember_note(&mut self, note: &str) {
        let is_kept = self.all_runs.iter().all(|run| self.may_be_kept(&run.id));
        self.remember_prompt(note, is_kept);
    }

    /// Only the memory of this window has it, unless it `is_kept`.
    fn remember_prompt(&mut self, prompt: &str, is_kept: bool) {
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
            if let Some(data_dir) = self.data_dir.as_ref().filter(|_| is_kept) {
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
                self.send_or_warn(
                    writer,
                    &ClientRequest::GetTodos {
                        run_id: run_id.clone(),
                    },
                );
                if self
                    .run(&run_id)
                    .is_some_and(|run| run.status == RunStatus::ReadyForMerge)
                {
                    self.send_or_warn(writer, &ClientRequest::GetDiff { run_id });
                }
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
        self.sync_draft_key();
        self.ensure_selected_loaded(writer);
    }

    /// Drops the event-text hit cache when a Sessions filter is active, so events persisted by a
    /// run that just finished become searchable without retyping the query. Called once per
    /// terminal transition, never per event.
    fn refresh_session_search_after_run_change(&mut self) {
        if self.session_query.is_empty() {
            return;
        }
        self.session_fts_query = None;
        sync_session_search(self);
    }

    pub(crate) fn toggle_all_projects(&mut self, writer: &mut LocalStream) {
        self.show_all_projects = !self.show_all_projects;
        self.rebuild_visible_runs(writer);
        self.list_sel = 0;
        self.list_top = 0;
    }

    /// Takes what the daemon says. `req_id` is the request of this window that it answers.
    pub(crate) fn apply_reply(
        &mut self,
        req_id: Option<&str>,
        msg: ServerMessage,
        writer: &mut LocalStream,
    ) {
        let sent = self
            .unconfirmed
            .iter()
            .position(|sent| Some(sent.req_id.as_str()) == req_id)
            .and_then(|at| self.unconfirmed.remove(at));
        if let (Some(sent), ServerMessage::Error { message }) = (sent, &msg) {
            self.take_back(sent, message);
        }
        self.apply_server_message(msg, writer);
    }

    pub(crate) fn apply_server_message(&mut self, msg: ServerMessage, writer: &mut LocalStream) {
        match msg {
            ServerMessage::SessionToolResult { .. }
            | ServerMessage::Pong
            | ServerMessage::Version { .. }
            | ServerMessage::Started { .. }
            | ServerMessage::CompactThresholdChanged { .. } => {}
            ServerMessage::TextAccepted { left } => {
                if let Some(notice) = private_chat::about_left(Some(left)) {
                    self.set_banner(notice);
                }
            }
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
                let entries = self.buffers.entry(run_id).or_default();
                entries.push(ChatEntry::AgentText {
                    role: "system".to_owned(),
                    text: if commits.trim().is_empty() {
                        "This session has no commits yet.".to_owned()
                    } else {
                        commits
                    },
                });
                self.auto_scroll = true;
            }
            ServerMessage::Snapshot {
                runs,
                active_run_ids,
            } => {
                self.active_run_ids = active_run_ids.into_iter().collect();
                if runs.len() <= BROADCAST_LIMIT && self.all_runs.len() > runs.len() {
                    // The short list the daemon sends after each turn. It only updates.
                    for run in runs {
                        match self.all_runs.iter_mut().find(|known| known.id == run.id) {
                            Some(known) => *known = run,
                            None => self.all_runs.push(run),
                        }
                    }
                    self.all_runs
                        .sort_by_key(|run| std::cmp::Reverse(run.created_at_ms));
                } else {
                    self.all_runs = runs;
                }
                self.rebuild_visible_runs(writer);
                self.has_initial_snapshot = true;
                let idle: Vec<String> = self
                    .queued
                    .keys()
                    .filter(|id| !self.active_run_ids.contains(*id) && self.run(id).is_some())
                    .cloned()
                    .collect();
                for run_id in idle {
                    self.send_next_queued(&run_id, writer);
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
                let mut agents = self.children_of(&run_id).into_iter().peekable();
                for StoredEvent {
                    role,
                    event,
                    created_at_ms,
                    ..
                } in events
                {
                    while let Some(agent) = agents.next_if(|id| {
                        self.run(id)
                            .is_some_and(|run| run.created_at_ms <= created_at_ms)
                    }) {
                        entries.push(ChatEntry::Agent(agent));
                    }
                    push_agent_event(&mut entries, &role, &event);
                }
                entries.extend(agents.map(ChatEntry::Agent));
                for ver in verifications {
                    push_verification(&mut entries, &ver);
                }
                enforce_chat_cap(&mut entries);
                self.buffers.insert(run_id.clone(), entries);
                self.touch_buffer(&run_id);
            }
            ServerMessage::Diff { run_id, diff } => {
                self.diffs.insert(run_id, diff);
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
            }
            ServerMessage::RunCompleted { run } => {
                self.active_run_ids.remove(&run.id);
                self.pending_approvals.remove_run(&run.id);
                self.last_activity.remove(&run.id);
                self.live_steps.remove(&run.id);
                self.live_tool.remove(&run.id);
                self.turn_started.remove(&run.id);
                let run_id = run.id.clone();
                if self.selected_run_id().as_deref() != Some(run_id.as_str())
                    && run.parent_run_id.is_none()
                    && !is_room_turn(&run)
                {
                    let (note, _) = self.run_note(&run);
                    self.banner = Some(format!("{}: {note}", truncate(&self.run_title(&run), 40)));
                }
                if run.status == RunStatus::ReadyForMerge {
                    self.send_or_warn(
                        writer,
                        &ClientRequest::GetDiff {
                            run_id: run_id.clone(),
                        },
                    );
                }
                if let Some(slot) = self.all_runs.iter_mut().find(|r| r.id == run.id) {
                    *slot = run;
                } else {
                    self.all_runs.insert(0, run);
                }
                self.rebuild_visible_runs(writer);
                self.refresh_session_search_after_run_change();
                self.send_next_queued(&run_id, writer);
            }
            ServerMessage::Merged { run_id, message } => {
                self.banner = Some(format!("{message} ({})", short_id(&run_id)));
                self.diffs.remove(&run_id);
                self.send_or_warn(
                    writer,
                    &ClientRequest::Snapshot {
                        limit: Some(SESSION_LIMIT),
                    },
                );
            }
            ServerMessage::MergeQueuePreview { .. } => {}
            ServerMessage::MergeQueueCompleted { summary } => {
                self.banner = Some(summary);
                self.send_or_warn(
                    writer,
                    &ClientRequest::Snapshot {
                        limit: Some(SESSION_LIMIT),
                    },
                );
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
            // The snapshot that comes with it shows the chat as it is now.
            ServerMessage::ConversationChanged { .. } => {}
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
                self.send_or_warn(
                    writer,
                    &ClientRequest::Snapshot {
                        limit: Some(SESSION_LIMIT),
                    },
                );
            }
            ServerMessage::Cancelled { run_id } => {
                // The daemon answers dropped approvals with `false` internally but
                // broadcasts no `ApprovalResolved`, so drop this run's entries here.
                self.pending_approvals.remove_run(&run_id);
                let entries = self.buffers.entry(run_id.clone()).or_default();
                entries.push(info("You stopped the agent"));
                if self.selected_run_id().as_deref() == Some(run_id.as_str()) {
                    self.auto_scroll = true;
                }
            }
            ServerMessage::Deleted {
                run_id,
                name,
                stays,
            } => {
                self.all_runs.retain(|r| r.id != run_id);
                self.buffers.remove(&run_id);
                self.diffs.remove(&run_id);
                self.loaded_runs.remove(&run_id);
                self.active_run_ids.remove(&run_id);
                self.pending_approvals.remove_run(&run_id);
                self.session_drafts.remove(&Some(run_id.clone()));
                self.queued.remove(&run_id);
                self.persist_queue();
                if self.question.as_ref().and_then(Question::run_id) == Some(run_id.as_str()) {
                    self.question = None;
                }
                self.rebuild_visible_runs(writer);
                self.banner = Some(match stays {
                    Some(stays) => format!("Deleted session {name}. {stays}"),
                    None => format!("Deleted session {name}"),
                });
            }
            ServerMessage::ApprovalRequested { request } => {
                self.pending_approvals.push(request);
            }
            ServerMessage::ApprovalResolved {
                request_id,
                approved,
            } => {
                if self.pending_approvals.remove(&request_id) {
                    // Answered in another window.
                    self.banner = Some(if approved { "Allowed" } else { "Denied" }.to_owned());
                }
            }
            ServerMessage::PermissionModeChanged { mode } => {
                self.permission_mode = mode;
                self.banner = Some(format!("Permission mode set to {mode}"));
            }
            ServerMessage::RoleModelChanged {
                role,
                provider,
                model,
            } => {
                let role_key = dingo_core::role_id_for_name(&role).to_ascii_lowercase();
                self.role_models
                    .insert(role_key.clone(), (provider, model.clone()));
                if role_key == "alpha" {
                    if let Some(w) = provider {
                        self.default_provider = w;
                        self.provider_override = None;
                    }
                }
                let w = provider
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
                self.todos_by_run.insert(run_id, items);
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
                self.awaiting_start = false;
                self.set_banner(format!("Error: {message}"));
                self.push_error_entry(&message);
            }
        }

        self.questions.stale = true;
        self.approval_changed();
        self.transcript_version = self.transcript_version.wrapping_add(1);
        self.enforce_buffers();
        if let Some(selected_id) = self.selected_run_id() {
            self.touch_buffer(&selected_id);
        }
        self.dirty = true;
    }

    /// Starts over when another request is on screen, whatever took the last one away: an
    /// answer here or elsewhere, a stopped session, another session, a new connection. Enter
    /// then does nothing for a moment, so that it cannot answer a request nobody has read.
    pub(crate) fn approval_changed(&mut self) {
        let front = self.front_key();
        if front != self.approval_shown {
            self.approval_shown = front;
            self.approval_pick = 0;
            self.approval_scroll = 0;
            self.approval_since = Some(Instant::now());
        }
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
                provider,
                watchdog,
                prompt,
                name,
                ..
            } => {
                self.active_run_ids.insert(run_id.to_owned());
                self.loaded_runs.insert(run_id.to_owned());
                self.turn_started.insert(run_id.to_owned(), Instant::now());
                if let Some(parent) = parent_run_id {
                    let entries = self.buffers.entry(parent.clone()).or_default();
                    let agent = ChatEntry::Agent(run_id.to_owned());
                    if !entries.contains(&agent) {
                        entries.push(agent);
                    }
                }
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
                        provider: *provider,
                        watchdog: *watchdog,
                        status: RunStatus::Running,
                        merge_policy: dingo_core::workspace::MergePolicy::ManualApproval,
                        input_tokens: 0,
                        output_tokens: 0,
                        cache_read_tokens: 0,
                        cache_write_tokens: 0,
                        session_id: None,
                        compacted_context: None,
                        context_used: None,
                        end: None,
                        waits_until_ms: None,
                        created_at_ms: dingo_core::store::now_ms(),
                        updated_at_ms: dingo_core::store::now_ms(),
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
                        let mine =
                            parent_run_id.is_none() && std::mem::take(&mut self.awaiting_start);
                        if had_selection && !mine {
                            // Agents, routines and other windows start sessions too. They must
                            // not take the person away from what is open.
                            self.selected_idx =
                                self.selected_idx.saturating_add(1).min(self.runs.len() - 1);
                        } else {
                            self.selected_idx = 0;
                        }
                    }
                    self.sync_draft_key();
                } else {
                    if let Some(run) = self.all_runs.iter_mut().find(|r| r.id == run_id) {
                        run.provider = *provider;
                        run.watchdog = *watchdog;
                        run.status = RunStatus::Running;
                    }
                    if let Some(run) = self.runs.iter_mut().find(|r| r.id == run_id) {
                        run.provider = *provider;
                        run.watchdog = *watchdog;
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
                        .insert(run_id.to_owned(), step_label(name, input));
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
    let map = theme::read_ui_state(data_dir);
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
    theme::update_ui_state(data_dir, &key, serde_json::Value::String(run_id.to_owned()));
}
