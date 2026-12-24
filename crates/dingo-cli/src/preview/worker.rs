//! The process that reads one document and prints it as JSON. It may crash; its parent copes.
use std::path::Path;

use calamine::{Data, Dimensions, Range, Reader, Sheets};
use office_oxide::ir_render::{HtmlOptions, ImageEmbed};
use serde_json::{json, Value};

use super::numfmt;

const ROWS: usize = 400;
const COLUMNS: usize = 100;
/// The rows and columns in which cells with only a color are looked for.
const PAINTED: (u32, u32) = (10_000, 400);
const PDF_WIDTH: f32 = 1400.0;

type Result<T> = std::result::Result<T, String>;

/// How this process ends when a document needs more memory than it may have.
pub const OUT_OF_MEMORY: i32 = 77;

/// Ends this process when it holds more than `limit` bytes. A small file can unpack to
/// gigabytes, and macOS does not keep a process below a limit.
pub fn limit_memory(limit: u64) {
    std::thread::spawn(move || {
        let (Ok(me), Ok(mut system)) = (sysinfo::get_current_pid(), sysinfo::System::new()) else {
            return;
        };
        loop {
            system.refresh_processes_specifics(
                sysinfo::ProcessesToUpdate::Some(&[me]),
                true,
                sysinfo::ProcessRefreshKind::nothing().with_memory(),
            );
            if system.process(me).is_some_and(|p| p.memory() > limit) {
                std::process::exit(OUT_OF_MEMORY);
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    });
}

pub fn run(format: &str, path: &Path, part: usize, from: usize) -> Result<Value> {
    match format {
        "office" => office(path),
        "sheet" => workbook(path, part, from),
        "csv" => csv(path, from),
        "pdf" => pdf(path, part),
        "mermaid" => mermaid(path),
        _ => Err(format!("unknown format {format}")),
    }
}

fn read(path: &Path) -> Result<Vec<u8>> {
    std::fs::read(path).map_err(|e| e.to_string())
}

fn office(path: &Path) -> Result<Value> {
    let document = office_oxide::Document::open(path).map_err(|e| e.to_string())?;
    let html = document.to_html_with(HtmlOptions {
        image_embed: ImageEmbed::Base64,
    });
    Ok(json!({ "html": html }))
}

fn mermaid(path: &Path) -> Result<Value> {
    let source = String::from_utf8_lossy(&read(path)?).into_owned();
    let svg = mermaid_rs_renderer::render(&source).map_err(|e| e.to_string())?;
    Ok(json!({ "svg": svg, "text": source }))
}

fn pdf(path: &Path, part: usize) -> Result<Value> {
    use base64::Engine;
    let pdf = hayro::hayro_syntax::Pdf::new(read(path)?).map_err(|e| format!("{e:?}"))?;
    let pages = pdf.pages();
    let page = pages.get(part).ok_or("This page does not exist.")?;
    let (width, height) = page.render_dimensions();
    let scale = (PDF_WIDTH / width.max(1.0))
        .min(8000.0 / height.max(1.0))
        .min(4.0);
    let mut drawn = hayro::render_pdf(
        &pdf,
        scale,
        Default::default(),
        &Default::default(),
        Some(part..=part),
    )
    .ok_or("This page cannot be drawn.")?;
    let png = drawn
        .pop()
        .ok_or("This page cannot be drawn.")?
        .into_png()
        .map_err(|e| e.to_string())?;
    Ok(json!({ "parts": pages.len(), "part": part,
               "png": base64::engine::general_purpose::STANDARD.encode(png) }))
}

/// What a sheet adds to the bare values. Only some formats carry it.
#[derive(Default)]
struct Extras {
    formulas: Range<String>,
    merged: Vec<Dimensions>,
    styles: Option<calamine::StyleRange>,
}

fn workbook(path: &Path, part: usize, from: usize) -> Result<Value> {
    let mut book = calamine::open_workbook_auto(path).map_err(|e| e.to_string())?;
    let names = book.sheet_names().to_owned();
    let name = names.get(part).ok_or("This sheet does not exist.")?;
    let values = book.worksheet_range(name).map_err(|e| e.to_string())?;
    let mut extras = Extras {
        formulas: book.worksheet_formula(name).unwrap_or_default(),
        ..Default::default()
    };
    match &mut book {
        Sheets::Xlsx(x) => {
            extras.merged = x.merge_cells_by_sheet_name(name).unwrap_or_default();
            extras.styles = x.worksheet_style(name).ok();
        }
        Sheets::Xls(x) => extras.merged = x.merge_cells_by_sheet_name(name).unwrap_or_default(),
        _ => {}
    }
    let mut out = grid(&values, &extras, from);
    out["parts"] = json!(names);
    out["part"] = json!(part);
    Ok(out)
}

fn grid(values: &Range<Data>, extras: &Extras, from: usize) -> Value {
    let end = |r: Option<(u32, u32)>| r.map_or((0, 0), |(r, c)| (r as usize + 1, c as usize + 1));
    let (a, b) = (end(values.end()), end(extras.formulas.end()));
    let c = extras.styles.as_ref().map_or((0, 0), painted);
    let (height, width) = (a.0.max(b.0).max(c.0), a.1.max(b.1).max(c.1));
    let rows: Vec<Value> = (from..height.min(from.saturating_add(ROWS)))
        .map(|row| {
            (0..width.min(COLUMNS))
                .map(|column| cell(values, extras, (row as u32, column as u32)))
                .collect()
        })
        .collect();
    let merged: Vec<_> = extras
        .merged
        .iter()
        .map(|d| [d.start.0, d.start.1, d.end.0, d.end.1])
        .filter(|m| (m[0] as usize) >= from && (m[0] as usize) < from.saturating_add(ROWS))
        .collect();
    json!({"rows": rows, "from": from, "height": height, "width": width,
           "shown_width": width.min(COLUMNS), "merged": merged})
}

/// The rows and columns up to the last cell with a color. A sheet can be a drawing or a plan
/// without a single value. White does not count: many people paint a whole sheet white.
fn painted(styles: &calamine::StyleRange) -> (usize, usize) {
    let Some((rows, columns)) = styles.end() else {
        return (0, 0);
    };
    let mut end = (0, 0);
    for row in 0..(rows + 1).min(PAINTED.0) {
        for column in 0..(columns + 1).min(PAINTED.1) {
            let color = styles.get((row, column)).and_then(fill);
            if color.is_some_and(|c| c != "#ffffff") {
                end = (row as usize + 1, end.1.max(column as usize + 1));
            }
        }
    }
    end
}

fn fill(style: &calamine::Style) -> Option<String> {
    let color = style.fill.as_ref()?.foreground_color?;
    Some(format!(
        "#{:02x}{:02x}{:02x}",
        color.red, color.green, color.blue
    ))
}

/// `null` for an empty cell, else the text (`t`) and only the traits that apply: number `n`,
/// formula `f`, bold `b`, fill `bg`.
fn cell(values: &Range<Data>, extras: &Extras, at: (u32, u32)) -> Value {
    let style = extras.styles.as_ref().and_then(|s| s.get(at));
    let code = style
        .and_then(|s| s.number_format.as_ref())
        .map_or("", |f| f.format_code.as_str());
    let formula = extras.formulas.get_value(at).filter(|f| !f.is_empty());
    let (text, number) = match values.get_value(at).unwrap_or(&Data::Empty) {
        // A formula nobody has calculated yet has no value to show.
        Data::Empty => (formula.map(|f| format!("={f}")).unwrap_or_default(), false),
        Data::Float(v) => (numfmt::number(*v, code), true),
        Data::Int(v) => (numfmt::number(*v as f64, code), true),
        Data::Bool(v) => (if *v { "TRUE" } else { "FALSE" }.to_owned(), false),
        Data::DateTime(v) if v.is_datetime() => {
            let (y, mo, d, h, mi, s, _) = v.to_ymd_hms_milli();
            (numfmt::date((y, mo, d, h, mi, s), code), true)
        }
        other => (other.to_string(), false),
    };
    let fill = style.and_then(fill);
    let bold = style
        .and_then(|s| s.font.as_ref())
        .is_some_and(|f| f.is_bold());
    if text.is_empty() && fill.is_none() {
        return Value::Null;
    }
    let mut out = json!({ "t": text });
    if number {
        out["n"] = json!(true);
    }
    if let Some(f) = formula {
        out["f"] = json!(f);
    }
    if bold {
        out["b"] = json!(true);
    }
    if let Some(fill) = fill {
        out["bg"] = json!(fill);
    }
    out
}

fn csv(path: &Path, from: usize) -> Result<Value> {
    let bytes = read(path)?;
    let text = String::from_utf8_lossy(&bytes);
    let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
    let records = records(text, separator(text));
    let width = records.iter().map(Vec::len).max().unwrap_or(0);
    let rows: Vec<Value> = records
        .iter()
        .skip(from)
        .take(ROWS)
        .map(|r| {
            (0..width.min(COLUMNS))
                .map(|c| match r.get(c).filter(|t| !t.is_empty()) {
                    Some(t) => json!({ "t": t }),
                    None => Value::Null,
                })
                .collect()
        })
        .collect();
    Ok(
        json!({"rows": rows, "from": from, "height": records.len(), "width": width,
              "shown_width": width.min(COLUMNS), "merged": []}),
    )
}

/// The mark that splits the first line into the most fields. Excel in Turkish writes `;`.
fn separator(text: &str) -> char {
    let first = text.lines().next().unwrap_or_default();
    [',', ';', '\t', '|']
        .into_iter()
        .rev()
        .max_by_key(|c| first.matches(*c).count())
        .unwrap_or(',')
}

fn records(text: &str, separator: char) -> Vec<Vec<String>> {
    let (mut all, mut record, mut field) = (Vec::new(), Vec::new(), String::new());
    let mut quoted = false;
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '"' if quoted && chars.peek() == Some(&'"') => field.extend(chars.next()),
            '"' if quoted => quoted = false,
            '"' if field.is_empty() => quoted = true,
            c if c == separator && !quoted => record.push(std::mem::take(&mut field)),
            '\r' if !quoted && chars.peek() == Some(&'\n') => {}
            '\n' if !quoted => {
                record.push(std::mem::take(&mut field));
                all.push(std::mem::take(&mut record));
            }
            c => field.push(c),
        }
    }
    if !field.is_empty() || !record.is_empty() {
        record.push(field);
        all.push(record);
    }
    all
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn csv_keeps_quoted_separators_and_line_breaks() {
        let text = "Ürün;Not;Tutar\r\n\"Vida; M4\";\"iki\nsatır \"\"tırnak\"\"\";12,5\n";
        assert_eq!(separator(text), ';');
        let rows = records(text, ';');
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[1], ["Vida; M4", "iki\nsatır \"tırnak\"", "12,5"]);
    }
}
