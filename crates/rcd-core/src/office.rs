//! Office documents on the host, without Office or Python installed.
//!
//! - Workbooks (`xlsx_read`, `xlsx_write`): through `umya-spreadsheet`, as goose's computer
//!   controller does (Apache-2.0). Every cell is shown with its address, so an edit names
//!   exactly what it changes (dsh-cowork's "stable addresses"), and reads are bounded with an
//!   explicit note when cut ("no silent truncation").
//! - Word (`docx_write`, and `read` of a .docx): goose rebuilds the whole document to replace
//!   text, which drops tables, images and formatting. Here `word/document.xml` is edited in
//!   place and every other part of the package is copied byte for byte.
//! - PDF (`read` of a .pdf): text per page, through `pdf-extract`.

use std::collections::BTreeMap;
use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};

use anyhow::{anyhow, bail, Context as _, Result};
use serde_json::Value;
use umya_spreadsheet::helper::coordinate::{index_from_coordinate, string_from_column_index};
use umya_spreadsheet::{Cell, Workbook, Worksheet};

use crate::protocol::DocxMode;

/// What one `xlsx_read` shows at most: enough for a real table, small enough to stay cheap.
const MAX_CELLS: usize = 1500;
const DEFAULT_ROWS: u32 = 60;
const MAX_VALUE_CHARS: usize = 200;
const MAX_FOUND: usize = 200;
const MAX_WRITE_CELLS: usize = 10_000;

/// The text `read` shows for an Office file, or `None` when `path` is not one.
pub fn text_of(path: &Path) -> Option<Result<String>> {
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    Some(match ext.as_str() {
        "xlsx" | "xlsm" => xlsx_read(path, None, None, None),
        "docx" => docx_text(path),
        "pdf" => pdf_text(path),
        _ => return None,
    })
}

// ---------------------------------------------------------------------------------------------
// Workbooks

fn open_workbook(path: &Path) -> Result<Workbook> {
    umya_spreadsheet::reader::xlsx::read(path).map_err(|e| anyhow!("cannot open {} as a workbook: {e}", path.display()))
}

fn dimension(ws: &Worksheet) -> Option<String> {
    let (cols, rows) = ws.highest_column_and_row();
    (cols > 0 && rows > 0).then(|| format!("A1:{}{rows}", string_from_column_index(cols)))
}

fn pick_sheet<'a>(book: &'a Workbook, name: Option<&str>) -> Result<&'a Worksheet> {
    let sheets = book.sheet_collection();
    let found = match name {
        Some(n) => sheets
            .iter()
            .find(|s| s.name() == n)
            .or_else(|| sheets.iter().find(|s| s.name().eq_ignore_ascii_case(n))),
        None => sheets.first(),
    };
    found.ok_or_else(|| {
        let names: Vec<&str> = sheets.iter().map(|s| s.name()).collect();
        anyhow!(
            "no sheet named \"{}\"; the sheets are: {}",
            name.unwrap_or_default(),
            names.join(", ")
        )
    })
}

/// `B2: 31`, or `C2: =B2*2 → 62` for a formula and its last calculated value.
fn show_cell(cell: &Cell) -> Option<String> {
    let address = cell.coordinate().to_string();
    let value = one_line(&cell.value());
    if cell.is_formula() {
        let result = if value.is_empty() {
            "(not calculated yet)".to_string()
        } else {
            value
        };
        Some(format!("{address}: ={} → {result}", cell.formula()))
    } else if value.is_empty() {
        None
    } else {
        Some(format!("{address}: {value}"))
    }
}

fn one_line(s: &str) -> String {
    let s = s.replace('\r', "").replace('\n', "\\n");
    if s.chars().count() > MAX_VALUE_CHARS {
        format!("{}…", s.chars().take(MAX_VALUE_CHARS).collect::<String>())
    } else {
        s
    }
}

/// `A1:F40`, `B2`, `A:C` (whole columns) as (col1, row1, col2, row2), 1-based.
fn parse_range(range: &str, last_row: u32) -> Result<(u32, u32, u32, u32)> {
    let range = range.trim().to_ascii_uppercase().replace('$', "");
    let (a, b) = range.split_once(':').unwrap_or((&range, &range));
    let corner = |s: &str, end: bool| -> Result<(u32, u32)> {
        let letters: String = s.chars().take_while(char::is_ascii_alphabetic).collect();
        let digits = &s[letters.len()..];
        if letters.is_empty() || letters.len() > 3 || !digits.chars().all(|c| c.is_ascii_digit()) {
            bail!("invalid range \"{range}\"; use A1 notation such as A1:F40");
        }
        let col = index_from_coordinate(format!("{letters}1")).0.unwrap_or(1);
        let row = match digits {
            "" if end => last_row.max(1),
            "" => 1,
            d => d.parse().context("row number")?,
        };
        Ok((col, row))
    };
    let (c1, r1) = corner(a, false)?;
    let (c2, r2) = corner(b, true)?;
    Ok((c1.min(c2), r1.min(r2), c1.max(c2), r1.max(r2)))
}

pub fn xlsx_read(path: &Path, sheet: Option<&str>, range: Option<&str>, query: Option<&str>) -> Result<String> {
    let book = open_workbook(path)?;
    let mut out = format!("{}\nSheets:", path.display());
    for ws in book.sheet_collection() {
        out.push_str(&format!("\n- {} ({})", ws.name(), dimension(ws).unwrap_or_else(|| "empty".into())));
    }
    out.push_str("\n\n");

    if let Some(q) = query.filter(|q| !q.is_empty()) {
        let wanted = q.to_lowercase();
        let sheets: Vec<&Worksheet> = match sheet {
            Some(_) => vec![pick_sheet(&book, sheet)?],
            None => book.sheet_collection().iter().collect(),
        };
        let mut found = Vec::new();
        for ws in sheets {
            let mut cells: Vec<&Cell> = ws
                .cells()
                .into_iter()
                .filter(|c| c.value().to_lowercase().contains(&wanted) || (c.is_formula() && c.formula().to_lowercase().contains(&wanted)))
                .collect();
            cells.sort_by_key(|c| (c.coordinate().row_num(), c.coordinate().col_num()));
            found.extend(cells.into_iter().filter_map(|c| show_cell(c).map(|s| format!("{}!{s}", ws.name()))));
        }
        if found.is_empty() {
            out.push_str(&format!("No cell contains \"{q}\".\n"));
        } else {
            let total = found.len();
            for line in found.iter().take(MAX_FOUND) {
                out.push_str(line);
                out.push('\n');
            }
            if total > MAX_FOUND {
                out.push_str(&format!("({MAX_FOUND} of {total} matches shown; search for something narrower)\n"));
            }
        }
        return Ok(out);
    }

    let ws = pick_sheet(&book, sheet)?;
    let (last_col, last_row) = ws.highest_column_and_row();
    if last_col == 0 || last_row == 0 {
        out.push_str(&format!("Sheet \"{}\" is empty.\n", ws.name()));
        return Ok(out);
    }
    let (c1, r1, c2, r2) = match range {
        Some(r) => parse_range(r, last_row)?,
        None => (1, 1, last_col, last_row.min(DEFAULT_ROWS)),
    };
    out.push_str(&format!("Sheet \"{}\", one line per row:\n", ws.name()));
    let mut shown = 0usize;
    let mut cut_at = None;
    'rows: for row in r1..=r2 {
        let mut parts = Vec::new();
        for col in c1..=c2 {
            if let Some(text) = ws.cell((col, row)).and_then(show_cell) {
                if shown == MAX_CELLS {
                    cut_at = Some(row);
                    break 'rows;
                }
                parts.push(text);
                shown += 1;
            }
        }
        if !parts.is_empty() {
            out.push_str(&parts.join(" | "));
            out.push('\n');
        }
    }
    let (from, to) = (string_from_column_index(c1), string_from_column_index(c2));
    match cut_at {
        Some(row) => out.push_str(&format!(
            "\n(Stopped at {MAX_CELLS} cells, in row {row}. Continue with range {from}{row}:{to}{r2}.)\n"
        )),
        None if range.is_none() && last_row > r2 => out.push_str(&format!(
            "\n(Rows {r1}-{r2} of {last_row}. Continue with range A{}:{to}{last_row}, or search with query.)\n",
            r2 + 1
        )),
        None if shown == 0 => out.push_str("(No values in this range.)\n"),
        None => {}
    }
    Ok(out)
}

/// Sets `cells` and saves, keeping everything else in the workbook.
pub fn xlsx_write(path: &Path, sheet: Option<&str>, cells: &BTreeMap<String, Value>) -> Result<String> {
    if cells.is_empty() {
        bail!("no cells given");
    }
    if cells.len() > MAX_WRITE_CELLS {
        bail!("at most {MAX_WRITE_CELLS} cells per call");
    }
    let created = !path.exists();
    let mut book = if created {
        let mut book = umya_spreadsheet::new_file_empty_worksheet();
        book.new_sheet(sheet.unwrap_or("Planilha1")).map_err(|e| anyhow!("{e}"))?;
        book
    } else {
        open_workbook(path)?
    };
    let mut new_sheet = false;
    let index = match sheet {
        None => 0,
        Some(name) => match book
            .sheet_collection()
            .iter()
            .position(|s| s.name() == name || s.name().eq_ignore_ascii_case(name))
        {
            Some(i) => i,
            None => {
                book.new_sheet(name).map_err(|e| anyhow!("{e}"))?;
                new_sheet = true;
                book.sheet_collection().len() - 1
            }
        },
    };
    let ws = book.sheet_mut(index).map_err(|e| anyhow!("{e}"))?;
    let name = ws.name().to_string();
    let mut formulas = 0;
    for (address, value) in cells {
        let address = address.trim().to_ascii_uppercase().replace('$', "");
        let valid = {
            let letters = address.chars().take_while(char::is_ascii_alphabetic).count();
            (1..=3).contains(&letters)
                && address.len() > letters
                && address[letters..].chars().all(|c| c.is_ascii_digit())
                && !address[letters..].starts_with('0')
        };
        if !valid {
            bail!("\"{address}\" is not a cell address such as B2; nothing was saved");
        }
        match value {
            Value::Null => {
                ws.remove_cell(address.as_str());
            }
            Value::Bool(b) => {
                ws.cell_mut(address.as_str()).set_value_bool(*b);
            }
            Value::Number(n) => {
                let n = n.as_f64().ok_or_else(|| anyhow!("{address}: number out of range"))?;
                ws.cell_mut(address.as_str()).set_value_number(n);
            }
            Value::String(s) if s.starts_with('=') && s.len() > 1 => {
                ws.cell_mut(address.as_str()).set_formula(&s[1..]);
                formulas += 1;
            }
            Value::String(s) => {
                ws.cell_mut(address.as_str()).set_value_string(s.as_str());
            }
            _ => bail!("{address}: a value must be text, a number, true/false, a formula (\"=...\") or null; nothing was saved"),
        }
    }
    save_replacing(path, |tmp| {
        umya_spreadsheet::writer::xlsx::write(&book, tmp).map_err(|e| anyhow!("{e}"))
    })?;
    let mut out = format!("Saved {} cell(s) in sheet \"{name}\" of {}", cells.len(), path.display());
    if created {
        out.push_str(" (new file)");
    } else if new_sheet {
        out.push_str(" (new sheet)");
    }
    out.push('.');
    if formulas > 0 {
        out.push_str(
            " Formulas are calculated when the file is opened in Excel or LibreOffice; until then xlsx_read shows them as not calculated.",
        );
    }
    Ok(out)
}

/// Writes next to `path` and renames over it, so a failed save never leaves half a file. On
/// Windows the rename fails while Excel has the file open, which is reported as such.
fn save_replacing(path: &Path, write: impl FnOnce(&Path) -> Result<()>) -> Result<()> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
    }
    let name = path.file_name().ok_or_else(|| anyhow!("{} is not a file path", path.display()))?;
    let tmp: PathBuf = path.with_file_name(format!(".{}.rcd-tmp", name.to_string_lossy()));
    let result = write(&tmp).and_then(|()| {
        std::fs::rename(&tmp, path).map_err(|e| {
            anyhow!(
                "cannot replace {} ({e}); if it is open in another program, close it and try again",
                path.display()
            )
        })
    });
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

// ---------------------------------------------------------------------------------------------
// PDF

pub fn pdf_text(path: &Path) -> Result<String> {
    let pages = pdf_extract::extract_text_by_pages(path).map_err(|e| anyhow!("cannot read the text of {}: {e}", path.display()))?;
    let mut out = String::new();
    for (i, page) in pages.iter().enumerate() {
        out.push_str(&format!("--- page {} ---\n", i + 1));
        // pdf-extract leaves runs of blank lines where the layout had space.
        let mut blank = 0;
        for line in page.lines().map(str::trim_end) {
            blank = if line.is_empty() { blank + 1 } else { 0 };
            if blank < 2 {
                out.push_str(line);
                out.push('\n');
            }
        }
    }
    if out.lines().all(|l| l.trim().is_empty() || l.starts_with("--- page")) {
        out.push_str("(No text found: this PDF is probably scanned images. Open it on screen to read it.)\n");
    }
    Ok(out)
}

// ---------------------------------------------------------------------------------------------
// Word: a small scanner over `word/document.xml` that keeps byte positions, so edits splice
// into the original XML.

const DOCUMENT: &str = "word/document.xml";

#[derive(Debug, Clone, Copy, PartialEq)]
enum TagKind {
    Start,
    End,
    Empty,
}

#[derive(Debug)]
enum Token<'a> {
    Tag {
        name: &'a str,
        kind: TagKind,
        raw: &'a str,
        start: usize,
        end: usize,
    },
    Text {
        start: usize,
        end: usize,
    },
}

fn tokens(xml: &str) -> Vec<Token<'_>> {
    let mut out = Vec::new();
    let mut i = 0;
    let bytes = xml.as_bytes();
    while i < bytes.len() {
        if bytes[i] == b'<' {
            let Some(close) = xml[i..].find('>') else { break };
            let end = i + close + 1;
            let raw = &xml[i..end];
            let inner = raw.trim_start_matches('<').trim_end_matches('>');
            if inner.starts_with('?') || inner.starts_with('!') {
                i = end;
                continue;
            }
            let (kind, inner) = if let Some(rest) = inner.strip_prefix('/') {
                (TagKind::End, rest)
            } else if let Some(rest) = inner.strip_suffix('/') {
                (TagKind::Empty, rest)
            } else {
                (TagKind::Start, inner)
            };
            let name = inner.split(|c: char| c.is_whitespace()).next().unwrap_or("");
            out.push(Token::Tag {
                name,
                kind,
                raw,
                start: i,
                end,
            });
            i = end;
        } else {
            let end = xml[i..].find('<').map_or(xml.len(), |n| i + n);
            out.push(Token::Text { start: i, end });
            i = end;
        }
    }
    out
}

fn attribute<'a>(raw: &'a str, name: &str) -> Option<&'a str> {
    let at = raw.find(&format!("{name}=\""))? + name.len() + 2;
    let len = raw[at..].find('"')?;
    Some(&raw[at..at + len])
}

fn unescape(s: &str) -> String {
    if !s.contains('&') {
        return s.to_string();
    }
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        rest = &rest[amp..];
        let Some(semi) = rest.find(';') else { break };
        let entity = &rest[1..semi];
        let decoded = match entity {
            "amp" => Some('&'),
            "lt" => Some('<'),
            "gt" => Some('>'),
            "quot" => Some('"'),
            "apos" => Some('\''),
            e if e.starts_with("#x") => u32::from_str_radix(&e[2..], 16).ok().and_then(char::from_u32),
            e if e.starts_with('#') => e[1..].parse().ok().and_then(char::from_u32),
            _ => None,
        };
        match decoded {
            Some(c) => {
                out.push(c);
                rest = &rest[semi + 1..];
            }
            None => {
                out.push('&');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

fn escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// One `w:p` of the body: where it is, its style, and its text pieces (`w:t` contents).
struct Para {
    style: Option<String>,
    bullet: bool,
    /// Byte range of each `w:t` text and of its start tag.
    texts: Vec<(usize, usize, usize, usize)>,
    text: String,
    in_table: bool,
}

fn paragraphs(xml: &str) -> Vec<Para> {
    let mut out: Vec<Para> = Vec::new();
    let mut current: Option<Para> = None;
    let mut depth = 0usize; // nested `w:p` (text boxes) belong to the outer one
    let mut tables = 0usize;
    let mut in_t: Option<(usize, usize)> = None;
    for token in tokens(xml) {
        match token {
            Token::Tag {
                name,
                kind,
                raw,
                start,
                end,
            } => match (name, kind) {
                ("w:tbl", TagKind::Start) => tables += 1,
                ("w:tbl", TagKind::End) => tables = tables.saturating_sub(1),
                ("w:p", TagKind::Start) => {
                    depth += 1;
                    if depth == 1 {
                        current = Some(Para {
                            style: None,
                            bullet: false,
                            texts: Vec::new(),
                            text: String::new(),
                            in_table: tables > 0,
                        });
                    }
                }
                ("w:p", TagKind::End) => {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        out.extend(current.take());
                    }
                }
                ("w:pStyle", _) => {
                    if let Some(p) = current.as_mut().filter(|p| p.style.is_none()) {
                        p.style = attribute(raw, "w:val").map(str::to_string);
                    }
                }
                ("w:numPr", _) => {
                    if let Some(p) = current.as_mut() {
                        p.bullet = true;
                    }
                }
                ("w:t", TagKind::Start) => in_t = Some((start, end)),
                ("w:t", TagKind::End) => in_t = None,
                ("w:tab", TagKind::Empty) => {
                    if let Some(p) = current.as_mut() {
                        p.text.push('\t');
                    }
                }
                ("w:br" | "w:cr", TagKind::Empty) => {
                    if let Some(p) = current.as_mut() {
                        p.text.push(' ');
                    }
                }
                _ => {}
            },
            Token::Text { start, end } => {
                if let (Some(p), Some((tag_start, tag_end))) = (current.as_mut(), in_t) {
                    p.text.push_str(&unescape(&xml[start..end]));
                    p.texts.push((tag_start, tag_end, start, end));
                }
            }
        }
    }
    out
}

/// Heading level from a style id: `Heading2`, `Ttulo2` (Portuguese Word), `Title` = 1.
fn heading_level(style: &str) -> Option<usize> {
    let lower = style.to_lowercase();
    if lower == "title" || lower == "ttulo" || lower == "titulo" {
        return Some(1);
    }
    if lower.starts_with("heading") || lower.starts_with("ttulo") || lower.starts_with("titulo") {
        return lower.chars().last().and_then(|c| c.to_digit(10)).map(|d| d as usize);
    }
    None
}

fn read_part(path: &Path, name: &str) -> Result<Option<String>> {
    let file = std::fs::File::open(path).with_context(|| format!("cannot open {}", path.display()))?;
    let mut zip = zip::ZipArchive::new(file).with_context(|| format!("{} is not a Word document", path.display()))?;
    let Ok(mut part) = zip.by_name(name) else { return Ok(None) };
    let mut text = String::new();
    part.read_to_string(&mut text)?;
    Ok(Some(text))
}

/// The document as lines: `# ` headings, `- ` list items, `| a | b |` table rows.
pub fn docx_text(path: &Path) -> Result<String> {
    let xml = read_part(path, DOCUMENT)?.ok_or_else(|| anyhow!("{} has no document body", path.display()))?;
    let mut out = String::new();
    let mut row: Vec<String> = Vec::new();
    let mut cell = String::new();
    let paras = paragraphs(&xml);
    let mut paras = paras.iter().peekable();
    // Table rows and cells come from the token stream; paragraphs inside cells join the cell.
    for token in tokens(&xml) {
        match token {
            Token::Tag {
                name: "w:p",
                kind: TagKind::End,
                ..
            } => {
                let Some(p) = paras.next() else { continue };
                if p.in_table {
                    if !cell.is_empty() && !p.text.trim().is_empty() {
                        cell.push(' ');
                    }
                    cell.push_str(p.text.trim());
                    continue;
                }
                let text = p.text.trim_end();
                if text.trim().is_empty() {
                    continue;
                }
                match (p.style.as_deref().and_then(heading_level), p.bullet) {
                    (Some(level), _) => out.push_str(&format!("{} {text}\n", "#".repeat(level.min(6)))),
                    (None, true) => out.push_str(&format!("- {text}\n")),
                    (None, false) => out.push_str(&format!("{text}\n")),
                }
            }
            Token::Tag {
                name: "w:tc",
                kind: TagKind::End,
                ..
            } => row.push(std::mem::take(&mut cell).replace('|', "\\|")),
            Token::Tag {
                name: "w:tr",
                kind: TagKind::End,
                ..
            } => {
                out.push_str(&format!("| {} |\n", row.join(" | ")));
                row.clear();
            }
            _ => {}
        }
    }
    if out.is_empty() {
        out.push_str("(The document has no text.)\n");
    }
    Ok(out)
}

/// A paragraph in WordprocessingML; `style` is a style id of the document, or none.
fn paragraph_xml(text: &str, style: Option<&str>, bullet: bool) -> String {
    let mut props = String::new();
    if let Some(s) = style {
        props.push_str(&format!("<w:pStyle w:val=\"{}\"/>", escape(s)));
    }
    if bullet {
        props.push_str("<w:ind w:left=\"720\" w:hanging=\"360\"/>");
    }
    let text = if bullet { format!("•\t{text}") } else { text.to_string() };
    let props = if props.is_empty() {
        String::new()
    } else {
        format!("<w:pPr>{props}</w:pPr>")
    };
    let runs: String = text
        .split('\t')
        .enumerate()
        .map(|(i, part)| {
            let tab = if i > 0 { "<w:tab/>" } else { "" };
            format!("<w:r>{tab}<w:t xml:space=\"preserve\">{}</w:t></w:r>", escape(part))
        })
        .collect();
    format!("<w:p>{props}{runs}</w:p>")
}

/// The style ids of the document's headings, by their built-in names (`heading 1` is the
/// name in every language; the id is localized, such as `Ttulo1`).
fn heading_styles(styles_xml: &str) -> BTreeMap<usize, String> {
    let mut found = BTreeMap::new();
    for chunk in styles_xml.split("<w:style ").skip(1) {
        let Some(id) = attribute(chunk, "w:styleId") else { continue };
        let Some(name) = chunk.find("<w:name ").and_then(|at| attribute(&chunk[at..], "w:val")) else {
            continue;
        };
        let level = match name.to_lowercase().as_str() {
            "title" => Some(0),
            n => n.strip_prefix("heading ").and_then(|d| d.parse().ok()),
        };
        if let Some(level) = level {
            found.entry(level).or_insert_with(|| id.to_string());
        }
    }
    found
}

/// `content` as paragraphs: `# `/`## `/`### ` headings, `- `/`* ` bullets, other lines plain.
fn content_xml(content: &str, headings: &BTreeMap<usize, String>) -> String {
    content
        .lines()
        .map(str::trim_end)
        .filter(|l| !l.trim().is_empty())
        .map(|line| {
            let hashes = line.chars().take_while(|c| *c == '#').count();
            if (1..=6).contains(&hashes) && line[hashes..].starts_with(' ') {
                let text = line[hashes..].trim();
                match headings.get(&hashes) {
                    Some(id) => paragraph_xml(text, Some(id), false),
                    // No such style in this document: a bold, larger line instead.
                    None => {
                        let size = [0, 32, 28, 26, 24, 24, 24][hashes];
                        format!(
                            "<w:p><w:r><w:rPr><w:b/><w:sz w:val=\"{size}\"/></w:rPr><w:t xml:space=\"preserve\">{}</w:t></w:r></w:p>",
                            escape(text)
                        )
                    }
                }
            } else if let Some(text) = line
                .trim_start()
                .strip_prefix("- ")
                .or_else(|| line.trim_start().strip_prefix("* "))
            {
                paragraph_xml(text.trim(), None, true)
            } else {
                paragraph_xml(line, None, false)
            }
        })
        .collect()
}

pub fn docx_write(path: &Path, mode: DocxMode, content: &str, old_text: Option<&str>) -> Result<String> {
    match mode {
        DocxMode::Create => {
            if path.exists() {
                bail!("{} already exists; use mode append or replace to change it", path.display());
            }
            let headings = heading_styles(STYLES_XML);
            let body = content_xml(content, &headings);
            let document = format!("{DOCUMENT_HEAD}{body}{DOCUMENT_TAIL}");
            save_replacing(path, |tmp| {
                let mut zip = zip::ZipWriter::new(std::fs::File::create(tmp)?);
                let options = zip::write::SimpleFileOptions::default();
                for (name, data) in [
                    ("[Content_Types].xml", CONTENT_TYPES_XML),
                    ("_rels/.rels", RELS_XML),
                    ("word/_rels/document.xml.rels", DOCUMENT_RELS_XML),
                    ("word/styles.xml", STYLES_XML),
                    (DOCUMENT, document.as_str()),
                ] {
                    zip.start_file(name, options)?;
                    zip.write_all(data.as_bytes())?;
                }
                zip.finish()?;
                Ok(())
            })?;
            Ok(format!(
                "Created {} ({} paragraph(s)).",
                path.display(),
                body.matches("<w:p>").count()
            ))
        }
        DocxMode::Append => {
            let xml = read_part(path, DOCUMENT)?.ok_or_else(|| anyhow!("{} has no document body", path.display()))?;
            let styles = read_part(path, "word/styles.xml")?.unwrap_or_default();
            let body = content_xml(content, &heading_styles(&styles));
            if body.is_empty() {
                bail!("content is empty");
            }
            // Before the body's own section properties (the last thing in the body), unless
            // those sit inside the last paragraph.
            let end = xml.rfind("</w:body>").ok_or_else(|| anyhow!("the document body is malformed"))?;
            let at = match xml[..end].rfind("<w:sectPr") {
                Some(s) if xml[..end].rfind("</w:p>").is_none_or(|p| p < s) => s,
                _ => end,
            };
            let updated = format!("{}{body}{}", &xml[..at], &xml[at..]);
            replace_part(path, DOCUMENT, &updated)?;
            Ok(format!(
                "Appended {} paragraph(s) to {}.",
                body.matches("<w:p>").count(),
                path.display()
            ))
        }
        DocxMode::Replace => {
            let old = old_text
                .filter(|t| !t.is_empty())
                .ok_or_else(|| anyhow!("replace needs old_text: text inside the paragraph to change"))?;
            if content.contains('\n') {
                bail!("replace changes text inside one paragraph, so content cannot have line breaks; use several replaces, or append");
            }
            let xml = read_part(path, DOCUMENT)?.ok_or_else(|| anyhow!("{} has no document body", path.display()))?;
            let updated = replace_in_paragraph(&xml, old, content)?;
            replace_part(path, DOCUMENT, &updated)?;
            Ok(format!("Replaced the text in {}.", path.display()))
        }
    }
}

/// Replaces `old` with `new` in the one paragraph containing it. Inside a single `w:t` only
/// that text changes, so every run keeps its formatting; across runs, the paragraph's text
/// goes into its first `w:t` (with that run's formatting) and the others are emptied.
fn replace_in_paragraph(xml: &str, old: &str, new: &str) -> Result<String> {
    let paras = paragraphs(xml);
    let hits: Vec<&Para> = paras.iter().filter(|p| p.text.contains(old)).collect();
    let para = match hits.as_slice() {
        [one] => *one,
        [] => bail!("old_text was not found in any paragraph; read the document and copy the text exactly"),
        many => bail!("old_text is in {} paragraphs; include more of the text so it names one", many.len()),
    };
    if para.text.matches(old).count() > 1 {
        bail!("old_text occurs more than once in its paragraph; include more of the text");
    }
    let mut edits: Vec<(usize, usize, String)> = Vec::new();
    let preserve = "<w:t xml:space=\"preserve\">".to_string();
    match para.texts.iter().find(|(_, _, s, e)| unescape(&xml[*s..*e]).contains(old)) {
        Some(&(tag_start, tag_end, start, end)) => {
            let text = unescape(&xml[start..end]).replacen(old, new, 1);
            edits.push((tag_start, tag_end, preserve));
            edits.push((start, end, escape(&text)));
        }
        None => {
            let text = para.text.replacen(old, new, 1);
            for (i, &(tag_start, tag_end, start, end)) in para.texts.iter().enumerate() {
                if i == 0 {
                    edits.push((tag_start, tag_end, preserve.clone()));
                    edits.push((start, end, escape(&text)));
                } else {
                    edits.push((start, end, String::new()));
                }
            }
        }
    }
    let mut out = xml.to_string();
    edits.sort_by_key(|e| std::cmp::Reverse(e.0));
    for (start, end, text) in edits {
        out.replace_range(start..end, &text);
    }
    Ok(out)
}

/// Rewrites `name` in the package; every other part is copied as it is (not even recompressed).
fn replace_part(path: &Path, name: &str, content: &str) -> Result<()> {
    let file = std::fs::File::open(path).with_context(|| format!("cannot open {}", path.display()))?;
    let mut source = zip::ZipArchive::new(file).with_context(|| format!("{} is not a Word document", path.display()))?;
    save_replacing(path, |tmp| {
        let mut zip = zip::ZipWriter::new(std::fs::File::create(tmp)?);
        for i in 0..source.len() {
            let part = source.by_index_raw(i)?;
            // The stored bytes, as `ZipArchive::by_name` matches: decoding the name can fail,
            // and a part that cannot be decoded is not the one being replaced either.
            if part.name_raw() == name.as_bytes() {
                continue;
            }
            zip.raw_copy_file(part)?;
        }
        zip.start_file(name, zip::write::SimpleFileOptions::default())?;
        zip.write_all(content.as_bytes())?;
        zip.finish()?;
        Ok(())
    })
}

const CONTENT_TYPES_XML: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/><Default Extension="xml" ContentType="application/xml"/><Override PartName="/word/document.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml"/><Override PartName="/word/styles.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.styles+xml"/></Types>"#;

const RELS_XML: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="word/document.xml"/></Relationships>"#;

const DOCUMENT_RELS_XML: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/styles" Target="styles.xml"/></Relationships>"#;

const DOCUMENT_HEAD: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:body>"#;

const DOCUMENT_TAIL: &str = r#"<w:sectPr><w:pgSz w:w="11906" w:h="16838"/><w:pgMar w:top="1417" w:right="1701" w:bottom="1417" w:left="1701" w:header="708" w:footer="708" w:gutter="0"/></w:sectPr></w:body></w:document>"#;

/// Normal text and three heading levels, in A4 with Brazilian margins (ABNT-like).
const STYLES_XML: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<w:styles xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:docDefaults><w:rPrDefault><w:rPr><w:rFonts w:ascii="Calibri" w:hAnsi="Calibri" w:eastAsia="Calibri" w:cs="Calibri"/><w:sz w:val="22"/><w:lang w:val="pt-BR"/></w:rPr></w:rPrDefault><w:pPrDefault><w:pPr><w:spacing w:after="160" w:line="276" w:lineRule="auto"/></w:pPr></w:pPrDefault></w:docDefaults><w:style w:type="paragraph" w:default="1" w:styleId="Normal"><w:name w:val="Normal"/><w:qFormat/></w:style><w:style w:type="paragraph" w:styleId="Heading1"><w:name w:val="heading 1"/><w:basedOn w:val="Normal"/><w:next w:val="Normal"/><w:qFormat/><w:pPr><w:keepNext/><w:spacing w:before="360" w:after="120"/><w:outlineLvl w:val="0"/></w:pPr><w:rPr><w:b/><w:sz w:val="32"/></w:rPr></w:style><w:style w:type="paragraph" w:styleId="Heading2"><w:name w:val="heading 2"/><w:basedOn w:val="Normal"/><w:next w:val="Normal"/><w:qFormat/><w:pPr><w:keepNext/><w:spacing w:before="240" w:after="80"/><w:outlineLvl w:val="1"/></w:pPr><w:rPr><w:b/><w:sz w:val="28"/></w:rPr></w:style><w:style w:type="paragraph" w:styleId="Heading3"><w:name w:val="heading 3"/><w:basedOn w:val="Normal"/><w:next w:val="Normal"/><w:qFormat/><w:pPr><w:keepNext/><w:spacing w:before="200" w:after="60"/><w:outlineLvl w:val="2"/></w:pPr><w:rPr><w:b/><w:sz w:val="24"/></w:rPr></w:style></w:styles>"#;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn workbook_round_trip_keeps_addresses_and_formulas() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vendas.xlsx");
        let cells: BTreeMap<String, Value> = serde_json::from_value(serde_json::json!({
            "A1": "Produto", "B1": "Qtd", "A2": "Caneta", "B2": 3, "A3": "Lápis", "B3": 4.5,
            "B4": "=SUM(B2:B3)", "C1": true
        }))
        .unwrap();
        let out = xlsx_write(&path, Some("Vendas"), &cells).unwrap();
        assert!(out.contains("new file") && out.contains("Formulas"), "{out}");

        let read = xlsx_read(&path, None, None, None).unwrap();
        assert!(read.contains("- Vendas (A1:C4)"), "{read}");
        assert!(read.contains("A1: Produto | B1: Qtd | C1: TRUE"), "{read}");
        assert!(read.contains("A3: Lápis | B3: 4.5"), "{read}");
        assert!(read.contains("B4: =SUM(B2:B3) → (not calculated yet)"), "{read}");

        // A second sheet, a change and a cleared cell; the first values stay.
        let more: BTreeMap<String, Value> = serde_json::from_value(serde_json::json!({ "B2": 10, "A3": null })).unwrap();
        xlsx_write(&path, None, &more).unwrap();
        let other: BTreeMap<String, Value> = serde_json::from_value(serde_json::json!({ "A1": "x" })).unwrap();
        assert!(xlsx_write(&path, Some("Resumo"), &other).unwrap().contains("new sheet"));
        let read = xlsx_read(&path, Some("vendas"), Some("A2:B3"), None).unwrap();
        assert!(read.contains("A2: Caneta | B2: 10") && !read.contains("Lápis"), "{read}");
        assert!(read.contains("- Resumo (A1:A1)"), "{read}");

        let found = xlsx_read(&path, None, None, Some("caneta")).unwrap();
        assert!(found.contains("Vendas!A2: Caneta"), "{found}");
        let bad: BTreeMap<String, Value> = serde_json::from_value(serde_json::json!({ "2B": 1 })).unwrap();
        assert!(xlsx_write(&path, None, &bad).is_err());
    }

    #[test]
    fn ranges_in_a1_notation() {
        assert_eq!(parse_range("A1:F40", 100).unwrap(), (1, 1, 6, 40));
        assert_eq!(parse_range("b2", 100).unwrap(), (2, 2, 2, 2));
        assert_eq!(parse_range("A:C", 100).unwrap(), (1, 1, 3, 100));
        assert_eq!(parse_range("$AA$10:$AB$12", 100).unwrap(), (27, 10, 28, 12));
        assert!(parse_range("1A", 100).is_err());
    }

    #[test]
    fn word_create_append_replace_and_read() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("relatorio.docx");
        docx_write(
            &path,
            DocxMode::Create,
            "# Relatório\nVendas & custos do mês.\n- Item um\n## Detalhes",
            None,
        )
        .unwrap();
        assert!(docx_write(&path, DocxMode::Create, "x", None).is_err(), "create never overwrites");
        docx_write(&path, DocxMode::Append, "Conclusão final.", None).unwrap();
        docx_write(&path, DocxMode::Replace, "receitas", Some("custos")).unwrap();
        let text = docx_text(&path).unwrap();
        assert_eq!(
            text,
            "# Relatório\nVendas & receitas do mês.\n•\tItem um\n## Detalhes\nConclusão final.\n"
        );
        assert!(docx_write(&path, DocxMode::Replace, "y", Some("não existe")).is_err());
    }

    #[test]
    fn replace_across_runs_keeps_the_rest_of_the_xml() {
        let xml = "<w:body><w:p><w:pPr><w:pStyle w:val=\"Ttulo1\"/></w:pPr><w:r><w:rPr><w:b/></w:rPr><w:t>Olá </w:t></w:r><w:r><w:t>mundo</w:t></w:r></w:p><w:p><w:r><w:t>fim &amp; tal</w:t></w:r></w:p></w:body>";
        // Inside one run: only that text changes.
        let one = replace_in_paragraph(xml, "& tal", "e pronto").unwrap();
        assert!(one.contains("<w:t xml:space=\"preserve\">fim e pronto</w:t>"), "{one}");
        assert!(one.contains("<w:rPr><w:b/></w:rPr><w:t>Olá </w:t>"), "{one}");
        // Across runs: the first run takes the text.
        let across = replace_in_paragraph(xml, "Olá mundo", "Bom dia").unwrap();
        assert!(
            across.contains("<w:b/></w:rPr><w:t xml:space=\"preserve\">Bom dia</w:t></w:r><w:r><w:t></w:t>"),
            "{across}"
        );
        assert!(across.contains("<w:pStyle w:val=\"Ttulo1\"/>"));
        assert_eq!(heading_level("Ttulo1"), Some(1));
        assert!(replace_in_paragraph(xml, "m", "M").is_err(), "in two paragraphs");
    }
}
