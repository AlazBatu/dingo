//! Finds fixed kinds of data in free text: identity numbers, IBANs, phone numbers, e-mail
//! addresses, cards, plates, dates of birth, IDs, network addresses and secrets.
//!
//! Two rules decide whether a span is hidden:
//! 1. The value proves itself (valid checksum or unmistakable format).
//! 2. A Turkish or English clue word stands right before it; then the clue word stays readable and
//!    what follows is hidden even when misspelt or with a wrong checksum.
//!
//! Every scan is bounded so that long runs of digits or words run in linear time.

use std::ops::Range;
use std::sync::LazyLock;

use regex::Regex;

use crate::detect::{Span, Who};
use crate::fold::{self, Word};
use crate::pseudonym::{
    ACCOUNT_NO, BIRTH_DATE, CARD, CONTRACT_NO, CUSTOMER_NO, CVV, EMAIL, IBAN, IMEI, IP, MAC,
    ORDER_NO, PASSPORT, PASSWORD, PHONE, PIN, PLATE, POLICY_NO, REGISTRY_NO, TAX_ID, TCKN, VIN,
};

static EMAILS: LazyLock<Regex> =
    LazyLock::new(|| regex(r"[\w.+%'-]*[\w+%-][@\u{ff20}][\w-]+(?:[.\u{ff0e}][\w-]+)+"));

static OBFUSCATED_EMAIL_PARENS: LazyLock<Regex> = LazyLock::new(|| {
    regex(
        r"(?i)[\w.+%'-]*[\w+%-]\s*(?:[\(\[\{<]\s*(?:at|et|@)\s*[\)\]\}>]|@)\s*[\w-]+(?:\s*(?:[\(\[\{<]\s*(?:nokta|dot|\.)\s*[\)\]\}>]|\s+(?:nokta|dot)\s+|\.)\s*[\w-]+)+",
    )
});

static OBFUSCATED_EMAIL_WORDS: LazyLock<Regex> = LazyLock::new(|| {
    regex(
        r"(?i)[\w.+%'-]*[\w+%-]\s+(?:at|et)\s+[\w-]+(?:\s*(?:[\(\[\{<]\s*(?:nokta|dot|\.)\s*[\)\]\}>]|\s+(?:nokta|dot)\s+|\.)\s*[\w-]+)*(?:\s*(?:[\(\[\{<]\s*(?:nokta|dot)\s*[\)\]\}>]|\s+(?:nokta|dot)\s+)\s*[a-z]{2,15}(?:\.[a-z]{2,6}|\s+[a-z]{2})?\b|\.[a-z]{2,15}(?:\.[a-z]{2,6})?\b)",
    )
});

static EMAIL_AT_BRACKETED_RE: LazyLock<Regex> =
    LazyLock::new(|| regex(r"\s*[\(\[\{<]\s*(?:at|et|@)\s*[\)\]\}>]\s*"));

static EMAIL_DOT_BRACKETED_RE: LazyLock<Regex> =
    LazyLock::new(|| regex(r"\s*[\(\[\{<]\s*(?:nokta|dot|\.)\s*[\)\]\}>]\s*"));

static IPV4_RE: LazyLock<Regex> = LazyLock::new(|| {
    regex(r"\b(?:25[0-5]|2[0-4]\d|1\d\d|[1-9]?\d)(?:\.(?:25[0-5]|2[0-4]\d|1\d\d|[1-9]?\d)){3}\b")
});

static IPV6_RE: LazyLock<Regex> = LazyLock::new(|| {
    regex(
        r"(?i)(?:[0-9a-f]{1,4}:){7}[0-9a-f]{1,4}|(?:[0-9a-f]{1,4}:){1,7}:|(?:[0-9a-f]{1,4}:){1,6}:[0-9a-f]{1,4}|(?:[0-9a-f]{1,4}:){1,5}(?::[0-9a-f]{1,4}){1,2}|(?:[0-9a-f]{1,4}:){1,4}(?::[0-9a-f]{1,4}){1,3}|(?:[0-9a-f]{1,4}:){1,3}(?::[0-9a-f]{1,4}){1,4}|(?:[0-9a-f]{1,4}:){1,2}(?::[0-9a-f]{1,4}){1,5}|[0-9a-f]{1,4}:(?::[0-9a-f]{1,4}){1,6}|:(?::[0-9a-f]{1,4}){1,7}",
    )
});

static MAC_RE: LazyLock<Regex> = LazyLock::new(|| {
    regex(
        r"(?i)\b(?:[0-9a-f]{2}(?::[0-9a-f]{2}){5}|[0-9a-f]{2}(?:-[0-9a-f]{2}){5}|[0-9a-f]{4}\.[0-9a-f]{4}\.[0-9a-f]{4})\b",
    )
});

static IMEI_DASHED_RE: LazyLock<Regex> = LazyLock::new(|| regex(r"\b\d{2}-\d{6}-\d{6}-\d\b"));

static PLATE_SPACED_RE: LazyLock<Regex> = LazyLock::new(|| {
    regex(r"\b(?:0[1-9]|[1-7]\d|8[01])[ \u{a0}-]{1,2}([A-PR-VYZ]{1,3})[ \u{a0}-]{1,2}(\d{2,5})\b")
});

static PLATE_JOINED_RE: LazyLock<Regex> =
    LazyLock::new(|| regex(r"\b(?:0[1-9]|[1-7]\d|8[01])([A-PR-VYZ]{2,3})(\d{2,4})\b"));

static VIN_RE: LazyLock<Regex> = LazyLock::new(|| regex(r"\b[A-HJ-NPR-Z0-9]{17}\b"));

fn regex(pattern: &str) -> Regex {
    Regex::new(pattern).expect("the pattern is constant")
}

/// Turkish acronyms, currencies, months and units that must not be read as a license plate without a clue.
const NOT_PLATE_LETTERS: &[&str] = &[
    "AC", "AD", "ADT", "AG", "AGU", "AMP", "API", "APR", "ARA", "ATM", "AUG", "AVG", "AY", "BIC",
    "BIN", "BL", "BOX", "CD", "CEO", "CFO", "CLI", "CM", "CPU", "CRM", "CSV", "CTO", "CVC", "CVV",
    "DA", "DB", "DC", "DEC", "DK", "DM", "DNS", "DOC", "DPI", "DR", "EK", "EKI", "ERP", "ETA",
    "EUR", "EYL", "FAQ", "FEB", "FK", "FPS", "GB", "GBP", "GPU", "GR", "GUN", "HAZ", "HDD", "HF",
    "HP", "HR", "HZ", "ID", "INV", "IP", "IT", "JAN", "JPG", "JUL", "JUN", "KAS", "KB", "KDV",
    "KG", "KM", "KOD", "KPI", "KT", "KV", "KVA", "LAN", "LB", "LBS", "LOT", "LT", "MAH", "MAR",
    "MAX", "MB", "MD", "MH", "MIN", "ML", "MLY", "MM", "MN", "MS", "MT", "MAY", "NIS", "NO", "NOV",
    "NUM", "OCA", "OCT", "OK", "ORD", "OTP", "OTV", "OZ", "OZS", "PCS", "PDF", "PIN", "PK", "PM",
    "PNG", "PO", "POS", "PPT", "PR", "PS", "PSI", "PT", "PX", "QTY", "RAM", "REF", "REV", "ROI",
    "RPM", "SA", "SDK", "SEP", "SET", "SF", "SGK", "SK", "SKU", "SLA", "SMS", "SN", "SQL", "SS",
    "SSD", "SSH", "SSL", "ST", "SUB", "SVG", "TAX", "TB", "TC", "TEM", "TL", "TLS", "TRY", "TV",
    "TXT", "URL", "USB", "USD", "VA", "VAT", "VD", "VER", "VKN", "XLS", "XML", "YIL", "ZIP",
];

/// Words before a bare `x.x.x.x` that mark a software version or document clause, not an IP.
const NOT_IP_PREV_WORDS: &[&str] = &[
    "bolum", "build", "derleme", "fikra", "madde", "release", "rev", "revizyon", "surum", "v",
    "ver", "version", "versiyon",
];

/// Words before a bare spaced plate that mark a clause, address, model or code, not a plate.
const NOT_PLATE_PREV_WORDS: &[&str] = &[
    "blok", "bolum", "cari", "daire", "fatura", "hesap", "kat", "kod", "kodu", "koli", "kutu",
    "lot", "madde", "model", "musteri", "paket", "parti", "police", "ref", "referans", "satir",
    "sayfa", "seri", "sinif", "siparis", "sozlesme", "sube", "surum", "tip", "version", "versiyon",
];

/// Common email TLDs allowed when matching unbracketed `a et b nokta tld` obfuscated addresses.
const COMMON_TLDS: &[&str] = &[
    "academy",
    "ae",
    "aero",
    "agency",
    "ai",
    "al",
    "am",
    "ankara",
    "app",
    "ar",
    "asia",
    "at",
    "au",
    "auto",
    "az",
    "ba",
    "bank",
    "be",
    "bg",
    "bh",
    "biz",
    "blog",
    "br",
    "by",
    "ca",
    "cat",
    "cc",
    "center",
    "ch",
    "cl",
    "cloud",
    "club",
    "cn",
    "co",
    "com",
    "company",
    "consulting",
    "coop",
    "cy",
    "cz",
    "de",
    "design",
    "dev",
    "digital",
    "dk",
    "dz",
    "edu",
    "ee",
    "eg",
    "email",
    "energy",
    "es",
    "eu",
    "example",
    "fi",
    "finance",
    "fm",
    "food",
    "fr",
    "ge",
    "gg",
    "global",
    "gov",
    "gr",
    "group",
    "health",
    "hk",
    "hotel",
    "hr",
    "hu",
    "ie",
    "il",
    "in",
    "info",
    "insurance",
    "int",
    "io",
    "istanbul",
    "it",
    "jobs",
    "jo",
    "jp",
    "ke",
    "kg",
    "kr",
    "kw",
    "kz",
    "law",
    "lb",
    "life",
    "link",
    "live",
    "local",
    "logistics",
    "lt",
    "lu",
    "lv",
    "ly",
    "ma",
    "mail",
    "md",
    "me",
    "med",
    "media",
    "mil",
    "mk",
    "mobi",
    "mt",
    "mx",
    "my",
    "name",
    "net",
    "news",
    "ng",
    "nl",
    "no",
    "nz",
    "om",
    "online",
    "org",
    "page",
    "ph",
    "pl",
    "press",
    "pro",
    "pt",
    "qa",
    "ro",
    "rs",
    "ru",
    "sa",
    "school",
    "se",
    "services",
    "sg",
    "shop",
    "si",
    "site",
    "sk",
    "software",
    "solutions",
    "space",
    "store",
    "studio",
    "systems",
    "team",
    "tech",
    "tel",
    "test",
    "th",
    "tj",
    "tm",
    "tn",
    "to",
    "today",
    "tr",
    "travel",
    "tv",
    "tw",
    "ua",
    "uk",
    "us",
    "uz",
    "vn",
    "wiki",
    "work",
    "world",
    "xyz",
    "za",
    "zone",
];

/// Turkish words that follow `et` in prose (`kontrol et`, `dikkat et`, etc.) rather than an email local-part.
const TR_LIGHT_VERB_PREFIXES: &[&str] = &[
    "beyan", "dahil", "devam", "dikkat", "fark", "hareket", "haric", "hitap", "iade", "icra",
    "ifade", "ihlal", "ihmal", "ikame", "ikna", "ilan", "imal", "imha", "imza", "intikal", "iptal",
    "isaret", "istifa", "itiraz", "izah", "kabul", "kayit", "kontrol", "merak", "mesgul",
    "muayene", "muhafaza", "not", "onay", "red", "rica", "sevk", "sohbet", "soz", "tabi",
    "tahakkuk", "tahliye", "tahmin", "takip", "talep", "tamir", "tarif", "tasdik", "tavsiye",
    "tayin", "teblig", "tedarik", "teklif", "tercih", "terk", "tesekkur", "teslim", "tespit",
    "teyit", "yardim", "ziyaret",
];

/// Words that mark an amount, quantity or time unit rather than an identifier.
const UNIT_WORDS: &[&str] = &[
    "tl",
    "try",
    "lira",
    "lirasi",
    "kurus",
    "usd",
    "dolar",
    "eur",
    "euro",
    "gbp",
    "sterlin",
    "adet",
    "tane",
    "paket",
    "koli",
    "kutu",
    "parca",
    "kg",
    "gr",
    "gram",
    "ton",
    "lt",
    "litre",
    "ml",
    "cm",
    "mm",
    "km",
    "mt",
    "metre",
    "m2",
    "m3",
    "gun",
    "gundur",
    "gunluk",
    "hafta",
    "haftalik",
    "ay",
    "aylik",
    "aydir",
    "yil",
    "yili",
    "yilinda",
    "yilina",
    "yillar",
    "yilindan",
    "yillari",
    "yillik",
    "sene",
    "senesinde",
    "donem",
    "donemi",
    "doneminde",
    "saat",
    "saatlik",
    "dakika",
    "dk",
    "sn",
    "saniye",
    "kisi",
    "kisilik",
    "calisan",
    "musteri",
    "puan",
    "yuzde",
    "oran",
    "kat",
    "faiz",
    "taksit",
    "sayfa",
    "satir",
    "dosya",
    "sube",
    "amp",
    "amper",
    "volt",
    "watt",
    "kw",
    "mw",
    "mah",
    "ma",
    "hz",
    "khz",
    "mhz",
    "ghz",
    "kbps",
    "mbps",
    "gbps",
    "kb",
    "mb",
    "gb",
    "tb",
    "px",
    "dpi",
    "fps",
    "rpm",
    "psi",
    "bar",
    "kcal",
    "derece",
    "bin",
    "milyon",
    "milyar",
    "daire",
    "blok",
    "mahalle",
    "sinif",
];

/// Finds all fixed kinds of data in `text`. Results can overlap; callers join them by length.
pub fn patterns(text: &str) -> Vec<Span> {
    let mut spans = Vec::new();
    let mut add = |range: Range<usize>, label: &str| {
        spans.push(Span {
            range,
            label: label.to_owned(),
            who: Who::New,
        });
    };

    if text.contains([' ', '\t', '\n', '\r', ':', '=']) {
        let tokens = fold::words(text);
        clue_spans(text, &tokens, &mut add);
        post_clue_spans(text, &tokens, &mut add);
        post_clue_date_spans(text, &tokens, &mut add);
        word_number_spans(text, &tokens, &mut add);
    }

    email_spans(text, &mut add);
    numeric_and_iban_spans(text, &mut add);
    network_and_code_spans(text, &mut add);

    spans
}

/// Canonical comparison key for pattern labels so that two spellings of one value share one
/// pseudonym (`_014` and `_014v2`). Returns `None` for labels that use `alias::identity_key`.
pub fn value_key(value: &str, label: &str) -> Option<String> {
    match label {
        TCKN => {
            let digits = extract_canonical_digits(value, true);
            (!digits.is_empty()).then(|| digits.trim_start_matches('0').to_owned())
        }
        PHONE => {
            let digits = extract_canonical_digits(value, false);
            if digits.is_empty() {
                return None;
            }
            let number = digits.trim_start_matches('0');
            let key = match number.strip_prefix("90") {
                Some(rest) if rest.trim_start_matches('0').len() == 10 => {
                    rest.trim_start_matches('0')
                }
                _ => number,
            };
            Some(key.to_owned())
        }
        IBAN => Some(canonical_iban(value)),
        EMAIL => Some(canonical_email(value)),
        TAX_ID => {
            let digits = extract_canonical_digits(value, true);
            (!digits.is_empty()).then_some(digits)
        }
        CARD | IMEI => {
            let digits = extract_canonical_digits(value, false);
            (!digits.is_empty()).then_some(digits)
        }
        MAC => {
            let hex: String = value
                .chars()
                .filter_map(|c| {
                    ascii_digit(c)
                        .map(|d| char::from(b'0' + d))
                        .or_else(|| c.is_ascii_hexdigit().then(|| c.to_ascii_lowercase()))
                })
                .collect();
            (!hex.is_empty()).then_some(hex)
        }
        BIRTH_DATE => canonical_date(value),
        PLATE | PASSPORT | VIN | CUSTOMER_NO | CONTRACT_NO | POLICY_NO | ORDER_NO | ACCOUNT_NO
        | REGISTRY_NO => {
            let mut key = String::new();
            for c in value.chars() {
                if let Some(d) = ascii_digit(c) {
                    key.push(char::from(b'0' + d));
                } else if c.is_alphanumeric() {
                    key.extend(fold::plain(c));
                }
            }
            (!key.is_empty()).then_some(key)
        }
        IP => Some(canonical_ip(value)),
        PASSWORD => Some(value.trim().to_owned()),
        PIN | CVV => {
            let digits = extract_canonical_digits(value, false);
            (!digits.is_empty()).then_some(digits)
        }
        _ => None,
    }
}

fn canonical_iban(value: &str) -> String {
    let trimmed = value.trim();
    let has_real_digit = trimmed.chars().any(|c| ascii_digit(c).is_some());
    if !has_real_digit {
        // Spoken/word-number IBAN (optionally prefixed with a 2-letter country code).
        let tokens = fold::words(trimmed);
        if !tokens.is_empty() {
            let (prefix, start_idx) = if tokens[0].folded.len() == 2
                && tokens[0].folded.bytes().all(|b| b.is_ascii_alphabetic())
            {
                (tokens[0].folded.as_str(), 1)
            } else {
                ("", 0)
            };
            if let Some((_, digits, count)) = parse_tr_word_run(trimmed, &tokens, start_idx) {
                if start_idx + count == tokens.len() {
                    if prefix.is_empty() && digits.len() == 22 {
                        if let Some(cc) = tr_iban_check_digits(&digits) {
                            return format!("tr{}{}{digits}", char::from(cc[0]), char::from(cc[1]));
                        }
                    }
                    if prefix.is_empty() && digits.len() == 24 {
                        let cand = format!("TR{digits}");
                        if has_iban_checksum(cand.as_bytes()) {
                            return format!("tr{digits}");
                        }
                    }
                    return format!("{prefix}{digits}");
                }
            }
        }
    }
    let mut signs = String::new();
    for c in trimmed.chars() {
        if let Some(d) = ascii_digit(c) {
            signs.push(char::from(b'0' + d));
        } else if has_real_digit
            && matches!(c, 'O' | 'o')
            && signs.len() >= 2
            && signs.starts_with("tr")
        {
            signs.push('0');
        } else if c.is_ascii_alphabetic() {
            signs.push(c.to_ascii_lowercase());
        } else if c.is_alphanumeric() {
            signs.extend(fold::plain(c));
        }
    }
    if signs.len() == 22 && signs.bytes().all(|b| b.is_ascii_digit()) {
        if let Some(cc) = tr_iban_check_digits(&signs) {
            return format!("tr{}{}{signs}", char::from(cc[0]), char::from(cc[1]));
        }
    }
    if signs.len() == 24 && signs.bytes().all(|b| b.is_ascii_digit()) {
        let cand = format!("TR{signs}");
        if has_iban_checksum(cand.as_bytes()) {
            return format!("tr{signs}");
        }
    }
    signs.trim_start_matches('0').to_owned()
}

fn canonical_ip(value: &str) -> String {
    let trimmed = value.trim();
    if let Ok(v4) = trimmed.parse::<std::net::Ipv4Addr>() {
        return v4.to_string();
    }
    if let Ok(v6) = trimmed.parse::<std::net::Ipv6Addr>() {
        return v6.to_string();
    }
    trimmed.to_ascii_lowercase()
}

fn email_spans(text: &str, add: &mut impl FnMut(Range<usize>, &str)) {
    if text.contains('@') || text.contains('\u{ff20}') {
        for found in EMAILS.find_iter(text) {
            add(found.range(), EMAIL);
        }
    }
    if text.contains(['(', '[', '{', '<', '@']) {
        for found in OBFUSCATED_EMAIL_PARENS.find_iter(text) {
            add(found.range(), EMAIL);
        }
    }
    if text.contains(' ') {
        for found in OBFUSCATED_EMAIL_WORDS.find_iter(text) {
            if let Some(range) = obfuscated_email_word_range(text, found) {
                add(range, EMAIL);
            }
        }
    }
}

fn obfuscated_email_word_range(text: &str, found: regex::Match<'_>) -> Option<Range<usize>> {
    let matched = found.as_str();
    let has_dot_tld = matched.contains('.')
        && matched
            .rsplit('.')
            .next()
            .is_some_and(|t| COMMON_TLDS.contains(&t.to_ascii_lowercase().as_str()));
    let has_bracketed = matched.contains(['(', '[', '{', '<']);
    let mut words: Vec<&str> = matched.split_whitespace().collect();
    if !has_dot_tld && words.len() < 4 {
        return None;
    }
    // Trim a trailing 2-letter prose word (like `ve` or `bu`) if `nokta com` was followed by it.
    let mut end = found.end();
    if words.len() >= 6 && !has_bracketed && !matched.contains('.') {
        let tail = words[words.len() - 1].to_ascii_lowercase();
        let prev_tail = words[words.len() - 2].to_ascii_lowercase();
        if prev_tail != "nokta"
            && prev_tail != "dot"
            && (!matches!(
                prev_tail.as_str(),
                "com" | "org" | "net" | "edu" | "gov" | "co" | "ac" | "biz" | "info"
            ) || matches!(
                tail.as_str(),
                "ve" | "bu" | "su" | "da" | "de" | "mi" | "ki" | "en" | "az" | "ek"
            ))
            && matched.ends_with(words[words.len() - 1])
        {
            end = found.end() - words[words.len() - 1].len();
            while end > found.start() && text.as_bytes()[end - 1].is_ascii_whitespace() {
                end -= 1;
            }
            words.pop();
        }
    }
    if !has_bracketed {
        // Reject Turkish compound verb phrases (`kontrol et ...`).
        let is_tr_et = words.len() >= 2
            && words[1].eq_ignore_ascii_case("et")
            && TR_LIGHT_VERB_PREFIXES.contains(&fold::loose(words[0]).as_str());
        if is_tr_et {
            return None;
        }
        let last_tok = words
            .last()
            .copied()
            .unwrap_or("")
            .rsplit('.')
            .next()
            .unwrap_or("")
            .to_ascii_lowercase();
        if !COMMON_TLDS.contains(&last_tok.as_str()) {
            return None;
        }
    }
    Some(found.start()..end)
}

fn canonical_email(value: &str) -> String {
    let normalized: String = value
        .trim()
        .chars()
        .map(|c| match c {
            '\u{ff20}' => '@',
            '\u{ff0e}' => '.',
            other => other,
        })
        .collect();
    let mut s = fold::loose(&normalized);
    s = EMAIL_AT_BRACKETED_RE.replace_all(&s, "@").into_owned();
    s = EMAIL_DOT_BRACKETED_RE.replace_all(&s, ".").into_owned();
    // Replace word forms only when `@` is not yet present.
    if !s.contains('@') {
        for sep in [" at ", " et "] {
            if let Some(pos) = s.find(sep) {
                s.replace_range(pos..pos + sep.len(), "@");
                break;
            }
        }
    }
    for sep in [" nokta ", " dot "] {
        s = s.replace(sep, ".");
    }
    s.chars().filter(|c| !c.is_whitespace()).collect()
}

fn numeric_and_iban_spans(text: &str, add: &mut impl FnMut(Range<usize>, &str)) {
    if !text.bytes().any(|b| b.is_ascii_digit() || b == 0xef) {
        return;
    }
    for (at, c) in text.char_indices() {
        let Some(digit) = ascii_digit(c) else {
            continue;
        };

        // IBAN check: two ASCII country letters directly before the first two check digits.
        if let Some(start) = at.checked_sub(2) {
            if let Some(bytes) = text.as_bytes().get(start..at) {
                if bytes[0].is_ascii_alphabetic() && bytes[1].is_ascii_alphabetic() {
                    let country = [bytes[0].to_ascii_uppercase(), bytes[1].to_ascii_uppercase()];
                    if let Some(length) = iban_length(country, &text[start..]) {
                        add(start..start + length, IBAN);
                    }
                }
            }
        }

        let prev_char = text[..at].chars().next_back();
        let prev_is_digit = prev_char.is_some_and(|p| ascii_digit(p).is_some());
        if prev_is_digit {
            continue;
        }

        // Fast skip for isolated single digits glued to letters (e.g. `Ali2Kaya7`).
        let next = text[at + c.len_utf8()..].chars().next();
        if next
            .is_some_and(|n| n.is_alphabetic() && !matches!(n, 'O' | 'o' | '\u{ff2f}' | '\u{ff4f}'))
        {
            continue;
        }

        // Turkish TCKN: 11 digits with valid checksum, allowing full-width, O-for-zero, and
        // separators between digits.
        if digit != 0 {
            if let Some(end) = tckn_end(text, at) {
                add(at..end, TCKN);
            }
        }

        // Payment card: 13..=19 digits with known network prefix and valid Luhn checksum.
        if let Some(end) = card_end(text, at) {
            add(at..end, CARD);
        }

        // Standalone Turkish BBAN (22 digits) or TR IBAN without `TR` (24 digits passing mod-97).
        if let Some(end) = bare_tr_iban_end(text, at, digit) {
            add(at..end, IBAN);
        }

        // Phone number (Turkish or international).
        if let Some(range) = phone(text, at) {
            add(range, PHONE);
        }
    }
}

fn network_and_code_spans(text: &str, add: &mut impl FnMut(Range<usize>, &str)) {
    let has_digit = text.bytes().any(|b| b.is_ascii_digit());
    let has_dot = text.contains('.');
    let has_colon = text.contains(':');
    let has_dash = text.contains('-');
    let has_space = text.contains(' ');

    if has_digit && has_dot {
        for found in IPV4_RE.find_iter(text) {
            let start = found.start();
            let end = found.end();
            let before = text[..start].chars().next_back();
            let after = text[end..].chars().next();
            if after == Some('.') && text[end + 1..].starts_with(|c: char| c.is_ascii_digit()) {
                continue;
            }
            if before == Some('.') {
                continue;
            }
            // Skip software versions like `v1.2.3.4`, `V 1.2.3.4`, `sürüm 1.2.3.4` or `madde 1.2.3.4`,
            // while keeping CSV rows (`192.168.1.42,8080`) and obvious RFC1918/loopback IPs masked.
            if followed_by_decimal_currency(text, end) {
                continue;
            }
            let is_private_or_large_ip = is_private_or_large_ipv4(found.as_str());
            let before_trimmed = text[..start].trim_end_matches([' ', '\u{a0}']);
            if !is_private_or_large_ip && before_trimmed.ends_with(['v', 'V']) {
                let prev = before_trimmed[..before_trimmed.len() - 1]
                    .chars()
                    .next_back();
                if prev.is_none_or(|c| !c.is_alphanumeric()) {
                    continue;
                }
            }
            if !is_private_or_large_ip {
                if let Some(prev_word) = prev_word_folded(text, start) {
                    if NOT_IP_PREV_WORDS.contains(&prev_word.as_str()) {
                        continue;
                    }
                }
            }
            add(found.range(), IP);
        }
    }

    if has_colon {
        for found in IPV6_RE.find_iter(text) {
            let matched = found.as_str();
            // Require `::` or at least 4 colon-separated groups and valid boundaries.
            let colons = matched.bytes().filter(|&b| b == b':').count();
            if !(matched.contains("::") || colons >= 7) {
                continue;
            }
            if matched.len() < 3 || matched == "::" {
                continue;
            }
            // Reject standalone hex-word tokens like `::add` or `::dead` that are not IPv6 literals.
            if !matched.bytes().any(|b| b.is_ascii_digit()) && colons < 3 {
                continue;
            }
            let before = text[..found.start()].chars().next_back();
            let after = text[found.end()..].chars().next();
            if before.is_some_and(|c| c.is_ascii_alphanumeric() || c == ':')
                || after.is_some_and(|c| c.is_ascii_alphanumeric() || c == ':')
            {
                continue;
            }
            add(found.range(), IP);
        }
    }

    if has_colon || has_dash || has_dot {
        for found in MAC_RE.find_iter(text) {
            let start = found.start();
            let end = found.end();
            let before_continues = {
                let mut prev = text[..start].chars().rev();
                prev.next()
                    .is_some_and(|sep| matches!(sep, ':' | '-' | '.'))
                    && prev.next().is_some_and(|c| c.is_ascii_hexdigit())
            };
            let after_continues = {
                let mut next = text[end..].chars();
                next.next()
                    .is_some_and(|sep| matches!(sep, ':' | '-' | '.'))
                    && next.next().is_some_and(|c| c.is_ascii_hexdigit())
            };
            if before_continues || after_continues {
                continue;
            }
            add(found.range(), MAC);
        }
    }

    if has_digit && has_dash {
        for found in IMEI_DASHED_RE.find_iter(text) {
            let digits: Vec<u8> = found
                .as_str()
                .bytes()
                .filter(u8::is_ascii_digit)
                .map(|b| b - b'0')
                .collect();
            if is_luhn(&digits) {
                add(found.range(), IMEI);
            }
        }
    }

    if has_digit && (has_space || has_dash) {
        for caps in PLATE_SPACED_RE.captures_iter(text) {
            let whole = caps.get(0).unwrap();
            let letters = caps.get(1).unwrap().as_str();
            let digits = caps.get(2).unwrap().as_str();
            if valid_strict_plate(letters, digits)
                && !followed_by_unit(text, whole.end())
                && !prev_word_folded(text, whole.start())
                    .is_some_and(|w| NOT_PLATE_PREV_WORDS.contains(&w.as_str()))
                && !(letters.len() == 1
                    && digits.len() == 4
                    && (digits.starts_with("19") || digits.starts_with("20")))
            {
                add(whole.range(), PLATE);
            }
        }
    }

    if has_digit && text.bytes().any(|b| b.is_ascii_uppercase()) {
        for caps in PLATE_JOINED_RE.captures_iter(text) {
            let whole = caps.get(0).unwrap();
            let letters = caps.get(1).unwrap().as_str();
            let digits = caps.get(2).unwrap().as_str();
            let prefixed_code = {
                let mut prev = text[..whole.start()].chars().rev();
                prev.next() == Some('-') && prev.next().is_some_and(char::is_alphanumeric)
            };
            if !prefixed_code
                && valid_strict_plate(letters, digits)
                && !followed_by_unit(text, whole.end())
            {
                add(whole.range(), PLATE);
            }
        }

        for found in VIN_RE.find_iter(text) {
            let s = found.as_str();
            let has_d = s.bytes().any(|b| b.is_ascii_digit());
            let has_l = s.bytes().any(|b| b.is_ascii_alphabetic());
            if has_d && has_l && is_vin_checksum(s.as_bytes()) {
                add(found.range(), VIN);
            }
        }
    }
}

fn valid_strict_plate(letters: &str, digits: &str) -> bool {
    if NOT_PLATE_LETTERS.contains(&letters) {
        return false;
    }
    match letters.len() {
        1 => (4..=5).contains(&digits.len()),
        2 => (3..=4).contains(&digits.len()),
        3 => (2..=3).contains(&digits.len()),
        _ => false,
    }
}

fn ascii_digit(c: char) -> Option<u8> {
    match c {
        '0'..='9' => Some(c as u8 - b'0'),
        '\u{ff10}'..='\u{ff19}' => Some((c as u32 - 0xff10) as u8),
        _ => None,
    }
}

fn digit_or_o(c: char) -> Option<(u8, bool)> {
    if let Some(d) = ascii_digit(c) {
        Some((d, false))
    } else if matches!(c, 'O' | 'o' | '\u{ff2f}' | '\u{ff4f}') {
        Some((0, true))
    } else {
        None
    }
}

fn is_digit_sep(c: char) -> bool {
    matches!(
        c,
        ' ' | '\u{a0}'
            | '\u{202f}'
            | '\t'
            | '\r'
            | '\n'
            | '-'
            | '–'
            | '—'
            | '.'
            | '_'
            | '\u{200b}'
            | '\u{200c}'
            | '\u{200d}'
            | '\u{ad}'
    )
}

/// Scans an 11-digit TCKN starting at `at`, permitting full-width digits, `O`/`o` for zero
/// (when mixed with at least 3 real digits), and separators of up to 2 characters.
fn tckn_end(text: &str, at: usize) -> Option<usize> {
    let mut digits = [0u8; 11];
    let mut count = 0usize;
    let mut real_digits = 0usize;
    let mut gap = 0usize;
    let mut end = at;

    for (offset, c) in text[at..].char_indices() {
        if let Some((d, is_o)) = digit_or_o(c) {
            if count == 11 {
                // Another digit immediately after 11 digits means this is a longer number.
                return if gap == 0 { None } else { break };
            }
            digits[count] = d;
            count += 1;
            if !is_o {
                real_digits += 1;
            }
            end = at + offset + c.len_utf8();
            gap = 0;
        } else if (is_digit_sep(c) || c == '/') && gap < 4 && count < 11 {
            gap += 1;
        } else {
            break;
        }
    }

    if count != 11 || real_digits < 2 || !is_tckn(&digits) {
        return None;
    }
    // Reject if another digit touches the end with no separator.
    if text[end..]
        .chars()
        .next()
        .is_some_and(|c| ascii_digit(c).is_some())
    {
        return None;
    }
    // Avoid grabbing trailing letters of a word if the last char was `O`.
    if text[..end].ends_with(['O', 'o', '\u{ff2f}', '\u{ff4f}'])
        && text[end..].chars().next().is_some_and(char::is_alphabetic)
    {
        return None;
    }
    if followed_by_amount_unit(text, end) {
        return None;
    }
    Some(end)
}

/// Scans a payment card number starting at `at`.
fn card_end(text: &str, at: usize) -> Option<usize> {
    let mut digits = [0u8; 20];
    let mut ends = [0usize; 20];
    let mut apart = [false; 20];
    let mut count = 0usize;
    let mut gap = 0usize;
    let mut has_dot = false;
    let mut overflow_after_gap = false;

    for (offset, c) in text[at..].char_indices() {
        if let Some(d) = ascii_digit(c) {
            if count == 20 {
                if gap > 0 {
                    overflow_after_gap = true;
                    break;
                }
                return None;
            }
            digits[count] = d;
            ends[count] = at + offset + c.len_utf8();
            apart[count] = gap > 0;
            count += 1;
            gap = 0;
        } else if matches!(c, ' ' | '\u{a0}' | '\u{202f}' | '-' | '–' | '—')
            && gap < 4
            && count < 20
        {
            gap += 1;
        } else if c == '.' && gap == 0 && count < 20 {
            has_dot = true;
            gap += 1;
        } else {
            break;
        }
    }

    if count < 13 {
        return None;
    }
    // Amounts like `1.234.567.890.123` rarely look like cards; require no decimal comma right after.
    let last_end = ends[count - 1];
    if !overflow_after_gap && text[last_end..].starts_with(',') && has_dot {
        return None;
    }
    // Require the scan to stop at a digit boundary (not inside a 20+ digit run).
    if !overflow_after_gap
        && text[last_end..]
            .chars()
            .next()
            .is_some_and(|c| ascii_digit(c).is_some())
    {
        return None;
    }
    // Try exact length if all grouped cleanly.
    if count <= 19
        && !overflow_after_gap
        && is_card_digits(&digits[..count])
        && (!has_dot || is_card_grouping(&apart[..count]))
    {
        return Some(last_end);
    }
    // If trailing digits belonged to another token after a separator (e.g.
    // "4111 1111 1111 1111 2027"), check valid card lengths ending at a group boundary.
    for len in [19, 16, 15, 14, 13] {
        if len < count && apart[len] && is_card_digits(&digits[..len]) {
            return Some(ends[len - 1]);
        }
    }
    None
}

fn is_card_grouping(apart: &[bool]) -> bool {
    let gaps: Vec<usize> = (1..apart.len()).filter(|&i| apart[i]).collect();
    gaps.is_empty() || gaps == [4, 8, 12] || gaps == [4, 10] || gaps == [4, 8, 12, 16]
}

fn is_card_digits(digits: &[u8]) -> bool {
    if !(13..=19).contains(&digits.len()) {
        return false;
    }
    let d0 = digits[0];
    let d2 = d0 * 10 + digits[1];
    let d3 = d2 as u16 * 10 + digits[2] as u16;
    let d4 = d3 * 10 + digits[3] as u16;
    let d6 = d4 as u32 * 100 + (digits[4] * 10 + digits[5]) as u32;
    let known_prefix = d0 == 4
        || (50..=58).contains(&d2)
        || (2221..=2720).contains(&d4)
        || matches!(d2, 34 | 36 | 37 | 38 | 39 | 62 | 65 | 67)
        || (300..=305).contains(&d3)
        || (644..=649).contains(&d3)
        || (3528..=3589).contains(&d4)
        || matches!(d4, 6011 | 6304 | 9792)
        || (622_126..=622_925).contains(&d6);
    known_prefix && is_luhn(digits)
}

/// Matches a Turkish IBAN without `TR`:
/// - 22-digit BBAN strictly grouped as `4-4-4-4-4-2` starting with `0`.
/// - 24-digit check+BBAN (grouped or joined) with bank reserve digits `00` passing TR mod-97.
fn bare_tr_iban_end(text: &str, at: usize, first_digit: u8) -> Option<usize> {
    let mut digits = [0u8; 24];
    let mut apart = [false; 24];
    let mut count = 0usize;
    let mut gap = 0usize;
    let mut end = at;

    for (offset, c) in text[at..].char_indices() {
        if let Some(d) = ascii_digit(c) {
            if count == 24 {
                return None;
            }
            digits[count] = d;
            apart[count] = gap > 0;
            count += 1;
            end = at + offset + c.len_utf8();
            gap = 0;
        } else if matches!(c, ' ' | '\u{a0}' | '\u{202f}' | '-') && gap < 2 && count < 24 {
            gap += 1;
        } else {
            break;
        }
    }

    if text[end..]
        .chars()
        .next()
        .is_some_and(|c| ascii_digit(c).is_some())
    {
        return None;
    }

    if count == 22 && first_digit == 0 {
        let gaps: Vec<usize> = (1..22).filter(|&i| apart[i]).collect();
        return (gaps == [4, 8, 12, 16, 20]).then_some(end);
    }

    if count == 24 && digits[2] == 0 && digits[3] == 0 {
        let mut cand = [0u8; 26];
        cand[0] = b'T';
        cand[1] = b'R';
        for i in 0..24 {
            cand[2 + i] = b'0' + digits[i];
        }
        if has_iban_checksum(&cand) {
            return Some(end);
        }
    }

    None
}

#[derive(Clone, Copy)]
struct Digit {
    value: u8,
    end: usize,
    /// Whether something stands between it and the digit before.
    apart: bool,
}

/// The phone number whose first digit is at `at`.
fn phone(text: &str, at: usize) -> Option<Range<usize>> {
    let mut digits = [Digit {
        value: 0,
        end: 0,
        apart: false,
    }; 20];
    let mut count = 0usize;
    let mut gap = 0usize;
    for (index, c) in text[at..].char_indices() {
        if let Some(d) = ascii_digit(c) {
            if count == 20 {
                break;
            }
            digits[count] = Digit {
                value: b'0' + d,
                end: at + index + c.len_utf8(),
                apart: gap > 0,
            };
            count += 1;
            gap = 0;
        } else if " \u{a0}\u{202f}\t().-/".contains(c) && gap < 3 && count < 20 {
            gap += 1;
        } else {
            break;
        }
    }
    let digits = &digits[..count];
    if digits.len() < 8 {
        return None;
    }
    let before = text[..at].strip_suffix(' ').unwrap_or(&text[..at]);
    let has_plus = before.ends_with('+');
    let length = turkish_length(digits).or_else(|| foreign_length(digits, has_plus))?;
    let end = digits[length - 1].end;
    if followed_by_amount_unit(text, end) {
        return None;
    }
    let mut start = if has_plus { before.len() - 1 } else { at };
    if text[..start].ends_with('(') && text[start..end].contains(')') {
        start -= 1;
    }
    Some(start..end)
}

/// Ten digits after `0`, `90` or both, or alone in the usual groups (or digit-by-digit for mobile).
fn turkish_length(digits: &[Digit]) -> Option<usize> {
    if digits.len() < 10 {
        return None;
    }
    const PREFIXES: &[&[u8]] = &[b"00900", b"0090", b"900", b"90", b"0", b""];
    PREFIXES.iter().find_map(|prefix| {
        let number = digits.get(prefix.len()..prefix.len() + 10)?;
        let next = digits.get(prefix.len() + 10);
        let prefix_ok = digits[..prefix.len()]
            .iter()
            .zip(*prefix)
            .all(|(d, p)| d.value == *p);
        let fits_prefix = prefix_ok && next.is_none_or(|next| next.apart);
        if !fits_prefix {
            return None;
        }
        let area_ok =
            matches!(number[0].value, b'2'..=b'5' | b'8') && !number[1].apart && !number[2].apart;
        let gaps = |at: &usize| number[*at].apart;
        let is_usual = (1..10).filter(gaps).all(|at| matches!(at, 3 | 6 | 8))
            && ((1..10).any(|at| gaps(&at)) || number[0].value == b'5');
        if area_ok && (!prefix.is_empty() || is_usual) {
            return Some(prefix.len() + 10);
        }
        // Digit-by-digit Turkish mobile: `0 5 3 2 0 0 0 1 4 2 7`.
        let is_mobile = number[0].value == b'5' && matches!(number[1].value, b'0'..=b'6');
        let all_spaced = !prefix.is_empty() && digits[1..prefix.len() + 10].iter().all(|d| d.apart);
        (is_mobile && all_spaced).then_some(prefix.len() + 10)
    })
}

/// 8 to 15 digits after `+` or `00`, up to the end of a group.
fn foreign_length(digits: &[Digit], has_plus: bool) -> Option<usize> {
    let zeros = digits
        .iter()
        .take_while(|digit| digit.value == b'0')
        .count();
    let prefix = match (has_plus, zeros) {
        (true, 0) => 0,
        (false, 2) => 2,
        _ => return None,
    };
    let is_end = |length: &usize| digits.get(*length).is_none_or(|next| next.apart);
    let most = digits.len().min(prefix + 15);
    (prefix + 8..=most).rev().find(is_end)
}

/// The checksum of a Turkish identity number.
fn is_tckn(digits: &[u8]) -> bool {
    let [d1, d2, d3, d4, d5, d6, d7, d8, d9, tenth, eleventh] = *digits else {
        return false;
    };
    if d1 == 0 {
        return false;
    }
    let odd = u32::from(d1 + d3 + d5 + d7 + d9);
    let even = u32::from(d2 + d4 + d6 + d8);
    (odd * 7 + 90 - even) % 10 == u32::from(tenth)
        && (odd + even + u32::from(tenth)) % 10 == u32::from(eleventh)
}

fn is_luhn(digits: &[u8]) -> bool {
    if digits.iter().all(|&d| d == 0) {
        return false;
    }
    let sum: u32 = digits
        .iter()
        .rev()
        .enumerate()
        .map(|(i, &d)| {
            let v = u32::from(d);
            if i % 2 == 1 {
                let dbl = v * 2;
                if dbl > 9 {
                    dbl - 9
                } else {
                    dbl
                }
            } else {
                v
            }
        })
        .sum();
    sum.is_multiple_of(10)
}

fn is_vin_checksum(bytes: &[u8]) -> bool {
    const WEIGHTS: [u32; 17] = [8, 7, 6, 5, 4, 3, 2, 10, 0, 9, 8, 7, 6, 5, 4, 3, 2];
    let mut sum = 0u32;
    for (&b, &w) in bytes.iter().zip(&WEIGHTS) {
        let val = match b {
            b'0'..=b'9' => u32::from(b - b'0'),
            b'A' | b'J' => 1,
            b'B' | b'K' | b'S' => 2,
            b'C' | b'L' | b'T' => 3,
            b'D' | b'M' | b'U' => 4,
            b'E' | b'N' | b'V' => 5,
            b'F' | b'W' => 6,
            b'G' | b'P' | b'X' => 7,
            b'H' | b'Y' => 8,
            b'R' | b'Z' => 9,
            _ => return false,
        };
        sum += val * w;
    }
    let check = sum % 11;
    let expected = if check == 10 {
        b'X'
    } else {
        b'0' + check as u8
    };
    bytes[8] == expected
}

fn iban_country_len(country: [u8; 2]) -> Option<usize> {
    Some(match &country {
        b"NO" => 15,
        b"BE" => 16,
        b"DK" | b"FI" | b"FO" | b"GL" | b"NL" | b"SD" => 18,
        b"MK" => 19,
        b"AT" | b"BA" | b"EE" | b"KZ" | b"LT" | b"LU" | b"MN" | b"XK" => 20,
        b"CH" | b"CR" | b"HR" | b"LI" | b"LV" => 21,
        b"BG" | b"BH" | b"DE" | b"GB" | b"GE" | b"IE" | b"ME" | b"RS" | b"VA" => 22,
        b"AE" | b"GI" | b"IL" | b"IQ" | b"OM" | b"TL" => 23,
        b"AD" | b"CZ" | b"ES" | b"MD" | b"PK" | b"RO" | b"SA" | b"SE" | b"SK" | b"TN" | b"VG" => 24,
        b"LY" | b"PT" | b"ST" => 25,
        b"IS" | b"TR" => 26,
        b"BI" | b"DJ" | b"FR" | b"GR" | b"IT" | b"MC" | b"MR" | b"SM" | b"SO" => 27,
        b"AL" | b"AZ" | b"BY" | b"CY" | b"DO" | b"EG" | b"GT" | b"HN" | b"HU" | b"LB" | b"NI"
        | b"PL" | b"SV" => 28,
        b"BR" | b"PS" | b"QA" | b"UA" => 29,
        b"JO" | b"KW" | b"MU" | b"YE" => 30,
        b"MT" | b"SC" => 31,
        b"LC" => 32,
        b"RU" => 33,
        _ => return None,
    })
}

/// The length of the IBAN at the start of `text`, which begins with `country`. Any signs can stand
/// between its groups, also the end of a line. A Turkish one with a wrong checksum counts too: 24
/// digits after TR are nothing else, and a mistyped one still tells a lot.
fn iban_length(country: [u8; 2], text: &str) -> Option<usize> {
    let length = iban_country_len(country)?;
    let mut signs = [0u8; 34];
    let mut len = 0usize;
    let mut gap = 0usize;
    for (at, c) in text.char_indices() {
        let normalized = if let Some(d) = ascii_digit(c) {
            Some(b'0' + d)
        } else if c.is_ascii_alphanumeric() {
            Some((c as u8).to_ascii_uppercase())
        } else {
            None
        };
        let Some(ch) = normalized else {
            gap += 1;
            if gap > 3 || c.is_alphanumeric() {
                return None;
            }
            continue;
        };
        gap = 0;
        signs[len] = ch;
        len += 1;
        if len == length {
            let end = at + c.len_utf8();
            let next = text[end..].chars().next();
            let ends = !next.is_some_and(|next| ascii_digit(next).is_some());
            let turkish = country == *b"TR" && signs[2..len].iter().all(u8::is_ascii_digit);
            return (ends && (turkish || has_iban_checksum(&signs[..len]))).then_some(end);
        }
    }
    None
}

fn has_iban_checksum(signs: &[u8]) -> bool {
    let (start, rest) = signs.split_at(4);
    let value = rest.iter().chain(start.iter()).fold(0u32, |value, &b| {
        let digit = match b {
            b'0'..=b'9' => u32::from(b - b'0'),
            b'A'..=b'Z' => u32::from(b - b'A') + 10,
            _ => 0,
        };
        (value * if digit < 10 { 10 } else { 100 } + digit) % 97
    });
    value == 1
}

fn tr_iban_check_digits(bban22: &str) -> Option<[u8; 2]> {
    if bban22.len() != 22 || !bban22.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let candidate = format!("TR00{bban22}");
    let (start, rest) = candidate.split_at(4);
    let rem = rest.chars().chain(start.chars()).fold(0u32, |value, c| {
        let digit = c.to_digit(36).unwrap_or(0);
        (value * if digit < 10 { 10 } else { 100 } + digit) % 97
    });
    let cc = 98 - rem;
    Some([b'0' + (cc / 10) as u8, b'0' + (cc % 10) as u8])
}

// ---------------------------------------------------------------------------
// Turkish number words (digit-by-digit and grouped)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TrNum {
    Digit(u8),
    Ten(u8),
    Hundred,
    Thousand,
}

fn tr_num_word(folded: &str) -> Option<TrNum> {
    Some(match folded {
        "sifir" => TrNum::Digit(0),
        "bir" => TrNum::Digit(1),
        "iki" => TrNum::Digit(2),
        "uc" => TrNum::Digit(3),
        "dort" => TrNum::Digit(4),
        "bes" => TrNum::Digit(5),
        "alti" => TrNum::Digit(6),
        "yedi" => TrNum::Digit(7),
        "sekiz" => TrNum::Digit(8),
        "dokuz" => TrNum::Digit(9),
        "on" => TrNum::Ten(10),
        "yirmi" => TrNum::Ten(20),
        "otuz" => TrNum::Ten(30),
        "kirk" => TrNum::Ten(40),
        "elli" => TrNum::Ten(50),
        "altmis" => TrNum::Ten(60),
        "yetmis" => TrNum::Ten(70),
        "seksen" => TrNum::Ten(80),
        "doksan" => TrNum::Ten(90),
        "yuz" => TrNum::Hundred,
        "bin" => TrNum::Thousand,
        _ => return None,
    })
}

/// Parses a run of Turkish number words starting at `tokens[start]`, returning `(end_byte, digits,
/// token_count)`. Handles both digit-by-digit (`bir sıfır sıfır`) and grouped (`beş yüz otuz iki`,
/// `on dört`, `yirmi yedi`). Stops across line or punctuation boundaries when `text` is provided.
fn parse_tr_word_run(text: &str, tokens: &[Word], start: usize) -> Option<(usize, String, usize)> {
    const MAX_TOKENS: usize = 32;
    let mut i = start;
    let mut digits = String::new();
    let limit = (start + MAX_TOKENS).min(tokens.len());
    let breaks_between = |a: usize, b: usize| -> bool {
        if a >= b {
            return false;
        }
        let between = &text[tokens[a].range.end..tokens[b].range.start];
        between.contains(['\n', '\r', '.', ',', ';', '!', '?', ':', '|', '(', ')'])
    };
    let word_at = |idx: usize, prev: usize| -> Option<TrNum> {
        if idx >= limit || breaks_between(prev, idx) {
            return None;
        }
        tr_num_word(&tokens[idx].folded)
    };

    while i < limit {
        if i > start && breaks_between(i - 1, i) {
            break;
        }
        let Some(cur) = tr_num_word(&tokens[i].folded) else {
            break;
        };
        let next = word_at(i + 1, i);

        match cur {
            TrNum::Digit(d) if d >= 1 && next == Some(TrNum::Hundred) => {
                let mut val = u32::from(d) * 100;
                i += 2;
                if let Some(TrNum::Ten(t)) = word_at(i, i - 1) {
                    val += u32::from(t);
                    i += 1;
                    if let Some(TrNum::Digit(u)) = word_at(i, i - 1) {
                        if u >= 1 {
                            val += u32::from(u);
                            i += 1;
                        }
                    }
                } else if let Some(TrNum::Digit(u)) = word_at(i, i - 1) {
                    if u >= 1 {
                        val += u32::from(u);
                        i += 1;
                    }
                }
                digits.push_str(&val.to_string());
            }
            TrNum::Hundred => {
                let mut val = 100u32;
                i += 1;
                if let Some(TrNum::Ten(t)) = word_at(i, i - 1) {
                    val += u32::from(t);
                    i += 1;
                    if let Some(TrNum::Digit(u)) = word_at(i, i - 1) {
                        if u >= 1 {
                            val += u32::from(u);
                            i += 1;
                        }
                    }
                } else if let Some(TrNum::Digit(u)) = word_at(i, i - 1) {
                    if u >= 1 {
                        val += u32::from(u);
                        i += 1;
                    }
                }
                digits.push_str(&val.to_string());
            }
            TrNum::Thousand => {
                let mut val = 1000u32;
                i += 1;
                if let Some(TrNum::Digit(d)) = word_at(i, i - 1) {
                    if d >= 1 && word_at(i + 1, i) == Some(TrNum::Hundred) {
                        val += u32::from(d) * 100;
                        i += 2;
                    }
                } else if let Some(TrNum::Hundred) = word_at(i, i - 1) {
                    val += 100;
                    i += 1;
                }
                if let Some(TrNum::Ten(t)) = word_at(i, i - 1) {
                    val += u32::from(t);
                    i += 1;
                    if let Some(TrNum::Digit(u)) = word_at(i, i - 1) {
                        if u >= 1 {
                            val += u32::from(u);
                            i += 1;
                        }
                    }
                } else if let Some(TrNum::Digit(u)) = word_at(i, i - 1) {
                    if u >= 1 && val.is_multiple_of(1000) {
                        val += u32::from(u);
                        i += 1;
                    }
                }
                digits.push_str(&val.to_string());
            }
            TrNum::Ten(t) => {
                let mut val = u32::from(t);
                i += 1;
                if let Some(TrNum::Digit(u)) = next {
                    if u >= 1 {
                        val += u32::from(u);
                        i += 1;
                    }
                }
                digits.push_str(&val.to_string());
            }
            TrNum::Digit(d) => {
                digits.push(char::from(b'0' + d));
                i += 1;
            }
        }
    }

    let count = i - start;
    if count == 0 {
        return None;
    }
    Some((tokens[i - 1].range.end, digits, count))
}

fn word_number_spans(text: &str, tokens: &[Word], add: &mut impl FnMut(Range<usize>, &str)) {
    let mut i = 0;
    while i < tokens.len() {
        if tr_num_word(&tokens[i].folded).is_none() {
            i += 1;
            continue;
        }
        let Some((end, digits, count)) = parse_tr_word_run(text, tokens, i) else {
            i += 1;
            continue;
        };
        let range = tokens[i].range.start..end;
        // Skip cardinal phrases containing `bin` (e.g. "beş yüz otuz iki bin yüz kırk beş") and
        // unit-followed amounts, which are never spoken TCKNs or mobile numbers.
        let has_thousand = tokens[i..i + count].iter().any(|t| t.folded == "bin");
        if has_thousand || followed_by_unit(text, end) {
            i += count;
            continue;
        }
        let bytes: Vec<u8> = digits.bytes().map(|b| b - b'0').collect();
        if count >= 6 && bytes.len() == 11 && is_tckn(&bytes) {
            add(range, TCKN);
            i += count;
            continue;
        }
        if count >= 4 && is_tr_mobile_digits(&digits) {
            add(range, PHONE);
            i += count;
            continue;
        }
        i += count;
    }
}

fn is_tr_mobile_digits(digits: &str) -> bool {
    let rest = if let Some(r) = digits.strip_prefix("0090") {
        r
    } else if let Some(r) = digits.strip_prefix("90") {
        r
    } else if let Some(r) = digits.strip_prefix('0') {
        r
    } else {
        digits
    };
    let b = rest.as_bytes();
    b.len() == 10 && b[0] == b'5' && matches!(b[1], b'0'..=b'6')
}

fn extract_canonical_digits(value: &str, allow_o: bool) -> String {
    let has_real_digit = value.chars().any(|c| ascii_digit(c).is_some());
    if has_real_digit {
        let mut out = String::new();
        for c in value.chars() {
            if let Some(d) = ascii_digit(c) {
                out.push(char::from(b'0' + d));
            } else if allow_o && matches!(c, 'O' | 'o') {
                out.push('0');
            }
        }
        return out;
    }
    // No real digits: parse Turkish number words (must NOT map `o` inside `on`/`dort`/`dokuz`!).
    let tokens = fold::words(value);
    if !tokens.is_empty() {
        if let Some((_, digits, count)) = parse_tr_word_run(value, &tokens, 0) {
            if count == tokens.len() {
                return digits;
            }
        }
    }
    String::new()
}

// ---------------------------------------------------------------------------
// Clue-based detection
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ClueKind {
    Tckn,
    Iban,
    Phone,
    Email,
    TaxId,
    Card,
    Plate,
    Passport,
    BirthDate,
    CustomerNo,
    ContractNo,
    PolicyNo,
    OrderNo,
    AccountNo,
    RegistryNo,
    Ip,
    Mac,
    Password,
    Pin,
    Cvv,
    Imei,
    Vin,
}

impl ClueKind {
    fn label(self) -> &'static str {
        match self {
            Self::Tckn => TCKN,
            Self::Iban => IBAN,
            Self::Phone => PHONE,
            Self::Email => EMAIL,
            Self::TaxId => TAX_ID,
            Self::Card => CARD,
            Self::Plate => PLATE,
            Self::Passport => PASSPORT,
            Self::BirthDate => BIRTH_DATE,
            Self::CustomerNo => CUSTOMER_NO,
            Self::ContractNo => CONTRACT_NO,
            Self::PolicyNo => POLICY_NO,
            Self::OrderNo => ORDER_NO,
            Self::AccountNo => ACCOUNT_NO,
            Self::RegistryNo => REGISTRY_NO,
            Self::Ip => IP,
            Self::Mac => MAC,
            Self::Password => PASSWORD,
            Self::Pin => PIN,
            Self::Cvv => CVV,
            Self::Imei => IMEI,
            Self::Vin => VIN,
        }
    }
}

fn clue_spans(text: &str, tokens: &[Word], add: &mut impl FnMut(Range<usize>, &str)) {
    let mut i = 0;
    while i < tokens.len() {
        let Some((kind, after_idx, has_no_word)) = match_clue(text, tokens, i) else {
            i += 1;
            continue;
        };
        let clue_end = tokens[after_idx - 1].range.end;
        // Skip the trailing dot of abbreviations such as `d.t.`, `t.c.`, `tel.` or `no.`.
        let after_dot = text[clue_end..]
            .strip_prefix('.')
            .filter(|rest| rest.starts_with([' ', '\t', '\u{a0}', ':', '=']))
            .map_or(clue_end, |_| clue_end + 1);
        let value_start = skip_connector(text, after_dot);
        let between = &text[clue_end..value_start];
        let has_colon_or_eq =
            between.contains(':') || between.contains('=') || between.contains('#');
        // Reject clues separated from the next sentence by newline gap or sentence-ending period.
        let prev_breaks = between.contains('\n') && between.matches('\n').count() > 1;
        if prev_breaks {
            i = after_idx;
            continue;
        }
        // Only treat `t.c.` style dots inside the clue, not sentence-ending `.`.
        if between.contains('.') && !between.trim().eq(".") && !has_colon_or_eq {
            i = after_idx;
            continue;
        }
        if value_start >= text.len() {
            break;
        }
        if let Some(range) = read_clue_value(
            text,
            tokens,
            after_idx,
            value_start,
            kind,
            has_no_word,
            has_colon_or_eq,
        ) {
            add(range, kind.label());
        }
        i = after_idx;
    }
}

/// Detects values followed by a post-positional Turkish clue (e.g. `12345678901 TC'li`,
/// `34 ABC 123 plakalı`, `SZ-2026-0412 nolu sözleşme`, `TR33 ... IBAN'lı`).
fn post_clue_spans(text: &str, tokens: &[Word], add: &mut impl FnMut(Range<usize>, &str)) {
    let mut i = 1;
    while i < tokens.len() {
        let Some((kind, after_idx)) = match_post_clue(text, tokens, i) else {
            i += 1;
            continue;
        };
        if let Some(range) = read_post_clue_value(text, tokens, i, kind) {
            add(range, kind.label());
        }
        i = after_idx;
    }
}

fn is_apostrophe_between(text: &str, tokens: &[Word], left: usize, right: usize) -> bool {
    let between = &text[tokens[left].range.end..tokens[right].range.start];
    matches!(between, "'" | "\u{2019}")
}

fn is_li_suffix(text: &str, tokens: &[Word], base_idx: usize) -> bool {
    base_idx + 1 < tokens.len()
        && is_apostrophe_between(text, tokens, base_idx, base_idx + 1)
        && matches!(tokens[base_idx + 1].folded.as_str(), "li" | "lu")
}

fn match_numarali_at(text: &str, tokens: &[Word], idx: usize) -> Option<usize> {
    let w = tokens.get(idx)?.folded.as_str();
    if matches!(w, "numarali" | "nolu" | "noli" | "sayili" | "kodlu") {
        return Some(1);
    }
    if w == "no" {
        if let Some(next) = tokens.get(idx + 1) {
            let between = &text[tokens[idx].range.end..next.range.start];
            if matches!(between, "'" | "\u{2019}" | ".")
                && matches!(next.folded.as_str(), "lu" | "li")
            {
                return Some(2);
            }
        }
    }
    None
}

fn match_post_clue(text: &str, tokens: &[Word], i: usize) -> Option<(ClueKind, usize)> {
    let w0 = tokens[i].folded.as_str();
    let w1 = tokens.get(i + 1).map(|t| t.folded.as_str()).unwrap_or("");
    let w2 = tokens.get(i + 2).map(|t| t.folded.as_str()).unwrap_or("");

    // Glued `-li/-lu` forms.
    match w0 {
        "tcli" | "tcknli" | "yknli" => return Some((ClueKind::Tckn, i + 1)),
        "vknli" => return Some((ClueKind::TaxId, i + 1)),
        "plakali" => return Some((ClueKind::Plate, i + 1)),
        "ibanli" => return Some((ClueKind::Iban, i + 1)),
        "kartli" => return Some((ClueKind::Card, i + 1)),
        "telefonlu" => return Some((ClueKind::Phone, i + 1)),
        "pasaportlu" => return Some((ClueKind::Passport, i + 1)),
        "imeili" => return Some((ClueKind::Imei, i + 1)),
        "sasili" | "saseli" => return Some((ClueKind::Vin, i + 1)),
        "sicilli" => return Some((ClueKind::RegistryNo, i + 1)),
        _ => {}
    }

    // Dotted `T.C.` forms: `T.C.'li`, `T.C. numaralı`, `T.C. kimlik numaralı`.
    if w0 == "t" && w1 == "c" {
        if is_li_suffix(text, tokens, i + 1) {
            return Some((ClueKind::Tckn, i + 3));
        }
        if let Some(len) = match_numarali_at(text, tokens, i + 2) {
            return Some((ClueKind::Tckn, i + 2 + len));
        }
        if w2 == "kimlik" {
            if let Some(len) = match_numarali_at(text, tokens, i + 3) {
                return Some((ClueKind::Tckn, i + 3 + len));
            }
        }
    }

    // Dotted `V.K.N.` forms.
    if w0 == "v" && w1 == "k" && w2 == "n" {
        if is_li_suffix(text, tokens, i + 2) {
            return Some((ClueKind::TaxId, i + 4));
        }
        if let Some(len) = match_numarali_at(text, tokens, i + 3) {
            return Some((ClueKind::TaxId, i + 3 + len));
        }
    }

    // `X'li` / `X'lı` forms.
    if is_li_suffix(text, tokens, i) {
        let kind = match w0 {
            "tc" | "tckn" | "ykn" => Some(ClueKind::Tckn),
            "vkn" => Some(ClueKind::TaxId),
            "iban" => Some(ClueKind::Iban),
            "ip" => Some(ClueKind::Ip),
            "mac" => Some(ClueKind::Mac),
            "imei" => Some(ClueKind::Imei),
            _ => None,
        };
        if let Some(k) = kind {
            return Some((k, i + 2));
        }
    }

    // `<clue> (kimlik)? numaralı|nolu|no'lu` forms.
    if matches!(w0, "tc" | "tckn" | "ykn") {
        if let Some(len) = match_numarali_at(text, tokens, i + 1) {
            return Some((ClueKind::Tckn, i + 1 + len));
        }
        if w1 == "kimlik" {
            if let Some(len) = match_numarali_at(text, tokens, i + 2) {
                return Some((ClueKind::Tckn, i + 2 + len));
            }
        }
    }
    if w0 == "kimlik" {
        if let Some(len) = match_numarali_at(text, tokens, i + 1) {
            return Some((ClueKind::Tckn, i + 1 + len));
        }
    }
    if w0 == "vergi" {
        if let Some(len) = match_numarali_at(text, tokens, i + 1) {
            return Some((ClueKind::TaxId, i + 1 + len));
        }
        if w1 == "kimlik" {
            if let Some(len) = match_numarali_at(text, tokens, i + 2) {
                return Some((ClueKind::TaxId, i + 2 + len));
            }
        }
    }
    if w0 == "vkn" {
        if let Some(len) = match_numarali_at(text, tokens, i + 1) {
            return Some((ClueKind::TaxId, i + 1 + len));
        }
    }
    if matches!(
        w0,
        "plaka" | "iban" | "kart" | "telefon" | "pasaport" | "imei" | "sasi" | "sase" | "sicil"
    ) {
        if let Some(len) = match_numarali_at(text, tokens, i + 1) {
            let kind = match w0 {
                "plaka" => ClueKind::Plate,
                "iban" => ClueKind::Iban,
                "kart" => ClueKind::Card,
                "telefon" => ClueKind::Phone,
                "pasaport" => ClueKind::Passport,
                "imei" => ClueKind::Imei,
                "sasi" | "sase" => ClueKind::Vin,
                _ => ClueKind::RegistryNo,
            };
            return Some((kind, i + 1 + len));
        }
    }
    if w0 == "ip" && w1 == "adresli" {
        return Some((ClueKind::Ip, i + 2));
    }
    if w0 == "mac" && w1 == "adresli" {
        return Some((ClueKind::Mac, i + 2));
    }

    // `numaralı|nolu|no'lu|sayılı|kodlu (<modifier>)? <noun>` forms.
    if let Some(num_len) = match_numarali_at(text, tokens, i) {
        let first_idx = i + num_len;
        let first = tokens.get(first_idx)?.folded.as_str();
        let second = tokens
            .get(first_idx + 1)
            .map(|t| t.folded.as_str())
            .unwrap_or("");
        if matches!(first, "kredi" | "banka") && is_tr_form(second, "kart") {
            return Some((ClueKind::Card, first_idx + 2));
        }
        if first == "cep" && (is_tr_form(second, "telefon") || second == "tel") {
            return Some((ClueKind::Phone, first_idx + 2));
        }
        if first == "cari" && is_tr_form(second, "hesap") {
            return Some((ClueKind::AccountNo, first_idx + 2));
        }
        let is_domain_modifier = matches!(
            first,
            "hizmet"
                | "kira"
                | "tedarik"
                | "cerceve"
                | "gizlilik"
                | "bakim"
                | "satis"
                | "alim"
                | "is"
                | "lisans"
                | "abonelik"
                | "ortaklik"
                | "ana"
                | "ek"
                | "danismanlik"
                | "tasima"
                | "lojistik"
                | "uretim"
                | "bayilik"
                | "kredi"
                | "sigorta"
                | "garanti"
                | "destek"
                | "yazilim"
                | "isbirligi"
                | "kurumsal"
                | "bireysel"
                | "kasko"
                | "trafik"
                | "saglik"
                | "konut"
                | "hayat"
                | "dask"
                | "banka"
                | "vadesiz"
                | "vadeli"
                | "ticari"
                | "doviz"
                | "yurtici"
                | "yurtdisi"
        );
        let (noun_idx, noun) = if is_domain_modifier && !second.is_empty() {
            (first_idx + 1, second)
        } else {
            (first_idx, first)
        };
        if is_tr_form(noun, "hesap")
            && i > 0
            && matches!(
                tokens[i - 1].folded.as_str(),
                "muhasebe" | "tekduzen" | "mizan" | "bilanco" | "gelir" | "gider" | "maliyet"
            )
        {
            return None;
        }
        let kind =
            if is_tr_form(noun, "sozlesme") || is_tr_form(noun, "mukavele") || noun == "contract" {
                Some(ClueKind::ContractNo)
            } else if is_tr_form(noun, "musteri")
                || is_tr_form(noun, "abone")
                || is_tr_form(noun, "uye")
                || is_tr_form(noun, "cari")
                || noun == "customer"
            {
                Some(ClueKind::CustomerNo)
            } else if is_tr_form(noun, "police") || noun == "policy" {
                Some(ClueKind::PolicyNo)
            } else if is_tr_form(noun, "siparis") || noun == "order" {
                Some(ClueKind::OrderNo)
            } else if is_tr_form(noun, "hesap") || noun == "account" {
                Some(ClueKind::AccountNo)
            } else if is_tr_form(noun, "sicil")
                || is_tr_form(noun, "personel")
                || is_short_clue(noun, "sgk")
                || is_short_clue(noun, "mersis")
            {
                Some(ClueKind::RegistryNo)
            } else if is_tr_form(noun, "kart") || noun == "card" {
                Some(ClueKind::Card)
            } else if is_tr_form(noun, "iban") {
                Some(ClueKind::Iban)
            } else if is_tr_form(noun, "telefon")
                || is_short_clue(noun, "tel")
                || is_short_clue(noun, "gsm")
                || is_tr_form(noun, "hat")
            {
                Some(ClueKind::Phone)
            } else if is_tr_form(noun, "pasaport") || noun == "passport" {
                Some(ClueKind::Passport)
            } else if is_short_clue(noun, "imei") {
                Some(ClueKind::Imei)
            } else if is_tr_form(noun, "sasi") || is_tr_form(noun, "sase") {
                Some(ClueKind::Vin)
            } else {
                None
            };
        if let Some(k) = kind {
            return Some((k, noun_idx + 1));
        }
    }

    None
}

fn read_post_clue_value(
    text: &str,
    tokens: &[Word],
    before_idx: usize,
    kind: ClueKind,
) -> Option<Range<usize>> {
    let last_tok = tokens.get(before_idx.checked_sub(1)?)?;
    let end = last_tok.range.end;
    let gap_to_clue = &text[end..tokens[before_idx].range.start];
    if gap_to_clue.contains(['\n', '\r', ';', '!', '?', ',', ':', '=', '(', ')', '.']) {
        return None;
    }

    match kind {
        ClueKind::Tckn => read_post_digits(text, tokens, before_idx, 9, 13, true),
        ClueKind::TaxId => read_post_digits(text, tokens, before_idx, 8, 12, true),
        ClueKind::Card => read_post_digits(text, tokens, before_idx, 12, 19, false),
        ClueKind::Imei => read_post_digits(text, tokens, before_idx, 13, 17, false),
        ClueKind::Phone => read_post_phone(text, tokens, before_idx),
        ClueKind::Iban => read_post_iban(text, tokens, before_idx),
        ClueKind::Plate => read_post_plate(text, tokens, before_idx, end),
        ClueKind::Passport => read_post_bounded_fn(text, tokens, before_idx, end, 2, |t, s| {
            read_passport_clue_value(t, s)
        }),
        ClueKind::Vin => read_post_bounded_fn(text, tokens, before_idx, end, 2, |t, s| {
            read_vin_clue_value(t, s)
        }),
        ClueKind::Ip => read_post_regex(text, end, 64, &[&*IPV4_RE, &*IPV6_RE]),
        ClueKind::Mac => read_post_regex(text, end, 32, &[&*MAC_RE]),
        ClueKind::CustomerNo
        | ClueKind::ContractNo
        | ClueKind::PolicyNo
        | ClueKind::OrderNo
        | ClueKind::AccountNo
        | ClueKind::RegistryNo => read_post_id(text, tokens, before_idx, end),
        _ => None,
    }
}

fn read_post_digits(
    text: &str,
    tokens: &[Word],
    before_idx: usize,
    min_digits: usize,
    max_digits: usize,
    allow_o: bool,
) -> Option<Range<usize>> {
    let end = tokens[before_idx - 1].range.end;
    let mut k = before_idx - 1;
    let mut start = tokens[k].range.start;
    let mut total_digits = 0usize;
    let mut real_digits = 0usize;
    let mut steps = 0usize;

    loop {
        if steps >= 12 {
            break;
        }
        let raw = &text[tokens[k].range.clone()];
        let mut tok_digits = 0usize;
        let mut tok_real = 0usize;
        let mut ok = true;
        for c in raw.chars() {
            let parsed = if allow_o {
                digit_or_o(c)
            } else {
                ascii_digit(c).map(|d| (d, false))
            };
            if let Some((_, is_o)) = parsed {
                tok_digits += 1;
                if !is_o {
                    tok_real += 1;
                }
            } else {
                ok = false;
                break;
            }
        }
        if !ok || tok_digits == 0 || total_digits + tok_digits > max_digits {
            break;
        }
        total_digits += tok_digits;
        real_digits += tok_real;
        start = tokens[k].range.start;
        steps += 1;
        if k == 0 {
            break;
        }
        let between = &text[tokens[k - 1].range.end..tokens[k].range.start];
        let is_nl = between.contains(['\n', '\r']);
        if is_nl && total_digits >= min_digits {
            break;
        }
        if between.len() > 3
            || !between
                .chars()
                .all(|c| is_digit_sep(c) || (allow_o && c == '/'))
        {
            break;
        }
        k -= 1;
    }

    if total_digits < min_digits || real_digits < 2 {
        return None;
    }
    let first = text[start..].chars().next()?;
    if allow_o && matches!(first, 'O' | 'o' | '\u{ff2f}' | '\u{ff4f}') {
        return None;
    }
    Some(start..end)
}

fn read_post_phone(text: &str, tokens: &[Word], before_idx: usize) -> Option<Range<usize>> {
    let end = tokens[before_idx - 1].range.end;
    let mut k = before_idx - 1;
    let mut start = tokens[k].range.start;
    let mut total_digits = 0usize;
    let mut steps = 0usize;

    loop {
        if steps >= 12 {
            break;
        }
        let raw = &text[tokens[k].range.clone()];
        if raw.is_empty() || !raw.chars().all(|c| ascii_digit(c).is_some()) {
            break;
        }
        if total_digits + raw.len() > 16 {
            break;
        }
        total_digits += raw.len();
        start = tokens[k].range.start;
        steps += 1;
        if k == 0 {
            break;
        }
        let between = &text[tokens[k - 1].range.end..tokens[k].range.start];
        if between.len() > 3
            || !between
                .chars()
                .all(|c| " \u{a0}\u{202f}\t().-/".contains(c))
        {
            break;
        }
        k -= 1;
    }
    if total_digits < 7 {
        return None;
    }
    if start > 0
        && (text[..start].ends_with('+')
            || (text[..start].ends_with('(') && text[start..end].contains(')')))
    {
        start -= 1;
    }
    Some(start..end)
}

fn read_post_iban(text: &str, tokens: &[Word], before_idx: usize) -> Option<Range<usize>> {
    let end = tokens[before_idx - 1].range.end;
    let mut k = before_idx - 1;
    let mut start = tokens[k].range.start;
    let mut signs = 0usize;
    let mut digits = 0usize;
    let mut steps = 0usize;

    loop {
        if steps >= 12 {
            break;
        }
        let raw = &text[tokens[k].range.clone()];
        let all_digit_or_o = !raw.is_empty()
            && raw
                .chars()
                .all(|c| ascii_digit(c).is_some() || matches!(c, 'O' | 'o'));
        let country_plus_digits = raw.len() >= 2
            && raw.len() <= 34
            && raw.as_bytes()[0].is_ascii_alphabetic()
            && raw.as_bytes()[1].is_ascii_alphabetic()
            && iban_country_len([
                raw.as_bytes()[0].to_ascii_uppercase(),
                raw.as_bytes()[1].to_ascii_uppercase(),
            ])
            .is_some()
            && raw[2..]
                .chars()
                .all(|c| ascii_digit(c).is_some() || matches!(c, 'O' | 'o'));
        if !(all_digit_or_o || country_plus_digits) {
            break;
        }
        let tok_digits = raw
            .chars()
            .filter(|c| ascii_digit(*c).is_some() || matches!(c, 'O' | 'o'))
            .count();
        let tok_signs = raw.chars().count();
        if signs + tok_signs > 34 {
            break;
        }
        signs += tok_signs;
        digits += tok_digits;
        start = tokens[k].range.start;
        steps += 1;
        if country_plus_digits || k == 0 {
            break;
        }
        let between = &text[tokens[k - 1].range.end..tokens[k].range.start];
        if between.len() > 2
            || !between
                .chars()
                .all(|c| matches!(c, ' ' | '\u{a0}' | '\u{202f}' | '-'))
        {
            break;
        }
        k -= 1;
    }

    (digits >= 14 && (15..=34).contains(&signs)).then_some(start..end)
}

fn read_post_plate(
    text: &str,
    tokens: &[Word],
    before_idx: usize,
    end: usize,
) -> Option<Range<usize>> {
    let min_k = before_idx.saturating_sub(3);
    for k in (min_k..before_idx).rev() {
        let start = tokens[k].range.start;
        if let Some(m) = read_plate_clue_value(text, start) {
            if m.end == end {
                return Some(m);
            }
        }
    }
    None
}

fn read_post_bounded_fn(
    text: &str,
    tokens: &[Word],
    before_idx: usize,
    end: usize,
    max_tokens: usize,
    reader: impl Fn(&str, usize) -> Option<Range<usize>>,
) -> Option<Range<usize>> {
    let min_k = before_idx.saturating_sub(max_tokens);
    let mut best = None;
    for token in tokens.iter().take(before_idx).skip(min_k) {
        let start = token.range.start;
        if let Some(m) = reader(text, start) {
            if m.end == end {
                best = Some(m);
                break;
            }
        }
    }
    best
}

fn read_post_regex(
    text: &str,
    end: usize,
    max_back: usize,
    patterns: &[&Regex],
) -> Option<Range<usize>> {
    let mut from = end.saturating_sub(max_back);
    while from < end && !text.is_char_boundary(from) {
        from += 1;
    }
    let slice = &text[from..end];
    for re in patterns {
        if let Some(m) = re.find_iter(slice).last() {
            if m.end() == slice.len() {
                return Some(from + m.start()..end);
            }
        }
    }
    None
}

fn read_post_id(
    text: &str,
    tokens: &[Word],
    before_idx: usize,
    end: usize,
) -> Option<Range<usize>> {
    let mut k = before_idx - 1;
    let mut start = tokens[k].range.start;
    let mut steps = 0usize;
    let mut has_digit = false;
    let mut has_sep = false;

    loop {
        if steps >= 10 {
            break;
        }
        let raw = &text[tokens[k].range.clone()];
        let is_code_tok = !raw.is_empty()
            && raw.chars().all(|c| {
                ascii_digit(c).is_some()
                    || c.is_ascii_alphabetic()
                    || matches!(c, '_' | 'Ç' | 'Ğ' | 'İ' | 'Ö' | 'Ş' | 'Ü')
            });
        if !is_code_tok {
            break;
        }
        has_digit |= raw.chars().any(|c| ascii_digit(c).is_some());
        start = tokens[k].range.start;
        steps += 1;
        if k == 0 {
            break;
        }
        let between = &text[tokens[k - 1].range.end..tokens[k].range.start];
        let trimmed_between = between.trim_matches([' ', '\u{a0}', '\u{202f}']);
        if !between.contains(['\n', '\r'])
            && between.len() <= 3
            && matches!(trimmed_between, "-" | "/" | "." | "_")
        {
            has_sep = true;
            k -= 1;
            continue;
        }
        // Allow spaces across digit groups (`120 01 0042`, `1234 5678`) and short uppercase code
        // segments (`C 44 210`, `SZ 2026 0412`, `2026 KRM 0089`).
        let is_space = !between.is_empty()
            && between
                .chars()
                .all(|c| matches!(c, ' ' | '\u{a0}' | '\u{202f}'));
        if is_space && has_digit && between.len() <= 2 {
            let left_raw = &text[tokens[k - 1].range.clone()];
            let left_folded = tokens[k - 1].folded.as_str();
            let left_is_digits =
                left_raw.len() >= 2 && left_raw.chars().all(|c| ascii_digit(c).is_some());
            let left_is_upper_prefix = !left_raw.is_empty()
                && left_raw.chars().count() <= 4
                && left_raw.chars().all(|c| {
                    c.is_ascii_uppercase() || matches!(c, 'Ç' | 'Ğ' | 'İ' | 'Ö' | 'Ş' | 'Ü')
                })
                && !matches!(
                    left_folded,
                    "no" | "nr"
                        | "id"
                        | "kod"
                        | "ref"
                        | "tl"
                        | "usd"
                        | "eur"
                        | "gbp"
                        | "kdv"
                        | "ok"
                );
            let right_is_digit_chunk =
                raw.len() >= 2 && raw.chars().all(|c| ascii_digit(c).is_some());
            let right_is_upper_chunk = raw.chars().count() <= 4
                && raw.chars().all(|c| {
                    c.is_ascii_uppercase() || matches!(c, 'Ç' | 'Ğ' | 'İ' | 'Ö' | 'Ş' | 'Ü')
                });
            if (left_is_digits && (right_is_digit_chunk || right_is_upper_chunk))
                || (left_is_upper_prefix && right_is_digit_chunk)
                || (left_is_upper_prefix && right_is_upper_chunk && has_digit)
            {
                has_sep = true;
                k -= 1;
                continue;
            }
        }
        break;
    }

    let range = read_id_value(text, start, true, true)?;
    if range.end != end {
        return None;
    }
    let slice = &text[range.clone()];
    let digits = slice.chars().filter(|c| ascii_digit(*c).is_some()).count();
    let min_digits = if has_sep { 2 } else { 3 };
    (digits >= min_digits).then_some(range)
}

fn skip_connector(text: &str, from: usize) -> usize {
    let rest = &text[from..];
    let skipped = rest
        .trim_start_matches(|c: char| {
            matches!(
                c,
                ' ' | '\t' | '\u{a0}' | '\u{202f}' | ':' | '=' | '-' | '–' | '—' | '#'
            )
        })
        .len();
    text.len() - skipped
}

/// Checks whether `word` is `base` or `base` with a common Turkish inflectional ending.
/// Zero-allocation (handles Turkish consonant softening k->g, t->d, p->b).
fn is_tr_form(word: &str, base: &str) -> bool {
    if word == base {
        return true;
    }
    let rest = if let Some(r) = word.strip_prefix(base) {
        r
    } else {
        let Some((&last, stem)) = base.as_bytes().split_last() else {
            return false;
        };
        let softened = match last {
            b'k' => b'g',
            b't' => b'd',
            b'p' => b'b',
            _ => return false,
        };
        if word.len() <= base.len()
            || !word.as_bytes().starts_with(stem)
            || word.as_bytes()[stem.len()] != softened
        {
            return false;
        }
        &word[base.len()..]
    };
    matches!(
        rest,
        "a" | "e"
            | "i"
            | "u"
            | "m"
            | "n"
            | "mi"
            | "mu"
            | "ni"
            | "nu"
            | "im"
            | "um"
            | "imi"
            | "umu"
            | "in"
            | "un"
            | "ini"
            | "unu"
            | "si"
            | "su"
            | "yi"
            | "yu"
            | "ya"
            | "ye"
            | "da"
            | "de"
            | "ta"
            | "te"
            | "dan"
            | "den"
            | "tan"
            | "ten"
            | "dir"
            | "dur"
            | "tir"
            | "tur"
            | "nin"
            | "nun"
            | "sin"
            | "sun"
            | "niz"
            | "nuz"
            | "miz"
            | "muz"
            | "imiz"
            | "umuz"
            | "iniz"
            | "unuz"
            | "sinin"
            | "sunun"
            | "sini"
            | "sunu"
            | "sinde"
            | "sunda"
            | "sinden"
            | "sundan"
            | "sine"
            | "suna"
            | "nizi"
            | "nuzu"
            | "nizin"
            | "nuzun"
            | "inizi"
            | "unuzu"
            | "mizi"
            | "muzu"
            | "ler"
            | "lar"
            | "leri"
            | "lari"
            | "yle"
            | "yla"
            | "le"
            | "la"
            | "s"
    )
}

fn is_no_filler(word: &str) -> bool {
    matches!(
        word,
        "no" | "nosu"
            | "nonuz"
            | "nom"
            | "numara"
            | "numarasi"
            | "numaraniz"
            | "numaram"
            | "numarasini"
            | "numarasidir"
            | "number"
            | "id"
            | "kodu"
            | "kod"
            | "kodunuz"
            | "kodum"
            | "serisi"
            | "seri"
            | "ref"
            | "referans"
    )
}

fn is_addr_filler(word: &str) -> bool {
    is_tr_form(word, "adres") || word == "address"
}

fn is_short_clue(word: &str, base: &str) -> bool {
    word == base
        || word.strip_prefix(base).is_some_and(|r| {
            matches!(
                r,
                "si" | "su"
                    | "i"
                    | "u"
                    | "niz"
                    | "nuz"
                    | "dir"
                    | "dur"
                    | "de"
                    | "da"
                    | "den"
                    | "dan"
            )
        })
}

fn skip_fillers(
    text: &str,
    tokens: &[Word],
    mut idx: usize,
    allow_addr: bool,
    allow_spaced_suffix: bool,
) -> (usize, bool) {
    let mut had_no = false;
    while idx < tokens.len() {
        let w = tokens[idx].folded.as_str();
        // Skip Turkish possessive/case suffixes split off by an apostrophe (`TC'si`, `IBAN'ı`)
        // or written after a space following a short abbreviation (`cvv si`, `pin i`).
        if idx > 0 {
            let prev_end = tokens[idx - 1].range.end;
            let between = &text[prev_end..tokens[idx].range.start];
            let is_apostrophe = matches!(between, "'" | "\u{2019}");
            let is_suffix = matches!(
                w,
                "i" | "u"
                    | "a"
                    | "e"
                    | "si"
                    | "su"
                    | "in"
                    | "un"
                    | "nin"
                    | "nun"
                    | "yi"
                    | "yu"
                    | "ya"
                    | "ye"
                    | "m"
                    | "n"
                    | "im"
                    | "um"
                    | "niz"
                    | "nuz"
                    | "miz"
                    | "muz"
                    | "da"
                    | "de"
                    | "ta"
                    | "te"
                    | "dan"
                    | "den"
                    | "tan"
                    | "ten"
                    | "dir"
                    | "dur"
                    | "tir"
                    | "tur"
                    | "sini"
                    | "sunu"
                    | "sinin"
                    | "sunun"
                    | "nizi"
                    | "nuzu"
                    | "imiz"
                    | "umuz"
                    | "iniz"
                    | "unuz"
            );
            let is_spaced_suffix = allow_spaced_suffix
                && between == " "
                && matches!(w, "i" | "u" | "si" | "su" | "in" | "un" | "niz" | "nuz");
            if (is_apostrophe && is_suffix) || is_spaced_suffix {
                idx += 1;
                continue;
            }
        }
        if w == "kimlik" {
            idx += 1;
            continue;
        }
        if matches!(w, "kayit" | "dosya" | "belge" | "evrak" | "takip")
            && tokens.get(idx + 1).is_some_and(|n| is_no_filler(&n.folded))
        {
            idx += 1;
            continue;
        }
        if is_no_filler(w) || (allow_addr && is_addr_filler(w)) {
            had_no = true;
            idx += 1;
        } else {
            break;
        }
    }
    (idx, had_no)
}

fn match_clue(text: &str, tokens: &[Word], i: usize) -> Option<(ClueKind, usize, bool)> {
    let w0 = tokens[i].folded.as_str();
    let w1 = tokens.get(i + 1).map(|t| t.folded.as_str()).unwrap_or("");
    let w2 = tokens.get(i + 2).map(|t| t.folded.as_str()).unwrap_or("");
    let w3 = tokens.get(i + 3).map(|t| t.folded.as_str()).unwrap_or("");

    // Skip standalone "no" if preceded by another clue word handled at i-1.
    let (kind, base_len, allow_addr, needs_no) = match (w0, w1, w2, w3) {
        ("t", "c", "k", "n") => (ClueKind::Tckn, 4, false, false),
        ("t", "c", "kimlik", _) => (ClueKind::Tckn, 3, false, false),
        ("t", "c", _, _) => (ClueKind::Tckn, 2, false, false),
        ("tc", "kimlik", _, _) => (ClueKind::Tckn, 2, false, false),
        ("yabanci", "kimlik", _, _) => (ClueKind::Tckn, 2, false, false),
        ("nufus", "cuzdan", _, _) | ("nufus", "cuzdani", _, _) => (ClueKind::Tckn, 2, false, true),
        (a, _, _, _)
            if a == "tckn"
                || is_short_clue(a, "tckn")
                || is_short_clue(a, "tc")
                || is_short_clue(a, "ykn") =>
        {
            (ClueKind::Tckn, 1, false, false)
        }
        (a, _, _, _) if is_tr_form(a, "kimlik") => (ClueKind::Tckn, 1, false, true),
        ("v", "k", "n", _) => (ClueKind::TaxId, 3, false, false),
        ("vergi", "kimlik", _, _) => (ClueKind::TaxId, 2, false, false),
        ("tax", "id", _, _) | ("tax", "no", _, _) => (ClueKind::TaxId, 2, false, false),
        (a, _, _, _) if is_short_clue(a, "vkn") || a == "tin" => (ClueKind::TaxId, 1, false, false),
        (a, _, _, _) if is_tr_form(a, "vergi") => (ClueKind::TaxId, 1, false, true),
        ("kredi", "kart", _, _)
        | ("kredi", "karti", _, _)
        | ("banka", "kart", _, _)
        | ("banka", "karti", _, _) => (ClueKind::Card, 2, false, false),
        (a, _, _, _) if is_tr_form(a, "kart") || a == "card" => (ClueKind::Card, 1, false, true),
        ("pan", _, _, _) => (ClueKind::Card, 1, false, true),
        (a, _, _, _) if is_tr_form(a, "iban") => (ClueKind::Iban, 1, false, false),
        ("cep", "tel", _, _) => (ClueKind::Phone, 2, false, false),
        ("cep", b, _, _) if is_tr_form(b, "telefon") => (ClueKind::Phone, 2, false, false),
        (a, _, _, _)
            if is_short_clue(a, "tel")
                || is_short_clue(a, "gsm")
                || is_short_clue(a, "fax")
                || is_tr_form(a, "faks") =>
        {
            (ClueKind::Phone, 1, false, false)
        }
        (a, _, _, _) if is_tr_form(a, "telefon") || a == "phone" => {
            (ClueKind::Phone, 1, false, false)
        }
        (a, _, _, _) if is_short_clue(a, "cep") => (ClueKind::Phone, 1, false, false),
        (a, _, _, _) if is_tr_form(a, "iletisim") => (ClueKind::Phone, 1, false, true),
        ("e", "posta", _, _) | ("e", "mail", _, _) => (ClueKind::Email, 2, true, false),
        (a, _, _, _)
            if is_tr_form(a, "eposta") || is_tr_form(a, "email") || is_short_clue(a, "mail") =>
        {
            (ClueKind::Email, 1, true, false)
        }
        ("arac", b, _, _) if is_tr_form(b, "plaka") => (ClueKind::Plate, 2, false, false),
        (a, _, _, _) if is_tr_form(a, "plaka") => (ClueKind::Plate, 1, false, false),
        (a, _, _, _) if is_tr_form(a, "pasaport") || a == "passport" => {
            (ClueKind::Passport, 1, false, false)
        }
        (a, b, _, _) if is_tr_form(a, "dogum") && is_tr_form(b, "tarih") => {
            (ClueKind::BirthDate, 2, false, false)
        }
        (a, _, _, _) if is_tr_form(a, "dogum") => (ClueKind::BirthDate, 1, false, true),
        ("d", "t", _, _) if text[tokens[i].range.end..tokens[i + 1].range.start] == *"." => {
            (ClueKind::BirthDate, 2, false, false)
        }
        ("d", b, _, _) if is_tr_form(b, "tarih") => (ClueKind::BirthDate, 2, false, false),
        ("date", "of", "birth", _) => (ClueKind::BirthDate, 3, false, false),
        ("birth", "date", _, _) => (ClueKind::BirthDate, 2, false, false),
        ("dob", _, _, _) => (ClueKind::BirthDate, 1, false, false),
        ("cari", b, _, _) if is_tr_form(b, "hesap") => {
            let prev = i.checked_sub(1).map(|p| tokens[p].folded.as_str());
            if matches!(
                prev,
                Some("muhasebe" | "tekduzen" | "mizan" | "bilanco" | "gelir" | "gider" | "maliyet")
            ) {
                return None;
            }
            (ClueKind::AccountNo, 2, false, true)
        }
        (a, _, _, _)
            if is_tr_form(a, "musteri")
                || is_tr_form(a, "abone")
                || is_tr_form(a, "uye")
                || is_tr_form(a, "cari")
                || a == "customer" =>
        {
            (ClueKind::CustomerNo, 1, false, true)
        }
        (a, _, _, _)
            if is_tr_form(a, "sozlesme")
                || is_tr_form(a, "mukavele")
                || is_short_clue(a, "sozl")
                || a == "contract" =>
        {
            (ClueKind::ContractNo, 1, false, true)
        }
        (a, _, _, _) if is_tr_form(a, "police") || a == "policy" => {
            (ClueKind::PolicyNo, 1, false, true)
        }
        ("siparis", "takip", _, _) => (ClueKind::OrderNo, 2, false, true),
        (a, _, _, _) if is_tr_form(a, "siparis") || a == "order" => {
            (ClueKind::OrderNo, 1, false, true)
        }
        (a, _, _, _) if is_tr_form(a, "hesap") || a == "account" => {
            // Skip accounting ledger codes (e.g. `muhasebe hesap kodu 120.01.002`).
            let prev = i.checked_sub(1).map(|p| tokens[p].folded.as_str());
            if matches!(
                prev,
                Some("muhasebe" | "tekduzen" | "mizan" | "bilanco" | "gelir" | "gider" | "maliyet")
            ) {
                return None;
            }
            (ClueKind::AccountNo, 1, false, true)
        }
        ("ticaret", b, _, _) if is_tr_form(b, "sicil") => (ClueKind::RegistryNo, 2, false, false),
        (a, _, _, _) if is_tr_form(a, "sicil") => (ClueKind::RegistryNo, 1, false, false),
        (a, _, _, _)
            if is_tr_form(a, "personel")
                || is_short_clue(a, "sgk")
                || is_short_clue(a, "mersis") =>
        {
            (ClueKind::RegistryNo, 1, false, true)
        }
        (a, _, _, _) if is_short_clue(a, "ip") || a == "ipv4" || a == "ipv6" => {
            (ClueKind::Ip, 1, true, false)
        }
        (a, _, _, _) if is_short_clue(a, "mac") => (ClueKind::Mac, 1, true, false),
        ("fiziksel", b, _, _) if is_tr_form(b, "adres") => (ClueKind::Mac, 2, false, false),
        ("giris", b, _, _) if is_tr_form(b, "sifre") || is_tr_form(b, "parola") => {
            (ClueKind::Password, 2, false, false)
        }
        (a, _, _, _)
            if is_tr_form(a, "sifre")
                || is_tr_form(a, "parola")
                || matches!(a, "password" | "passwd" | "pwd" | "pass") =>
        {
            (ClueKind::Password, 1, false, false)
        }
        (a, _, _, _) if is_short_clue(a, "pin") => (ClueKind::Pin, 1, false, false),
        ("cvv" | "cvv2" | "cvc" | "cvc2", _, _, _) => (ClueKind::Cvv, 1, false, false),
        ("guvenlik", b, _, _) if is_tr_form(b, "kod") => (ClueKind::Cvv, 2, false, false),
        (a, _, _, _) if is_short_clue(a, "imei") => (ClueKind::Imei, 1, false, false),
        (a, _, _, _)
            if is_tr_form(a, "sasi") || is_tr_form(a, "sase") || is_short_clue(a, "vin") =>
        {
            (ClueKind::Vin, 1, false, false)
        }
        _ => return None,
    };

    let allow_spaced_suffix = matches!(
        kind,
        ClueKind::Tckn
            | ClueKind::TaxId
            | ClueKind::Iban
            | ClueKind::Phone
            | ClueKind::Ip
            | ClueKind::Mac
            | ClueKind::Pin
            | ClueKind::Cvv
            | ClueKind::Imei
            | ClueKind::Vin
    );
    let (after_idx, had_no) =
        skip_fillers(text, tokens, i + base_len, allow_addr, allow_spaced_suffix);
    Some((kind, after_idx, had_no || !needs_no))
}

fn read_clue_value(
    text: &str,
    tokens: &[Word],
    tok_idx: usize,
    start: usize,
    kind: ClueKind,
    allow_without_colon: bool,
    has_colon_or_eq: bool,
) -> Option<Range<usize>> {
    // Allow `kart <12-19 digits>` or spoken card digits even without `no` or `:`.
    if !allow_without_colon && !has_colon_or_eq {
        if kind == ClueKind::Card {
            return read_digit_value(text, start, 12, 19, false)
                .or_else(|| read_word_value(text, tokens, tok_idx, 5, 10, 20));
        }
        if matches!(
            kind,
            ClueKind::CustomerNo
                | ClueKind::ContractNo
                | ClueKind::PolicyNo
                | ClueKind::OrderNo
                | ClueKind::AccountNo
                | ClueKind::RegistryNo
        ) {
            // Allow unmistakable structured codes even without `No` or `:` (e.g. `Sözleşme SZ-2026/0412`).
            if let Some(range) = read_id_value(text, start, false, false) {
                let s = &text[range.clone()];
                let has_upper = s.chars().any(|c| c.is_ascii_uppercase());
                let digit_count = s.chars().filter(|c| ascii_digit(*c).is_some()).count();
                let has_sep = s.contains(['-', '/', '_']);
                if has_upper && digit_count >= 2 && (has_sep || s.len() >= 6) {
                    return Some(range);
                }
            }
        }
        return None;
    }
    match kind {
        ClueKind::Tckn => read_digit_value(text, start, 9, 13, true)
            .or_else(|| read_word_value(text, tokens, tok_idx, 5, 7, 20)),
        ClueKind::Iban => read_iban_clue_value(text, tokens, tok_idx, start),
        ClueKind::Phone => read_phone_clue_value(text, start)
            .or_else(|| read_word_value(text, tokens, tok_idx, 4, 7, 16)),
        ClueKind::Email => read_email_clue_value(text, start),
        ClueKind::TaxId => read_digit_value(text, start, 8, 12, true)
            .or_else(|| read_word_value(text, tokens, tok_idx, 4, 8, 14)),
        ClueKind::Card => read_digit_value(text, start, 12, 19, false)
            .or_else(|| read_word_value(text, tokens, tok_idx, 5, 10, 20)),
        ClueKind::Plate => read_plate_clue_value(text, start),
        ClueKind::Passport => read_passport_clue_value(text, start),
        ClueKind::BirthDate => read_date_clue_value(text, tokens, tok_idx, start),
        ClueKind::CustomerNo
        | ClueKind::ContractNo
        | ClueKind::PolicyNo
        | ClueKind::OrderNo
        | ClueKind::AccountNo
        | ClueKind::RegistryNo => read_id_value(text, start, has_colon_or_eq, allow_without_colon)
            .or_else(|| read_word_value(text, tokens, tok_idx, 3, 4, 24)),
        ClueKind::Ip => read_ip_clue_value(text, start),
        ClueKind::Mac => read_mac_clue_value(text, start),
        ClueKind::Password => read_password_clue_value(text, start, has_colon_or_eq),
        ClueKind::Pin => read_short_digit_value(text, start, 4, 8),
        ClueKind::Cvv => read_short_digit_value(text, start, 3, 4),
        ClueKind::Imei => read_digit_value(text, start, 13, 17, false)
            .or_else(|| read_word_value(text, tokens, tok_idx, 5, 10, 18)),
        ClueKind::Vin => read_vin_clue_value(text, start),
    }
}

fn read_digit_value(
    text: &str,
    start: usize,
    min_digits: usize,
    max_digits: usize,
    allow_o: bool,
) -> Option<Range<usize>> {
    let mut digits = 0usize;
    let mut real_digits = 0usize;
    let mut gap = 0usize;
    let mut end = start;
    let mut last_group: Option<(usize, usize, usize)> = None;
    for (offset, c) in text[start..].char_indices() {
        let parsed = if allow_o {
            digit_or_o(c)
        } else {
            ascii_digit(c).map(|d| (d, false))
        };
        if let Some((_, is_o)) = parsed {
            if digits == 0 && is_o {
                return None;
            }
            if gap > 0 && digits >= min_digits {
                last_group = Some((end, digits, real_digits));
            }
            if digits == max_digits {
                // If we already saw a complete value before a separator, stop there (e.g. a year
                // after a mistyped TCKN); if glued, it is a longer number so reject.
                if let Some((prev_end, prev_d, prev_r)) = last_group {
                    end = prev_end;
                    digits = prev_d;
                    real_digits = prev_r;
                    break;
                }
                if gap > 0 {
                    break;
                }
                return None;
            }
            digits += 1;
            if !is_o {
                real_digits += 1;
            }
            end = start + offset + c.len_utf8();
            gap = 0;
        } else if (is_digit_sep(c) || (allow_o && c == '/')) && gap < 4 && digits > 0 {
            if matches!(c, '\n' | '\r') && digits >= min_digits {
                break;
            }
            gap += 1;
        } else {
            break;
        }
    }
    if digits < min_digits
        || real_digits < 2
        || followed_by_amount_unit(text, end)
        || is_calendar_date(&text[start..end])
    {
        return None;
    }
    // Avoid grabbing a word whose trailing letter happened to be `o`.
    if text[..end].ends_with(['O', 'o', '\u{ff2f}', '\u{ff4f}'])
        && text[end..].chars().next().is_some_and(char::is_alphabetic)
    {
        return None;
    }
    Some(start..end)
}

fn read_short_digit_value(
    text: &str,
    start: usize,
    min_digits: usize,
    max_digits: usize,
) -> Option<Range<usize>> {
    let mut digits = 0usize;
    let mut gap = 0usize;
    let mut end = start;
    for (offset, c) in text[start..].char_indices() {
        if ascii_digit(c).is_some() {
            digits += 1;
            end = start + offset + c.len_utf8();
            gap = 0;
            if digits > max_digits {
                return None;
            }
        } else if matches!(c, ' ' | '-') && gap == 0 && digits > 0 {
            gap += 1;
        } else {
            break;
        }
    }
    if digits < min_digits || followed_by_unit(text, end) {
        return None;
    }
    if text[end..]
        .chars()
        .next()
        .is_some_and(char::is_alphanumeric)
    {
        return None;
    }
    Some(start..end)
}

fn read_word_value(
    text: &str,
    tokens: &[Word],
    tok_idx: usize,
    min_tokens: usize,
    min_digits: usize,
    max_digits: usize,
) -> Option<Range<usize>> {
    let (end, digits, count) = parse_tr_word_run(text, tokens, tok_idx)?;
    if count >= min_tokens && digits.len() >= min_digits && digits.len() <= max_digits {
        Some(tokens[tok_idx].range.start..end)
    } else {
        None
    }
}

fn read_iban_clue_value(
    text: &str,
    tokens: &[Word],
    tok_idx: usize,
    start: usize,
) -> Option<Range<usize>> {
    let mut signs = 0usize;
    let mut digits = 0usize;
    let mut gap = 0usize;
    let mut end = start;
    for (offset, c) in text[start..].char_indices() {
        if ascii_digit(c).is_some() || (matches!(c, 'O' | 'o') && signs >= 4 && digits >= 1) {
            signs += 1;
            digits += 1;
            end = start + offset + c.len_utf8();
            gap = 0;
        } else if c.is_ascii_alphabetic() && signs < 4 {
            signs += 1;
            end = start + offset + c.len_utf8();
            gap = 0;
        } else if c.is_ascii_alphabetic() && signs >= 4 && digits >= 14 {
            break;
        } else if matches!(c, ' ' | '\u{a0}' | '\u{202f}' | '-' | '\r' | '\n')
            && gap < 2
            && signs > 0
        {
            gap += 1;
        } else {
            break;
        }
        if signs > 36 {
            return None;
        }
    }
    if digits >= 14 && (15..=34).contains(&signs) {
        return Some(start..end);
    }
    // Spoken/word-number IBAN with optional 2-letter country prefix (`IBAN TR beş üç ...`).
    if let Some(tok0) = tokens.get(tok_idx) {
        let word_idx =
            if tok0.folded.len() == 2 && tok0.folded.bytes().all(|b| b.is_ascii_alphabetic()) {
                tok_idx + 1
            } else {
                tok_idx
            };
        if let Some(range) = read_word_value(text, tokens, word_idx, 5, 8, 32) {
            return Some(tok0.range.start..range.end);
        }
    }
    None
}

fn read_phone_clue_value(text: &str, start: usize) -> Option<Range<usize>> {
    let mut s = start;
    if text[s..].starts_with('+') || text[s..].starts_with('(') {
        s += 1;
    }
    let mut digits = 0usize;
    let mut gap = 0usize;
    let mut end = s;
    for (offset, c) in text[s..].char_indices() {
        if ascii_digit(c).is_some() {
            digits += 1;
            end = s + offset + c.len_utf8();
            gap = 0;
            if digits > 16 {
                return None;
            }
        } else if " \u{a0}\u{202f}\t().-/".contains(c) && gap < 3 && digits > 0 {
            gap += 1;
        } else {
            break;
        }
    }
    if digits < 7 || followed_by_unit(text, end) {
        return None;
    }
    Some(start..end)
}

fn bounded_prefix(text: &str, max_bytes: usize) -> &str {
    let mut end = text.len().min(max_bytes);
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

fn read_email_clue_value(text: &str, start: usize) -> Option<Range<usize>> {
    let rest = bounded_prefix(&text[start..], 256);
    for re in [&*EMAILS, &*OBFUSCATED_EMAIL_PARENS] {
        if let Some(m) = re.find(rest) {
            if m.start() == 0 {
                return Some(start..start + m.end());
            }
        }
    }
    if let Some(m) = OBFUSCATED_EMAIL_WORDS.find(rest) {
        if m.start() == 0 {
            if let Some(range) = obfuscated_email_word_range(rest, m) {
                return Some(start + range.start..start + range.end);
            }
        }
    }
    None
}

fn read_plate_clue_value(text: &str, start: usize) -> Option<Range<usize>> {
    let rest = &text[start..];
    let mut i = 0usize;
    let mut city_digits = 0usize;
    while let Some(c) = rest[i..].chars().next() {
        if ascii_digit(c).is_some() && city_digits < 2 {
            city_digits += 1;
            i += c.len_utf8();
        } else {
            break;
        }
    }
    if city_digits != 2 {
        return None;
    }
    let after_city = rest[i..].trim_start_matches([' ', '-']);
    i = rest.len() - after_city.len();
    let mut letters = 0usize;
    while let Some(c) = rest[i..].chars().next() {
        if c.is_alphabetic() && letters < 4 {
            letters += 1;
            i += c.len_utf8();
        } else {
            break;
        }
    }
    if !(1..=3).contains(&letters) {
        return None;
    }
    let after_letters = rest[i..].trim_start_matches([' ', '-']);
    i = rest.len() - after_letters.len();
    let mut num = 0usize;
    while let Some(c) = rest[i..].chars().next() {
        if ascii_digit(c).is_some() && num < 5 {
            num += 1;
            i += c.len_utf8();
        } else {
            break;
        }
    }
    if !(1..=5).contains(&num) {
        return None;
    }
    if rest[i..].chars().next().is_some_and(char::is_alphanumeric) {
        return None;
    }
    Some(start..start + i)
}

fn read_passport_clue_value(text: &str, start: usize) -> Option<Range<usize>> {
    let rest = &text[start..];
    let mut i = 0usize;
    let mut digits = 0usize;
    let mut chars = 0usize;
    let mut gap = 0usize;
    let mut end = start;
    for c in rest.chars() {
        if ascii_digit(c).is_some() {
            digits += 1;
            chars += 1;
            i += c.len_utf8();
            end = start + i;
            gap = 0;
        } else if c.is_ascii_alphabetic() && chars < 14 {
            chars += 1;
            i += c.len_utf8();
            end = start + i;
            gap = 0;
        } else if matches!(c, ' ' | '-') && gap == 0 && chars > 0 && chars <= 3 {
            gap += 1;
            i += c.len_utf8();
        } else {
            break;
        }
        if chars > 14 {
            return None;
        }
    }
    (digits >= 4 && (5..=14).contains(&chars) && !followed_by_unit(text, end)).then_some(start..end)
}

fn read_date_clue_value(
    text: &str,
    tokens: &[Word],
    tok_idx: usize,
    start: usize,
) -> Option<Range<usize>> {
    let rest = bounded_prefix(&text[start..], 32);
    // Numeric date: DD.MM.YYYY, DD/MM/YYYY, DD-MM-YYYY, YYYY-MM-DD, DD.MM.YY
    static NUM_DATE: LazyLock<Regex> = LazyLock::new(|| {
        regex(r"^(?:\d{1,2}[./-]\d{1,2}[./-]\d{2,4}|\d{4}[./-]\d{1,2}[./-]\d{1,2})\b")
    });
    if let Some(m) = NUM_DATE.find(rest) {
        return Some(start..start + m.end());
    }
    // Text date: `14 Mart 1985`, `5 Şubat 1990` or `14 Mart 85`
    if let (Some(t0), Some(t1), Some(t2)) = (
        tokens.get(tok_idx),
        tokens.get(tok_idx + 1),
        tokens.get(tok_idx + 2),
    ) {
        if t0.range.start == start
            && t0.folded.bytes().all(|b| b.is_ascii_digit())
            && t0.folded.len() <= 2
            && month_number(&t1.folded).is_some()
            && matches!(t2.folded.len(), 2 | 4)
            && t2.folded.bytes().all(|b| b.is_ascii_digit())
        {
            return Some(t0.range.start..t2.range.end);
        }
    }
    None
}

/// Detects birth dates where the clue stands right after the date (`14.03.1985'te doğan`,
/// `14.03.85 doğumlu`, `2 Ekim 2006 doğumlu`).
fn post_clue_date_spans(text: &str, tokens: &[Word], add: &mut impl FnMut(Range<usize>, &str)) {
    static DATE_RE: LazyLock<Regex> = LazyLock::new(|| {
        regex(r"\b(?:\d{1,2}[./-]\d{1,2}[./-](?:\d{4}|\d{2})|\d{4}[./-]\d{1,2}[./-]\d{1,2})\b")
    });
    for m in DATE_RE.find_iter(text) {
        let after = bounded_prefix(
            text[m.end()..]
                .trim_start_matches(['\'', '\u{2019}'])
                .trim_start_matches(|c: char| {
                    matches!(c, 't' | 'T' | 'd' | 'D' | 'a' | 'A' | 'e' | 'E')
                })
                .trim_start_matches([' ', '\t', '\u{a0}']),
            32,
        );
        let word_end = after
            .find(|c: char| !c.is_alphanumeric())
            .unwrap_or(after.len());
        let next = fold::loose(&after[..word_end]);
        if matches!(next.as_str(), "dogan" | "dogdu" | "dogumlu" | "dogmustur") {
            add(m.range(), BIRTH_DATE);
        }
    }
    for i in 0..tokens.len().saturating_sub(3) {
        let (t0, t1, t2) = (&tokens[i], &tokens[i + 1], &tokens[i + 2]);
        if t0.folded.len() <= 2
            && t0.folded.bytes().all(|b| b.is_ascii_digit())
            && month_number(&t1.folded).is_some()
            && matches!(t2.folded.len(), 2 | 4)
            && t2.folded.bytes().all(|b| b.is_ascii_digit())
        {
            let after = text[t2.range.end..].trim_start_matches(['\'', '\u{2019}']);
            let mut next_tok = i + 3;
            if after.len() < text[t2.range.end..].len()
                && tokens
                    .get(next_tok)
                    .is_some_and(|t| matches!(t.folded.as_str(), "da" | "de" | "ta" | "te"))
            {
                next_tok += 1;
            }
            if let Some(w) = tokens.get(next_tok) {
                if matches!(
                    w.folded.as_str(),
                    "dogan" | "dogdu" | "dogumlu" | "dogmustur"
                ) {
                    add(t0.range.start..t2.range.end, BIRTH_DATE);
                }
            }
        }
    }
}

fn month_number(folded: &str) -> Option<u8> {
    Some(match folded {
        "ocak" | "january" | "jan" => 1,
        "subat" | "february" | "feb" => 2,
        "mart" | "march" | "mar" => 3,
        "nisan" | "april" | "apr" => 4,
        "mayis" | "may" => 5,
        "haziran" | "june" | "jun" => 6,
        "temmuz" | "july" | "jul" => 7,
        "agustos" | "august" | "aug" => 8,
        "eylul" | "september" | "sep" => 9,
        "ekim" | "october" | "oct" => 10,
        "kasim" | "november" | "nov" => 11,
        "aralik" | "december" | "dec" => 12,
        _ => return None,
    })
}

fn canonical_date(value: &str) -> Option<String> {
    let normalized: String = value
        .chars()
        .map(|c| ascii_digit(c).map_or(c, |d| char::from(b'0' + d)))
        .collect();
    let tokens = fold::words(&normalized);
    if tokens.len() != 3 {
        return None;
    }
    let (a, b, c) = (&tokens[0].folded, &tokens[1].folded, &tokens[2].folded);
    let (year_str, m, d): (String, u32, u32) = if let Some(m) = month_number(b) {
        let y: u32 = c.parse().ok()?;
        let ys = if c.len() == 2 {
            format!("{y:02}")
        } else {
            format!("{y:04}")
        };
        (ys, u32::from(m), a.parse().ok()?)
    } else if a.len() == 4 {
        let y: u32 = a.parse().ok()?;
        (format!("{y:04}"), b.parse().ok()?, c.parse().ok()?)
    } else {
        let y: u32 = c.parse().ok()?;
        let ys = if c.len() == 2 {
            format!("{y:02}")
        } else {
            format!("{y:04}")
        };
        (ys, b.parse().ok()?, a.parse().ok()?)
    };
    if (1..=12).contains(&m) && (1..=31).contains(&d) {
        Some(format!("{year_str}-{m:02}-{d:02}"))
    } else {
        None
    }
}

fn read_id_value(
    text: &str,
    start: usize,
    has_colon_or_eq: bool,
    has_no_word: bool,
) -> Option<Range<usize>> {
    let rest = &text[start..];
    let mut digits = 0usize;
    let mut letters = 0usize;
    let mut chars = 0usize;
    let mut gap = 0usize;
    let mut i = 0usize;
    let mut end = start;
    for c in rest.chars() {
        if ascii_digit(c).is_some() {
            digits += 1;
            chars += 1;
            i += c.len_utf8();
            end = start + i;
            gap = 0;
        } else if c.is_ascii_alphabetic() || matches!(c, '_' | 'Ç' | 'Ğ' | 'İ' | 'Ö' | 'Ş' | 'Ü')
        {
            gap = 0;
            letters += 1;
            chars += 1;
            i += c.len_utf8();
            end = start + i;
        } else if matches!(c, '/' | '-' | '.') {
            if chars == 0 || gap > 0 {
                break;
            }
            gap += 1;
            i += c.len_utf8();
        } else if matches!(c, ' ' | '\u{a0}' | '\u{202f}') && gap == 0 && chars < 32 {
            let after_space = &rest[i + c.len_utf8()..];
            let trimmed_after = after_space.trim_start_matches([' ', '\u{a0}', '\u{202f}']);
            let sep_len = after_space.len() - trimmed_after.len();
            // Spaced separator like `SZ - 2026 / 0412` (never swallow prose like ` - Ankara`).
            if let Some(sep) = trimmed_after
                .chars()
                .next()
                .filter(|&s| matches!(s, '-' | '/'))
            {
                let after_sep =
                    trimmed_after[sep.len_utf8()..].trim_start_matches([' ', '\u{a0}', '\u{202f}']);
                let next_ok = if after_sep
                    .chars()
                    .next()
                    .is_some_and(|n| ascii_digit(n).is_some())
                {
                    !starts_with_calendar_date(after_sep)
                } else {
                    let ul = after_sep
                        .chars()
                        .take_while(|ch| {
                            ch.is_ascii_uppercase()
                                || matches!(ch, 'Ç' | 'Ğ' | 'İ' | 'Ö' | 'Ş' | 'Ü')
                        })
                        .map(char::len_utf8)
                        .sum::<usize>();
                    let uc = after_sep[..ul].chars().count();
                    (1..=4).contains(&uc)
                        && after_sep[ul..].starts_with(['-', '/', '.', ' ', '\u{a0}'])
                };
                if next_ok {
                    gap += 1;
                    i += c.len_utf8()
                        + sep_len
                        + sep.len_utf8()
                        + (trimmed_after.len() - sep.len_utf8() - after_sep.len());
                    continue;
                }
            }
            // Do not absorb a trailing calendar date (`Sipariş No: 12345 01.01.2026`).
            if starts_with_calendar_date(after_space) {
                break;
            }
            // Cross spaces into 2+ digit chunks unless immediately followed by a unit/year word.
            let next_digits = after_space.bytes().take_while(u8::is_ascii_digit).count();
            if next_digits >= 2 && (digits > 0 || (1..=4).contains(&chars)) {
                let next_char = after_space.as_bytes().get(next_digits);
                let chunk_is_boundary = next_char.is_none_or(|b| !b.is_ascii_alphabetic());
                if chunk_is_boundary
                    && !followed_by_unit(text, start + i + c.len_utf8() + next_digits)
                {
                    gap += 1;
                    i += c.len_utf8();
                    continue;
                }
            }
            // Cross spaces into short uppercase code segments (`2026 KRM 0089`, `POL TR 2026 991`).
            let upper_len = after_space
                .chars()
                .take_while(|ch| {
                    ch.is_ascii_uppercase() || matches!(ch, 'Ç' | 'Ğ' | 'İ' | 'Ö' | 'Ş' | 'Ü')
                })
                .map(char::len_utf8)
                .sum::<usize>();
            let upper_chars = after_space[..upper_len].chars().count();
            if (1..=4).contains(&upper_chars) {
                let after_upper = &after_space[upper_len..];
                let folded_upper = fold::loose(&after_space[..upper_len]);
                let continues_code = !matches!(
                    folded_upper.as_str(),
                    "tl" | "try" | "usd" | "eur" | "gbp" | "kdv" | "ok"
                ) && (after_upper.starts_with(['-', '/', '.'])
                    || (after_upper.starts_with([' ', '\u{a0}'])
                        && after_upper
                            .trim_start_matches([' ', '\u{a0}'])
                            .bytes()
                            .take_while(u8::is_ascii_digit)
                            .count()
                            >= 2));
                if continues_code {
                    gap += 1;
                    i += c.len_utf8();
                    continue;
                }
            }
            break;
        } else {
            break;
        }
        if chars > 36 {
            break;
        }
    }
    let min_digits = if has_colon_or_eq { 2 } else { 3 };
    if digits < min_digits || chars < 3 {
        return None;
    }
    let slice = &text[start..end];
    if is_calendar_date(slice) {
        return None;
    }
    // Only apply unit filtering to purely numeric matches so codes like `SZ-2026-0412 yıllık` stay masked.
    if letters == 0 && followed_by_unit(text, end) {
        return None;
    }
    // Reject formatted decimal amounts like `Sözleşme: 12.500,00` without `no`/`kodu`.
    if letters == 0 && !has_no_word {
        if let Some(after_comma) = text[end..].strip_prefix(',') {
            let dec = after_comma.bytes().take_while(u8::is_ascii_digit).count();
            if dec == 2
                && after_comma
                    .as_bytes()
                    .get(2)
                    .is_none_or(|b| !b.is_ascii_alphanumeric())
            {
                return None;
            }
        }
    }
    // Reject bare counts followed by a prose sentence when no `no`/`kodu` word was used (`Müşteri: 1500 aktif kullanıcı`).
    if letters == 0 && !has_no_word && digits <= 4 && !slice.contains(['-', '/', '_', '.']) {
        let after = text[end..].trim_start_matches([' ', '\t', '\u{a0}']);
        if after.chars().next().is_some_and(char::is_lowercase) {
            return None;
        }
    }
    // Reject bare Turkish years like `2025` or `2026` unless introduced by `no`/`kodu`/`numarası`.
    if (!has_colon_or_eq || !has_no_word)
        && digits == 4
        && chars == 4
        && matches!(slice, s if s.starts_with("19") || s.starts_with("20"))
    {
        return None;
    }
    Some(start..end)
}

fn read_ip_clue_value(text: &str, start: usize) -> Option<Range<usize>> {
    let rest = bounded_prefix(&text[start..], 64);
    if let Some(m) = IPV4_RE.find(rest).filter(|m| m.start() == 0) {
        return Some(start..start + m.end());
    }
    if let Some(m) = IPV6_RE.find(rest).filter(|m| m.start() == 0) {
        return Some(start..start + m.end());
    }
    None
}

fn read_mac_clue_value(text: &str, start: usize) -> Option<Range<usize>> {
    let rest = bounded_prefix(&text[start..], 32);
    MAC_RE
        .find(rest)
        .filter(|m| m.start() == 0)
        .map(|m| start..start + m.end())
}

fn read_password_clue_value(
    text: &str,
    start: usize,
    has_colon_or_eq: bool,
) -> Option<Range<usize>> {
    const MAX_PW_BYTES: usize = 512;
    let rest = bounded_prefix(&text[start..], MAX_PW_BYTES + 2);
    // Quoted password right after the clue (`şifre "gizli!123"`).
    if let Some(quote) = rest
        .chars()
        .next()
        .filter(|&c| matches!(c, '"' | '\'' | '`'))
    {
        let inner = bounded_prefix(&rest[quote.len_utf8()..], MAX_PW_BYTES + 1);
        if let Some(close) = inner.find(quote) {
            if close > 0 && close <= MAX_PW_BYTES {
                let s = start + quote.len_utf8();
                return Some(s..s + close);
            }
        }
    }
    let token_len = rest.find(|c: char| c.is_whitespace()).unwrap_or(rest.len());
    let raw = &rest[..token_len];
    // Reject parenthetical notes and unclosed quotes when there is no `:` / `=` separator.
    if !has_colon_or_eq && raw.starts_with(['(', '[', '"', '\'']) {
        return None;
    }
    let after_raw = rest[token_len..].trim_start();
    let keep_dot = raw.ends_with('.') && after_raw.chars().next().is_some_and(char::is_lowercase);
    let token = if keep_dot {
        raw.trim_end_matches([',', ';', ')', ']', '"', '\''])
    } else {
        raw.trim_end_matches([',', ';', '.', ')', ']', '"', '\''])
    };
    if token.len() < 3 || token.len() > MAX_PW_BYTES {
        return None;
    }
    let has_digit = token.bytes().any(|b| b.is_ascii_digit());
    let has_symbol = token
        .bytes()
        .any(|b| matches!(b, b'!'..=b'/' | b':'..=b'@' | b'['..=b'`' | b'{'..=b'~'));
    let has_mixed_upper =
        token.chars().skip(1).any(char::is_uppercase) && token.chars().any(char::is_lowercase);
    // Reject plain slash-joined Turkish words like `sıfırlama/değiştirme` without a separator.
    let is_slash_words = !has_colon_or_eq
        && !has_digit
        && !has_mixed_upper
        && token.contains('/')
        && token
            .split('/')
            .all(|part| part.chars().count() >= 3 && part.chars().all(char::is_lowercase));
    if is_slash_words {
        return None;
    }
    // Reject common Turkish prose words after `şifre:` / `parola:` when they lack password markers.
    const PASSWORD_PROSE_WORDS: &[&str] = &[
        "aktif",
        "ardisik",
        "belirleme",
        "belirlenmeli",
        "belirlenmelidir",
        "bos",
        "buyuk",
        "degisim",
        "degisimi",
        "degistirildi",
        "degistirme",
        "degistirilmeli",
        "degistirilmelidir",
        "duzenli",
        "eski",
        "gecerli",
        "gecersiz",
        "gerekli",
        "gereklidir",
        "girilmedi",
        "giriniz",
        "gonderildi",
        "guclu",
        "guncellendi",
        "guncellenmeli",
        "guncellenmelidir",
        "guvenli",
        "guvenligi",
        "hatirlatici",
        "her",
        "herhangi",
        "hic",
        "iptal",
        "karmasik",
        "kayip",
        "kimseyle",
        "kisa",
        "kucuk",
        "kullanici",
        "kullanilabilir",
        "kullanilamaz",
        "kural",
        "kurallari",
        "mutlaka",
        "olusturuldu",
        "otomatik",
        "ozel",
        "pasif",
        "paylasilmamalidir",
        "paylasmayin",
        "paylasmayiniz",
        "politika",
        "politikasi",
        "rakam",
        "saklamayin",
        "saklamayiniz",
        "sifirlama",
        "sifirlandi",
        "sistem",
        "tanimlandi",
        "tanimli",
        "tekrar",
        "unutuldu",
        "unutuldugunda",
        "unuttum",
        "uzun",
        "yeni",
        "yeniden",
        "yenileme",
        "yok",
        "yoktur",
        "yonetimi",
        "yoneticisi",
        "zorunlu",
        "zorunludur",
    ];
    if !has_digit && !has_symbol && !has_mixed_upper {
        let folded = fold::loose(token);
        if PASSWORD_PROSE_WORDS.contains(&folded.as_str()) {
            return None;
        }
        // A plain word followed by more lowercase Turkish prose on the same line (without `=`)
        // is a policy sentence (e.g. `Şifre: büyük harf içermelidir`), not a secret value.
        let is_eq = text[..start].trim_end().ends_with('=');
        if !is_eq {
            let line_rest = &text[start + token.len()..];
            let next_non_ws = line_rest.trim_start_matches([' ', '\t', '\u{a0}']);
            if next_non_ws.chars().next().is_some_and(char::is_lowercase) {
                return None;
            }
        }
    }
    if has_colon_or_eq || has_digit || has_symbol || has_mixed_upper {
        Some(start..start + token.len())
    } else {
        None
    }
}

fn read_vin_clue_value(text: &str, start: usize) -> Option<Range<usize>> {
    let rest = &text[start..];
    let mut digits = 0usize;
    let mut chars = 0usize;
    let mut end = start;
    for (offset, c) in rest.char_indices() {
        if ascii_digit(c).is_some() {
            digits += 1;
            chars += 1;
            end = start + offset + c.len_utf8();
        } else if c.is_ascii_alphabetic() {
            chars += 1;
            end = start + offset + c.len_utf8();
        } else if c == '-' && chars > 0 && chars < 18 {
            continue;
        } else {
            break;
        }
        if chars > 20 {
            return None;
        }
    }
    (digits >= 1 && (10..=20).contains(&chars) && !followed_by_unit(text, end))
        .then_some(start..end)
}

fn prev_word_folded(text: &str, start: usize) -> Option<String> {
    let before = text[..start].trim_end_matches([' ', '\t', '\u{a0}', ':', '.', '-', '/']);
    if before.is_empty() {
        return None;
    }
    let mut from = before.len().saturating_sub(32);
    while from < before.len() && !before.is_char_boundary(from) {
        from += 1;
    }
    let tail = &before[from..];
    let word_start = tail.rfind(|c: char| !c.is_alphanumeric()).map_or(0, |i| {
        i + tail[i..].chars().next().map_or(1, char::len_utf8)
    });
    let word = &tail[word_start..];
    (!word.is_empty()).then(|| fold::loose(word))
}

fn is_private_or_large_ipv4(ip: &str) -> bool {
    let Ok(addr) = ip.parse::<std::net::Ipv4Addr>() else {
        return false;
    };
    let [a, b, c, d] = addr.octets();
    addr.is_private()
        || addr.is_loopback()
        || addr.is_link_local()
        || a >= 100
        || b >= 100
        || c >= 100
        || d >= 100
}

fn parse_calendar_date_prefix(s: &str) -> Option<usize> {
    static DATE_PREFIX_RE: LazyLock<Regex> = LazyLock::new(|| {
        regex(
            r"^(?:(\d{1,2})([./-])(\d{1,2})([./-])(\d{2}|\d{4})|(\d{4})([./-])(\d{1,2})([./-])(\d{1,2}))\b",
        )
    });
    let bounded = bounded_prefix(s, 16);
    let caps = DATE_PREFIX_RE.captures(bounded)?;
    let whole = caps.get(0)?;
    let (day, month, year_ok): (u32, u32, bool) =
        if let (Some(d), Some(s1), Some(m), Some(s2), Some(y)) = (
            caps.get(1),
            caps.get(2),
            caps.get(3),
            caps.get(4),
            caps.get(5),
        ) {
            if s1.as_str() != s2.as_str() {
                return None;
            }
            let ys = y.as_str();
            let y_ok = ys.len() == 2 || ys.starts_with("19") || ys.starts_with("20");
            (d.as_str().parse().ok()?, m.as_str().parse().ok()?, y_ok)
        } else {
            let ys = caps.get(6)?.as_str();
            let s1 = caps.get(7)?.as_str();
            let m: u32 = caps.get(8)?.as_str().parse().ok()?;
            let s2 = caps.get(9)?.as_str();
            let d: u32 = caps.get(10)?.as_str().parse().ok()?;
            if s1 != s2 {
                return None;
            }
            let y_ok = ys.starts_with("19") || ys.starts_with("20");
            (d, m, y_ok)
        };
    (year_ok && (1..=12).contains(&month) && (1..=31).contains(&day)).then_some(whole.end())
}

fn starts_with_calendar_date(s: &str) -> bool {
    parse_calendar_date_prefix(s).is_some()
}

fn is_calendar_date(s: &str) -> bool {
    parse_calendar_date_prefix(s).is_some_and(|len| len == s.len())
}

fn has_amount_unit_at(text: &str, end: usize) -> bool {
    const AMOUNT_UNITS: &[&str] = &[
        "tl", "try", "lira", "lirasi", "kurus", "usd", "dolar", "eur", "euro", "gbp", "sterlin",
        "adet", "kg", "gr", "gram", "ton", "lt", "litre", "ml", "cm", "mm", "km", "mt", "metre",
        "m2", "m3",
    ];
    let rest = bounded_prefix(text[end..].trim_start_matches([' ', '\t', '\u{a0}']), 32);
    if rest.starts_with(['%', '₺', '$', '€', '£']) {
        return true;
    }
    let word_end = rest
        .find(|c: char| !c.is_alphanumeric())
        .unwrap_or(rest.len());
    let next = fold::loose(&rest[..word_end]);
    AMOUNT_UNITS.contains(&next.as_str())
}

fn followed_by_decimal_currency(text: &str, end: usize) -> bool {
    let Some(after_comma) = text[end..].strip_prefix(',') else {
        return false;
    };
    let dec_digits = after_comma.bytes().take_while(u8::is_ascii_digit).count();
    (1..=2).contains(&dec_digits) && has_amount_unit_at(text, end + 1 + dec_digits)
}

fn followed_by_amount_unit(text: &str, end: usize) -> bool {
    followed_by_decimal_currency(text, end) || has_amount_unit_at(text, end)
}

fn followed_by_unit(text: &str, end: usize) -> bool {
    if followed_by_decimal_currency(text, end) {
        return true;
    }
    let rest = bounded_prefix(text[end..].trim_start_matches([' ', '\t', '\u{a0}']), 32);
    if rest.starts_with(['%', '₺', '$', '€', '£']) {
        return true;
    }
    let word_end = rest
        .find(|c: char| !c.is_alphanumeric())
        .unwrap_or(rest.len());
    let next = fold::loose(&rest[..word_end]);
    UNIT_WORDS.contains(&next.as_str())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checksums_and_canonical_keys_work() {
        assert!(is_tckn(&[1, 0, 0, 0, 0, 0, 0, 0, 1, 4, 6]));
        assert!(!is_tckn(&[1, 0, 0, 0, 0, 0, 0, 0, 1, 4, 7]));
        assert!(is_luhn(&[4, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1]));
        assert!(!is_luhn(&[4, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 2]));
        assert_eq!(tr_iban_check_digits("0006100519786457841326"), Some(*b"33"));
        assert_eq!(
            value_key("TR33 0006 1005 1978 6457 8413 26", IBAN),
            value_key("0006 1005 1978 6457 8413 26", IBAN)
        );
        assert_eq!(
            value_key("10000000146", TCKN),
            value_key("1OOOOOOO146", TCKN)
        );
        assert_eq!(
            value_key("10000000146", TCKN),
            value_key("１００００００0146", TCKN)
        );
        assert_eq!(
            value_key("10000000146", TCKN),
            value_key(
                "bir sıfır sıfır sıfır sıfır sıfır sıfır sıfır bir dört altı",
                TCKN
            )
        );
        assert_eq!(
            value_key("0532 000 14 27", PHONE),
            value_key(
                "sıfır beş yüz otuz iki sıfır sıfır sıfır on dört yirmi yedi",
                PHONE
            )
        );
        assert_eq!(
            value_key("selcen@ornek.example", EMAIL),
            value_key("selcen (at) ornek (nokta) example", EMAIL)
        );
        assert_eq!(
            value_key("selcen@ornek.example", EMAIL),
            value_key("selcen et ornek nokta example", EMAIL)
        );
        assert_eq!(
            value_key("selcen@ornek.example", EMAIL),
            value_key("selcen ( at ) ornek ( nokta ) example", EMAIL)
        );
        assert_eq!(
            value_key("selcen@ornek.example", EMAIL),
            value_key("selcen (at) ornek nokta example", EMAIL)
        );
        assert_eq!(
            value_key("selcen@ornek.example", EMAIL),
            value_key("selcen＠ornek．example", EMAIL)
        );
        // Turkish word TCKN without diacritics (`dort`, not `dört`) must not treat `o` as `0`.
        assert_eq!(
            value_key("10000000146", TCKN),
            value_key("yuz sifir sifir sifir sifir sifir bir dort alti", TCKN)
        );
        // Turkish phone with `00900` / `900` prefix must share the same canonical key.
        assert_eq!(
            value_key("0532 000 14 27", PHONE),
            value_key("009005320001427", PHONE)
        );
        assert_eq!(
            value_key("0532 000 14 27", PHONE),
            value_key("9005320001427", PHONE)
        );
        // 24-digit TR IBAN without `TR` and `TR` IBAN with `O` for `0` share one key.
        assert_eq!(
            value_key("TR33 0006 1005 1978 6457 8413 26", IBAN),
            value_key("33 0006 1005 1978 6457 8413 26", IBAN)
        );
        assert_eq!(
            value_key("TR33 0006 1005 1978 6457 8413 26", IBAN),
            value_key("TR33 OOO6 1OO5 1978 6457 8413 26", IBAN)
        );
        // Tax ID with `O` for `0`.
        assert_eq!(
            value_key("1234567890", TAX_ID),
            value_key("123456789O", TAX_ID)
        );
        // IPv6 canonical equivalence.
        assert_eq!(
            value_key("2001:0db8:0000:0000:0000:0000:0000:0001", IP),
            value_key("2001:DB8::1", IP)
        );
        // Date with full-width digits.
        assert_eq!(
            value_key("14.03.1985", BIRTH_DATE),
            value_key("１４.０３.１９８５", BIRTH_DATE)
        );
        assert_eq!(
            value_key("14.03.1985", BIRTH_DATE),
            value_key("14 Mart 1985", BIRTH_DATE)
        );
        // Two-digit years do not guess the century.
        assert_eq!(
            value_key("14.03.85", BIRTH_DATE),
            value_key("14/3/85", BIRTH_DATE)
        );
        assert_ne!(
            value_key("14.03.85", BIRTH_DATE),
            value_key("14.03.1985", BIRTH_DATE)
        );
    }
}
