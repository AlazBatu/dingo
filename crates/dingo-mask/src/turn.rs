//! The two directions. The file formats walk through a file and ask a [`Turn`] what each piece
//! becomes, so that both directions touch the same places.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use crate::alias;
use crate::detect::{self, Finder, Span, Who};
use crate::edit::{self, Before, Fate, Place};
use crate::fold;
use crate::leak::Search;
use crate::number::{self, Style};
use crate::pseudonym::{Found, Part, NUMBER, VALUE};
use crate::rules::Rule;
use crate::vault::{Form, Source, Vault};
use crate::whose::Near;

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
    /// Whether this goes to the places that masking hides, and refuses what cannot be masked.
    fn masking(&self) -> bool;
    /// Whether somebody reads the notes about the file.
    fn notes(&self) -> bool {
        self.masking()
    }
    /// A name as the rules know it.
    fn real(&self, name: &str) -> String;
    fn cell(&mut self, rule: Option<&Rule>, cell: Cell<'_>) -> Option<Turned>;
    /// A text that is hidden as a whole, such as the name of a sheet.
    fn whole(&mut self, label: &'static str, text: &str) -> Option<String>;
    /// Free text.
    fn free(&mut self, text: &str) -> Option<String>;
    /// The name of a font, which only changes when it has a known value.
    fn font(&mut self, name: &str) -> Option<String> {
        self.free(name)
    }
    /// Tells what a row holds before its cells are turned.
    fn row(&mut self, _cells: &mut dyn Iterator<Item = (&Rule, &str)>) {}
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
    /// Names that several values share.
    pub unclear: u64,
    /// Replaced values by the label of their pseudonym.
    pub replaced: BTreeMap<String, u64>,
    /// Values in another spelling than their first, such as `Kişi_014v2`.
    pub other_spelling: u64,
    /// Cells of a `multiply` column that were hidden because they are no number.
    pub not_numbers: u64,
    /// Cells that can hold a name for which nothing searches, see [`alias::has_more`].
    pub not_searched: u64,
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
    /// People and companies in columns, by their key, in the order of the files.
    named: Vec<(String, String, Form)>,
    named_at: HashMap<(String, String), usize>,
    /// Which of them each file has.
    in_file: Vec<HashSet<usize>>,
    /// Short forms in columns, with everybody whose they can be.
    short: HashMap<(String, String), Vec<(u32, Part)>>,
    near: Near,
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
            named: Vec::new(),
            named_at: HashMap::new(),
            in_file: Vec::new(),
            short: HashMap::new(),
            near: Near::default(),
            #[cfg(test)]
            blind: false,
            counts: Counts::default(),
        }
    }

    /// Starts the file with this number, first to learn from it and then to turn it.
    pub fn start_file(&mut self, number: usize) {
        self.near = Near::default();
        if self.learning {
            self.in_file.resize_with(number + 1, HashSet::new);
            return;
        }
        for at in self.in_file.get(number).into_iter().flatten() {
            let (value, label, _) = &self.named[*at];
            let (full, short) = self.everybody(value, label);
            self.near.file.extend(full);
            self.near.file_short.extend(short);
        }
    }

    /// The places of a cell and of everybody in it: those it has in full, and those of which it has
    /// a short form.
    fn everybody(&self, value: &str, label: &str) -> (Vec<u32>, Vec<u32>) {
        let (mut full, mut short) = (Vec::new(), Vec::new());
        let names = alias::cell(value, label).names;
        for name in std::iter::once(value).chain(names) {
            // Most tables have no short form, and then the key is not worth its time.
            let is_short = !self.short.is_empty();
            let who = is_short.then(|| self.short.get(&named_key(name, label)));
            match who.flatten() {
                Some(all) => short.extend(all.iter().map(|(at, _)| *at)),
                None => full.extend(self.vault.known(name, label)),
            }
        }
        (full, short)
    }

    fn learn_named(&mut self, value: &str, label: &str, form: Form) {
        // Every spelling with other letters has to be searched for.
        let key = (value.to_owned(), label.to_owned());
        let next = self.named.len();
        let at = *self.named_at.entry(key).or_insert(next);
        if at == next {
            self.named.push((value.to_owned(), label.to_owned(), form));
        }
        let known = &mut self.named[at].2;
        *known = known.and(form);
        if let Some(file) = self.in_file.last_mut() {
            file.insert(at);
        }
    }

    /// Gives every value its pseudonym, and the search that looks through the finished copies.
    pub fn finish_learning(&mut self) -> Search {
        let named = std::mem::take(&mut self.named);
        let confirmed = self.vault.confirmed();
        let is_short = |vault: &Vault, value: &str, label: &str| {
            alias::is_short(value, label) && vault.known(value, label).is_none()
        };
        // Names in full come first: `Örnek Gıda` in one table is `Örnek Gıda A.Ş.` in another.
        let mut short = Vec::new();
        let mut parts = Vec::new();
        let in_tables = named.iter();
        let in_tables =
            in_tables.map(|(value, label, form)| (&**value, &**label, *form, Source::Rule));
        let by_user = confirmed.iter();
        let by_user =
            by_user.map(|(value, label, source)| (&**value, *label, Form::Unknown, *source));
        for (value, label, form, source) in in_tables.chain(by_user) {
            if is_short(self.vault, value, label) {
                short.push((value, label, form, source));
            } else {
                self.vault.learn(value, label, source, form);
            }
        }
        for (value, label) in std::mem::take(&mut self.patterns) {
            self.vault
                .place(&value, &label, Source::Rule, Form::Unknown);
        }
        for (value, label, form) in std::mem::take(&mut self.unnamed).into_values() {
            self.vault.learn(&value, label, Source::File, form);
        }
        for (name, label, source) in self.vault.names_in_cells() {
            if is_short(self.vault, &name, &label) {
                // A short form is searched for whatever said it, as one in a cell of its own is.
                let source = match source {
                    Source::File => Source::Rule,
                    source => source,
                };
                parts.push((name, label, source));
            } else {
                self.vault.learn(&name, &label, source, Form::Unknown);
            }
        }
        // Whose the short forms are is asked anew each time: somebody else can have come since.
        let cells = self.vault.take_cells();
        let cells = cells
            .iter()
            .map(|(cell, label)| (cell, label, Source::Rule));
        let parts = parts.iter();
        let parts = parts.map(|(part, label, source)| (part, label, *source));
        let cells = parts.chain(cells);
        short.extend(cells.map(|(cell, label, source)| (&**cell, &**label, Form::Unknown, source)));
        self.finder = self.vault.finder(&self.shown);
        let is_final = short.is_empty();
        let (mut known, mut unknown) = (Vec::new(), Vec::new());
        for (value, label, form, source) in short {
            let whose = self.finder.whose_cell(value, label);
            if whose.is_empty() {
                unknown.push((value, label, form, source));
            } else {
                known.push((value, label, one_of(&whose), source));
                self.short.insert(named_key(value, label), whose);
            }
        }
        for (value, label, form, source) in unknown {
            self.vault.learn(value, label, source, form);
        }
        for (value, label, who, source) in known {
            self.vault.learn_short(value, label, who, source);
        }
        if !is_final {
            self.finder = self.vault.finder(&self.shown);
        }
        self.named = named;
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
        self.replace(text, label, Source::Rule, form)
    }

    fn hide_unnamed(&mut self, text: &str, label: &'static str, form: Form) -> Option<String> {
        if !self.learning {
            return self.replace(text, label, Source::File, form);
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
    fn replace(&mut self, text: &str, label: &str, source: Source, form: Form) -> Option<String> {
        let value = text.trim();
        if value.is_empty() {
            return None;
        }
        if self.learning {
            self.learn_named(value, label, form);
            return None;
        }
        if source == Source::Rule && !self.short.is_empty() {
            if let Some(whose) = self.short.get(&named_key(value, label)) {
                return Some(self.replace_with(one_of(whose), text, label));
            }
        }
        if self.vault.is_shared(value, label) {
            return Some(self.replace_with(Who::Unclear(Part::Whole), text, label));
        }
        let at = self.vault.place(value, label, source, form);
        Some(self.replace_with(Who::Known(at, Part::Whole), text, label))
    }

    /// The pseudonym of `text`, which is `who`.
    fn replace_with(&mut self, who: Who, text: &str, label: &str) -> String {
        let value = text.trim();
        let (at, part) = match who {
            Who::Known(at, part) => (at, part),
            Who::New => {
                let at = self.vault.place(value, label, Source::Rule, Form::Unknown);
                (at, Part::Whole)
            }
            Who::Unclear(part) => {
                self.counts.unclear += 1;
                (self.vault.place_unclear(value, part, label), Part::Whole)
            }
        };
        let (pseudonym, other_spelling) = self.vault.pseudonym(at, part, value);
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

    /// Masks what the user has made of a file of the copy. An error has the places in `text` of
    /// which nobody can say what they are.
    pub fn edited(&mut self, before: &Before<'_>, text: &str) -> Result<String, Vec<usize>> {
        let places = edit::join(before.places(text, self.vault), self.spans(text));
        let unclear = places.iter().filter(|place| place.fate == Fate::Unclear);
        let unclear: Vec<_> = unclear.map(|place| place.range.start).collect();
        if !unclear.is_empty() {
            return Err(unclear);
        }
        let mut turned = String::new();
        let mut end = 0;
        for Place { range, fate } in places {
            turned.push_str(&text[end..range.start]);
            end = range.end;
            match fate {
                Fate::Copy(form) => turned.push_str(&form),
                Fate::Hide(who, label) => {
                    turned.push_str(&self.replace_with(who, &text[range], &label));
                }
                Fate::Unclear => {}
            }
        }
        Ok(turned + &text[end..])
    }

    fn spans(&self, text: &str) -> Vec<Span> {
        #[cfg(test)]
        if self.blind {
            return Vec::new();
        }
        let as_value = |found: Found| Span {
            range: found.range,
            label: VALUE.to_owned(),
            who: Who::New,
        };
        let labels = self.vault.labels();
        // Text that only looks like a pseudonym would be turned into another value later.
        let lookalikes = labels.find(text).into_iter().map(as_value).collect();
        let mut spans = detect::join(detect::all(&self.finder, text, &self.near), lookalikes);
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
            (Some(Rule::Kind(label)), None) => {
                if !self.learning && alias::has_more(text, label) {
                    self.counts.not_searched += 1;
                }
                self.hide(text, label, form)
            }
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
        let spans = self.spans(text);
        for span in &spans {
            if let Who::Known(at, Part::Whole) = span.who {
                self.near.file.insert(at);
            }
        }
        for span in spans {
            turned.push_str(&text[end..span.range.start]);
            let part = &text[span.range.clone()];
            turned.push_str(&self.replace_with(span.who, part, &span.label));
            end = span.range.end;
        }
        (end > 0).then(|| turned + &text[end..])
    }

    fn row(&mut self, cells: &mut dyn Iterator<Item = (&Rule, &str)>) {
        if self.learning {
            return;
        }
        self.near.row.clear();
        self.near.row_short.clear();
        for (rule, value) in cells {
            if let Rule::Kind(label) = rule {
                let (full, short) = self.everybody(value, label);
                self.near.row.extend(full);
                self.near.row_short.extend(short);
            }
        }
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

/// Who a short form in a cell is, when it can be each of `whose`.
fn one_of(whose: &[(u32, Part)]) -> Who {
    match *whose {
        [(at, part)] => Who::Known(at, part),
        [(_, part), ..] => Who::Unclear(part),
        [] => Who::New,
    }
}

/// People and companies have the same key only when their label is the same.
fn named_key(value: &str, label: &str) -> (String, String) {
    (alias::identity_key(value, label), label.to_owned())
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
