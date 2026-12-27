//! The zip file around a workbook.

use std::io::{Cursor, Read as _, Write as _};
use std::sync::LazyLock;

use regex::Regex;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipArchive, ZipWriter};

use super::xml::Xml;
use crate::turn::Refusal;

pub struct Part {
    pub name: String,
    pub content: Content,
}

pub enum Content {
    /// The byte order mark is apart.
    Xml {
        mark: bool,
        text: String,
    },
    Other(Vec<u8>),
}

impl Part {
    pub fn text(&self) -> Option<&str> {
        match &self.content {
            Content::Xml { text, .. } => Some(text),
            Content::Other(_) => None,
        }
    }
}

/// The parts whose content this program knows. A name of its own in a part of another program
/// would be copied unseen, so every other part refuses the workbook.
static KNOWN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?x)^(?:
            \[Content_Types\]\.xml
            | (?:_rels|xl/(?:[A-Za-z]+/)?_rels)/[A-Za-z]*[0-9]*(?:\.[a-z]+)?\.rels
            | docProps/(?:core|app|custom)\.xml
            | xl/(?:workbook|sharedStrings|styles|calcChain|metadata)\.xml
            | xl/worksheets/sheet[0-9]+\.xml
            | xl/theme/theme[0-9]+\.xml
            | xl/(?:comments/)?comments?[0-9]+\.xml
            | xl/threadedComments/threadedComment[0-9]+\.xml
            | xl/persons/person[0-9]*\.xml
            | xl/tables/table[0-9]+\.xml
            | xl/drawings/drawing[0-9]+\.xml
            | xl/drawings/(?:vmlDrawing|commentsDrawing)[0-9]+\.vml
            | xl/charts/(?:chart|style|colors)[0-9]+\.xml
            | xl/pivotCache/pivotCache(?:Definition|Records)[0-9]+\.xml
            | xl/pivotTables/pivotTable[0-9]+\.xml
        )$",
    )
    .expect("the pattern is constant")
});

/// Parts that only say how to print or preview. A printer has a name and a preview shows cells.
static DROPPED: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(?:xl/printerSettings/[^/]+\.bin|docProps/thumbnail\.[a-z]+)$")
        .expect("the pattern is constant")
});

pub fn is_dropped(name: &str) -> bool {
    DROPPED.is_match(name)
}

/// Why a workbook with this part is refused, if it is.
pub fn refuses(name: &str) -> Option<Refusal> {
    if KNOWN.is_match(name) || is_dropped(name) {
        return None;
    }
    let has = |part: &str| name.starts_with(part);
    let what = if has("xl/media/") {
        "it has pictures, which can show names"
    } else if has("xl/externalLinks/") {
        "it has links to other workbooks, which keep a copy of their cells"
    } else if has("xl/vbaProject") {
        "it has macros"
    } else if has("xl/embeddings/") {
        "it has other files in it"
    } else if has("xl/connections") || has("xl/queryTables/") || has("xl/model/") {
        "it has a connection to a database"
    } else if has("xl/slicer") || has("xl/timeline") {
        "it has slicers, which keep a copy of the values"
    } else {
        "it has a part that dingo-mask does not know"
    };
    Some(Refusal::new(what))
}

/// More than any table that a program could open.
const LARGEST: u64 = 1 << 30;

pub fn read(bytes: &[u8]) -> Result<Vec<Part>, Refusal> {
    let broken = || Refusal::new("it is not a workbook that can be read");
    if bytes.starts_with(&[0xd0, 0xcf, 0x11, 0xe0]) {
        return Err(Refusal::new("it has a password, or it is an old .xls file"));
    }
    let mut archive = ZipArchive::new(Cursor::new(bytes)).map_err(|_| broken())?;
    if archive.has_duplicate_names() {
        return Err(broken());
    }
    let mut parts = Vec::new();
    let mut left = LARGEST;
    for index in 0..archive.len() {
        let file = archive.by_index(index).map_err(|_| broken())?;
        if file.is_dir() {
            continue;
        }
        let name = file.name().map_err(|_| broken())?.to_string();
        let mut content = Vec::new();
        file.take(left + 1)
            .read_to_end(&mut content)
            .map_err(|_| broken())?;
        left = left
            .checked_sub(content.len() as u64)
            .ok_or(Refusal::new("it is too large"))?;
        let is_xml = [".xml", ".rels", ".vml"]
            .iter()
            .any(|end| name.ends_with(end));
        let content = if is_xml {
            let text = String::from_utf8(content)
                .map_err(|_| Refusal::new("a part of it is not saved as UTF-8"))?;
            match text.strip_prefix('\u{feff}') {
                Some(rest) => Content::Xml {
                    mark: true,
                    text: rest.to_owned(),
                },
                None => Content::Xml { mark: false, text },
            }
        } else {
            Content::Other(content)
        };
        parts.push(Part { name, content });
    }
    Ok(parts)
}

/// Packs the parts anew. Nothing else of the old zip file is taken over: its comments and extra
/// fields can hold names too.
pub fn write(parts: &[Part]) -> Result<Vec<u8>, Refusal> {
    let failed = |_| Refusal::new("the new workbook could not be packed");
    let mut archive = ZipWriter::new(Cursor::new(Vec::new()));
    let options = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
    for part in parts {
        archive.start_file(&part.name, options).map_err(failed)?;
        let written = match &part.content {
            Content::Xml { mark, text } => {
                let mark = if *mark { "\u{feff}" } else { "" };
                archive
                    .write_all(mark.as_bytes())
                    .and_then(|()| archive.write_all(text.as_bytes()))
            }
            Content::Other(bytes) => archive.write_all(bytes),
        };
        written.map_err(|err| failed(err.into()))?;
    }
    Ok(archive.finish().map_err(failed)?.into_inner())
}

pub struct Relation {
    pub id: String,
    /// The name of the part, or nothing for a target outside the workbook.
    pub part: Option<String>,
}

/// The name of the part that holds the relations of `part`.
pub fn relations_name(part: &str) -> String {
    let (folder, name) = part.rsplit_once('/').unwrap_or(("", part));
    let slash = if folder.is_empty() { "" } else { "/" };
    format!("{folder}{slash}_rels/{name}.rels")
}

pub fn relations(parts: &[Part], part: &str) -> Result<Vec<Relation>, Refusal> {
    let name = relations_name(part);
    let Some(text) = parts
        .iter()
        .find(|part| part.name == name)
        .and_then(Part::text)
    else {
        return Ok(Vec::new());
    };
    let xml = Xml::parse(text)?;
    let folder = part.rsplit_once('/').map_or("", |(folder, _)| folder);
    let relation = |at| {
        let attr = |name| Ok(xml.attr(at, name)?.unwrap_or_default().into_owned());
        let outside = attr("TargetMode")? == "External";
        let target = attr("Target")?;
        Ok(Relation {
            id: attr("Id")?,
            part: (!outside).then(|| join(folder, &target)),
        })
    };
    xml.all("Relationship").map(relation).collect()
}

fn join(folder: &str, target: &str) -> String {
    if let Some(whole) = target.strip_prefix('/') {
        return whole.to_owned();
    }
    let mut path: Vec<&str> = folder.split('/').filter(|part| !part.is_empty()).collect();
    for part in target.split('/') {
        match part {
            ".." => drop(path.pop()),
            "." => {}
            part => path.push(part),
        }
    }
    path.join("/")
}
