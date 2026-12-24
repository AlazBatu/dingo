//! Writes a cell the way its number format shows it. Covers what people meet in reports:
//! decimals, thousands, percent, currency and dates. Anything else falls back to the number.

/// Text outside the digits, such as a currency sign, and what the digits need.
struct Pattern {
    before: String,
    after: String,
    decimals: usize,
    grouped: bool,
    percent: bool,
}

/// The first section of a format is the one for positive numbers.
fn first_section(code: &str) -> &str {
    let mut quoted = false;
    for (i, c) in code.char_indices() {
        match c {
            '"' => quoted = !quoted,
            ';' if !quoted => return &code[..i],
            _ => {}
        }
    }
    code
}

fn pattern(code: &str) -> Option<Pattern> {
    let mut p = Pattern {
        before: String::new(),
        after: String::new(),
        decimals: 0,
        grouped: false,
        percent: false,
    };
    let (mut digits, mut point) = (false, false);
    let mut chars = first_section(code).chars();
    while let Some(c) = chars.next() {
        let mut literal = String::new();
        match c {
            '0' | '#' | '?' => {
                digits = true;
                p.decimals += usize::from(point && c != '#');
                continue;
            }
            '.' if digits => {
                point = true;
                continue;
            }
            ',' if digits => {
                p.grouped = true;
                continue;
            }
            '%' => {
                p.percent = true;
                literal.push('%');
            }
            '"' => literal.extend(chars.by_ref().take_while(|c| *c != '"')),
            '\\' => literal.extend(chars.next()),
            // Keeps a column straight in Excel; here it is only a gap.
            '_' | '*' => {
                chars.next();
            }
            // [$₺-41F] names a currency, [Red] a color.
            '[' => {
                let tag: String = chars.by_ref().take_while(|c| *c != ']').collect();
                if let Some(sign) = tag.strip_prefix('$') {
                    literal.push_str(sign.split('-').next().unwrap_or_default());
                }
            }
            'E' | 'e' | '/' | '@' => return None,
            c => literal.push(c),
        }
        if digits {
            p.after.push_str(&literal);
        } else {
            p.before.push_str(&literal);
        }
    }
    digits.then_some(p)
}

/// The shortest text for a number, without the noise of binary fractions.
pub fn plain(value: f64) -> String {
    let rounded = format!("{value:.10}");
    let short = rounded.trim_end_matches('0').trim_end_matches('.');
    if short == "-0" { "0" } else { short }.to_owned()
}

pub fn number(value: f64, code: &str) -> String {
    if code.is_empty() || code.eq_ignore_ascii_case("general") || code == "@" {
        return plain(value);
    }
    let Some(p) = pattern(code) else {
        return plain(value);
    };
    let scaled = if p.percent { value * 100.0 } else { value };
    let text = format!("{:.*}", p.decimals, scaled.abs());
    let (whole, fraction) = text.split_once('.').unwrap_or((&text, ""));
    let mut out = String::new();
    if value < 0.0 && text.bytes().any(|b| (b'1'..=b'9').contains(&b)) {
        out.push('-');
    }
    out.push_str(&p.before);
    for (i, digit) in whole.chars().enumerate() {
        if p.grouped && i > 0 && (whole.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(digit);
    }
    if !fraction.is_empty() {
        out.push('.');
        out.push_str(fraction);
    }
    out.push_str(&p.after);
    out
}

/// Year, month, day, hour, minute, second.
pub type Moment = (u16, u8, u8, u8, u8, u8);

pub fn date(at: Moment, code: &str) -> String {
    let (year, month, day, hour, minute, second) = at;
    let code = first_section(code);
    let lower = code.to_ascii_lowercase();
    let half_day = lower.contains("am/pm");
    let mut out = String::new();
    let mut rest = code;
    let mut after_hour = false;
    while let Some(c) = rest.chars().next() {
        if half_day
            && rest
                .get(..5)
                .is_some_and(|s| s.eq_ignore_ascii_case("am/pm"))
        {
            out.push_str(if hour < 12 { "AM" } else { "PM" });
            rest = &rest[5..];
            continue;
        }
        let kind = c.to_ascii_lowercase();
        if "ymdhs".contains(kind) {
            let n = rest
                .chars()
                .take_while(|x| x.eq_ignore_ascii_case(&c))
                .count();
            rest = &rest[n..];
            let next_second = rest.trim_start_matches([':', '.']).starts_with(['s', 'S']);
            let value = match kind {
                'y' if n <= 2 => u16::from((year % 100) as u8),
                'y' => year,
                'm' if after_hour || next_second => u16::from(minute),
                'm' => u16::from(month),
                'd' => u16::from(day),
                'h' if half_day => u16::from((hour + 11) % 12 + 1),
                'h' => u16::from(hour),
                _ => u16::from(second),
            };
            after_hour = kind == 'h';
            let width = if kind == 'y' && n <= 2 { 2 } else { n.min(2) };
            out.push_str(&format!("{value:0width$}"));
            continue;
        }
        let len = c.len_utf8();
        match c {
            '[' => rest = rest.split_once(']').map_or("", |(_, r)| r),
            '"' => {
                let (text, r) = rest[1..].split_once('"').unwrap_or((&rest[1..], ""));
                out.push_str(text);
                rest = r;
            }
            '\\' => rest = &rest[len..],
            '@' => rest = &rest[len..],
            _ => {
                out.push(c);
                rest = &rest[len..];
            }
        }
    }
    if out.trim().is_empty() {
        out = format!("{year:04}-{month:02}-{day:02}");
        if (hour, minute, second) != (0, 0, 0) {
            out.push_str(&format!(" {hour:02}:{minute:02}"));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_look_like_they_do_in_excel() {
        for (value, code, expected) in [
            (14.5, "#,##0.00 \"₺\"", "14.50 ₺"),
            (1234567.891, "#,##0.00", "1,234,567.89"),
            (0.256, "0.0%", "25.6%"),
            (-1200.0, "[$€-407] #,##0;[Red]-#,##0", "-€ 1,200"),
            (0.1 + 0.2, "General", "0.3"),
            (6.0, "", "6"),
            (-0.001, "0.00", "0.00"),
            (7.0, "00000", "7"),
            (1234.0, "0.00E+00", "1234"),
        ] {
            assert_eq!(number(value, code), expected, "{code}");
        }
    }

    #[test]
    fn dates_follow_their_format() {
        let at = (2026, 12, 3, 15, 4, 9);
        for (code, expected) in [
            ("dd.mm.yyyy", "03.12.2026"),
            ("d/m/yy h:mm", "3/12/26 15:04"),
            ("h:mm:ss AM/PM", "3:04:09 PM"),
            ("[$-41F]dd\\.mm\\.yyyy;@", "03.12.2026"),
            ("mm:ss", "04:09"),
            ("", "2026-12-03 15:04"),
        ] {
            assert_eq!(date(at, code), expected, "{code}");
        }
    }
}
