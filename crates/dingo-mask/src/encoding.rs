//! Decodes text files saved as UTF-8, UTF-16 (with BOM), or Turkish Windows-1254 into UTF-8.
//!
//! Files whose encoding is unclear or ambiguous, that contain bytes Windows-1254 does not define,
//! or that look like binary data are refused so a mis-decoded name can never slip past masking.

use std::borrow::Cow;

const UNCLEAR: &str =
    "its text encoding is not clear; save it as UTF-8, UTF-16 with BOM, or Windows-1254";
const NOT_WIN1254: &str =
    "it has bytes that Windows-1254 does not have; save it as UTF-8 or UTF-16 with BOM";
const BINARY: &str =
    "it looks like binary data, not text; save it as UTF-8, UTF-16 with BOM, or Windows-1254";
const BAD_UTF8_BOM: &str =
    "it starts with a UTF-8 mark but is not valid UTF-8; save it again as UTF-8";
const BAD_UTF16: &str =
    "it starts with a UTF-16 mark but is not valid UTF-16; save it as UTF-8 or UTF-16 with BOM";
const UTF32: &str = "it is saved as UTF-32; save it as UTF-8, UTF-16 with BOM, or Windows-1254";

const TURKISH_LETTERS: &str = "çğıöşüÇĞİÖŞÜâîûÂÎÛ";
const COMMON_TYPOGRAPHY: &str = "\u{00A0}£§©«\u{00AD}®°²³·»¼½¾×–—‘’‚“”„•…‰‹›€₺™№";
const BETWEEN_LETTERS: &str = "’–—\u{00AD}·\u{00A0}";

/// Maps Windows-1254 bytes `0x80..=0xFF` to Unicode scalar values. `0x0000` marks the seven bytes
/// that Windows-1254 leaves undefined (`0x81`, `0x8D`, `0x8E`, `0x8F`, `0x90`, `0x9D`, `0x9E`).
const WINDOWS_1254: [u16; 128] = [
    // 0x80..=0x8F
    0x20AC, 0x0000, 0x201A, 0x0192, 0x201E, 0x2026, 0x2020, 0x2021, 0x02C6, 0x2030, 0x0160, 0x2039,
    0x0152, 0x0000, 0x0000, 0x0000, // 0x90..=0x9F
    0x0000, 0x2018, 0x2019, 0x201C, 0x201D, 0x2022, 0x2013, 0x2014, 0x02DC, 0x2122, 0x0161, 0x203A,
    0x0153, 0x0000, 0x0000, 0x0178, // 0xA0..=0xAF
    0x00A0, 0x00A1, 0x00A2, 0x00A3, 0x00A4, 0x00A5, 0x00A6, 0x00A7, 0x00A8, 0x00A9, 0x00AA, 0x00AB,
    0x00AC, 0x00AD, 0x00AE, 0x00AF, // 0xB0..=0xBF
    0x00B0, 0x00B1, 0x00B2, 0x00B3, 0x00B4, 0x00B5, 0x00B6, 0x00B7, 0x00B8, 0x00B9, 0x00BA, 0x00BB,
    0x00BC, 0x00BD, 0x00BE, 0x00BF, // 0xC0..=0xCF
    0x00C0, 0x00C1, 0x00C2, 0x00C3, 0x00C4, 0x00C5, 0x00C6, 0x00C7, 0x00C8, 0x00C9, 0x00CA, 0x00CB,
    0x00CC, 0x00CD, 0x00CE, 0x00CF, // 0xD0..=0xDF
    0x011E, 0x00D1, 0x00D2, 0x00D3, 0x00D4, 0x00D5, 0x00D6, 0x00D7, 0x00D8, 0x00D9, 0x00DA, 0x00DB,
    0x00DC, 0x0130, 0x015E, 0x00DF, // 0xE0..=0xEF
    0x00E0, 0x00E1, 0x00E2, 0x00E3, 0x00E4, 0x00E5, 0x00E6, 0x00E7, 0x00E8, 0x00E9, 0x00EA, 0x00EB,
    0x00EC, 0x00ED, 0x00EE, 0x00EF, // 0xF0..=0xFF
    0x011F, 0x00F1, 0x00F2, 0x00F3, 0x00F4, 0x00F5, 0x00F6, 0x00F7, 0x00F8, 0x00F9, 0x00FA, 0x00FB,
    0x00FC, 0x0131, 0x015F, 0x00FF,
];

/// Decodes `bytes` as UTF-8 (with or without BOM), UTF-16 LE/BE (with BOM), or Turkish
/// Windows-1254.
///
/// A UTF-8 BOM is kept so callers can preserve it; a UTF-16 BOM is stripped because the result is
/// UTF-8.
pub(crate) fn decode(bytes: &[u8]) -> Result<Cow<'_, str>, &'static str> {
    if bytes.starts_with(&[0xEF, 0xBB, 0xBF]) {
        let text = std::str::from_utf8(bytes).map_err(|_| BAD_UTF8_BOM)?;
        check_utf8_bytes(bytes)?;
        return Ok(Cow::Borrowed(text));
    }
    if bytes.starts_with(&[0x00, 0x00, 0xFE, 0xFF]) || bytes.starts_with(&[0xFF, 0xFE, 0x00, 0x00])
    {
        return Err(UTF32);
    }
    if let Some(rest) = bytes.strip_prefix(&[0xFF, 0xFE]) {
        return decode_utf16(rest, u16::from_le_bytes).map(Cow::Owned);
    }
    if let Some(rest) = bytes.strip_prefix(&[0xFE, 0xFF]) {
        return decode_utf16(rest, u16::from_be_bytes).map(Cow::Owned);
    }
    if let Ok(text) = std::str::from_utf8(bytes) {
        check_utf8_bytes(bytes)?;
        if is_ambiguous_utf8(text, bytes) {
            return Err(UNCLEAR);
        }
        return Ok(Cow::Borrowed(text));
    }
    if bytes.iter().copied().any(is_binary_byte) {
        return Err(BINARY);
    }
    let text = decode_windows_1254(bytes).ok_or(NOT_WIN1254)?;
    if !is_turkish_text(&text) {
        return Err(UNCLEAR);
    }
    Ok(Cow::Owned(text))
}

fn decode_utf16(bytes: &[u8], pair: fn([u8; 2]) -> u16) -> Result<String, &'static str> {
    let (chunks, tail) = bytes.as_chunks::<2>();
    if !tail.is_empty() {
        return Err(BAD_UTF16);
    }
    let mut text = String::with_capacity(chunks.len());
    for decoded in char::decode_utf16(chunks.iter().copied().map(pair)) {
        let c = decoded.map_err(|_| BAD_UTF16)?;
        if is_disallowed_control(c) {
            return Err(BINARY);
        }
        text.push(c);
    }
    Ok(text)
}

fn decode_windows_1254(bytes: &[u8]) -> Option<String> {
    let mut text = String::with_capacity(bytes.len());
    for &byte in bytes {
        if byte < 0x80 {
            text.push(byte as char);
            continue;
        }
        let code = WINDOWS_1254[(byte - 0x80) as usize];
        if code == 0 {
            return None;
        }
        text.push(char::from_u32(u32::from(code)).expect("table holds Unicode scalar values"));
    }
    Some(text)
}

fn check_utf8_bytes(bytes: &[u8]) -> Result<(), &'static str> {
    let mut prev = 0;
    for &byte in bytes {
        if is_binary_byte(byte) || (prev == 0xC2 && matches!(byte, 0x80..=0x9F)) {
            return Err(BINARY);
        }
        prev = byte;
    }
    Ok(())
}

fn is_disallowed_control(c: char) -> bool {
    c.is_control() && !matches!(c, '\t' | '\n' | '\r' | '\x0C')
}

fn is_binary_byte(byte: u8) -> bool {
    matches!(byte, 0x00..=0x08 | 0x0B | 0x0E..=0x1F | 0x7F)
}

fn is_ambiguous_utf8(text: &str, bytes: &[u8]) -> bool {
    let mut has_non_ascii = false;
    for c in text.chars() {
        if c.is_ascii() {
            continue;
        }
        has_non_ascii = true;
        if is_latin_letter(c) || COMMON_TYPOGRAPHY.contains(c) {
            return false;
        }
    }
    has_non_ascii && decode_windows_1254(bytes).is_some_and(|decoded| is_turkish_text(&decoded))
}

fn is_turkish_text(text: &str) -> bool {
    let mut prev: Option<char> = None;
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        let next = chars.peek().copied();
        if !c.is_ascii() {
            let is_typo = COMMON_TYPOGRAPHY.contains(c);
            if !TURKISH_LETTERS.contains(c) && !is_typo {
                return false;
            }
            if matches!(c, 'İ' | 'Û') && prev.is_some_and(char::is_lowercase) {
                return false;
            }
            if is_typo
                && !BETWEEN_LETTERS.contains(c)
                && prev.is_some_and(char::is_alphabetic)
                && next.is_some_and(char::is_alphabetic)
            {
                return false;
            }
        }
        prev = Some(c);
    }
    true
}

fn is_latin_letter(c: char) -> bool {
    c.is_alphabetic()
        && matches!(
            c,
            '\u{00C0}'..='\u{02AF}'
                | '\u{1E00}'..='\u{1EFF}'
                | '\u{2071}'
                | '\u{207F}'
                | '\u{2090}'..='\u{209C}'
                | '\u{2102}'
                | '\u{210A}'..='\u{211D}'
                | '\u{2128}'
                | '\u{212A}'..='\u{2134}'
                | '\u{2139}'
                | '\u{2145}'..='\u{2149}'
                | '\u{214E}'
                | '\u{2184}'
                | '\u{2C60}'..='\u{2C7F}'
                | '\u{A720}'..='\u{A7FF}'
                | '\u{AB30}'..='\u{AB6F}'
                | '\u{FB00}'..='\u{FB06}'
                | '\u{FF21}'..='\u{FF3A}'
                | '\u{FF41}'..='\u{FF5A}'
                | '\u{10780}'..='\u{107BF}'
                | '\u{1DF00}'..='\u{1DFFF}'
        )
}
