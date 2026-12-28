//! The encrypted file that knows which pseudonym stands for which real value.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt;
use std::fs::{self, File};
use std::path::{Path, PathBuf};

use ring::aead::{Aad, LessSafeKey, Nonce, UnboundKey, AES_256_GCM, NONCE_LEN};
use ring::hmac;
use serde::{Deserialize, Serialize};

use crate::detect::{Finder, Who};
use crate::key::{random_bytes, to_hex, Key, KeySource};
use crate::leak::{Care, Search};
use crate::number::Factor;
use crate::pseudonym::{Found, Labels, Part, COMPANY, IBAN, PERSON, PHONE, TCKN};
use crate::{alias, files, fold, pseudonym, Error, Result};

const MAGIC: &[u8] = b"dingo-mask vault 2\n";
/// Before a value had several spellings. A program that only knows this one must not write a newer
/// vault, because it would drop them.
const MAGIC_1: &[u8] = b"dingo-mask vault 1\n";
const ID_BYTES: usize = 16;
const HEADER: usize = MAGIC.len() + ID_BYTES;

/// What the label of a value says that its letters do not.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Kind {
    Person,
    Company,
    Other,
}

impl Kind {
    fn of(label: &str) -> Self {
        match label {
            PERSON => Self::Person,
            COMPANY => Self::Company,
            _ => Self::Other,
        }
    }
}

/// Whether a value was a number or text where it was found. A workbook needs to know when the
/// value goes back into a cell.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Form {
    /// Seen only in files that do not tell, such as csv.
    Unknown,
    Number,
    Text,
    Both,
}

impl Form {
    pub fn and(self, other: Self) -> Self {
        match (self, other) {
            (Self::Unknown, form) | (form, Self::Unknown) => form,
            (one, other) if one == other => one,
            _ => Self::Both,
        }
    }
}

#[derive(Serialize, Deserialize)]
struct Entry {
    label: String,
    digits: String,
    /// The first spelling.
    value: String,
    /// The second one and the ones after it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    spellings: Vec<String>,
    /// Spellings with other letters that a table gave: `Dr. Ayşe Yılmaz`, `YILMAZ, Ayşe`. They are
    /// searched for like the first one.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    also: Vec<String>,
    /// Short forms of it that a table has in a cell of their own.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    cells: Vec<String>,
    /// The spellings of its first name, its last name and its short form.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    first: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    last: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    short: Vec<String>,
    /// Several values are written like this, so it stands for none of them.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    unclear: bool,
    form: Form,
    /// The rules or a pattern said what the value is, so it is searched for in free text.
    named: bool,
}

impl Entry {
    /// Keeps a spelling to search for, unless one with the same letters is there. Tells whether it
    /// was new.
    fn learn(&mut self, spelling: &str) -> bool {
        let letters = |text: &str| fold::loose(text).replace(|c: char| !c.is_alphanumeric(), "");
        let new = letters(spelling);
        let known = || std::iter::once(&self.value).chain(&self.also);
        if self.value == spelling || known().any(|known| letters(known) == new) {
            return false;
        }
        self.also.push(spelling.to_owned());
        true
    }

    fn add_to(&self, finder: &mut Finder, at: u32) {
        let label = pseudonym::clear(&self.label);
        for cell in &self.cells {
            finder.add_cell(cell, label, at, self.unclear);
        }
        if self.unclear {
            return;
        }
        for spelling in std::iter::once(&self.value).chain(&self.also) {
            finder.add(spelling, &self.label, at);
        }
    }

    fn parts(&mut self, part: Part) -> &mut Vec<String> {
        match part {
            Part::Whole => &mut self.spellings,
            Part::First => &mut self.first,
            Part::Last => &mut self.last,
            Part::Short => &mut self.short,
        }
    }

    /// The text behind the pseudonym with this number, which counts from 1.
    fn spelled(&self, part: Part, number: usize) -> Option<&str> {
        let spellings = match part {
            Part::Whole if number == 1 => return Some(&self.value),
            Part::Whole => return Some(self.spellings.get(number.checked_sub(2)?)?),
            Part::First => &self.first,
            Part::Last => &self.last,
            Part::Short => &self.short,
        };
        Some(spellings.get(number.checked_sub(1)?)?)
    }
}

#[derive(Serialize, Deserialize)]
struct Contents {
    /// Chooses the numbers of the pseudonyms, so that they do not tell the order of the values.
    secret: [u8; 32],
    factor: u64,
    entries: Vec<Entry>,
}

/// Counts that say nothing about the values.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Status {
    /// How many values each kind of pseudonym stands for.
    pub kinds: BTreeMap<String, usize>,
    /// Values that are too short to be looked for in free text.
    pub too_short: usize,
}

/// Its `Debug` output shows no value.
pub struct Vault {
    path: PathBuf,
    id: [u8; ID_BYTES],
    key: Key,
    key_file: Option<PathBuf>,
    contents: Contents,
    /// The first value with each key, by its [`Kind`].
    by_value: HashMap<String, [Option<u32>; 3]>,
    /// The number of each spelling, except for the first one of a whole value.
    by_spelling: HashMap<(u32, Part, String), usize>,
    /// Values of the first version that are another spelling of an earlier one.
    joined: HashSet<u32>,
    by_name: HashMap<(String, String), u32>,
    /// The digits that a family of labels has used.
    taken: HashSet<(String, String)>,
    per_label: HashMap<String, u64>,
    labels: Labels,
    changed: bool,
    /// Held while this process may write.
    lock: Option<File>,
}

impl fmt::Debug for Vault {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Vault")
            .field("entries", &self.contents.entries.len())
            .finish_non_exhaustive()
    }
}

impl Vault {
    /// Makes an empty vault at `path`, which must be free.
    pub fn create(path: &Path, keys: &KeySource) -> Result<Self> {
        if let Some(dir) = path.parent().filter(|dir| !dir.as_os_str().is_empty()) {
            files::create_private_dir(dir)?;
        }
        let lock = lock(path)?;
        if fs::symlink_metadata(path).is_ok() {
            return Err(Error::VaultExists);
        }
        let id = random_bytes()?;
        let key = keys.create(path, &to_hex(&id))?;
        let contents = Contents {
            secret: random_bytes()?,
            factor: Factor::from_random(u64::from_le_bytes(random_bytes()?)).stored(),
            entries: Vec::new(),
        };
        let mut vault = Self::new(path, id, key, contents, Some(lock));
        vault.key_file = keys.file();
        vault.changed = true;
        vault.save().inspect_err(|_| keys.discard(&to_hex(&id)))?;
        Ok(vault)
    }

    /// Opens the vault to read it. Another process may write at the same time.
    pub fn open(path: &Path, keys: &KeySource) -> Result<Self> {
        Self::load(path, keys, None)
    }

    /// Opens the vault to add values. Waits until no other process does.
    pub fn open_to_write(path: &Path, keys: &KeySource) -> Result<Self> {
        if !path.is_file() {
            return Err(Error::NoVault);
        }
        let lock = lock(path)?;
        Self::load(path, keys, Some(lock))
    }

    fn load(path: &Path, keys: &KeySource, lock: Option<File>) -> Result<Self> {
        let file = match fs::read(path) {
            Ok(file) => file,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Err(Error::NoVault),
            Err(err) => return Err(err.into()),
        };
        if file.len() < HEADER + NONCE_LEN
            || !(file.starts_with(MAGIC) || file.starts_with(MAGIC_1))
        {
            return Err(Error::VaultClosed);
        }
        let (header, sealed) = file.split_at(HEADER);
        let (nonce, sealed) = sealed.split_at(NONCE_LEN);
        let id: [u8; ID_BYTES] = header[MAGIC.len()..]
            .try_into()
            .map_err(|_| Error::VaultClosed)?;
        let key = keys.load(path, &to_hex(&id))?;
        let nonce = Nonce::try_assume_unique_for_key(nonce).map_err(|_| Error::VaultClosed)?;
        let mut sealed = sealed.to_vec();
        let contents = cipher(&key)?
            .open_in_place(nonce, Aad::from(header), &mut sealed)
            .map_err(|_| Error::VaultClosed)?;
        // The error of the parser would repeat a value.
        let contents: Contents =
            serde_json::from_slice(contents).map_err(|_| Error::VaultClosed)?;
        if Factor::from_stored(contents.factor).is_none() {
            return Err(Error::VaultClosed);
        }
        let mut vault = Self::new(path, id, key, contents, lock);
        vault.key_file = keys.file();
        Ok(vault)
    }

    fn new(
        path: &Path,
        id: [u8; ID_BYTES],
        key: Key,
        contents: Contents,
        lock: Option<File>,
    ) -> Self {
        let mut vault = Self {
            path: path.to_owned(),
            id,
            key,
            key_file: None,
            by_value: HashMap::new(),
            by_spelling: HashMap::new(),
            joined: HashSet::new(),
            by_name: HashMap::new(),
            taken: HashSet::new(),
            per_label: HashMap::new(),
            labels: Labels::new(contents.entries.iter().map(|entry| entry.label.as_str())),
            contents,
            changed: false,
            lock,
        };
        for at in 0..vault.contents.entries.len() {
            vault.index(at);
        }
        vault
    }

    fn index(&mut self, at: usize) {
        let entry = &mut self.contents.entries[at];
        let label = fold::loose(&entry.label);
        let family = pseudonym::family(&label).to_owned();
        *self.per_label.entry(family.clone()).or_default() += 1;
        self.taken.insert((family, entry.digits.clone()));
        self.by_name
            .insert((label, entry.digits.clone()), at as u32);
        for part in [Part::Whole, Part::First, Part::Last, Part::Short] {
            let first = if part == Part::Whole { 2 } else { 1 };
            for (number, spelling) in entry.parts(part).iter().enumerate() {
                let key = (at as u32, part, spelling.clone());
                self.by_spelling.insert(key, number + first);
            }
        }
        let key = if entry.unclear {
            unclear_key(&entry.value, &entry.label)
        } else {
            value_key(&entry.value, &entry.label)
        };
        let (named, form, value) = (entry.named, entry.form, entry.value.clone());
        let kind = Kind::of(&entry.label);
        // The first version gave `AYSE YILMAZ` a pseudonym of its own. That one can still be turned
        // back, and new copies use the one of the first spelling.
        let first = self.find(kind, &key).unwrap_or(at as u32) as usize;
        if first == at {
            self.by_value.entry(key).or_default()[kind as usize] = Some(at as u32);
        } else {
            self.joined.insert(at as u32);
            let first = &mut self.contents.entries[first];
            first.named |= named;
            first.form = first.form.and(form);
            first.learn(&value);
        }
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    /// Writes the vault when something was added. The old file stays until the new one is
    /// complete.
    pub fn save(&mut self) -> Result<()> {
        if !self.changed {
            return Ok(());
        }
        if self.lock.is_none() {
            return Err(Error::Folder("the vault was opened to read only"));
        }
        let mut file = MAGIC.to_vec();
        file.extend(self.id);
        let nonce: [u8; NONCE_LEN] = random_bytes()?;
        let mut sealed = serde_json::to_vec(&self.contents).map_err(|_| Error::VaultClosed)?;
        cipher(&self.key)?
            .seal_in_place_append_tag(
                Nonce::assume_unique_for_key(nonce),
                Aad::from(&file[..]),
                &mut sealed,
            )
            .map_err(|_| Error::VaultClosed)?;
        file.extend(nonce);
        file.extend(sealed);
        files::replace(&self.path, &file)?;
        self.changed = false;
        Ok(())
    }

    /// The place of `value` in the vault, a new one when no spelling of it is known.
    pub(crate) fn place(&mut self, value: &str, label: &str, named: bool, form: Form) -> u32 {
        let value = value.trim();
        match self.known(value, label) {
            Some(at) => {
                let entry = &mut self.contents.entries[at as usize];
                let form = entry.form.and(form);
                if form != entry.form || (named && !entry.named) {
                    entry.form = form;
                    entry.named |= named;
                    self.changed = true;
                }
                at
            }
            None => {
                let key = value_key(value, label);
                self.add(value, label, &key, named, form)
            }
        }
    }

    /// Like [`Vault::place`], for a value that a table has. It is found in text in this spelling
    /// too, whichever one was the first.
    pub(crate) fn learn(&mut self, value: &str, label: &str, named: bool, form: Form) -> u32 {
        let at = self.place(value, label, named, form);
        self.changed |= self.contents.entries[at as usize].learn(value.trim());
        at
    }

    /// Keeps a short form that stands in a table, which is `who`.
    pub(crate) fn learn_short(&mut self, value: &str, label: &str, who: Who) {
        let at = match who {
            Who::Known(at, _) => at,
            Who::Unclear(part) => self.place_unclear(value, part, label),
            Who::New => return,
        };
        let cells = &mut self.contents.entries[at as usize].cells;
        if !cells.iter().any(|cell| cell == value) {
            cells.push(value.to_owned());
            self.changed = true;
        }
    }

    /// Takes all short forms out, with the labels of their values.
    pub(crate) fn take_cells(&mut self) -> Vec<(String, String)> {
        let mut all = Vec::new();
        for entry in &mut self.contents.entries {
            let label = pseudonym::clear(&entry.label).to_owned();
            let cells = std::mem::take(&mut entry.cells).into_iter();
            all.extend(cells.map(|cell| (cell, label.clone())));
        }
        self.changed |= !all.is_empty();
        all
    }

    /// Everybody in cells such as `Can Öz / Ece Su`, with the label, and whether a rule named it.
    /// Each is a value of its own, so that it is found alone.
    pub(crate) fn names_in_cells(&self) -> Vec<(String, String, bool)> {
        let mut found = Vec::new();
        for entry in self.contents.entries.iter().filter(|entry| !entry.unclear) {
            for value in std::iter::once(&entry.value).chain(&entry.also) {
                for name in alias::cell(value, &entry.label).names {
                    found.push((name.to_owned(), entry.label.clone(), entry.named));
                }
            }
        }
        found
    }

    /// The place of a value that has a spelling like `value`.
    pub(crate) fn known(&self, value: &str, label: &str) -> Option<u32> {
        let find = |value: &str| self.find(Kind::of(label), &value_key(value, label));
        find(value.trim()).or_else(|| find(&fold::unglued(value.trim())?))
    }

    /// A person and a company with the same name are two. Any other label only says where the value
    /// was found, so it is the same value.
    fn find(&self, kind: Kind, key: &str) -> Option<u32> {
        let [person, company, other] = *self.by_value.get(key)?;
        match kind {
            Kind::Person => person.or(other),
            Kind::Company => company.or(other),
            Kind::Other => other.or(person).or(company),
        }
    }

    /// Whether a value without a rule is both a person and a company, so that nobody can say which.
    pub(crate) fn is_shared(&self, value: &str, label: &str) -> bool {
        let is = |label: &str, kind: Kind| {
            let key = value_key(value.trim(), label);
            let known = self.by_value.get(&key);
            known.is_some_and(|known| known[kind as usize].is_some())
        };
        Kind::of(label) == Kind::Other
            && value.contains(char::is_alphabetic)
            && is(PERSON, Kind::Person)
            && is(COMPANY, Kind::Company)
            && !is(label, Kind::Other)
    }

    /// The place of a name that fits several values with `label`.
    pub(crate) fn place_unclear(&mut self, text: &str, part: Part, label: &str) -> u32 {
        let label = part.unclear(label);
        let key = unclear_key(text, &label);
        if let Some(at) = self.find(Kind::Other, &key) {
            return at;
        }
        self.add(text, &label, &key, true, Form::Unknown)
    }

    fn add(&mut self, value: &str, label: &str, key: &str, named: bool, form: Form) -> u32 {
        let digits = self.free_digits(label, key);
        self.labels.add(label);
        self.contents.entries.push(Entry {
            label: label.to_owned(),
            digits,
            value: value.to_owned(),
            spellings: Vec::new(),
            also: Vec::new(),
            cells: Vec::new(),
            first: Vec::new(),
            last: Vec::new(),
            short: Vec::new(),
            unclear: is_unclear(key),
            form,
            named,
        });
        self.changed = true;
        let at = self.contents.entries.len() - 1;
        self.index(at);
        at as u32
    }

    /// The pseudonym of the value at `at`, or of a part of it, when it is spelled like `text`. The
    /// flag tells that this is not the first spelling.
    pub(crate) fn pseudonym(&mut self, at: u32, part: Part, text: &str) -> (String, bool) {
        let entry = &mut self.contents.entries[at as usize];
        let spelling = if part == Part::Whole && entry.value == text {
            1
        } else {
            let known = self.by_spelling.entry((at, part, text.to_owned()));
            *known.or_insert_with(|| {
                self.changed = true;
                let spellings = entry.parts(part);
                spellings.push(text.to_owned());
                spellings.len() + usize::from(part == Part::Whole)
            })
        };
        let name = pseudonym::name(&part.label(&entry.label), &entry.digits, spelling);
        (name, spelling > 1)
    }

    /// Digits that no other value with this label has. At most half of the numbers of a length are
    /// used before the next length starts, so a free one is always near.
    fn free_digits(&self, label: &str, key: &str) -> String {
        let label = fold::loose(label);
        let family = pseudonym::family(&label);
        let used = self.per_label.get(family).copied().unwrap_or(0);
        let mut width = 3;
        while 10_u64.pow(width) < 2 * (used + 1) {
            width += 1;
        }
        let secret = hmac::Key::new(hmac::HMAC_SHA256, &self.contents.secret);
        let mut attempt = 0_u64;
        loop {
            let tag = hmac::sign(&secret, format!("{attempt}\0{label}\0{key}").as_bytes());
            let first = tag.as_ref()[..8].iter();
            let number = first.fold(0_u64, |number, byte| number << 8 | u64::from(*byte));
            let number = number % 10_u64.pow(width);
            let digits = format!("{number:0>width$}", width = width as usize);
            let name = (family.to_owned(), digits);
            if !self.taken.contains(&name) {
                return name.1;
            }
            attempt += 1;
        }
    }

    /// The real value behind a pseudonym.
    pub(crate) fn real(&self, found: &Found) -> Option<(&str, Form)> {
        let (at, part) = match self.by_name.get(&found.name) {
            Some(at) => (at, Part::Whole),
            None => {
                let (label, part) = Part::split(&found.name.0)?;
                let name = (label.to_owned(), found.name.1.clone());
                (self.by_name.get(&name)?, part)
            }
        };
        let entry = &self.contents.entries[*at as usize];
        let form = if part == Part::Whole {
            entry.form
        } else {
            Form::Text
        };
        Some((entry.spelled(part, found.spelling)?, form))
    }

    pub(crate) fn labels(&self) -> &Labels {
        &self.labels
    }

    pub(crate) fn factor(&self) -> Factor {
        Factor::from_stored(self.contents.factor).expect("it was checked when the vault was opened")
    }

    /// A search for the values in the vault, also those of earlier runs. `shown` are names of
    /// columns and sheets that the rules name now. They do not count as long as nothing said that
    /// they are more than a name.
    pub(crate) fn finder(&self, shown: &HashSet<String>) -> Finder {
        let mut finder = Finder::default();
        for (at, entry, care) in self.cared_for(shown) {
            if care == Care::Hide {
                entry.add_to(&mut finder, at);
            }
        }
        finder
    }

    /// The last check of a copy, for the same values and for those that are only counted.
    pub(crate) fn search(&self, shown: &HashSet<String>) -> Search {
        let values = self.cared_for(shown);
        Search::new(values.flat_map(|(_, entry, care)| {
            let own = std::iter::once(&entry.value).chain(&entry.also);
            let own = own.filter(|_| !entry.unclear);
            let own = own.map(move |value| (&**value, &*entry.label, care));
            // Without a label they have no other forms.
            own.chain(entry.cells.iter().map(move |cell| (&**cell, "", care)))
        }))
    }

    fn cared_for<'a>(
        &'a self,
        shown: &'a HashSet<String>,
    ) -> impl Iterator<Item = (u32, &'a Entry, Care)> {
        let entries = self.contents.entries.iter().zip(0..);
        let entries = entries.filter(|(entry, at)| {
            !(entry.unclear && entry.cells.is_empty()) && !self.joined.contains(at)
        });
        entries.filter_map(|(entry, at)| {
            if entry.named {
                return Some((at, entry, Care::Hide));
            }
            let is_shown = shown.contains(&fold::same_value_key(&entry.value));
            let care = if is_distinct(&entry.value) {
                Care::Hide
            } else {
                Care::Count
            };
            (!is_shown).then_some((at, entry, care))
        })
    }

    /// Whether the key is in `text`.
    pub(crate) fn has_key_in(&self, text: &str) -> bool {
        let key = self.key.to_hex();
        let mut windows = text.as_bytes().windows(key.len());
        windows.any(|part| part.eq_ignore_ascii_case(key.as_bytes()))
    }

    pub(crate) fn key_file(&self) -> Option<&Path> {
        self.key_file.as_deref()
    }

    pub fn status(&self) -> Status {
        let mut kinds = BTreeMap::new();
        let mut finder = Finder::default();
        let mut too_short = 0;
        for entry in &self.contents.entries {
            *kinds.entry(entry.label.clone()).or_default() += 1;
            if entry.named && !entry.unclear && !finder.add(&entry.value, &entry.label, 0) {
                too_short += 1;
            }
        }
        Status { kinds, too_short }
    }
}

/// What the spellings of a value with this label share. A phone number, an IBAN and an identity
/// number are the same however their digits are grouped.
fn value_key(value: &str, label: &str) -> String {
    if ![PHONE, IBAN, TCKN].contains(&label) {
        return alias::identity_key(value, label);
    }
    let signs = fold::loose(value).replace(|c: char| !c.is_alphanumeric(), "");
    let number = signs.trim_start_matches('0');
    match number.strip_prefix("90") {
        Some(turkish) if label == PHONE && turkish.len() == 10 => turkish.to_owned(),
        _ => number.to_owned(),
    }
}

/// No value has a key like this one.
fn unclear_key(text: &str, label: &str) -> String {
    format!("\0{label}\0{}", fold::identity_key(text))
}

fn is_unclear(key: &str) -> bool {
    key.starts_with('\0')
}

/// Whether a value that nothing named is worth a search. A single word such as "Evet" would make
/// every text unreadable.
fn is_distinct(value: &str) -> bool {
    let is_number = value.bytes().all(|byte| byte.is_ascii_digit());
    fold::words(value).len() > 1 || is_number && value.len() >= 5
}

fn cipher(key: &Key) -> Result<LessSafeKey> {
    let key = UnboundKey::new(&AES_256_GCM, key.bytes()).map_err(|_| Error::VaultClosed)?;
    Ok(LessSafeKey::new(key))
}

/// The lock is a file of its own, because the vault itself is replaced on every save.
fn lock(vault: &Path) -> Result<File> {
    let mut name = vault.file_name().unwrap_or_default().to_owned();
    name.push(".lock");
    let file = files::private_file()
        .create(true)
        .truncate(false)
        .open(vault.with_file_name(name))?;
    file.lock()?;
    Ok(file)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::whose::Near;

    /// The first version kept `Dr. Selin Aksoy` and `Selin Aksoy` as two values.
    #[test]
    fn a_spelling_that_an_old_vault_has_as_a_value_is_still_searched() {
        let entry = |value: &str, digits: &str| Entry {
            label: "Kişi".to_owned(),
            digits: digits.to_owned(),
            value: value.to_owned(),
            spellings: Vec::new(),
            also: Vec::new(),
            cells: Vec::new(),
            first: Vec::new(),
            last: Vec::new(),
            short: Vec::new(),
            unclear: false,
            form: Form::Unknown,
            named: true,
        };
        let contents = Contents {
            secret: [7; 32],
            factor: Factor::from_random(7).stored(),
            entries: vec![
                entry("Dr. Selin Aksoy", "001"),
                entry("Selin Aksoy", "002"),
                entry("KARATAŞ, Elif", "003"),
                entry("Elif Karataş", "004"),
            ],
        };
        let key = Key::from_hex(&"0f".repeat(32)).unwrap();
        let vault = Vault::new(Path::new("none"), [0; ID_BYTES], key, contents, None);
        let finder = vault.finder(&HashSet::new());
        for (text, at) in [("xSelin Aksoyx", 0), ("xElif Karataşx", 2)] {
            let spans = finder.find(text, &Near::default());
            let who: Vec<_> = spans.iter().map(|span| span.who).collect();
            assert_eq!(who, [crate::detect::Who::Known(at, Part::Whole)], "{text}");
        }
    }
}
