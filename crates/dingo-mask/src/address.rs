//! Finds Turkish and general street/postal addresses in free text.
//!
//! Two rules decide whether a span is hidden:
//! 1. An explicit Turkish or English address clue (`Adres:`, `Teslimat adresi:`, `Address:`, etc.)
//!    stands before the value; the clue stays readable and the value is masked up to the end of
//!    the line or a clear field/sentence separator.
//! 2. A strong multi-part structured address appears in text (two or more address markers together,
//!    a named street/neighborhood with a building number or postal code/city pair, or a postal code
//!    paired with a district/city pair).
//!
//! Ordinary prose words (`sokakta yürüdük`, `mahalle bakkalı`, `kat sayısı 3`, `daire alanı`,
//! `no problem`, `İstanbul'da toplantı var`) and non-postal address clues (`IP adresi:`,
//! `E-posta adresi:`) are left untouched. Scanning is line-oriented and bounded so long lines run
//! in linear time.

use std::ops::Range;

use crate::detect::{Span, Who};
use crate::fold::{self, Word};
use crate::pseudonym::ADDRESS;

/// Maximum number of tokens kept before the first marker in a structured address cluster.
const MAX_PREFIX_TOKENS: usize = 6;
/// Maximum number of tokens allowed between two consecutive markers in one cluster.
const MAX_GAP_TOKENS: usize = 6;
/// Maximum number of tokens inspected after a unit marker (`No:`, `Kat:`, `D:`).
const MAX_UNIT_VALUE_TOKENS: usize = 3;

/// Sorted folded names of all 81 Turkish provinces plus common short aliases.
const TURKISH_PROVINCES: &[&str] = &[
    "adana",
    "adiyaman",
    "afyon",
    "afyonkarahisar",
    "agri",
    "aksaray",
    "amasya",
    "ankara",
    "antalya",
    "ardahan",
    "artvin",
    "aydin",
    "balikesir",
    "bartin",
    "batman",
    "bayburt",
    "bilecik",
    "bingol",
    "bitlis",
    "bolu",
    "burdur",
    "bursa",
    "canakkale",
    "cankiri",
    "corum",
    "denizli",
    "diyarbakir",
    "duzce",
    "edirne",
    "elazig",
    "erzincan",
    "erzurum",
    "eskisehir",
    "gaziantep",
    "giresun",
    "gumushane",
    "hakkari",
    "hatay",
    "icel",
    "igdir",
    "isparta",
    "istanbul",
    "izmir",
    "kahramanmaras",
    "karabuk",
    "karaman",
    "kars",
    "kastamonu",
    "kayseri",
    "kilis",
    "kirikkale",
    "kirklareli",
    "kirsehir",
    "kmaras",
    "kocaeli",
    "konya",
    "kutahya",
    "malatya",
    "manisa",
    "mardin",
    "mersin",
    "mugla",
    "mus",
    "nevsehir",
    "nigde",
    "ordu",
    "osmaniye",
    "rize",
    "sakarya",
    "samsun",
    "sanliurfa",
    "siirt",
    "sinop",
    "sirnak",
    "sivas",
    "tekirdag",
    "tokat",
    "trabzon",
    "tunceli",
    "urfa",
    "usak",
    "van",
    "yalova",
    "yozgat",
    "zonguldak",
];

/// Modifiers immediately before `adres` / `adresi` / `address` that indicate a non-postal address.
const NON_POSTAL_CLUE_PREFIXES: &[&str] = &[
    "ag", "alan", "api", "bcc", "btc", "callback", "cc", "cuzdan", "dns", "domain", "email",
    "eposta", "eth", "from", "ftp", "hedef", "http", "https", "ip", "ipv4", "ipv6", "kaynak",
    "kripto", "link", "mac", "mail", "network", "redirect", "return", "server", "site", "ssh",
    "sunucu", "to", "url", "wallet", "web",
];

/// Allowed single-word modifiers immediately before Turkish `adres` / `adresi`.
const POSTAL_TR_CLUE_PREFIXES: &[&str] = &[
    "acik",
    "calisma",
    "depo",
    "ev",
    "fabrika",
    "fatura",
    "ikamet",
    "ikametgah",
    "iletisim",
    "is",
    "isyeri",
    "kargo",
    "kayitli",
    "kurumsal",
    "merkez",
    "ofis",
    "posta",
    "sevk",
    "sevkiyat",
    "sube",
    "tebligat",
    "teslimat",
    "ticari",
    "yeni",
    "eski",
];

/// Allowed single-word modifiers immediately before English `address`.
const POSTAL_EN_CLUE_PREFIXES: &[&str] = &[
    "billing",
    "business",
    "company",
    "correspondence",
    "delivery",
    "home",
    "hq",
    "headquarters",
    "mailing",
    "office",
    "physical",
    "postal",
    "registered",
    "residential",
    "shipping",
    "street",
    "work",
];

/// Placeholder values after an explicit address clue that carry no real address.
const EMPTY_PLACEHOLDERS: &[&str] = &[
    "yok",
    "yoktur",
    "bos",
    "belirtilmedi",
    "belirtilmemis",
    "girilmedi",
    "girilmemis",
    "bilinmiyor",
    "bilinmeyen",
    "paylasilmadi",
    "mevcut degil",
    "henuz yok",
    "tanimsiz",
    "eksik",
    "none",
    "null",
    "nil",
    "na",
    "n a",
    "tbd",
    "tba",
    "unknown",
    "pending",
    "empty",
    "missing",
    "unspecified",
];

/// Field labels that start a new field after `;`, `,`, `|`, `—`, or whitespace inside a clue line.
const OTHER_FIELD_LABELS: &[&str] = &[
    "ad",
    "ad soyad",
    "aciklama",
    "banka",
    "belge",
    "bilet",
    "cep",
    "cep tel",
    "cep telefonu",
    "contact",
    "date",
    "description",
    "dogum",
    "dogum tarihi",
    "e mail",
    "e posta",
    "email",
    "eposta",
    "faks",
    "fatura",
    "fatura no",
    "fax",
    "firma",
    "gsm",
    "hesap",
    "hesap no",
    "iban",
    "id",
    "ilan",
    "iletisim",
    "invoice",
    "is tel",
    "is telefonu",
    "isim",
    "kep",
    "kisi",
    "kodu",
    "konum",
    "koordinat",
    "mail",
    "mersis",
    "mersis no",
    "mobile",
    "musteri",
    "musteri no",
    "name",
    "not",
    "notlar",
    "note",
    "notes",
    "oda",
    "order",
    "phone",
    "police",
    "police no",
    "referans",
    "sicil",
    "sicil no",
    "siparis",
    "siparis no",
    "sirket",
    "soyad",
    "sozlesme",
    "sozlesme no",
    "sube",
    "tarih",
    "tax",
    "tax id",
    "tc",
    "tckn",
    "tel",
    "telefon",
    "telefon no",
    "ticaret sicil",
    "ticaret sicil no",
    "ticket",
    "vat",
    "vd",
    "vergi",
    "vergi dairesi",
    "vergi no",
    "vkn",
    "web",
    "website",
    "yetkili",
];

/// Non-address prefixes before `No:` so `Sipariş No: 123` never acts as a building number marker.
const NON_ADDRESS_NO_PREFIXES: &[&str] = &[
    "barkod", "belge", "bilet", "cep", "dekont", "destek", "dosya", "evrak", "faks", "fatura",
    "fis", "gsm", "hesap", "iban", "ilan", "imei", "irsaliye", "islem", "kalem", "kart", "kayit",
    "kimlik", "lot", "makbuz", "mersis", "musteri", "oda", "parti", "pasaport", "po", "police",
    "pr", "referans", "sasi", "satir", "sayfa", "seri", "sicil", "siparis", "sira", "sozlesme",
    "stok", "takip", "talep", "tc", "tckn", "tel", "telefon", "ticket", "urun", "vergi", "vkn",
];

/// Words immediately before `sitesi` that mark a website or portal rather than a housing complex.
const NON_ADDRESS_SITE_PREFIXES: &[&str] = &[
    "alisveris",
    "banka",
    "e",
    "eticaret",
    "haber",
    "ilan",
    "internet",
    "kisisel",
    "kurumsal",
    "musteri",
    "oyun",
    "portal",
    "resim",
    "resmi",
    "sinav",
    "sirket",
    "sosyal",
    "ticaret",
    "video",
    "web",
];

/// Turkish unit/currency words that disqualify a bare number from counting as a building number.
const UNIT_WORDS: &[&str] = &[
    "adet", "ay", "cm", "dakika", "dk", "dolar", "eur", "euro", "gbp", "gr", "gram", "gun", "kg",
    "kisi", "km", "koli", "kurus", "kutu", "lira", "litre", "lt", "m2", "m3", "metre", "ml", "mm",
    "mt", "paket", "parca", "puan", "saat", "saniye", "sn", "sterlin", "tane", "tl", "ton", "try",
    "usd", "yil", "yuzde",
];

/// Abbreviations that keep their trailing period when trimming punctuation from a clue-led value.
const KEEP_TRAILING_DOT: &[&str] = &[
    "apt", "ave", "bl", "blv", "blvd", "bulv", "cad", "cd", "dr", "fl", "kat", "ln", "mah", "mh",
    "no", "pk", "rd", "sit", "sk", "sok", "st", "ste",
];

/// Abbreviations before a sentence space that do not end the address sentence.
const NON_SENTENCE_END_ABBREV: &[&str] = &[
    "a", "apt", "av", "ave", "bl", "blv", "blvd", "bulv", "cad", "cd", "d", "dr", "fl", "ins", "k",
    "kat", "ln", "ltd", "mah", "mh", "mr", "mrs", "ms", "no", "osb", "pk", "prof", "rd", "san",
    "sht", "sit", "sk", "sok", "st", "ste", "sti", "tic",
];

/// Sentence-initial Turkish prose words excluded when extending backward before an address marker.
const PREFIX_STOPWORDS: &[&str] = &[
    "aciklama",
    "ad",
    "adres",
    "adresi",
    "adresimiz",
    "adresine",
    "adresinde",
    "adresinden",
    "adresleri",
    "ama",
    "ancak",
    "asagidaki",
    "ayrica",
    "banka",
    "baskan",
    "belge",
    "ben",
    "bilgi",
    "bilgisi",
    "bir",
    "biz",
    "bu",
    "bugun",
    "bulunan",
    "calisan",
    "cunku",
    "da",
    "de",
    "depo",
    "depomuz",
    "detay",
    "dosya",
    "dun",
    "ek",
    "ekte",
    "ekteki",
    "eposta",
    "eski",
    "evrak",
    "fabrika",
    "fabrikamiz",
    "fakat",
    "fatura",
    "firma",
    "firmamiz",
    "gibi",
    "gonderi",
    "gonderim",
    "gore",
    "guncel",
    "hemen",
    "hem",
    "hesap",
    "icin",
    "ikamet",
    "ikametgah",
    "ile",
    "iletisim",
    "ilgili",
    "ise",
    "kadar",
    "kargo",
    "kayitli",
    "ki",
    "kisi",
    "konum",
    "konumu",
    "lakin",
    "lutfen",
    "magazamiz",
    "mail",
    "mevcut",
    "mudur",
    "musteri",
    "musterimiz",
    "ne",
    "not",
    "o",
    "odeme",
    "ofis",
    "ofisimiz",
    "olan",
    "olarak",
    "once",
    "onlar",
    "ornek",
    "personel",
    "posta",
    "rapor",
    "sayin",
    "sen",
    "sevk",
    "sevkiyat",
    "siparis",
    "sirket",
    "sirketimiz",
    "siz",
    "sonra",
    "soyad",
    "sozlesme",
    "su",
    "sube",
    "subemiz",
    "tarafimiza",
    "tarafinizca",
    "teklif",
    "tel",
    "telefon",
    "teslim",
    "teslimat",
    "toplanti",
    "urun",
    "uzere",
    "ve",
    "veya",
    "ya",
    "yani",
    "yarin",
    "yer",
    "yeri",
    "yetkili",
    "yukaridaki",
];

/// Finds all address spans in `text`. Returned ranges are sorted and non-overlapping.
pub fn address_spans(text: &str) -> Vec<Span> {
    if text.len() < 4 {
        return Vec::new();
    }
    let mut spans = Vec::new();
    let mut line_start = 0;
    for line in text.split('\n') {
        let trimmed = line.strip_suffix('\r').unwrap_or(line);
        if trimmed.len() >= 4 {
            scan_line(trimmed, line_start, &mut spans);
        }
        line_start += line.len() + 1;
    }
    spans
}

/// Canonical comparison key for addresses so formatting, case, and diacritic variants share one
/// `Adres_N` pseudonym.
pub fn value_key(value: &str) -> String {
    let mut key = String::with_capacity(value.len());
    let mut need_space = false;
    for c in value.chars() {
        if fold::is_silent(c) {
            continue;
        }
        if c.is_alphanumeric() {
            if need_space && !key.is_empty() {
                key.push(' ');
            }
            need_space = false;
            key.extend(fold::plain(c));
        } else if !key.is_empty() {
            need_space = true;
        }
    }
    key
}

fn scan_line(line: &str, offset: usize, spans: &mut Vec<Span>) {
    let tokens = fold::words(line);
    if tokens.is_empty() {
        return;
    }

    let mut covered: Vec<Range<usize>> = Vec::new();
    find_clue_addresses(line, &tokens, &mut covered);

    let mut structured: Vec<Range<usize>> = Vec::new();
    find_structured_addresses(line, &tokens, &covered, &mut structured);

    let mut all = covered;
    all.extend(structured);
    all.sort_by_key(|range| (range.start, std::cmp::Reverse(range.end)));

    let mut last_end = 0;
    for range in all {
        if range.start >= last_end && range.end > range.start {
            last_end = range.end;
            spans.push(Span {
                range: (offset + range.start)..(offset + range.end),
                label: ADDRESS.to_owned(),
                who: Who::New,
            });
        }
    }
}

/// Detects explicit clue-led addresses (`Adres: ...`, `Address: ...`) and masks only the value.
fn find_clue_addresses(line: &str, tokens: &[Word], out: &mut Vec<Range<usize>>) {
    let mut i = 0;
    while i < tokens.len() {
        let Some((clue_end, _clue_tokens_end)) = match_clue_at(line, tokens, i) else {
            i += 1;
            continue;
        };
        let mut val_start = clue_end;
        // Skip optional closing markdown emphasis right after `:` (`**Adres:** value`).
        while let Some(c) = line[val_start..].chars().next() {
            if c.is_whitespace() || matches!(c, '*' | '_' | '`') {
                val_start += c.len_utf8();
            } else {
                break;
            }
        }
        if val_start >= line.len() {
            break;
        }

        let val_end = find_clue_value_end(line, val_start);
        if let Some(range) = trim_clue_value(line, val_start..val_end) {
            out.push(range.clone());
            // Advance past the consumed value so words inside it are not re-matched as clues.
            while i < tokens.len() && tokens[i].range.start < range.end {
                i += 1;
            }
            continue;
        }
        i += 1;
    }
}

/// Returns `(byte_after_separator, next_token_index)` when `tokens[i..]` is an explicit postal
/// address clue followed by `:` or `=`.
fn match_clue_at(line: &str, tokens: &[Word], i: usize) -> Option<(usize, usize)> {
    let word = tokens[i].folded.as_str();
    let prev = i.checked_sub(1).map(|p| tokens[p].folded.as_str());
    let prev_gap = i
        .checked_sub(1)
        .map_or("", |p| &line[tokens[p].range.end..tokens[i].range.start]);

    let is_tr_single = matches!(
        word,
        "adres" | "adresi" | "adresim" | "adresimiz" | "ikametgah"
    );
    let is_en_single = word == "address";
    if !is_tr_single && !is_en_single {
        return None;
    }

    // Require word boundary directly after the clue (skip `adresine`, `adresleri`, etc.).
    let raw = &line[tokens[i].range.clone()];
    if !raw.chars().all(|c| c.is_alphabetic() || fold::is_silent(c)) {
        return None;
    }

    // Reject non-postal clues such as `IP adresi:`, `E-posta adresi:`, `web address:`.
    if let Some(prev_word) = prev {
        if prev_word == "posta" && i >= 2 && tokens[i - 2].folded == "e" {
            let e_gap = &line[tokens[i - 2].range.end..tokens[i - 1].range.start];
            if e_gap == "-" || e_gap.trim().is_empty() {
                return None;
            }
        }
        if prev_gap.trim().is_empty() && prev_gap != "," && prev_gap != ";" && prev_gap != "|" {
            if NON_POSTAL_CLUE_PREFIXES.contains(&prev_word) {
                return None;
            }
            if is_tr_single
                && word == "adresi"
                && !POSTAL_TR_CLUE_PREFIXES.contains(&prev_word)
                && prev_word != "yeri"
                && prev_word != "merkez"
                && prev_word != "ikametgah"
                && !prev_gap.contains(['.', ':', ';', '|', '(', '"'])
            {
                // Reject phrases like `X adresi:` when X is an unknown technical modifier
                // (e.g. `sunucu adresi:`, `kasa adresi:`), unless it's clearly a postal modifier.
                return None;
            }
            if is_en_single
                && !POSTAL_EN_CLUE_PREFIXES.contains(&prev_word)
                && !prev_gap.contains(['.', ':', ';', '|', '(', '"'])
            {
                return None;
            }
        }
    }

    // Must be followed by optional markdown closing/spaces and then `:` or `=`.
    let after = &line[tokens[i].range.end..];
    let mut off = 0;
    let mut saw_sep = false;
    for c in after.chars() {
        if c == ':' || c == '=' {
            off += c.len_utf8();
            saw_sep = true;
            break;
        }
        if (c.is_whitespace() && !matches!(c, '\n' | '\r' | '\t')) || matches!(c, '*' | '_' | '`') {
            off += c.len_utf8();
        } else {
            break;
        }
    }
    if !saw_sep {
        return None;
    }
    let clue_end = tokens[i].range.end + off;
    // Reject `http://` / `https://` or `::` right after the clue.
    let rest = &line[clue_end..];
    if rest.starts_with([':', '=']) {
        return None;
    }
    Some((clue_end, i + 1))
}

/// Finds the end byte of a clue-led address value on a single line.
fn find_clue_value_end(line: &str, start: usize) -> usize {
    let slice = &line[start..];
    let mut in_paren = 0_usize;

    for (rel, c) in slice.char_indices() {
        let abs = start + rel;
        match c {
            '(' => in_paren += 1,
            ')' => {
                if in_paren == 0 {
                    return abs;
                }
                in_paren -= 1;
            }
            '|' | '\t' | '\r' | '\n' => return abs,
            ';' => {
                let after = &line[abs + 1..];
                if starts_other_field(after) || after.trim_start().is_empty() {
                    return abs;
                }
                if !starts_address_component(after) && has_inline_key_colon(after) {
                    return abs;
                }
            }
            ',' | '–' | '—' => {
                let after = &line[abs + c.len_utf8()..];
                if starts_other_field(after) {
                    return abs;
                }
            }
            '.' => {
                let after = &line[abs + 1..];
                if after.starts_with(' ') || after.starts_with('\t') {
                    let next = after.trim_start();
                    if starts_other_field(next) {
                        return abs;
                    }
                    // Stop at sentence boundary if the previous word is not an address abbreviation
                    // and the next word is not an address component.
                    let before = &line[start..abs];
                    if is_sentence_boundary(before, next) {
                        return abs;
                    }
                }
            }
            ' ' => {
                let after = &line[abs + 1..];
                // Stop before an unseparated trailing field label such as `Tel: 0532...`.
                if starts_other_field_with_colon(after) {
                    return abs;
                }
            }
            _ => {}
        }
    }
    line.len()
}

fn starts_other_field(after: &str) -> bool {
    let trimmed = after.trim_start_matches(|c: char| c.is_whitespace() || matches!(c, '*' | '`'));
    starts_other_field_with_colon(trimmed)
}

/// Returns a UTF-8-safe prefix of `text` of at most `max_bytes` bytes (compatible with MSRV 1.89).
fn prefix_slice(text: &str, max_bytes: usize) -> &str {
    let mut end = text.len().min(max_bytes);
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

fn starts_other_field_with_colon(text: &str) -> bool {
    let words = fold::words(prefix_slice(text, 48));
    if words.is_empty() {
        return false;
    }
    // Check 1-, 2-, and 3-word field prefixes followed by `:` or `=`.
    for len in [3, 2, 1] {
        if words.len() < len {
            continue;
        }
        let end = words[len - 1].range.end;
        let tail = text[end..].trim_start_matches(|c: char| {
            (c.is_whitespace() && c != '\n') || matches!(c, '*' | '_' | '`')
        });
        if !tail.starts_with([':', '=']) {
            continue;
        }
        let mut phrase = String::new();
        for (idx, w) in words[..len].iter().enumerate() {
            if idx > 0 {
                phrase.push(' ');
            }
            phrase.push_str(&w.folded);
        }
        if OTHER_FIELD_LABELS.contains(&phrase.as_str()) {
            return true;
        }
    }
    false
}

fn has_inline_key_colon(after: &str) -> bool {
    let trimmed = after.trim_start();
    let sample = prefix_slice(trimmed, 40);
    let words = fold::words(sample);
    if words.is_empty() || words.len() > 3 {
        return false;
    }
    let Some(colon_pos) = sample.find([':', '=']) else {
        return false;
    };
    let before = &sample[..colon_pos];
    let key_words = fold::words(before);
    !key_words.is_empty() && key_words.len() <= 3
}

fn starts_address_component(after: &str) -> bool {
    let words = fold::words(prefix_slice(after, 32));
    let Some(first) = words.first() else {
        return false;
    };
    matches!(
        first.folded.as_str(),
        "no" | "kat"
            | "k"
            | "d"
            | "daire"
            | "blok"
            | "apt"
            | "apartmani"
            | "bina"
            | "ic"
            | "dis"
            | "mah"
            | "mh"
            | "cad"
            | "cd"
            | "sok"
            | "sk"
            | "blv"
            | "bulv"
            | "pk"
            | "posta"
    )
}

fn is_sentence_boundary(before: &str, next: &str) -> bool {
    let Some(next_first_char) = next.chars().next() else {
        return false;
    };
    if !next_first_char.is_uppercase() {
        return false;
    }
    let prev_words = fold::words(before);
    let Some(prev) = prev_words.last() else {
        return false;
    };
    // Keep abbreviations (`Mah.`, `Cad.`, `Dr.`, `A.Ş.`) and single-letter initials (`M. Kemal`).
    if NON_SENTENCE_END_ABBREV.contains(&prev.folded.as_str()) {
        return false;
    }
    if prev.folded.chars().count() == 1 && prev.folded.chars().all(|c| c.is_alphabetic()) {
        return false;
    }
    // Keep ordinal numbers before street/floor words (`12. Sok.`, `5. Kat`, `3. Cad.`).
    if starts_address_component(next) {
        return false;
    }
    if prev.folded.chars().all(|c| c.is_ascii_digit()) {
        let next_words = fold::words(prefix_slice(next, 24));
        if let Some(nw) = next_words.first() {
            if matches!(
                nw.folded.as_str(),
                "mah"
                    | "mahalle"
                    | "mahallesi"
                    | "mh"
                    | "cad"
                    | "caddesi"
                    | "cd"
                    | "sok"
                    | "sokak"
                    | "sokagi"
                    | "sk"
                    | "blv"
                    | "bulvar"
                    | "bulvari"
                    | "kisimi"
                    | "kisim"
                    | "etap"
                    | "blok"
                    | "kat"
                    | "daire"
                    | "yil"
                    | "yili"
                    | "mayis"
                    | "ekim"
                    | "agustos"
            ) {
                return false;
            }
        }
    }
    true
}

fn trim_clue_value(line: &str, mut range: Range<usize>) -> Option<Range<usize>> {
    // Trim leading whitespace and balanced outer quotes/emphasis.
    while range.start < range.end {
        let c = line[range.start..].chars().next()?;
        if c.is_whitespace() || matches!(c, '*' | '_' | '`' | '-' | '–' | '—') {
            range.start += c.len_utf8();
        } else {
            break;
        }
    }
    while range.end > range.start {
        let c = line[..range.end].chars().next_back()?;
        if c.is_whitespace() || matches!(c, ',' | ';' | '|' | '*' | '_' | '`' | ':') {
            range.end -= c.len_utf8();
        } else {
            break;
        }
    }
    // Strip matching surrounding quotes (`"..."`, `'...'`, `“...”`).
    if range.end > range.start + 1 {
        let first = line[range.start..].chars().next()?;
        let last = line[..range.end].chars().next_back()?;
        if matches!((first, last), ('"', '"') | ('\'', '\'') | ('“', '”')) {
            range.start += first.len_utf8();
            range.end -= last.len_utf8();
        }
    }
    // Strip trailing period unless it belongs to a known address abbreviation.
    if line[..range.end].ends_with('.') {
        let without_dot = &line[range.start..range.end - 1];
        let words = fold::words(without_dot);
        let keep = words
            .last()
            .is_some_and(|w| KEEP_TRAILING_DOT.contains(&w.folded.as_str()));
        if !keep {
            range.end -= 1;
        }
    }
    // Final whitespace trim.
    let trimmed = line[range.clone()].trim();
    if trimmed.is_empty() {
        return None;
    }
    let lead = line[range.clone()].len() - line[range.clone()].trim_start().len();
    let start = range.start + lead;
    let end = start + trimmed.len();
    let value = &line[start..end];

    // Must contain at least one letter or digit and not be an empty placeholder.
    if !value.chars().any(char::is_alphanumeric) {
        return None;
    }
    let key = value_key(value);
    if key.is_empty() || EMPTY_PLACEHOLDERS.contains(&key.as_str()) {
        return None;
    }
    // Require at least 3 alphanumeric chars (prevents masking `Adres: ?`, `Adres: x`).
    if value.chars().filter(|c| c.is_alphanumeric()).count() < 3 {
        return None;
    }
    Some(start..end)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MarkerKind {
    Neighborhood,
    Street,
    Building,
    Unit,
    PostalCode,
    DistrictCity,
    EnglishStreet,
}

#[derive(Debug, Clone)]
struct Marker {
    tok_start: usize,
    tok_end: usize,
    byte_start: usize,
    byte_end: usize,
    kind: MarkerKind,
}

fn find_structured_addresses(
    line: &str,
    tokens: &[Word],
    covered: &[Range<usize>],
    out: &mut Vec<Range<usize>>,
) {
    let mut markers: Vec<Marker> = Vec::new();
    let mut i = 0;
    while i < tokens.len() {
        if is_covered(&tokens[i].range, covered) {
            i += 1;
            continue;
        }
        if let Some(marker) = match_marker(line, tokens, i) {
            i = marker.tok_end;
            markers.push(marker);
        } else {
            i += 1;
        }
    }
    if markers.is_empty() {
        return;
    }

    // Group nearby markers into clusters without crossing hard separators or covered clue spans.
    let mut c_start = 0;
    while c_start < markers.len() {
        let mut c_end = c_start;
        while c_end + 1 < markers.len()
            && can_join_markers(line, tokens, &markers[c_end], &markers[c_end + 1], covered)
        {
            c_end += 1;
        }
        let cluster = &markers[c_start..=c_end];
        if let Some(range) = qualify_and_extend(line, tokens, cluster, covered) {
            out.push(range);
        }
        c_start = c_end + 1;
    }
}

fn is_covered(range: &Range<usize>, covered: &[Range<usize>]) -> bool {
    covered
        .iter()
        .any(|c| range.start < c.end && range.end > c.start)
}

fn has_dot_after(line: &str, byte_end: usize) -> bool {
    line[byte_end..].starts_with('.')
}

fn match_marker(line: &str, tokens: &[Word], i: usize) -> Option<Marker> {
    let w = tokens[i].folded.as_str();
    let next = tokens.get(i + 1).map(|t| t.folded.as_str());
    let next2 = tokens.get(i + 2).map(|t| t.folded.as_str());
    let prev = i.checked_sub(1).map(|p| tokens[p].folded.as_str());

    // Multi-word Turkish markers.
    if w == "organize" && next == Some("sanayi") {
        let (tok_end, end_byte) = if next2 == Some("bolgesi") {
            (i + 3, tokens[i + 2].range.end)
        } else {
            (i + 2, tokens[i + 1].range.end)
        };
        return Some(Marker {
            tok_start: i,
            tok_end,
            byte_start: tokens[i].range.start,
            byte_end: end_byte,
            kind: MarkerKind::Building,
        });
    }
    if w == "sanayi" && next == Some("sitesi") {
        return Some(Marker {
            tok_start: i,
            tok_end: i + 2,
            byte_start: tokens[i].range.start,
            byte_end: tokens[i + 1].range.end,
            kind: MarkerKind::Building,
        });
    }
    if w == "san" && next == Some("sit") {
        let dot = has_dot_after(line, tokens[i + 1].range.end);
        return Some(Marker {
            tok_start: i,
            tok_end: i + 2,
            byte_start: tokens[i].range.start,
            byte_end: tokens[i + 1].range.end + usize::from(dot),
            kind: MarkerKind::Building,
        });
    }
    if w == "is" && matches!(next, Some("merkezi" | "hani")) {
        return Some(Marker {
            tok_start: i,
            tok_end: i + 2,
            byte_start: tokens[i].range.start,
            byte_end: tokens[i + 1].range.end,
            kind: MarkerKind::Building,
        });
    }
    if matches!(w, "ic" | "dis") && next == Some("kapi") {
        let (unit_tok_end, after_idx) = if next2 == Some("no") {
            (i + 3, i + 3)
        } else {
            (i + 2, i + 2)
        };
        let (tok_end, byte_end, _) =
            consume_unit_value(line, tokens, unit_tok_end, after_idx, false);
        return Some(Marker {
            tok_start: i,
            tok_end,
            byte_start: tokens[i].range.start,
            byte_end,
            kind: MarkerKind::Unit,
        });
    }
    if matches!(w, "bina" | "kapi") && next == Some("no") {
        let (tok_end, byte_end, has_number) = consume_unit_value(line, tokens, i + 2, i + 2, false);
        if has_number {
            return Some(Marker {
                tok_start: i,
                tok_end,
                byte_start: tokens[i].range.start,
                byte_end,
                kind: MarkerKind::Unit,
            });
        }
    }
    if w == "posta" && next == Some("kodu") {
        if let Some(code_tok) = tokens.get(i + 2) {
            if is_turkish_postal_code(line, code_tok) {
                return Some(Marker {
                    tok_start: i,
                    tok_end: i + 3,
                    byte_start: tokens[i].range.start,
                    byte_end: code_tok.range.end,
                    kind: MarkerKind::PostalCode,
                });
            }
        }
    }
    if w == "posta" && next == Some("kutusu") {
        let (tok_end, byte_end, has_number) = consume_unit_value(line, tokens, i + 2, i + 2, false);
        if has_number {
            return Some(Marker {
                tok_start: i,
                tok_end,
                byte_start: tokens[i].range.start,
                byte_end,
                kind: MarkerKind::Unit,
            });
        }
    }
    if w == "kume" && next == Some("evleri") {
        return Some(Marker {
            tok_start: i,
            tok_end: i + 2,
            byte_start: tokens[i].range.start,
            byte_end: tokens[i + 1].range.end,
            kind: MarkerKind::Street,
        });
    }

    // `PK: 34710` / `PK 34710` / `P.K.: 34710`
    if w == "pk" {
        if let Some(code_tok) = tokens.get(i + 1) {
            if is_turkish_postal_code(line, code_tok) {
                return Some(Marker {
                    tok_start: i,
                    tok_end: i + 2,
                    byte_start: tokens[i].range.start,
                    byte_end: code_tok.range.end,
                    kind: MarkerKind::PostalCode,
                });
            }
        }
    }
    if w == "p" && next == Some("k") {
        let gap = &line[tokens[i].range.end..tokens[i + 1].range.start];
        if gap == "." {
            if let Some(code_tok) = tokens.get(i + 2) {
                if is_turkish_postal_code(line, code_tok) {
                    return Some(Marker {
                        tok_start: i,
                        tok_end: i + 3,
                        byte_start: tokens[i].range.start,
                        byte_end: code_tok.range.end,
                        kind: MarkerKind::PostalCode,
                    });
                }
            }
        }
    }

    // Single-word Turkish neighborhood / street / boulevard markers.
    if matches!(w, "mah" | "mh" | "mahallesi") {
        let dot = has_dot_after(line, tokens[i].range.end);
        return Some(Marker {
            tok_start: i,
            tok_end: i + 1,
            byte_start: tokens[i].range.start,
            byte_end: tokens[i].range.end + usize::from(dot),
            kind: MarkerKind::Neighborhood,
        });
    }
    if matches!(
        w,
        "cad" | "cd" | "caddesi" | "sok" | "sk" | "sokagi" | "blv" | "bulv" | "bulvari"
    ) {
        let dot = has_dot_after(line, tokens[i].range.end);
        return Some(Marker {
            tok_start: i,
            tok_end: i + 1,
            byte_start: tokens[i].range.start,
            byte_end: tokens[i].range.end + usize::from(dot),
            kind: MarkerKind::Street,
        });
    }
    // Nominative `mahalle` / `cadde` / `sokak` / `bulvar` / `meydani`: only treat as a marker when
    // preceded by a name or ordinal number (`1. Cadde`, `Gül Sokak`), never standalone prose.
    if matches!(w, "mahalle" | "cadde" | "sokak" | "bulvar" | "meydani") {
        if let Some(p) = i.checked_sub(1) {
            if is_name_or_ordinal(line, &tokens[p])
                && !PREFIX_STOPWORDS.contains(&tokens[p].folded.as_str())
            {
                return Some(Marker {
                    tok_start: i,
                    tok_end: i + 1,
                    byte_start: tokens[i].range.start,
                    byte_end: tokens[i].range.end,
                    kind: if w == "mahalle" {
                        MarkerKind::Neighborhood
                    } else {
                        MarkerKind::Street
                    },
                });
            }
        }
    }

    // Building / site / plaza / block / OSB markers.
    if matches!(
        w,
        "apt" | "apartmani" | "osb" | "rezidans" | "residence" | "plaza"
    ) {
        let dot = has_dot_after(line, tokens[i].range.end);
        return Some(Marker {
            tok_start: i,
            tok_end: i + 1,
            byte_start: tokens[i].range.start,
            byte_end: tokens[i].range.end + usize::from(dot),
            kind: MarkerKind::Building,
        });
    }
    if matches!(w, "sit" | "sitesi") {
        if prev.is_some_and(|p| NON_ADDRESS_SITE_PREFIXES.contains(&p)) {
            return None;
        }
        let dot = has_dot_after(line, tokens[i].range.end);
        return Some(Marker {
            tok_start: i,
            tok_end: i + 1,
            byte_start: tokens[i].range.start,
            byte_end: tokens[i].range.end + usize::from(dot),
            kind: MarkerKind::Building,
        });
    }
    if w == "blok" {
        let (tok_end, byte_end, has_val) = consume_block_value(line, tokens, i);
        if has_val || i > 0 && is_block_prefix(line, &tokens[i - 1]) {
            return Some(Marker {
                tok_start: i,
                tok_end,
                byte_start: tokens[i].range.start,
                byte_end,
                kind: MarkerKind::Building,
            });
        }
    }

    // Unit markers: `No:`, `Kat:`, `K:`, `D:`, `Daire:`.
    if w == "no" {
        if prev.is_some_and(|p| NON_ADDRESS_NO_PREFIXES.contains(&p)) {
            return None;
        }
        let after = &line[tokens[i].range.end..];
        let has_punct = after.starts_with([':', '.']) || after.starts_with(" :");
        let (tok_end, byte_end, has_number) =
            consume_unit_value(line, tokens, i + 1, i + 1, !has_punct);
        if has_number {
            return Some(Marker {
                tok_start: i,
                tok_end,
                byte_start: tokens[i].range.start,
                byte_end,
                kind: MarkerKind::Unit,
            });
        }
        return None;
    }
    if matches!(w, "kat" | "daire") {
        let after = &line[tokens[i].range.end..];
        let has_punct = after.starts_with([':', '.']) || after.starts_with(" :");
        let (tok_end, byte_end, has_number) =
            consume_unit_value(line, tokens, i + 1, i + 1, !has_punct);
        if has_number {
            return Some(Marker {
                tok_start: i,
                tok_end,
                byte_start: tokens[i].range.start,
                byte_end,
                kind: MarkerKind::Unit,
            });
        }
        return None;
    }
    if matches!(w, "k" | "d") {
        // Single-letter `K:` / `D:` requires `:` or `.` right after the letter.
        let after = &line[tokens[i].range.end..];
        if after.starts_with([':', '.']) {
            let (tok_end, byte_end, has_number) =
                consume_unit_value(line, tokens, i + 1, i + 1, false);
            if has_number {
                return Some(Marker {
                    tok_start: i,
                    tok_end,
                    byte_start: tokens[i].range.start,
                    byte_end,
                    kind: MarkerKind::Unit,
                });
            }
        }
        return None;
    }

    // 5-digit Turkish postal code (`01000`..=`81999`).
    if is_turkish_postal_code(line, &tokens[i]) {
        // Skip postal-like numbers followed by currency/unit (`34710 TL`, `45000 adet`)
        // or decimal fraction (`12345,50`).
        let followed_by_unit = tokens
            .get(i + 1)
            .is_some_and(|t| UNIT_WORDS.contains(&t.folded.as_str()));
        let is_decimal = tokens.get(i + 1).is_some_and(|t| {
            let sep = &line[tokens[i].range.end..t.range.start];
            let next_raw = &line[t.range.clone()];
            (sep == "," || sep == ".")
                && next_raw.len() <= 2
                && next_raw.bytes().all(|b| b.is_ascii_digit())
        });
        if !followed_by_unit && !is_decimal {
            return Some(Marker {
                tok_start: i,
                tok_end: i + 1,
                byte_start: tokens[i].range.start,
                byte_end: tokens[i].range.end,
                kind: MarkerKind::PostalCode,
            });
        }
    }

    // District/City pair (`Kadıköy/İstanbul`, `Çankaya / Ankara`, `Nilüfer, Bursa`).
    if let Some(next_tok) = tokens.get(i + 1) {
        if is_district_city_pair(line, &tokens[i], next_tok) {
            return Some(Marker {
                tok_start: i,
                tok_end: i + 2,
                byte_start: tokens[i].range.start,
                byte_end: next_tok.range.end,
                kind: MarkerKind::DistrictCity,
            });
        }
    }

    // General English street suffix preceded by a house number and capitalized street name
    // (e.g. `221B Baker Street`, `1600 Pennsylvania Ave.`).
    if matches!(
        w,
        "street"
            | "avenue"
            | "boulevard"
            | "road"
            | "lane"
            | "parkway"
            | "terrace"
            | "ave"
            | "blvd"
            | "rd"
            | "st"
    ) {
        if let Some(start_tok) = english_street_prefix(line, tokens, i) {
            let dot = has_dot_after(line, tokens[i].range.end);
            return Some(Marker {
                tok_start: start_tok,
                tok_end: i + 1,
                byte_start: tokens[start_tok].range.start,
                byte_end: tokens[i].range.end + usize::from(dot),
                kind: MarkerKind::EnglishStreet,
            });
        }
    }

    None
}

fn english_street_prefix(line: &str, tokens: &[Word], i: usize) -> Option<usize> {
    // Look 2..=4 tokens back for a house number (like `221B`, `1600`, `42`) followed by
    // capitalized street name words.
    let mut j = i;
    let mut name_words = 0;
    while j > 0 && i - j < 4 {
        j -= 1;
        let gap = &line[tokens[j].range.end..tokens[j + 1].range.start];
        if !gap.chars().all(char::is_whitespace) {
            return None;
        }
        let raw = &line[tokens[j].range.clone()];
        let starts_digit = raw.chars().next().is_some_and(|c| c.is_ascii_digit());
        if starts_digit && name_words >= 1 && raw.len() <= 6 {
            return Some(j);
        }
        if raw.chars().next().is_some_and(char::is_uppercase) {
            name_words += 1;
        } else {
            return None;
        }
    }
    None
}

fn consume_block_value(line: &str, tokens: &[Word], i: usize) -> (usize, usize, bool) {
    let Some(next) = tokens.get(i + 1) else {
        return (i + 1, tokens[i].range.end, false);
    };
    let gap = &line[tokens[i].range.end..next.range.start];
    if !gap.contains(':') {
        return (i + 1, tokens[i].range.end, false);
    }
    let raw = &line[next.range.clone()];
    if raw.len() <= 4 && raw.chars().all(|c| c.is_ascii_alphanumeric()) {
        return (i + 2, next.range.end, true);
    }
    (i + 1, tokens[i].range.end, false)
}

fn is_block_prefix(line: &str, tok: &Word) -> bool {
    let raw = &line[tok.range.clone()];
    raw.len() <= 4
        && raw.chars().all(|c| c.is_ascii_alphanumeric())
        && raw
            .chars()
            .any(|c| c.is_ascii_digit() || c.is_ascii_uppercase())
}

/// Consumes a unit number/code right after `No:`, `Kat:`, `D:`, `Daire:`, `İç Kapı No:`.
fn consume_unit_value(
    line: &str,
    tokens: &[Word],
    base_tok_end: usize,
    start_idx: usize,
    strict_numeric_first: bool,
) -> (usize, usize, bool) {
    let base_byte_end = tokens[base_tok_end - 1].range.end;
    let Some(first) = tokens.get(start_idx) else {
        return (base_tok_end, base_byte_end, false);
    };
    let gap = &line[base_byte_end..first.range.start];
    if gap.contains([';', '|', '\t', '\n', '\r'])
        || !gap
            .chars()
            .all(|c| c.is_whitespace() || matches!(c, ':' | '.' | '-' | '#'))
    {
        return (base_tok_end, base_byte_end, false);
    }
    let first_raw = &line[first.range.clone()];
    let is_floor_word = matches!(
        first.folded.as_str(),
        "zemin" | "giris" | "bodrum" | "cati" | "teras" | "asma"
    );
    let is_num = first_raw.chars().next().is_some_and(|c| c.is_ascii_digit());
    let is_short_code = first_raw.len() <= 3
        && first_raw.chars().all(|c| c.is_ascii_alphanumeric())
        && first_raw.chars().any(|c| c.is_ascii_digit());
    let is_single_letter_door = !strict_numeric_first
        && first_raw.len() == 1
        && first_raw.chars().all(|c| c.is_ascii_alphabetic())
        && gap.contains(':');

    if !(is_num || is_short_code || is_floor_word || is_single_letter_door) {
        return (base_tok_end, base_byte_end, false);
    }

    let mut tok_end = start_idx + 1;
    let mut byte_end = first.range.end;
    // Allow chained door codes like `12/4`, `12/A`, `12-14`, `B / 12` up to MAX_UNIT_VALUE_TOKENS.
    while tok_end < tokens.len() && tok_end - start_idx < MAX_UNIT_VALUE_TOKENS {
        let next = &tokens[tok_end];
        let sep = &line[byte_end..next.range.start];
        if !matches!(sep.trim(), "/" | "-") {
            break;
        }
        let nraw = &line[next.range.clone()];
        let valid_part = nraw.len() <= 4
            && nraw.chars().all(|c| c.is_ascii_alphanumeric())
            && (nraw.chars().any(|c| c.is_ascii_digit())
                || (nraw.len() == 1 && nraw.chars().all(|c| c.is_ascii_alphabetic())));
        if !valid_part {
            break;
        }
        byte_end = next.range.end;
        tok_end += 1;
    }
    (tok_end, byte_end, true)
}

fn is_turkish_postal_code(line: &str, tok: &Word) -> bool {
    let raw = &line[tok.range.clone()];
    if raw.len() != 5 || !raw.bytes().all(|b| b.is_ascii_digit()) {
        return false;
    }
    let province: u8 = raw[..2].parse().unwrap_or(0);
    (1..=81).contains(&province)
}

fn is_district_city_pair(line: &str, first: &Word, second: &Word) -> bool {
    if !TURKISH_PROVINCES
        .binary_search(&second.folded.as_str())
        .is_ok()
    {
        return false;
    }
    if first.folded.chars().count() < 3
        || first.folded.chars().any(|c| c.is_ascii_digit())
        || PREFIX_STOPWORDS.contains(&first.folded.as_str())
        || UNIT_WORDS.contains(&first.folded.as_str())
    {
        return false;
    }
    let gap = &line[first.range.end..second.range.start];
    let sep = gap.trim();
    matches!(sep, "/" | "," | "-" | "–" | "—")
}

fn is_name_or_ordinal(line: &str, tok: &Word) -> bool {
    let raw = &line[tok.range.clone()];
    let Some(first) = raw.chars().next() else {
        return false;
    };
    if first.is_uppercase() {
        return true;
    }
    if first.is_ascii_digit() {
        // Accept ordinals (`12.`, `1042.`) or short numbers (`19`, `2`).
        return raw.len() <= 5;
    }
    false
}

fn can_join_markers(
    line: &str,
    tokens: &[Word],
    prev: &Marker,
    next: &Marker,
    covered: &[Range<usize>],
) -> bool {
    if next.tok_start < prev.tok_end {
        return false;
    }
    let gap_tokens = next.tok_start - prev.tok_end;
    if gap_tokens > MAX_GAP_TOKENS {
        return false;
    }
    let gap = &line[prev.byte_end..next.byte_start];
    if gap.contains(['|', '\t', '\n', '\r']) {
        return false;
    }
    if gap.contains(';') {
        // Allow `;` only right before another address unit/component.
        let next_word = tokens[next.tok_start].folded.as_str();
        if !matches!(
            next_word,
            "no" | "kat" | "k" | "d" | "daire" | "blok" | "ic" | "dis" | "pk" | "posta"
        ) {
            return false;
        }
    }
    // Don't cross covered clue-led spans.
    if is_covered(&(prev.byte_end..next.byte_start), covered) {
        return false;
    }
    // Don't bridge across unrelated field labels (`Tel:`, `E-posta:`).
    if gap.contains(':') {
        let mut s = prev.byte_end;
        while let Some(rel) = line[s..next.byte_start].find(':') {
            let colon = s + rel;
            let before = &line[prev.byte_end..colon];
            let kwords = fold::words(before);
            if let Some(kw) = kwords.last() {
                if OTHER_FIELD_LABELS.contains(&kw.folded.as_str()) {
                    return false;
                }
            }
            s = colon + 1;
        }
    }
    true
}

fn qualify_and_extend(
    line: &str,
    tokens: &[Word],
    cluster: &[Marker],
    covered: &[Range<usize>],
) -> Option<Range<usize>> {
    let has_street_or_nh = cluster
        .iter()
        .any(|m| matches!(m.kind, MarkerKind::Neighborhood | MarkerKind::Street));
    let has_building = cluster.iter().any(|m| m.kind == MarkerKind::Building);
    let has_unit = cluster.iter().any(|m| m.kind == MarkerKind::Unit);
    let has_postal = cluster.iter().any(|m| m.kind == MarkerKind::PostalCode);
    let has_city = cluster.iter().any(|m| m.kind == MarkerKind::DistrictCity);
    let has_en = cluster.iter().any(|m| m.kind == MarkerKind::EnglishStreet);

    // Qualify only strong multi-part addresses to preserve clean prose.
    let qualified = if has_en {
        true
    } else if cluster.len() >= 2 {
        // Two or more markers together, provided at least one is street/neighborhood/building/unit
        // OR postal code paired with district/city (`34710 Kadıköy/İstanbul`).
        has_street_or_nh || has_building || has_unit || (has_postal && has_city)
    } else {
        // Single marker: accept only street/neighborhood/building directly followed by a bare
        // building number (`Moda Cad. 12`, `Gül Sk. 8/A`).
        let m = &cluster[0];
        matches!(
            m.kind,
            MarkerKind::Neighborhood | MarkerKind::Street | MarkerKind::Building
        ) && bare_building_number_after(line, tokens, m).is_some()
    };

    if !qualified {
        return None;
    }

    let first = &cluster[0];
    let last = cluster.last()?;

    let mut byte_start = first.byte_start;
    if !matches!(
        first.kind,
        MarkerKind::Unit
            | MarkerKind::PostalCode
            | MarkerKind::DistrictCity
            | MarkerKind::EnglishStreet
    ) {
        byte_start = extend_backward(line, tokens, first.tok_start, byte_start, covered);
    }

    let mut byte_end = last.byte_end;
    let mut end_tok = last.tok_end;
    if let Some((b_end, t_end)) = bare_building_number_after(line, tokens, last) {
        if matches!(
            last.kind,
            MarkerKind::Neighborhood | MarkerKind::Street | MarkerKind::Building
        ) {
            byte_end = b_end;
            end_tok = t_end;
        }
    }

    // Extend over an optional trailing country name (`Türkiye`, `Turkey`) after city/postal code.
    if has_city || has_postal {
        if let Some(country) = tokens.get(end_tok) {
            let gap = &line[byte_end..country.range.start];
            if matches!(gap.trim(), "" | "," | "/" | "-")
                && matches!(country.folded.as_str(), "turkiye" | "turkey")
            {
                byte_end = country.range.end;
            }
        }
    }

    if byte_end <= byte_start {
        return None;
    }
    Some(byte_start..byte_end)
}

fn bare_building_number_after(
    line: &str,
    tokens: &[Word],
    marker: &Marker,
) -> Option<(usize, usize)> {
    let next = tokens.get(marker.tok_end)?;
    let gap = &line[marker.byte_end..next.range.start];
    if !gap.chars().all(|c| c.is_whitespace() || c == ',') {
        return None;
    }
    let raw = &line[next.range.clone()];
    if raw.len() > 5 || !raw.chars().next()?.is_ascii_digit() {
        return None;
    }
    // Exclude bare 4-digit years (`1900..=2100`) and numbers followed by units (`12 adet`, `45 TL`).
    if raw.len() == 4 && raw.bytes().all(|b| b.is_ascii_digit()) {
        let val: u32 = raw.parse().ok()?;
        if (1900..=2100).contains(&val) {
            return None;
        }
    }
    if tokens
        .get(marker.tok_end + 1)
        .is_some_and(|t| UNIT_WORDS.contains(&t.folded.as_str()))
    {
        return None;
    }
    // Accept `12`, `12A`, `12/4`, `12-14`.
    let mut end = next.range.end;
    let mut tok_end = marker.tok_end + 1;
    if let Some(part2) = tokens.get(tok_end) {
        let sep = &line[end..part2.range.start];
        let p2_raw = &line[part2.range.clone()];
        if matches!(sep.trim(), "/" | "-")
            && p2_raw.len() <= 3
            && p2_raw.chars().all(|c| c.is_ascii_alphanumeric())
            && (p2_raw.chars().any(|c| c.is_ascii_digit()) || p2_raw.len() == 1)
        {
            end = part2.range.end;
            tok_end += 1;
        }
    }
    Some((end, tok_end))
}

fn extend_backward(
    line: &str,
    tokens: &[Word],
    marker_tok: usize,
    mut byte_start: usize,
    covered: &[Range<usize>],
) -> usize {
    let mut count = 0;
    let mut idx = marker_tok;
    let marker_is_lower = line[tokens[marker_tok].range.clone()]
        .chars()
        .next()
        .is_some_and(char::is_lowercase);
    let mut lower_taken = 0_usize;
    while idx > 0 && count < MAX_PREFIX_TOKENS {
        let prev_tok = &tokens[idx - 1];
        if is_covered(&prev_tok.range, covered) {
            break;
        }
        let gap = &line[prev_tok.range.end..tokens[idx].range.start];
        // Stop at hard boundaries; allow whitespace, ordinal dots (`12.`), and initials (`M.`).
        if !gap.chars().all(|c| c.is_whitespace() || c == '-') {
            let is_dot = gap.trim() == "."
                && (prev_tok.folded.chars().all(|c| c.is_ascii_digit())
                    || NON_SENTENCE_END_ABBREV.contains(&prev_tok.folded.as_str())
                    || prev_tok.folded.chars().count() == 1);
            if !is_dot {
                break;
            }
        }
        if PREFIX_STOPWORDS.contains(&prev_tok.folded.as_str()) {
            break;
        }
        let raw = &line[prev_tok.range.clone()];
        let first = raw.chars().next();
        let is_cap = first.is_some_and(char::is_uppercase);
        let is_num = first.is_some_and(|c| c.is_ascii_digit()) && raw.len() <= 6;
        let is_lower_name = marker_is_lower
            && lower_taken < 2
            && first.is_some_and(char::is_lowercase)
            && prev_tok.folded.chars().count() >= 2
            && prev_tok.folded.chars().all(|c| c.is_alphabetic());
        if !(is_cap || is_num || is_lower_name) {
            break;
        }
        if is_lower_name {
            lower_taken += 1;
        }
        byte_start = prev_tok.range.start;
        idx -= 1;
        count += 1;
    }
    byte_start
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn provinces_table_is_strictly_sorted() {
        for pair in TURKISH_PROVINCES.windows(2) {
            assert!(
                pair[0] < pair[1],
                "TURKISH_PROVINCES out of order: {:?} >= {:?}",
                pair[0],
                pair[1]
            );
        }
    }

    #[test]
    fn prefix_slice_never_splits_multibyte_chars() {
        let s = "Şişli/İstanbul Çankaya/Ankara Nilüfer/Bursa İkitelli OSB";
        for max in 0..=s.len() {
            let p = prefix_slice(s, max);
            assert!(p.len() <= max);
            assert!(s.starts_with(p));
        }
        // Directly exercise clue scanning with multi-byte chars around boundaries 24/32/40/48.
        let line = "Adres: İıİıİıİıİıİıİıİıİıİıİıİıİıİıİıİıİıİıİıİı. Şğüöçşıİ";
        assert!(!address_spans(line).is_empty());
    }
}
