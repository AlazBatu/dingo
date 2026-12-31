//! Finds Turkish and general street/postal addresses in free text.
//!
//! Two rules decide whether a span is hidden:
//! 1. An explicit Turkish or English address clue (`Adres:`, `Teslimat adresi:`, `Address:`, etc.)
//!    stands before the value; the clue stays readable and the value is masked up to the end of
//!    the line (or the next non-empty line when the clue ends a line) or a clear field/sentence
//!    separator.
//! 2. A strong multi-part structured address appears in text (two or more compatible address
//!    markers together, a named street/neighborhood with a building number or postal code/city
//!    pair, or an adjacent postal code paired with a district/city pair).
//!
//! Ordinary prose words (`sokakta yürüdük`, `mahalle bakkalı`, `kat sayısı 3`, `daire alanı`,
//! `no problem`, `İstanbul'da toplantı var`) and non-postal address clues (`IP adresi:`,
//! `E-posta adresi:`, `web-adres:`) are left untouched. Every scan is bounded and two-pointer
//! based so long lines and repeated clues run in linear time `O(n)`.

use std::ops::Range;

use crate::detect::{Span, Who};
use crate::fold::{self, Word};
use crate::pseudonym::ADDRESS;

/// Maximum number of tokens kept before the first marker in a structured address cluster.
const MAX_PREFIX_TOKENS: usize = 6;
/// Maximum number of tokens allowed between two consecutive markers in one cluster.
const MAX_GAP_TOKENS: usize = 6;
/// Maximum byte length inspected inside a gap between two markers.
const MAX_GAP_BYTES: usize = 96;
/// Maximum number of tokens inspected after a unit marker (`No:`, `Kat:`, `D:`).
const MAX_UNIT_VALUE_TOKENS: usize = 3;
/// Maximum tail bytes scanned when inspecting the word right before `.` or `:`.
const TAIL_BYTES: usize = 32;

/// Sorted folded names of all 81 Turkish provinces (plus aliases) paired with plate codes `01..=81`.
const TURKISH_PROVINCES: &[(&str, u8)] = &[
    ("adana", 1),
    ("adiyaman", 2),
    ("afyon", 3),
    ("afyonkarahisar", 3),
    ("agri", 4),
    ("aksaray", 68),
    ("amasya", 5),
    ("ankara", 6),
    ("antalya", 7),
    ("ardahan", 75),
    ("artvin", 8),
    ("aydin", 9),
    ("balikesir", 10),
    ("bartin", 74),
    ("batman", 72),
    ("bayburt", 69),
    ("bilecik", 11),
    ("bingol", 12),
    ("bitlis", 13),
    ("bolu", 14),
    ("burdur", 15),
    ("bursa", 16),
    ("canakkale", 17),
    ("cankiri", 18),
    ("corum", 19),
    ("denizli", 20),
    ("diyarbakir", 21),
    ("duzce", 81),
    ("edirne", 22),
    ("elazig", 23),
    ("erzincan", 24),
    ("erzurum", 25),
    ("eskisehir", 26),
    ("gaziantep", 27),
    ("giresun", 28),
    ("gumushane", 29),
    ("hakkari", 30),
    ("hatay", 31),
    ("icel", 33),
    ("igdir", 76),
    ("isparta", 32),
    ("istanbul", 34),
    ("izmir", 35),
    ("kahramanmaras", 46),
    ("karabuk", 78),
    ("karaman", 70),
    ("kars", 36),
    ("kastamonu", 37),
    ("kayseri", 38),
    ("kilis", 79),
    ("kirikkale", 71),
    ("kirklareli", 39),
    ("kirsehir", 40),
    ("kmaras", 46),
    ("kocaeli", 41),
    ("konya", 42),
    ("kutahya", 43),
    ("malatya", 44),
    ("manisa", 45),
    ("mardin", 47),
    ("mersin", 33),
    ("mugla", 48),
    ("mus", 49),
    ("nevsehir", 50),
    ("nigde", 51),
    ("ordu", 52),
    ("osmaniye", 80),
    ("rize", 53),
    ("sakarya", 54),
    ("samsun", 55),
    ("sanliurfa", 63),
    ("siirt", 56),
    ("sinop", 57),
    ("sirnak", 73),
    ("sivas", 58),
    ("tekirdag", 59),
    ("tokat", 60),
    ("trabzon", 61),
    ("tunceli", 62),
    ("urfa", 63),
    ("usak", 64),
    ("van", 65),
    ("yalova", 77),
    ("yozgat", 66),
    ("zonguldak", 67),
];

/// Modifiers immediately before `adres` / `adresi` / `address` that indicate a non-postal address.
const NON_POSTAL_CLUE_PREFIXES: &[&str] = &[
    "ag", "alan", "api", "bcc", "btc", "callback", "cc", "cuzdan", "dns", "domain", "e", "email",
    "eposta", "eth", "from", "ftp", "hedef", "http", "https", "ip", "ipv4", "ipv6", "kaynak",
    "kripto", "link", "mac", "mail", "network", "redirect", "server", "site", "ssh", "sunucu",
    "to", "url", "wallet", "web",
];

/// Allowed single-word modifiers immediately before Turkish `adres` / `adresi` / `adresimiz`.
const POSTAL_TR_CLUE_PREFIXES: &[&str] = &[
    "acik",
    "alici",
    "alicinin",
    "ana",
    "bina",
    "binanin",
    "calisanin",
    "calisma",
    "daimi",
    "depo",
    "deposu",
    "ek",
    "eski",
    "ev",
    "evin",
    "fabrika",
    "fatura",
    "firma",
    "firmanin",
    "gecici",
    "gonderici",
    "gondericinin",
    "gonderim",
    "guncel",
    "hastane",
    "ikamet",
    "ikametgah",
    "ikincil",
    "iletisim",
    "is",
    "isletme",
    "isyeri",
    "kargo",
    "kargonun",
    "kayit",
    "kayitli",
    "kiracinin",
    "kisisel",
    "konut",
    "kullanicinin",
    "kurum",
    "kurumsal",
    "magaza",
    "magazanin",
    "malikin",
    "merkez",
    "merkezi",
    "muhatabin",
    "musteri",
    "musterinin",
    "ofis",
    "ofisi",
    "ofisin",
    "okul",
    "otel",
    "personelin",
    "posta",
    "resmi",
    "santiye",
    "sevk",
    "sevki",
    "sevkiyat",
    "sirket",
    "sirketin",
    "sube",
    "subenin",
    "subesi",
    "tam",
    "tebligat",
    "tesis",
    "teslim",
    "teslimat",
    "ticari",
    "uretim",
    "uyelik",
    "vergi",
    "yasal",
    "yazisma",
    "yeni",
    "yeri",
    "yetkilinin",
];

/// Allowed single-word modifiers immediately before English `address`.
const POSTAL_EN_CLUE_PREFIXES: &[&str] = &[
    "billing",
    "branch",
    "business",
    "campus",
    "company",
    "corporate",
    "correspondence",
    "current",
    "customer",
    "delivery",
    "factory",
    "full",
    "headquarters",
    "home",
    "hq",
    "invoice",
    "legal",
    "local",
    "mailing",
    "main",
    "office",
    "official",
    "permanent",
    "physical",
    "plant",
    "postal",
    "primary",
    "recipient",
    "registered",
    "residential",
    "return",
    "secondary",
    "sender",
    "service",
    "shipping",
    "site",
    "store",
    "street",
    "warehouse",
    "work",
];

/// Placeholder / validation-message values after an explicit clue that carry no real address.
const EMPTY_PLACEHOLDERS: &[&str] = &[
    "ayni",
    "aynidir",
    "bekleniyor",
    "belirtilmedi",
    "belirtilmemis",
    "bilgi yok",
    "bilinmiyor",
    "bilinmeyen",
    "bos",
    "bos birakilamaz",
    "bulunamadi",
    "bulunmuyor",
    "daha sonra iletilecek",
    "degisti",
    "dogru girilmelidir",
    "eklenecek",
    "eksik",
    "eksik bilgi",
    "ekte",
    "ekte yer almaktadir",
    "empty",
    "fatura uzerinde",
    "fatura uzerinde yazmaktadir",
    "gecersiz",
    "girilmedi",
    "girilmemis",
    "gizli",
    "gizlidir",
    "guncellendi",
    "guncellenecek",
    "hatali",
    "henuz girilmedi",
    "henuz yok",
    "kayit yok",
    "kayitli",
    "maskeli",
    "mevcut degil",
    "missing",
    "na",
    "n a",
    "nil",
    "none",
    "null",
    "onaylandi",
    "paylasilacak",
    "paylasilmadi",
    "paylasilmamis",
    "pending",
    "sistemde yok",
    "sorulacak",
    "sozlesmede belirtilmistir",
    "tanimsiz",
    "tba",
    "tbd",
    "teyit edilecek",
    "unknown",
    "unspecified",
    "veri yok",
    "yok",
    "yoktur",
    "yukarida",
    "yukaridaki",
    "yukaridaki gibi",
    "zorunlu alan",
];

/// Field labels that start a new field after `;`, `,`, `|`, `—`, `-`, `/`, or whitespace.
const OTHER_FIELD_LABELS: &[&str] = &[
    "aciklama",
    "ad",
    "ad soyad",
    "adres",
    "address",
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
    "note",
    "notes",
    "notlar",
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

/// Non-address prefixes before `No:` so `Sipariş No: 123` / `Karar No: 34` never act as a unit.
const NON_ADDRESS_NO_PREFIXES: &[&str] = &[
    "abone",
    "arac",
    "ariza",
    "ayet",
    "barkod",
    "baski",
    "belge",
    "bent",
    "beyanname",
    "bilet",
    "bolge",
    "bolum",
    "cagri",
    "calisan",
    "cek",
    "cep",
    "cihaz",
    "cilt",
    "dava",
    "dekont",
    "destek",
    "dosya",
    "ek",
    "emri",
    "esas",
    "evrak",
    "faks",
    "fatura",
    "fax",
    "fikra",
    "fis",
    "form",
    "gemi",
    "genelge",
    "grup",
    "gsm",
    "hat",
    "hesap",
    "iade",
    "iban",
    "icra",
    "ihracat",
    "ilan",
    "ilke",
    "imei",
    "irsaliye",
    "islem",
    "izin",
    "kalem",
    "kanun",
    "karar",
    "kargo",
    "kart",
    "kasa",
    "kayit",
    "kimlik",
    "kisim",
    "kod",
    "koli",
    "koltuk",
    "konteyner",
    "lisans",
    "lot",
    "madde",
    "makbuz",
    "makine",
    "masa",
    "mersis",
    "model",
    "musteri",
    "oda",
    "odeme",
    "ogrenci",
    "okul",
    "onay",
    "otobus",
    "oturum",
    "paket",
    "parca",
    "parti",
    "pasaport",
    "peron",
    "plaka",
    "pnr",
    "po",
    "police",
    "pos",
    "pr",
    "proje",
    "rapor",
    "ref",
    "referans",
    "rezervasyon",
    "ruhsat",
    "sasi",
    "satir",
    "sayac",
    "sayfa",
    "sayi",
    "sefer",
    "sekil",
    "senet",
    "seri",
    "sertifika",
    "sicil",
    "sikayet",
    "sinif",
    "siparis",
    "sira",
    "sku",
    "sozlesme",
    "stand",
    "standart",
    "stant",
    "stok",
    "sube",
    "sure",
    "surum",
    "tablo",
    "takip",
    "talep",
    "tc",
    "tckn",
    "teblig",
    "teklif",
    "tel",
    "telefon",
    "terminal",
    "tesisat",
    "ticket",
    "toplanti",
    "ucus",
    "urun",
    "uye",
    "vagon",
    "vergi",
    "versiyon",
    "vkn",
    "yapi",
    "yevmiye",
    "yonetmelik",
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

/// Turkish unit/currency/area words that disqualify a bare number from being a building number.
const UNIT_WORDS: &[&str] = &[
    "adet",
    "ay",
    "cm",
    "dakika",
    "dk",
    "dolar",
    "eur",
    "euro",
    "gbp",
    "gr",
    "gram",
    "gun",
    "kg",
    "kisi",
    "km",
    "koli",
    "kurus",
    "kutu",
    "lira",
    "litre",
    "lt",
    "m2",
    "m3",
    "metre",
    "metrekare",
    "ml",
    "mm",
    "mt",
    "paket",
    "parca",
    "puan",
    "saat",
    "saniye",
    "sn",
    "sterlin",
    "tane",
    "tl",
    "ton",
    "try",
    "usd",
    "yil",
    "yuzde",
];

/// Abbreviations that keep their trailing period when trimming punctuation from a clue-led value.
const KEEP_TRAILING_DOT: &[&str] = &[
    "apt", "ave", "bl", "blv", "blvd", "blvr", "bulv", "cad", "cd", "dr", "fl", "kat", "ln", "mah",
    "mh", "no", "pk", "rd", "sit", "sk", "sok", "st", "ste",
];

/// Abbreviations before a sentence space that do not end the address sentence.
const NON_SENTENCE_END_ABBREV: &[&str] = &[
    "a", "apt", "av", "ave", "bl", "blv", "blvd", "blvr", "bulv", "cad", "cd", "d", "dr", "fl",
    "ins", "k", "kat", "ln", "ltd", "mah", "mh", "mr", "mrs", "ms", "no", "osb", "pk", "prof",
    "rd", "san", "sht", "sit", "sk", "sok", "st", "ste", "sti", "tic",
];

/// Ordinary sentence-intro prose words excluded when extending backward before an address marker.
/// Neighborhood/street words such as `Yeni`, `Eski`, `Banka`, `Posta`, `Fabrika`, `Depo`, `Şube`,
/// `Ofis` are intentionally omitted so proper names like `Yeni Mah.` and `Eski Bağdat Cad.` stay intact.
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
    "baskan",
    "belge",
    "ben",
    "benim",
    "bilgi",
    "bilgisi",
    "bir",
    "biz",
    "bizim",
    "bu",
    "bugun",
    "bulunan",
    "butun",
    "calisan",
    "cunku",
    "da",
    "de",
    "depomuz",
    "detay",
    "diger",
    "dosya",
    "dun",
    "edildi",
    "ek",
    "ekte",
    "ekteki",
    "eposta",
    "evrak",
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
    "her",
    "hesap",
    "hic",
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
    "kendi",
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
    "ofisimiz",
    "olan",
    "olarak",
    "once",
    "onlar",
    "ornek",
    "personel",
    "planlandi",
    "rapor",
    "satildi",
    "sayin",
    "sen",
    "sevk",
    "sevkiyat",
    "siparis",
    "sirket",
    "sirketimiz",
    "siz",
    "sizin",
    "sonra",
    "soyad",
    "sozlesme",
    "su",
    "subemiz",
    "tarafinda",
    "tarafimiza",
    "tarafinizca",
    "teklif",
    "tel",
    "telefon",
    "teslim",
    "teslimat",
    "toplam",
    "toplanti",
    "tum",
    "urun",
    "uzere",
    "ve",
    "veya",
    "ya",
    "yada",
    "yani",
    "yapildi",
    "yarin",
    "yetkili",
    "yukaridaki",
];

/// Turkish month names used to reject dates like `Atatürk Cad. 29 Ekim` as bare building numbers.
const TURKISH_MONTHS: &[&str] = &[
    "ocak", "subat", "mart", "nisan", "mayis", "haziran", "temmuz", "agustos", "eylul", "ekim",
    "kasim", "aralik",
];

/// Lowercase prose words that never belong in the gap between two address markers.
const GAP_STOPWORDS: &[&str] = &[
    "ama",
    "ancak",
    "ayni",
    "aynidir",
    "bu",
    "bugun",
    "cunku",
    "da",
    "de",
    "edildi",
    "eski",
    "fakat",
    "gibi",
    "gore",
    "hem",
    "icin",
    "ile",
    "ise",
    "kadar",
    "ki",
    "lakin",
    "ne",
    "olan",
    "olarak",
    "once",
    "planlandi",
    "satildi",
    "sonra",
    "su",
    "tarafinda",
    "teslim",
    "toplam",
    "ve",
    "veya",
    "ya",
    "yani",
    "yapildi",
    "yeni",
    "yil",
];

/// Contact labels that delimit a clue-led address even without a colon when followed by a number.
const CONTACT_PREFIX_LABELS: &[&str] = &[
    "tel", "telefon", "gsm", "cep", "faks", "fax", "phone", "mobile",
];

/// Finds all address spans in `text`. Returned ranges are sorted and non-overlapping.
pub fn address_spans(text: &str) -> Vec<Span> {
    if text.len() < 4 {
        return Vec::new();
    }
    let mut spans = Vec::new();
    let mut line_start = 0;
    let mut pending_clue_line = false;

    for line in text.split('\n') {
        let trimmed = line.strip_suffix('\r').unwrap_or(line);
        let next_start = line_start + line.len() + 1;

        if pending_clue_line {
            let lead = trimmed.len() - trimmed.trim_start().len();
            let content = trimmed.trim();
            if content.is_empty() {
                line_start = next_start;
                continue;
            }
            pending_clue_line = false;
            if !starts_other_field_with_colon(content) && looks_like_address_line(content) {
                let val_end = find_clue_value_end(trimmed, lead);
                if let Some(range) = trim_clue_value(trimmed, lead..val_end) {
                    spans.push(Span {
                        range: (line_start + range.start)..(line_start + range.end),
                        label: ADDRESS.to_owned(),
                        who: Who::New,
                    });
                    // Scan the remainder of the line in case another field follows a separator.
                    let rest_start = range.end;
                    if rest_start < trimmed.len() {
                        scan_line(
                            &trimmed[rest_start..],
                            line_start + rest_start,
                            &mut spans,
                            &mut pending_clue_line,
                        );
                    }
                    line_start = next_start;
                    continue;
                }
            }
        }

        if trimmed.len() >= 4 {
            scan_line(trimmed, line_start, &mut spans, &mut pending_clue_line);
        }
        line_start = next_start;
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

fn scan_line(line: &str, offset: usize, spans: &mut Vec<Span>, trailing_clue: &mut bool) {
    let tokens = fold::words(line);
    if tokens.is_empty() {
        return;
    }

    let mut covered: Vec<Range<usize>> = Vec::new();
    *trailing_clue = find_clue_addresses(line, &tokens, &mut covered);

    let mut structured: Vec<Range<usize>> = Vec::new();
    find_structured_addresses(line, &tokens, &covered, &mut structured);

    // Two-pointer merge of sorted non-overlapping `covered` and `structured` ranges (`O(m)`).
    let (mut ci, mut si) = (0, 0);
    let mut last_end = 0;
    while ci < covered.len() || si < structured.len() {
        let range = match (covered.get(ci), structured.get(si)) {
            (Some(c), Some(s)) => {
                if (c.start, std::cmp::Reverse(c.end)) <= (s.start, std::cmp::Reverse(s.end)) {
                    ci += 1;
                    c
                } else {
                    si += 1;
                    s
                }
            }
            (Some(c), None) => {
                ci += 1;
                c
            }
            (None, Some(s)) => {
                si += 1;
                s
            }
            (None, None) => break,
        };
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
/// Returns `true` when the line ends with an explicit postal clue so the next non-empty line can
/// be inspected as its value.
fn find_clue_addresses(line: &str, tokens: &[Word], out: &mut Vec<Range<usize>>) -> bool {
    let mut i = 0;
    while i < tokens.len() {
        let Some(clue_end) = match_clue_at(line, tokens, i) else {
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
            return true;
        }

        let val_end = find_clue_value_end(line, val_start);
        if let Some(range) = trim_clue_value(line, val_start..val_end) {
            out.push(range);
        }
        // Always advance past `val_end` so repeated rejected clues (`Adres: - Adres: - ...`)
        // never trigger quadratic rescanning of the line.
        while i < tokens.len() && tokens[i].range.start < val_end {
            i += 1;
        }
        if i < tokens.len() && tokens[i].range.start == val_end {
            // Do not skip a clue that started right at `val_end`.
            continue;
        }
    }
    false
}

/// Returns the byte index directly after the clue separator (`:`, `=`, or `\t`) when `tokens[i]`
/// is an explicit postal address clue.
fn match_clue_at(line: &str, tokens: &[Word], i: usize) -> Option<usize> {
    let word = tokens[i].folded.as_str();
    let is_tr_single = matches!(
        word,
        "adres" | "adresi" | "adresim" | "adresimiz" | "ikametgah" | "ikametgahi" | "ikametgahimiz"
    );
    let is_en_single = word == "address";
    if !is_tr_single && !is_en_single {
        return None;
    }

    // Require alphabetic word directly (skip `adres1`, etc.).
    let raw = &line[tokens[i].range.clone()];
    if !raw.chars().all(|c| c.is_alphabetic() || fold::is_silent(c)) {
        return None;
    }

    // Reject non-postal clues such as `IP adresi:`, `E-posta adresi:`, `e-adres:`, `web-address:`.
    if let Some(p) = i.checked_sub(1) {
        let prev_word = tokens[p].folded.as_str();
        let prev_gap = &line[tokens[p].range.end..tokens[i].range.start];
        let trimmed_gap = prev_gap.trim();
        let is_attached = trimmed_gap.is_empty() || trimmed_gap == "-";

        if prev_word == "posta" && i >= 2 && tokens[i - 2].folded == "e" {
            let e_gap = &line[tokens[i - 2].range.end..tokens[i - 1].range.start];
            if e_gap == "-" || e_gap.trim().is_empty() {
                return None;
            }
        }
        if is_attached {
            if NON_POSTAL_CLUE_PREFIXES.contains(&prev_word) {
                return None;
            }
            if is_tr_single
                && word == "adresi"
                && !POSTAL_TR_CLUE_PREFIXES.contains(&prev_word)
                && !prev_gap.contains(['.', ':', ';', '|', '(', '"'])
            {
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

    // Must be followed by optional markdown closing/spaces (or parenthetical postal qualifier like
    // `Adres (Teslimat): ...`) and then `:`, `=`, or `\t`.
    let after = &line[tokens[i].range.end..];
    let mut off = 0;
    let mut saw_sep = false;
    let rest_trimmed = after.trim_start_matches(|c: char| {
        (c.is_whitespace() && !matches!(c, '\n' | '\r')) || matches!(c, '*' | '_' | '`')
    });
    if let Some(paren_inner) = rest_trimmed.strip_prefix('(') {
        if let Some(close) = prefix_slice(paren_inner, 48).find(')') {
            let inside = paren_inner[..close].trim();
            let inside_words = fold::words(inside);
            let ok_inside = !inside_words.is_empty()
                && inside_words.len() <= 2
                && inside_words.iter().all(|w| {
                    POSTAL_TR_CLUE_PREFIXES.contains(&w.folded.as_str())
                        || POSTAL_EN_CLUE_PREFIXES.contains(&w.folded.as_str())
                });
            if ok_inside {
                off = after.len() - paren_inner.len() + close + 1;
            }
        }
    }
    for c in after[off..].chars() {
        if matches!(c, ':' | '=' | '\t') {
            off += c.len_utf8();
            saw_sep = true;
            break;
        }
        if (c.is_whitespace() && !matches!(c, '\n' | '\r')) || matches!(c, '*' | '_' | '`') {
            off += c.len_utf8();
        } else {
            break;
        }
    }
    if !saw_sep {
        return None;
    }
    let clue_end = tokens[i].range.end + off;
    // Reject `::` or `==` right after the clue.
    if line[clue_end..].starts_with([':', '=']) {
        return None;
    }
    Some(clue_end)
}

/// Finds the end byte of a clue-led address value on a single line in `O(len)` time.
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
            ',' | '–' | '—' | '-' | '/' => {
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
                    // Inspect only the tail before `.` so repeated dots stay strictly `O(n)`.
                    let tail = suffix_slice(&line[start..abs], TAIL_BYTES);
                    if is_sentence_boundary(tail, next) {
                        return abs;
                    }
                }
            }
            ' ' => {
                let after = &line[abs + 1..];
                // Stop before a trailing field label (`Tel: ...`, `Adres: ...`, `Tel 0532...`).
                if starts_other_field_with_colon(after) || starts_contact_with_number(after) {
                    return abs;
                }
            }
            _ => {}
        }
    }
    line.len()
}

/// Returns a UTF-8-safe prefix of `text` of at most `max_bytes` bytes (compatible with MSRV 1.89).
fn prefix_slice(text: &str, max_bytes: usize) -> &str {
    let mut end = text.len().min(max_bytes);
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

/// Returns a UTF-8-safe suffix of `text` of at most `max_bytes` bytes (compatible with MSRV 1.89).
fn suffix_slice(text: &str, max_bytes: usize) -> &str {
    let mut start = text.len().saturating_sub(max_bytes);
    while start < text.len() && !text.is_char_boundary(start) {
        start += 1;
    }
    &text[start..]
}

fn starts_other_field(after: &str) -> bool {
    let trimmed = after.trim_start_matches(|c: char| c.is_whitespace() || matches!(c, '*' | '`'));
    starts_other_field_with_colon(trimmed) || starts_contact_with_number(trimmed)
}

fn starts_other_field_with_colon(text: &str) -> bool {
    let sample = prefix_slice(text, 48);
    if !sample.contains([':', '=']) {
        return false;
    }
    let words = fold::words(sample);
    if words.is_empty() {
        return false;
    }
    for len in [3, 2, 1] {
        if words.len() < len {
            continue;
        }
        let end = words[len - 1].range.end;
        let tail = sample[end..].trim_start_matches(|c: char| {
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
        // Also stop before a second postal clue such as `, Teslimat adresi:` or `Shipping address:`.
        let last = words[len - 1].folded.as_str();
        if matches!(last, "adres" | "adresi" | "ikametgah" | "address") {
            let prev = len.checked_sub(2).map(|p| words[p].folded.as_str());
            if prev.is_none_or(|p| {
                !NON_POSTAL_CLUE_PREFIXES.contains(&p)
                    && ((last == "address" && POSTAL_EN_CLUE_PREFIXES.contains(&p))
                        || (last != "address" && POSTAL_TR_CLUE_PREFIXES.contains(&p)))
            }) {
                return true;
            }
        }
    }
    false
}

/// Detects unpunctuated contact field transitions like `Tel 0532 123 45 67` or `Phone +1 555`.
fn starts_contact_with_number(text: &str) -> bool {
    let sample = prefix_slice(text, 32);
    let words = fold::words(sample);
    let Some(first) = words.first() else {
        return false;
    };
    if !CONTACT_PREFIX_LABELS.contains(&first.folded.as_str()) {
        return false;
    }
    let rest = sample[first.range.end..].trim_start();
    rest.starts_with(|c: char| c.is_ascii_digit() || c == '+' || c == '(')
}

fn has_inline_key_colon(after: &str) -> bool {
    let trimmed = after.trim_start();
    let sample = prefix_slice(trimmed, 40);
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
        "apt"
            | "apartmani"
            | "bina"
            | "blok"
            | "blv"
            | "bulv"
            | "bulvar"
            | "cad"
            | "cadde"
            | "cd"
            | "city"
            | "country"
            | "d"
            | "daire"
            | "dis"
            | "ic"
            | "il"
            | "ilce"
            | "k"
            | "kat"
            | "mah"
            | "mahalle"
            | "mh"
            | "no"
            | "osb"
            | "pk"
            | "plaza"
            | "posta"
            | "rezidans"
            | "sehir"
            | "semt"
            | "site"
            | "sitesi"
            | "sk"
            | "sok"
            | "sokak"
            | "state"
            | "ulke"
            | "zip"
    )
}

fn is_sentence_boundary(before_tail: &str, next: &str) -> bool {
    let Some(next_first_char) = next.chars().next() else {
        return false;
    };
    if !next_first_char.is_uppercase() {
        return false;
    }
    let prev_words = fold::words(before_tail);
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
    if starts_address_component(next) {
        return false;
    }
    if prev.folded.chars().all(|c| c.is_ascii_digit()) {
        // Keep `No: 12. Kadıköy/İstanbul` and `D: 4. 34710 Kadıköy/İstanbul` intact.
        if prev_words.len() >= 2
            && matches!(
                prev_words[prev_words.len() - 2].folded.as_str(),
                "no" | "kat" | "k" | "d" | "daire"
            )
        {
            return false;
        }
        let next_words = fold::words(prefix_slice(next, 24));
        if let Some(nw) = next_words.first() {
            if matches!(
                nw.folded.as_str(),
                "agustos"
                    | "blok"
                    | "blv"
                    | "bulvar"
                    | "bulvari"
                    | "cad"
                    | "caddesi"
                    | "cd"
                    | "daire"
                    | "ekim"
                    | "etap"
                    | "kat"
                    | "kisim"
                    | "kisimi"
                    | "mah"
                    | "mahalle"
                    | "mahallesi"
                    | "mayis"
                    | "mh"
                    | "sk"
                    | "sok"
                    | "sokagi"
                    | "sokak"
                    | "yil"
                    | "yili"
            ) {
                return false;
            }
            if is_province(&nw.folded)
                || next_words.get(1).is_some_and(|w2| is_province(&w2.folded))
            {
                return false;
            }
        }
    }
    true
}

fn trim_clue_value(line: &str, mut range: Range<usize>) -> Option<Range<usize>> {
    while range.start < range.end {
        let c = line[range.start..].chars().next()?;
        if c.is_whitespace() || matches!(c, '*' | '_' | '`' | '-' | '–' | '—' | '/') {
            range.start += c.len_utf8();
        } else {
            break;
        }
    }
    while range.end > range.start {
        let c = line[..range.end].chars().next_back()?;
        if c.is_whitespace()
            || matches!(
                c,
                ',' | ';' | '|' | '*' | '_' | '`' | ':' | '-' | '–' | '—' | '/'
            )
        {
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
        let words = fold::words(suffix_slice(without_dot, TAIL_BYTES));
        let keep = words
            .last()
            .is_some_and(|w| KEEP_TRAILING_DOT.contains(&w.folded.as_str()));
        if !keep {
            range.end -= 1;
        }
    }
    let trimmed = line[range.clone()].trim();
    if trimmed.is_empty() {
        return None;
    }
    let lead = line[range.clone()].len() - line[range.clone()].trim_start().len();
    let start = range.start + lead;
    let end = start + trimmed.len();
    let value = &line[start..end];

    if !value.chars().any(char::is_alphanumeric) {
        return None;
    }
    // Skip single URL, email, or IPv4 values so `patterns.rs` owns them without mislabeling.
    if is_non_postal_value(value) {
        return None;
    }
    let key = value_key(value);
    if key.is_empty() || EMPTY_PLACEHOLDERS.contains(&key.as_str()) {
        return None;
    }
    if value.chars().filter(|c| c.is_alphanumeric()).count() < 3 {
        return None;
    }
    Some(start..end)
}

fn looks_like_address_line(content: &str) -> bool {
    if content.contains(char::is_numeric) || content.contains('/') {
        return true;
    }
    let words = fold::words(prefix_slice(content, 128));
    words.iter().any(|w| {
        is_province(&w.folded)
            || matches!(
                w.folded.as_str(),
                "mah"
                    | "mahallesi"
                    | "mh"
                    | "cad"
                    | "caddesi"
                    | "cd"
                    | "sok"
                    | "sokagi"
                    | "sokak"
                    | "sk"
                    | "blv"
                    | "bulvari"
                    | "bulvar"
                    | "apt"
                    | "apartmani"
                    | "sit"
                    | "sitesi"
                    | "plaza"
                    | "rezidans"
                    | "osb"
                    | "street"
                    | "st"
                    | "ave"
                    | "avenue"
                    | "road"
                    | "rd"
                    | "blvd"
                    | "boulevard"
                    | "lane"
                    | "ln"
                    | "drive"
                    | "dr"
                    | "way"
                    | "suite"
                    | "floor"
                    | "box"
            )
    })
}

fn is_non_postal_value(value: &str) -> bool {
    let lower = value.to_ascii_lowercase();
    if lower.starts_with("http://") || lower.starts_with("https://") || lower.starts_with("www.") {
        return true;
    }
    if value.contains(char::is_whitespace) {
        return false;
    }
    if lower.contains('@') {
        return true;
    }
    // Bare IPv4 address.
    let mut parts = value.split('.');
    if parts.clone().count() == 4
        && parts.all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
    {
        return true;
    }
    // Bare MAC address (`AA:BB:CC:DD:EE:FF`).
    let mut hex_parts = value.split(':');
    hex_parts.clone().count() == 6
        && hex_parts.all(|p| p.len() == 2 && p.bytes().all(|b| b.is_ascii_hexdigit()))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MarkerKind {
    Neighborhood,
    Street,
    Building,
    Block,
    Unit,
    FloorOrDoorUnit,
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
    has_dot: bool,
    is_short_abbrev: bool,
    is_lower_case: bool,
    /// Weak nouns (`köyü`, `evleri`, `kulesi`, `yolu`, `asfaltı`) only support stronger markers.
    is_weak: bool,
}

impl Marker {
    fn is_street_or_nh(&self) -> bool {
        matches!(self.kind, MarkerKind::Neighborhood | MarkerKind::Street)
    }

    fn is_building_like(&self) -> bool {
        matches!(self.kind, MarkerKind::Building | MarkerKind::Block)
    }

    fn is_unit_like(&self) -> bool {
        matches!(self.kind, MarkerKind::Unit | MarkerKind::FloorOrDoorUnit)
    }
}

fn find_structured_addresses(
    line: &str,
    tokens: &[Word],
    covered: &[Range<usize>],
    out: &mut Vec<Range<usize>>,
) {
    let mut markers: Vec<Marker> = Vec::new();
    let mut cov_idx = 0_usize;
    let mut i = 0_usize;

    while i < tokens.len() {
        while cov_idx < covered.len() && covered[cov_idx].end <= tokens[i].range.start {
            cov_idx += 1;
        }
        if covered
            .get(cov_idx)
            .is_some_and(|c| tokens[i].range.start < c.end && tokens[i].range.end > c.start)
        {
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

    // Single-pass monotonic clustering and extension (`O(tokens + covered)`).
    let mut cov_prev = 0_usize;
    let mut c_start = 0_usize;
    while c_start < markers.len() {
        let mut c_end = c_start;
        while cov_prev < covered.len() && covered[cov_prev].end <= markers[c_start].byte_start {
            cov_prev += 1;
        }
        let prev_covered_end = cov_prev.checked_sub(1).map_or(0, |idx| covered[idx].end);
        let mut cov_mid = cov_prev;
        while c_end + 1 < markers.len() {
            while cov_mid < covered.len() && covered[cov_mid].end <= markers[c_end].byte_end {
                cov_mid += 1;
            }
            let crosses_covered = covered.get(cov_mid).is_some_and(|c| {
                c.start < markers[c_end + 1].byte_start && c.end > markers[c_end].byte_end
            });
            if !crosses_covered
                && can_join_markers(line, tokens, &markers[c_end], &markers[c_end + 1])
            {
                c_end += 1;
            } else {
                break;
            }
        }
        let cluster = &markers[c_start..=c_end];
        if let Some(range) = qualify_and_extend(line, tokens, cluster, prev_covered_end) {
            out.push(range);
        }
        c_start = c_end + 1;
    }
}

fn has_dot_after(line: &str, byte_end: usize) -> bool {
    line[byte_end..].starts_with('.')
}

fn is_token_lower(line: &str, tok: &Word) -> bool {
    line[tok.range.clone()]
        .chars()
        .next()
        .is_some_and(char::is_lowercase)
}

fn match_marker(line: &str, tokens: &[Word], i: usize) -> Option<Marker> {
    let w = tokens[i].folded.as_str();
    let next = tokens.get(i + 1).map(|t| t.folded.as_str());
    let next2 = tokens.get(i + 2).map(|t| t.folded.as_str());
    let prev = i.checked_sub(1).map(|p| tokens[p].folded.as_str());
    let lower = is_token_lower(line, &tokens[i]);

    // Multi-word Turkish markers.
    if w == "organize" && next == Some("sanayi") {
        let (tok_end, byte_end) = if next2 == Some("bolgesi") {
            (i + 3, tokens[i + 2].range.end)
        } else {
            (i + 2, tokens[i + 1].range.end)
        };
        return Some(Marker {
            tok_start: i,
            tok_end,
            byte_start: tokens[i].range.start,
            byte_end,
            kind: MarkerKind::Building,
            has_dot: false,
            is_short_abbrev: false,
            is_lower_case: lower,
            is_weak: false,
        });
    }
    if w == "o"
        && next == Some("s")
        && next2 == Some("b")
        && &line[tokens[i].range.end..tokens[i + 1].range.start] == "."
        && &line[tokens[i + 1].range.end..tokens[i + 2].range.start] == "."
    {
        let dot = has_dot_after(line, tokens[i + 2].range.end);
        return Some(Marker {
            tok_start: i,
            tok_end: i + 3,
            byte_start: tokens[i].range.start,
            byte_end: tokens[i + 2].range.end + usize::from(dot),
            kind: MarkerKind::Building,
            has_dot: dot,
            is_short_abbrev: false,
            is_lower_case: lower,
            is_weak: false,
        });
    }
    if w == "sanayi" && matches!(next, Some("sitesi" | "bolgesi")) {
        return Some(Marker {
            tok_start: i,
            tok_end: i + 2,
            byte_start: tokens[i].range.start,
            byte_end: tokens[i + 1].range.end,
            kind: MarkerKind::Building,
            has_dot: false,
            is_short_abbrev: false,
            is_lower_case: lower,
            is_weak: false,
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
            has_dot: dot,
            is_short_abbrev: !dot,
            is_lower_case: lower,
            is_weak: false,
        });
    }
    if (w == "is" && matches!(next, Some("merkezi" | "hani")))
        || (w == "ticaret" && next == Some("merkezi"))
    {
        return Some(Marker {
            tok_start: i,
            tok_end: i + 2,
            byte_start: tokens[i].range.start,
            byte_end: tokens[i + 1].range.end,
            kind: MarkerKind::Building,
            has_dot: false,
            is_short_abbrev: false,
            is_lower_case: lower,
            is_weak: false,
        });
    }
    if matches!(w, "ic" | "dis") && next == Some("kapi") {
        let (unit_tok_end, after_idx) = if next2 == Some("no") {
            (i + 3, i + 3)
        } else {
            (i + 2, i + 2)
        };
        let (tok_end, byte_end, has_number) =
            consume_unit_value(line, tokens, unit_tok_end, after_idx, false);
        if has_number {
            return Some(Marker {
                tok_start: i,
                tok_end,
                byte_start: tokens[i].range.start,
                byte_end,
                kind: MarkerKind::Unit,
                has_dot: false,
                is_short_abbrev: false,
                is_lower_case: lower,
                is_weak: false,
            });
        }
    }
    if matches!(w, "bina" | "kapi" | "daire" | "kat" | "blok") && next == Some("no") {
        let (tok_end, byte_end, has_number) = consume_unit_value(line, tokens, i + 2, i + 2, false);
        if has_number {
            return Some(Marker {
                tok_start: i,
                tok_end,
                byte_start: tokens[i].range.start,
                byte_end,
                kind: MarkerKind::Unit,
                has_dot: false,
                is_short_abbrev: false,
                is_lower_case: lower,
                is_weak: false,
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
                    has_dot: false,
                    is_short_abbrev: false,
                    is_lower_case: lower,
                    is_weak: false,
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
                has_dot: false,
                is_short_abbrev: false,
                is_lower_case: lower,
                is_weak: false,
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
            has_dot: false,
            is_short_abbrev: false,
            is_lower_case: lower,
            is_weak: false,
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
                    has_dot: false,
                    is_short_abbrev: false,
                    is_lower_case: lower,
                    is_weak: false,
                });
            }
        }
    }
    if w == "p" && next == Some("k") && &line[tokens[i].range.end..tokens[i + 1].range.start] == "."
    {
        if let Some(code_tok) = tokens.get(i + 2) {
            if is_turkish_postal_code(line, code_tok) {
                return Some(Marker {
                    tok_start: i,
                    tok_end: i + 3,
                    byte_start: tokens[i].range.start,
                    byte_end: code_tok.range.end,
                    kind: MarkerKind::PostalCode,
                    has_dot: false,
                    is_short_abbrev: false,
                    is_lower_case: lower,
                    is_weak: false,
                });
            }
        }
    }

    // Single-word Turkish neighborhood / village markers.
    if matches!(w, "mah" | "mh" | "mahallesi") {
        let dot = matches!(w, "mah" | "mh") && has_dot_after(line, tokens[i].range.end);
        let is_short = w == "mh" && !dot;
        return Some(Marker {
            tok_start: i,
            tok_end: i + 1,
            byte_start: tokens[i].range.start,
            byte_end: tokens[i].range.end + usize::from(dot),
            kind: MarkerKind::Neighborhood,
            has_dot: dot,
            is_short_abbrev: is_short,
            is_lower_case: lower,
            is_weak: false,
        });
    }
    if matches!(w, "koyu" | "beldesi") {
        return Some(Marker {
            tok_start: i,
            tok_end: i + 1,
            byte_start: tokens[i].range.start,
            byte_end: tokens[i].range.end,
            kind: MarkerKind::Neighborhood,
            has_dot: false,
            is_short_abbrev: false,
            is_lower_case: lower,
            is_weak: true,
        });
    }

    // Street / avenue / boulevard markers.
    if matches!(
        w,
        "cad"
            | "cd"
            | "caddesi"
            | "sok"
            | "sk"
            | "sokagi"
            | "blv"
            | "blvr"
            | "bulv"
            | "bulvari"
            | "yanyol"
            | "gecidi"
            | "cikmazi"
            | "mevkii"
    ) {
        let dot = has_dot_after(line, tokens[i].range.end);
        let is_short = matches!(w, "cd" | "sk") && !dot;
        return Some(Marker {
            tok_start: i,
            tok_end: i + 1,
            byte_start: tokens[i].range.start,
            byte_end: tokens[i].range.end + usize::from(dot),
            kind: MarkerKind::Street,
            has_dot: dot,
            is_short_abbrev: is_short,
            is_lower_case: lower,
            is_weak: false,
        });
    }
    if matches!(w, "yolu" | "asfalti") {
        return Some(Marker {
            tok_start: i,
            tok_end: i + 1,
            byte_start: tokens[i].range.start,
            byte_end: tokens[i].range.end,
            kind: MarkerKind::Street,
            has_dot: false,
            is_short_abbrev: false,
            is_lower_case: lower,
            is_weak: true,
        });
    }

    // Nominative `mahalle` / `cadde` / `sokak` / `bulvar` / `meydani`: require either a name or
    // ordinal number before it OR a nearby `no`/`kat`/`d` marker after it (for lowercase input).
    if matches!(w, "mahalle" | "cadde" | "sokak" | "bulvar" | "meydani") {
        let valid_prev = i.checked_sub(1).is_some_and(|p| {
            !PREFIX_STOPWORDS.contains(&tokens[p].folded.as_str())
                && (is_name_or_ordinal(line, &tokens[p])
                    || (lower && matches!(next, Some("no" | "kat" | "k" | "d" | "daire"))))
        });
        if valid_prev {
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
                has_dot: false,
                is_short_abbrev: false,
                is_lower_case: lower,
                is_weak: w == "meydani",
            });
        }
    }

    // Building / site / plaza / residence / OSB markers.
    if matches!(
        w,
        "apt" | "apartmani" | "osb" | "rezidans" | "residence" | "plaza" | "pasaji"
    ) {
        let dot = matches!(w, "apt") && has_dot_after(line, tokens[i].range.end);
        return Some(Marker {
            tok_start: i,
            tok_end: i + 1,
            byte_start: tokens[i].range.start,
            byte_end: tokens[i].range.end + usize::from(dot),
            kind: MarkerKind::Building,
            has_dot: dot,
            is_short_abbrev: false,
            is_lower_case: lower,
            is_weak: false,
        });
    }
    if matches!(
        w,
        "konutlari" | "evleri" | "lojmanlari" | "villalari" | "carsisi" | "kulesi" | "hani"
    ) {
        return Some(Marker {
            tok_start: i,
            tok_end: i + 1,
            byte_start: tokens[i].range.start,
            byte_end: tokens[i].range.end,
            kind: MarkerKind::Building,
            has_dot: false,
            is_short_abbrev: false,
            is_lower_case: lower,
            is_weak: true,
        });
    }
    if matches!(w, "sit" | "sitesi") {
        if prev.is_some_and(|p| NON_ADDRESS_SITE_PREFIXES.contains(&p)) {
            return None;
        }
        let dot = w == "sit" && has_dot_after(line, tokens[i].range.end);
        return Some(Marker {
            tok_start: i,
            tok_end: i + 1,
            byte_start: tokens[i].range.start,
            byte_end: tokens[i].range.end + usize::from(dot),
            kind: MarkerKind::Building,
            has_dot: dot,
            is_short_abbrev: false,
            is_lower_case: lower,
            is_weak: false,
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
                kind: MarkerKind::Block,
                has_dot: false,
                is_short_abbrev: false,
                is_lower_case: lower,
                is_weak: false,
            });
        }
    }

    // Unit markers: `No:`, `Numara:`, `Nr:`, `Kat:`, `K:`, `D:`, `Daire:`.
    if matches!(w, "no" | "numara" | "nr") {
        if w == "no" && prev.is_some_and(|p| NON_ADDRESS_NO_PREFIXES.contains(&p)) {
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
                has_dot: false,
                is_short_abbrev: false,
                is_lower_case: lower,
                is_weak: false,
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
            let followed_by_unit = !has_punct
                && tokens
                    .get(tok_end)
                    .is_some_and(|t| UNIT_WORDS.contains(&t.folded.as_str()));
            if !followed_by_unit {
                return Some(Marker {
                    tok_start: i,
                    tok_end,
                    byte_start: tokens[i].range.start,
                    byte_end,
                    kind: MarkerKind::FloorOrDoorUnit,
                    has_dot: false,
                    is_short_abbrev: false,
                    is_lower_case: lower,
                    is_weak: false,
                });
            }
        }
        return None;
    }
    if matches!(w, "k" | "d") {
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
                    kind: MarkerKind::FloorOrDoorUnit,
                    has_dot: false,
                    is_short_abbrev: lower,
                    is_lower_case: lower,
                    is_weak: false,
                });
            }
        }
        return None;
    }

    // 5-digit Turkish postal code (`01000`..=`81999`).
    if is_turkish_postal_code(line, &tokens[i]) {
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
                has_dot: false,
                is_short_abbrev: false,
                is_lower_case: false,
                is_weak: false,
            });
        }
    }

    // District/City pair (`Kadıköy/İstanbul`, `Çankaya / Ankara`, `Nilüfer, Bursa`, `Bursa / Nilüfer`).
    if let Some(next_tok) = tokens.get(i + 1) {
        if is_district_city_pair(line, &tokens[i], next_tok) {
            return Some(Marker {
                tok_start: i,
                tok_end: i + 2,
                byte_start: tokens[i].range.start,
                byte_end: next_tok.range.end,
                kind: MarkerKind::DistrictCity,
                has_dot: false,
                is_short_abbrev: false,
                is_lower_case: lower,
                is_weak: false,
            });
        }
    }

    // General English street suffix preceded by a non-year house number and capitalized street name.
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
                has_dot: dot,
                is_short_abbrev: false,
                is_lower_case: lower,
                is_weak: false,
            });
        }
    }

    None
}

fn english_street_prefix(line: &str, tokens: &[Word], i: usize) -> Option<usize> {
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
            // Exclude bare 4-digit years (`1950..=2099`) so `2024 Main Road` stays open.
            if raw.len() == 4 && raw.bytes().all(|b| b.is_ascii_digit()) {
                if let Ok(year) = raw.parse::<u32>() {
                    if (1950..=2099).contains(&year) {
                        return None;
                    }
                }
            }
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
    while tok_end < tokens.len() && tok_end - start_idx < MAX_UNIT_VALUE_TOKENS {
        let next = &tokens[tok_end];
        let sep = &line[byte_end..next.range.start];
        if !matches!(sep.trim(), "/" | "-") {
            break;
        }
        let nraw = &line[next.range.clone()];
        let valid_part = nraw.len() <= 3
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

fn province_code(folded: &str) -> Option<u8> {
    TURKISH_PROVINCES
        .binary_search_by_key(&folded, |(name, _)| *name)
        .ok()
        .map(|idx| TURKISH_PROVINCES[idx].1)
}

fn is_province(folded: &str) -> bool {
    province_code(folded).is_some()
}

fn is_district_city_pair(line: &str, first: &Word, second: &Word) -> bool {
    if first.folded.chars().count() < 3
        || second.folded.chars().count() < 3
        || first.folded.chars().any(|c| c.is_ascii_digit())
        || second.folded.chars().any(|c| c.is_ascii_digit())
        || PREFIX_STOPWORDS.contains(&first.folded.as_str())
        || UNIT_WORDS.contains(&first.folded.as_str())
        || PREFIX_STOPWORDS.contains(&second.folded.as_str())
        || UNIT_WORDS.contains(&second.folded.as_str())
    {
        return false;
    }
    let gap = &line[first.range.end..second.range.start];
    let sep = gap.trim();
    if !matches!(sep, "/" | "," | "-" | "–" | "—") {
        return false;
    }
    let first_is_prov = is_province(&first.folded);
    let second_is_prov = is_province(&second.folded);
    // Reject two-city lists such as `Ankara - İstanbul` or `Rize - Trabzon`.
    if first_is_prov && second_is_prov && (first.folded != second.folded || sep != "/") {
        return false;
    }
    if second_is_prov {
        // For comma/dash separators require a capitalized district name.
        if sep != "/"
            && !line[first.range.clone()]
                .chars()
                .next()
                .is_some_and(char::is_uppercase)
        {
            return false;
        }
        return true;
    }
    // Also accept `Province / District` (`Bursa / Nilüfer`, `İstanbul / Kadıköy`).
    if first_is_prov && sep == "/" {
        return line[second.range.clone()]
            .chars()
            .next()
            .is_some_and(char::is_uppercase);
    }
    false
}

fn is_name_or_ordinal(line: &str, tok: &Word) -> bool {
    let raw = &line[tok.range.clone()];
    let Some(first) = raw.chars().next() else {
        return false;
    };
    if first.is_uppercase() {
        return true;
    }
    first.is_ascii_digit() && raw.len() <= 5
}

fn can_join_markers(line: &str, tokens: &[Word], prev: &Marker, next: &Marker) -> bool {
    if next.tok_start < prev.tok_end {
        return false;
    }
    let gap_tokens = next.tok_start - prev.tok_end;
    if gap_tokens > MAX_GAP_TOKENS {
        return false;
    }
    let gap = &line[prev.byte_end..next.byte_start];
    if gap.len() > MAX_GAP_BYTES || gap.contains(['|', '\t', '\n', '\r']) {
        return false;
    }
    if gap.contains(';') {
        let next_word = tokens[next.tok_start].folded.as_str();
        if !starts_address_component(next_word) {
            return false;
        }
    }
    // Reject bridging across sentence-ending `. ` followed by a non-address clause.
    for (dot_rel, _) in gap.match_indices('.') {
        let after = &gap[dot_rel + 1..];
        if after.starts_with(' ') || after.starts_with('\t') {
            let tail = suffix_slice(&line[..prev.byte_end + dot_rel], TAIL_BYTES);
            let next_after = after.trim_start();
            if is_sentence_boundary(tail, next_after) {
                return false;
            }
        }
    }
    // Reject bridging across unrelated field labels (`Tel:`, `E-posta:`).
    if gap.contains(':') {
        let mut s = prev.byte_end;
        while let Some(rel) = line[s..next.byte_start].find(':') {
            let colon = s + rel;
            let tail = suffix_slice(&line[prev.byte_end..colon], TAIL_BYTES);
            let kwords = fold::words(tail);
            if let Some(kw) = kwords.last() {
                if OTHER_FIELD_LABELS.contains(&kw.folded.as_str()) {
                    return false;
                }
            }
            s = colon + 1;
        }
    }
    // Reject bridging across prose stopwords/clauses inside the gap.
    for tok in &tokens[prev.tok_end..next.tok_start] {
        let raw = &line[tok.range.clone()];
        let is_cap = raw.chars().next().is_some_and(char::is_uppercase);
        let is_num = raw.chars().next().is_some_and(|c| c.is_ascii_digit());
        if !is_cap && !is_num && GAP_STOPWORDS.contains(&tok.folded.as_str()) {
            return false;
        }
    }
    true
}

fn qualify_and_extend(
    line: &str,
    tokens: &[Word],
    cluster: &[Marker],
    prev_covered_end: usize,
) -> Option<Range<usize>> {
    let has_nh = cluster
        .iter()
        .any(|m| m.kind == MarkerKind::Neighborhood && !m.is_weak);
    let has_street = cluster
        .iter()
        .any(|m| m.kind == MarkerKind::Street && !m.is_weak);
    let has_street_or_nh = has_nh || has_street;
    let has_building = cluster
        .iter()
        .any(|m| m.kind == MarkerKind::Building && !m.is_weak);
    let has_block = cluster.iter().any(|m| m.kind == MarkerKind::Block);
    let has_unit = cluster.iter().any(|m| m.kind == MarkerKind::Unit);
    let has_floor_door = cluster
        .iter()
        .any(|m| m.kind == MarkerKind::FloorOrDoorUnit);
    let has_postal = cluster.iter().any(|m| m.kind == MarkerKind::PostalCode);
    let has_city = cluster.iter().any(|m| m.kind == MarkerKind::DistrictCity);
    let has_en = cluster.iter().any(|m| m.kind == MarkerKind::EnglishStreet);
    let has_non_short_anchor = cluster.iter().any(|m| {
        !m.is_short_abbrev && !m.is_weak && (m.is_street_or_nh() || m.kind == MarkerKind::Building)
    });

    let qualified = if has_en {
        true
    } else if cluster.len() >= 2 {
        if has_unit
            || (has_postal && has_city && has_adjacent_postal_city_matching(line, tokens, cluster))
            || ((has_postal || has_city)
                && (has_street_or_nh || has_building || has_block || has_floor_door))
            || (has_floor_door && (has_street_or_nh || has_building || has_block))
        {
            true
        } else if (has_nh && has_street)
            || (has_nh && has_building)
            || (has_street && has_building)
            || (has_building && has_block)
        {
            has_non_short_anchor
        } else if has_block || has_floor_door {
            // Reject `A Blok ... B Blok`, `Kat 3 ... Kat 4`, `Daire 12 ... Daire 15`, or
            // lowercase math `d: 3, k: 2`.
            let has_uppercase_kd_pair = cluster.iter().filter(|m| m.is_unit_like()).count() >= 2
                && cluster
                    .iter()
                    .filter(|m| m.is_unit_like())
                    .any(|m| !m.is_lower_case)
                && has_distinct_unit_prefixes(tokens, cluster);
            has_uppercase_kd_pair
        } else {
            false
        }
    } else {
        // Single marker: accept only non-weak dotted/full street/neighborhood/building with a
        // named prefix and a bare building number NOT followed by a lowercase word or month name.
        let m = &cluster[0];
        let full_tr_word = matches!(
            tokens[m.tok_start].folded.as_str(),
            "mahallesi" | "caddesi" | "sokagi" | "bulvari" | "apartmani" | "sitesi"
        );
        let eligible = !m.is_weak
            && (m.is_street_or_nh() || m.kind == MarkerKind::Building)
            && !m.is_short_abbrev
            && (m.has_dot || !m.is_lower_case || full_tr_word);
        eligible
            && has_prefix_name(line, tokens, m.tok_start, prev_covered_end)
            && bare_building_number_after(line, tokens, m, true).is_some()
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
            | MarkerKind::FloorOrDoorUnit
            | MarkerKind::PostalCode
            | MarkerKind::DistrictCity
            | MarkerKind::EnglishStreet
    ) {
        byte_start = extend_backward(line, tokens, first.tok_start, byte_start, prev_covered_end);
    } else if first.kind == MarkerKind::PostalCode && first.tok_start > 0 {
        // Include optional `TR-` prefix right before a postal code (`TR-34710`).
        let prev = &tokens[first.tok_start - 1];
        if prev.range.start >= prev_covered_end
            && prev.folded == "tr"
            && line[prev.range.end..byte_start].trim() == "-"
        {
            byte_start = prev.range.start;
        }
    }

    let mut byte_end = last.byte_end;
    let mut end_tok = last.tok_end;
    if last.is_street_or_nh() || last.is_building_like() {
        if let Some((b_end, t_end)) = bare_building_number_after(line, tokens, last, false) {
            byte_end = b_end;
            end_tok = t_end;
        }
    }

    // Extend over space-separated `District City` or bare `City` after a postal/street/unit.
    if !has_city && (has_postal || has_street_or_nh || has_unit || has_building || has_floor_door) {
        if let Some((b_end, t_end)) = trailing_city_after(line, tokens, byte_end, end_tok) {
            byte_end = b_end;
            end_tok = t_end;
        }
    }

    // Extend over an optional trailing country name (`Türkiye`, `Turkey`) after city/postal code.
    if has_city || has_postal || end_tok > last.tok_end {
        if let Some(country) = tokens.get(end_tok) {
            let gap = &line[byte_end..country.range.start];
            if matches!(gap.trim(), "" | "," | "/" | "-")
                && matches!(country.folded.as_str(), "turkiye" | "turkey")
            {
                byte_end = country.range.end;
            }
        }
    }

    (byte_end > byte_start).then_some(byte_start..byte_end)
}

fn has_distinct_unit_prefixes(tokens: &[Word], cluster: &[Marker]) -> bool {
    let mut first_word: Option<&str> = None;
    for m in cluster.iter().filter(|m| m.is_unit_like()) {
        let w = tokens[m.tok_start].folded.as_str();
        match first_word {
            None => first_word = Some(w),
            Some(prev) if prev != w => return true,
            Some(_) => {}
        }
    }
    false
}

fn has_adjacent_postal_city_matching(line: &str, tokens: &[Word], cluster: &[Marker]) -> bool {
    for pair in cluster.windows(2) {
        if pair[0].kind == MarkerKind::PostalCode
            && pair[1].kind == MarkerKind::DistrictCity
            && pair[1].tok_start <= pair[0].tok_end + 1
        {
            let code_tok = pair[0].tok_end.saturating_sub(1);
            let code_raw = &line[tokens[code_tok].range.clone()];
            let Some(first_two) = code_raw.get(..2) else {
                continue;
            };
            let Ok(plate) = first_two.parse::<u8>() else {
                continue;
            };
            let w1 = tokens[pair[1].tok_start].folded.as_str();
            let w2 = tokens[pair[1].tok_start + 1].folded.as_str();
            if province_code(w2) == Some(plate) || province_code(w1) == Some(plate) {
                return true;
            }
        }
    }
    false
}

fn has_prefix_name(
    line: &str,
    tokens: &[Word],
    marker_tok: usize,
    prev_covered_end: usize,
) -> bool {
    let Some(idx) = marker_tok.checked_sub(1) else {
        return false;
    };
    let prev = &tokens[idx];
    if prev.range.start < prev_covered_end || PREFIX_STOPWORDS.contains(&prev.folded.as_str()) {
        return false;
    }
    let gap = &line[prev.range.end..tokens[marker_tok].range.start];
    let ok_gap = gap.chars().all(|c| c.is_whitespace() || c == '-')
        || (gap.trim() == "." && prev.folded.chars().all(|c| c.is_ascii_digit()));
    let full_tr_word = matches!(
        tokens[marker_tok].folded.as_str(),
        "mahallesi" | "caddesi" | "sokagi" | "bulvari" | "apartmani" | "sitesi"
    );
    let lower_ok = full_tr_word
        && prev.folded.chars().count() >= 2
        && prev.folded.chars().all(|c| c.is_alphabetic());
    ok_gap && (is_name_or_ordinal(line, prev) || lower_ok)
}

fn trailing_city_after(
    line: &str,
    tokens: &[Word],
    byte_end: usize,
    end_tok: usize,
) -> Option<(usize, usize)> {
    let t1 = tokens.get(end_tok)?;
    let gap1 = &line[byte_end..t1.range.start];
    if !matches!(gap1.trim(), "" | "," | "/" | "-") {
        return None;
    }
    // `34710 İstanbul`, `Atatürk Bulvarı No: 45, Ankara`, `Bağdat Cad. No: 120 İstanbul`
    if is_province(&t1.folded) {
        return Some((t1.range.end, end_tok + 1));
    }
    // `34710 Kadıköy İstanbul` or `Moda Cad. No: 12 Kadıköy İstanbul`
    let t2 = tokens.get(end_tok + 1)?;
    let gap2 = &line[t1.range.end..t2.range.start];
    if matches!(gap2.trim(), "" | "/" | "," | "-")
        && is_province(&t2.folded)
        && !is_province(&t1.folded)
        && t1.folded.chars().count() >= 3
        && t1.folded.chars().all(|c| c.is_alphabetic())
        && !PREFIX_STOPWORDS.contains(&t1.folded.as_str())
        && !UNIT_WORDS.contains(&t1.folded.as_str())
        && (gap2.trim() == "/"
            || line[t1.range.clone()]
                .chars()
                .next()
                .is_some_and(char::is_uppercase))
    {
        return Some((t2.range.end, end_tok + 2));
    }
    None
}

fn bare_building_number_after(
    line: &str,
    tokens: &[Word],
    marker: &Marker,
    strict_end: bool,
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
    // For single-marker bare numbers (`Moda Cad. 12`), reject if followed by a lowercase word
    // (`Konut Sitesi 3 aşamadan oluşuyor`, `OSB 5 yeni fabrika açtı`) or a Turkish month name
    // (`Atatürk Cad. 29 Ekim`).
    if strict_end {
        if let Some(after) = tokens.get(tok_end) {
            let after_gap = &line[end..after.range.start];
            let starts_lower = line[after.range.clone()]
                .chars()
                .next()
                .is_some_and(char::is_lowercase);
            if after_gap.chars().all(char::is_whitespace)
                && (starts_lower || TURKISH_MONTHS.contains(&after.folded.as_str()))
            {
                return None;
            }
        }
    }
    Some((end, tok_end))
}

fn extend_backward(
    line: &str,
    tokens: &[Word],
    marker_tok: usize,
    mut byte_start: usize,
    prev_covered_end: usize,
) -> usize {
    let mut count = 0;
    let mut idx = marker_tok;
    let marker_is_lower = is_token_lower(line, &tokens[marker_tok]);
    let mut lower_taken = 0_usize;

    while idx > 0 && count < MAX_PREFIX_TOKENS {
        let prev_tok = &tokens[idx - 1];
        if prev_tok.range.start < prev_covered_end {
            break;
        }
        let gap = &line[prev_tok.range.end..tokens[idx].range.start];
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
        // Allow `10234 Nolu Sok.` / `10234 nolu sok.`
        let is_nolu = prev_tok.folded == "nolu" && idx >= 2 && {
            let num = &tokens[idx - 2];
            num.range.start >= prev_covered_end && num.folded.chars().all(|c| c.is_ascii_digit())
        };
        let is_lower_name = marker_is_lower
            && lower_taken < 3
            && first.is_some_and(char::is_lowercase)
            && prev_tok.folded.chars().count() >= 2
            && prev_tok.folded.chars().all(|c| c.is_alphabetic());
        if !(is_cap || is_num || is_nolu || is_lower_name) {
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
                pair[0].0 < pair[1].0,
                "TURKISH_PROVINCES out of order: {:?} >= {:?}",
                pair[0],
                pair[1]
            );
        }
        assert_eq!(province_code("istanbul"), Some(34));
        assert_eq!(province_code("ankara"), Some(6));
        assert_eq!(province_code("izmir"), Some(35));
        assert_eq!(province_code("bursa"), Some(16));
    }

    #[test]
    fn prefix_and_suffix_slices_never_split_multibyte_chars() {
        let s = "Şişli/İstanbul Çankaya/Ankara Nilüfer/Bursa İkitelli OSB";
        for max in 0..=s.len() {
            let p = prefix_slice(s, max);
            assert!(p.len() <= max);
            assert!(s.starts_with(p));
            let suf = suffix_slice(s, max);
            assert!(suf.len() <= max);
            assert!(s.ends_with(suf));
        }
        let line = "Adres: İıİıİıİıİıİıİıİıİıİıİıİıİıİıİıİıİıİıİıİı. Şğüöçşıİ";
        assert!(!address_spans(line).is_empty());
    }
}
