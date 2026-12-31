//! The other ways to write a known name: a company without its legal ending, a person with the last
//! name first or with initials, and one name alone. The search that replaces and the last check
//! both ask here what such a place in a text is.

use std::collections::HashSet;
use std::ops::Range;
use std::sync::LazyLock;

use regex::Regex;

use crate::apart::{self, Touch};
use crate::fold;
use crate::pseudonym::{self, Part, PERSON};
use crate::suspects;

/// How a text can name a value. The order only says which form of one value counts where two fit the
/// same letters. Whose name it is never depends on it: see [`crate::detect::Finder`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Shape {
    /// All of it.
    Whole,
    /// `Ayşe Yılmaz` of `Dr. Ayşe Yılmaz` and of `YILMAZ, Ayşe`.
    Plain,
    /// A short form that stands in a table, and so is searched for like a whole value.
    Cell,
    /// `Yılmaz Ayşe` and `YILMAZ, Ayşe`.
    Reversed,
    /// `Örnek Gıda` of `Örnek Gıda San. ve Tic. A.Ş.`
    Core,
    /// `Zerkova` of `Zerkova Lojistik`.
    Prefix,
    /// `Ayşe Yılmaz` of `Ayşe Nur Yılmaz`.
    Shortened,
    /// `Yılmaz Ayşe` of `Ayşe Nur Yılmaz`.
    ShortenedReversed,
    /// `A. Yılmaz` and `Yılmaz A.`
    Initials,
    First,
    Last,
}

impl Shape {
    /// Whether letters of another word can touch it. The other forms need a word of their own.
    pub fn can_be_inside(self) -> bool {
        self.is_all() || self == Self::Core
    }

    /// Whether all of the value is there in its order, so that signs, new lines and other letters
    /// around it do not count.
    pub fn is_all(self) -> bool {
        matches!(self, Self::Whole | Self::Plain | Self::Cell)
    }

    pub fn part(self) -> Part {
        match self {
            Self::Whole | Self::Plain | Self::Reversed => Part::Whole,
            Self::Cell
            | Self::Core
            | Self::Prefix
            | Self::Shortened
            | Self::ShortenedReversed
            | Self::Initials => Part::Short,
            Self::First => Part::First,
            Self::Last => Part::Last,
        }
    }
}

/// One way to write a value.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Form {
    pub shape: Shape,
    /// Every word of it is also an ordinary word, such as `Güven`.
    pub ordinary: bool,
    /// It has letters such as `ş`, so that `Sen` is not quite `Şen`.
    pub accents: bool,
    /// It has one word only.
    pub single: bool,
    /// The letters are the ones that it has before a vowel: `Arçeliğ` in `Arçeliği`.
    pub soft: bool,
    /// The user says that it is the name in small letters too, so `umut` is no ordinary word here.
    pub small: bool,
}

impl Form {
    fn new<'a>(shape: Shape, words: impl IntoIterator<Item = &'a str>) -> Self {
        let mut form = Self {
            shape,
            ordinary: true,
            accents: false,
            single: false,
            soft: false,
            small: false,
        };
        let mut count = 0;
        for word in words {
            count += 1;
            form.ordinary &= is_loose_word(&fold::loose(word));
            // `DENİZ` is `Deniz` in capitals.
            form.accents |= word.contains(|c: char| !c.is_ascii() && c != 'İ');
        }
        form.single = count == 1;
        form
    }

    pub fn whole(value: &str) -> Self {
        let words = fold::words(value);
        let words = words.iter().map(|word| &value[word.range.clone()]);
        Self::new(Shape::Whole, words)
    }
}

/// What a place with the letters of a form is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Reading {
    /// Something else.
    No,
    /// An ordinary word that could be the name. It stays and is counted.
    Count,
    /// The name if the whole one stands near it. Alone it is only counted.
    Near,
    Hide,
}

struct Words {
    exact: HashSet<&'static str>,
    loose: HashSet<String>,
}

/// Ordinary words that are also names of people or companies.
static WORDS: LazyLock<Words> = LazyLock::new(|| {
    let words = || include_str!("words.txt").split_whitespace();
    Words {
        exact: words().collect(),
        loose: words().map(fold::loose).collect(),
    }
});

/// The fewest letters that a text is searched for.
const SHORTEST: usize = 3;
/// A name with more words than this is only searched for as a whole.
const MOST_WORDS: usize = 4;

/// Places, folded. Companies are named after them, and a capital does not tell the two apart.
static PLACES: LazyLock<HashSet<&str>> = LazyLock::new(|| {
    "adana adiyaman afyon agri akdeniz aksaray amasya anadolu ankara antalya ardahan artvin asya \
     avrupa aydin balikesir bartin batman bayburt bilecik bingol bitlis bogazici bolu burdur bursa \
     canakkale cankiri corum denizli diyarbakir duzce edirne ege elazig erzincan erzurum eskisehir \
     gaziantep giresun gumushane hakkari hatay igdir isparta istanbul izmir karabuk karadeniz \
     karaman kars kastamonu kayseri kibris kilis kirikkale kirklareli kirsehir kocaeli konya \
     kutahya malatya manisa mardin marmara mersin mugla mus nevsehir nigde ordu osmaniye rize \
     sakarya samsun sanliurfa siirt sinop sirnak sivas tekirdag tokat trabzon trakya tunceli \
     turkiye usak van yalova yozgat zonguldak"
        .split_whitespace()
        .collect()
});

const TITLES_BEFORE: [&str; 14] = [
    "sn", "sayin", "bay", "bayan", "av", "avukat", "dr", "doktor", "prof", "doc", "muh", "uzm",
    "op", "ogr",
];
const TITLES_AFTER: [&str; 8] = [
    "hanim", "bey", "hoca", "abi", "abla", "usta", "efendi", "agabey",
];

/// The kind of a company, which its legal ending tells.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Legal {
    /// `San. ve Tic.` without the rest.
    Open,
    Joint,
    Limited,
    Foreign,
}

impl Legal {
    /// Whether two names with these endings can be the same company.
    pub fn fits(self, other: Self) -> bool {
        self == other || self == Self::Open || other == Self::Open
    }

    fn key(self) -> &'static str {
        match self {
            Self::Open => " san tic",
            Self::Joint => " as",
            Self::Limited => " ltd",
            Self::Foreign => " gmbh",
        }
    }
}

/// The words of a legal ending, folded. A longer one stands before those it starts with.
const LEGAL: [(&str, Option<Legal>); 26] = [
    ("sanayii", None),
    ("sanayi", None),
    ("san", None),
    ("ticaret", None),
    ("tic", None),
    ("ithalat", None),
    ("ith", None),
    ("ihracat", None),
    ("ihr", None),
    ("pazarlama", None),
    ("paz", None),
    ("dis", None),
    ("ve", None),
    ("anonimsirketi", Some(Legal::Joint)),
    ("anonimsirket", Some(Legal::Joint)),
    ("anonimsti", Some(Legal::Joint)),
    ("as", Some(Legal::Joint)),
    ("limitedsirketi", Some(Legal::Limited)),
    ("limitedsirket", Some(Legal::Limited)),
    ("limitedsti", Some(Legal::Limited)),
    ("limited", Some(Legal::Limited)),
    ("ltdsti", Some(Legal::Limited)),
    ("ltd", Some(Legal::Limited)),
    ("sti", Some(Legal::Limited)),
    ("gmbh", Some(Legal::Foreign)),
    ("inc", Some(Legal::Foreign)),
];

/// The legal ending at the start of `text`, and how long it is with the signs before it. Points
/// and spaces can be missing, but where it ends no word goes on.
pub fn legal_ending(text: &str) -> Option<(usize, Legal)> {
    // The longest ending in full words has less than 100 letters.
    let mut letters = String::new();
    let mut ends = Vec::new();
    for (at, c) in text.char_indices().take(160) {
        if c.is_alphanumeric() {
            for letter in fold::plain(c) {
                letters.push(letter);
                ends.resize(letters.len(), at + c.len_utf8());
            }
        } else if !(c.is_whitespace() || ".,-_/&()'".contains(c) || fold::is_silent(c)) {
            break;
        }
    }
    let (mut at, mut trade) = (0, 0);
    let mut found = None;
    while let Some((word, kind)) = LEGAL
        .iter()
        .find(|(word, _)| letters.get(at..).is_some_and(|rest| rest.starts_with(word)))
    {
        at += word.len();
        let end = ends[at - 1];
        let joins = ["ve", "dis"].contains(word);
        trade += usize::from(kind.is_none() && !joins);
        let legal = kind.or((trade > 1).then_some(Legal::Open));
        if let Some(legal) = legal.filter(|_| !joins && apart::ends_word(text, end)) {
            let point = usize::from(word.len() < 7 && text[end..].starts_with('.'));
            found = Some((end + point, legal));
        }
        if kind.is_some() {
            break;
        }
    }
    found
}

/// The company without its legal ending, and the kind.
pub fn company(value: &str) -> Option<(&str, Legal)> {
    let words = fold::words(value);
    let end = words.last()?.range.end;
    words.windows(2).find_map(|pair| {
        let core = &value[..pair[0].range.end];
        let (length, legal) = legal_ending(&value[pair[0].range.end..])?;
        let is_all = core.len() + length >= end;
        (is_all && core.chars().any(char::is_alphabetic)).then_some((core, legal))
    })
}

/// Words that stand between two names.
const JOINS: &str = r"ve|veya|veyahut|yahut|ya\s*da|[iİ]le|and|or|und|hem";

fn pattern(pattern: &str) -> Regex {
    Regex::new(pattern).expect("the pattern is constant")
}

/// What surely stands between the names in a cell with several, beside a comma and a new line. No
/// such list is complete, so [`is_unsure`] looks at what is left.
static BETWEEN: LazyLock<Regex> = LazyLock::new(|| {
    // Without `\b`, which makes the search slow. The point of `A.Ş. ve` belongs to the name.
    let words = format!(r"(?:^|[^\w.]+)(?:(?:{JOINS})(?:\W+|$))+");
    let signs = r"[()\[\]/\\;|+&\t•·=<>~:→]|\s[-\x{2013}\x{2014}]|[-\x{2013}\x{2014}]\s";
    pattern(&format!("(?i){words}|{signs}"))
});

/// The signs that no company has in its name.
static BETWEEN_COMPANIES: LazyLock<Regex> = LazyLock::new(|| pattern(r"[/\\;|\n\t•·=<>~:→]"));

/// Those that one company can have, as in `Örnek Gıda, Tekstil ve İnşaat Ltd. Şti.` Without such an
/// ending they stand between two.
static BETWEEN_SHORT_COMPANIES: LazyLock<Regex> = LazyLock::new(|| {
    pattern(r"[/\\;|\n\t•·=<>~:→,+()\[\]]|\s[-\x{2013}\x{2014}]|[-\x{2013}\x{2014}]\s")
});

/// What is left of a join at the edges of a company: `Vestel ve`, `ve Vestel`. `And Yapı` is a
/// name. For the other words and the numbers there see [`name_in`].
static EDGES: LazyLock<[Regex; 2]> = LazyLock::new(|| {
    const CAPITALS: &str = r"VE|VEYA|VEYAHUT|YAHUT|YA\s*DA|[İI]LE|AND|OR|UND|HEM";
    [
        pattern(&format!(r"^(?:\W|(?:{JOINS}|{CAPITALS})\b)+")),
        pattern(&format!(r"(?:[^\w.!)]|\b(?:{JOINS}|{CAPITALS}))+$")),
    ]
});

/// Words of jobs and departments, folded, which stand beside a name: `Can Öz (Satış Müdürü)`.
const JOBS: [&str; 64] = [
    "alma",
    "analist",
    "arge",
    "asistan",
    "baskan",
    "bilgi",
    "birim",
    "bolge",
    "bolum",
    "bordro",
    "ceo",
    "cfo",
    "danisman",
    "departman",
    "depo",
    "destek",
    "direktor",
    "eski",
    "finans",
    "genel",
    "hukuk",
    "idari",
    "ihracat",
    "ik",
    "iliski",
    "insan",
    "islem",
    "is",
    "isler",
    "it",
    "ithalat",
    "kalite",
    "kaynak",
    "kidemli",
    "koordinator",
    "kurucu",
    "lojistik",
    "merkez",
    "mudur",
    "muhasebe",
    "muhendis",
    "musteri",
    "ofis",
    "operator",
    "ortak",
    "pazarlama",
    "personel",
    "planlama",
    "proje",
    "saha",
    "satin",
    "satis",
    "sef",
    "sekreter",
    "servis",
    "sorumlu",
    "stajyer",
    "sube",
    "teknik",
    "temsilci",
    "uretim",
    "uzman",
    "yardimci",
    "yonetici",
];

/// Whether every word is one of a job, a department or a place.
fn is_job(part: &str) -> bool {
    let endings = [
        "", "i", "u", "si", "su", "lar", "ler", "lari", "leri", "ligi", "lugu",
    ];
    let is = |word: &str| {
        let mut rests = JOBS.iter().filter_map(|job| word.strip_prefix(job));
        rests.any(|rest| endings.contains(&rest)) || PLACES.contains(word)
    };
    fold::words(part).iter().all(|word| is(&word.folded))
}

fn is_capitals(text: &str) -> bool {
    text.chars().filter(|c| c.is_alphabetic()).count() > 1 && !text.contains(char::is_lowercase)
}

/// The parts of a cell with people that a sign, a number or an `ve` holds apart. A comma or a new
/// line does it only where no last name stands before it, as in `YILMAZ, Ayşe`.
fn parts(value: &str) -> Vec<&str> {
    if !has_several_parts(value) {
        return vec![value];
    }
    let in_capitals = has_capitals(value);
    let mut parts = Vec::new();
    // `Elif Karataş 0532 123 45 67`, `1. Can Öz / 2. Ece Su`
    let pieces = BETWEEN
        .split(value)
        .flat_map(|part| part.split(char::is_numeric))
        .flat_map(full_names);
    for part in pieces {
        let lines: Vec<_> = part
            .split([',', '\n'])
            .filter(|line| is_text(line))
            .collect();
        let count =
            |line: &&str| name_words(&line[name_or_all(line, in_capitals, Beside::Other)]).len();
        let is_split = match lines[..] {
            [] => continue,
            [one] => {
                parts.push(one);
                continue;
            }
            [one, other] => count(&one) > 1 && !(is_capitals(one) && !is_capitals(other)),
            [one, ..] => count(&one) > 1 || lines.iter().all(|line| count(line) < 2),
        };
        if is_split || name_words(part).len() > MOST_WORDS {
            parts.extend(lines);
        } else {
            parts.push(part);
        }
    }
    parts
}

/// `Can Öz` and `Ece Su` of `Can Öz-Ece Su`. A sign that also stands inside a name does it only
/// between two names in full, so that `Ayşe Kaya-Demir` stays one.
fn full_names(part: &str) -> Vec<&str> {
    let words = fold::words(part);
    let mut names = Vec::new();
    let (mut start, mut first) = (0, 0);
    for at in 2..words.len().saturating_sub(1) {
        let gap = words[at - 1].range.end..words[at].range.start;
        let before = words[at - 1].folded.as_str();
        let is_end = before.chars().count() > 1 && !TITLES_BEFORE.contains(&before);
        let is_sign = match part[gap.clone()].trim_end() {
            "-" | "_" | "\u{2013}" | "\u{2014}" => true,
            "." => is_end && part[gap.clone()].contains(char::is_whitespace),
            _ => false,
        };
        if is_sign && at - first > 1 {
            names.push(&part[start..gap.start]);
            (start, first) = (gap.end, at);
        }
    }
    names.push(&part[start..]);
    names
}

/// What a word or a run of digits beside a name says. A cell holds more than names and the signs
/// between them, and nothing says where in it the rest stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Beside {
    /// It belongs to the name, as far as its letters tell.
    Name,
    /// `2024` in `Vestel 2024` and `7` in `Grup 7`, `X`, and small letters that are no word.
    Either,
    /// `1.` and `%60`, `eski` and `yerine` beside capitals.
    Other,
}

/// `in_capitals` says whether the cell has any.
fn beside(part: &str, range: &Range<usize>, in_capitals: bool) -> Beside {
    let text = &part[range.clone()];
    let before = part[..range.start].chars().next_back();
    let after = part[range.end..].chars().next();
    let is_roman = after == Some('.') && text.chars().all(|c| "IVX".contains(c));
    if is_digits(text) || is_roman && text.len() > 1 {
        let is_listed =
            after.is_some_and(|c| ".):%".contains(c)) || before.is_some_and(|c| "(%#".contains(c));
        return if is_listed {
            Beside::Other
        } else {
            Beside::Either
        };
    }
    let is_lone = text.chars().count() == 1;
    if in_capitals && is_small(text) {
        // `McDonald's`, `e-Bebek`, `n11`
        let is_glued = |c: char| c.is_numeric() || "-'’".contains(c);
        let is_glued = before.into_iter().chain(after).any(is_glued);
        let is_word = || suspects::is_word(text) && !suspects::is_name(text);
        if !is_glued && (is_lone || is_word()) {
            Beside::Other
        } else {
            Beside::Either
        }
    } else if is_lone {
        Beside::Either
    } else {
        Beside::Name
    }
}

fn is_digits(text: &str) -> bool {
    text.chars().all(char::is_numeric)
}

/// The words of `part`, and those such as `Vestel2` in two. `3M` and `A101` are one.
fn runs(part: &str) -> Vec<Range<usize>> {
    let mut runs = Vec::new();
    for word in fold::words(part) {
        let text = &part[word.range.clone()];
        let from = runs.len();
        let mut start = 0;
        let mut was_digit = None;
        for (at, c) in text.char_indices().filter(|(_, c)| !fold::is_silent(*c)) {
            let is_digit = Some(c.is_numeric());
            if was_digit.is_some() && was_digit != is_digit {
                runs.push(word.range.start + start..word.range.start + at);
                start = at;
            }
            was_digit = is_digit;
        }
        runs.push(word.range.start + start..word.range.end);
        let is_lone = |run: &Range<usize>| {
            let text = &part[run.clone()];
            text.chars().count() == 1 && !is_digits(text)
        };
        if runs[from..].iter().any(is_lone) {
            runs.truncate(from);
            runs.push(word.range);
        }
    }
    runs
}

/// Where the name in `part` is, without what is `least` or more at both ends. A legal ending stays.
/// There can be nothing else.
fn name_in(part: &str, in_capitals: bool, least: Beside) -> Option<Range<usize>> {
    let runs = runs(part);
    let is_name = |run: &Range<usize>| beside(part, run, in_capitals) < least;
    let first = runs.iter().position(is_name)?;
    let start = if first > 0 { runs[first].start } else { 0 };
    let last = runs.iter().rposition(is_name).unwrap_or(first);
    // `A.Ş.` has two lone letters.
    let mut before_legal = runs[first..].iter().rev();
    let legal = before_legal.find_map(|run| Some(run.end + legal_ending(&part[run.end..])?.0));
    let after = runs[last + 1..].iter();
    let after = after
        .map(|run| run.start)
        .find(|at| legal.is_none_or(|end| *at >= end));
    Some(start..after.unwrap_or(part.len()))
}

fn name_or_all(part: &str, in_capitals: bool, least: Beside) -> Range<usize> {
    name_in(part, in_capitals, least).unwrap_or(0..part.len())
}

/// Whether [`name_in`] left out a word that can be a name of its own, as `arkas` beside capitals
/// can.
fn leaves_out_a_word(part: &str, name: &Range<usize>, in_capitals: bool) -> bool {
    let sides = [&part[..name.start], &part[name.end..]];
    sides
        .into_iter()
        .any(|side| has_a_small_word(side, in_capitals))
}

fn has_a_small_word(text: &str, in_capitals: bool) -> bool {
    let text = edges_off(text);
    fold::words(text).into_iter().any(|word| {
        let word = &text[word.range];
        word.chars().count() > 1
            && !is_digits(word)
            && in_capitals
            && is_small(word)
            && !is_job(word)
    })
}

/// Whether something is there that [`parts`] or [`companies`] split at. Most cells have nothing.
fn has_several_parts(value: &str) -> bool {
    let is_sign = |c: char| {
        matches!(c, ',' | '\n' | '-' | '_' | '.' | '\u{2013}' | '\u{2014}') || c.is_numeric()
    };
    value.contains(is_sign) || BETWEEN.is_match(value)
}

fn is_text(part: &str) -> bool {
    part.contains(char::is_alphanumeric)
}

/// Who is in a cell. Every part of it that can be a name is in one of the lists, or [`has_more`]
/// says that it is not, so that none is passed over without a word.
#[derive(Debug, Default)]
pub struct Cell<'a> {
    /// The names of a cell with several. Each is a value of its own.
    pub names: Vec<&'a str>,
    /// Single words beside people. Each can be a first name or a department, so it is searched for
    /// like a first name alone.
    pub alone: Vec<&'a str>,
    /// Whether a part was left out that looks like no name. [`has_more`] asks for the rest too.
    has_more: bool,
}

/// What [`Cell`] a value with this label is.
pub fn cell<'a>(value: &'a str, label: &str) -> Cell<'a> {
    if !has_several_parts(value) {
        Cell::default()
    } else if label == PERSON {
        people(value)
    } else {
        companies(value, label == pseudonym::COMPANY)
    }
}

/// Whether a cell with this label can hold a name for which nothing searches.
pub fn has_more(value: &str, label: &str) -> bool {
    let cell = cell(value, label);
    let is_unsure = |part: &str| is_unsure(part, label == PERSON);
    cell.has_more
        || match label {
            // `Ayşe Nur-Can Su` can be one or two.
            PERSON => {
                BETWEEN.split(value).any(|part| full_names(part).len() > 1)
                    || parts(value).into_iter().any(is_unsure)
            }
            pseudonym::COMPANY if cell.names.is_empty() => is_unsure(value),
            pseudonym::COMPANY => cell.names.into_iter().any(is_unsure),
            _ => false,
        }
}

/// Whether `part`, which is searched for as one name, can be more than one. The question is not
/// which signs stand between two names, because nobody knows all of them, but whether anything is
/// there that does not stand inside one.
fn is_unsure(part: &str, is_person: bool) -> bool {
    let core = company(part).filter(|_| !is_person);
    let part = core.map_or(part, |(core, _)| core);
    let words = fold::words(part);
    let count = words.len();
    let in_capitals = has_capitals(part);
    if is_person && name_words(part).len() > MOST_WORDS || !is_person && can_be_several(part) {
        return true;
    }
    let is_strange = |at: usize| {
        let range = &words[at].range;
        let text = &part[range.clone()];
        let is_inside = at > 0 && at + 1 < count;
        match beside(part, range, in_capitals) {
            Beside::Name => false,
            // `1. Vestel 2. Arçelik`
            Beside::Either => is_inside && (is_digits(text) || in_capitals && is_small(text)),
            // `Can Öz artı Ece Su`, and `eski Arçelik` alone in its cell. A person is found there.
            Beside::Other => is_inside || !is_person,
        }
    };
    if (0..count).any(is_strange) {
        return true;
    }
    let is_long = |word: &fold::Word| word.folded.chars().count() > 1;
    words.windows(2).any(|pair| {
        let gap = &part[pair[0].range.end..pair[1].range.start];
        let has_space = gap.contains(char::is_whitespace);
        if !has_space && gap.chars().all(|c| "-\u{2013}\u{2014}_".contains(c)) {
            // `Ayşe Kaya-Demir` is one person, `Ayşe Nur-Can Su` and `Vestel-Arçelik` are two.
            let is_two = if is_person {
                count > 3
            } else {
                pair.iter().all(is_long) || gap.contains(['\u{2013}', '\u{2014}'])
            };
            return is_two;
        }
        let before = pair[0].folded.as_str();
        let is_short = !is_long(&pair[0])
            || TITLES_BEFORE.contains(&before)
            || LEGAL.iter().any(|(legal, _)| *legal == before);
        // `Vestel A.Ş. Arçelik`
        let ending = legal_ending(&part[pair[0].range.end..]).filter(|_| !is_person);
        if ending.is_some_and(|(_, legal)| legal != Legal::Open) {
            return true;
        }
        // Somebody set them apart with spaces.
        if gap.chars().filter(|c| c.is_whitespace()).count() > 2 {
            return true;
        }
        // `Ayşe. Yılmaz` can be the end of one and the start of the next, `Dr. Yılmaz` cannot.
        let ends = gap.contains('.') && has_space && !is_short
            || gap.matches('.').count() > 1
            || gap.starts_with(char::is_whitespace) && gap.contains('.');
        let inside =
            |c: char| c.is_whitespace() || ".'’`´\"“”".contains(c) || is_person && c == ',';
        ends || !gap.chars().all(inside)
    })
}

fn has_capitals(text: &str) -> bool {
    text.contains(char::is_uppercase)
}

/// Whether `text` is written unlike a name in a cell with capitals: `izinli` in `Can Öz (izinli)`.
fn is_small(text: &str) -> bool {
    !has_capitals(text)
}

fn people<'a>(value: &'a str) -> Cell<'a> {
    let parts = parts(value);
    let in_capitals = has_capitals(value);
    let lines = |part: &&str| {
        let lines = part.split([',', '\n']);
        lines.filter(|line| is_text(line)).count()
    };
    let mut cell = Cell {
        // `Kaya, Can Öz, E.` can be a last name with two first names, or three people.
        has_more: parts.iter().any(|part| lines(part) > 2),
        ..Cell::default()
    };
    if parts.len() < 2 {
        return cell;
    }
    let mut short = Vec::new();
    let mut count = 0;
    for part in parts {
        let range = name_or_all(part, in_capitals, Beside::Other);
        cell.has_more |= leaves_out_a_word(part, &range, in_capitals);
        let name = &part[range];
        let words = name_words(name);
        let letters: usize = words.iter().map(|word| word.chars().count()).sum();
        let clean = |name: &'a str| name.trim_matches(|c| !fold::in_word(c));
        count += 1;
        match words.len() {
            0 => count -= 1,
            _ if is_job(part) || words.len() == 1 && is_job(name) => {
                count -= 1;
                cell.has_more = true;
            }
            2.. => {
                cell.names.push(clean(name));
                // The other words are searched for alone, but `Su` of `Eski Su` is too short.
                let is_short = |word: &&str| word.chars().count() < SHORTEST;
                let is_name = |word: &&str| !is_short(word) && suspects::is_name(word);
                cell.has_more |= words.iter().any(is_short) && !words.iter().any(is_name);
                // `Can Öz X` has no forms. In `Kaya, Ali C.` the last name is another word.
                let least = &name[name_or_all(name, in_capitals, Beside::Either)];
                let least_words = name_words(least);
                if least_words.last() == words.last() {
                    continue;
                }
                match least_words[..] {
                    [one] => cell.alone.push(one),
                    _ => cell.names.push(clean(least)),
                }
                // `Can Ö. X` leaves `Can`.
                cell.has_more |= least_words.len() == 1 && words.len() > 2;
            }
            _ if letters < 2 || in_capitals && is_small(name) => {
                count -= 1;
                cell.has_more = true;
            }
            // As a value of its own the report counts its places.
            _ if letters < SHORTEST => short.push(words[0]),
            _ => cell.alone.push(words[0]),
        }
    }
    if count < 2 && !cell.names.is_empty() {
        // The cell is this person, and has the forms of the name.
        cell.names.clear();
        cell.alone.clear();
    }
    cell.names.extend(short);
    cell
}

fn companies(value: &str, is_company_column: bool) -> Cell<'_> {
    let in_capitals = has_capitals(value);
    let is_company = |part: &str| company(part).is_some_and(|(_, legal)| legal != Legal::Open);
    let signs = BETWEEN
        .split(value)
        .flat_map(|part| part.split([',', '\n']));
    let all: Vec<_> = signs.filter(|part| is_text(part)).collect();
    let parts = if all.len() > 1 && all.iter().all(|part| is_company(part)) {
        all
    } else if is_company_column {
        company_parts(value)
    } else {
        Vec::new()
    };
    let mut cell = Cell::default();
    if parts.len() < 2 {
        return cell;
    }
    for part in parts {
        if !is_text(edges_off(part)) {
            continue;
        }
        let is_job = |name: &str| !is_company(name) && is_job(name);
        let is_small = |name: &str| !is_company(name) && in_capitals && is_small(name);
        let range = name_or_all(part, in_capitals, Beside::Other);
        let name = edges_off(&part[range.clone()]);
        // `A 101` has one letter only.
        let signs = name.chars().filter(|c| c.is_alphanumeric()).count();
        if is_job(name) || is_small(name) || signs < 2 || !name.contains(char::is_alphabetic) {
            cell.has_more = true;
            continue;
        }
        cell.has_more |= leaves_out_a_word(part, &range, in_capitals);
        cell.has_more |= has_several_words(name);
        cell.names.push(name);
        let Some(least) = name_in(name, in_capitals, Beside::Either) else {
            // `A 101`, `7 X`
            cell.has_more |= fold::words(name).len() > 1;
            continue;
        };
        let least = edges_off(&name[least]);
        if least == name {
            continue;
        }
        // `Vestel` of `Vestel 2024`, but not `Grup` of `Grup 7`.
        let is_one_word = fold::words(least).len() == 1;
        let is_word = is_one_word && suspects::is_word(least) && !suspects::is_name(least);
        if is_word || is_job(least) || is_small(least) {
            cell.has_more = true;
        } else {
            cell.names.push(least);
        }
    }
    cell
}

/// The parts of a cell in a column with companies, without those of a legal ending alone.
fn company_parts(value: &str) -> Vec<&str> {
    let between = if company(value).is_some() {
        &BETWEEN_COMPANIES
    } else {
        &BETWEEN_SHORT_COMPANIES
    };
    let mut parts: Vec<Range<usize>> = Vec::new();
    let mut start = 0;
    let ends = between.find_iter(value).map(|sign| sign.range());
    for sign in ends.chain(std::iter::once(value.len()..value.len())) {
        let part = start..sign.start;
        start = sign.end;
        match parts.last_mut() {
            _ if !is_text(&value[part.clone()]) => {}
            // `Örnek Gıda San. / Tic. A.Ş.`
            Some(last) if is_legal(&value[part.clone()]) => last.end = part.end,
            _ => parts.push(part),
        }
    }
    parts.into_iter().map(|part| &value[part]).collect()
}

/// `part` without the signs at both ends, and without what is left there of a join.
fn edges_off(part: &str) -> &str {
    let start = EDGES[0].find(part).map_or(0, |edge| edge.end());
    let part = &part[start..];
    let end = EDGES[1].find(part).map_or(part.len(), |edge| edge.start());
    &part[..end]
}

/// Whether the name of a company has more than one word before its legal ending. Beside another name
/// it can then be more than the name, because nothing searches for its words alone, and nothing
/// tells `Eski Kaya A.Ş.` and `Ex Arçelik` from `Deniz Lojistik A.Ş.` and `Arkas Lojistik`. For a
/// number see [`Beside::Either`].
fn has_several_words(name: &str) -> bool {
    let core = company(name).map_or(name, |(core, _)| core);
    let words = fold::words(core).into_iter();
    words
        .filter(|word| !is_digits(&core[word.range.clone()]))
        .count()
        > 1
}

/// Whether every word is one of a legal ending.
fn is_legal(part: &str) -> bool {
    let words = fold::words(part);
    let is = |word: &fold::Word| LEGAL.iter().any(|(legal, _)| *legal == word.folded);
    let is_join = words.iter().all(|word| word.folded == "ve");
    !is_join && words.iter().all(is) || {
        let ending = legal_ending(part);
        ending.is_some_and(|(length, _)| !is_text(&part[length..]))
    }
}

/// Whether a sign that one company can have in its name stands before the legal ending. Nothing
/// tells `Kaya ve Oğulları` from two companies.
fn can_be_several(company_name: &str) -> bool {
    let core = company(company_name).map_or(company_name, |(core, _)| core);
    let parts = BETWEEN.split(core).flat_map(|part| part.split(','));
    let count = parts.filter(|part| is_text(part)).count();
    // `Ve Vestel` beside another one: the word at the edge is no name.
    let words = BETWEEN
        .find_iter(core)
        .filter(|join| is_text(join.as_str()));
    count > 1 || words.count() > 0
}

/// The words of a person's name with the last name at the end and without titles. A department or
/// a job beside the name is left out.
fn person(value: &str) -> Vec<&str> {
    let parts = parts(value);
    let in_capitals = has_capitals(value);
    let is_one = parts.len() == 1;
    let full = parts
        .into_iter()
        .filter(|part| !is_job(part))
        .map(|part| match name_in(part, in_capitals, Beside::Other) {
            Some(name) if !is_one => name_words(&part[name]),
            _ => name_words(part),
        })
        .find(|words| words.len() > 1);
    full.unwrap_or_else(|| name_words(value))
}

fn name_words(value: &str) -> Vec<&str> {
    let mut words: Vec<&str> = Vec::new();
    let mut comma_after = None;
    let mut last = 0;
    for word in fold::words(value) {
        let title = |titles: &[&str]| titles.contains(&word.folded.as_str());
        if title(&TITLES_BEFORE) && words.is_empty() || title(&TITLES_AFTER) && !words.is_empty() {
            last = word.range.end;
            continue;
        }
        if words.len() == 1 && value[last..word.range.start].contains(',') {
            comma_after = Some(1);
        } else if comma_after.is_none() && is_capitals(&value[..last]) {
            // `YILMAZ KAYA, Ayşe`
            let has_comma = value[last..word.range.start].contains(',');
            comma_after = has_comma.then_some(words.len());
        }
        last = word.range.end;
        words.push(&value[word.range]);
    }
    let capitals_first = words.len() > 1
        && is_capitals(words[0])
        && words[1..]
            .iter()
            .all(|word| word.contains(char::is_lowercase));
    if let Some(count) = comma_after.or(capitals_first.then_some(1)) {
        words.rotate_left(count);
    }
    words
}

/// What the spellings of a value share, when it is a person or a company. `YILMAZ, Ayşe` is
/// `Ayşe Yılmaz`, and `Anonim Şirketi` is `A.Ş.`
pub fn identity_key(value: &str, label: &str) -> String {
    if label == PERSON {
        let words = person(value);
        // `Can Öz / Ece Su` is more than `Can Öz`, and `(Depo)` can tell two people apart.
        let has_more = value.contains(|c: char| c.is_numeric()) || parts(value).len() > 1;
        let is_name = words.len() > 1 && !has_more;
        return fold::identity_key(&if is_name {
            words.join(" ")
        } else {
            value.into()
        });
    }
    match company(value) {
        Some((core, legal)) => fold::identity_key(core) + legal.key(),
        None => fold::identity_key(value),
    }
}

/// Whether a cell holds a short form, so that it can be a value that is known in full.
pub fn is_short(value: &str, label: &str) -> bool {
    let cell = cell(value, label);
    if !(cell.names.is_empty() && cell.alone.is_empty()) {
        return false;
    }
    if label != PERSON {
        return label == crate::pseudonym::COMPANY && company(value).is_none();
    }
    let words = person(value);
    let is_initial = |word: &&str| word.chars().count() == 1;
    words.len() > 1 && words.iter().any(is_initial)
}

/// The ways to write one value, while they are collected.
#[derive(Default)]
struct Forms(Vec<(String, Form)>);

impl Forms {
    /// Adds the form with these words, also as it is before a vowel: `Kabağ` for `Kabak`.
    fn add(&mut self, shape: Shape, words: &[&str]) {
        let is_long = |word: &&&str| word.chars().count() > 1;
        let letters: String = words.iter().map(|word| fold::loose(word)).collect();
        if letters.chars().count() < SHORTEST {
            return;
        }
        let form = Form::new(shape, words.iter().filter(is_long).copied());
        let last = words.last().filter(is_long).map(|word| fold::loose(word));
        let soft = last.map(|last| before_vowel(&letters, &last));
        self.push(letters, form);
        for letters in soft.into_iter().flatten() {
            self.push(letters, Form { soft: true, ..form });
        }
    }

    fn push(&mut self, letters: String, form: Form) {
        let is_same =
            |(known, other): &(String, Form)| *known == letters && other.soft == form.soft;
        if !self.0.iter().any(is_same) {
            self.0.push((letters, form));
        }
    }
}

/// Every other way to write the value, as folded letters.
pub fn forms(value: &str, label: &str) -> Vec<(String, Form)> {
    let mut forms = Forms::default();
    let cell = cell(value, label);
    if label == PERSON {
        // Where the cell has a full name of its own, that one has the forms.
        if !cell.names.iter().any(|name| name_words(name).len() > 1) {
            add_person(&mut forms, &person(value));
        }
        for word in cell.alone {
            forms.add(Shape::First, &[word]);
        }
    } else if let Some((core, _)) = company(value) {
        let words = fold::words(core).into_iter();
        let words: Vec<_> = words.map(|word| &core[word.range]).collect();
        forms.add(Shape::Core, &words);
        if label == pseudonym::COMPANY && cell.names.is_empty() {
            add_company_prefixes(&mut forms, core);
        }
    } else if label == pseudonym::COMPANY && cell.names.is_empty() {
        add_company_prefixes(&mut forms, value);
    }
    forms.0
}

fn is_company_prefix_word(word: &str) -> bool {
    const JOIN_WORDS: [&str; 9] = [
        "ve", "veya", "veyahut", "yahut", "ile", "and", "or", "und", "hem",
    ];
    let folded = fold::loose(word);
    word.chars().any(char::is_alphabetic)
        && !is_digits(word)
        && !JOIN_WORDS.contains(&folded.as_str())
        && !LEGAL.iter().any(|(legal, _)| *legal == folded)
}

fn add_company_prefixes(forms: &mut Forms, core: &str) {
    let words = fold::words(core);
    if words.len() < 2 {
        return;
    }
    for len in 1..words.len() {
        // Stop before a legal ending so `"Vestel A.Ş. 2024"` does not emit `"Vestel"`, while
        // `"Kelvasan Kimya A.Ş. 2024"` still emits `"Kelvasan"`.
        if legal_ending(&core[words[len - 1].range.end..]).is_some() {
            break;
        }
        let prefix: Vec<&str> = words[..len]
            .iter()
            .map(|word| &core[word.range.clone()])
            .collect();
        if prefix.iter().any(|word| !is_company_prefix_word(word)) {
            break;
        }
        let form = Form::new(Shape::Prefix, prefix.iter().copied());
        if !form.ordinary {
            forms.add(Shape::Prefix, &prefix);
        }
    }
}

fn add_person(forms: &mut Forms, words: &[&str]) {
    let is_name = |word: &&str| {
        word.chars()
            .all(|c| c.is_alphabetic() || fold::is_silent(c))
    };
    if !(2..=MOST_WORDS).contains(&words.len()) || !words.iter().all(is_name) {
        return;
    }
    fn initial(word: &str) -> &str {
        &word[..word.chars().next().map_or(0, char::len_utf8)]
    }
    let (firsts, last) = words.split_at(words.len() - 1);
    let last = last[0];
    let initials: Vec<_> = firsts.iter().map(|word| initial(word)).collect();
    if initial(last) == last {
        return;
    }
    forms.add(Shape::Plain, words);
    forms.add(Shape::Reversed, &[&[last], firsts].concat());
    let in_full = || firsts.iter().filter(|first| initial(first) != **first);
    let last_initial = initial(last);
    if firsts.len() > 1 {
        for first in in_full() {
            forms.add(Shape::Shortened, &[first, last]);
            forms.add(Shape::ShortenedReversed, &[last, first]);
        }
        let short_first = [&initials[..1], &firsts[1..], &[last]].concat();
        forms.add(Shape::Initials, &short_first);
        let short_others = [&firsts[..1], &initials[1..], &[last]].concat();
        forms.add(Shape::Initials, &short_others);
        if firsts.iter().all(|first| initial(first) != *first) {
            forms.add(Shape::Initials, &[firsts, &[last_initial]].concat());
        }
        forms.add(Shape::First, firsts);
    }
    forms.add(Shape::Initials, &[&initials[..], &[last]].concat());
    forms.add(Shape::Initials, &[initials[0], last]);
    if initial(firsts[0]) != firsts[0] {
        forms.add(Shape::Initials, &[firsts[0], last_initial]);
    }
    forms.add(Shape::Initials, &[&[last], &initials[..]].concat());
    forms.add(Shape::Initials, &[last, initials[0]]);
    for first in in_full() {
        forms.add(Shape::First, &[first]);
    }
    forms.add(Shape::Last, &[last]);
}

/// Words that lose their last vowel before another one, folded: `şehir` and `şehri`.
const DROPPING: [&str; 47] = [
    "agiz", "akil", "alin", "asil", "beyin", "boyun", "burun", "cisim", "emir", "fikir", "gogus",
    "gonul", "hapis", "hukum", "isim", "izin", "kabir", "kadir", "karin", "keyif", "kisim",
    "metin", "meyil", "nabiz", "nehir", "nesil", "nesir", "nutuk", "ogul", "omur", "omuz", "ozur",
    "resim", "ritim", "sabir", "sehir", "sekil", "seyir", "sukur", "tavir", "ufuk", "vakif",
    "vakit", "zehir", "zihin", "zikir", "zulum",
];

/// Words that double their last letter before a vowel, as in `tıbbı`, `hakkı` and `reddi`.
const DOUBLING: [(&str, &str); 18] = [
    ("tip", "tibb"),
    ("hak", "hakk"),
    ("his", "hiss"),
    ("sir", "sirr"),
    ("hat", "hatt"),
    ("ret", "redd"),
    ("zit", "zidd"),
    ("af", "aff"),
    ("hac", "hacc"),
    ("had", "hadd"),
    ("hal", "hall"),
    ("zam", "zamm"),
    ("us", "uss"),
    ("ser", "serr"),
    ("rab", "rabb"),
    ("hub", "hubb"),
    ("mahal", "mahall"),
    ("tib", "tibb"),
];

/// `nehir` as `nehr`, when the word ends like that.
pub fn drop_vowel(word: &str) -> Option<String> {
    let last = word.chars().next_back()?;
    let start = word[..word.len() - last.len_utf8()].strip_suffix(['i', 'u'])?;
    let is_vowel = |c: char| "aeiou".contains(c);
    let before = start.chars().next_back().filter(|c| !is_vowel(*c))?;
    let has_vowel = start[..start.len() - before.len_utf8()].contains(is_vowel);
    (has_vowel && !is_vowel(last)).then(|| format!("{start}{last}"))
}

/// The letters of a value as they are before an ending with a vowel, where they are others:
/// `arcelig` for `arcelik`, `nehr` for `nehir`, `tibb` for `tip`. `last` is its last word.
pub fn before_vowel(letters: &str, last: &str) -> Vec<String> {
    let start = letters.strip_suffix(last).unwrap_or("");
    let mut all = Vec::new();
    let hard_and_soft = [('k', 'g'), ('p', 'b'), ('t', 'd')];
    all.extend(hard_and_soft.iter().find_map(|(hard, soft)| {
        let start = letters.strip_suffix(*hard)?;
        Some(format!("{start}{soft}"))
    }));
    if DROPPING.contains(&last) {
        all.extend(drop_vowel(last).map(|word| format!("{start}{word}")));
    }
    let double = DOUBLING.iter().find(|(word, _)| *word == last);
    all.extend(double.map(|(_, word)| format!("{start}{word}")));
    all
}

/// The words in `range`, also where only a capital starts the next one.
fn pieces(text: &str, range: Range<usize>) -> Vec<Range<usize>> {
    let mut pieces = Vec::new();
    for word in fold::words(&text[range.clone()]) {
        let (mut start, end) = (range.start + word.range.start, range.start + word.range.end);
        for (at, _) in text[start..end].char_indices().skip(1) {
            let at = word.range.start + range.start + at;
            if apart::touch(text, at) == Touch::Apart && !text[at..].starts_with(fold::is_silent) {
                pieces.push(start..at);
                start = at;
            }
        }
        pieces.push(start..end);
    }
    pieces
}

fn is_capital(text: &str, piece: &Range<usize>) -> bool {
    text[piece.start..].starts_with(char::is_uppercase)
}

fn is_loose_word(folded: &str) -> bool {
    WORDS.loose.contains(folded) || PLACES.contains(folded)
}

fn is_word(text: &str) -> bool {
    let word = fold::same_value_key(text);
    let is = |word: &str| WORDS.exact.contains(word);
    is(&word) || is_changed(text) || hard(&word).is_some_and(|word| is(&word))
}

/// Whether `text` is one of the words above as it is before a vowel.
fn is_changed(text: &str) -> bool {
    static CHANGED: LazyLock<HashSet<String>> = LazyLock::new(|| {
        let dropped = DROPPING.iter().filter_map(|word| drop_vowel(word));
        let doubled = DOUBLING.iter().map(|(_, double)| (*double).to_owned());
        dropped.chain(doubled).collect()
    });
    CHANGED.contains(&fold::loose(text))
}

/// `destek` for `desteğ`, which stands before a vowel.
fn hard(word: &str) -> Option<String> {
    let last = word.chars().next_back()?;
    let hard = match last {
        'g' | 'ğ' => 'k',
        'b' => 'p',
        'd' => 't',
        _ => return None,
    };
    Some(format!("{}{hard}", &word[..word.len() - last.len_utf8()]))
}

/// Whether the letters of a whole value at `range` are more likely ordinary words: `sen` for `Şen`,
/// `kara taş` for `Karataş`, `15 Ekim` for `Ekim`, and `kapalı, karar` for `Ali Kara`.
pub fn is_ordinary(form: Form, text: &str, range: Range<usize>) -> bool {
    let part = &text[range.clone()];
    if apart::touch(text, range.start) != Touch::Apart || !apart::ends_word(text, range.end) {
        // A space in the text stands between two words, and here both are longer than the value's.
        let is_name = |c: char| c.is_uppercase() || !c.is_alphabetic() && c.is_alphanumeric();
        return part.contains(char::is_whitespace) && !part.contains(is_name);
    }
    let is_one = !part.contains(char::is_whitespace);
    let is_confirmed = form.small && is_one || !form.single;
    let is_small = !part.contains(char::is_uppercase) && !is_confirmed;
    let other_letters = form.accents && part.is_ascii();
    (is_small || is_one && (other_letters || is_date(text, &range)))
        && part.split_whitespace().all(is_word)
}

fn is_date(text: &str, range: &Range<usize>) -> bool {
    const MONTHS: [&str; 12] = [
        "ocak", "subat", "mart", "nisan", "mayis", "haziran", "temmuz", "agustos", "eylul", "ekim",
        "kasim", "aralik",
    ];
    let before = text[..range.start].trim_end_matches([' ', '\u{a0}']);
    let after = text[range.end..].trim_start_matches([' ', '\u{a0}']);
    MONTHS.contains(&fold::loose(&text[range.clone()]).as_str())
        && (before.ends_with(|c: char| c.is_ascii_digit())
            || after.starts_with(|c: char| c.is_ascii_digit()))
}

/// The word that a space parts from `range`, on the same line.
fn next_word(text: &str, range: &Range<usize>) -> Option<Range<usize>> {
    let rest = text[range.end..].strip_prefix([' ', '\u{a0}'])?;
    let start = text.len() - rest.len();
    let length = rest.find(|c: char| !fold::in_word(c)).unwrap_or(rest.len());
    (length > 0).then(|| start..start + length)
}

fn last_word(text: &str, range: &Range<usize>) -> Option<Range<usize>> {
    let rest = text[..range.start].strip_suffix([' ', '\u{a0}'])?;
    let rest = rest.strip_suffix('.').unwrap_or(rest);
    let start = rest.trim_end_matches(fold::in_word).len();
    (start < rest.len()).then_some(start..rest.len())
}

fn has_title(text: &str, range: &Range<usize>) -> bool {
    let is = |word: Option<Range<usize>>, titles: &[&str]| {
        word.is_some_and(|word| {
            let word = fold::loose(&text[word]);
            // `Hanım'ın` ends before the sign, `Beye` does not.
            let mut endings = titles.iter().filter_map(|title| word.strip_prefix(title));
            endings.any(|ending| ending.is_empty() || apart::is_ending(ending))
        })
    };
    is(next_word(text, range), &TITLES_AFTER)
        || last_word(text, range)
            .is_some_and(|word| TITLES_BEFORE.contains(&fold::loose(&text[word]).as_str()))
}

/// Whether another name stands beside a single one: `Ayşe Kaya` is not `Ayşe Yılmaz`.
pub fn is_of_another(shape: Shape, text: &str, range: &Range<usize>) -> bool {
    let is_name = |word: Option<Range<usize>>| {
        word.is_some_and(|word| {
            let folded = fold::loose(&text[word.clone()]);
            is_capital(text, &word)
                && !text[word.end..].starts_with('_')
                && !TITLES_AFTER.iter().any(|title| folded.starts_with(title))
                && !TITLES_BEFORE.contains(&folded.as_str())
        })
    };
    match shape {
        Shape::First => is_name(next_word(text, range)),
        Shape::Reversed | Shape::ShortenedReversed => {
            !text[range.clone()].contains(',') && is_name(next_word(text, range))
        }
        Shape::Last => {
            let before = last_word(text, range).filter(|word| !text[word.end..].starts_with('.'));
            // At the start of a sentence a capital tells nothing.
            is_name(before.filter(|word| !starts_sentence(text, word.start)))
        }
        _ => false,
    }
}

/// Whether a single name can as well be the first word of a sentence, as in `Deniz çok sakin`. Then
/// the whole name has to stand in the same paragraph or row.
pub fn needs_to_be_close(form: Form, text: &str, range: &Range<usize>) -> bool {
    form.ordinary && form.single && starts_sentence(text, range.start)
}

fn starts_sentence(text: &str, at: usize) -> bool {
    let line = text[..at].trim_end_matches([' ', '\t', '\u{a0}']);
    // Several spaces part columns. A pseudonym can have taken in the point of `Ltd. Şti.`
    if text[line.len()..at].chars().count() > 1 || pseudonym::is_at_end(line) {
        return true;
    }
    line.chars().next_back().is_none_or(|c| {
        !(c.is_alphanumeric() || fold::is_silent(c) || matches!(c, ',' | '\'' | '\u{2019}' | '%'))
    })
}

/// What the letters of `form` at `range` are. Forms with [`Shape::is_all`] have a rule of their own.
pub fn read(form: Form, text: &str, range: Range<usize>) -> Reading {
    let starts = apart::touch(text, range.start) == Touch::Apart;
    let ends = apart::ends_word(text, range.end);
    let pieces = pieces(text, range.clone());
    let Some(first) = pieces.first() else {
        return Reading::No;
    };
    let count = || {
        pieces
            .iter()
            .map(|piece| text[piece.clone()].chars().count())
    };
    let is_glued = pieces.len() == 1;
    let capital = pieces.iter().all(|piece| is_capital(text, piece));
    let letters: usize = count().sum();
    if form.shape == Shape::Core && !form.ordinary && apart::is_long(&"x".repeat(letters)) {
        return Reading::Hide;
    }
    if !starts || !ends {
        return Reading::No;
    }
    // A name does not go from one sentence into the next. A line can end inside it, but not before
    // a first name without a comma: there the next name starts.
    let is_reversed = matches!(form.shape, Shape::Reversed | Shape::ShortenedReversed)
        && !text[first.end..].starts_with(',');
    let between = |signs: &str, most: usize| {
        pieces.windows(2).all(|pair| {
            let sign = &text[pair[0].end..pair[1].start];
            let line = if is_reversed {
                None
            } else {
                sign.split_once('\n')
            };
            let sign = match line {
                Some((before, after)) => format!("{}{}", before.trim_end(), after.trim_start()),
                None => sign.to_owned(),
            };
            sign.chars().count() <= most && sign.chars().all(|c| signs.contains(c))
        })
    };
    let sentence_ends = || {
        pieces.windows(2).any(|pair| {
            let is_initial = text[pair[0].clone()].chars().count() == 1;
            !is_initial
                && text[pair[0].end..pair[1].start].starts_with(['.'])
                && text[pair[0].end + 1..].starts_with(char::is_whitespace)
        })
    };
    let other_letters = form.accents && text[range.clone()].is_ascii();
    // Without an apostrophe `Denizli` is a word of its own, and so is `alıcı`.
    let is_free = apart::touch(text, range.end) == Touch::Apart;
    match form.shape {
        Shape::Whole | Shape::Plain | Shape::Cell => Reading::Hide,
        Shape::Core if !form.ordinary => Reading::Hide,
        Shape::Core if is_glued => {
            let word = &text[first.clone()];
            if !form.single {
                // Several words without a space, as in an address.
                return Reading::Hide;
            }
            // `Güvenlik` is no name, and one with an ending has an apostrophe: `Güven'in`.
            let is_unclear = PLACES.contains(fold::loose(word).as_str())
                || other_letters
                || !is_free
                || starts_sentence(text, range.start);
            match capital {
                false => Reading::Count,
                true if is_unclear => Reading::Near,
                true => Reading::Hide,
            }
        }
        Shape::Core if capital => Reading::Hide,
        Shape::Core if !form.single && between(" \u{a0}._-", 3) && !sentence_ends() => {
            Reading::Hide
        }
        Shape::Core => Reading::Count,
        Shape::Prefix => {
            if form.ordinary || !between(" \u{a0}._-", 3) || sentence_ends() {
                Reading::No
            } else {
                Reading::Hide
            }
        }
        Shape::Reversed | Shape::Shortened | Shape::ShortenedReversed => {
            if is_glued {
                return if letters >= 8 {
                    Reading::Hide
                } else {
                    Reading::No
                };
            }
            let goes_on = is_of_another(form.shape, text, &range);
            if !between(" \u{a0},._-/", 3) || sentence_ends() {
                Reading::No
            } else if form.ordinary && !capital {
                Reading::Count
            } else if goes_on {
                // `Kaya Can Güven` can be somebody called Kaya beside Can Güven.
                Reading::Near
            } else {
                Reading::Hide
            }
        }
        Shape::Initials => {
            let stands_free =
                |piece: &Range<usize>| !text[..piece.start].ends_with(['\'', '\u{2019}']);
            let is_right = |(at, piece): (usize, &Range<usize>)| {
                let after = &text[piece.end..];
                let tight = |text: &str| text.starts_with(['.', '_']);
                if text[piece.clone()].chars().count() > 1 {
                    // `a.yilmaz` in small letters, but not `bu a yılmaz`.
                    let before = at
                        .checked_sub(1)
                        .map(|at| &text[pieces[at].end..piece.start]);
                    let small = before.is_some_and(|sign| matches!(sign, "." | "_"));
                    return is_capital(text, piece) || small || at == 0 && tight(after);
                }
                let comma = at > 0 && text[pieces[at - 1].end..piece.start].contains(',');
                let next = after.chars().nth(1);
                let is_small = !is_capital(text, piece);
                if is_small && (!next.is_some_and(char::is_alphabetic) || !stands_free(piece)) {
                    return false;
                }
                let point = tight(after) || comma;
                // `O` alone is a word, and `Yılmaz A` can go on with `Blok`.
                let needs_point = at + 1 == pieces.len() || &text[piece.clone()] == "O";
                point || is_capital(text, piece) && !needs_point
            };
            let has_initial = count().any(|count| count == 1);
            let right = pieces.iter().enumerate().all(is_right);
            if has_initial && right && between(" \u{a0},._", 3) && !sentence_ends() {
                Reading::Hide
            } else {
                Reading::No
            }
        }
        Shape::First | Shape::Last => {
            if !is_glued && form.shape == Shape::Last || !between(" \u{a0}-", 2) {
                Reading::No
            } else if has_title(text, &range) {
                Reading::Hide
            } else if !(capital && is_free
                || is_free && !form.ordinary
                || capital && !form.ordinary)
                || other_letters && is_word(&text[range.clone()])
                || is_date(text, &range)
            {
                Reading::No
            } else {
                Reading::Near
            }
        }
    }
}
