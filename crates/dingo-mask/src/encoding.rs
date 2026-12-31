//! Decodes text files saved as UTF-8, UTF-16 (with BOM), or Turkish Windows-1254 into UTF-8.
//!
//! Files whose encoding is unclear or ambiguous, that contain bytes Windows-1254 does not define,
//! that look like another single-byte code page, or that look like binary data are refused so a
//! mis-decoded name can never slip past masking.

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
        if is_ambiguous_utf8_or_win1254(bytes) {
            return Err(UNCLEAR);
        }
        return Ok(Cow::Borrowed(text));
    }
    if bytes.iter().copied().any(is_binary_byte) {
        return Err(BINARY);
    }
    if bytes
        .iter()
        .copied()
        .any(|byte| byte >= 0x80 && WINDOWS_1254[(byte - 0x80) as usize] == 0)
    {
        return Err(NOT_WIN1254);
    }
    if looks_like_broken_utf8(bytes)
        || bytes
            .iter()
            .copied()
            .any(|byte| byte >= 0x80 && !is_turkish_win1254(byte))
        || has_misplaced_win1254_symbol(bytes)
        || has_mac_turkish_case_pattern(bytes)
    {
        return Err(UNCLEAR);
    }
    Ok(Cow::Owned(decode_windows_1254(bytes)))
}

/// Whether valid UTF-8 `bytes` need a UTF-8 BOM so a later read does not treat them as ambiguous
/// with Turkish Windows-1254.
pub(crate) fn needs_utf8_bom(bytes: &[u8]) -> bool {
    is_ambiguous_utf8_or_win1254(bytes)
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

fn decode_windows_1254(bytes: &[u8]) -> String {
    let mut text = String::with_capacity(bytes.len());
    for &byte in bytes {
        if byte < 0x80 {
            text.push(byte as char);
            continue;
        }
        let code = WINDOWS_1254[(byte - 0x80) as usize];
        let c = char::from_u32(u32::from(code)).expect("table holds Unicode scalar values");
        text.push(c);
    }
    text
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

fn is_turkish_win1254(byte: u8) -> bool {
    is_turkish_win1254_letter(byte) || is_win1254_symbol(byte)
}

fn is_turkish_win1254_letter(byte: u8) -> bool {
    matches!(
        byte,
        0xC2 | 0xC7
            | 0xCE
            | 0xD0
            | 0xD6
            | 0xDB
            | 0xDC
            | 0xDD
            | 0xDE
            | 0xE2
            | 0xE7
            | 0xEE
            | 0xF0
            | 0xF6
            | 0xFB
            | 0xFC
            | 0xFD
            | 0xFE
    )
}

fn is_win1254_symbol(byte: u8) -> bool {
    matches!(
        byte,
        0x80 | 0x82
            | 0x84
            | 0x85
            | 0x89
            | 0x8B
            | 0x91..=0x97
            | 0x99
            | 0x9B
            | 0xA0
            | 0xA3
            | 0xA7
            | 0xA9
            | 0xAB
            | 0xAD
            | 0xAE
            | 0xB0..=0xB3
            | 0xB5..=0xB7
            | 0xBB..=0xBE
            | 0xD7
            | 0xF7
    )
}

fn is_win1254_continuation_symbol(byte: u8) -> bool {
    (0x80..=0xBF).contains(&byte) && is_win1254_symbol(byte)
}

fn is_non_ambiguous_cyrillic_2byte(bytes: &[u8], at: usize) -> bool {
    matches!(
        (bytes.get(at), bytes.get(at + 1)),
        (Some(0xD0), Some(0x90 | 0x95 | 0x98..=0xBF)) | (Some(0xD1), Some(0x80..=0xBF))
    )
}

fn is_letter_byte(byte: u8) -> bool {
    byte.is_ascii_alphabetic() || is_turkish_win1254_letter(byte)
}

fn is_lowercase_letter_byte(byte: u8) -> bool {
    byte.is_ascii_lowercase()
        || matches!(
            byte,
            0xE2 | 0xE7 | 0xEE | 0xF0 | 0xF6 | 0xFB | 0xFC | 0xFD | 0xFE
        )
}

fn is_ambiguous_win1254_pair(bytes: &[u8], at: usize, in_valid_utf8: bool) -> bool {
    let (Some(&lead), Some(&next)) = (bytes.get(at), bytes.get(at + 1)) else {
        return false;
    };
    if !is_win1254_continuation_symbol(next) {
        return false;
    }
    match lead {
        0xC7 | 0xD6 | 0xDC | 0xDD | 0xDE => true,
        0xD0 if !in_valid_utf8
            || matches!(next, 0x80 | 0x82 | 0x84 | 0x85 | 0x91..=0x94 | 0x96 | 0x97) =>
        {
            let prev_cyrillic = at >= 2 && is_non_ambiguous_cyrillic_2byte(bytes, at - 2);
            let next_cyrillic = is_non_ambiguous_cyrillic_2byte(bytes, at + 2);
            !prev_cyrillic && !next_cyrillic
        }
        0xD7 => {
            let prev_same = at >= 2 && bytes.get(at - 2) == Some(&0xD7);
            let next_same = bytes.get(at + 2) == Some(&0xD7);
            !prev_same && !next_same
        }
        0xDB => {
            let prev_same = at >= 2 && matches!(bytes.get(at - 2), Some(0xD8..=0xDB));
            let next_same = matches!(bytes.get(at + 2), Some(0xD8..=0xDB));
            !prev_same && !next_same
        }
        _ => false,
    }
}

/// Catches valid UTF-8 byte pairs that are also common Turkish Windows-1254 sequences, such as
/// `ALİ’nin` (`DD 92`), `KILIÇ’a` (`C7 92`), `TAŞ’a` (`DE 92`), or `DAĞ’dan` (`D0 92`).
fn is_ambiguous_utf8_or_win1254(bytes: &[u8]) -> bool {
    (0..bytes.len()).any(|at| is_ambiguous_win1254_pair(bytes, at, true))
}

/// Catches damaged, truncated, or mixed UTF-8 across all lead bytes so Turkish text like `Yılmaz`
/// or other UTF-8 names are never silently misread as Windows-1254.
fn looks_like_broken_utf8(bytes: &[u8]) -> bool {
    let mut at = 0;
    while at < bytes.len() {
        let lead = bytes[at];
        if lead == 0xE2 && matches!(bytes.get(at + 1), Some(0x80..=0xBF)) {
            let third = bytes.get(at + 2);
            if third.is_none()
                || (matches!(bytes[at + 1], 0x80..=0x83) && !matches!(third, Some(0x80..=0xBF)))
            {
                return true;
            }
        }
        if lead == 0xF0 && bytes.get(at + 1) == Some(&0x9F) {
            return true;
        }
        let width = match lead {
            0xC2..=0xDF => 2,
            0xE0..=0xEF => 3,
            0xF0..=0xF4 => 4,
            _ => {
                at += 1;
                continue;
            }
        };
        let chunk = at.checked_add(width).and_then(|end| bytes.get(at..end));
        if chunk.is_some_and(|slice| std::str::from_utf8(slice).is_ok()) {
            let allowed = width == 2 && is_ambiguous_win1254_pair(bytes, at, false);
            if !allowed {
                return true;
            }
            at += 2;
            continue;
        }
        at += 1;
    }
    false
}

/// Rejects Windows-1254 symbols sitting inside words where they actually come from another code
/// page such as CP857 (`ö` = `0x94`, `Ö` = `0x99`, `Ç` = `0x80`, `ğ` = `0xA7`) or MacTurkish
/// (`Ö` = `0x85`, `Ç` = `0x82`).
fn has_misplaced_win1254_symbol(bytes: &[u8]) -> bool {
    let is_letter = |at: usize| bytes.get(at).copied().is_some_and(is_letter_byte);
    for (at, &byte) in bytes.iter().enumerate() {
        let prev_letter = at > 0 && is_letter(at - 1);
        let next_letter = is_letter(at + 1);
        let bad = match byte {
            0x84 | 0x8B | 0x91 | 0x93 | 0xAB => prev_letter && next_letter,
            0x94 | 0x99 | 0xA9 | 0xAE | 0x85 | 0xBB | 0x9B => next_letter,
            0x80 | 0x82 | 0xA3 | 0xA7 | 0xB1 | 0xB6 | 0xB7 | 0xBC..=0xBE | 0xF7 => {
                prev_letter || next_letter
            }
            _ => false,
        };
        if bad {
            return true;
        }
    }
    false
}

/// Rejects MacTurkish `ı` (`0xDD`, which is `İ` in Windows-1254) and `ğ` (`0xDB`, which is `Û`
/// in Windows-1254) when they sit inside lowercase/titlecase words.
fn has_mac_turkish_case_pattern(bytes: &[u8]) -> bool {
    for (at, &byte) in bytes.iter().enumerate() {
        if !matches!(byte, 0xDD | 0xDB) {
            continue;
        }
        let prev = at.checked_sub(1).and_then(|i| bytes.get(i)).copied();
        let next = bytes.get(at + 1).copied();
        let prev_lower = prev.is_some_and(is_lowercase_letter_byte);
        let prev_letter = prev.is_some_and(is_letter_byte);
        let next_lower = next.is_some_and(is_lowercase_letter_byte);
        if prev_lower || (prev_letter && next_lower) {
            return true;
        }
    }
    false
}
