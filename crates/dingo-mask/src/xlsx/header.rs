//! The text at the top and the bottom of a printed page: `&LAyşe Yılmaz&R&12Sayfa &P`.

use std::ops::Range;

/// The text cut at its codes. The flag tells whether a piece is text, which a font in quotes is
/// too. `&&` is a sign of the text.
pub fn pieces(text: &str) -> Vec<(bool, &str)> {
    let mut pieces = Vec::new();
    let mut start = 0;
    for code in codes(text) {
        pieces.extend([
            (true, &text[start..code.start]),
            (false, &text[code.clone()]),
        ]);
        start = code.end;
    }
    pieces.push((true, &text[start..]));
    pieces.retain(|(_, piece)| !piece.is_empty());
    pieces
}

fn codes(text: &str) -> Vec<Range<usize>> {
    let mut codes = Vec::new();
    let mut at = 0;
    while let Some(found) = text[at..].find('&') {
        let code = at + found;
        let rest = &text[code + 1..];
        at = match rest.chars().next() {
            Some('"') => {
                codes.push(code..code + 2);
                // The quote that closes the name of the font is a code too.
                let quote = rest[1..].find('"').map(|end| code + 2 + end);
                codes.extend(quote.map(|quote| quote..quote + 1));
                quote.map_or(text.len(), |quote| quote + 1)
            }
            Some(c) if c.is_ascii_alphanumeric() => {
                let end = code + 1 + code_length(rest);
                codes.push(code..end);
                end
            }
            Some('&') => code + 2,
            _ => code + 1,
        };
    }
    codes
}

/// How long a code is without its `&`: a letter, a size, or `K` with a color.
fn code_length(rest: &str) -> usize {
    let bytes = rest.as_bytes();
    if bytes[0].is_ascii_digit() {
        let digits = bytes.iter().take_while(|byte| byte.is_ascii_digit());
        // No size has more than three, so what follows is text.
        return digits.count().min(3);
    }
    let color = bytes.get(1..7).filter(|_| bytes[0] == b'K');
    let is_color = |color: &[u8]| {
        let hex = color.iter().all(u8::is_ascii_hexdigit);
        // `&K01+000` is a color of the theme.
        let of_theme = matches!(color[2], b'+' | b'-')
            && [0, 1, 3, 4, 5].iter().all(|at| color[*at].is_ascii_digit());
        hex || of_theme
    };
    if color.is_some_and(is_color) {
        7
    } else {
        1
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codes_are_no_text() {
        for (text, wanted) in [
            ("&LAyşe&R&P", &["Ayşe"][..]),
            ("&C&\"Arial,Bold\"&12Ada &D", &["Arial,Bold", "Ada "]),
            ("&KFF0000Can&K01+000Öz", &["Can", "Öz"]),
            ("A && B&Kim", &["A && B", "im"]),
            ("50 & 60&", &["50 & 60&"]),
            ("&\"Ar", &["Ar"]),
            ("&12345", &["45"]),
            ("", &[]),
        ] {
            let pieces = pieces(text);
            let joined: String = pieces.iter().map(|(_, piece)| *piece).collect();
            assert_eq!(joined, text);
            let texts = pieces.iter().filter(|(is_text, _)| *is_text);
            assert_eq!(
                texts.map(|(_, piece)| *piece).collect::<Vec<_>>(),
                wanted,
                "{text}"
            );
        }
    }
}
