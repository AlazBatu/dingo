//! The parts of a workbook as text with places in it. Changes are cut into the text, so that
//! everything else stays byte for byte.

use std::borrow::Cow;
use std::ops::Range;

use quick_xml::escape::unescape;
use quick_xml::events::{BytesStart, Event};
use quick_xml::Reader;

use crate::turn::Refusal;

pub struct Attr {
    /// Without its prefix.
    pub name: String,
    pub prefix: String,
    /// Between the quotes, still escaped.
    pub value: Range<usize>,
}

pub enum Kind {
    Open {
        empty: bool,
        attrs: Vec<Attr>,
    },
    Close,
    Text,
    /// Also an instruction to a program.
    Comment,
    Declaration,
}

pub struct Token {
    pub kind: Kind,
    pub range: Range<usize>,
    /// The name of an element, without its prefix.
    pub name: Range<usize>,
}

pub struct Xml<'a> {
    pub text: &'a str,
    pub tokens: Vec<Token>,
}

fn broken() -> Refusal {
    Refusal::new("a part of it is not valid XML")
}

impl<'a> Xml<'a> {
    pub fn parse(text: &'a str) -> Result<Self, Refusal> {
        let mut reader = Reader::from_str(text);
        let mut tokens: Vec<Token> = Vec::new();
        let mut start = 0;
        loop {
            let event = reader.read_event().map_err(|_| broken())?;
            let end = usize::try_from(reader.buffer_position()).map_err(|_| broken())?;
            let range = start..end;
            let (kind, name) = match &event {
                Event::Eof => break,
                Event::Start(tag) => open(text, tag, &range, false)?,
                Event::Empty(tag) => open(text, tag, &range, true)?,
                Event::End(tag) => {
                    let whole = tag.name();
                    let name = start + 2..start + 2 + whole.as_ref().len();
                    (Kind::Close, local(text, name))
                }
                Event::Text(_) | Event::GeneralRef(_) => {
                    // `a &amp; b` comes in three pieces.
                    if let Some(last) = tokens.last_mut() {
                        if matches!(last.kind, Kind::Text) {
                            last.range.end = end;
                            start = end;
                            continue;
                        }
                    }
                    (Kind::Text, start..start)
                }
                Event::CData(_) | Event::DocType(_) => {
                    return Err(Refusal::new("a part of it has XML of a rare kind"));
                }
                Event::Comment(_) | Event::PI(_) => (Kind::Comment, start..start),
                Event::Decl(_) => (Kind::Declaration, start..start),
            };
            tokens.push(Token { kind, range, name });
            start = end;
        }
        Ok(Self { text, tokens })
    }

    pub fn name(&self, at: usize) -> &'a str {
        &self.text[self.tokens[at].name.clone()]
    }

    /// `x:` when the element is `<x:row>`.
    pub fn prefix(&self, at: usize) -> &'a str {
        let token = &self.tokens[at];
        let start = match token.kind {
            Kind::Close => token.range.start + 2,
            _ => token.range.start + 1,
        };
        &self.text[start..token.name.start]
    }

    pub fn is_open(&self, at: usize, name: &str) -> bool {
        matches!(self.tokens[at].kind, Kind::Open { .. }) && self.name(at) == name
    }

    pub fn attrs(&self, at: usize) -> &[Attr] {
        match &self.tokens[at].kind {
            Kind::Open { attrs, .. } => attrs,
            _ => &[],
        }
    }

    pub fn attr(&self, at: usize, name: &str) -> Result<Option<Cow<'a, str>>, Refusal> {
        let attr = self.attrs(at).iter().find(|attr| attr.name == name);
        attr.map(|attr| self.decoded(&attr.value)).transpose()
    }

    /// The text as a program reads it: every line ends with `\n` alone.
    pub fn decoded(&self, range: &Range<usize>) -> Result<Cow<'a, str>, Refusal> {
        let raw = &self.text[range.clone()];
        if raw.contains('\r') {
            let raw = raw.replace("\r\n", "\n").replace('\r', "\n");
            let text = unescape(&raw).map_err(|_| broken())?;
            return Ok(Cow::Owned(text.into_owned()));
        }
        unescape(raw).map_err(|_| broken())
    }

    /// The token that closes the element at `at`, or `at` itself when the element is empty.
    pub fn close(&self, at: usize) -> usize {
        let mut depth = 0;
        for (index, token) in self.tokens.iter().enumerate().skip(at) {
            match token.kind {
                Kind::Open { empty: false, .. } => depth += 1,
                Kind::Close => depth -= 1,
                _ => {}
            }
            if depth == 0 {
                return index;
            }
        }
        self.tokens.len() - 1
    }

    /// The elements with this name below the one at `at`.
    pub fn below<'b>(&'b self, at: usize, name: &'b str) -> impl Iterator<Item = usize> + 'b {
        (at + 1..self.close(at)).filter(move |index| self.is_open(*index, name))
    }

    pub fn all<'b>(&'b self, name: &'b str) -> impl Iterator<Item = usize> + 'b {
        (0..self.tokens.len()).filter(move |index| self.is_open(*index, name))
    }

    /// The text in the element at `at`, still escaped, or nothing when it is empty. Text between
    /// other elements is refused, so that no piece of it is overlooked.
    pub fn inner(&self, at: usize) -> Result<Option<Range<usize>>, Refusal> {
        match &self.tokens[at + 1..self.close(at).max(at + 1)] {
            [] => Ok(None),
            [only] if matches!(only.kind, Kind::Text) => Ok(Some(only.range.clone())),
            _ => Err(Refusal::new("a text in it is built in an unknown way")),
        }
    }

    /// Like [`Xml::inner`], readable, and empty when there is none.
    pub fn inner_text(&self, at: usize) -> Result<Cow<'a, str>, Refusal> {
        self.inner(at)?
            .map_or(Ok(Cow::Borrowed("")), |range| self.decoded(&range))
    }

    /// The range of the attribute with the space before it.
    pub fn whole_attr(&self, attr: &Attr) -> Range<usize> {
        let before = &self.text[..attr.value.start];
        let start = before.rfind(char::is_whitespace).unwrap_or(before.len());
        start..attr.value.end + 1
    }
}

fn local(text: &str, name: Range<usize>) -> Range<usize> {
    let prefix = text[name.clone()].rfind(':').map_or(0, |at| at + 1);
    name.start + prefix..name.end
}

fn open(
    text: &str,
    tag: &BytesStart<'_>,
    range: &Range<usize>,
    empty: bool,
) -> Result<(Kind, Range<usize>), Refusal> {
    let mut attrs = Vec::new();
    for attr in tag.attributes() {
        let attr = attr.map_err(|_| broken())?;
        let value = (attr.value.as_ptr() as usize)
            .checked_sub(text.as_ptr() as usize)
            .map(|start| start..start + attr.value.len())
            .filter(|value| text.get(value.clone()) == Some(&*attr.value))
            .ok_or_else(broken)?;
        let key: &str = attr.key.as_ref();
        let (prefix, name) = key.split_once(':').unwrap_or(("", key));
        attrs.push(Attr {
            name: name.to_owned(),
            prefix: prefix.to_owned(),
            value,
        });
    }
    let whole = tag.name();
    let name = range.start + 1..range.start + 1 + whole.as_ref().len();
    Ok((Kind::Open { empty, attrs }, local(text, name)))
}

/// Changes to one part, by their place in the old text.
#[derive(Default)]
pub struct Edits(Vec<(Range<usize>, String)>);

impl Edits {
    pub fn raw(&mut self, range: Range<usize>, new: impl Into<String>) {
        self.0.push((range, new.into()));
    }

    pub fn text(&mut self, range: Range<usize>, new: &str) {
        self.raw(range, escape(new, None));
    }

    pub fn attr(&mut self, xml: &Xml<'_>, attr: &Attr, new: &str) {
        let quote = xml.text[..attr.value.start].chars().next_back();
        self.raw(attr.value.clone(), escape(new, quote));
    }

    pub fn apply(mut self, text: &str) -> Result<Option<String>, Refusal> {
        if self.0.is_empty() {
            return Ok(None);
        }
        self.0.sort_by_key(|(range, _)| (range.start, range.end));
        let mut new = String::with_capacity(text.len());
        let mut end = 0;
        for (range, part) in self.0 {
            // Two changes at one place would leave a part of the old value.
            if range.start < end {
                return Err(Refusal::new("a part of it is built in an unknown way"));
            }
            new.push_str(&text[end..range.start]);
            new.push_str(&part);
            end = range.end;
        }
        new.push_str(&text[end..]);
        Ok(Some(new))
    }
}

/// Escapes text, or the value of an attribute between two `quote`.
pub fn escape(text: &str, quote: Option<char>) -> String {
    let mut escaped = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' if quote == Some('"') => escaped.push_str("&quot;"),
            '\'' if quote == Some('\'') => escaped.push_str("&apos;"),
            '\t' | '\n' if quote.is_some() => escaped.push_str(&format!("&#{};", u32::from(c))),
            '\t' | '\n' => escaped.push(c),
            '\r' => escaped.push_str("&#13;"),
            // XML has no way to write these.
            c if c < ' ' => escaped.push(' '),
            c => escaped.push(c),
        }
    }
    escaped
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokens_cover_the_text_and_know_their_places() {
        let text = "<?xml version=\"1.0\"?>\r\n<x:a b='1 &lt; 2' r:id = \"ç\"><c/>ş &amp; <!-- -->\
                    <d>e</d></x:a>";
        let xml = Xml::parse(text).unwrap();
        let joined: String = xml
            .tokens
            .iter()
            .map(|token| &text[token.range.clone()])
            .collect();
        assert_eq!(joined, text);
        let a = xml.all("a").next().unwrap();
        assert_eq!(xml.prefix(a), "x:");
        assert_eq!(xml.attr(a, "b").unwrap().unwrap(), "1 < 2");
        assert_eq!(xml.attr(a, "id").unwrap().unwrap(), "ç");
        let d = xml.below(a, "d").next().unwrap();
        assert_eq!(xml.inner_text(d).unwrap(), "e");
        assert_eq!(xml.name(xml.close(a)), "a");
        let mut edits = Edits::default();
        edits.text(xml.inner(d).unwrap().unwrap(), "<&'\n");
        edits.attr(&xml, &xml.attrs(a)[0], "\"'\n");
        let new = edits.apply(text).unwrap().unwrap();
        let wanted = text.replace(">e<", ">&lt;&amp;'\n<");
        assert_eq!(new, wanted.replace("1 &lt; 2", "\"&apos;&#10;"));
    }
}
