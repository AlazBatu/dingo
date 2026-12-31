//! Whose a name in a text is, when its letters fit several people or companies or when it is one name
//! alone. Nothing here knows an order of the ways to write a name: everybody who fits is weighed the
//! same way, and only a full name close by decides.

use std::collections::HashSet;
use std::ops::Range;

use crate::alias::{self, Form, Shape};
use crate::detect::{self, Span, Who};
use crate::pseudonym::{Part, PERSON};

/// The values that stand near a text in full, from the nearest: in its row, and in its file.
#[derive(Debug, Default)]
pub struct Near {
    pub row: HashSet<u32>,
    pub file: HashSet<u32>,
    /// Those of which the row and the tables of the file only have a short form. It tells that
    /// `Karataş` can be a name, but not whose it is when several fit.
    pub row_short: HashSet<u32>,
    pub file_short: HashSet<u32>,
}

/// Somebody whose name can be written as a text has it.
#[derive(Clone, Copy)]
pub struct Fit<'a> {
    pub at: u32,
    pub label: &'a str,
    pub shape: Shape,
    pub part: Part,
    /// The text has the complete value as it stands in a table.
    pub exact: bool,
}

/// Everybody whose name it can be.
#[derive(Default)]
pub struct Fits<'a> {
    pub all: Vec<Fit<'a>>,
    /// The text has a legal ending that none of the companies has, so it can be another one:
    /// `Aras A.Ş.` beside `Aras Ltd.` is not `Ali Su Aras` with the last name first.
    pub or_a_stranger: bool,
}

/// A name in a text that needs the names around it to say whose it is.
pub struct Question<'a> {
    pub range: Range<usize>,
    pub form: Form,
    pub fits: Fits<'a>,
    /// Its place in the spans, when it has to go in any case.
    pub span: Option<usize>,
}

/// The values that a text names, and where.
struct Seen {
    places: Vec<(usize, u32)>,
    all: HashSet<u32>,
}

impl Seen {
    fn new(mut places: Vec<(usize, u32)>) -> Self {
        places.sort_unstable();
        let all = places.iter().map(|(_, at)| *at).collect();
        Self { places, all }
    }

    fn inside(&self, part: &Range<usize>) -> HashSet<u32> {
        let from = self.places.partition_point(|(at, _)| *at < part.start);
        let inside = self.places[from..].iter();
        let inside = inside.take_while(|(at, _)| *at < part.end);
        inside.map(|(_, at)| *at).collect()
    }
}

/// What says whose the names in one text are.
struct Evidence<'a> {
    near: &'a Near,
    /// Full names that are clear by themselves.
    full: Seen,
    /// A short form, or a full name that two people have, says that `Karataş` is a name, but not
    /// whose it is: `E. Karataş geldi, Karataş'a sorduk.`
    hints: Seen,
    paragraph: Range<usize>,
    full_inside: HashSet<u32>,
    hints_inside: HashSet<u32>,
}

impl<'a> Evidence<'a> {
    fn new(spans: &[Span], questions: &[Question<'_>], near: &'a Near) -> Self {
        let asked: HashSet<usize> = questions.iter().filter_map(|one| one.span).collect();
        let (mut full, mut hints) = (Vec::new(), Vec::new());
        for (at, span) in spans.iter().enumerate() {
            match span.who {
                _ if asked.contains(&at) => {}
                Who::Known(who, Part::Whole) => full.push((span.range.start, who)),
                Who::Known(who, Part::Short) if span.label == PERSON => {
                    hints.push((span.range.start, who));
                }
                _ => {}
            }
        }
        for question in questions.iter().filter(|question| question.span.is_some()) {
            let fits = question.fits.all.iter();
            let people = fits.filter(|fit| fit.label == PERSON && !fit.is_one_name());
            hints.extend(people.map(|fit| (question.range.start, fit.at)));
        }
        Self {
            near,
            full: Seen::new(full),
            hints: Seen::new(hints),
            paragraph: 0..0,
            full_inside: HashSet::new(),
            hints_inside: HashSet::new(),
        }
    }

    /// Those of `question` that the nearest place with one of them has, and whether it has the full
    /// name.
    fn closest<'b>(
        &mut self,
        text: &str,
        question: &'b Question<'b>,
    ) -> Option<(Vec<&'b Fit<'b>>, bool)> {
        let start = question.range.start;
        if !self.paragraph.contains(&start) {
            self.paragraph = paragraph_at(text, self.paragraph.end, start);
            self.full_inside = self.full.inside(&self.paragraph);
            self.hints_inside = self.hints.inside(&self.paragraph);
        }
        // Each with whether it is close, and whether the full name is there.
        let sets = [
            (&self.full_inside, true, true),
            (&self.near.row, true, true),
            (&self.full.all, false, true),
            (&self.near.file, false, true),
            (&self.hints_inside, true, false),
            (&self.near.row_short, true, false),
            (&self.hints.all, false, false),
            (&self.near.file_short, false, false),
        ];
        let has_to_be_close = alias::needs_to_be_close(question.form, text, &question.range);
        let mut sets = sets
            .iter()
            .filter(|(_, is_close, _)| *is_close || !has_to_be_close);
        sets.find_map(|(set, _, is_full)| {
            let fits = question.fits.all.iter();
            let fits: Vec<_> = fits.filter(|fit| set.contains(&fit.at)).collect();
            (!fits.is_empty()).then_some((fits, *is_full))
        })
    }
}

/// Says whose the names in `questions` are, and gives them with `spans`. Those with a span are
/// hidden in any case, and the others only when the names around them say that they are names. When
/// several fit, only the full name of exactly one of them close by decides.
pub fn answer(
    text: &str,
    questions: &[Question<'_>],
    mut spans: Vec<Span>,
    near: &Near,
) -> Vec<Span> {
    if questions.is_empty() {
        return detect::join(spans, Vec::new());
    }
    let mut evidence = Evidence::new(&spans, questions, near);
    let mut answers: Vec<Span> = Vec::new();
    // The names that a longer one takes in.
    let mut taken_in = HashSet::new();
    let mut from = 0;
    for question in questions {
        let range = &question.range;
        let is_before = |span: &Span| span.range.end <= range.start;
        while spans.get(from).is_some_and(is_before) {
            from += 1;
        }
        let inside = spans[from..].iter().zip(from..);
        let inside = inside.take_while(|(other, _)| other.range.start < range.end);
        let inside: Vec<_> = inside.map(|(other, at)| (at, &other.range)).collect();
        if question.span.is_none() {
            let last = answers.last().map_or(0, |last| last.range.end);
            let is_out = |other: &Range<usize>| other.start < range.start || other.end > range.end;
            if range.start < last || inside.iter().any(|(_, other)| is_out(other)) {
                continue;
            }
        }
        let closest = evidence.closest(text, question);
        let known = question.known(text, closest.as_ref());
        if question.span.is_none() && known.is_none() {
            // Two names in a row that are the names of one are a name, whoever it is.
            let shape = question.form.shape;
            let is_name = matches!(shape, Shape::Reversed | Shape::ShortenedReversed);
            // Shorter names in any other are hidden already, and they can say more.
            if !is_name && (closest.is_none() || !inside.is_empty()) {
                continue;
            }
        }
        let (label, who) = known.unwrap_or_else(|| question.unclear(closest));
        match question.span {
            Some(at) => {
                spans[at].who = who;
                if let Some(label) = label {
                    spans[at].label = label.to_owned();
                }
            }
            None => {
                taken_in.extend(inside.iter().map(|(at, _)| *at));
                answers.push(Span {
                    range: range.clone(),
                    label: label.unwrap_or(PERSON).to_owned(),
                    who,
                });
            }
        }
    }
    let spans = spans.into_iter().zip(0..);
    let spans = spans.filter(|(_, at)| !taken_in.contains(at));
    detect::join(spans.map(|(span, _)| span).collect(), answers)
}

impl Fit<'_> {
    /// Whether the text has only a first name or a last name of it.
    pub fn is_one_name(&self) -> bool {
        matches!(self.shape, Shape::First | Shape::Last)
    }
}

impl Question<'_> {
    /// The only one who can be meant, with the label.
    fn known(
        &self,
        text: &str,
        closest: Option<&(Vec<&Fit<'_>>, bool)>,
    ) -> Option<(Option<&str>, Who)> {
        if self.fits.all.len() > 1 && self.fits.all.iter().any(|fit| fit.shape == Shape::Prefix) {
            return None;
        }
        let (fits, is_full) = closest?;
        let is_only_one = self.fits.all.len() == 1;
        let &[one] = &fits[..] else {
            return None;
        };
        let is_known = !self.fits.or_a_stranger
            && (*is_full || is_only_one)
            && !alias::is_of_another(one.shape, text, &self.range);
        let label = self.fits.all.iter().find(|fit| fit.at == one.at)?.label;
        is_known.then_some((Some(label), Who::Known(one.at, one.part)))
    }

    fn unclear(&self, closest: Option<(Vec<&Fit<'_>>, bool)>) -> (Option<&str>, Who) {
        let close = closest.filter(|(_, is_full)| *is_full);
        let close: Option<Vec<u32>> =
            close.map(|(fits, _)| fits.iter().map(|fit| fit.at).collect());
        let is_close = |fit: &&Fit<'_>| close.as_ref().is_none_or(|all| all.contains(&fit.at));
        let mut fits = self.fits.all.iter().filter(is_close);
        let first = fits.next();
        let part = first.map_or(Part::Whole, |fit| fit.part);
        let is_same = fits.all(|fit| fit.part == part);
        let part = if is_same { part } else { Part::Short };
        (first.map(|fit| fit.label), Who::Unclear(part))
    }
}

/// The part of `text` around `at` that has no empty line. `from` is where an earlier one ended.
fn paragraph_at(text: &str, from: usize, at: usize) -> Range<usize> {
    let is_gap = |gap: &str| gap.matches('\n').count() > 1;
    let mut start = from;
    let mut last = from;
    for (index, c) in text[from..]
        .char_indices()
        .map(|(index, c)| (from + index, c))
    {
        if c.is_whitespace() {
            continue;
        }
        if is_gap(&text[last..index]) {
            if index > at {
                return start..last;
            }
            start = index;
        }
        last = index + c.len_utf8();
    }
    start..text.len()
}
