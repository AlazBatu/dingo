use super::*;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TreeRow {
    pub run_idx: usize,
    pub depth: usize,
}

/// Orders runs into a depth-first parent-to-child tree without losing orphan runs or looping on cycles.
pub fn build_session_tree(runs: &[RunRecord]) -> Vec<TreeRow> {
    const MAX_TREE_DEPTH: usize = 16;

    let id_set: HashSet<&str> = runs.iter().map(|r| r.id.as_str()).collect();
    let mut visited = vec![false; runs.len()];
    let mut out = Vec::with_capacity(runs.len());

    fn push_subtree(
        idx: usize,
        depth: usize,
        runs: &[RunRecord],
        visited: &mut [bool],
        out: &mut Vec<TreeRow>,
    ) {
        if visited[idx] || depth > MAX_TREE_DEPTH {
            return;
        }
        visited[idx] = true;
        out.push(TreeRow {
            run_idx: idx,
            depth,
        });
        let parent_id = runs[idx].id.as_str();
        for (child_idx, child) in runs.iter().enumerate() {
            if !visited[child_idx] && child.parent_run_id.as_deref() == Some(parent_id) {
                push_subtree(child_idx, depth + 1, runs, visited, out);
            }
        }
    }

    for (idx, run) in runs.iter().enumerate() {
        let has_present_parent = run
            .parent_run_id
            .as_deref()
            .is_some_and(|pid| pid != run.id && id_set.contains(pid));
        if !has_present_parent && !visited[idx] {
            push_subtree(idx, 0, runs, &mut visited, &mut out);
        }
    }

    for idx in 0..runs.len() {
        if !visited[idx] {
            push_subtree(idx, 0, runs, &mut visited, &mut out);
        }
    }

    out
}

/// One visible row of the Sessions list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionRow {
    /// Non-selectable project heading shown when several projects are listed.
    Header {
        /// Project root this heading groups (click/press to fold it).
        root: PathBuf,
        label: String,
        runs: usize,
        /// All runs of this project are hidden behind the heading (`p` toggles it).
        collapsed: bool,
    },
    Run(RunRow),
}

/// A selectable session row with its collapse state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunRow {
    pub run_idx: usize,
    pub depth: usize,
    /// The run has child subagents (visible or hidden).
    pub has_children: bool,
    /// Children exist but are currently hidden.
    pub collapsed: bool,
    /// Run indices of the descendants hidden by this row's collapse.
    pub hidden: Vec<usize>,
}

pub(crate) fn project_label(root: &Path) -> String {
    let home = std::env::var("HOME").ok();
    super::text::tilde_path(&root.display().to_string(), home.as_deref())
}

/// Builds the visible Sessions rows: parent/child tree with collapsible subtrees and, when
/// more than one project is present, project groups with headings.
///
/// A run with children is collapsed unless its id is in `expanded`; ancestors of
/// `selected_idx` are always shown so the selection never disappears. Groups keep the
/// order of their most recent run, except that `current_root`'s group comes first.
#[cfg(test)]
pub fn build_session_rows(
    runs: &[RunRecord],
    expanded: &HashSet<String>,
    selected_idx: usize,
    current_root: &Path,
) -> Vec<SessionRow> {
    build_session_rows_filtered(
        runs,
        expanded,
        selected_idx,
        current_root,
        &HashSet::new(),
        "",
        &HashSet::new(),
    )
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
/// name, id, role, worker, status, branch, prompt or summary. An empty query matches everything.
pub fn run_matches_query(run: &RunRecord, query: &str) -> bool {
    let terms: Vec<String> = query.split_whitespace().map(str::to_lowercase).collect();
    if terms.is_empty() {
        return true;
    }
    let haystack = format!(
        "{} {} {} {} {} {} {} {}",
        run.display_name(),
        run.id,
        run.role_name,
        run.worker,
        run.status.as_str(),
        run.branch_name.as_deref().unwrap_or(""),
        run.prompt,
        run.summary.as_deref().unwrap_or(""),
    )
    .to_lowercase();
    terms.iter().all(|t| haystack.contains(t.as_str()))
}

/// Like [`build_session_rows`], but a non-empty `query` keeps only matching runs plus their
/// ancestors, and shows every kept branch open so a matching subagent is never hidden. A run
/// matches when every query term is in its own fields ([`run_matches_query`]) or when its id is
/// in `event_hits` (event text matched through FTS5).
///
/// Project groups listed in `collapsed_projects` keep their heading but hide every run, unless
/// a filter is active: search matches must stay visible even inside a collapsed group. Group
/// collapse only applies when headings are rendered (more than one project).
pub fn build_session_rows_filtered(
    runs: &[RunRecord],
    expanded: &HashSet<String>,
    selected_idx: usize,
    current_root: &Path,
    collapsed_projects: &HashSet<PathBuf>,
    query: &str,
    event_hits: &HashSet<String>,
) -> Vec<SessionRow> {
    let mut tree = build_session_tree(runs);
    let filtering = !query.trim().is_empty();
    if filtering {
        let id_to_idx: HashMap<&str, usize> = runs
            .iter()
            .enumerate()
            .map(|(i, r)| (r.id.as_str(), i))
            .collect();
        let mut keep: HashSet<usize> = HashSet::new();
        for (idx, run) in runs.iter().enumerate() {
            if !run_matches_query(run, query) && !event_hits.contains(&run.id) {
                continue;
            }
            let mut cursor = idx;
            while keep.insert(cursor) {
                match runs[cursor]
                    .parent_run_id
                    .as_deref()
                    .and_then(|pid| id_to_idx.get(pid).copied())
                {
                    Some(parent) => cursor = parent,
                    None => break,
                }
            }
        }
        tree.retain(|row| keep.contains(&row.run_idx));
    }

    let mut forced: HashSet<usize> = HashSet::new();
    let id_to_idx: HashMap<&str, usize> = runs
        .iter()
        .enumerate()
        .map(|(i, r)| (r.id.as_str(), i))
        .collect();
    let mut cursor = selected_idx;
    while let Some(parent) = runs
        .get(cursor)
        .and_then(|r| r.parent_run_id.as_deref())
        .and_then(|pid| id_to_idx.get(pid).copied())
    {
        if !forced.insert(parent) {
            break;
        }
        cursor = parent;
    }

    let mut rows: Vec<RunRow> = Vec::with_capacity(tree.len());
    let mut i = 0;
    while i < tree.len() {
        let row = tree[i];
        let mut end = i + 1;
        while end < tree.len() && tree[end].depth > row.depth {
            end += 1;
        }
        let has_children = end > i + 1;
        let collapsed = has_children
            && !filtering
            && !expanded.contains(&runs[row.run_idx].id)
            && !forced.contains(&row.run_idx);
        if collapsed {
            rows.push(RunRow {
                run_idx: row.run_idx,
                depth: row.depth,
                has_children,
                collapsed,
                hidden: tree[i + 1..end].iter().map(|r| r.run_idx).collect(),
            });
            i = end;
        } else {
            rows.push(RunRow {
                run_idx: row.run_idx,
                depth: row.depth,
                has_children,
                collapsed: false,
                hidden: Vec::new(),
            });
            i += 1;
        }
    }

    // Segment into root-led blocks (a block = root row plus following deeper rows).
    let mut blocks: Vec<Vec<RunRow>> = Vec::new();
    for row in rows {
        if row.depth == 0 || blocks.is_empty() {
            blocks.push(Vec::new());
        }
        if let Some(block) = blocks.last_mut() {
            block.push(row);
        }
    }

    let mut groups: Vec<(PathBuf, Vec<RunRow>, usize)> = Vec::new();
    for block in blocks {
        let root_idx = block[0].run_idx;
        let key = runs[root_idx].project_root.clone();
        let total = block.len() + block.iter().map(|r| r.hidden.len()).sum::<usize>();
        match groups.iter_mut().find(|(k, _, _)| *k == key) {
            Some((_, rows, count)) => {
                rows.extend(block);
                *count += total;
            }
            None => groups.push((key, block, total)),
        }
    }

    if groups.len() <= 1 {
        return groups
            .into_iter()
            .flat_map(|(_, rows, _)| rows)
            .map(SessionRow::Run)
            .collect();
    }

    let current_pos = groups
        .iter()
        .position(|(k, _, _)| runs_match_project(k, current_root));
    if let Some(pos) = current_pos {
        let current = groups.remove(pos);
        groups.insert(0, current);
    }

    let mut out = Vec::new();
    for (key, rows, count) in groups {
        let collapsed = !filtering
            && collapsed_projects
                .iter()
                .any(|root| runs_match_project(root, &key));
        out.push(SessionRow::Header {
            label: project_label(&key),
            runs: count,
            collapsed,
            root: key,
        });
        if !collapsed {
            out.extend(rows.into_iter().map(SessionRow::Run));
        }
    }
    out
}

/// Run indices of the selectable rows in display order.
pub fn selectable_run_order(rows: &[SessionRow]) -> Vec<usize> {
    rows.iter()
        .filter_map(|r| match r {
            SessionRow::Run(run) => Some(run.run_idx),
            SessionRow::Header { .. } => None,
        })
        .collect()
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

/// Renders a 2D live tree/flow map of the current root session and its child subagents.
pub fn render_subagent_graph(
    runs: &[RunRecord],
    active_run_ids: &HashSet<String>,
    last_activity: &HashMap<String, String>,
    root_idx: usize,
    descendants: &[(usize, usize)],
    selected_descendant: usize,
    mascot_frame: u32,
) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    let Some(root) = runs.get(root_idx) else {
        return lines;
    };

    let has_active_subagent = descendants
        .iter()
        .any(|&(idx, _)| active_run_ids.contains(&runs[idx].id));
    if has_active_subagent {
        lines.extend(render_peeking_pup_lines(mascot_frame));
        lines.push(Line::from(""));
    } else if !descendants.is_empty() {
        lines.extend(render_sleeping_pup_lines(mascot_frame));
        lines.push(Line::from(""));
    }

    let (root_icon, root_color) = status_icon_and_color(root, active_run_ids);
    let mut root_spans = vec![
        Span::styled(
            format!("[{root_icon} {} · {}]", root.display_name(), root.role_name),
            Style::default().fg(root_color).add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            format!(" ({})", root.worker),
            Style::default().fg(Color::DarkGray),
        ),
    ];
    if let Some(ref branch) = root.branch_name {
        root_spans.push(Span::styled(
            format!("  branch:{branch}"),
            Style::default().fg(theme::accent()),
        ));
    }
    lines.push(Line::from(root_spans));

    if descendants.is_empty() {
        lines.push(Line::from(""));
        lines.extend(render_sleeping_pup_lines(mascot_frame));
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(
            "  No subagents running — pup is napping.",
            Style::default().fg(Color::DarkGray),
        )));
        lines.push(Line::from(Span::styled(
            "  Use `/spawn <task>` or ask the orchestrator.",
            Style::default().fg(Color::DarkGray),
        )));
        return lines;
    }

    lines.push(Line::from(Span::styled(
        "  │",
        Style::default().fg(Color::DarkGray),
    )));

    for (pos, &(idx, depth)) in descendants.iter().enumerate() {
        let Some(child) = runs.get(idx) else {
            continue;
        };
        let is_last_at_depth = descendants
            .get(pos + 1)
            .map_or(true, |&(_, next_depth)| next_depth < depth);
        let branch_glyph = if is_last_at_depth {
            "└─ "
        } else {
            "├─ "
        };
        let pad = "   ".repeat(depth.saturating_sub(1));
        let is_selected = pos == selected_descendant;
        let marker = if is_selected { "▶ " } else { "  " };

        let (icon, icon_color) = status_icon_and_color(child, active_run_ids);
        let activity = if active_run_ids.contains(&child.id) {
            last_activity
                .get(&child.id)
                .map(|a| format!(" [{a}]"))
                .unwrap_or_else(|| " [running]".to_owned())
        } else {
            String::new()
        };

        let name_style = if is_selected {
            Style::default()
                .fg(Color::Black)
                .bg(theme::accent())
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default()
                .fg(Color::White)
                .add_modifier(Modifier::BOLD)
        };

        lines.push(Line::from(vec![
            Span::styled(
                format!("{marker}{pad}{branch_glyph}"),
                Style::default().fg(Color::DarkGray),
            ),
            Span::styled(format!("{icon} "), Style::default().fg(icon_color)),
            Span::styled(
                format!("{} · {}", child.display_name(), child.role_name),
                name_style,
            ),
            Span::styled(activity, Style::default().fg(Color::Yellow)),
        ]));
        let detail_indent = format!("{marker}{pad}│   ");
        lines.push(Line::from(Span::styled(
            format!("{detail_indent}{}", truncate(&child.prompt, 42)),
            Style::default().fg(Color::DarkGray),
        )));
    }

    lines.push(Line::from(""));
    lines.push(Line::from(Span::styled(
        "  Enter: open subagent chat  |  Esc: main chat",
        Style::default().fg(Color::DarkGray),
    )));
    lines
}
