//! The endings that Turkish puts after a root, one after another: which can follow which, and how
//! their letters follow the ones before them.
//!
//! The rules are strict on purpose. With loose ones a typing error passes as a word: `yılmazz` as
//! `yılmaz` with something after it.

/// What stands before the next ending.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum After {
    /// A name, of which only one ending of a case is looked for.
    Name,
    Noun,
    Plural,
    /// `kitabım`
    Mine,
    /// `kitabı`: an `n` comes before the next ending.
    Theirs,
    /// `kitapta`, `kitabın`: `-ki` can follow.
    Place,
    /// Any other case.
    Case,
    /// `kitaptaki`
    Which,
    Verb,
    /// `gelme-`
    Not,
    /// A verb that has become a noun: `gelen`, `geldik`, `gelme`.
    VerbalNoun,
    /// `gelir`, `geliyor`
    Tense,
    /// `geldi`, `gelse`
    Past,
    /// `kitaptır`, `gelsin`: only `-ler` can follow.
    Person,
    /// Nothing follows.
    End,
}

use After::*;

/// In a pattern, `A` is `a` or `e`; `I` is one of `ı i u ü`; `D` is `d` or `t`; `C` is `c` or `ç`;
/// `K` is `k`, or `ğ` before a vowel; `T` is a `t` after a vowel, `l` or `r`. A letter in brackets keeps two vowels or two consonants apart.
const ENDINGS: &[(&[After], &str, After)] = &[
    (&[Name], "(y)I", End),
    (&[Name], "(y)A", End),
    (&[Name], "DA", End),
    (&[Name], "DAn", End),
    (&[Name], "(n)In", End),
    (&[Name], "(y)lA", End),
    (&[Noun, VerbalNoun, Which], "lAr", Plural),
    // Whose it is.
    (&[Noun, Plural, VerbalNoun], "(I)m", Mine),
    (&[Noun, Plural, VerbalNoun], "(I)n", Mine),
    (&[Noun, Plural, VerbalNoun], "(I)mIz", Mine),
    (&[Noun, Plural, VerbalNoun], "(I)nIz", Mine),
    (&[Noun, Plural, VerbalNoun], "(s)I", Theirs),
    (&[Noun, VerbalNoun], "lArI", Theirs),
    // Cases.
    (&[Noun, Plural, Mine, VerbalNoun], "(y)I", Case),
    (&[Noun, Plural, Mine, VerbalNoun], "(y)A", Case),
    (&[Noun, Plural, Mine, VerbalNoun], "DA", Place),
    (&[Noun, Plural, Mine, VerbalNoun], "DAn", Case),
    (&[Noun, Plural, Mine, VerbalNoun], "(n)In", Place),
    (&[Noun, Plural, Mine, VerbalNoun, Theirs], "(y)lA", Case),
    (&[Noun, Plural, Mine, VerbalNoun], "CA", Case),
    (&[Theirs, Which], "nI", Case),
    (&[Theirs, Which], "nA", Case),
    (&[Theirs, Which], "ndA", Place),
    (&[Theirs, Which], "ndAn", Case),
    (&[Theirs, Which], "nIn", Place),
    (&[Theirs], "ncA", Case),
    (&[Place], "ki", Which),
    // To be.
    (
        &[
            Noun, Plural, Mine, Theirs, Place, Case, Which, VerbalNoun, Tense,
        ],
        "DIr",
        Person,
    ),
    (
        &[
            Noun, Plural, Mine, Theirs, Place, Case, Which, VerbalNoun, Tense,
        ],
        "(y)DI",
        Past,
    ),
    (
        &[
            Noun, Plural, Mine, Theirs, Place, Case, Which, VerbalNoun, Tense,
        ],
        "(y)sA",
        Past,
    ),
    (
        &[
            Noun, Plural, Mine, Theirs, Place, Case, Which, VerbalNoun, Tense,
        ],
        "(y)mIş",
        Person,
    ),
    (
        &[Noun, Plural, Mine, Theirs, Place, VerbalNoun, Tense],
        "(y)ken",
        End,
    ),
    (&[Noun, Place, Case, VerbalNoun, Tense], "(y)Im", End),
    (&[Noun, Place, Case, VerbalNoun, Tense], "(y)Iz", End),
    (&[Noun, Place, Case, VerbalNoun, Tense], "sIn", End),
    (&[Noun, Place, Case, VerbalNoun, Tense], "sInIz", End),
    (&[Place, Case, Person, Past], "lAr", End),
    (&[Tense], "lAr", Plural),
    (&[Tense], "CAsInA", End),
    (&[Past], "m", End),
    (&[Past], "n", End),
    (&[Past], "k", End),
    (&[Past], "nIz", End),
    // A new noun, or a verb out of a noun.
    (&[Noun], "lI", Noun),
    (&[Noun], "sIz", Noun),
    (&[Noun, VerbalNoun, Tense], "lIK", Noun),
    (&[Noun, VerbalNoun], "CI", Noun),
    (&[Noun], "sAl", Noun),
    (&[Noun], "lA", Verb),
    (&[Noun], "lAş", Verb),
    (&[Noun], "lAn", Verb),
    (&[Noun], "lIyor", Tense),
    // A new verb.
    (&[Verb], "(I)l", Verb),
    (&[Verb], "(I)n", Verb),
    (&[Verb], "(I)ş", Verb),
    (&[Verb], "DIr", Verb),
    (&[Verb], "T", Verb),
    (&[Verb, Not], "(y)Abil", Verb),
    (&[Verb], "mA", Not),
    (&[Verb], "(y)AmA", Not),
    // When, and who.
    (&[Verb], "(I)yor", Tense),
    (&[Verb], "mIyor", Tense),
    (&[Verb], "(y)AmIyor", Tense),
    (&[Verb], "(A)r", Tense),
    (&[Verb], "(I)r", Tense),
    (&[Not], "z", Tense),
    (&[Not], "m", End),
    (&[Not], "yIz", End),
    (&[Verb, Not], "DI", Past),
    (&[Verb, Not], "sA", Past),
    (&[Verb, Not], "mAktA", Tense),
    (&[Verb, Not], "mAlI", Tense),
    (&[Verb, Not], "(y)AlIm", End),
    (&[Verb, Not], "(y)AyIm", End),
    (&[Verb, Not], "(y)A", Case),
    (&[Verb, Not], "sIn", Person),
    (&[Verb, Not], "(y)In", End),
    (&[Verb, Not], "(y)InIz", End),
    // A verb as a noun, or as a word about another verb.
    (&[Verb, Not], "mIş", VerbalNoun),
    (&[Verb, Not], "(y)AcAK", VerbalNoun),
    (&[Verb, Not], "(y)An", VerbalNoun),
    (&[Verb, Not], "DIK", VerbalNoun),
    (&[Verb, Not], "mAK", VerbalNoun),
    (&[Verb, Not], "mA", VerbalNoun),
    (&[Verb], "(y)Iş", VerbalNoun),
    (&[Verb], "(y)IcI", Noun),
    (&[Verb], "mAzlIK", VerbalNoun),
    (&[Verb, Not], "(y)Ip", End),
    (&[Verb, Not], "(y)ArAk", End),
    (&[Verb, Not], "(y)IncA", End),
    (&[Verb, Not], "(y)AlI", End),
    (&[Verb], "mAdAn", End),
    (&[Verb], "mAksIzIn", End),
    (&[Verb, Not], "DIkçA", End),
];

/// New words made out of words in one word: `göz-lük-çü-lük`.
const MOST_NEW_WORDS: usize = 4;

/// How the letters of a text are to be read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Letters {
    Turkish,
    /// Typed without the Turkish letters, and folded: `musteri` for `müşteri`.
    Plain,
    /// No Turkish text, so that the word list says nothing about it.
    English,
}

pub fn is_vowel(letter: char) -> bool {
    matches!(letter, 'a' | 'e' | 'ı' | 'i' | 'o' | 'ö' | 'u' | 'ü')
}

/// Whether the letters of `word` from `at` are endings that can stand after `before`. `front` is
/// for a root like `saat`, which takes the endings of a front vowel.
pub fn are_endings(word: &[char], at: usize, before: After, front: bool, letters: Letters) -> bool {
    Reader { word, letters }.rest(at, before, front, MOST_NEW_WORDS)
}

struct Reader<'a> {
    word: &'a [char],
    letters: Letters,
}

impl Reader<'_> {
    fn rest(&self, at: usize, before: After, front: bool, new_words: usize) -> bool {
        if at == self.word.len() {
            return true;
        }
        ENDINGS.iter().any(|(places, pattern, after)| {
            let is_new = matches!(after, Noun | Verb);
            if !places.contains(&before) || (is_new && new_words == 0) {
                return false;
            }
            let left = new_words - usize::from(is_new);
            self.matches(pattern, at, front)
                .is_some_and(|end| self.rest(end, *after, false, left))
        })
    }

    /// Where `pattern` ends if it stands at `at`.
    fn matches(&self, pattern: &str, at: usize, front: bool) -> Option<usize> {
        let mut place = at;
        let mut front = front;
        let mut signs = pattern.chars();
        while let Some(sign) = signs.next() {
            let sign = if sign == '(' {
                let between = signs.next()?;
                signs.next();
                let after_vowel = place.checked_sub(1).is_some_and(|i| is_vowel(self.word[i]));
                if after_vowel == matches!(between, 'I' | 'A') {
                    continue;
                }
                between
            } else {
                sign
            };
            let letter = *self.word.get(place)?;
            if !self.fits(sign, letter, place, front) {
                return None;
            }
            front &= !is_vowel(letter);
            place += 1;
        }
        Some(place)
    }

    fn fits(&self, sign: char, letter: char, place: usize, front: bool) -> bool {
        let plain = self.letters == Letters::Plain;
        match sign {
            'A' if plain => matches!(letter, 'a' | 'e'),
            'I' if plain => matches!(letter, 'i' | 'u'),
            'A' | 'I' => {
                let before = self.word[..place].iter().rev().find(|c| is_vowel(**c));
                before.is_none_or(|before| letter == harmony(sign, *before, front))
            }
            'D' | 'C' => {
                let before = place.checked_sub(1).map(|i| self.word[i]);
                let hard = before.is_some_and(|c| "fstkçşhp".contains(c));
                match (sign, hard) {
                    ('D', _) if plain => matches!(letter, 'd' | 't'),
                    ('C', _) if plain => letter == 'c',
                    ('D', true) => letter == 't',
                    ('D', false) => letter == 'd',
                    (_, true) => letter == 'ç',
                    (_, false) => letter == 'c',
                }
            }
            'K' => {
                let before_vowel = self.word.get(place + 1).is_some_and(|c| is_vowel(*c));
                match (before_vowel, plain) {
                    (false, _) => letter == 'k',
                    (true, false) => letter == 'ğ',
                    (true, true) => letter == 'g',
                }
            }
            'T' => {
                let before = place.checked_sub(1).map(|i| self.word[i]);
                letter == 't' && before.is_some_and(|c| is_vowel(c) || matches!(c, 'l' | 'r'))
            }
            'ş' if plain => letter == 's',
            'ç' if plain => letter == 'c',
            _ => letter == sign,
        }
    }
}

fn harmony(sign: char, before: char, front: bool) -> char {
    let front = front || matches!(before, 'e' | 'i' | 'ö' | 'ü');
    let round = matches!(before, 'o' | 'ö' | 'u' | 'ü');
    match (sign, front, round) {
        ('A', true, _) => 'e',
        ('A', false, _) => 'a',
        (_, true, true) => 'ü',
        (_, true, false) => 'i',
        (_, false, true) => 'u',
        (_, false, false) => 'ı',
    }
}
