//! Keeps the web UI inside the design system that DESIGN.md describes.
//! Each failure names the rule, so the fix is to reuse a token, not to widen the test.

use std::collections::{BTreeSet, HashMap};

const UI: &str = include_str!("../src/web/index.html");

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
    for (selector, name, value) in declarations(components()) {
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

#[test]
fn corners_and_type_come_from_the_scale() {
    let mut bad = Vec::new();
    for (selector, name, value) in declarations(components()) {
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
    let bad = script()
        .lines()
        .filter(|line| line.contains("el('button'"))
        .filter(|line| {
            ['×', '✕', '✓', '▾', '▸', '▶', '⋯', '☑']
                .iter()
                .any(|glyph| line.contains(*glyph))
        })
        .map(|line| line.trim().to_owned())
        .collect();
    assert_clean(
        "Use icon()/iconButton(); a text character is not an icon.",
        bad,
    );
}

fn theme(selector: &str) -> HashMap<String, [f64; 3]> {
    let css = css();
    let from = css.find(selector).expect("theme block");
    let block = &css[from..from + css[from..].find("\n    }").expect("theme end")];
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
