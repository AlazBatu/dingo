//! High-resolution Unicode Braille artwork and subtle animations for Dingo TUI.

use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};

use super::theme;

/// High-res Braille portrait generated directly from ascii-appicon-2.png.
pub(crate) const DINGO_PORTRAIT_BRAILLE: &[&str] = &[
    "⠀⢀⡔⠓⠚⢢⡀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⢀⡔⠓⠚⢢⡀⠀",
    "⢠⢎⡖⡀⢀⢰⡱⡄⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⢠⢎⡆⡀⢀⢰⡱⡄",
    "⢸⡎⡇⠀⠀⠀⢐⡇⣆⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⣰⢺⡎⠀⠀⠀⢸⣕⡇",
    "⢸⡇⡇⠀⠀⠀⢈⡇⠀⢢⢀⠠⠤⠤⠤⠤⠤⠤⠄⡀⡴⠀⢸⡇⠀⠀⠀⢸⢞⡇",
    "⠸⣄⣀⢦⢀⢀⢈⡇⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⢸⡇⡀⡀⡴⢀⣠⠇",
    "⠀⢸⠁⠀⢳⣰⠃⠀⠀⠀⠀⠀⠀⠀⢦⡴⠀⠀⠀⠀⠀⠀⠀⠘⣆⡞⠀⠈⡇⠀",
    "⠀⠘⣆⠀⡴⠀⠀⠀⠀⠀⢀⠀⠀⠀⠰⡆⠀⠀⠀⡀⠀⠀⠀⠀⠀⢦⢀⢰⠃⠀",
    "⠀⠀⠀⢦⠀⠀⠀⠀⣴⠠⢤⡀⠀⠀⠀⠀⠀⠀⠀⡤⠄⢦⠄⠀⠀⠀⡴⠀⠀⠀",
    "⠀⠀⠀⣶⢀⢀⠰⡄⠈⠉⠁⢁⡆⠀⠀⠀⠀⠰⡈⠁⠉⠁⢀⠆⡀⡀⢲⠀⠀⠀",
    "⠀⠀⠀⡿⠀⠀⠀⠈⠁⠀⢠⠄⠀⠀⠀⠀⠀⠀⠠⡄⠀⠈⠁⠀⠀⠀⢺⠀⠀⠀",
    "⠀⠀⠀⠉⢌⠀⠀⠀⡀⢠⠈⠀⠀⠀⠀⠀⠀⠀⠀⠈⣄⢀⡀⠀⠀⡠⠉⠀⠀⠀",
    "⠀⠀⠀⠀⠈⠸⢢⣁⡅⡅⠀⠀⡴⠒⠒⠒⠒⢦⠀⠀⢨⢈⣌⡵⠇⠁⠀⠀⠀⠀",
    "⠀⠀⠀⠀⠀⠀⠀⠹⡇⡇⠀⠀⣧⡲⠀⠀⢖⣸⠀⠀⢸⢺⡏⠀⠀⠀⠀⠀⠀⠀",
    "⠀⠀⠀⠀⠀⠀⠀⠀⠙⢳⣀⣀⣀⣉⡻⢞⣉⣀⣀⣀⡼⠋⠀⠀⠀⠀⠀⠀⠀⠀",
    "⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠈⠉⠯⣤⣤⣤⣤⠹⠉⠁⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀",
];

pub(crate) fn render_portrait_lines() -> Vec<Line<'static>> {
    DINGO_PORTRAIT_BRAILLE
        .iter()
        .map(|&row| {
            Line::from(Span::styled(
                format!("  {row}"),
                Style::default()
                    .fg(theme::accent())
                    .add_modifier(Modifier::BOLD),
            ))
        })
        .collect()
}

/// #3 Sleeping Dingo Pup (idle — when no subagent is actively running).
/// Subtle 4-frame floating `z / Z` animation.
pub(crate) fn render_sleeping_pup_lines(frame: u32) -> Vec<Line<'static>> {
    let (z_top, z_mid, z_low) = match frame % 4 {
        0 => (
            "⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀",
            "⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀",
            "⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀z⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀",
        ),
        1 => (
            "⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀",
            "⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀z⠀⠀⠀⠀⠀⠀⠀⠀",
            "⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀z⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀",
        ),
        2 => (
            "⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀Z⠀⠀⠀⠀⠀⠀",
            "⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀z⠀⠀⠀⠀⠀⠀⠀⠀",
            "⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀",
        ),
        _ => (
            "⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀z⠀⠀⠀⠀⠀",
            "⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀",
            "⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀",
        ),
    };

    let body: [&str; 7] = [
        "⠀⠀⠀⠀⠀⠀⠀⠀⠀⣀⣀⣀⣀⡤⠤⠤⢤⣀⠀⠀⠀⠀⠀⠀",
        "⠀⠀⠀⠀⠀⢀⡤⠴⠯⠥⢚⣫⠏⠀⠀⠀⠀⠀⠙⠢⡀⠀⠀⠀",
        "⠀⠀⠀⠀⡴⠋⠀⠀⠒⠚⠉⠀⠀⠀⠀⠀⠀⠀⠀⠀⠹⡄⠀⠀",
        "⠀⠀⣀⡔⠃⠲⠤⠤⠆⠀⠀⠀⠀⠀⠀⠀⣀⡤⠀⠀⠀⡇⠀⠀",
        "⠀⠀⢻⡁⠀⠀⠀⠀⢀⣠⠞⠁⣠⠖⠚⠉⠁⠀⢀⡆⢠⠇⠀⠀",
        "⠀⠀⠀⡏⡙⡛⠋⠉⠉⠀⠀⠀⠓⠦⠤⠤⠤⠖⢋⡤⠋⠀⠀⠀",
        "⠀⠀⠀⠉⠓⠓⠒⠒⠒⠒⠒⠒⠒⠒⠒⠒⠒⠋⠁⠀⠀⠀⠀⠀",
    ];

    let mut lines = Vec::with_capacity(10);
    let z_style = Style::default().fg(Color::DarkGray);
    let pup_style = Style::default()
        .fg(theme::accent())
        .add_modifier(Modifier::BOLD);
    for z in [z_top, z_mid, z_low] {
        lines.push(Line::from(Span::styled(format!("  {z}"), z_style)));
    }
    for row in body {
        lines.push(Line::from(Span::styled(format!("  {row}"), pup_style)));
    }
    lines
}

/// #4 Peeking Dingo Pup Over Bar (active — shown at top when subagent(s) are running).
/// Subtle 6-frame blink + ear twitch animation.
pub(crate) fn render_peeking_pup_lines(frame: u32) -> Vec<Line<'static>> {
    let phase = frame % 6;
    let blink = phase == 5;
    let ear_twitch = phase == 2;

    let ear_top = if ear_twitch {
        "⠀⠀⠀⠀⠀⣀⡀⠀⠀⠀⠀⠀⠀⠀⠀⠀⢀⣀⠀⠀⠀⠀"
    } else {
        "⠀⠀⠀⠀⠀⣀⡀⠀⠀⠀⠀⠀⠀⠀⠀⠀⣀⡀⠀⠀⠀⠀"
    };
    let eyes_upper = if blink {
        "⠀⠀⠀⠀⠀⡇⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⢸⡁⠀⠀⠀⠀"
    } else {
        "⠀⠀⠀⠀⠀⡇⠀⣡⡄⠁⠀⠀⠀⣡⡄⠁⢸⡁⠀⠀⠀⠀"
    };
    let eyes_lower = if blink {
        "⠀⠀⠀⠀⠀⡇⠀⠒⠒⠀⠀⠀⠀⠒⠒⠀⠀⡇⠀⠀⠀⠀"
    } else {
        "⠀⠀⠀⠀⠀⡇⠀⠻⠟⠁⠀⠀⠀⠻⠟⠁⠀⡇⠀⠀⠀⠀"
    };

    let rows: [&str; 10] = [
        ear_top,
        "⠀⠀⠀⠀⢸⠁⠙⣆⠀⠀⠀⠀⠀⠀⢠⠏⠁⢳⠀⠀⠀⠀",
        "⠀⠀⠀⠀⡏⢠⠇⠘⣆⠀⠀⠀⠀⢠⠏⠘⡆⢸⠀⠀⠀⠀",
        "⠀⠀⠀⠀⢇⢸⠀⠀⠘⣆⣀⣀⣠⠏⠀⠀⡇⢸⠀⠀⠀⠀",
        "⠀⠀⠀⠀⠸⡈⠁⣀⣀⡀⠀⠀⠀⣀⣀⡀⠁⡞⠀⠀⠀⠀",
        eyes_upper,
        eyes_lower,
        "⠀⠀⠀⠀⠀⣇⠀⠀⠀⠀⢦⣶⠄⠀⠀⠀⢰⠃⠀⠀⠀⠀",
        "⠀⢠⠞⡉⡙⢾⡄⠀⠀⠦⠤⠧⠴⠂⠀⢀⣾⢋⠉⡙⡆⠀",
        "⠉⠉⠓⠳⠓⠋⠉⠉⠉⠉⠉⠉⠉⠉⠉⠉⠙⠚⠖⠓⠋⠉",
    ];

    let pup_style = Style::default()
        .fg(theme::accent())
        .add_modifier(Modifier::BOLD);
    rows.iter()
        .map(|row| Line::from(Span::styled(format!("  {row}"), pup_style)))
        .collect()
}
