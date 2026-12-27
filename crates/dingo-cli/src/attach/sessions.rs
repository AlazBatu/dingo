//! The Sessions screen: what waits for the person first, then what runs, then the rest.

use super::*;

/// Where a session stands, in the order of the list.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Group {
    Waiting,
    Working,
    Ready,
    Earlier,
}

impl Group {
    pub(crate) const fn title(self) -> &'static str {
        match self {
            Self::Waiting => "Waiting for you",
            Self::Working => "Working",
            Self::Ready => "Ready to merge",
            Self::Earlier => "Earlier",
        }
    }
}

/// A session with all agents that worked for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SessionItem {
    pub(crate) run_idx: usize,
    pub(crate) group: Group,
    pub(crate) agents: Vec<usize>,
}

/// What the cursor of the Sessions screen can stand on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ListEntry {
    Session(SessionItem),
    /// A command whose name or description matches the search.
    Command(SlashSuggestion),
}

/// The sessions of the list, in the order they are shown.
pub(crate) fn session_items(state: &AttachState) -> Vec<SessionItem> {
    let runs = &state.runs;
    let position: HashMap<&str, usize> = runs
        .iter()
        .enumerate()
        .map(|(idx, run)| (run.id.as_str(), idx))
        .collect();
    let mut members: HashMap<usize, Vec<usize>> = HashMap::new();
    let mut roots = Vec::new();
    for idx in 0..runs.len() {
        // Walk up to the session. The limit stops a damaged record that is its own ancestor.
        let mut root = idx;
        for _ in 0..16 {
            let parent = runs[root].parent_run_id.as_deref();
            match parent.and_then(|id| position.get(id)) {
                Some(&up) if up != root => root = up,
                _ => break,
            }
        }
        if root == idx {
            roots.push(idx);
        } else {
            members.entry(root).or_default().push(idx);
        }
    }
    let waiting: HashSet<&str> = state
        .pending_approvals
        .iter()
        .map(|request| request.run_id.as_str())
        .chain(state.open_questions())
        .collect();
    let query = state.session_query.as_str();
    let mut items: Vec<SessionItem> = roots
        .into_iter()
        .filter_map(|run_idx| {
            let mut agents = members.remove(&run_idx).unwrap_or_default();
            agents.sort_by_key(|&idx| runs[idx].created_at_ms);
            let all = || {
                std::iter::once(&run_idx)
                    .chain(&agents)
                    .map(|&idx| &runs[idx])
            };
            let wanted = all().any(|run| {
                run_matches_query(run, query) || state.session_event_hits.contains(&run.id)
            });
            // What a bot says in a room belongs to the Rooms page. A search still finds it.
            if !wanted || query.trim().is_empty() && is_room_turn(&runs[run_idx]) {
                return None;
            }
            let group = if all().any(|run| waiting.contains(run.id.as_str())) {
                Group::Waiting
            } else if all().any(|run| state.active_run_ids.contains(&run.id)) {
                Group::Working
            } else if runs[run_idx].status == RunStatus::ReadyForMerge {
                Group::Ready
            } else {
                Group::Earlier
            };
            Some(SessionItem {
                run_idx,
                group,
                agents,
            })
        })
        .collect();
    items.sort_by_key(|item| item.group);
    items
}

/// Whether a room started this run, not a person or a routine.
pub(crate) fn is_room_turn(run: &RunRecord) -> bool {
    matches!(run.trigger.as_deref(), Some("room" | "room_chat"))
}

pub(crate) fn list_entries(state: &AttachState) -> Vec<ListEntry> {
    let mut entries: Vec<ListEntry> = session_items(state)
        .into_iter()
        .map(ListEntry::Session)
        .collect();
    let query = state.session_query.trim().to_lowercase();
    if !query.is_empty() {
        let bare = query.trim_start_matches('/');
        entries.extend(
            all_commands()
                .filter(|command| {
                    command.label.contains(bare)
                        || command.description.to_lowercase().contains(bare)
                })
                .map(ListEntry::Command),
        );
    }
    entries
}

/// `now`, `4 min`, `2 h`, `3 days`.
pub(crate) fn short_age(then_ms: i64, now_ms: i64) -> String {
    let minutes = now_ms.saturating_sub(then_ms) / 60_000;
    match minutes {
        i64::MIN..=0 => "now".to_owned(),
        1..=59 => format!("{minutes} min"),
        60..=1439 => format!("{} h", minutes / 60),
        1440..=2879 => "1 day".to_owned(),
        _ => format!("{} days", minutes / 1440),
    }
}

/// Finds the sessions whose conversation contains the search text. The result is kept until
/// the text changes, so that drawing never reads the database.
pub(crate) fn sync_session_search(state: &mut AttachState) {
    let query = state.session_query.as_str().to_owned();
    if state.session_fts_query.as_deref() == Some(query.as_str()) {
        return;
    }
    state.session_event_hits = fts_session_hits(state.data_dir.as_deref(), &query);
    state.session_fts_query = Some(query);
}

/// Upper bound on event-text hits fetched for the Sessions filter. The store's `search_runs`
/// returns newest-first, so a pathological query never scans unbounded rows.
const SESSION_FTS_HIT_LIMIT: usize = 500;

/// Run ids whose serialized event payloads match `query` through `search_runs` (FTS5 with a
/// `LIKE` fallback). Empty queries, a missing `data_dir`, or store errors yield no hits so the
/// caller degrades silently to field-only matching.
pub fn fts_session_hits(data_dir: Option<&Path>, query: &str) -> HashSet<String> {
    let trimmed = query.trim();
    if trimmed.is_empty() {
        return HashSet::new();
    }
    let Some(data_dir) = data_dir else {
        return HashSet::new();
    };
    let Ok(store) = dingo_core::store::SqliteStore::open(&data_dir.join("state.db")) else {
        return HashSet::new();
    };
    store
        .search_runs(trimmed, SESSION_FTS_HIT_LIMIT)
        .map(|runs| runs.into_iter().map(|run| run.id).collect())
        .unwrap_or_default()
}

/// Whether `run` matches every whitespace-separated term of `query` (case-insensitive) in its
/// name, id, role, agent, status, branch, prompt or summary. An empty query matches everything.
pub fn run_matches_query(run: &RunRecord, query: &str) -> bool {
    let terms: Vec<String> = query.split_whitespace().map(str::to_lowercase).collect();
    if terms.is_empty() {
        return true;
    }
    let haystack = format!(
        "{} {} {} {} {} {} {} {} {}",
        run.display_name(),
        run.id,
        run.role_name,
        dingo_core::role_display_name(&run.role_name),
        run.provider,
        run.status.as_str(),
        run.branch_name.as_deref().unwrap_or(""),
        run.prompt,
        run.summary.as_deref().unwrap_or(""),
    )
    .to_lowercase();
    terms.iter().all(|t| haystack.contains(t.as_str()))
}

/// Resolves the root session index for `selected_idx` and returns `(root_idx, descendants_with_depth)`.
pub fn collect_root_and_descendants(
    runs: &[RunRecord],
    selected_idx: usize,
) -> Option<(usize, Vec<(usize, usize)>)> {
    if runs.is_empty() || selected_idx >= runs.len() {
        return None;
    }

    let id_to_idx: HashMap<&str, usize> = runs
        .iter()
        .enumerate()
        .map(|(i, r)| (r.id.as_str(), i))
        .collect();

    let mut root_idx = selected_idx;
    let mut visited_up = HashSet::new();
    while visited_up.insert(root_idx) {
        let Some(pid) = runs[root_idx].parent_run_id.as_deref() else {
            break;
        };
        let Some(&p_idx) = id_to_idx.get(pid) else {
            break;
        };
        if p_idx == root_idx {
            break;
        }
        root_idx = p_idx;
    }

    let mut visited_down = HashSet::new();
    visited_down.insert(root_idx);
    let mut descendants = Vec::new();

    fn push_children(
        parent_idx: usize,
        depth: usize,
        runs: &[RunRecord],
        visited: &mut HashSet<usize>,
        out: &mut Vec<(usize, usize)>,
    ) {
        if depth > 12 {
            return;
        }
        let parent_id = runs[parent_idx].id.as_str();
        for (idx, run) in runs.iter().enumerate() {
            if run.parent_run_id.as_deref() == Some(parent_id) && visited.insert(idx) {
                out.push((idx, depth));
                push_children(idx, depth + 1, runs, visited, out);
            }
        }
    }

    push_children(root_idx, 1, runs, &mut visited_down, &mut descendants);
    Some((root_idx, descendants))
}
