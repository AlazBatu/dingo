//! The Dingo logo in half blocks: the dark dingo with round glasses on its teal tile.

use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span};

use super::theme::{self, Colors, Ink};

/// Two pixel rows make one text row. Drawn after `desktop/icons/dingo.svg`.
const PIXELS: [&str; 16] = [
    "..tttttttttttt..",
    ".tttttttttttttt.",
    "tttdttttttttdttt",
    "tttddttttttddttt",
    "tttdddttttdddttt",
    "tttddddddddddttt",
    "ttddllddddllddtt",
    "ttdgggddddgggdtt",
    "ttgdddgddgdddgtt",
    "ttgdgdggggdgdgtt",
    "ttgdddgddgdddgtt",
    "tttgggdnndgggttt",
    "tttdddgnngdddttt",
    "tttdddggggdddttt",
    ".ttddddddddddtt.",
    "..tddddddddddt..",
];

pub(crate) const LOGO_WIDTH: u16 = 16;

fn pixel(code: u8) -> Option<Color> {
    let (rgb, terminal) = match code {
        b't' => ((0x3a, 0xb3, 0xa1), Color::Cyan),
        b'd' => ((0x1c, 0x3c, 0x39), Color::Black),
        b'g' => ((0xea, 0xe5, 0xda), Color::White),
        b'l' => ((0x5f, 0xcd, 0xbb), Color::LightCyan),
        b'n' => ((0x15, 0x16, 0x1a), Color::Black),
        _ => return None,
    };
    Some(match theme::colors() {
        Colors::Terminal => terminal,
        _ => Color::Rgb(rgb.0, rgb.1, rgb.2),
    })
}

/// The logo as text rows. Without color it would be a gray block, so it is the name instead.
pub(crate) fn logo_lines() -> Vec<Line<'static>> {
    if theme::colors() == Colors::None {
        return vec![Line::styled("Dingo", theme::bold(Ink::Text))];
    }
    PIXELS
        .chunks(2)
        .map(|rows| {
            let (top, bottom) = (rows[0].as_bytes(), rows[1].as_bytes());
            Line::from_iter(top.iter().zip(bottom).map(|(&top, &bottom)| {
                let style = Style::default();
                match (pixel(top), pixel(bottom)) {
                    (Some(top), Some(bottom)) => Span::styled("▀", style.fg(top).bg(bottom)),
                    (Some(top), None) => Span::styled("▀", style.fg(top)),
                    (None, Some(bottom)) => Span::styled("▄", style.fg(bottom)),
                    (None, None) => Span::raw(" "),
                }
            }))
        })
        .collect()
}
