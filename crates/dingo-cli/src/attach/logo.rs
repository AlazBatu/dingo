//! The name on the start screen. Its last two letters wear the round glasses of the logo.
//!
//! Every stroke is one cell wide or half a cell high, which is the same thickness in a terminal.

use ratatui::text::{Line, Span};

use super::theme::{self, Ink};

const NAME: [&str; 5] = [
    "    █ ▀",
    "▄▀▀▀█ █ █▀▀▀▄ ▄▀▀▀▄ ▄▀▀▀▄",
    "█   █ █ █   █ █ ● █▀█ ● █",
    "▀▄▄▄█ █ █   █ ▀▄▄▄█ ▀▄▄▄▀",
    "              ▄▄▄▄▀",
];

/// Column where the glasses start.
const GLASSES: usize = 14;

pub(crate) fn logo_lines() -> Vec<Line<'static>> {
    NAME.iter()
        .map(|row| {
            let letters: String = row.chars().take(GLASSES).collect();
            let glasses: String = row.chars().skip(GLASSES).collect();
            Line::from(vec![
                Span::styled(letters, theme::ink(Ink::Accent)),
                Span::styled(glasses, theme::ink(Ink::Text)),
            ])
        })
        .collect()
}

/// The glasses alone, in front of the title of a screen.
pub(crate) fn glasses() -> [Span<'static>; 2] {
    [
        Span::styled("●━●", theme::ink(Ink::Accent)),
        Span::raw("  "),
    ]
}
