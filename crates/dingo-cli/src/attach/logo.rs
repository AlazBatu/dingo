//! The name on the start screen. Its last two letters wear the round glasses of the logo.
//!
//! It is drawn with the same thin lines as the trail. A picture made of character cells looks
//! coarse in every terminal, while these lines are sharp in all of them.

use ratatui::text::{Line, Span};

use super::theme::{self, Ink};

const NAME: [&str; 5] = [
    "    ╷ •",
    "╭───┤ ╷ ╭───╮ ╭───╮ ╭───╮",
    "│   │ │ │   │ │ ● ├─┤ ● │",
    "╰───╯ ╵ ╵   ╵ ╰───┤ ╰───╯",
    "              ╰───╯",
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
