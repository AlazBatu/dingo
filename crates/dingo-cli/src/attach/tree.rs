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
    let home = crate::home_dir().and_then(|p| p.to_str().map(str::to_owned));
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
        "{} {} {} {} {} {} {} {} {}",
        run.display_name(),
        run.id,
        run.role_name,
        dingo_core::role_display_name(&run.role_name),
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

/// Minimum card box width before connector depth is collapsed on narrow panes.
const MIN_CARD_BOX_WIDTH: usize = 14;
/// Width of a tree connector cell (`├─ ` / `│  `).
const CONNECTOR_SEGMENT_WIDTH: usize = 3;
/// Width of the selection/root marker column (`▶ ` / `◆ `).
const CARD_MARKER_WIDTH: usize = 2;

/// Role-based accent color used for card borders and role tags.
pub fn role_accent(role: &str) -> Color {
    match dingo_core::role_id_for_name(role)
        .to_ascii_lowercase()
        .as_str()
    {
        "alpha" => theme::accent(),
        "scout" => Color::Cyan,
        "watchdog" => Color::Magenta,
        "hunter" => Color::LightBlue,
        "adviser" | "advisor" => Color::LightGreen,
        _ => Color::LightCyan,
    }
}

fn span_width(text: &str) -> usize {
    unicode_width::UnicodeWidthStr::width(text)
}

fn clip_with_ellipsis(text: &str, max_width: usize) -> String {
    use unicode_segmentation::UnicodeSegmentation;
    use unicode_width::UnicodeWidthStr;

    if UnicodeWidthStr::width(text) <= max_width {
        return text.to_owned();
    }
    if max_width == 0 {
        return String::new();
    }
    let budget = max_width.saturating_sub(1);
    let mut out = String::new();
    let mut used = 0usize;
    for grapheme in text.graphemes(true) {
        let width = UnicodeWidthStr::width(grapheme);
        if used + width > budget {
            break;
        }
        out.push_str(grapheme);
        used += width;
    }
    out.push('…');
    out
}

/// Hard-clamps every span of a line to `max_width` display columns with a trailing ellipsis.
fn clamp_line_width(line: Line<'static>, max_width: usize) -> Line<'static> {
    use unicode_segmentation::UnicodeSegmentation;
    use unicode_width::UnicodeWidthStr;

    let total: usize = line
        .spans
        .iter()
        .map(|span| UnicodeWidthStr::width(span.content.as_ref()))
        .sum();
    if total <= max_width {
        return line;
    }
    if max_width == 0 {
        return Line::from("");
    }
    let budget = max_width.saturating_sub(1);
    let mut used = 0usize;
    let mut spans = Vec::new();
    let mut clipped = false;
    for span in line.spans {
        if clipped {
            break;
        }
        let mut text = String::new();
        for grapheme in span.content.graphemes(true) {
            let width = UnicodeWidthStr::width(grapheme);
            if used + width > budget {
                clipped = true;
                break;
            }
            text.push_str(grapheme);
            used += width;
        }
        if !text.is_empty() {
            spans.push(Span::styled(text, span.style));
        }
    }
    spans.push(Span::styled(
        "…".to_owned(),
        Style::default().fg(Color::DarkGray),
    ));
    Line::from(spans)
}

fn card_edge(
    prefix: &[Span<'static>],
    left: char,
    horiz: char,
    right: char,
    box_width: usize,
    style: Style,
) -> Line<'static> {
    let fill = horiz.to_string().repeat(box_width.saturating_sub(2));
    let mut spans = prefix.to_vec();
    spans.push(Span::styled(format!("{left}{fill}{right}"), style));
    Line::from(spans)
}

/// Builds a `│ <content padded to inner_width> │` row inside a card.
fn card_row(
    prefix: &[Span<'static>],
    vertical: char,
    content: Vec<Span<'static>>,
    inner_width: usize,
    border_style: Style,
) -> Line<'static> {
    let mut spans = prefix.to_vec();
    spans.push(Span::styled(vertical.to_string(), border_style));
    spans.push(Span::styled(" ".to_owned(), border_style));

    let mut used = 0usize;
    for span in content {
        let remaining = inner_width.saturating_sub(used);
        if remaining == 0 {
            break;
        }
        let text = span.content.as_ref();
        let width = span_width(text);
        if width <= remaining {
            used += width;
            spans.push(span);
        } else {
            let clipped = clip_with_ellipsis(text, remaining);
            used += span_width(&clipped);
            if !clipped.is_empty() {
                spans.push(Span::styled(clipped, span.style));
            }
            break;
        }
    }
    if used < inner_width {
        spans.push(Span::styled(" ".repeat(inner_width - used), border_style));
    }
    spans.push(Span::styled(" ".to_owned(), border_style));
    spans.push(Span::styled(vertical.to_string(), border_style));
    Line::from(spans)
}

fn task_summary(run: &RunRecord) -> String {
    run.prompt
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| run.display_name())
}

fn agent_meta_line(
    run: &RunRecord,
    active_run_ids: &HashSet<String>,
    last_activity: &HashMap<String, String>,
    inner_width: usize,
) -> Vec<Span<'static>> {
    let indent = if inner_width > 4 { "  " } else { "" };
    let mut spans: Vec<Span<'static>> = Vec::new();
    if !indent.is_empty() {
        spans.push(Span::raw(indent.to_owned()));
    }

    if active_run_ids.contains(&run.id) {
        let activity = last_activity
            .get(&run.id)
            .map(|value| value.split_whitespace().collect::<Vec<_>>().join(" "))
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| "running".to_owned());
        spans.push(Span::styled(
            format!("[{activity}]"),
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        ));
        spans.push(Span::raw(" ".to_owned()));
    }

    let worker = run
        .routing
        .as_ref()
        .and_then(|r| r.worker)
        .unwrap_or(run.worker);
    let model = run
        .routing
        .as_ref()
        .and_then(|r| r.model.as_deref())
        .map(str::trim)
        .filter(|model| !model.is_empty());
    let worker_model = match model {
        Some(model) => format!("{worker}/{model}"),
        None => worker.to_string(),
    };
    spans.push(Span::styled(
        worker_model,
        Style::default().fg(Color::DarkGray),
    ));

    if let Some(branch) = run
        .branch_name
        .as_deref()
        .map(str::trim)
        .filter(|branch| !branch.is_empty())
    {
        spans.push(Span::styled(
            format!(" · branch:{branch}"),
            Style::default().fg(theme::accent()),
        ));
    }
    spans
}

fn render_agent_card(
    run: &RunRecord,
    active_run_ids: &HashSet<String>,
    last_activity: &HashMap<String, String>,
    top_prefix: Vec<Span<'static>>,
    body_prefix: Vec<Span<'static>>,
    box_width: usize,
    selected: bool,
) -> Vec<Line<'static>> {
    let border_style = if selected {
        Style::default()
            .fg(theme::accent())
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(role_accent(&run.role_name))
    };
    let (tl, horiz, tr, vert, bl, br) = if selected {
        ('┏', '━', '┓', '┃', '┗', '┛')
    } else {
        ('╭', '─', '╮', '│', '╰', '╯')
    };
    let inner_width = box_width.saturating_sub(4);

    let (icon, status_color) = status_icon_and_color(run, active_run_ids);
    let role_color = role_accent(&run.role_name);
    let name = run.display_name();
    let role_part = format!(" · {}", dingo_core::role_display_name(&run.role_name));
    let title_budget = inner_width.saturating_sub(2); // status glyph + space
    let role_width = span_width(&role_part);
    let name_style = if selected {
        Style::default()
            .fg(theme::accent())
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default()
            .fg(Color::White)
            .add_modifier(Modifier::BOLD)
    };
    let mut title = vec![Span::styled(
        format!("{icon} "),
        Style::default()
            .fg(status_color)
            .add_modifier(Modifier::BOLD),
    )];
    let name_budget = title_budget.saturating_sub(role_width);
    if name_budget >= 3 {
        title.push(Span::styled(truncate(&name, name_budget), name_style));
        title.push(Span::styled(
            role_part,
            Style::default().fg(role_color).add_modifier(Modifier::BOLD),
        ));
    } else {
        title.push(Span::styled(
            truncate(&format!("{name}{role_part}"), title_budget),
            name_style,
        ));
    }

    let indent = if inner_width > 4 { "  " } else { "" };
    let prompt_budget = inner_width.saturating_sub(indent.len());
    let prompt = vec![
        Span::raw(indent.to_owned()),
        Span::styled(
            truncate(&task_summary(run), prompt_budget),
            Style::default().fg(Color::Gray),
        ),
    ];
    let meta = agent_meta_line(run, active_run_ids, last_activity, inner_width);

    vec![
        card_edge(&top_prefix, tl, horiz, tr, box_width, border_style),
        card_row(&body_prefix, vert, title, inner_width, border_style),
        card_row(&body_prefix, vert, prompt, inner_width, border_style),
        card_row(&body_prefix, vert, meta, inner_width, border_style),
        card_edge(&body_prefix, bl, horiz, br, box_width, border_style),
    ]
}

struct ConnectorGlyphs {
    top: String,
    body: String,
}

fn connector_glyphs(
    descendants: &[(usize, usize)],
    pos: usize,
    depth: usize,
    max_segments: usize,
) -> ConnectorGlyphs {
    let mut ancestor = String::new();
    let segments = depth.saturating_sub(1);
    let drop_count = segments.saturating_sub(max_segments);
    for level in (1 + drop_count)..depth {
        let continues = descendants[pos + 1..]
            .iter()
            .any(|&(_, later_depth)| later_depth <= level);
        ancestor.push_str(if continues { "│  " } else { "   " });
    }
    let later_sibling = descendants[pos + 1..]
        .iter()
        .find(|&&(_, later_depth)| later_depth <= depth)
        .is_some_and(|&(_, later_depth)| later_depth == depth);
    let (top_branch, body_lane) = if later_sibling {
        ("├─ ", "│  ")
    } else {
        ("└─ ", "   ")
    };
    ConnectorGlyphs {
        top: format!("{ancestor}{top_branch}"),
        body: format!("{ancestor}{body_lane}"),
    }
}

/// Renders a 2D live tree/flow map of the current root session and its child subagents.
///
/// Every line fits within `width` terminal columns. Wide panes show spacious rounded cards;
/// narrow panes shrink the card and collapse outer connector levels so text is truncated with
/// an ellipsis instead of wrapping.
#[allow(clippy::too_many_arguments)]
pub fn render_subagent_graph(
    runs: &[RunRecord],
    active_run_ids: &HashSet<String>,
    last_activity: &HashMap<String, String>,
    root_idx: usize,
    descendants: &[(usize, usize)],
    selected_descendant: usize,
    mascot_frame: u32,
    width: usize,
) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    let Some(root) = runs.get(root_idx) else {
        return lines;
    };

    let has_active_subagent = descendants.iter().any(|&(idx, _)| {
        runs.get(idx)
            .is_some_and(|run| active_run_ids.contains(&run.id))
    });
    if has_active_subagent {
        lines.extend(render_peeking_pup_lines(mascot_frame));
        lines.push(Line::from(""));
    } else if !descendants.is_empty() {
        lines.extend(render_sleeping_pup_lines(mascot_frame));
        lines.push(Line::from(""));
    }

    // Root card: marker + full-width card.
    let root_box_width = width.saturating_sub(CARD_MARKER_WIDTH);
    let root_top_prefix = vec![Span::styled(
        "◆ ".to_owned(),
        Style::default()
            .fg(theme::accent())
            .add_modifier(Modifier::BOLD),
    )];
    let root_body_prefix = vec![Span::raw("  ".to_owned())];
    lines.extend(render_agent_card(
        root,
        active_run_ids,
        last_activity,
        root_top_prefix,
        root_body_prefix,
        root_box_width,
        false,
    ));

    if descendants.is_empty() {
        lines.push(Line::from(""));
        lines.extend(render_sleeping_pup_lines(mascot_frame));
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(
            format!(
                "  {}",
                truncate(
                    "No subagents running — pup is napping.",
                    width.saturating_sub(2)
                )
            ),
            Style::default().fg(Color::DarkGray),
        )));
        lines.push(Line::from(Span::styled(
            format!(
                "  {}",
                truncate("Use `/spawn <task>` or ask Alpha.", width.saturating_sub(2))
            ),
            Style::default().fg(Color::DarkGray),
        )));
        return lines
            .into_iter()
            .map(|line| clamp_line_width(line, width))
            .collect();
    }

    lines.push(Line::from(Span::styled(
        "  │",
        Style::default().fg(Color::DarkGray),
    )));

    let max_segments = width
        .saturating_sub(MIN_CARD_BOX_WIDTH + CARD_MARKER_WIDTH + CONNECTOR_SEGMENT_WIDTH)
        / CONNECTOR_SEGMENT_WIDTH;

    for (pos, &(idx, depth)) in descendants.iter().enumerate() {
        let Some(child) = runs.get(idx) else {
            continue;
        };
        let is_selected = pos == selected_descendant;
        let depth = depth.max(1);
        let glyphs = connector_glyphs(descendants, pos, depth, max_segments);
        let connector_style = Style::default().fg(Color::DarkGray);
        let marker_style = if is_selected {
            Style::default()
                .fg(theme::accent())
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(Color::DarkGray)
        };
        let top_prefix = vec![
            Span::styled(glyphs.top, connector_style),
            Span::styled(
                if is_selected { "▶ " } else { "  " }.to_owned(),
                marker_style,
            ),
        ];
        let body_prefix = vec![
            Span::styled(glyphs.body, connector_style),
            Span::raw("  ".to_owned()),
        ];
        let prefix_width = depth.saturating_sub(1).min(max_segments) * CONNECTOR_SEGMENT_WIDTH
            + CONNECTOR_SEGMENT_WIDTH
            + CARD_MARKER_WIDTH;
        let box_width = width.saturating_sub(prefix_width);
        lines.extend(render_agent_card(
            child,
            active_run_ids,
            last_activity,
            top_prefix,
            body_prefix,
            box_width,
            is_selected,
        ));
    }

    lines.push(Line::from(""));
    lines.push(Line::from(Span::styled(
        format!(
            "  {}",
            truncate(
                "Enter: open subagent chat  |  Esc: main chat",
                width.saturating_sub(2)
            )
        ),
        Style::default().fg(Color::DarkGray),
    )));
    lines
        .into_iter()
        .map(|line| clamp_line_width(line, width))
        .collect()
}
