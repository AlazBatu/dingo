//! Keeps the web UI inside the design system that DESIGN.md describes.
//! Each failure names the rule, so the fix is to reuse a token, not to widen the test.

use std::collections::{BTreeSet, HashMap};
use std::fs;
use std::path::{Path, PathBuf};

const UI: &str = include_str!("../src/web/index.html");

fn collect_ui_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut paths: Vec<PathBuf> = entries.filter_map(|e| e.ok().map(|e| e.path())).collect();
    paths.sort();
    for path in paths {
        if path.is_dir() {
            collect_ui_files(&path, out);
        } else {
            out.push(path);
        }
    }
}

fn ui_source_files() -> Vec<(String, String)> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("ui/src");
    let mut paths = Vec::new();
    collect_ui_files(&root, &mut paths);
    paths
        .into_iter()
        .filter(|p| {
            matches!(
                p.extension().and_then(|e| e.to_str()),
                Some("svelte" | "ts" | "js")
            )
        })
        .map(|p| {
            let label = p
                .strip_prefix(&root)
                .unwrap_or(&p)
                .to_string_lossy()
                .replace('\\', "/");
            let text = fs::read_to_string(&p).expect("read ui source");
            (label, text)
        })
        .collect()
}

fn svelte_style_blocks(src: &str) -> Vec<&str> {
    let mut blocks = Vec::new();
    let mut rest = src;
    while let Some(open) = rest.find("<style") {
        let Some(gt) = rest[open..].find('>') else {
            break;
        };
        let body_start = open + gt + 1;
        let Some(close) = rest[body_start..].find("</style>") else {
            break;
        };
        blocks.push(&rest[body_start..body_start + close]);
        rest = &rest[body_start + close + "</style>".len()..];
    }
    blocks
}

fn svelte_style_declarations() -> Vec<(String, String, String)> {
    let mut found = Vec::new();
    for (name, src) in ui_source_files() {
        if !name.ends_with(".svelte") {
            continue;
        }
        for block in svelte_style_blocks(&src) {
            for (sel, prop, val) in declarations(block) {
                found.push((format!("{name}: {sel}"), prop, val));
            }
        }
    }
    found
}

fn css() -> &'static str {
    let start = UI.find("<style>").expect("style block");
    let end = UI.find("</style>").expect("style end");
    &UI[start..end]
}

fn script() -> &'static str {
    &UI[UI.find("</style>").expect("style end")..]
}

/// Everything after the token block: the part that may only refer to tokens.
fn components() -> &'static str {
    let css = css();
    &css[css
        .find("/* ---------- Base ---------- */")
        .expect("base section")..]
}

/// `(selector, property, value)` for every declaration, media queries flattened.
fn declarations(css: &str) -> Vec<(String, String, String)> {
    let mut found = Vec::new();
    let mut plain = String::new();
    let mut rest = css;
    while let Some(open) = rest.find("/*") {
        plain.push_str(&rest[..open]);
        rest = rest[open..]
            .find("*/")
            .map_or("", |close| &rest[open + close + 2..]);
    }
    plain.push_str(rest);
    for block in plain.split('}') {
        let Some((selector, body)) = block.rsplit_once('{') else {
            continue;
        };
        let selector = selector.rsplit('{').next().unwrap_or(selector).trim();
        for item in body.split(';') {
            if let Some((name, value)) = item.split_once(':') {
                found.push((
                    selector.to_owned(),
                    name.trim().to_owned(),
                    value.trim().to_owned(),
                ));
            }
        }
    }
    found
}

fn assert_clean(rule: &str, offenders: Vec<String>) {
    assert!(
        offenders.is_empty(),
        "{rule}\nSee DESIGN.md. Offenders:\n  {}",
        offenders.join("\n  ")
    );
}

#[test]
fn colors_come_from_tokens() {
    let mut bad = Vec::new();
    for (selector, name, value) in declarations(components())
        .into_iter()
        .chain(svelte_style_declarations())
    {
        // Masks are shapes, not colors. Black and white exist only as light and shadow.
        if name.contains("mask") || value.contains("url(") {
            continue;
        }
        let literal = value
            .replace("rgb(0 0 0 /", "")
            .replace("rgb(255 255 255 /", "")
            .replace("#ffffff", "");
        if literal.contains('#') || literal.contains("rgb(") || literal.contains("hsl(") {
            bad.push(format!("{selector} {{ {name}: {value} }}"));
        }
    }
    assert_clean("Use a color token, never a literal color.", bad);
}

fn check_corners_and_type(decls: Vec<(String, String, String)>, bad: &mut Vec<String>) {
    for (selector, name, value) in decls {
        let fine = match name.as_str() {
            "border-radius" => value.split_whitespace().all(|part| {
                part == "0"
                    || part == "inherit"
                    || part.contains("var(--r")
                    || ["-", "3px)"].contains(&part)
            }),
            "font-size" => value.contains("var(--t") || value == "inherit" || value.ends_with("em"),
            "font" => value == "inherit" || value.contains("var(--t") || value.contains("em "),
            _ => true,
        };
        if !fine {
            bad.push(format!("{selector} {{ {name}: {value} }}"));
        }
    }
}

#[test]
fn corners_and_type_come_from_the_scale() {
    let mut bad = Vec::new();
    check_corners_and_type(declarations(components()), &mut bad);
    check_corners_and_type(svelte_style_declarations(), &mut bad);
    assert_clean("Use --r0…--r4 for corners and --t1…--t7 for text.", bad);
}

#[test]
fn controls_have_three_heights() {
    let is_control = |selector: &str| {
        let last = selector.rsplit([' ', '>']).next().unwrap_or(selector);
        [
            "btn", "button", "input", "select", "pick", "nav-row", "chip",
        ]
        .iter()
        .any(|word| last.contains(word))
            && !last.contains("::")
            && !last.contains("composer-input")
    };
    let bad = declarations(components())
        .into_iter()
        .chain(svelte_style_declarations())
        .filter(|(selector, name, value)| {
            name == "height"
                && is_control(selector)
                && !selector.contains("switch")
                && value
                    .strip_suffix("px")
                    .and_then(|px| px.parse::<f32>().ok())
                    .is_some_and(|px| px >= 24.0)
        })
        .map(|(selector, _, value)| format!("{selector} {{ height: {value} }}"))
        .collect();
    assert_clean("Controls are --ctl-sm, --ctl or --ctl-lg tall.", bad);
}

#[test]
fn motion_names_what_moves() {
    let bad = declarations(components())
        .into_iter()
        .chain(svelte_style_declarations())
        .filter(|(_, name, value)| {
            name == "transition" && (value.starts_with("all") || value.starts_with('.'))
        })
        .map(|(selector, _, value)| format!("{selector} {{ transition: {value} }}"))
        .collect();
    assert_clean("Name the properties a transition changes.", bad);
}

#[test]
fn every_token_in_use_is_defined() {
    let mut defined: BTreeSet<&str> = BTreeSet::new();
    for source in [css(), script()] {
        for (at, _) in source.match_indices("--") {
            let name = source[at..]
                .split(|c: char| !(c.is_ascii_alphanumeric() || c == '-'))
                .next()
                .unwrap_or_default();
            let after = source[at + name.len()..].trim_start();
            // `--x: value` in CSS, setProperty('--x', value) in the script.
            if after.starts_with(':') || after.starts_with("',") || after.starts_with("\",") {
                defined.insert(name);
            }
        }
    }
    let mut missing = BTreeSet::new();
    for (at, _) in UI.match_indices("var(--") {
        let inside = &UI[at + 4..];
        let name = inside
            .split(|c: char| !(c.is_ascii_alphanumeric() || c == '-'))
            .next()
            .unwrap_or_default();
        let has_fallback = inside[name.len()..].starts_with(',');
        if !defined.contains(name) && !has_fallback {
            missing.insert(name.to_owned());
        }
    }
    assert_clean(
        "These tokens are used but never defined.",
        missing.into_iter().collect(),
    );
}

#[test]
fn icons_are_drawn_not_typed() {
    let glyphs = ['×', '✕', '✓', '▾', '▸', '▶', '⋯', '☑'];
    let mut bad: Vec<String> = script()
        .lines()
        .filter(|line| line.contains("el('button'"))
        .filter(|line| glyphs.iter().any(|glyph| line.contains(*glyph)))
        .map(|line| line.trim().to_owned())
        .collect();
    for (name, src) in ui_source_files() {
        if !name.ends_with(".svelte") {
            continue;
        }
        for (line_no, line) in src.lines().enumerate() {
            if glyphs.iter().any(|glyph| line.contains(*glyph)) {
                bad.push(format!("{name}:{}: {}", line_no + 1, line.trim()));
            }
        }
    }
    assert_clean(
        "Use icon()/iconButton(); a text character is not an icon.",
        bad,
    );
}

#[test]
fn ui_sources_never_use_inner_html_or_raw_html() {
    let mut bad = Vec::new();
    for (name, src) in ui_source_files() {
        for (line_no, line) in src.lines().enumerate() {
            if line.contains("innerHTML") || line.contains("{@html") {
                bad.push(format!("{name}:{}: {}", line_no + 1, line.trim()));
            }
        }
    }
    assert_clean(
        "Never use innerHTML or {@html} in crates/dingo-cli/ui/src.",
        bad,
    );
}

fn theme(selector: &str) -> HashMap<String, [f64; 3]> {
    let css = css();
    let from = css.find(selector).expect("theme block");
    let block = &css[from..from + css[from..].find("\n    }").expect("theme end")];
    declared_colors(block)
}

/// Every `--token: #rrggbb` in a block, as linear light.
fn declared_colors(block: &str) -> HashMap<String, [f64; 3]> {
    block
        .split([';', '{', '\n'])
        .filter_map(|item| {
            let (name, value) = item.split_once(':')?;
            let hex = value.trim().strip_prefix('#')?;
            if hex.len() != 6 {
                return None;
            }
            let channel = |i: usize| {
                let v = f64::from(u8::from_str_radix(&hex[i..i + 2], 16).ok()?) / 255.0;
                Some(if v <= 0.040_45 {
                    v / 12.92
                } else {
                    ((v + 0.055) / 1.055).powf(2.4)
                })
            };
            Some((
                name.trim().to_owned(),
                [channel(0)?, channel(2)?, channel(4)?],
            ))
        })
        .collect()
}

#[test]
fn text_is_readable_on_every_surface_in_both_themes() {
    let luminance = |c: &[f64; 3]| 0.2126 * c[0] + 0.7152 * c[1] + 0.0722 * c[2];
    let mut bad = Vec::new();
    let dark = theme(":root {");
    // The light theme restates only what differs.
    let mut light = dark.clone();
    light.extend(theme(":root[data-theme=\"light\"] {"));
    for (selector, tokens) in [("dark", dark), ("light", light)] {
        let mut check = |text: &str, surface: &str| {
            let (a, b) = (luminance(&tokens[text]), luminance(&tokens[surface]));
            let ratio = (a.max(b) + 0.05) / (a.min(b) + 0.05);
            if ratio < 4.5 {
                bad.push(format!("{selector} {text} on {surface}: {ratio:.2}"));
            }
        };
        for surface in ["--desk", "--sheet", "--card"] {
            for text in [
                "--text",
                "--text-2",
                "--muted",
                "--faint",
                "--accent-text",
                "--green",
                "--red",
                "--sky",
                "--violet",
            ] {
                check(text, surface);
            }
        }
        check("--on-accent", "--accent");
        check("--on-red", "--red-solid");
    }
    assert_clean("Text needs a contrast of 4.5:1.", bad);
}

/// The lit top edge of a filled button: `color-mix(in oklab, <fill> <share>, white)`.
fn lit(linear: [f64; 3], share: f64) -> [f64; 3] {
    let [r, g, b] = linear;
    let l = (0.412_221_470_8 * r + 0.536_332_536_3 * g + 0.051_445_992_9 * b).cbrt();
    let m = (0.211_903_498_2 * r + 0.680_699_545_1 * g + 0.107_396_956_6 * b).cbrt();
    let s = (0.088_302_461_9 * r + 0.281_718_837_6 * g + 0.629_978_700_5 * b).cbrt();
    // White is (1, 1, 1) here, so mixing in this space matches mixing in oklab.
    let [l, m, s] = [l, m, s].map(|v| (v * share + 1.0 - share).powi(3));
    [
        4.076_741_662_1 * l - 3.307_711_591_3 * m + 0.230_969_929_2 * s,
        -1.268_438_004_6 * l + 2.609_757_401_1 * m - 0.341_319_396_5 * s,
        -0.004_196_086_3 * l - 0.703_418_614_7 * m + 1.707_614_701 * s,
    ]
}

/// CSS `brightness()`: scales the encoded channels, label and fill alike.
fn brighten(linear: [f64; 3], amount: f64) -> [f64; 3] {
    linear.map(|v| {
        let v = v.clamp(0.0, 1.0);
        let coded = if v <= 0.003_130_8 {
            12.92 * v
        } else {
            1.055 * v.powf(1.0 / 2.4) - 0.055
        };
        let coded = (coded * amount).min(1.0);
        if coded <= 0.040_45 {
            coded / 12.92
        } else {
            ((coded + 0.055) / 1.055).powf(2.4)
        }
    })
}

#[test]
fn button_labels_are_readable_from_edge_to_edge() {
    let luminance = |c: &[f64; 3]| 0.2126 * c[0] + 0.7152 * c[1] + 0.0722 * c[2];
    // The label sits on a gradient, so the flat token alone proves nothing.
    assert!(css().contains("color-mix(in oklab, var(--accent) 88%, white)"));
    assert!(css().contains("color-mix(in oklab, var(--red-solid) 90%, white)"));
    let hover = css()
        .split("is(.btn-primary, .action-btn.primary):not(:disabled):hover { filter: brightness(")
        .nth(1)
        .and_then(|rest| rest.split(')').next()?.parse::<f64>().ok())
        .expect("hover brightness");
    let dark = theme(":root {");
    let mut light = dark.clone();
    light.extend(theme(":root[data-theme=\"light\"] {"));
    let mut palettes = vec![("dark".to_owned(), dark), ("light".to_owned(), light)];
    for line in css().lines().filter(|l| l.contains("[data-accent=\"")) {
        let base = usize::from(line.contains("[data-theme=\"light\"]"));
        let (selector, body) = line.split_once('{').expect("one rule per line");
        if body.trim().is_empty() {
            continue;
        }
        let mut tokens = palettes[base].1.clone();
        tokens.extend(declared_colors(body));
        palettes.push((selector.trim().to_owned(), tokens));
    }
    assert!(palettes.len() >= 10, "accent options went missing");
    let mut bad = Vec::new();
    for (name, tokens) in &palettes {
        for (label, fill, share) in [
            ("--on-accent", "--accent", 0.88),
            ("--on-red", "--red-solid", 0.9),
        ] {
            for (state, amount) in [("rest", 1.0), ("hover", hover)] {
                let text = luminance(&brighten(tokens[label], amount));
                for back in [tokens[fill], lit(tokens[fill], share)] {
                    let back = luminance(&brighten(back, amount));
                    let ratio = (text.max(back) + 0.05) / (text.min(back) + 0.05);
                    if ratio < 4.5 {
                        bad.push(format!("{name}: {label} on {fill}, {state}: {ratio:.2}"));
                    }
                }
            }
        }
    }
    assert_clean("Button labels need 4.5:1 across the whole gradient.", bad);
}
