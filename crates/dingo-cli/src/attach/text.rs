use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

/// Returns at most the first 8 characters of `id` without ever slicing a
/// multi-byte UTF-8 sequence in half.
pub(crate) fn short_id(id: &str) -> &str {
    id.char_indices().nth(8).map_or(id, |(idx, _)| &id[..idx])
}

/// Renders `path` with `home` abbreviated to `~` (only on a whole path-component boundary).
pub(crate) fn tilde_path(path: &str, home: Option<&str>) -> String {
    let Some(home) = home
        .map(|h| h.trim_end_matches('/'))
        .filter(|h| !h.is_empty())
    else {
        return path.to_owned();
    };
    match path.strip_prefix(home) {
        Some("") => "~".to_owned(),
        Some(rest) if rest.starts_with('/') => format!("~{rest}"),
        _ => path.to_owned(),
    }
}

/// `path` as a person writes it, with `~` for the home folder.
pub(crate) fn project_label(root: &std::path::Path) -> String {
    let home = crate::home_dir().and_then(|p| p.to_str().map(str::to_owned));
    tilde_path(&root.display().to_string(), home.as_deref())
}

/// Shortens `input` to `max_width` columns keeping its *end* (`…/dingo/crates`), which is the
/// informative part of a path. Graphemes are kept whole.
pub(crate) fn truncate_start(input: &str, max_width: usize) -> String {
    if UnicodeWidthStr::width(input) <= max_width {
        return input.to_owned();
    }
    if max_width == 0 {
        return String::new();
    }
    let mut kept: Vec<&str> = Vec::new();
    let mut width = 1usize; // the leading ellipsis
    for grapheme in input.graphemes(true).rev() {
        let w = UnicodeWidthStr::width(grapheme);
        if width + w > max_width {
            break;
        }
        kept.push(grapheme);
        width += w;
    }
    kept.reverse();
    format!("…{}", kept.concat())
}

/// Collapses whitespace and truncates `input` to `max_width` terminal columns.
///
/// Width is measured with `unicode-width` and graphemes are taken whole with
/// `unicode-segmentation`, so wide CJK/emoji glyphs and combining Turkish
/// characters never overflow a column budget or panic on a bad boundary.
pub(crate) fn truncate(input: &str, max_width: usize) -> String {
    let single = input.split_whitespace().collect::<Vec<_>>().join(" ");
    if UnicodeWidthStr::width(single.as_str()) <= max_width {
        return single;
    }

    let ellipsis = "…";
    let ellipsis_width = UnicodeWidthStr::width(ellipsis);

    if max_width < ellipsis_width {
        // Too narrow for an ellipsis: keep whatever graphemes fit.
        let mut out = String::new();
        let mut width = 0usize;
        for grapheme in single.graphemes(true) {
            let grapheme_width = UnicodeWidthStr::width(grapheme);
            if width + grapheme_width > max_width {
                break;
            }
            out.push_str(grapheme);
            width += grapheme_width;
        }
        return out;
    }

    let budget = max_width - ellipsis_width;
    let mut out = String::new();
    let mut width = 0usize;
    for grapheme in single.graphemes(true) {
        let grapheme_width = UnicodeWidthStr::width(grapheme);
        if width + grapheme_width > budget {
            break;
        }
        out.push_str(grapheme);
        width += grapheme_width;
    }
    out.push_str(ellipsis);
    out
}
