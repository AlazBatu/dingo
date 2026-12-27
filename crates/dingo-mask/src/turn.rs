//! The two directions. The file formats walk through a file and ask a [`Turn`] what each piece
//! becomes, so that both directions touch the same places.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use crate::detect::{self, Finder, Span};
use crate::fold;
use crate::leak::Search;
use crate::number::{self, Style};
use crate::pseudonym::{Found, NUMBER, VALUE};
use crate::rules::Rule;
use crate::vault::{Form, Vault};

/// Why a file is not turned. It never contains a real value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Refusal(pub String);

impl Refusal {
    pub fn new(why: impl Into<String>) -> Self {
        Self(why.into())
    }
}

/// The content of one cell.
#[derive(Clone, Copy)]
pub(crate) enum Cell<'a> {
    Text(&'a str),
    Number(&'a str),
    /// A text cell in the form that masking gives to a hidden number.
    Marked(&'a str),
    /// A field of a csv file, which does not tell numbers from text.
    Plain(&'a str, Style),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Turned {
    Text(String),
    Number(String),
}

impl Turned {
    pub fn into_string(self) -> String {
        match self {
            Self::Text(text) | Self::Number(text) => text,
        }
    }
}

/// `None` always means that nothing changes.
pub(crate) trait Turn {
    fn masking(&self) -> bool;
    /// A name as the rules know it.
    fn real(&self, name: &str) -> String;
    fn cell(&mut self, rule: Option<&Rule>, cell: Cell<'_>) -> Option<Turned>;
    /// A text that is hidden as a whole, such as the name of a sheet.
    fn whole(&mut self, label: &'static str, text: &str) -> Option<String>;
    /// Free text.
    fn free(&mut self, text: &str) -> Option<String>;
    /// Notes that the user wrote this name into the rules, which shows it to the agent.
    fn show(&mut self, _name: &str) {}
    /// Whether the key of the vault is in `text`.
    fn has_key_in(&self, _text: &str) -> bool {
        false
    }
}

/// The heading of a column. One that a rule names is shown, unless it has something to hide.
pub(crate) fn header(turn: &mut dyn Turn, has_rule: bool, text: &str) -> Option<String> {
    if has_rule {
        turn.show(text);
        turn.free(text)?;
    }
    turn.whole(crate::pseudonym::COLUMN, text)
}

/// `C` for the third column, as a spreadsheet shows it.
pub(crate) fn column_letters(column: u32) -> String {
    let mut left = column + 1;
    let mut letters = Vec::new();
    while left > 0 {
        letters.push(char::from(b'A' + ((left - 1) % 26) as u8));
        left = (left - 1) / 26;
    }
    letters.iter().rev().collect()
}

#[derive(Debug, Default, Clone)]
pub(crate) struct Counts {
    /// Replaced values by the label of their pseudonym.
    pub replaced: BTreeMap<String, u64>,
    /// Values in another spelling than their first, such as `Kişi_014v2`.
    pub other_spelling: u64,
    /// Cells of a `multiply` column that were hidden because they are no number.
    pub not_numbers: u64,
}

/// Replaces real values. It goes through all files twice: first to learn what the columns hold,
/// then to replace, so that a name in a text file is known from a table that comes later.
pub(crate) struct Masker<'a> {
    pub vault: &'a mut Vault,
    learning: bool,
    /// Values that nothing named: cells without a rule, titles, comments. They wait until all
    /// named ones have their label.
    unnamed: HashMap<String, (String, &'static str, Form)>,
    /// Values in free text that only their pattern gives away, with the label of the pattern.
    patterns: Vec<(String, String)>,
    /// Names of columns and sheets that the rules name.
    shown: HashSet<String>,
    finder: Finder,
    #[cfg(test)]
    blind: bool,
    pub counts: Counts,
}

impl<'a> Masker<'a> {
    pub fn new(vault: &'a mut Vault) -> Self {
        Self {
            vault,
            learning: true,
            unnamed: HashMap::new(),
            patterns: Vec::new(),
            shown: HashSet::new(),
            finder: Finder::default(),
            #[cfg(test)]
            blind: false,
            counts: Counts::default(),
        }
    }

    /// Gives every value its pseudonym, and the search that looks through the finished copies.
    pub fn finish_learning(&mut self) -> Search {
        for (value, label) in std::mem::take(&mut self.patterns) {
            self.vault.place(&value, &label, true, Form::Unknown);
        }
        for (value, label, form) in std::mem::take(&mut self.unnamed).into_values() {
            self.vault.place(&value, label, false, form);
        }
        self.finder = self.vault.finder(&self.shown);
        self.learning = false;
        self.counts = Counts::default();
        self.vault.search(&self.shown)
    }

    /// The search and the patterns find nothing any more, so only the last check is left.
    #[cfg(test)]
    pub fn blind(&mut self) {
        self.finder = Finder::default();
        self.blind = true;
    }

    fn hide(&mut self, text: &str, label: &str, form: Form) -> Option<String> {
        self.replace(text, label, true, form)
    }

    fn hide_unnamed(&mut self, text: &str, label: &'static str, form: Form) -> Option<String> {
        if !self.learning {
            return self.replace(text, label, false, form);
        }
        let value = text.trim();
        if !value.is_empty() {
            let known = self.unnamed.entry(fold::identity_key(value));
            let entry = known.or_insert_with(|| (value.to_owned(), label, form));
            entry.2 = entry.2.and(form);
        }
        None
    }

    /// Spaces around the value stay where they are.
    fn replace(&mut self, text: &str, label: &str, named: bool, form: Form) -> Option<String> {
        let value = text.trim();
        if value.is_empty() {
            return None;
        }
        let at = self.vault.place(value, label, named, form);
        if self.learning {
            return None;
        }
        Some(self.replace_with(at, text, label))
    }

    /// The pseudonym of the value at `at` in the vault, for one of its spellings.
    fn replace_with(&mut self, at: u32, text: &str, label: &str) -> String {
        let value = text.trim();
        let (pseudonym, other_spelling) = self.vault.pseudonym(at, value);
        let shown = pseudonym.split('_').next().unwrap_or(label);
        *self.counts.replaced.entry(shown.to_owned()).or_default() += 1;
        self.counts.other_spelling += u64::from(other_spelling);
        let start = text.len() - text.trim_start().len();
        format!(
            "{}{pseudonym}{}",
            &text[..start],
            &text[start + value.len()..]
        )
    }

    fn spans(&self, text: &str) -> Vec<Span> {
        #[cfg(test)]
        if self.blind {
            return Vec::new();
        }
        let as_value = |found: Found| Span {
            range: found.range,
            label: VALUE.to_owned(),
            known: None,
        };
        let labels = self.vault.labels();
        // Text that only looks like a pseudonym would be turned into another value later.
        let lookalikes = labels.find(text).into_iter().map(as_value).collect();
        let mut spans = detect::join(detect::all(&self.finder, text), lookalikes);
        // `26Kişi_014` is none, but it becomes one when a value that ends with the 26 is replaced.
        let mut glued = labels.find_glued(text);
        let mut hidden_to = 0;
        glued.retain(|glued| {
            let touches = |span: &Span| {
                span.range.start < glued.range.end && glued.range.start < span.range.end
            };
            // One that is hidden takes the digits that held the next one.
            let is_hidden = glued.range.start < hidden_to || spans.iter().any(touches);
            if is_hidden {
                hidden_to = glued.range.end;
            }
            is_hidden
        });
        if !glued.is_empty() {
            spans = detect::join(spans, glued.into_iter().map(as_value).collect());
        }
        detect::stand_alone(text, spans)
    }

    fn hide_number(&mut self, text: &str, rule: Option<&Rule>, form: Form) -> Option<String> {
        match rule {
            Some(Rule::Kind(label)) => self.hide(text, label, form),
            Some(Rule::Code) => self.hide(text, NUMBER, form),
            _ => self.hide_unnamed(text, NUMBER, form),
        }
    }
}

impl Turn for Masker<'_> {
    fn masking(&self) -> bool {
        true
    }

    fn real(&self, name: &str) -> String {
        name.to_owned()
    }

    fn cell(&mut self, rule: Option<&Rule>, cell: Cell<'_>) -> Option<Turned> {
        let (text, style, form) = match cell {
            Cell::Text(text) | Cell::Marked(text) => (text, None, Form::Text),
            Cell::Number(text) => (text, Some(Style::Xml), Form::Number),
            Cell::Plain(text, style) => {
                let style = number::is_number(text.trim(), style).then_some(style);
                (text, style, Form::Unknown)
            }
        };
        if text.trim().is_empty() {
            return None;
        }
        let hidden = match (rule, style) {
            (Some(Rule::Keep), Some(_)) => None,
            (Some(Rule::Text), Some(_)) if !self.learning => {
                let label = self.spans(text).first()?.label.clone();
                self.hide(text, &label, form)
            }
            (Some(Rule::Keep | Rule::Text), _) => self.free(text),
            (Some(Rule::Multiply), Some(style)) => {
                let number = text.trim();
                let Some(product) = self.vault.factor().hide(number, style) else {
                    self.counts.not_numbers += 1;
                    return self.hide_unnamed(text, NUMBER, form).map(Turned::Text);
                };
                let product = text.replacen(number, &product, 1);
                return (product != text).then_some(match cell {
                    Cell::Number(_) => Turned::Number(product),
                    _ => Turned::Text(product),
                });
            }
            (rule, Some(_)) => self.hide_number(text, rule, form),
            (Some(Rule::Kind(label)), None) => self.hide(text, label, form),
            (Some(Rule::Multiply), None) => {
                self.counts.not_numbers += 1;
                self.hide_unnamed(text, VALUE, form)
            }
            (Some(Rule::Code) | None, None) => self.hide_unnamed(text, VALUE, form),
        };
        hidden.map(Turned::Text)
    }

    fn whole(&mut self, label: &'static str, text: &str) -> Option<String> {
        self.hide_unnamed(text, label, Form::Text)
    }

    fn free(&mut self, text: &str) -> Option<String> {
        if self.learning {
            for span in detect::stand_alone(text, detect::patterns(text)) {
                let value = text[span.range].to_owned();
                self.patterns.push((value, span.label));
            }
            return None;
        }
        let mut turned = String::new();
        let mut end = 0;
        for span in self.spans(text) {
            turned.push_str(&text[end..span.range.start]);
            let part = &text[span.range.clone()];
            turned.push_str(&match span.known {
                Some(at) => self.replace_with(at, part, &span.label),
                None => self.replace(part, &span.label, true, Form::Unknown)?,
            });
            end = span.range.end;
        }
        (end > 0).then(|| turned + &text[end..])
    }

    fn show(&mut self, name: &str) {
        if self.learning {
            self.shown.insert(fold::same_value_key(name));
        }
    }

    fn has_key_in(&self, text: &str) -> bool {
        self.vault.has_key_in(text)
    }
}

/// Turns pseudonyms back.
pub(crate) struct Unmasker<'a> {
    pub vault: &'a Vault,
    pub turned: u64,
    /// Pseudonyms that the vault does not know.
    pub unknown: BTreeSet<String>,
}

impl<'a> Unmasker<'a> {
    pub fn new(vault: &'a Vault) -> Self {
        Self {
            vault,
            turned: 0,
            unknown: BTreeSet::new(),
        }
    }

    /// The real value when `text` is one pseudonym and nothing else.
    fn value_of(&self, text: &str) -> Option<(&'a str, Form)> {
        let found = self.vault.labels().find(text);
        let [one] = &found[..] else { return None };
        (one.range == (0..text.len())).then(|| self.vault.real(one))?
    }
}

impl Turn for Unmasker<'_> {
    fn masking(&self) -> bool {
        false
    }

    fn real(&self, name: &str) -> String {
        let mut unmasker = Unmasker::new(self.vault);
        unmasker.free(name).unwrap_or_else(|| name.to_owned())
    }

    fn cell(&mut self, rule: Option<&Rule>, cell: Cell<'_>) -> Option<Turned> {
        let (text, style) = match cell {
            Cell::Number(text) => (text, Some(Style::Xml)),
            Cell::Plain(text, style) if number::is_number(text.trim(), style) => {
                (text, Some(style))
            }
            Cell::Text(text) | Cell::Marked(text) | Cell::Plain(text, _) => (text, None),
        };
        if let Some(style) = style {
            let number = text.trim();
            let real = match rule {
                Some(Rule::Multiply) => self.vault.factor().show(number, style)?,
                _ => return None,
            };
            let real = text.replacen(number, &real, 1);
            return (real != text).then_some(match cell {
                Cell::Number(_) => Turned::Number(real),
                _ => Turned::Text(real),
            });
        }
        if let Some((value, form)) = self.value_of(text.trim()) {
            let was_number = match cell {
                Cell::Marked(_) => matches!(form, Form::Number | Form::Both),
                Cell::Text(_) => form == Form::Number,
                Cell::Number(_) | Cell::Plain(..) => false,
            };
            if was_number && number::is_number(value, Style::Xml) {
                self.turned += 1;
                return Some(Turned::Number(value.to_owned()));
            }
        }
        self.free(text).map(Turned::Text)
    }

    fn whole(&mut self, _label: &'static str, text: &str) -> Option<String> {
        self.free(text)
    }

    fn free(&mut self, text: &str) -> Option<String> {
        for found in self.vault.labels().find_glued(text) {
            if self.vault.real(&found).is_some() {
                self.unknown.insert(text[found.range].to_owned());
            }
        }
        let mut turned = String::new();
        let mut end = 0;
        for found in self.vault.labels().find(text) {
            let Some((value, _)) = self.vault.real(&found) else {
                self.unknown.insert(text[found.range].to_owned());
                continue;
            };
            turned.push_str(&text[end..found.range.start]);
            turned.push_str(value);
            end = found.range.end;
            self.turned += 1;
        }
        (end > 0).then(|| turned + &text[end..])
    }
}
