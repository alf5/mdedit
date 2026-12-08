//! Spreadsheets (.xlsx, .xlsm, .xls, .xlsb, .ods), read for viewing.
//!
//! Values and, for .xlsx, styles and merged cells come from calamine, the
//! long-standing pure-Rust reader. What it leaves out for .xlsx (column
//! widths, row heights, frozen panes, hidden rows and columns, grid lines)
//! is read here from each sheet's XML. Numbers are shown through their
//! format codes (`numfmt`); formulas show the value Excel last saved, as
//! nothing is recalculated.

use std::collections::{HashMap, HashSet};
use std::io::{Cursor, Read};

use calamine::{Data, Reader, Sheets};

use crate::numfmt;

/// Past this many cells a sheet stops being read; it says so.
const MAX_CELLS: usize = 4_000_000;
/// The most a sheet's XML may unpack to for its layout to be read.
const MAX_LAYOUT_XML: u64 = 512 << 20;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum HAlign {
    /// Numbers right, text left, the rest centred.
    #[default]
    General,
    Left,
    Center,
    Right,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum VAlign {
    Top,
    Center,
    #[default]
    Bottom,
}

/// A border line.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Line {
    /// In pixels: 1 thin, 2 medium, 3 thick.
    pub width: u8,
    pub dashed: bool,
    pub double: bool,
    pub color: [u8; 3],
}

/// How a cell looks.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct CellStyle {
    pub bold: bool,
    pub italic: bool,
    pub underline: bool,
    pub strike: bool,
    /// In points.
    pub size: Option<f32>,
    pub font: Option<String>,
    pub color: Option<[u8; 3]>,
    pub fill: Option<[u8; 3]>,
    pub h_align: HAlign,
    pub v_align: VAlign,
    pub wrap: bool,
    pub indent: u8,
    /// Top, right, bottom, left.
    pub borders: [Option<Line>; 4],
    pub format: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Number,
    Text,
    Bool,
    Error,
    /// No value, only a look (a filled or bordered empty cell).
    Blank,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Cell {
    /// The value as it shows.
    pub text: String,
    pub kind: Kind,
    /// Index into the sheet's styles; 0 is the default look.
    pub style: u32,
    /// A colour the number format asks for (`[Red]`).
    pub color: Option<[u8; 3]>,
}

/// A merged area, first and last row and column, inclusive.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Merge {
    pub top: u32,
    pub left: u32,
    pub bottom: u32,
    pub right: u32,
}

#[derive(Clone, Debug, Default)]
pub struct Sheet {
    pub name: String,
    pub cells: HashMap<(u32, u32), Cell>,
    pub styles: Vec<CellStyle>,
    /// Rows and columns that hold anything.
    pub rows: u32,
    pub cols: u32,
    pub merges: Vec<Merge>,
    /// Column widths in pixels where they differ from the default.
    pub widths: HashMap<u32, f32>,
    pub default_width: f32,
    /// Row heights in points where they differ from the default.
    pub heights: HashMap<u32, f32>,
    pub default_height: f32,
    pub hidden_rows: HashSet<u32>,
    pub hidden_cols: HashSet<u32>,
    /// Rows and columns frozen at the top and left.
    pub frozen: (u32, u32),
    pub grid_lines: bool,
    /// It has more cells than were read.
    pub truncated: bool,
    /// A chart sheet, which has no cells to show.
    pub chart: bool,
    /// Why the sheet couldn't be read, when it couldn't.
    pub error: Option<String>,
}

impl Sheet {
    /// A column's width in pixels (0 if hidden).
    pub fn width(&self, col: u32) -> f32 {
        if self.hidden_cols.contains(&col) {
            return 0.;
        }
        self.widths.get(&col).copied().unwrap_or(self.default_width)
    }

    /// A row's height in points (0 if hidden).
    pub fn height(&self, row: u32) -> f32 {
        if self.hidden_rows.contains(&row) {
            return 0.;
        }
        self.heights
            .get(&row)
            .copied()
            .unwrap_or(self.default_height)
    }

    pub fn style(&self, cell: &Cell) -> &CellStyle {
        self.styles
            .get(cell.style as usize)
            .unwrap_or(&self.styles[0])
    }

    /// The merged area that starts at or covers this cell.
    pub fn merge_at(&self, row: u32, col: u32) -> Option<&Merge> {
        self.merges
            .iter()
            .find(|m| (m.top..=m.bottom).contains(&row) && (m.left..=m.right).contains(&col))
    }

    /// The cells from `top`-`left` to `bottom`-`right` as tab-separated
    /// lines, for the clipboard.
    pub fn tsv(&self, top: u32, left: u32, bottom: u32, right: u32) -> String {
        let mut out = String::new();
        for r in top..=bottom {
            if self.hidden_rows.contains(&r) {
                continue;
            }
            let row: Vec<String> = (left..=right)
                .filter(|c| !self.hidden_cols.contains(c))
                .map(|c| {
                    self.cells
                        .get(&(r, c))
                        .filter(|cell| cell.kind != Kind::Blank)
                        .map(|cell| {
                            if cell.text.contains(['\t', '\n', '"']) {
                                format!("\"{}\"", cell.text.replace('"', "\"\""))
                            } else {
                                cell.text.clone()
                            }
                        })
                        .unwrap_or_default()
                })
                .collect();
            out.push_str(&row.join("\t"));
            out.push('\n');
        }
        out
    }
}

pub struct Workbook {
    pub sheets: Vec<Sheet>,
}

/// The column's letters: 0 is A, 26 is AA.
pub fn column_name(mut col: u32) -> String {
    let mut out = Vec::new();
    loop {
        out.push(b'A' + (col % 26) as u8);
        if col < 26 {
            break;
        }
        col = col / 26 - 1;
    }
    out.reverse();
    String::from_utf8(out).unwrap_or_default()
}

/// Read a workbook. Hidden sheets are left out.
pub fn read(bytes: &[u8]) -> Result<Workbook, String> {
    let mut book = open(bytes)?;
    let date1904 = match &book {
        Sheets::Xlsx(x) => x.has_1904_epoch(),
        _ => false,
    };
    let layouts = match &book {
        Sheets::Xlsx(_) => xlsx_layouts(bytes),
        _ => HashMap::new(),
    };
    let meta: Vec<(String, bool, bool)> = book
        .sheets_metadata()
        .iter()
        .map(|s| {
            (
                s.name.clone(),
                s.visible == calamine::SheetVisible::Visible,
                s.typ == calamine::SheetType::ChartSheet,
            )
        })
        .collect();
    let mut sheets = Vec::new();
    for (name, visible, chart) in meta {
        if !visible {
            continue;
        }
        let mut sheet = Sheet {
            name: name.clone(),
            styles: vec![CellStyle::default()],
            default_width: 64.,
            default_height: 15.,
            grid_lines: true,
            chart,
            ..Sheet::default()
        };
        if chart {
            sheets.push(sheet);
            continue;
        }
        if let Some(layout) = layouts.get(&name) {
            layout.apply(&mut sheet);
        }
        let range = match book.worksheet_range(&name) {
            Ok(range) => range,
            Err(e) => {
                // The other sheets may be fine.
                sheet.error = Some(format!("This sheet couldn't be read ({e})."));
                sheets.push(sheet);
                continue;
            }
        };
        let (styles, merges) = match &mut book {
            Sheets::Xlsx(x) => (
                x.worksheet_style(&name).ok(),
                x.merge_cells_by_sheet_name(&name).ok(),
            ),
            _ => (None, None),
        };
        if let Some(merges) = merges {
            sheet.merges = merges
                .into_iter()
                .map(|d| Merge {
                    top: d.start.0,
                    left: d.start.1,
                    bottom: d.end.0,
                    right: d.end.1,
                })
                .collect();
        }
        // Each distinct look once.
        let mut looks: HashMap<*const calamine::Style, u32> = HashMap::new();
        let mut look_of = |sheet: &mut Sheet, style: &calamine::Style| -> u32 {
            *looks.entry(style as *const _).or_insert_with(|| {
                let s = convert_style(style);
                if let Some(i) = sheet.styles.iter().position(|x| *x == s) {
                    i as u32
                } else {
                    sheet.styles.push(s);
                    (sheet.styles.len() - 1) as u32
                }
            })
        };
        let start = range.start().unwrap_or((0, 0));
        for (r, c, value) in range.used_cells() {
            if sheet.cells.len() >= MAX_CELLS {
                sheet.truncated = true;
                break;
            }
            let (row, col) = (start.0 + r as u32, start.1 + c as u32);
            let style = styles.as_ref().and_then(|s| s.get((row, col)));
            let look = style.map_or(0, |s| look_of(&mut sheet, s));
            let format = sheet.styles[look as usize].format.clone();
            let (text, kind, color) = show(value, format.as_deref(), date1904);
            sheet.cells.insert(
                (row, col),
                Cell {
                    text,
                    kind,
                    style: look,
                    color,
                },
            );
        }
        // Empty cells with a fill or borders.
        if let Some(styles) = &styles {
            for (row, col, style) in styles.cells() {
                if sheet.cells.len() >= MAX_CELLS {
                    sheet.truncated = true;
                    break;
                }
                if sheet.cells.contains_key(&(row, col))
                    || (style.fill.is_none() && style.borders.is_none())
                {
                    continue;
                }
                let look = look_of(&mut sheet, style);
                let s = &sheet.styles[look as usize];
                if s.fill.is_none() && s.borders.iter().all(Option::is_none) {
                    continue;
                }
                sheet.cells.insert(
                    (row, col),
                    Cell {
                        text: String::new(),
                        kind: Kind::Blank,
                        style: look,
                        color: None,
                    },
                );
            }
        }
        for (r, c) in sheet.cells.keys() {
            sheet.rows = sheet.rows.max(r + 1);
            sheet.cols = sheet.cols.max(c + 1);
        }
        for m in &sheet.merges {
            sheet.rows = sheet.rows.max(m.bottom + 1);
            sheet.cols = sheet.cols.max(m.right + 1);
        }
        sheets.push(sheet);
    }
    if sheets.is_empty() {
        return Err("This spreadsheet has no sheets to show.".into());
    }
    Ok(Workbook { sheets })
}

/// A value as its format shows it.
fn show(value: &Data, format: Option<&str>, date1904: bool) -> (String, Kind, Option<[u8; 3]>) {
    let number = |v: f64| {
        let f = numfmt::format_number(v, format.unwrap_or("General"), date1904);
        (f.text, Kind::Number, f.color)
    };
    match value {
        Data::Int(i) => number(*i as f64),
        Data::Float(f) => number(*f),
        Data::DateTime(d) => {
            let v = d.as_f64();
            match format {
                Some(code) if !code.eq_ignore_ascii_case("general") => number(v),
                _ => {
                    let code = if v.fract() == 0. {
                        "yyyy-mm-dd"
                    } else if v < 1. {
                        "hh:mm:ss"
                    } else {
                        "yyyy-mm-dd hh:mm"
                    };
                    let f = numfmt::format_number(v, code, date1904);
                    (f.text, Kind::Number, None)
                }
            }
        }
        Data::String(s) => match format {
            Some(code) => {
                let f = numfmt::format_text(s, code);
                (f.text, Kind::Text, f.color)
            }
            None => (s.clone(), Kind::Text, None),
        },
        Data::Bool(b) => (if *b { "TRUE" } else { "FALSE" }.into(), Kind::Bool, None),
        Data::DateTimeIso(s) => (s.replace('T', " "), Kind::Number, None),
        Data::DurationIso(s) => (s.clone(), Kind::Number, None),
        Data::Error(e) => (e.to_string(), Kind::Error, None),
        Data::Empty => (String::new(), Kind::Blank, None),
    }
}

fn rgb(c: &calamine::Color) -> [u8; 3] {
    [c.red, c.green, c.blue]
}

fn convert_style(s: &calamine::Style) -> CellStyle {
    let mut out = CellStyle::default();
    if let Some(f) = &s.font {
        out.bold = f.is_bold();
        out.italic = f.is_italic();
        out.underline = f.underline != calamine::UnderlineStyle::None;
        out.strike = f.strikethrough;
        out.size = f.size.map(|s| s as f32).filter(|s| *s > 0.);
        out.font = f.name.clone();
        // A sheet is drawn as paper whatever the theme: colours as written.
        out.color = f.color.as_ref().map(rgb);
    }
    if let Some(fill) = &s.fill
        && fill.pattern != calamine::FillPattern::None
    {
        out.fill = fill.get_color().as_ref().map(rgb);
    }
    if let Some(a) = &s.alignment {
        use calamine::{HorizontalAlignment as H, VerticalAlignment as V};
        out.h_align = match a.horizontal {
            H::Left => HAlign::Left,
            H::Center | H::CenterContinuous | H::Distributed => HAlign::Center,
            H::Right => HAlign::Right,
            _ => HAlign::General,
        };
        out.v_align = match a.vertical {
            V::Top => VAlign::Top,
            V::Center | V::Justify | V::Distributed => VAlign::Center,
            _ => VAlign::Bottom,
        };
        out.wrap = a.wrap_text;
        out.indent = a.indent.unwrap_or(0);
    }
    if let Some(b) = &s.borders {
        let line = |b: &calamine::Border| -> Option<Line> {
            use calamine::BorderStyle as B;
            let (width, dashed, double) = match b.style {
                B::None => return None,
                B::Medium | B::MediumDashed | B::MediumDashDot | B::MediumDashDotDot => {
                    (2, !matches!(b.style, B::Medium), false)
                }
                B::Thick => (3, false, false),
                B::Double => (3, false, true),
                B::Dashed | B::Dotted | B::DashDot | B::DashDotDot | B::Hair | B::SlantDashDot => {
                    (1, true, false)
                }
                _ => (1, false, false),
            };
            Some(Line {
                width,
                dashed,
                double,
                color: b.color.as_ref().map_or([0, 0, 0], rgb),
            })
        };
        out.borders = [line(&b.top), line(&b.right), line(&b.bottom), line(&b.left)];
    }
    if let Some(n) = &s.number_format {
        // Built-in formats as Excel shows them (14 is the locale's short
        // date, which the standard writes as `mm-dd-yy`).
        let builtin = n.format_id.filter(|id| *id < 164).and_then(numfmt::builtin);
        let code = match builtin {
            Some(code) => Some(code.to_string()),
            None if n.format_code.is_empty() => None,
            None => Some(n.format_code.clone()),
        };
        out.format = code.filter(|c| !c.eq_ignore_ascii_case("general"));
    }
    out
}

// ---------------------------------------------------------------------------
// The layout calamine doesn't read: from each .xlsx sheet's own XML.

#[derive(Default, Debug)]
struct Layout {
    cols: Vec<(u32, u32, Option<f32>, bool)>,
    default_width: Option<f32>,
    base_width: Option<f32>,
    default_height: Option<f32>,
    rows: Vec<(u32, Option<f32>, bool)>,
    frozen: (u32, u32),
    grid_lines: bool,
}

impl Layout {
    fn apply(&self, sheet: &mut Sheet) {
        // Widths are in characters of the default font's digits (7px for
        // Calibri 11), plus padding.
        let px = |chars: f32| (chars * 7. + 5.).round().max(0.);
        if let Some(w) = self.default_width {
            sheet.default_width = px(w);
        } else if let Some(b) = self.base_width {
            sheet.default_width = px(b + 0.71);
        }
        if let Some(h) = self.default_height {
            sheet.default_height = h.clamp(2., 409.);
        }
        for &(min, max, width, hidden) in &self.cols {
            for c in min..=max.min(min + 16_384) {
                if hidden {
                    sheet.hidden_cols.insert(c);
                } else if let Some(w) = width {
                    sheet.widths.insert(c, px(w));
                }
            }
        }
        for &(row, height, hidden) in &self.rows {
            if hidden {
                sheet.hidden_rows.insert(row);
            } else if let Some(h) = height {
                sheet.heights.insert(row, h.clamp(0., 409.));
            }
        }
        sheet.frozen = self.frozen;
        sheet.grid_lines = self.grid_lines;
    }
}

/// Each sheet's layout, by sheet name.
/// The first bytes of an OLE compound file: the old .xls format, and the
/// container Excel wraps an encrypted workbook of any format in.
const OLE: [u8; 8] = [0xD0, 0xCF, 0x11, 0xE0, 0xA1, 0xB1, 0x1A, 0xE1];

/// Opens the workbook as the format its contents show, so that a damaged
/// file says what is wrong with it instead of that no reader took it.
fn open(bytes: &[u8]) -> Result<Sheets<Cursor<&[u8]>>, String> {
    use calamine::{Ods, Xls, XlsError, Xlsb, Xlsx};
    const ENCRYPTED: &str = "This spreadsheet is password-protected, so it can't be shown.";
    let failed = |e: &dyn std::fmt::Display| format!("This spreadsheet couldn't be read ({e}).");
    let cursor = Cursor::new(bytes);
    if bytes.starts_with(&OLE) {
        return Xls::new(cursor).map(Sheets::Xls).map_err(|e| match e {
            XlsError::Password => ENCRYPTED.to_string(),
            // An encrypted .xlsx is an OLE file without a workbook stream.
            XlsError::Cfb(_) if ole_has(bytes, "EncryptedPackage") => ENCRYPTED.to_string(),
            e => failed(&e),
        });
    }
    let not_one = "This isn't a spreadsheet Excel or LibreOffice would open.".to_string();
    let Ok(zip) = zip::ZipArchive::new(cursor.clone()) else {
        return Err(not_one);
    };
    // calamine finds parts whatever their case and slashes, so look the same way.
    let names: HashSet<String> = zip
        .file_names()
        .map(|n| n.replace('\\', "/").to_ascii_lowercase())
        .collect();
    if names.contains("xl/workbook.xml") {
        Xlsx::new(cursor).map(Sheets::Xlsx).map_err(|e| failed(&e))
    } else if names.contains("xl/workbook.bin") {
        Xlsb::new(cursor).map(Sheets::Xlsb).map_err(|e| failed(&e))
    } else if names.contains("content.xml") {
        Ods::new(cursor).map(Sheets::Ods).map_err(|e| failed(&e))
    } else {
        Err(not_one)
    }
}

/// Whether an OLE file's directory names a stream, written as UTF-16.
fn ole_has(bytes: &[u8], stream: &str) -> bool {
    let name: Vec<u8> = stream.encode_utf16().flat_map(u16::to_le_bytes).collect();
    bytes.windows(name.len()).any(|w| w == name)
}

fn xlsx_layouts(bytes: &[u8]) -> HashMap<String, Layout> {
    let mut out = HashMap::new();
    let Ok(mut zip) = zip::ZipArchive::new(Cursor::new(bytes)) else {
        return out;
    };
    let mut text = |name: &str| -> Option<String> {
        let f = zip.by_name(name).ok()?;
        let mut s = String::new();
        f.take(MAX_LAYOUT_XML).read_to_string(&mut s).ok()?;
        Some(s)
    };
    let Some(workbook) = text("xl/workbook.xml") else {
        return out;
    };
    let rels = text("xl/_rels/workbook.xml.rels").unwrap_or_default();
    let mut targets = HashMap::new();
    if let Ok(doc) = roxmltree::Document::parse(&rels) {
        for r in doc
            .descendants()
            .filter(|n| n.tag_name().name() == "Relationship")
        {
            if let (Some(id), Some(t)) = (r.attribute("Id"), r.attribute("Target")) {
                let path = if let Some(abs) = t.strip_prefix('/') {
                    abs.to_string()
                } else {
                    format!("xl/{t}")
                };
                targets.insert(id.to_string(), path);
            }
        }
    }
    let Ok(doc) = roxmltree::Document::parse(&workbook) else {
        return out;
    };
    let sheets: Vec<(String, String)> = doc
        .descendants()
        .filter(|n| n.tag_name().name() == "sheet")
        .filter_map(|n| {
            let name = n.attribute("name")?;
            let id = n
                .attributes()
                .find(|a| a.name() == "id")
                .map(|a| a.value())?;
            Some((name.to_string(), targets.get(id)?.clone()))
        })
        .collect();
    for (name, path) in sheets {
        if let Some(xml) = text(&path) {
            out.insert(name, sheet_layout(&xml));
        }
    }
    out
}

/// Widths, heights, frozen panes and grid lines from a sheet's XML,
/// streamed so a large sheet isn't held as a tree.
fn sheet_layout(xml: &str) -> Layout {
    use quick_xml::events::Event;
    let mut layout = Layout {
        grid_lines: true,
        ..Layout::default()
    };
    let mut reader = quick_xml::Reader::from_str(xml);
    let mut next_row = 0u32;
    while let Ok(event) = reader.read_event() {
        let e = match &event {
            Event::Start(e) | Event::Empty(e) => e,
            Event::Eof => break,
            _ => continue,
        };
        // Numbers and flags: nothing to unescape.
        let attr = |name: &str| -> Option<String> {
            e.attributes()
                .flatten()
                .find(|a| a.key.local_name().as_ref() == name)
                .map(|a| a.value.to_string())
        };
        let truthy = |v: Option<String>| v.is_some_and(|v| v == "1" || v == "true");
        match e.local_name().as_ref() {
            "sheetFormatPr" => {
                layout.default_width = attr("defaultColWidth").and_then(|v| v.parse().ok());
                layout.base_width = attr("baseColWidth").and_then(|v| v.parse().ok());
                layout.default_height = attr("defaultRowHeight").and_then(|v| v.parse().ok());
            }
            "col" => {
                let min: u32 = attr("min").and_then(|v| v.parse().ok()).unwrap_or(1);
                let max: u32 = attr("max").and_then(|v| v.parse().ok()).unwrap_or(min);
                let width = attr("width").and_then(|v| v.parse().ok());
                let hidden = truthy(attr("hidden"));
                layout.cols.push((
                    min.saturating_sub(1),
                    max.saturating_sub(1).min(16_383),
                    width,
                    hidden,
                ));
            }
            "row" => {
                let r = attr("r")
                    .and_then(|v| v.parse::<u32>().ok())
                    .map_or(next_row, |r| r.saturating_sub(1));
                next_row = r + 1;
                let custom = truthy(attr("customHeight"));
                let height = attr("ht").and_then(|v| v.parse().ok()).filter(|_| custom);
                let hidden = truthy(attr("hidden"));
                if height.is_some() || hidden {
                    layout.rows.push((r, height, hidden));
                }
            }
            "sheetView" => {
                if attr("showGridLines").is_some_and(|v| v == "0" || v == "false") {
                    layout.grid_lines = false;
                }
            }
            "pane" => {
                let state = attr("state").unwrap_or_default();
                if state == "frozen" || state == "frozenSplit" {
                    let x = attr("xSplit").and_then(|v| v.parse::<f32>().ok());
                    let y = attr("ySplit").and_then(|v| v.parse::<f32>().ok());
                    layout.frozen = (
                        y.unwrap_or(0.).max(0.) as u32,
                        x.unwrap_or(0.).max(0.) as u32,
                    );
                }
            }
            // Past the views and columns, only rows matter; cells are skipped.
            _ => {}
        }
    }
    layout
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write as _;

    pub(crate) fn xlsx(sheet: &str, styles: &str, shared: &str) -> Vec<u8> {
        let parts = [
            (
                "[Content_Types].xml",
                r#"<?xml version="1.0"?><Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/><Default Extension="xml" ContentType="application/xml"/><Override PartName="/xl/workbook.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml"/><Override PartName="/xl/worksheets/sheet1.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml"/><Override PartName="/xl/styles.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.styles+xml"/><Override PartName="/xl/sharedStrings.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.sharedStrings+xml"/></Types>"#.to_string(),
            ),
            (
                "_rels/.rels",
                r#"<?xml version="1.0"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="xl/workbook.xml"/></Relationships>"#.to_string(),
            ),
            (
                "xl/workbook.xml",
                r#"<?xml version="1.0"?><workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"><sheets><sheet name="Data" sheetId="1" r:id="rId1"/><sheet name="Secret" sheetId="2" state="hidden" r:id="rId4"/></sheets></workbook>"#.to_string(),
            ),
            (
                "xl/_rels/workbook.xml.rels",
                r#"<?xml version="1.0"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet1.xml"/><Relationship Id="rId4" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet1.xml"/><Relationship Id="rId2" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/styles" Target="styles.xml"/><Relationship Id="rId3" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/sharedStrings" Target="sharedStrings.xml"/></Relationships>"#.to_string(),
            ),
            ("xl/worksheets/sheet1.xml", sheet.to_string()),
            ("xl/styles.xml", styles.to_string()),
            ("xl/sharedStrings.xml", shared.to_string()),
        ];
        let mut buf = Cursor::new(Vec::new());
        {
            let mut zip = zip::ZipWriter::new(&mut buf);
            let opts = zip::write::SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Stored);
            for (name, body) in &parts {
                zip.start_file(*name, opts).unwrap();
                zip.write_all(body.as_bytes()).unwrap();
            }
            zip.finish().unwrap();
        }
        buf.into_inner()
    }

    const SHEET: &str = r#"<?xml version="1.0"?><worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
      <sheetViews><sheetView workbookViewId="0" showGridLines="0"><pane ySplit="1" xSplit="1" topLeftCell="B2" state="frozen"/></sheetView></sheetViews>
      <sheetFormatPr defaultRowHeight="15"/>
      <cols><col min="1" max="1" width="20" customWidth="1"/><col min="3" max="3" width="9" hidden="1"/></cols>
      <sheetData>
        <row r="1" ht="30" customHeight="1"><c r="A1" t="s" s="1"><v>0</v></c><c r="B1" s="2"><v>1234.5</v></c></row>
        <row r="2"><c r="A2" s="3"><v>45000</v></c><c r="B2" t="b"><v>1</v></c><c r="C2"><v>7</v></c><c r="D2" s="4"/></row>
        <row r="4" hidden="1"><c r="A4"><v>0.25</v></c></row>
      </sheetData>
      <mergeCells count="1"><mergeCell ref="A6:C7"/></mergeCells>
    </worksheet>"#;

    const STYLES: &str = r##"<?xml version="1.0"?><styleSheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
      <numFmts count="1"><numFmt numFmtId="164" formatCode="#,##0.00;[Red]\-#,##0.00"/></numFmts>
      <fonts count="2"><font><sz val="11"/><name val="Calibri"/></font><font><b/><sz val="14"/><color rgb="FF1F4E79"/><name val="Calibri"/></font></fonts>
      <fills count="3"><fill><patternFill patternType="none"/></fill><fill><patternFill patternType="gray125"/></fill><fill><patternFill patternType="solid"><fgColor rgb="FFFFFF00"/></patternFill></fill></fills>
      <borders count="2"><border><left/><right/><top/><bottom/></border><border><left/><right/><top/><bottom style="thin"><color rgb="FF000000"/></bottom></border></borders>
      <cellXfs count="5">
        <xf numFmtId="0" fontId="0" fillId="0" borderId="0"/>
        <xf numFmtId="0" fontId="1" fillId="0" borderId="0" applyFont="1"><alignment horizontal="center"/></xf>
        <xf numFmtId="164" fontId="0" fillId="0" borderId="0" applyNumberFormat="1"/>
        <xf numFmtId="14" fontId="0" fillId="0" borderId="0" applyNumberFormat="1"/>
        <xf numFmtId="0" fontId="0" fillId="2" borderId="1" applyFill="1" applyBorder="1"/>
      </cellXfs>
    </styleSheet>"##;

    const SHARED: &str = r#"<?xml version="1.0"?><sst xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" count="1" uniqueCount="1"><si><t>Title</t></si></sst>"#;

    #[test]
    fn values_styles_and_layout_come_through() {
        let book = read(&xlsx(SHEET, STYLES, SHARED)).unwrap();
        // The hidden sheet isn't shown.
        assert_eq!(book.sheets.len(), 1);
        let s = &book.sheets[0];
        assert_eq!(s.name, "Data");
        let a1 = &s.cells[&(0, 0)];
        assert_eq!(a1.text, "Title");
        let look = s.style(a1);
        assert!(look.bold);
        assert_eq!(look.size, Some(14.));
        assert_eq!(look.color, Some([0x1f, 0x4e, 0x79]));
        assert_eq!(look.h_align, HAlign::Center);
        assert_eq!(s.cells[&(0, 1)].text, "1,234.50");
        assert_eq!(s.cells[&(1, 0)].text, "3/15/2023");
        assert_eq!(s.cells[&(1, 1)].text, "TRUE");
        assert_eq!(s.cells[&(1, 2)].text, "7");
        // An empty cell with a fill and a border still shows.
        let d2 = &s.cells[&(1, 3)];
        assert_eq!(d2.kind, Kind::Blank);
        assert_eq!(s.style(d2).fill, Some([255, 255, 0]));
        assert!(s.style(d2).borders[2].is_some());
        // Layout.
        assert_eq!(s.width(0), 145.);
        assert_eq!(s.width(1), s.default_width);
        assert_eq!(s.width(2), 0.);
        assert_eq!(s.height(0), 30.);
        assert_eq!(s.height(3), 0.);
        assert_eq!(s.frozen, (1, 1));
        assert!(!s.grid_lines);
        assert_eq!(
            s.merges,
            vec![Merge {
                top: 5,
                left: 0,
                bottom: 6,
                right: 2
            }]
        );
        assert_eq!(s.rows, 7);
        assert_eq!(s.cols, 4);
        assert_eq!(s.tsv(0, 0, 1, 1), "Title\t1,234.50\n3/15/2023\tTRUE\n");
    }

    #[test]
    fn negative_numbers_take_their_format_colour() {
        let sheet = SHEET.replace("<v>1234.5</v>", "<v>-2</v>");
        let book = read(&xlsx(&sheet, STYLES, SHARED)).unwrap();
        let b1 = &book.sheets[0].cells[&(0, 1)];
        assert_eq!(b1.text, "-2.00");
        assert_eq!(b1.color, Some([255, 0, 0]));
    }

    #[test]
    fn columns_are_named_like_excel() {
        assert_eq!(column_name(0), "A");
        assert_eq!(column_name(25), "Z");
        assert_eq!(column_name(26), "AA");
        assert_eq!(column_name(701), "ZZ");
        assert_eq!(column_name(702), "AAA");
        assert_eq!(column_name(16_383), "XFD");
    }

    #[test]
    fn not_a_spreadsheet_says_so() {
        assert!(read(b"hello").is_err());
    }

    /// Reads every workbook under `$XLSX_DIR`, to try the reader on a
    /// corpus: `XLSX_DIR=… cargo test -p mdedit-core --release --lib
    /// every_sample_reads -- --ignored --nocapture`.
    #[test]
    #[ignore = "needs sample workbooks"]
    fn every_sample_reads() {
        let Ok(dir) = std::env::var("XLSX_DIR") else {
            return;
        };
        let mut files = Vec::new();
        let mut stack = vec![std::path::PathBuf::from(dir)];
        while let Some(d) = stack.pop() {
            for e in std::fs::read_dir(&d).unwrap().flatten() {
                let p = e.path();
                if p.is_dir() {
                    stack.push(p);
                } else if p.extension().is_some_and(|x| {
                    ["xlsx", "xlsm", "xltx", "xlsb", "xls", "ods"].contains(&&*x.to_string_lossy())
                }) {
                    files.push(p);
                }
            }
        }
        files.sort();
        for f in &files {
            let bytes = std::fs::read(f).unwrap();
            let start = std::time::Instant::now();
            let outcome = std::panic::catch_unwind(|| read(&bytes));
            let ms = start.elapsed().as_millis();
            match outcome {
                Ok(Ok(book)) => {
                    let cells: usize = book.sheets.iter().map(|s| s.cells.len()).sum();
                    println!(
                        "ok   {ms:>6} ms  {:>3} sheets {cells:>8} cells  {}",
                        book.sheets.len(),
                        f.display()
                    );
                }
                Ok(Err(e)) => println!("ERR  {ms:>6} ms  {}: {e}", f.display()),
                Err(_) => println!("PANIC {}", f.display()),
            }
        }
    }
}
