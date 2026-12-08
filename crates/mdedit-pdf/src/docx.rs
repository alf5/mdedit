//! Word documents (.docx), typeset for reading.
//!
//! The package's XML is read directly (zip and roxmltree, both already in
//! the build: no docx crate gives a complete read model without hiding
//! values or pulling in a great deal) and written out as Typst, which is
//! compiled to a PDF for the PDF viewer, as markdown export is.
//!
//! Covered: styles (with `basedOn`, document defaults and the theme's
//! fonts), run formatting, paragraph alignment, indents and spacing,
//! numbered and bulleted lists, tables (column widths, merged cells,
//! borders, shading, table styles' header and banded rows, repeated header
//! rows), pictures, text boxes, hyperlinks, footnotes and endnotes, page
//! and column breaks, sections (page size, margins, columns, headers and
//! footers with page numbers), equations, and tracked changes as accepted.
//!
//! Approximated: tab stops (a right or centred stop fills the line, as in
//! headers and tables of contents; others are a fixed gap), floating
//! pictures and boxes (shown where they're anchored), line and page breaks
//! (Typst's, with the document's fonts when installed, or ones with the
//! same widths). Left out: shapes, charts and SmartArt (a placeholder),
//! comments, and anything needing Word's own layout.
//!
//! As in markdown export, every piece of text goes into the markup as a
//! Typst string, so nothing a document says can be read as Typst code.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::io::{Cursor, Read};

use roxmltree::{Document as Xml, Node, ParsingOptions};
use typst::foundations::Bytes;
use typst::text::Font;

use crate::{FontDb, lit, string};

/// The most one part of the package may unpack to: a zip bomb stops here.
const PART_LIMIT: u64 = 64 << 20;
/// The most all the parts together may unpack to.
const TOTAL_LIMIT: u64 = 512 << 20;
/// Tables, boxes and notes nest no deeper than this.
const MAX_DEPTH: usize = 12;
/// Tables nested deeper than this lay their cells out one after another:
/// each level costs Typst about four levels of its own, and it stops at 64.
const MAX_TABLES: usize = 8;
/// Past this many tables inside one another the rest are left out, and
/// past this many hyperlinks, content controls and the like inside one
/// another, what they hold: reading them recurses, and a crafted file can
/// nest thousands deep.
const MAX_NESTING: usize = 64;
/// Where a page or column break falls inside a paragraph: Typst only allows
/// them between blocks, so the paragraph is split there. XML can't contain
/// U+0001, so no text can be mistaken for it.
const PAGE_BREAK: &str = "\u{1}page\u{1}";
const COLUMN_BREAK: &str = "\u{1}column\u{1}";

/// What a Word document is typeset with.
pub struct DocxOptions {
    /// The app's own fonts (Inter, Source Serif 4, JetBrains Mono), the
    /// fallbacks for fonts that aren't installed.
    pub fonts: Vec<&'static [u8]>,
    /// The system's fonts: those the document names, or ones with the same
    /// widths (Carlito for Calibri, Liberation for Arial, Times New Roman
    /// and Courier New...), are used when installed.
    pub system: Option<FontDb>,
}

/// Typeset a Word document as a PDF.
pub fn docx_to_pdf(bytes: &[u8], title: &str, opts: &DocxOptions) -> Result<Vec<u8>, String> {
    let typeset = docx_to_typst(bytes, title)?;
    let mut fonts = gather_fonts(&typeset.families, opts);
    if typeset.math {
        fonts.extend(Font::iter(Bytes::new(mdedit_core::math::MATH_FONT)));
    }
    crate::compile(typeset.source, typeset.files, fonts)
}

/// A document written out as Typst, with the files it uses and the font
/// families it asks for.
pub(crate) struct Typeset {
    pub source: String,
    pub files: HashMap<String, Vec<u8>>,
    pub families: BTreeSet<String>,
    /// It has equations, which need a maths font.
    pub math: bool,
}

/// The app's fonts and every installed face of the families asked for.
fn gather_fonts(families: &BTreeSet<String>, opts: &DocxOptions) -> Vec<Font> {
    let mut fonts: Vec<Font> = opts
        .fonts
        .iter()
        .flat_map(|f| Font::iter(Bytes::new(*f)))
        .collect();
    let Some(db) = &opts.system else {
        return fonts;
    };
    let have: HashSet<String> = fonts
        .iter()
        .map(|f| f.info().family.to_lowercase())
        .collect();
    let wanted: HashSet<String> = families
        .iter()
        .map(|f| f.to_lowercase())
        .filter(|f| !have.contains(f))
        .collect();
    let ids: Vec<_> = db
        .faces()
        .filter(|face| {
            face.families
                .iter()
                .any(|(name, _)| wanted.contains(&name.to_lowercase()))
        })
        .map(|face| face.id)
        .collect();
    for id in ids {
        db.with_face_data(id, |data, index| {
            if let Some(font) = Font::new(Bytes::new(data.to_vec()), index) {
                fonts.push(font);
            }
        });
    }
    fonts
}

// ---------------------------------------------------------------------------
// The package

struct Package<'b> {
    zip: zip::ZipArchive<Cursor<&'b [u8]>>,
    read: u64,
}

impl<'b> Package<'b> {
    fn open(bytes: &'b [u8]) -> Result<Self, String> {
        // Word encrypts a document by wrapping it in an OLE container, the
        // same kind of file as the old .doc format.
        if bytes.starts_with(&[0xD0, 0xCF, 0x11, 0xE0, 0xA1, 0xB1, 0x1A, 0xE1]) {
            return Err(
                "This Word document is encrypted or in the old .doc format, \
                        which mdedit can't show."
                    .to_string(),
            );
        }
        let zip = zip::ZipArchive::new(Cursor::new(bytes))
            .map_err(|_| "This isn't a Word document: it isn't a zip package.".to_string())?;
        Ok(Package { zip, read: 0 })
    }

    /// A part's bytes, if it's there and not too large.
    fn bytes(&mut self, name: &str) -> Option<Vec<u8>> {
        let name = name.trim_start_matches('/');
        let file = self.zip.by_name(name).ok()?;
        let limit = PART_LIMIT.min(TOTAL_LIMIT.saturating_sub(self.read));
        let mut out = Vec::new();
        file.take(limit + 1).read_to_end(&mut out).ok()?;
        if out.len() as u64 > limit {
            return None;
        }
        self.read += out.len() as u64;
        Some(out)
    }

    /// A part as text: XML in UTF-8 (a byte-order mark is dropped) or
    /// UTF-16.
    fn text(&mut self, name: &str) -> Option<String> {
        let bytes = self.bytes(name)?;
        if let Some(rest) = bytes.strip_prefix(&[0xFF, 0xFE]) {
            let units: Vec<u16> = rest
                .as_chunks::<2>()
                .0
                .iter()
                .map(|c| u16::from_le_bytes(*c))
                .collect();
            return String::from_utf16(&units).ok();
        }
        if let Some(rest) = bytes.strip_prefix(&[0xFE, 0xFF]) {
            let units: Vec<u16> = rest
                .as_chunks::<2>()
                .0
                .iter()
                .map(|c| u16::from_be_bytes(*c))
                .collect();
            return String::from_utf16(&units).ok();
        }
        let bytes = bytes
            .strip_prefix(&[0xEF, 0xBB, 0xBF])
            .map(<[u8]>::to_vec)
            .unwrap_or(bytes);
        String::from_utf8(bytes).ok()
    }

    /// A part's relationships, by id.
    fn rels(&mut self, part: &str) -> HashMap<String, Rel> {
        let (dir, file) = part.rsplit_once('/').unwrap_or(("", part));
        let name = if dir.is_empty() {
            format!("_rels/{file}.rels")
        } else {
            format!("{dir}/_rels/{file}.rels")
        };
        let mut map = HashMap::new();
        let Some(xml) = self.text(&name) else {
            return map;
        };
        let Ok(doc) = parse(&xml) else {
            return map;
        };
        for rel in doc.descendants().filter(|n| local(*n, "Relationship")) {
            let (Some(id), Some(target)) = (rel.attribute("Id"), rel.attribute("Target")) else {
                continue;
            };
            let external = rel.attribute("TargetMode") == Some("External");
            map.insert(
                id.to_string(),
                Rel {
                    target: if external {
                        target.to_string()
                    } else {
                        resolve(part, target)
                    },
                    external,
                    kind: rel
                        .attribute("Type")
                        .and_then(|t| t.rsplit('/').next())
                        .unwrap_or("")
                        .to_string(),
                },
            );
        }
        map
    }
}

struct Rel {
    target: String,
    external: bool,
    /// The last part of its type: "image", "hyperlink", "header"...
    kind: String,
}

/// A relationship's target, from the part it belongs to.
fn resolve(part: &str, target: &str) -> String {
    let mut parts: Vec<&str> = if let Some(abs) = target.strip_prefix('/') {
        return normalise(abs.split('/').collect());
    } else {
        part.split('/').collect()
    };
    parts.pop();
    parts.extend(target.split('/'));
    normalise(parts)
}

fn normalise(parts: Vec<&str>) -> String {
    let mut out: Vec<&str> = Vec::new();
    for p in parts {
        match p {
            "" | "." => {}
            ".." => {
                out.pop();
            }
            p => out.push(p),
        }
    }
    out.join("/")
}

fn parse(xml: &str) -> Result<Xml<'_>, roxmltree::Error> {
    Xml::parse_with_options(
        xml,
        ParsingOptions {
            allow_dtd: false,
            ..ParsingOptions::default()
        },
    )
}

// ---------------------------------------------------------------------------
// XML helpers. WordprocessingML comes in two namespaces (transitional and
// strict); other vocabularies (drawing, maths, VML) are matched by name.

const W_NS: [&str; 2] = [
    "http://schemas.openxmlformats.org/wordprocessingml/2006/main",
    "http://purl.oclc.org/ooxml/wordprocessingml/main",
];
const M_NS: [&str; 2] = [
    "http://schemas.openxmlformats.org/officeDocument/2006/math",
    "http://purl.oclc.org/ooxml/officeDocument/math",
];

fn is_w(n: Node, name: &str) -> bool {
    n.is_element()
        && n.tag_name().name() == name
        && n.tag_name()
            .namespace()
            .is_some_and(|ns| W_NS.contains(&ns))
}

fn is_m(n: Node, name: &str) -> bool {
    n.is_element()
        && n.tag_name().name() == name
        && n.tag_name()
            .namespace()
            .is_some_and(|ns| M_NS.contains(&ns))
}

fn local(n: Node, name: &str) -> bool {
    n.is_element() && n.tag_name().name() == name
}

fn child<'a, 'i>(n: Node<'a, 'i>, name: &str) -> Option<Node<'a, 'i>> {
    n.children().find(|c| is_w(*c, name))
}

fn m_child<'a, 'i>(n: Node<'a, 'i>, name: &str) -> Option<Node<'a, 'i>> {
    n.children().find(|c| is_m(*c, name))
}

/// An attribute in the WordprocessingML namespace (or none).
fn attr<'a>(n: Node<'a, '_>, name: &str) -> Option<&'a str> {
    n.attributes()
        .find(|a| a.name() == name && a.namespace().is_none_or(|ns| W_NS.contains(&ns)))
        .map(|a| a.value())
}

/// An attribute by name alone: `r:id`, `r:embed`, the maths' `m:val`.
fn any_attr<'a>(n: Node<'a, '_>, name: &str) -> Option<&'a str> {
    n.attributes().find(|a| a.name() == name).map(|a| a.value())
}

fn val<'a>(n: Node<'a, '_>) -> Option<&'a str> {
    attr(n, "val")
}

/// A toggle such as `<w:b/>`: on unless its value says off.
fn on(n: Node) -> bool {
    !matches!(val(n), Some("0" | "false" | "off" | "none"))
}

/// A measurement in twentieths of a point, or with a unit (strict files).
fn twips(s: &str) -> Option<f32> {
    let s = s.trim();
    let unit = |suffix: &str, per_pt: f32| {
        s.strip_suffix(suffix)
            .and_then(|n| n.trim().parse::<f32>().ok())
            .map(|n| n * per_pt)
    };
    unit("pt", 1.)
        .or_else(|| unit("in", 72.))
        .or_else(|| unit("mm", 72. / 25.4))
        .or_else(|| unit("cm", 72. / 2.54))
        .or_else(|| unit("pc", 12.))
        .or_else(|| s.parse::<f32>().ok().map(|n| n / 20.))
        .filter(|n| n.is_finite())
}

fn twips_attr(n: Node, name: &str) -> Option<f32> {
    attr(n, name).and_then(twips)
}

/// A length for Typst.
fn pt(v: f32) -> String {
    let v = if v.is_finite() { v } else { 0. };
    let s = format!("{v:.2}");
    let s = s.trim_end_matches('0').trim_end_matches('.');
    format!("{}pt", if s.is_empty() || s == "-" { "0" } else { s })
}

type Rgb = [u8; 3];

fn hex(s: &str) -> Option<Rgb> {
    let s = s.trim().trim_start_matches('#');
    if s.len() != 6 || s.eq_ignore_ascii_case("auto") {
        return None;
    }
    let n = u32::from_str_radix(s, 16).ok()?;
    Some([(n >> 16) as u8, (n >> 8) as u8, n as u8])
}

fn rgb(c: Rgb) -> String {
    format!("rgb(\"#{:02x}{:02x}{:02x}\")", c[0], c[1], c[2])
}

/// The colours `<w:highlight>` names.
fn highlight_color(name: &str) -> Option<Rgb> {
    Some(match name {
        "yellow" => [255, 255, 0],
        "green" => [0, 255, 0],
        "cyan" => [0, 255, 255],
        "magenta" => [255, 0, 255],
        "blue" => [0, 0, 255],
        "red" => [255, 0, 0],
        "darkBlue" => [0, 0, 139],
        "darkCyan" => [0, 139, 139],
        "darkGreen" => [0, 100, 0],
        "darkMagenta" => [139, 0, 139],
        "darkRed" => [139, 0, 0],
        "darkYellow" => [128, 128, 0],
        "darkGray" => [169, 169, 169],
        "lightGray" => [211, 211, 211],
        "black" => [0, 0, 0],
        "white" => [255, 255, 255],
        _ => return None,
    })
}

// ---------------------------------------------------------------------------
// The theme: its fonts, and its colours for `w:themeColor`.

#[derive(Default)]
struct Theme {
    major: Option<String>,
    minor: Option<String>,
    colors: HashMap<String, Rgb>,
}

impl Theme {
    fn parse(xml: &str) -> Theme {
        let mut theme = Theme::default();
        let Ok(doc) = parse(xml) else {
            return theme;
        };
        let latin = |scheme: &str| {
            doc.descendants()
                .find(|n| local(*n, scheme))
                .and_then(|n| n.children().find(|c| local(*c, "latin")))
                .and_then(|n| n.attribute("typeface"))
                .filter(|f| !f.is_empty())
                .map(str::to_string)
        };
        theme.major = latin("majorFont");
        theme.minor = latin("minorFont");
        if let Some(scheme) = doc.descendants().find(|n| local(*n, "clrScheme")) {
            for c in scheme.children().filter(|c| c.is_element()) {
                let value = c.children().find(|v| v.is_element()).and_then(|v| {
                    v.attribute("val")
                        .filter(|_| local(v, "srgbClr"))
                        .or_else(|| v.attribute("lastClr"))
                        .and_then(hex)
                });
                if let Some(rgb) = value {
                    theme.colors.insert(c.tag_name().name().to_string(), rgb);
                }
            }
        }
        theme
    }

    fn font(&self, name: &str) -> Option<String> {
        if name.starts_with("major") {
            self.major.clone()
        } else if name.starts_with("minor") {
            self.minor.clone()
        } else {
            None
        }
    }

    /// A `w:themeColor` (with its tint or shade) as a colour.
    fn color(&self, n: Node, name: &str, tint: &str, shade: &str) -> Option<Rgb> {
        let key = match attr(n, name)? {
            "text1" | "dark1" => "dk1",
            "background1" | "light1" => "lt1",
            "text2" | "dark2" => "dk2",
            "background2" | "light2" => "lt2",
            "hyperlink" => "hlink",
            "followedHyperlink" => "folHlink",
            other => other,
        };
        let mut c = *self.colors.get(key)?;
        let byte = |a: &str| attr(n, a).and_then(|v| u8::from_str_radix(v, 16).ok());
        if let Some(t) = byte(tint) {
            let t = f32::from(t) / 255.;
            c = c.map(|v| (f32::from(v) * t + 255. * (1. - t)).round() as u8);
        }
        if let Some(s) = byte(shade) {
            let s = f32::from(s) / 255.;
            c = c.map(|v| (f32::from(v) * s).round() as u8);
        }
        Some(c)
    }
}

/// A colour attribute with its theme alternative: `w:color` and
/// `w:themeColor`, or `w:fill` and `w:themeFill`. `Some(None)` is "auto".
fn color_of(
    n: Node,
    theme: &Theme,
    name: &str,
    theme_name: &str,
    tint: &str,
    shade: &str,
) -> Option<Option<Rgb>> {
    let value = attr(n, name);
    if let Some(c) = value.and_then(hex) {
        return Some(Some(c));
    }
    if let Some(c) = theme.color(n, theme_name, tint, shade) {
        return Some(Some(c));
    }
    value.map(|_| None)
}

// ---------------------------------------------------------------------------
// Properties

#[derive(Clone, Copy, PartialEq, Debug)]
enum Vert {
    Super,
    Sub,
    Base,
}

#[derive(Clone, Default, PartialEq, Debug)]
struct RunProps {
    style: Option<String>,
    bold: Option<bool>,
    italic: Option<bool>,
    underline: Option<bool>,
    strike: Option<bool>,
    caps: Option<bool>,
    small_caps: Option<bool>,
    hidden: Option<bool>,
    /// `Some(None)` is "auto": the default, black.
    color: Option<Option<Rgb>>,
    highlight: Option<Option<Rgb>>,
    /// In points.
    size: Option<f32>,
    font: Option<String>,
    /// The font for Chinese, Japanese and Korean text.
    east: Option<String>,
    vert: Option<Vert>,
    /// Extra space between letters, in points.
    spacing: Option<f32>,
}

macro_rules! overlay {
    ($self:ident, $over:ident; $($f:ident),*) => {
        $(if $over.$f.is_some() { $self.$f = $over.$f.clone(); })*
    };
}

impl RunProps {
    fn over(&mut self, o: &RunProps) {
        overlay!(self, o; style, bold, italic, underline, strike, caps, small_caps, hidden,
            color, highlight, size, font, east, vert, spacing);
    }

    fn parse(rpr: Option<Node>, theme: &Theme) -> RunProps {
        let mut p = RunProps::default();
        let Some(rpr) = rpr else {
            return p;
        };
        for c in rpr.children().filter(|c| c.is_element()) {
            if !c
                .tag_name()
                .namespace()
                .is_some_and(|ns| W_NS.contains(&ns))
            {
                continue;
            }
            match c.tag_name().name() {
                "rStyle" => p.style = val(c).map(str::to_string),
                "b" => p.bold = Some(on(c)),
                "i" => p.italic = Some(on(c)),
                "u" => p.underline = Some(on(c)),
                "strike" | "dstrike" => p.strike = Some(on(c)),
                "caps" => p.caps = Some(on(c)),
                "smallCaps" => p.small_caps = Some(on(c)),
                "vanish" | "specVanish" => p.hidden = Some(on(c)),
                "webHidden" => {}
                "color" => {
                    p.color = color_of(c, theme, "val", "themeColor", "themeTint", "themeShade")
                }
                "highlight" => p.highlight = Some(val(c).and_then(highlight_color)),
                "shd" => {
                    if let Some(Some(fill)) = color_of(
                        c,
                        theme,
                        "fill",
                        "themeFill",
                        "themeFillTint",
                        "themeFillShade",
                    ) {
                        p.highlight = Some(Some(fill));
                    }
                }
                "sz" => {
                    p.size = val(c)
                        .and_then(|v| v.parse::<f32>().ok())
                        .map(|v| v / 2.)
                        .filter(|v| *v > 0.)
                }
                "rFonts" => {
                    let themed = ["asciiTheme", "hAnsiTheme"]
                        .iter()
                        .find_map(|a| attr(c, a).and_then(|t| theme.font(t)));
                    let named = ["ascii", "hAnsi"]
                        .iter()
                        .find_map(|a| attr(c, a).filter(|f| !f.is_empty()));
                    p.font = themed.or(named.map(str::to_string)).or(p.font);
                    p.east = attr(c, "eastAsiaTheme")
                        .and_then(|t| theme.font(t))
                        .or_else(|| {
                            attr(c, "eastAsia")
                                .filter(|f| !f.is_empty())
                                .map(str::to_string)
                        })
                        .or(p.east);
                }
                "vertAlign" => {
                    p.vert = match val(c) {
                        Some("superscript") => Some(Vert::Super),
                        Some("subscript") => Some(Vert::Sub),
                        Some("baseline") => Some(Vert::Base),
                        _ => None,
                    }
                }
                "spacing" => p.spacing = val(c).and_then(twips),
                _ => {}
            }
        }
        p
    }
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Align {
    Left,
    Center,
    Right,
    Justify,
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum LineRule {
    /// A multiple of single spacing.
    Auto(f32),
    Exact(f32),
    AtLeast(f32),
}

#[derive(Clone, Debug, PartialEq)]
struct Tab {
    kind: String,
    pos: f32,
    leader: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct Border {
    /// Solid, dashed or dotted; `None` draws nothing.
    dash: Option<&'static str>,
    width: f32,
    color: Option<Rgb>,
    /// Space between the line and the text, in points.
    space: f32,
}

impl Border {
    fn parse(n: Node) -> Border {
        let style = val(n).unwrap_or("single");
        let dash = match style {
            "nil" | "none" => None,
            "dashed" | "dashSmallGap" | "dashDotStroked" => Some("dashed"),
            "dotted" => Some("dotted"),
            "dotDash" | "dotDotDash" => Some("dash-dotted"),
            _ => Some("solid"),
        };
        let mut width = attr(n, "sz")
            .and_then(|s| s.parse::<f32>().ok())
            .map(|s| s / 8.)
            .unwrap_or(0.5)
            .clamp(0.25, 12.);
        if style.starts_with("double") || style.starts_with("triple") || style.starts_with("thin") {
            width = (width * 2.).min(6.);
        }
        Border {
            dash,
            width,
            color: attr(n, "color").and_then(hex),
            space: attr(n, "space")
                .and_then(|s| s.parse::<f32>().ok())
                .unwrap_or(0.)
                .clamp(0., 31.),
        }
    }

    fn typst(&self) -> String {
        match self.dash {
            None => "none".into(),
            Some("solid") => format!(
                "{} + {}",
                pt(self.width),
                rgb(self.color.unwrap_or([0, 0, 0]))
            ),
            Some(dash) => format!(
                "(paint: {}, thickness: {}, dash: \"{dash}\")",
                rgb(self.color.unwrap_or([0, 0, 0])),
                pt(self.width)
            ),
        }
    }
}

#[derive(Clone, Default, Debug, PartialEq)]
struct Edges {
    top: Option<Border>,
    bottom: Option<Border>,
    left: Option<Border>,
    right: Option<Border>,
    inside_h: Option<Border>,
    inside_v: Option<Border>,
}

impl Edges {
    fn parse(n: Option<Node>) -> Edges {
        let mut e = Edges::default();
        let Some(n) = n else {
            return e;
        };
        for c in n.children().filter(|c| c.is_element()) {
            let b = Some(Border::parse(c));
            match c.tag_name().name() {
                "top" => e.top = b,
                "bottom" => e.bottom = b,
                "left" | "start" => e.left = b,
                "right" | "end" => e.right = b,
                "insideH" => e.inside_h = b,
                "insideV" => e.inside_v = b,
                _ => {}
            }
        }
        e
    }

    fn over(&mut self, o: &Edges) {
        overlay!(self, o; top, bottom, left, right, inside_h, inside_v);
    }

    fn is_empty(&self) -> bool {
        *self == Edges::default()
    }
}

#[derive(Clone, Default, Debug, PartialEq)]
struct ParaProps {
    style: Option<String>,
    align: Option<Align>,
    left: Option<f32>,
    right: Option<f32>,
    /// Positive: the first line's extra indent; negative: a hanging indent.
    first: Option<f32>,
    before: Option<f32>,
    after: Option<f32>,
    line: Option<LineRule>,
    num_id: Option<String>,
    level: Option<u8>,
    keep_next: Option<bool>,
    break_before: Option<bool>,
    contextual: Option<bool>,
    shade: Option<Option<Rgb>>,
    borders: Option<Edges>,
    tabs: Option<Vec<Tab>>,
}

impl ParaProps {
    fn over(&mut self, o: &ParaProps) {
        overlay!(self, o; style, align, left, right, first, before, after, line, num_id, level,
            keep_next, break_before, contextual, shade, borders);
        // Tab stops add up through the styles; `clear` takes one away.
        if let Some(tabs) = &o.tabs {
            let mut all = self.tabs.take().unwrap_or_default();
            for t in tabs {
                all.retain(|a| (a.pos - t.pos).abs() > 0.5);
                if t.kind != "clear" {
                    all.push(t.clone());
                }
            }
            all.sort_by(|a, b| a.pos.total_cmp(&b.pos));
            self.tabs = Some(all);
        }
    }

    fn parse(ppr: Option<Node>, theme: &Theme) -> ParaProps {
        let mut p = ParaProps::default();
        let Some(ppr) = ppr else {
            return p;
        };
        for c in ppr.children().filter(|c| c.is_element()) {
            if !c
                .tag_name()
                .namespace()
                .is_some_and(|ns| W_NS.contains(&ns))
            {
                continue;
            }
            match c.tag_name().name() {
                "pStyle" => p.style = val(c).map(str::to_string),
                "jc" => {
                    p.align = match val(c) {
                        Some("center") => Some(Align::Center),
                        Some("right" | "end") => Some(Align::Right),
                        Some(
                            "both" | "distribute" | "lowKashida" | "mediumKashida" | "highKashida"
                            | "thaiDistribute",
                        ) => Some(Align::Justify),
                        Some("left" | "start") => Some(Align::Left),
                        _ => None,
                    }
                }
                "ind" => {
                    p.left = twips_attr(c, "left").or_else(|| twips_attr(c, "start"));
                    p.right = twips_attr(c, "right").or_else(|| twips_attr(c, "end"));
                    if let Some(h) = twips_attr(c, "hanging") {
                        p.first = Some(-h);
                    } else if let Some(f) = twips_attr(c, "firstLine") {
                        p.first = Some(f);
                    }
                }
                "spacing" => {
                    let auto = |a: &str| attr(c, a).is_some_and(|v| v == "1" || v == "true");
                    p.before = if auto("beforeAutospacing") {
                        Some(14.)
                    } else {
                        twips_attr(c, "before")
                    };
                    p.after = if auto("afterAutospacing") {
                        Some(14.)
                    } else {
                        twips_attr(c, "after")
                    };
                    if let Some(line) = attr(c, "line").and_then(|l| l.parse::<f32>().ok()) {
                        p.line = Some(match attr(c, "lineRule") {
                            Some("exact") => LineRule::Exact(line / 20.),
                            Some("atLeast") => LineRule::AtLeast(line / 20.),
                            _ => LineRule::Auto(line / 240.),
                        });
                    }
                }
                "numPr" => {
                    if let Some(id) = child(c, "numId").and_then(val) {
                        p.num_id = Some(id.to_string());
                    }
                    if let Some(l) = child(c, "ilvl").and_then(val).and_then(|v| v.parse().ok()) {
                        p.level = Some(l);
                    }
                }
                "keepNext" => p.keep_next = Some(on(c)),
                "pageBreakBefore" => p.break_before = Some(on(c)),
                "contextualSpacing" => p.contextual = Some(on(c)),
                "shd" => {
                    p.shade = color_of(
                        c,
                        theme,
                        "fill",
                        "themeFill",
                        "themeFillTint",
                        "themeFillShade",
                    )
                }
                "pBdr" => p.borders = Some(Edges::parse(Some(c))),
                "tabs" => {
                    p.tabs = Some(
                        c.children()
                            .filter(|t| is_w(*t, "tab"))
                            .filter_map(|t| {
                                Some(Tab {
                                    kind: val(t).unwrap_or("left").to_string(),
                                    pos: twips_attr(t, "pos")?,
                                    leader: attr(t, "leader")
                                        .filter(|l| *l != "none")
                                        .map(str::to_string),
                                })
                            })
                            .collect(),
                    )
                }
                _ => {}
            }
        }
        p
    }
}

#[derive(Clone, Copy, Default, Debug, PartialEq)]
struct Margins {
    top: Option<f32>,
    bottom: Option<f32>,
    left: Option<f32>,
    right: Option<f32>,
}

impl Margins {
    fn parse(n: Option<Node>) -> Margins {
        let mut m = Margins::default();
        let Some(n) = n else {
            return m;
        };
        for c in n.children().filter(|c| c.is_element()) {
            let w = twips_attr(c, "w").map(|v| v.max(0.));
            match c.tag_name().name() {
                "top" => m.top = w,
                "bottom" => m.bottom = w,
                "left" | "start" => m.left = w,
                "right" | "end" => m.right = w,
                _ => {}
            }
        }
        m
    }

    fn over(&mut self, o: &Margins) {
        overlay!(self, o; top, bottom, left, right);
    }
}

#[derive(Clone, Default, Debug)]
struct TableProps {
    style: Option<String>,
    borders: Edges,
    margins: Margins,
    align: Option<Align>,
    indent: Option<f32>,
    shade: Option<Option<Rgb>>,
    /// Which of the style's conditional formats apply: first row, last
    /// row, first column, last column, banded rows, banded columns.
    look: Option<[bool; 6]>,
}

impl TableProps {
    fn parse(n: Option<Node>, theme: &Theme) -> TableProps {
        let mut t = TableProps::default();
        let Some(n) = n else {
            return t;
        };
        t.style = child(n, "tblStyle").and_then(val).map(str::to_string);
        t.borders = Edges::parse(child(n, "tblBorders"));
        t.margins = Margins::parse(child(n, "tblCellMar"));
        t.align = child(n, "jc").and_then(val).and_then(|v| match v {
            "center" => Some(Align::Center),
            "right" | "end" => Some(Align::Right),
            _ => None,
        });
        t.indent = child(n, "tblInd").and_then(|i| twips_attr(i, "w"));
        t.shade = child(n, "shd").and_then(|s| {
            color_of(
                s,
                theme,
                "fill",
                "themeFill",
                "themeFillTint",
                "themeFillShade",
            )
        });
        if let Some(look) = child(n, "tblLook") {
            let bit = |name: &str, mask: u32| {
                attr(look, name)
                    .map(|v| v == "1" || v == "true")
                    .or_else(|| {
                        val(look)
                            .and_then(|v| u32::from_str_radix(v, 16).ok())
                            .map(|v| v & mask != 0)
                    })
            };
            let first_row = bit("firstRow", 0x20).unwrap_or(true);
            let last_row = bit("lastRow", 0x40).unwrap_or(false);
            let first_col = bit("firstColumn", 0x80).unwrap_or(true);
            let last_col = bit("lastColumn", 0x100).unwrap_or(false);
            let no_h = bit("noHBand", 0x200).unwrap_or(false);
            let no_v = bit("noVBand", 0x400).unwrap_or(true);
            t.look = Some([first_row, last_row, first_col, last_col, !no_h, !no_v]);
        }
        t
    }

    fn over(&mut self, o: &TableProps) {
        if o.style.is_some() {
            self.style = o.style.clone();
        }
        self.borders.over(&o.borders);
        self.margins.over(&o.margins);
        overlay!(self, o; align, indent, shade, look);
    }
}

#[derive(Clone, Default, Debug)]
struct CellProps {
    span: usize,
    /// `Some(true)` starts a vertical merge, `Some(false)` continues one.
    vmerge: Option<bool>,
    shade: Option<Option<Rgb>>,
    borders: Edges,
    margins: Margins,
    valign: Option<&'static str>,
}

impl CellProps {
    fn parse(n: Option<Node>, theme: &Theme) -> CellProps {
        let mut c = CellProps {
            span: 1,
            ..CellProps::default()
        };
        let Some(n) = n else {
            return c;
        };
        c.span = child(n, "gridSpan")
            .and_then(val)
            .and_then(|v| v.parse().ok())
            .unwrap_or(1usize)
            .clamp(1, 64);
        c.vmerge = child(n, "vMerge").map(|v| val(v) == Some("restart"));
        c.shade = child(n, "shd").and_then(|s| {
            color_of(
                s,
                theme,
                "fill",
                "themeFill",
                "themeFillTint",
                "themeFillShade",
            )
        });
        c.borders = Edges::parse(child(n, "tcBorders"));
        c.margins = Margins::parse(child(n, "tcMar"));
        c.valign = child(n, "vAlign").and_then(val).and_then(|v| match v {
            "center" => Some("horizon"),
            "bottom" => Some("bottom"),
            _ => None,
        });
        c
    }
}

/// One of a table style's conditional formats (`w:tblStylePr`).
#[derive(Clone, Default, Debug)]
struct Cond {
    ppr: ParaProps,
    rpr: RunProps,
    shade: Option<Option<Rgb>>,
    borders: Edges,
}

// ---------------------------------------------------------------------------
// Styles

#[derive(Default)]
struct Style {
    based_on: Option<String>,
    ppr: ParaProps,
    rpr: RunProps,
    tbl: TableProps,
    conds: HashMap<String, Cond>,
}

#[derive(Default)]
struct Styles {
    by_id: HashMap<String, Style>,
    doc_p: ParaProps,
    doc_r: RunProps,
    default_para: Option<String>,
    default_table: Option<String>,
}

impl Styles {
    fn parse(xml: &str, theme: &Theme) -> Styles {
        let mut s = Styles::default();
        let Ok(doc) = parse(xml) else {
            return s;
        };
        let root = doc.root_element();
        if let Some(d) = child(root, "docDefaults") {
            s.doc_r = RunProps::parse(child(d, "rPrDefault").and_then(|r| child(r, "rPr")), theme);
            s.doc_p = ParaProps::parse(child(d, "pPrDefault").and_then(|p| child(p, "pPr")), theme);
        }
        for st in root.children().filter(|c| is_w(*c, "style")) {
            let Some(id) = attr(st, "styleId") else {
                continue;
            };
            let kind = attr(st, "type").unwrap_or("paragraph");
            let default = attr(st, "default").is_some_and(|d| d == "1" || d == "true");
            if default && kind == "paragraph" {
                s.default_para = Some(id.to_string());
            }
            if default && kind == "table" {
                s.default_table = Some(id.to_string());
            }
            let mut style = Style {
                based_on: child(st, "basedOn").and_then(val).map(str::to_string),
                ppr: ParaProps::parse(child(st, "pPr"), theme),
                rpr: RunProps::parse(child(st, "rPr"), theme),
                tbl: TableProps::parse(child(st, "tblPr"), theme),
                conds: HashMap::new(),
            };
            // A style's own `pStyle` would be itself.
            style.ppr.style = None;
            style.rpr.style = None;
            if let Some(tc) = child(st, "tcPr") {
                let cell = CellProps::parse(Some(tc), theme);
                style.tbl.borders.over(&cell.borders);
                if cell.shade.is_some() {
                    style.tbl.shade = cell.shade;
                }
            }
            for c in st.children().filter(|c| is_w(*c, "tblStylePr")) {
                let Some(kind) = attr(c, "type") else {
                    continue;
                };
                let cell = CellProps::parse(child(c, "tcPr"), theme);
                let tbl = TableProps::parse(child(c, "tblPr"), theme);
                let mut borders = tbl.borders.clone();
                borders.over(&cell.borders);
                style.conds.insert(
                    kind.to_string(),
                    Cond {
                        ppr: ParaProps::parse(child(c, "pPr"), theme),
                        rpr: RunProps::parse(child(c, "rPr"), theme),
                        shade: cell.shade.or(tbl.shade),
                        borders,
                    },
                );
            }
            s.by_id.insert(id.to_string(), style);
        }
        s
    }

    /// A style and those it's based on, the most basic first.
    fn chain(&self, id: Option<&str>) -> Vec<&Style> {
        let mut out = Vec::new();
        let mut next = id.map(str::to_string);
        while let Some(id) = next {
            let Some(style) = self.by_id.get(&id) else {
                break;
            };
            if out.len() > 16 {
                break;
            }
            out.push(style);
            next = style.based_on.clone();
        }
        out.reverse();
        out
    }

    fn para(&self, id: Option<&str>) -> (ParaProps, RunProps) {
        let mut p = ParaProps::default();
        let mut r = RunProps::default();
        for s in self.chain(id) {
            p.over(&s.ppr);
            r.over(&s.rpr);
        }
        (p, r)
    }

    fn run(&self, id: &str) -> RunProps {
        let mut r = RunProps::default();
        for s in self.chain(Some(id)) {
            r.over(&s.rpr);
        }
        r
    }

    /// A table style: its table properties, the paragraph and run
    /// properties it gives its text, and its conditional formats.
    fn table(&self, id: Option<&str>) -> (TableProps, ParaProps, RunProps, HashMap<String, Cond>) {
        let mut t = TableProps::default();
        let mut p = ParaProps::default();
        let mut r = RunProps::default();
        let mut conds: HashMap<String, Cond> = HashMap::new();
        for s in self.chain(id) {
            t.over(&s.tbl);
            p.over(&s.ppr);
            r.over(&s.rpr);
            for (k, c) in &s.conds {
                let e = conds.entry(k.clone()).or_default();
                e.ppr.over(&c.ppr);
                e.rpr.over(&c.rpr);
                if c.shade.is_some() {
                    e.shade = c.shade;
                }
                e.borders.over(&c.borders);
            }
        }
        (t, p, r, conds)
    }
}

// ---------------------------------------------------------------------------
// Numbering

#[derive(Clone, Default)]
struct Level {
    start: u32,
    fmt: String,
    text: String,
    ppr: ParaProps,
    rpr: RunProps,
    suffix: String,
    legal: bool,
}

impl Level {
    fn parse(n: Node, theme: &Theme) -> Level {
        Level {
            start: child(n, "start")
                .and_then(val)
                .and_then(|v| v.parse().ok())
                .unwrap_or(1),
            fmt: child(n, "numFmt")
                .and_then(val)
                .unwrap_or("decimal")
                .to_string(),
            text: child(n, "lvlText").and_then(val).unwrap_or("").to_string(),
            ppr: ParaProps::parse(child(n, "pPr"), theme),
            rpr: RunProps::parse(child(n, "rPr"), theme),
            suffix: child(n, "suff").and_then(val).unwrap_or("tab").to_string(),
            legal: child(n, "isLgl").is_some_and(on),
        }
    }
}

struct Num {
    abstract_id: String,
    overrides: HashMap<u8, (Option<u32>, Option<Level>)>,
}

#[derive(Default)]
struct Numbering {
    abstracts: HashMap<String, Vec<Option<Level>>>,
    /// An abstract numbering that only points at a numbering style.
    links: HashMap<String, String>,
    nums: HashMap<String, Num>,
    /// Each list's counters, by abstract numbering: `None` until a level
    /// is used (or after a higher one moves on).
    counters: HashMap<String, [Option<u32>; 9]>,
    /// Lists whose start override has been applied.
    started: HashSet<String>,
}

impl Numbering {
    fn parse(xml: &str, theme: &Theme) -> Numbering {
        let mut n = Numbering::default();
        let Ok(doc) = parse(xml) else {
            return n;
        };
        let root = doc.root_element();
        for a in root.children().filter(|c| is_w(*c, "abstractNum")) {
            let Some(id) = attr(a, "abstractNumId") else {
                continue;
            };
            let mut levels = vec![None; 9];
            for l in a.children().filter(|c| is_w(*c, "lvl")) {
                let Some(i) = attr(l, "ilvl").and_then(|v| v.parse::<usize>().ok()) else {
                    continue;
                };
                if i < 9 {
                    levels[i] = Some(Level::parse(l, theme));
                }
            }
            if let Some(link) = child(a, "numStyleLink").and_then(val) {
                n.links.insert(id.to_string(), link.to_string());
            }
            n.abstracts.insert(id.to_string(), levels);
        }
        for num in root.children().filter(|c| is_w(*c, "num")) {
            let (Some(id), Some(abs)) = (
                attr(num, "numId"),
                child(num, "abstractNumId").and_then(val),
            ) else {
                continue;
            };
            let mut overrides = HashMap::new();
            for o in num.children().filter(|c| is_w(*c, "lvlOverride")) {
                let Some(i) = attr(o, "ilvl").and_then(|v| v.parse::<u8>().ok()) else {
                    continue;
                };
                let start = child(o, "startOverride")
                    .and_then(val)
                    .and_then(|v| v.parse().ok());
                let level = child(o, "lvl").map(|l| Level::parse(l, theme));
                overrides.insert(i, (start, level));
            }
            n.nums.insert(
                id.to_string(),
                Num {
                    abstract_id: abs.to_string(),
                    overrides,
                },
            );
        }
        n
    }

    /// The abstract numbering a list uses, following a numbering style's
    /// link to the list it names.
    fn abstract_of(&self, num_id: &str, styles: &Styles) -> Option<String> {
        let abs = &self.nums.get(num_id)?.abstract_id;
        if let Some(link) = self.links.get(abs) {
            let (p, _) = styles.para(Some(link));
            if let Some(target) = p.num_id
                && target != num_id
                && let Some(num) = self.nums.get(&target)
            {
                return Some(num.abstract_id.clone());
            }
        }
        Some(abs.clone())
    }

    fn level(&self, num_id: &str, abs: &str, ilvl: u8) -> Option<Level> {
        if let Some((_, Some(level))) = self.nums.get(num_id)?.overrides.get(&ilvl) {
            return Some(level.clone());
        }
        self.abstracts.get(abs)?.get(ilvl as usize)?.clone()
    }

    /// The next label of list `num_id` at `ilvl`, and its level.
    fn next(&mut self, num_id: &str, ilvl: u8, styles: &Styles) -> Option<(String, Level)> {
        if num_id == "0" {
            return None;
        }
        let ilvl = ilvl.min(8);
        let abs = self.abstract_of(num_id, styles)?;
        let level = self.level(num_id, &abs, ilvl)?;
        let levels: Vec<Option<Level>> = (0..9).map(|i| self.level(num_id, &abs, i)).collect();
        let counters = self.counters.entry(abs.clone()).or_insert([None; 9]);
        if self.started.insert(num_id.to_string())
            && let Some(num) = self.nums.get(num_id)
        {
            for (i, (start, _)) in &num.overrides {
                if let Some(s) = start
                    && (*i as usize) < 9
                {
                    counters[*i as usize] = Some(s.saturating_sub(1));
                }
            }
        }
        let i = ilvl as usize;
        counters[i] = Some(counters[i].map_or(level.start, |c| c + 1));
        for c in counters.iter_mut().skip(i + 1) {
            *c = None;
        }
        let counters = *counters;
        let mut label = String::new();
        let mut chars = level.text.chars().peekable();
        while let Some(c) = chars.next() {
            if c == '%'
                && let Some(d) = chars.peek().and_then(|d| d.to_digit(10))
                && (1..=9).contains(&d)
            {
                chars.next();
                let k = d as usize - 1;
                let lv = levels[k].clone().unwrap_or_default();
                let n = counters[k].unwrap_or(lv.start.max(1));
                let fmt = if level.legal && k < i {
                    "decimal"
                } else {
                    lv.fmt.as_str()
                };
                label.push_str(&format_number(n, fmt));
            } else {
                label.push(c);
            }
        }
        if level.fmt == "bullet" {
            let font = level.rpr.font.as_deref();
            label = label.chars().map(|c| symbol_char(c, font)).collect();
        }
        Some((label, level))
    }
}

/// A list number in one of Word's formats.
fn format_number(n: u32, fmt: &str) -> String {
    match fmt {
        "decimalZero" => format!("{n:02}"),
        "lowerLetter" => letters(n, false),
        "upperLetter" => letters(n, true),
        "lowerRoman" => roman(n).to_lowercase(),
        "upperRoman" => roman(n),
        "none" | "bullet" => String::new(),
        "ordinal" => {
            let suffix = match (n % 10, n % 100) {
                (_, 11..=13) => "th",
                (1, _) => "st",
                (2, _) => "nd",
                (3, _) => "rd",
                _ => "th",
            };
            format!("{n}{suffix}")
        }
        "decimalEnclosedCircle" if (1..=20).contains(&n) => {
            char::from_u32(0x2460 + n - 1).map_or(n.to_string(), String::from)
        }
        _ => n.to_string(),
    }
}

/// a, b, ... z, aa, bb, ... as Word counts.
fn letters(n: u32, upper: bool) -> String {
    if n == 0 {
        return "0".into();
    }
    let i = (n - 1) % 26;
    let times = (n - 1) / 26 + 1;
    let base = if upper { b'A' } else { b'a' };
    std::iter::repeat_n((base + i as u8) as char, times.min(8) as usize).collect()
}

fn roman(mut n: u32) -> String {
    if n == 0 || n >= 4000 {
        return n.to_string();
    }
    const TABLE: [(u32, &str); 13] = [
        (1000, "M"),
        (900, "CM"),
        (500, "D"),
        (400, "CD"),
        (100, "C"),
        (90, "XC"),
        (50, "L"),
        (40, "XL"),
        (10, "X"),
        (9, "IX"),
        (5, "V"),
        (4, "IV"),
        (1, "I"),
    ];
    let mut out = String::new();
    for (v, s) in TABLE {
        while n >= v {
            out.push_str(s);
            n -= v;
        }
    }
    out
}

/// Symbol and Wingdings put their glyphs in the private use area; these
/// are the ones lists and checkboxes use, as Unicode.
fn symbol_char(c: char, font: Option<&str>) -> char {
    let code = c as u32;
    let code = if (0xF000..=0xF0FF).contains(&code) {
        code - 0xF000
    } else if font.is_some_and(|f| f.contains("Symbol") || f.contains("Wingdings")) && code < 0x100
    {
        code
    } else {
        return c;
    };
    let wingdings = font.is_some_and(|f| f.contains("Wingdings"));
    if wingdings {
        match code {
            0xA7 => '▪',
            0xD8 => '➢',
            0xFC => '✓',
            0xFB => '✗',
            0x76 => '❖',
            0x71 => '❑',
            0x6E => '■',
            0x6C => '●',
            0x77 => '⬥',
            0xA8 => '◻',
            0x6F => '□',
            0xFE => '☑',
            0xE0 => '→',
            0xE8 => '➔',
            0x4A => '☺',
            _ => '•',
        }
    } else {
        match code {
            0xB7 => '•',
            0xA7 => '♣',
            0xA8 => '♦',
            0xA9 => '♥',
            0xAA => '♠',
            0xAE => '→',
            0xD8 => '¬',
            0xB0 => '°',
            0xB1 => '±',
            0xB4 => '×',
            0xB8 => '÷',
            0x2D => '−',
            0x3D => '=',
            0x61..=0x7A | 0x41..=0x5A => greek(code as u8).unwrap_or('•'),
            _ => '•',
        }
    }
}

/// The Symbol font's letters are Greek.
fn greek(c: u8) -> Option<char> {
    let lower = "αβχδεφγηιϕκλμνοπθρστυϖωξψζ";
    let upper = "ΑΒΧΔΕΦΓΗΙϑΚΛΜΝΟΠΘΡΣΤΥςΩΞΨΖ";
    match c {
        b'a'..=b'z' => lower.chars().nth((c - b'a') as usize),
        b'A'..=b'Z' => upper.chars().nth((c - b'A') as usize),
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// Fonts

/// The families to ask Typst for, in order: the one named, others with the
/// same widths, then the app's own font of the same kind.
fn font_list(name: &str) -> Vec<String> {
    let lower = name.to_lowercase();
    let mut out = vec![name.to_string()];
    let same: &[&str] = match lower.as_str() {
        "calibri" | "calibri light" => &["Carlito"],
        "cambria" | "cambria math" => &["Caladea"],
        "arial" | "helvetica" | "arial nova" => &["Liberation Sans", "Arimo"],
        "times new roman" | "times" => &["Liberation Serif", "Tinos"],
        "courier new" | "courier" => &["Liberation Mono", "Cousine"],
        "georgia" => &["Gelasio"],
        "arial narrow" => &["Liberation Sans Narrow"],
        "verdana" | "tahoma" | "segoe ui" => &["DejaVu Sans"],
        "aptos" | "aptos display" => &["Carlito"],
        _ => &[],
    };
    out.extend(same.iter().map(|s| s.to_string()));
    let serif = [
        "times",
        "cambria",
        "georgia",
        "garamond",
        "book",
        "serif",
        "roman",
        "palatino",
        "baskerville",
        "minion",
        "caslon",
        "century",
        "bodoni",
        "didot",
        "constantia",
    ];
    let mono = [
        "courier",
        "consolas",
        "mono",
        "code",
        "menlo",
        "lucida console",
    ];
    let fallback = if mono.iter().any(|m| lower.contains(m)) {
        "JetBrains Mono"
    } else if serif.iter().any(|s| lower.contains(s)) && !lower.contains("sans") {
        "Source Serif 4"
    } else {
        "Inter"
    };
    out.push(fallback.into());
    out
}

/// Scripts the app's own fonts (Latin, Greek, Cyrillic) don't cover: an
/// installed font for them is loaded, and Typst falls back to it.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
enum Script {
    Cjk,
    Arabic,
    Hebrew,
    Thai,
    Devanagari,
    Other,
}

impl Script {
    fn of(c: char) -> Option<Script> {
        let n = c as u32;
        Some(match n {
            0..=0x058F => return None,
            0x0590..=0x05FF => Script::Hebrew,
            0x0600..=0x06FF | 0x0750..=0x077F | 0xFB50..=0xFDFF | 0xFE70..=0xFEFF => Script::Arabic,
            0x0900..=0x097F => Script::Devanagari,
            0x0E00..=0x0E7F => Script::Thai,
            0x1100..=0x11FF
            | 0x2E80..=0x9FFF
            | 0xAC00..=0xD7AF
            | 0xF900..=0xFAFF
            | 0xFF00..=0xFFEF
            | 0x20000..=0x2FFFF => Script::Cjk,
            0x2000..=0x2BFF | 0xE000..=0xF8FF | 0xFE00..=0xFE0F => return None,
            _ => Script::Other,
        })
    }

    fn fonts(self) -> &'static [&'static str] {
        match self {
            Script::Cjk => &[
                "Noto Sans CJK JP",
                "Noto Sans CJK SC",
                "Noto Sans CJK TC",
                "Noto Sans CJK KR",
                "Noto Serif CJK JP",
                "Source Han Sans",
                "Source Han Sans JP",
                "WenQuanYi Zen Hei",
                "WenQuanYi Micro Hei",
                "Droid Sans Fallback",
                "Yu Gothic",
                "MS Gothic",
                "Microsoft YaHei",
                "Malgun Gothic",
                "Hiragino Sans",
                "PingFang SC",
                "Apple SD Gothic Neo",
            ],
            Script::Arabic => &[
                "Noto Sans Arabic",
                "Noto Naskh Arabic",
                "Noto Kufi Arabic",
                "DejaVu Sans",
                "Arial",
                "Geeza Pro",
            ],
            Script::Hebrew => &[
                "Noto Sans Hebrew",
                "DejaVu Sans",
                "Liberation Sans",
                "Arial",
            ],
            Script::Thai => &["Noto Sans Thai", "Tahoma", "Thonburi"],
            Script::Devanagari => &["Noto Sans Devanagari", "Mangal", "Kohinoor Devanagari"],
            Script::Other => &["Noto Sans", "DejaVu Sans", "Segoe UI Symbol"],
        }
    }
}

// ---------------------------------------------------------------------------
// The writer

/// A section's page: size, margins, columns, headers and footers.
#[derive(Clone, Default, PartialEq)]
struct Page {
    width: f32,
    height: f32,
    top: f32,
    bottom: f32,
    left: f32,
    right: f32,
    header: f32,
    footer: f32,
    columns: u32,
    gap: f32,
    /// Header and footer parts: default and first page.
    headers: [Option<String>; 2],
    footers: [Option<String>; 2],
    title_page: bool,
    continuous: bool,
}

impl Page {
    fn parse(sect: Option<Node>, rels: &HashMap<String, Rel>) -> Page {
        let mut p = Page {
            width: 612.,
            height: 792.,
            top: 72.,
            bottom: 72.,
            left: 72.,
            right: 72.,
            header: 36.,
            footer: 36.,
            columns: 1,
            gap: 36.,
            ..Page::default()
        };
        let Some(s) = sect else {
            return p;
        };
        if let Some(sz) = child(s, "pgSz") {
            p.width = twips_attr(sz, "w").unwrap_or(p.width).clamp(72., 14400.);
            p.height = twips_attr(sz, "h").unwrap_or(p.height).clamp(72., 14400.);
        }
        if let Some(m) = child(s, "pgMar") {
            let get = |a: &str, d: f32| twips_attr(m, a).map(f32::abs).unwrap_or(d);
            p.top = get("top", p.top);
            p.bottom = get("bottom", p.bottom);
            p.left = get("left", p.left) + get("gutter", 0.);
            p.right = get("right", p.right);
            p.header = get("header", p.header);
            p.footer = get("footer", p.footer);
        }
        // Margins can't leave less than an inch of page.
        p.left = p.left.min(p.width - 72.).max(0.);
        p.right = p.right.min(p.width - 72. - p.left).max(0.);
        p.top = p.top.min(p.height - 72.).max(0.);
        p.bottom = p.bottom.min(p.height - 72. - p.top).max(0.);
        if let Some(c) = child(s, "cols") {
            p.columns = attr(c, "num")
                .and_then(|n| n.parse().ok())
                .unwrap_or(1u32)
                .clamp(1, 12);
            p.gap = twips_attr(c, "space").unwrap_or(36.);
        }
        p.title_page = child(s, "titlePg").is_some_and(on);
        p.continuous = child(s, "type").and_then(val) == Some("continuous");
        for (name, slot) in [("headerReference", 0), ("footerReference", 1)] {
            for r in s.children().filter(|c| is_w(*c, name)) {
                let index = match attr(r, "type") {
                    Some("first") => 1,
                    Some("even") => continue,
                    _ => 0,
                };
                let Some(rel) = any_attr(r, "id").and_then(|id| rels.get(id)) else {
                    continue;
                };
                if slot == 0 {
                    p.headers[index] = Some(rel.target.clone());
                } else {
                    p.footers[index] = Some(rel.target.clone());
                }
            }
        }
        p
    }

    /// Whether a new section with this page needs a new page.
    fn same_layout(&self, o: &Page) -> bool {
        self.width == o.width
            && self.height == o.height
            && self.top == o.top
            && self.bottom == o.bottom
            && self.left == o.left
            && self.right == o.right
            && self.columns == o.columns
            && self.headers == o.headers
            && self.footers == o.footers
    }
}

/// A field (`w:fldChar`) being read: its instruction, and whether its
/// result is showing yet.
struct Field {
    instr: String,
    shown: bool,
    /// The result is replaced (a page number drawn by Typst).
    replaced: bool,
}

/// The text of a run waiting to be written, with its look.
struct Pending {
    props: RunProps,
    text: String,
}

struct Writer<'b, 'd> {
    pkg: Package<'b>,
    styles: Styles,
    numbering: Numbering,
    theme: Theme,
    /// The part being written, and its relationships.
    part: String,
    rels: HashMap<String, Rel>,
    notes: HashMap<String, Node<'d, 'd>>,
    files: HashMap<String, Vec<u8>>,
    /// Pictures already added, by part name.
    pictures: HashMap<String, String>,
    families: BTreeSet<String>,
    out: String,
    pending: Option<Pending>,
    /// The paragraph's own look, which runs are written against.
    para_base: Option<RunProps>,
    fields: Vec<Field>,
    depth: usize,
    /// How many tables the writer is inside.
    tables: usize,
    /// How many hyperlinks, fields and the like the text is inside.
    inlines: usize,
    /// In the main flow, where page breaks are allowed.
    top: bool,
    /// Space owed after the last block (its `after`), in points.
    gap: f32,
    prev_style: Option<String>,
    /// The table style's paragraph and run properties, in a cell.
    cell_base: Vec<(ParaProps, RunProps)>,
    /// The paragraph's tab stops, and how many tabs have been written.
    tabs: Vec<Tab>,
    tab_count: usize,
    sections: usize,
    math: bool,
    /// Scripts the text uses that the app's fonts don't cover.
    scripts: BTreeSet<Script>,
}

/// Write a document out as Typst.
pub(crate) fn docx_to_typst(bytes: &[u8], title: &str) -> Result<Typeset, String> {
    let mut pkg = Package::open(bytes)?;
    let root_rels = pkg.rels("");
    let main = root_rels
        .values()
        .find(|r| r.kind == "officeDocument")
        .map(|r| r.target.clone())
        .unwrap_or_else(|| "word/document.xml".into());
    let document = pkg
        .text(&main)
        .ok_or("This isn't a Word document: it has no document part.")?;
    let rels = pkg.rels(&main);
    let target = |kind: &str| {
        rels.values()
            .find(|r| r.kind == kind && !r.external)
            .map(|r| r.target.clone())
    };
    let theme = target("theme")
        .and_then(|t| pkg.text(&t))
        .map(|x| Theme::parse(&x))
        .unwrap_or_default();
    let styles = target("styles")
        .and_then(|t| pkg.text(&t))
        .map(|x| Styles::parse(&x, &theme))
        .unwrap_or_default();
    let numbering = target("numbering")
        .and_then(|t| pkg.text(&t))
        .map(|x| Numbering::parse(&x, &theme))
        .unwrap_or_default();
    let footnotes_part = target("footnotes");
    let endnotes_part = target("endnotes");
    let footnotes = footnotes_part.as_ref().and_then(|t| pkg.text(t));
    let endnotes = endnotes_part.as_ref().and_then(|t| pkg.text(t));
    let foot_doc = footnotes.as_deref().and_then(|x| parse(x).ok());
    let end_doc = endnotes.as_deref().and_then(|x| parse(x).ok());
    let mut notes = HashMap::new();
    for (prefix, doc) in [("f", &foot_doc), ("e", &end_doc)] {
        let Some(doc) = doc else { continue };
        for n in doc
            .root_element()
            .children()
            .filter(|c| is_w(*c, "footnote") || is_w(*c, "endnote"))
        {
            // Separators are drawn by Typst.
            if attr(n, "type").is_some_and(|t| t != "normal") {
                continue;
            }
            if let Some(id) = attr(n, "id") {
                notes.insert(format!("{prefix}{id}"), n);
            }
        }
    }
    let doc = parse(&document).map_err(|e| format!("This Word document is damaged ({e})."))?;
    let body = doc
        .root_element()
        .children()
        .find(|c| is_w(*c, "body"))
        .ok_or("This Word document has no body.")?;

    let mut w = Writer {
        pkg,
        styles,
        numbering,
        theme,
        part: main.clone(),
        rels,
        notes,
        files: HashMap::new(),
        pictures: HashMap::new(),
        families: BTreeSet::new(),
        out: String::new(),
        pending: None,
        para_base: None,
        fields: Vec::new(),
        depth: 0,
        tables: 0,
        inlines: 0,
        top: true,
        gap: 0.,
        prev_style: None,
        cell_base: Vec::new(),
        tabs: Vec::new(),
        tab_count: 0,
        sections: 0,
        math: false,
        scripts: BTreeSet::new(),
    };
    w.preamble(title);
    w.body(body);
    for script in &w.scripts {
        w.families
            .extend(script.fonts().iter().map(|f| f.to_string()));
    }
    Ok(Typeset {
        source: w.out,
        files: w.files,
        families: w.families,
        math: w.math,
    })
}

impl<'b, 'd> Writer<'b, 'd> {
    fn preamble(&mut self, title: &str) {
        let r = self.styles.doc_r.clone();
        let size = r.size.unwrap_or(10.);
        let font = r
            .font
            .clone()
            .or_else(|| self.theme.minor.clone())
            .unwrap_or_else(|| "Times New Roman".into());
        let fonts = self.fonts(&font);
        self.out.push_str(&format!(
            "#set document(title: {title})\n\
             #set text(font: {fonts}, size: {size}, fill: black, top-edge: \"ascender\", \
             bottom-edge: \"descender\", hyphenate: false, fallback: true)\n\
             #set par(spacing: 0pt, leading: 0pt, linebreaks: \"simple\", justify: false)\n\
             #set block(spacing: 0pt)\n\
             #set table(stroke: none, inset: (x: 5.4pt, y: 0pt))\n\
             #show link: it => it\n\
             #show math.equation: set text(font: \"STIX Two Math\")\n",
            title = string(title),
            size = pt(size),
        ));
    }

    /// `("Calibri", "Carlito", "Inter")`, remembering the families.
    fn fonts(&mut self, name: &str) -> String {
        let list = font_list(name);
        let items: Vec<String> = list.iter().map(|f| string(f)).collect();
        self.families.extend(list);
        format!("({},)", items.join(", "))
    }

    // -- Blocks ----------------------------------------------------------

    /// The body: sections, each with its page, then their blocks.
    fn body(&mut self, body: Node) {
        let mut blocks = Vec::new();
        flatten(body, &mut blocks);
        let mut sections: Vec<(Vec<Node>, Option<Node>)> = vec![(Vec::new(), None)];
        for b in blocks {
            if is_w(b, "sectPr") {
                sections.last_mut().expect("a section").1 = Some(b);
                continue;
            }
            sections.last_mut().expect("a section").0.push(b);
            let ends = is_w(b, "p") && child(b, "pPr").and_then(|p| child(p, "sectPr")).is_some();
            if ends {
                let sect = child(b, "pPr").and_then(|p| child(p, "sectPr"));
                sections.last_mut().expect("a section").1 = sect;
                sections.push((Vec::new(), None));
            }
        }
        if sections.len() > 1
            && sections
                .last()
                .is_some_and(|s| s.0.is_empty() && s.1.is_none())
        {
            sections.pop();
        }
        let mut last: Option<Page> = None;
        for (blocks, sect) in sections {
            if blocks.is_empty() && last.is_some() {
                continue;
            }
            let page = Page::parse(sect, &self.rels);
            let keep = page.continuous && last.as_ref().is_some_and(|l| l.same_layout(&page));
            if !keep {
                self.page(&page);
            }
            last = Some(page);
            for b in blocks {
                self.block(b);
            }
        }
    }

    fn page(&mut self, page: &Page) {
        self.sections += 1;
        let n = self.sections;
        let header = self.header_footer(&page.headers, page.title_page, n);
        let footer = self.header_footer(&page.footers, page.title_page, n);
        // Typst raises the header into the top margin from the text; Word
        // measures it from the page's edge. A line is about 14pt.
        let ascent = (page.top - page.header - 14.).max(4.);
        let descent = (page.bottom - page.footer - 14.).max(4.);
        self.out.push_str(&format!(
            "#set page(width: {}, height: {}, margin: (top: {}, bottom: {}, left: {}, right: {}), \
             header: {header}, footer: {footer}, header-ascent: {}, footer-descent: {}, columns: {})\n",
            pt(page.width),
            pt(page.height),
            pt(page.top),
            pt(page.bottom),
            pt(page.left),
            pt(page.right),
            pt(ascent),
            pt(descent),
            page.columns,
        ));
        if page.columns > 1 {
            self.out
                .push_str(&format!("#set columns(gutter: {})\n", pt(page.gap)));
        }
        self.out
            .push_str(&format!("#metadata(none) <docx-section-{n}>\n"));
        self.gap = 0.;
    }

    /// A header or footer, with a different one on the section's first
    /// page if it has one.
    fn header_footer(&mut self, parts: &[Option<String>; 2], title: bool, n: usize) -> String {
        let default = parts[0].clone().map(|p| self.part_content(&p));
        let first = if title {
            Some(
                parts[1]
                    .clone()
                    .map(|p| self.part_content(&p))
                    .unwrap_or_default(),
            )
        } else {
            None
        };
        match (default, first) {
            (None, None) => "none".into(),
            (Some(d), None) => format!("[{d}]"),
            (d, Some(f)) => format!(
                "context {{ if query(<docx-section-{n}>).first().location().page() == here().page() {{ [{f}] }} else {{ [{}] }} }}",
                d.unwrap_or_default()
            ),
        }
    }

    /// A header or footer part's content.
    fn part_content(&mut self, part: &str) -> String {
        let Some(xml) = self.pkg.text(part) else {
            return String::new();
        };
        let Ok(doc) = parse(&xml) else {
            return String::new();
        };
        let rels = self.pkg.rels(part);
        let saved_rels = std::mem::replace(&mut self.rels, rels);
        let saved_part = std::mem::replace(&mut self.part, part.to_string());
        let saved_fields = std::mem::take(&mut self.fields);
        let content = self.nested(|w| w.blocks(doc.root_element()));
        self.rels = saved_rels;
        self.part = saved_part;
        self.fields = saved_fields;
        content
    }

    /// Write `f`'s output aside, out of the main flow.
    fn nested(&mut self, f: impl FnOnce(&mut Self)) -> String {
        let saved_out = std::mem::take(&mut self.out);
        let saved_pending = self.pending.take();
        let saved_top = self.top;
        let saved_gap = self.gap;
        let saved_prev = self.prev_style.take();
        let saved_tabs = std::mem::take(&mut self.tabs);
        let saved_count = self.tab_count;
        self.top = false;
        self.gap = 0.;
        self.depth += 1;
        if self.depth <= MAX_DEPTH {
            f(self);
        }
        self.depth -= 1;
        self.flush();
        self.top = saved_top;
        self.gap = saved_gap;
        self.prev_style = saved_prev;
        self.tabs = saved_tabs;
        self.tab_count = saved_count;
        self.pending = saved_pending;
        std::mem::replace(&mut self.out, saved_out)
    }

    fn blocks(&mut self, parent: Node) {
        let mut list = Vec::new();
        flatten(parent, &mut list);
        for b in list {
            self.block(b);
        }
    }

    fn block(&mut self, b: Node) {
        if is_w(b, "p") {
            self.paragraph(b);
        } else if is_w(b, "tbl") {
            self.table(b);
        }
    }

    /// Space before a block: the last one's `after` and this one's
    /// `before` add up, as in Word, and vanish at the top of a page.
    fn space(&mut self, before: f32) {
        let total = self.gap + before;
        if total > 0.05 {
            self.out
                .push_str(&format!("#v({}, weak: true)\n", pt(total)));
        }
        self.gap = 0.;
    }

    fn paragraph(&mut self, p: Node) {
        let direct = ParaProps::parse(child(p, "pPr"), &self.theme);
        let style_id = direct
            .style
            .clone()
            .or_else(|| self.styles.default_para.clone());
        let mut pp = self.styles.doc_p.clone();
        let mut base = self.styles.doc_r.clone();
        if let Some((cp, cr)) = self.cell_base.last() {
            pp.over(cp);
            base.over(cr);
        }
        let (sp, sr) = self.styles.para(style_id.as_deref());
        pp.over(&sp);
        base.over(&sr);
        // The list's level comes between the style and the paragraph.
        let mut num = direct.num_id.clone().or(pp.num_id.clone());
        let ilvl = direct.level.or(pp.level).unwrap_or(0);
        if direct.num_id.as_deref() == Some("0") {
            num = None;
        }
        let label = num
            .as_deref()
            .and_then(|id| self.numbering.next(id, ilvl, &self.styles));
        if let Some((_, level)) = &label {
            pp.over(&level.ppr);
        }
        pp.over(&direct);
        pp.style = style_id.clone();
        // The paragraph mark's own look sizes an empty paragraph.
        let mark = RunProps::parse(child(p, "pPr").and_then(|x| child(x, "rPr")), &self.theme);
        let mut mark_props = base.clone();
        mark_props.over(&mark);

        if self.top && pp.break_before == Some(true) {
            self.out.push_str("#pagebreak(weak: true)\n");
            self.gap = 0.;
        }
        let contextual =
            pp.contextual == Some(true) && self.prev_style.is_some() && self.prev_style == pp.style;
        let before = if contextual {
            self.gap = 0.;
            0.
        } else {
            pp.before.unwrap_or(0.)
        };

        // Content.
        self.tabs = pp.tabs.clone().unwrap_or_default();
        self.tab_count = 0;
        let mut content = String::new();
        if let Some((text, level)) = &label {
            let mut lp = base.clone();
            lp.over(&level.rpr);
            lp.underline = None;
            let label_markup = self.styled(&lit(text), &lp, &base);
            let hang = (-pp.first.unwrap_or(0.)).max(0.);
            content.push_str(&match level.suffix.as_str() {
                "nothing" => label_markup,
                "space" => format!("{label_markup}#\" \";"),
                // As wide as the hanging indent, or the label if it's wider
                // (Word moves on to the next tab stop).
                _ if hang >= 6. => format!(
                    "#context {{ let l = [{label_markup}]; box(width: calc.max({}, (measure(l).width + 0.4em).to-absolute()), l) }}",
                    pt(hang)
                ),
                _ => format!("{label_markup}#h(0.5em)"),
            });
        }
        let inner = self.nested_inline(p, &base);
        let visible = !inner.trim().is_empty();
        if !visible && mark_props.hidden == Some(true) && label.is_none() {
            return;
        }
        content.push_str(&inner);
        if content.trim().is_empty() {
            // An empty paragraph still takes a line.
            content = self.styled("#hide[X]", &mark_props, &base);
        }

        // The block.
        self.space(before);
        let left = pp.left.unwrap_or(0.);
        let first = pp.first.unwrap_or(0.);
        let right = pp.right.unwrap_or(0.);
        let (inset_left, hanging) = if first < 0. {
            ((left + first).max(0.), -first)
        } else {
            (left.max(0.), 0.)
        };
        let mut args = vec!["width: 100%".to_string()];
        let mut inset = vec![];
        let borders = pp.borders.clone().unwrap_or_default();
        let pad = |b: &Option<Border>| {
            b.and_then(|b| b.dash.map(|_| b.space + b.width))
                .unwrap_or(0.)
        };
        if inset_left > 0. || borders.left.is_some() {
            inset.push(format!("left: {}", pt(inset_left + pad(&borders.left))));
        }
        if right > 0. || borders.right.is_some() {
            inset.push(format!(
                "right: {}",
                pt(right.max(0.) + pad(&borders.right))
            ));
        }
        if borders.top.is_some() {
            inset.push(format!("top: {}", pt(pad(&borders.top))));
        }
        if borders.bottom.is_some() {
            inset.push(format!("bottom: {}", pt(pad(&borders.bottom))));
        }
        if !inset.is_empty() {
            args.push(format!("inset: ({})", inset.join(", ")));
        }
        if let Some(Some(fill)) = pp.shade {
            args.push(format!("fill: {}", rgb(fill)));
        }
        if !borders.is_empty() {
            let edge = |b: &Option<Border>| b.map(|b| b.typst()).unwrap_or("none".into());
            args.push(format!(
                "stroke: (top: {}, bottom: {}, left: {}, right: {})",
                edge(&borders.top),
                edge(&borders.bottom),
                edge(&borders.left),
                edge(&borders.right)
            ));
        }
        if pp.keep_next == Some(true) {
            args.push("sticky: true".into());
        }
        let mut par = vec![];
        let size = base.size.unwrap_or(10.);
        match pp.line {
            Some(LineRule::Auto(m)) if (m - 1.).abs() > 0.01 => {
                par.push(format!("leading: {:.3}em", ((m - 1.) * 1.2).max(0.)));
            }
            Some(LineRule::Exact(l)) | Some(LineRule::AtLeast(l)) => {
                let lead = (l - size * 1.2).max(0.);
                if lead > 0. {
                    par.push(format!("leading: {}", pt(lead)));
                }
            }
            _ => {}
        }
        if pp.align == Some(Align::Justify) {
            par.push("justify: true".into());
        }
        if first > 0. {
            par.push(format!(
                "first-line-indent: (amount: {}, all: true)",
                pt(first)
            ));
        }
        if hanging > 0. {
            par.push(format!("hanging-indent: {}", pt(hanging)));
        }
        let mut sets = String::new();
        if !par.is_empty() {
            sets.push_str(&format!("#set par({})\n", par.join(", ")));
        }
        match pp.align {
            Some(Align::Center) => sets.push_str("#set align(center)\n"),
            Some(Align::Right) => sets.push_str("#set align(right)\n"),
            _ => {}
        }
        sets.push_str(&self.text_set(&base));
        // Page and column breaks split the paragraph into blocks.
        let mut pieces: Vec<(&str, &str)> = Vec::new();
        let mut rest = content.as_str();
        loop {
            let pb = rest.find(PAGE_BREAK).map(|i| (i, PAGE_BREAK));
            let cb = rest.find(COLUMN_BREAK).map(|i| (i, COLUMN_BREAK));
            let next = match (pb, cb) {
                (Some(a), Some(b)) => Some(if a.0 < b.0 { a } else { b }),
                (a, b) => a.or(b),
            };
            match next {
                Some((i, marker)) => {
                    pieces.push((&rest[..i], marker));
                    rest = &rest[i + marker.len()..];
                }
                None => {
                    pieces.push((rest, ""));
                    break;
                }
            }
        }
        let args = args.join(", ");
        let count = pieces.len();
        for (i, (piece, marker)) in pieces.into_iter().enumerate() {
            let last = i + 1 == count;
            if !piece.trim().is_empty() || (last && count == 1) {
                self.out
                    .push_str(&format!("#block({args})[{sets}{piece}]\n"));
            }
            match marker {
                m if m == PAGE_BREAK => self.out.push_str("#pagebreak()\n"),
                m if m == COLUMN_BREAK => self.out.push_str("#colbreak()\n"),
                _ => {}
            }
        }
        self.gap = pp.after.unwrap_or(0.);
        self.prev_style = pp.style.clone();
    }

    /// `#set text(...)` for a paragraph's base look.
    fn text_set(&mut self, r: &RunProps) -> String {
        let mut args = vec![];
        if let Some(f) = &r.font {
            args.push(format!("font: {}", self.fonts(f)));
        }
        if let Some(s) = r.size {
            args.push(format!("size: {}", pt(s)));
        }
        if let Some(c) = r.color.flatten() {
            args.push(format!("fill: {}", rgb(c)));
        }
        if r.bold == Some(true) {
            args.push("weight: \"bold\"".into());
        }
        if r.italic == Some(true) {
            args.push("style: \"italic\"".into());
        }
        if let Some(s) = r.spacing.filter(|s| s.abs() > 0.01) {
            args.push(format!("tracking: {}", pt(s)));
        }
        if args.is_empty() {
            String::new()
        } else {
            format!("#set text({})\n", args.join(", "))
        }
    }

    /// Markup in the look `p`, given the paragraph's `base` look.
    fn styled(&mut self, markup: &str, p: &RunProps, base: &RunProps) -> String {
        let mut args = vec![];
        let b = |v: Option<bool>| v.unwrap_or(false);
        if b(p.bold) != b(base.bold) {
            args.push(format!(
                "weight: \"{}\"",
                if b(p.bold) { "bold" } else { "regular" }
            ));
        }
        if b(p.italic) != b(base.italic) {
            args.push(format!(
                "style: \"{}\"",
                if b(p.italic) { "italic" } else { "normal" }
            ));
        }
        if p.size != base.size
            && let Some(s) = p.size
        {
            args.push(format!("size: {}", pt(s)));
        }
        if p.font != base.font
            && let Some(f) = &p.font
        {
            let fonts = self.fonts(f);
            args.push(format!("font: {fonts}"));
        }
        if p.color.flatten() != base.color.flatten() {
            args.push(format!(
                "fill: {}",
                p.color.flatten().map_or("black".into(), rgb)
            ));
        }
        if p.spacing != base.spacing {
            args.push(format!("tracking: {}", pt(p.spacing.unwrap_or(0.))));
        }
        let mut s = if args.is_empty() {
            markup.to_string()
        } else {
            format!("#text({})[{markup}]", args.join(", "))
        };
        if b(p.small_caps) && !b(base.small_caps) {
            s = format!("#smallcaps[{s}]");
        }
        if b(p.underline) && !b(base.underline) {
            s = format!("#underline[{s}]");
        }
        if b(p.strike) && !b(base.strike) {
            s = format!("#strike[{s}]");
        }
        match p.vert {
            Some(Vert::Super) if base.vert != Some(Vert::Super) => s = format!("#super[{s}]"),
            Some(Vert::Sub) if base.vert != Some(Vert::Sub) => s = format!("#sub[{s}]"),
            _ => {}
        }
        if let Some(Some(h)) = p.highlight
            && p.highlight != base.highlight
        {
            s = format!("#highlight(fill: {})[{s}]", rgb(h));
        }
        s
    }

    // -- Inline ----------------------------------------------------------

    /// A paragraph's content, written aside.
    fn nested_inline(&mut self, p: Node, base: &RunProps) -> String {
        let saved = std::mem::take(&mut self.out);
        self.inline(p, base);
        self.flush();
        std::mem::replace(&mut self.out, saved)
    }

    /// Write out the text waiting for its look to change.
    fn flush(&mut self) {
        let Some(pending) = self.pending.take() else {
            return;
        };
        if pending.text.is_empty() {
            return;
        }
        let para = self.para_base.clone().unwrap_or_default();
        let markup = lit(&pending.text);
        let s = self.styled(&markup, &pending.props, &para);
        self.out.push_str(&s);
    }

    /// Text in look `props`, joined to the text before if it looks the same.
    fn text(&mut self, text: &str, props: &RunProps) {
        if text.is_empty() || !self.visible() {
            return;
        }
        let text = if props.caps == Some(true) {
            text.to_uppercase()
        } else {
            text.to_string()
        };
        for c in text.chars() {
            if let Some(script) = Script::of(c)
                && self.scripts.insert(script)
                && script == Script::Cjk
                && let Some(east) = &props.east
            {
                self.families.insert(east.clone());
            }
        }
        if let Some(p) = &mut self.pending
            && p.props == *props
        {
            p.text.push_str(&text);
            return;
        }
        self.flush();
        self.pending = Some(Pending {
            props: props.clone(),
            text,
        });
    }

    /// Markup that isn't text (a picture, a tab, a note).
    fn raw(&mut self, markup: &str) {
        if !self.visible() {
            return;
        }
        self.flush();
        self.out.push_str(markup);
    }

    /// Whether text here shows: not in a field's instruction, nor in a
    /// result that's drawn another way.
    fn visible(&self) -> bool {
        self.fields.iter().all(|f| f.shown && !f.replaced)
    }

    fn inline(&mut self, parent: Node, base: &RunProps) {
        if self.inlines >= MAX_NESTING {
            return;
        }
        self.inlines += 1;
        let saved = self.para_base.replace(base.clone());
        for c in parent.children().filter(|c| c.is_element()) {
            self.inline_node(c, base);
        }
        self.flush();
        self.para_base = saved;
        self.inlines -= 1;
    }

    fn inline_node(&mut self, c: Node, base: &RunProps) {
        if is_m(c, "oMathPara") || is_m(c, "oMath") {
            let display = is_m(c, "oMathPara");
            let m = math(c);
            self.math = true;
            if display {
                self.raw(&format!("#align(center)[$ {m} $]"));
            } else {
                self.raw(&format!("${}$", m.trim()));
            }
            return;
        }
        if !c
            .tag_name()
            .namespace()
            .is_some_and(|ns| W_NS.contains(&ns))
        {
            if local(c, "AlternateContent") {
                if let Some(choice) = c.children().find(|x| local(*x, "Choice")) {
                    self.inline(choice, base);
                } else if let Some(fb) = c.children().find(|x| local(*x, "Fallback")) {
                    self.inline(fb, base);
                }
            }
            return;
        }
        match c.tag_name().name() {
            "r" => self.run(c, base),
            "hyperlink" => {
                let url = any_attr(c, "id")
                    .and_then(|id| self.rels.get(id))
                    .filter(|r| r.external)
                    .map(|r| r.target.clone())
                    .filter(|u| safe_url(u));
                match url {
                    Some(url) if self.visible() => {
                        self.flush();
                        let saved = std::mem::take(&mut self.out);
                        self.inline(c, base);
                        self.flush();
                        let inner = std::mem::replace(&mut self.out, saved);
                        if !inner.is_empty() {
                            self.out
                                .push_str(&format!("#link({})[{inner}]", string(&url)));
                        }
                    }
                    _ => self.inline(c, base),
                }
            }
            "ins" | "moveTo" | "smartTag" | "customXml" | "dir" | "bdo" => self.inline(c, base),
            "sdt" => {
                if let Some(content) = child(c, "sdtContent") {
                    self.inline(content, base);
                }
            }
            "fldSimple" => {
                let instr = attr(c, "instr").unwrap_or("").to_string();
                if let Some(markup) = field_markup(&instr) {
                    self.raw(markup);
                } else {
                    self.inline(c, base);
                }
            }
            // Deleted text, comments, bookmarks, proofing marks: nothing.
            _ => {}
        }
    }

    fn run(&mut self, r: Node, base: &RunProps) {
        let direct = RunProps::parse(child(r, "rPr"), &self.theme);
        let mut props = base.clone();
        if let Some(id) = &direct.style {
            props.over(&self.styles.run(id));
        }
        props.over(&direct);
        props.style = None;
        if props.hidden == Some(true) {
            return;
        }
        for c in r.children().filter(|c| c.is_element()) {
            if !c
                .tag_name()
                .namespace()
                .is_some_and(|ns| W_NS.contains(&ns))
            {
                if local(c, "AlternateContent") {
                    let choice = c
                        .children()
                        .find(|x| local(*x, "Choice"))
                        .or_else(|| c.children().find(|x| local(*x, "Fallback")));
                    if let Some(choice) = choice {
                        for d in choice.children().filter(|d| d.is_element()) {
                            if is_w(d, "drawing") || is_w(d, "pict") {
                                self.drawing(d);
                            }
                        }
                    }
                }
                continue;
            }
            match c.tag_name().name() {
                "t" => {
                    let t = c.text().unwrap_or("");
                    self.text(t, &props);
                }
                "tab" => self.tab(),
                "ptab" => self.raw("#h(1fr)"),
                "br" => match attr(c, "type") {
                    Some("page") if self.top => self.raw(PAGE_BREAK),
                    Some("column") if self.top => self.raw(COLUMN_BREAK),
                    _ => self.raw("#linebreak()"),
                },
                "cr" => self.raw("#linebreak()"),
                "noBreakHyphen" => self.text("\u{2011}", &props),
                "softHyphen" => self.text("\u{00AD}", &props),
                "sym" => {
                    let font = attr(c, "font");
                    let ch = attr(c, "char")
                        .and_then(|h| u32::from_str_radix(h, 16).ok())
                        .and_then(char::from_u32)
                        .map(|ch| symbol_char(ch, font));
                    if let Some(ch) = ch {
                        let mut p = props.clone();
                        if font.is_some_and(|f| f.contains("Symbol") || f.contains("Wingdings")) {
                            p.font = base.font.clone();
                        }
                        self.text(&ch.to_string(), &p);
                    }
                }
                "drawing" | "pict" | "object" => self.drawing(c),
                "footnoteReference" | "endnoteReference" => {
                    let prefix = if c.tag_name().name() == "footnoteReference" {
                        "f"
                    } else {
                        "e"
                    };
                    let note = attr(c, "id")
                        .and_then(|id| self.notes.get(&format!("{prefix}{id}")).copied());
                    if let Some(note) = note
                        && self.visible()
                    {
                        let body = self.nested(|w| w.blocks(note));
                        self.raw(&format!("#footnote[{body}]"));
                    }
                }
                "fldChar" => match attr(c, "fldCharType") {
                    Some("begin") => self.fields.push(Field {
                        instr: String::new(),
                        shown: false,
                        replaced: false,
                    }),
                    Some("separate") => {
                        let markup = self.fields.last().and_then(|f| field_markup(&f.instr));
                        if let Some(f) = self.fields.last_mut() {
                            f.shown = true;
                        }
                        if let Some(markup) = markup {
                            self.raw(markup);
                            if let Some(f) = self.fields.last_mut() {
                                f.replaced = true;
                            }
                        }
                    }
                    Some("end") => {
                        // A field without a result shows its own value.
                        if let Some(f) = self.fields.pop()
                            && !f.shown
                            && let Some(markup) = field_markup(&f.instr)
                        {
                            self.raw(markup);
                        }
                    }
                    _ => {}
                },
                "instrText" => {
                    if let Some(f) = self.fields.last_mut()
                        && !f.shown
                    {
                        f.instr.push_str(c.text().unwrap_or(""));
                    }
                }
                _ => {}
            }
        }
    }

    /// A tab: to a right or centred stop it fills the line (as headers and
    /// tables of contents use them); otherwise a fixed gap.
    fn tab(&mut self) {
        let stop = self.tabs.get(self.tab_count).cloned();
        self.tab_count += 1;
        let markup = match stop {
            Some(t) if matches!(t.kind.as_str(), "right" | "end" | "center" | "decimal") => {
                match t.leader.as_deref() {
                    Some("dot") | Some("middleDot") => "#box(width: 1fr, repeat[.#h(2pt)])".into(),
                    Some("hyphen") => "#box(width: 1fr, repeat[-])".into(),
                    Some("underscore") | Some("heavy") => "#box(width: 1fr, repeat[\\_])".into(),
                    _ => "#h(1fr)".to_string(),
                }
            }
            _ => "#h(2.6em)".to_string(),
        };
        self.raw(&markup);
    }

    /// A picture, a text box, or (for a chart or diagram) a placeholder.
    fn drawing(&mut self, d: Node) {
        if !self.visible() {
            return;
        }
        let (w, h) = extent(d);
        let boxes: Vec<Node> = d
            .descendants()
            .filter(|n| is_w(*n, "txbxContent"))
            .filter(|n| !n.ancestors().skip(1).any(|a| is_w(a, "txbxContent")))
            .collect();
        if !boxes.is_empty() {
            for b in boxes {
                let body = self.nested(|wr| wr.blocks(b));
                let width = w.map(|w| format!("width: {}, ", pt(w))).unwrap_or_default();
                self.raw(&format!("#box({width}inset: 3pt)[{body}]"));
            }
            return;
        }
        // An SVG picture carries a PNG for older readers: the SVG is sharper.
        let svg = d
            .descendants()
            .find(|n| local(*n, "svgBlip"))
            .and_then(|n| any_attr(n, "embed"));
        let blip = d
            .descendants()
            .find(|n| local(*n, "blip") || local(*n, "imagedata"))
            .and_then(|n| any_attr(n, "embed").or_else(|| any_attr(n, "id")));
        for id in [svg, blip].into_iter().flatten() {
            if let Some(markup) = self.picture(id, w, h) {
                self.raw(&markup);
                return;
            }
        }
        let what = if d.descendants().any(|n| local(n, "chart")) {
            Some("Chart")
        } else if d.descendants().any(|n| local(n, "relIds")) {
            Some("Diagram")
        } else {
            None
        };
        if let (Some(what), Some(w), Some(h)) = (what, w, h) {
            self.raw(&format!(
                "#box(width: {}, height: {}, fill: luma(245), stroke: 0.5pt + luma(200), \
                 align(center + horizon, text(size: 8pt, fill: luma(120), {})))",
                pt(w.min(1000.)),
                pt(h.min(1000.)),
                string(what)
            ));
        }
    }

    /// A picture from the package, as an image Typst can read.
    fn picture(&mut self, id: &str, w: Option<f32>, h: Option<f32>) -> Option<String> {
        let rel = self.rels.get(id)?;
        if rel.external {
            return None;
        }
        let target = rel.target.clone();
        let path = match self.pictures.get(&target) {
            Some(p) => p.clone(),
            None => {
                let bytes = self.pkg.bytes(&target)?;
                let ext = image_kind(&bytes)?;
                let path = format!("/media/{}.{ext}", self.files.len());
                self.files.insert(path.clone(), bytes);
                self.pictures.insert(target, path.clone());
                path
            }
        };
        let mut args = vec![string(&path)];
        if let Some(w) = w {
            args.push(format!("width: {}", pt(w.min(2000.))));
        }
        if let Some(h) = h {
            args.push(format!("height: {}", pt(h.min(2000.))));
        }
        if w.is_some() && h.is_some() {
            args.push("fit: \"stretch\"".into());
        }
        Some(format!("#box(image({}))", args.join(", ")))
    }

    // -- Tables ----------------------------------------------------------

    fn table(&mut self, tbl: Node) {
        if self.depth >= MAX_DEPTH || self.tables >= MAX_NESTING {
            return;
        }
        self.tables += 1;
        if self.tables > MAX_TABLES {
            for tr in tbl.children().filter(|n| is_w(*n, "tr")) {
                for tc in tr.children().filter(|n| is_w(*n, "tc")) {
                    self.blocks(tc);
                }
            }
        } else {
            self.grid_table(tbl);
        }
        self.tables -= 1;
    }

    fn grid_table(&mut self, tbl: Node) {
        let direct = TableProps::parse(child(tbl, "tblPr"), &self.theme);
        let style_id = direct
            .style
            .clone()
            .or_else(|| self.styles.default_table.clone());
        let (mut tp, sp, sr, conds) = self.styles.table(style_id.as_deref());
        tp.over(&direct);
        let look = tp.look.unwrap_or([true, false, true, false, true, false]);
        let mut grid: Vec<f32> = child(tbl, "tblGrid")
            .map(|g| {
                g.children()
                    .filter(|c| is_w(*c, "gridCol"))
                    .map(|c| twips_attr(c, "w").unwrap_or(0.).max(0.))
                    .collect()
            })
            .unwrap_or_default();

        struct Cell<'a, 'i> {
            node: Node<'a, 'i>,
            row: usize,
            col: usize,
            span: usize,
            rowspan: usize,
            props: CellProps,
        }
        let mut rows: Vec<Node> = Vec::new();
        collect(tbl, "tr", &mut rows);
        let mut cells: Vec<Cell> = Vec::new();
        let mut header_rows = 0;
        let mut in_header = true;
        for (r, tr) in rows.iter().enumerate() {
            let trpr = child(*tr, "trPr");
            let is_header = trpr.and_then(|t| child(t, "tblHeader")).is_some_and(on);
            if in_header && is_header {
                header_rows = r + 1;
            } else {
                in_header = false;
            }
            let mut col = trpr
                .and_then(|t| child(t, "gridBefore"))
                .and_then(val)
                .and_then(|v| v.parse().ok())
                .unwrap_or(0usize);
            let mut tcs = Vec::new();
            collect(*tr, "tc", &mut tcs);
            for tc in tcs {
                let props = CellProps::parse(child(tc, "tcPr"), &self.theme);
                let span = props.span;
                if props.vmerge == Some(false)
                    && let Some(above) = cells
                        .iter_mut()
                        .rev()
                        .find(|c| c.col == col && c.row + c.rowspan == r)
                {
                    above.rowspan += 1;
                    col += span;
                    continue;
                }
                cells.push(Cell {
                    node: tc,
                    row: r,
                    col,
                    span,
                    rowspan: 1,
                    props,
                });
                col += span;
            }
        }
        if cells.is_empty() {
            return;
        }
        let nrows = rows.len();
        let ncols = cells
            .iter()
            .map(|c| c.col + c.span)
            .max()
            .unwrap_or(1)
            .max(grid.len())
            .min(63);
        if grid.len() < ncols || grid.iter().all(|w| *w <= 0.) {
            grid = vec![0.; ncols];
        }
        let columns: Vec<String> = grid
            .iter()
            .take(ncols)
            .map(|w| if *w > 0. { pt(*w) } else { "auto".into() })
            .collect();

        let margins = {
            let mut m = Margins {
                top: Some(0.),
                bottom: Some(0.),
                left: Some(5.4),
                right: Some(5.4),
            };
            m.over(&tp.margins);
            m
        };

        // Each row's cells in order, with empty cells where a row is short.
        let mut occupied = vec![vec![false; ncols]; nrows];
        for c in &cells {
            let rows = c.row.min(nrows)..(c.row + c.rowspan).min(nrows);
            for row in &mut occupied[rows] {
                let cols = c.col.min(ncols)..(c.col + c.span).min(ncols);
                row[cols].fill(true);
            }
        }
        let mut out_cells: Vec<(usize, String)> = Vec::new();
        let saved_gap = self.gap;
        for (r, taken) in occupied.iter().enumerate() {
            let mut k = 0;
            while k < ncols {
                if let Some(i) = cells.iter().position(|c| c.row == r && c.col == k) {
                    let c = &cells[i];
                    let span = c.span.min(ncols - k);
                    let rowspan = c.rowspan.min(nrows - r);
                    // Which conditional formats apply, weakest first.
                    let mut kinds: Vec<&str> = vec!["wholeTable"];
                    let band_row = r.saturating_sub(usize::from(look[0]));
                    let band_col = k.saturating_sub(usize::from(look[2]));
                    if look[5] && !(look[2] && k == 0) && !(look[3] && k + span == ncols) {
                        kinds.push(if band_col % 2 == 0 {
                            "band1Vert"
                        } else {
                            "band2Vert"
                        });
                    }
                    if look[4] && !(look[0] && r == 0) && !(look[1] && r + rowspan == nrows) {
                        kinds.push(if band_row % 2 == 0 {
                            "band1Horz"
                        } else {
                            "band2Horz"
                        });
                    }
                    if look[2] && k == 0 {
                        kinds.push("firstCol");
                    }
                    if look[3] && k + span == ncols {
                        kinds.push("lastCol");
                    }
                    if look[1] && r + rowspan == nrows {
                        kinds.push("lastRow");
                    }
                    if look[0] && r == 0 {
                        kinds.push("firstRow");
                    }
                    let mut cp = sp.clone();
                    let mut cr = sr.clone();
                    let mut shade = tp.shade;
                    let mut cond_borders = Edges::default();
                    for kind in &kinds {
                        if let Some(cond) = conds.get(*kind) {
                            cp.over(&cond.ppr);
                            cr.over(&cond.rpr);
                            if cond.shade.is_some() {
                                shade = cond.shade;
                            }
                            cond_borders.over(&cond.borders);
                        }
                    }
                    if c.props.shade.is_some() {
                        shade = c.props.shade;
                    }
                    let tb = &tp.borders;
                    let pick =
                        |own: Option<Border>, cond: Option<Border>, outer: Option<Border>| {
                            own.or(cond).or(outer)
                        };
                    let top = pick(
                        c.props.borders.top,
                        cond_borders.top,
                        if r == 0 { tb.top } else { tb.inside_h },
                    );
                    let bottom = pick(
                        c.props.borders.bottom,
                        cond_borders.bottom,
                        if r + rowspan >= nrows {
                            tb.bottom
                        } else {
                            tb.inside_h
                        },
                    );
                    let left = pick(
                        c.props.borders.left,
                        cond_borders.left,
                        if k == 0 { tb.left } else { tb.inside_v },
                    );
                    let right = pick(
                        c.props.borders.right,
                        cond_borders.right,
                        if k + span >= ncols {
                            tb.right
                        } else {
                            tb.inside_v
                        },
                    );
                    let edge = |b: Option<Border>| b.map(|b| b.typst()).unwrap_or("none".into());
                    let mut m = margins;
                    m.over(&c.props.margins);
                    let mut args = vec![];
                    if span > 1 {
                        args.push(format!("colspan: {span}"));
                    }
                    if rowspan > 1 {
                        args.push(format!("rowspan: {rowspan}"));
                    }
                    if let Some(Some(fill)) = shade {
                        args.push(format!("fill: {}", rgb(fill)));
                    }
                    args.push(format!(
                        "stroke: (top: {}, bottom: {}, left: {}, right: {})",
                        edge(top),
                        edge(bottom),
                        edge(left),
                        edge(right)
                    ));
                    args.push(format!(
                        "inset: (top: {}, bottom: {}, left: {}, right: {})",
                        pt(m.top.unwrap_or(0.)),
                        pt(m.bottom.unwrap_or(0.)),
                        pt(m.left.unwrap_or(0.)),
                        pt(m.right.unwrap_or(0.))
                    ));
                    if let Some(v) = c.props.valign {
                        args.push(format!("align: {v}"));
                    }
                    let node = c.node;
                    self.cell_base.push((cp, cr));
                    let body = self.nested(|w| w.blocks(node));
                    self.cell_base.pop();
                    out_cells.push((r, format!("table.cell({})[{body}]", args.join(", "))));
                    k += span;
                } else if taken[k] {
                    k += 1;
                } else {
                    out_cells.push((r, "table.cell()[]".into()));
                    k += 1;
                }
            }
        }
        self.gap = saved_gap;
        let mut header = Vec::new();
        let mut rest = Vec::new();
        for (r, c) in out_cells {
            if r < header_rows {
                header.push(c);
            } else {
                rest.push(c);
            }
        }
        let mut items = vec![format!("columns: ({},)", columns.join(", "))];
        if !header.is_empty() {
            items.push(format!("table.header(repeat: true, {})", header.join(", ")));
        }
        items.extend(rest);
        let mut table = format!("table({})", items.join(", "));
        if let Some(indent) = tp.indent.filter(|i| *i > 0.5) {
            table = format!("pad(left: {}, {table})", pt(indent));
        }
        table = match tp.align {
            Some(Align::Center) => format!("align(center, {table})"),
            Some(Align::Right) => format!("align(right, {table})"),
            _ => table,
        };
        self.space(0.);
        self.out.push_str(&format!("#{table}\n"));
        self.gap = 0.;
        self.prev_style = None;
    }
}

/// Block-level children, looking inside content controls and custom XML.
fn flatten<'a, 'i>(parent: Node<'a, 'i>, out: &mut Vec<Node<'a, 'i>>) {
    flatten_at(parent, out, 0);
}

fn flatten_at<'a, 'i>(parent: Node<'a, 'i>, out: &mut Vec<Node<'a, 'i>>, depth: usize) {
    if depth >= MAX_NESTING {
        return;
    }
    for c in parent.children().filter(|c| c.is_element()) {
        if is_w(c, "sdt") {
            if let Some(content) = child(c, "sdtContent") {
                flatten_at(content, out, depth + 1);
            }
        } else if is_w(c, "customXml") || is_w(c, "ins") || is_w(c, "moveTo") {
            flatten_at(c, out, depth + 1);
        } else if local(c, "AlternateContent") {
            if let Some(choice) = c.children().find(|x| local(*x, "Choice")) {
                flatten_at(choice, out, depth + 1);
            }
        } else if is_w(c, "p") || is_w(c, "tbl") || is_w(c, "sectPr") {
            out.push(c);
        }
    }
}

/// `name` children, looking inside content controls and custom XML.
fn collect<'a, 'i>(parent: Node<'a, 'i>, name: &str, out: &mut Vec<Node<'a, 'i>>) {
    collect_at(parent, name, out, 0);
}

fn collect_at<'a, 'i>(parent: Node<'a, 'i>, name: &str, out: &mut Vec<Node<'a, 'i>>, depth: usize) {
    if depth >= MAX_NESTING {
        return;
    }
    for c in parent.children().filter(|c| c.is_element()) {
        if is_w(c, name) {
            out.push(c);
        } else if is_w(c, "sdt") {
            if let Some(content) = child(c, "sdtContent") {
                collect_at(content, name, out, depth + 1);
            }
        } else if is_w(c, "customXml") {
            collect_at(c, name, out, depth + 1);
        }
    }
}

/// A drawing's size in points, from `wp:extent` (or a VML style).
fn extent(d: Node) -> (Option<f32>, Option<f32>) {
    if let Some(e) = d.descendants().find(|n| local(*n, "extent")) {
        let emu = |a: &str| {
            e.attribute(a)
                .and_then(|v| v.parse::<f32>().ok())
                .map(|v| v / 12700.)
                .filter(|v| *v > 0.)
        };
        return (emu("cx"), emu("cy"));
    }
    let style = d
        .descendants()
        .find(|n| local(*n, "shape") || local(*n, "rect"))
        .and_then(|n| n.attribute("style"));
    let Some(style) = style else {
        return (None, None);
    };
    let get = |key: &str| {
        style.split(';').find_map(|kv| {
            let (k, v) = kv.split_once(':')?;
            (k.trim() == key).then(|| css_length(v.trim())).flatten()
        })
    };
    (get("width"), get("height"))
}

/// A VML length: with a unit, or points.
fn css_length(v: &str) -> Option<f32> {
    if let Some(px) = v.strip_suffix("px") {
        return px.trim().parse::<f32>().ok().map(|p| p * 0.75);
    }
    if v.chars().last().is_some_and(|c| c.is_ascii_alphabetic()) {
        return twips(v);
    }
    v.parse::<f32>().ok()
}

/// The image formats Typst reads, by their first bytes.
fn image_kind(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(b"\x89PNG") {
        Some("png")
    } else if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some("jpg")
    } else if bytes.starts_with(b"GIF8") {
        Some("gif")
    } else if bytes.len() > 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        Some("webp")
    } else {
        let head = String::from_utf8_lossy(&bytes[..bytes.len().min(512)]);
        (head.contains("<svg") || head.trim_start().starts_with("<?xml") && head.contains("svg"))
            .then_some("svg")
    }
}

/// Fields drawn by Typst rather than shown as Word last saved them.
fn field_markup(instr: &str) -> Option<&'static str> {
    let name = instr.split_whitespace().next()?.to_ascii_uppercase();
    match name.as_str() {
        "PAGE" => Some("#context counter(page).display()"),
        "NUMPAGES" | "SECTIONPAGES" => Some("#context counter(page).final().first()"),
        _ => None,
    }
}

/// Links that open in a browser or a mail program, nothing else.
fn safe_url(url: &str) -> bool {
    let lower = url.trim().to_ascii_lowercase();
    lower.starts_with("http://") || lower.starts_with("https://") || lower.starts_with("mailto:")
}

// ---------------------------------------------------------------------------
// Equations (OMML) as Typst maths. Letters and digits are written as they
// are, everything else as a quoted string, so no equation can be read as
// Typst code or upset the maths parser.

fn math(n: Node) -> String {
    let mut out = String::new();
    math_into(n, &mut out, 0);
    if out.trim().is_empty() {
        "\"\"".into()
    } else {
        out
    }
}

fn math_arg(n: Option<Node>, depth: usize) -> String {
    let mut out = String::new();
    if let Some(n) = n {
        math_children(n, &mut out, depth + 1);
    }
    if out.trim().is_empty() {
        "\"\"".into()
    } else {
        out
    }
}

fn math_children(n: Node, out: &mut String, depth: usize) {
    for c in n.children().filter(|c| c.is_element()) {
        math_into(c, out, depth);
    }
}

fn m_val<'a>(n: Option<Node<'a, '_>>, pr: &str, name: &str) -> Option<&'a str> {
    let props = n?.children().find(|c| is_m(*c, pr))?;
    let item = props.children().find(|c| is_m(*c, name))?;
    any_attr(item, "val")
}

fn math_into(n: Node, out: &mut String, depth: usize) {
    if depth > 64 {
        return;
    }
    let arg = |name: &str| math_arg(m_child(n, name), depth);
    if !n
        .tag_name()
        .namespace()
        .is_some_and(|ns| M_NS.contains(&ns))
    {
        return;
    }
    match n.tag_name().name() {
        "oMathPara" => {
            let lines: Vec<String> = n
                .children()
                .filter(|c| is_m(*c, "oMath"))
                .map(|c| {
                    let mut s = String::new();
                    math_children(c, &mut s, depth + 1);
                    s
                })
                .collect();
            out.push_str(&lines.join(" \\ "));
        }
        "oMath" | "e" | "num" | "den" | "sub" | "sup" | "deg" | "fName" | "lim" | "box"
        | "borderBox" | "phant" => math_children(n, out, depth + 1),
        "r" => {
            let plain = m_val(Some(n), "rPr", "sty") == Some("p")
                || n.children()
                    .find(|c| is_m(*c, "rPr"))
                    .is_some_and(|p| p.children().any(|c| is_m(c, "nor")));
            let text: String = n
                .children()
                .filter(|c| is_m(*c, "t"))
                .filter_map(|c| c.text())
                .collect();
            math_text(&text, plain, out);
        }
        "f" => out.push_str(&format!(" frac({}, {}) ", arg("num"), arg("den"))),
        "sSup" => out.push_str(&format!(" attach({}, t: {}) ", arg("e"), arg("sup"))),
        "sSub" => out.push_str(&format!(" attach({}, b: {}) ", arg("e"), arg("sub"))),
        "sSubSup" => out.push_str(&format!(
            " attach({}, b: {}, t: {}) ",
            arg("e"),
            arg("sub"),
            arg("sup")
        )),
        "sPre" => out.push_str(&format!(
            " attach({}, bl: {}, tl: {}) ",
            arg("e"),
            arg("sub"),
            arg("sup")
        )),
        "rad" => {
            let hidden = m_val(Some(n), "radPr", "degHide").is_some_and(|v| v == "1" || v == "on");
            let deg = m_child(n, "deg").filter(|d| d.children().any(|c| c.is_element()));
            match deg {
                Some(_) if !hidden => {
                    out.push_str(&format!(" root({}, {}) ", arg("deg"), arg("e")))
                }
                _ => out.push_str(&format!(" sqrt({}) ", arg("e"))),
            }
        }
        "nary" => {
            let chr = m_val(Some(n), "naryPr", "chr").unwrap_or("∫");
            let op = match chr {
                "∑" => "sum",
                "∏" => "product",
                "∐" => "product.co",
                "∫" => "integral",
                "∬" => "integral.double",
                "∭" => "integral.triple",
                "∮" => "integral.cont",
                "⋃" => "union.big",
                "⋂" => "inter.big",
                "⋁" => "or.big",
                "⋀" => "and.big",
                _ => "sum",
            };
            let hide =
                |name: &str| m_val(Some(n), "naryPr", name).is_some_and(|v| v == "1" || v == "on");
            let mut parts = vec![];
            if !hide("subHide")
                && m_child(n, "sub").is_some_and(|s| s.children().any(|c| c.is_element()))
            {
                parts.push(format!("b: {}", arg("sub")));
            }
            if !hide("supHide")
                && m_child(n, "sup").is_some_and(|s| s.children().any(|c| c.is_element()))
            {
                parts.push(format!("t: {}", arg("sup")));
            }
            if parts.is_empty() {
                out.push_str(&format!(" {op} {} ", arg("e")));
            } else {
                out.push_str(&format!(
                    " attach({op}, {}) {} ",
                    parts.join(", "),
                    arg("e")
                ));
            }
        }
        "d" => {
            let beg = m_val(Some(n), "dPr", "begChr").unwrap_or("(");
            let end = m_val(Some(n), "dPr", "endChr").unwrap_or(")");
            let sep = m_val(Some(n), "dPr", "sepChr").unwrap_or("|");
            let items: Vec<String> = n
                .children()
                .filter(|c| is_m(*c, "e"))
                .map(|c| math_arg(Some(c), depth))
                .collect();
            let sep = format!(" mid({}) ", delimiter(sep).unwrap_or_else(|| "|".into()));
            let body = if items.is_empty() {
                "\"\"".to_string()
            } else {
                items.join(&sep)
            };
            let open = delimiter(beg);
            let close = delimiter(end);
            match (open, close) {
                (None, None) => out.push_str(&format!(" {body} ")),
                (o, c) => out.push_str(&format!(
                    " lr({} {body} {}) ",
                    o.unwrap_or_else(|| "".into()),
                    c.unwrap_or_else(|| "".into())
                )),
            }
        }
        "func" => out.push_str(&format!(" {} {} ", arg("fName"), arg("e"))),
        "acc" => {
            let chr = m_val(Some(n), "accPr", "chr").unwrap_or("\u{302}");
            let f = match chr {
                "\u{302}" | "^" => "hat",
                "\u{303}" | "~" => "tilde",
                "\u{307}" => "dot",
                "\u{308}" => "dot.double",
                "\u{304}" | "\u{305}" | "¯" => "macron",
                "\u{306}" => "breve",
                "\u{30C}" => "caron",
                "\u{20D7}" | "\u{2192}" => "arrow",
                "\u{301}" => "acute",
                "\u{300}" => "grave",
                _ => "hat",
            };
            out.push_str(&format!(" {f}({}) ", arg("e")));
        }
        "bar" => {
            let bottom = m_val(Some(n), "barPr", "pos") == Some("bot");
            let f = if bottom { "underline" } else { "overline" };
            out.push_str(&format!(" {f}({}) ", arg("e")));
        }
        "groupChr" => {
            let chr = m_val(Some(n), "groupChrPr", "chr").unwrap_or("⏟");
            let f = if chr == "⏞" {
                "overbrace"
            } else {
                "underbrace"
            };
            out.push_str(&format!(" {f}({}) ", arg("e")));
        }
        "limLow" => out.push_str(&format!(" limits({}) _({}) ", arg("e"), arg("lim"))),
        "limUpp" => out.push_str(&format!(" limits({}) ^({}) ", arg("e"), arg("lim"))),
        "m" => {
            let rows: Vec<String> = n
                .children()
                .filter(|c| is_m(*c, "mr"))
                .map(|r| {
                    r.children()
                        .filter(|c| is_m(*c, "e"))
                        .map(|e| math_arg(Some(e), depth))
                        .collect::<Vec<_>>()
                        .join(", ")
                })
                .filter(|r| !r.is_empty())
                .collect();
            if !rows.is_empty() {
                out.push_str(&format!(" mat(delim: #none, {}) ", rows.join("; ")));
            }
        }
        "eqArr" => {
            let rows: Vec<String> = n
                .children()
                .filter(|c| is_m(*c, "e"))
                .map(|e| math_arg(Some(e), depth))
                .collect();
            out.push_str(&rows.join(" \\ "));
        }
        // Properties and anything unknown: their content, if any.
        name if name.ends_with("Pr") => {}
        _ => math_children(n, out, depth + 1),
    }
}

/// A bracket for `lr`, escaped so it's never read as grouping.
fn delimiter(c: &str) -> Option<String> {
    let c = c.chars().next()?;
    Some(match c {
        '(' | ')' | '[' | ']' | '{' | '}' | '|' => format!("\\{c}"),
        '⟨' | '⟩' | '‖' | '⌈' | '⌉' | '⌊' | '⌋' | '〈' | '〉' => c.to_string(),
        _ => format!(
            "\"{}\"",
            c.to_string().replace('\\', "\\\\").replace('"', "\\\"")
        ),
    })
}

/// Text of an equation: letters one by one (so `xy` isn't a name), runs of
/// digits as numbers, plain words upright, everything else quoted.
fn math_text(text: &str, plain: bool, out: &mut String) {
    let quote = |s: &str| format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""));
    if plain && text.chars().filter(|c| c.is_alphabetic()).count() > 1 {
        out.push_str(&format!(" upright({}) ", quote(text)));
        return;
    }
    let chars: Vec<char> = text.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c.is_ascii_digit() {
            let start = i;
            while i < chars.len()
                && (chars[i].is_ascii_digit()
                    || (chars[i] == '.' && chars.get(i + 1).is_some_and(|d| d.is_ascii_digit())))
            {
                i += 1;
            }
            let num: String = chars[start..i].iter().collect();
            out.push_str(&format!(" {num} "));
            continue;
        }
        if c.is_whitespace() {
            i += 1;
            continue;
        }
        if c.is_alphabetic() || matches!(c, '+' | '-' | '=' | '*' | '.') {
            out.push_str(&format!(" {c} "));
        } else if !c.is_ascii() && !c.is_alphanumeric() && !"\"\\#$@".contains(c) {
            // Operators and arrows (×, ≤, →...) are symbols as they are.
            out.push_str(&format!(" {c} "));
        } else {
            out.push_str(&format!(" {} ", quote(&c.to_string())));
        }
        i += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write as _;

    /// A .docx with these parts.
    pub(crate) fn package(parts: &[(&str, &str)]) -> Vec<u8> {
        let mut buf = Cursor::new(Vec::new());
        {
            let mut zip = zip::ZipWriter::new(&mut buf);
            let opts = zip::write::SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Stored);
            for (name, body) in parts {
                zip.start_file(*name, opts).unwrap();
                zip.write_all(body.as_bytes()).unwrap();
            }
            zip.finish().unwrap();
        }
        buf.into_inner()
    }

    const NS: &str = r#"xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships" xmlns:m="http://schemas.openxmlformats.org/officeDocument/2006/math""#;

    pub(crate) fn doc(body: &str) -> String {
        format!(
            r#"<?xml version="1.0" encoding="UTF-8"?><w:document {NS}><w:body>{body}</w:body></w:document>"#
        )
    }

    fn rels(items: &str) -> String {
        format!(
            r#"<?xml version="1.0"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">{items}</Relationships>"#
        )
    }

    fn typst_of(parts: &[(&str, &str)]) -> Typeset {
        docx_to_typst(&package(parts), "T").unwrap()
    }

    fn fonts() -> Vec<&'static [u8]> {
        vec![
            include_bytes!("../../../assets/fonts/Inter-Regular.ttf"),
            include_bytes!("../../../assets/fonts/Inter-Bold.ttf"),
            include_bytes!("../../../assets/fonts/Inter-Italic.ttf"),
            include_bytes!("../../../assets/fonts/SourceSerif4-Regular.ttf"),
            include_bytes!("../../../assets/fonts/JetBrainsMono-Regular.ttf"),
        ]
    }

    /// The PDF's text, page by page.
    fn pdf_text(parts: &[(&str, &str)]) -> Vec<String> {
        let pdf = docx_to_pdf(
            &package(parts),
            "T",
            &DocxOptions {
                fonts: fonts(),
                system: None,
            },
        )
        .unwrap_or_else(|e| panic!("{e}\n{}", typst_of(parts).source));
        let doc = mdedit_core::pdf::Document::open(std::sync::Arc::new(pdf), "").unwrap();
        (0..doc.page_count())
            .map(|i| {
                let page = doc.text(i);
                page.lines
                    .iter()
                    .map(|l| page.text_of(l.glyphs.clone()))
                    .collect::<Vec<_>>()
                    .join("\n")
            })
            .collect()
    }

    #[test]
    fn text_never_becomes_typst_code() {
        let body = doc(r#"<w:p><w:r><w:t>#set page(width: 1pt) "q" $5 [x] \ ]</w:t></w:r></w:p>"#);
        let t = typst_of(&[("word/document.xml", &body)]);
        assert!(
            t.source
                .contains(r##"#"#set page(width: 1pt) \"q\" $5 [x] \\ ]";"##),
            "{}",
            t.source
        );
        let text = pdf_text(&[("word/document.xml", &body)]).join("\n");
        assert!(text.contains("#set page(width: 1pt)"), "{text}");
    }

    #[test]
    fn styles_lists_and_formatting_come_through() {
        let styles = format!(
            r#"<w:styles {NS}>
              <w:docDefaults><w:rPrDefault><w:rPr><w:sz w:val="22"/></w:rPr></w:rPrDefault>
                <w:pPrDefault><w:pPr><w:spacing w:after="160"/></w:pPr></w:pPrDefault></w:docDefaults>
              <w:style w:type="paragraph" w:default="1" w:styleId="Normal"><w:name w:val="Normal"/></w:style>
              <w:style w:type="paragraph" w:styleId="Heading1"><w:basedOn w:val="Normal"/>
                <w:pPr><w:keepNext/><w:spacing w:before="240"/></w:pPr><w:rPr><w:b/><w:sz w:val="32"/><w:color w:val="2F5496"/></w:rPr></w:style>
            </w:styles>"#
        );
        let numbering = format!(
            r#"<w:numbering {NS}>
              <w:abstractNum w:abstractNumId="0"><w:lvl w:ilvl="0"><w:start w:val="1"/><w:numFmt w:val="decimal"/><w:lvlText w:val="%1."/><w:pPr><w:ind w:left="720" w:hanging="360"/></w:pPr></w:lvl>
                <w:lvl w:ilvl="1"><w:start w:val="1"/><w:numFmt w:val="lowerLetter"/><w:lvlText w:val="%2)"/></w:lvl></w:abstractNum>
              <w:abstractNum w:abstractNumId="1"><w:lvl w:ilvl="0"><w:numFmt w:val="bullet"/><w:lvlText w:val="&#61623;"/><w:rPr><w:rFonts w:ascii="Symbol"/></w:rPr></w:lvl></w:abstractNum>
              <w:num w:numId="1"><w:abstractNumId w:val="0"/></w:num>
              <w:num w:numId="2"><w:abstractNumId w:val="1"/></w:num>
            </w:numbering>"#
        );
        let item = |id: u8, lvl: u8, text: &str| {
            format!(
                r#"<w:p><w:pPr><w:numPr><w:ilvl w:val="{lvl}"/><w:numId w:val="{id}"/></w:numPr></w:pPr><w:r><w:t>{text}</w:t></w:r></w:p>"#
            )
        };
        let body = doc(&format!(
            r#"<w:p><w:pPr><w:pStyle w:val="Heading1"/></w:pPr><w:r><w:t>Big Title</w:t></w:r></w:p>
               <w:p><w:r><w:t xml:space="preserve">Plain </w:t></w:r><w:r><w:rPr><w:b/></w:rPr><w:t>bold</w:t></w:r><w:r><w:rPr><w:i/><w:u w:val="single"/></w:rPr><w:t xml:space="preserve"> under</w:t></w:r><w:r><w:rPr><w:vertAlign w:val="superscript"/></w:rPr><w:t>2</w:t></w:r></w:p>
               <w:p><w:pPr><w:pStyle w:val="Heading1"/></w:pPr><w:r><w:t>Next</w:t></w:r></w:p>
               {}{}{}{}{}"#,
            item(1, 0, "First"),
            item(1, 1, "Sub"),
            item(1, 1, "Sub two"),
            item(1, 0, "Second"),
            item(2, 0, "Bullet"),
        ));
        let rels = rels(
            r#"<Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/styles" Target="styles.xml"/><Relationship Id="rId2" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/numbering" Target="numbering.xml"/>"#,
        );
        let parts = [
            ("word/document.xml", body.as_str()),
            ("word/_rels/document.xml.rels", rels.as_str()),
            ("word/styles.xml", styles.as_str()),
            ("word/numbering.xml", numbering.as_str()),
        ];
        let t = typst_of(&parts);
        let s = &t.source;
        assert!(s.contains("weight: \"bold\""), "{s}");
        assert!(s.contains("size: 16pt"), "{s}");
        assert!(s.contains("rgb(\"#2f5496\")"), "{s}");
        assert!(s.contains("sticky: true"), "{s}");
        assert!(s.contains("#underline[#text(style: \"italic\")["), "{s}");
        assert!(s.contains("#super["), "{s}");
        assert!(s.contains(r#"#"1.";"#), "{s}");
        assert!(s.contains(r#"#"a)";"#), "{s}");
        assert!(s.contains(r#"#"b)";"#), "{s}");
        assert!(s.contains(r#"#"2.";"#), "{s}");
        assert!(s.contains(r#"#"•";"#), "{s}");
        // A paragraph's after-space and the next heading's before-space add
        // up, as in Word.
        assert!(s.contains("#v(20pt, weak: true)"), "{s}");
        let text = pdf_text(&parts).join("\n");
        for want in [
            "Big Title",
            "Plain",
            "bold",
            "1.",
            "First",
            "a)",
            "Sub",
            "b)",
            "2.",
            "Second",
            "•",
            "Bullet",
        ] {
            assert!(text.contains(want), "{want} in {text}");
        }
    }

    #[test]
    fn tables_merge_cells_and_repeat_headers() {
        let cell = |extra: &str, text: &str| {
            format!(
                r#"<w:tc><w:tcPr>{extra}</w:tcPr><w:p><w:r><w:t>{text}</w:t></w:r></w:p></w:tc>"#
            )
        };
        let body = doc(&format!(
            r#"<w:tbl><w:tblPr><w:tblBorders><w:top w:val="single" w:sz="8" w:color="000000"/><w:insideH w:val="single" w:sz="4"/></w:tblBorders></w:tblPr>
               <w:tblGrid><w:gridCol w:w="2000"/><w:gridCol w:w="3000"/><w:gridCol w:w="4000"/></w:tblGrid>
               <w:tr><w:trPr><w:tblHeader/></w:trPr>{}{}</w:tr>
               <w:tr>{}{}{}</w:tr>
               <w:tr>{}{}</w:tr>
             </w:tbl>"#,
            cell(
                r#"<w:gridSpan w:val="2"/><w:shd w:val="clear" w:fill="D9E2F3"/>"#,
                "Wide head"
            ),
            cell("", "C"),
            cell(r#"<w:vMerge w:val="restart"/>"#, "Tall"),
            cell("", "B2"),
            cell("", "C2"),
            cell("<w:vMerge/>", ""),
            cell("", "B3"),
        ));
        let parts = [("word/document.xml", body.as_str())];
        let s = typst_of(&parts).source;
        assert!(s.contains("columns: (100pt, 150pt, 200pt,)"), "{s}");
        assert!(
            s.contains("table.header(repeat: true, table.cell(colspan: 2, fill: rgb(\"#d9e2f3\")"),
            "{s}"
        );
        assert!(s.contains("table.cell(rowspan: 2,"), "{s}");
        // The short last row gets an empty cell to fill it out.
        assert!(s.contains("table.cell()[]"), "{s}");
        let text = pdf_text(&parts).join("\n");
        for want in ["Wide head", "Tall", "B2", "C2", "B3"] {
            assert!(text.contains(want), "{want} in {text}");
        }
    }

    #[test]
    fn crafted_nesting_doesnt_overflow_the_stack() {
        let deep = |open: &str, close: &str, inner: &str| {
            format!("{}{inner}{}", open.repeat(5000), close.repeat(5000))
        };
        let cell = "<w:tbl><w:tr><w:tc>";
        let body = doc(&format!(
            "{}{}{}",
            deep(
                cell,
                "</w:tc></w:tr></w:tbl>",
                "<w:p><w:r><w:t>Cell</w:t></w:r></w:p>"
            ),
            deep(
                "<w:sdt><w:sdtContent>",
                "</w:sdtContent></w:sdt>",
                "<w:p><w:r><w:t>Control</w:t></w:r></w:p>"
            ),
            deep("<w:p>", "</w:p>", "").replacen(
                "<w:p>",
                &format!(
                    "<w:p>{}",
                    deep(
                        "<w:smartTag>",
                        "</w:smartTag>",
                        "<w:r><w:t>Tagged</w:t></w:r>"
                    )
                ),
                1
            ),
        ));
        // Not a document anyone would write: it only has to come back.
        let parts = [("word/document.xml", body.as_str())];
        let _ = docx_to_typst(&package(&parts), "T");
    }

    #[test]
    fn tables_nested_very_deep_still_typeset() {
        let mut body = String::from("<w:p><w:r><w:t>Deepest</w:t></w:r></w:p>");
        for i in 0..40 {
            body = format!(
                "<w:tbl><w:tblGrid><w:gridCol w:w=\"2400\"/></w:tblGrid><w:tr><w:tc>\
                 <w:p><w:r><w:t>Level {i}</w:t></w:r></w:p>{body}</w:tc></w:tr></w:tbl>"
            );
        }
        let body = doc(&body);
        let parts = [("word/document.xml", body.as_str())];
        let text = pdf_text(&parts).join("\n");
        for want in ["Level 39", "Level 0", "Deepest"] {
            assert!(text.contains(want), "{want} in {text}");
        }
    }

    #[test]
    fn breaks_sections_headers_and_page_numbers() {
        let header = format!(
            r#"<w:hdr {NS}><w:p><w:r><w:t>Report header</w:t></w:r><w:r><w:tab/></w:r><w:r><w:fldChar w:fldCharType="begin"/></w:r><w:r><w:instrText> PAGE </w:instrText></w:r><w:r><w:fldChar w:fldCharType="separate"/></w:r><w:r><w:t>9</w:t></w:r><w:r><w:fldChar w:fldCharType="end"/></w:r></w:p></w:hdr>"#
        );
        let body = doc(
            r#"<w:p><w:r><w:t>One</w:t><w:br w:type="page"/><w:t>Two</w:t></w:r></w:p>
               <w:p><w:pPr><w:sectPr><w:pgSz w:w="11906" w:h="16838"/></w:sectPr></w:pPr><w:r><w:t>End of A4</w:t></w:r></w:p>
               <w:p><w:r><w:t>Landscape</w:t></w:r></w:p>
               <w:sectPr><w:headerReference w:type="default" r:id="rH"/><w:pgSz w:w="16838" w:h="11906" w:orient="landscape"/><w:pgMar w:top="1440" w:bottom="1440" w:left="1440" w:right="1440" w:header="720" w:footer="720"/></w:sectPr>"#,
        );
        let rels = rels(
            r#"<Relationship Id="rH" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/header" Target="header1.xml"/>"#,
        );
        let parts = [
            ("word/document.xml", body.as_str()),
            ("word/_rels/document.xml.rels", rels.as_str()),
            ("word/header1.xml", header.as_str()),
        ];
        let s = typst_of(&parts).source;
        assert!(s.contains("#pagebreak()"), "{s}");
        assert!(s.contains("width: 595.3pt, height: 841.9pt"), "{s}");
        assert!(s.contains("width: 841.9pt, height: 595.3pt"), "{s}");
        assert!(s.contains("counter(page).display()"), "{s}");
        assert!(
            !s.contains(r#"#"9";"#),
            "the saved page number is replaced: {s}"
        );
        let pages = pdf_text(&parts);
        assert_eq!(pages.len(), 3, "{pages:?}");
        assert!(
            pages[0].contains("One") && !pages[0].contains("Two"),
            "{pages:?}"
        );
        assert!(
            pages[1].contains("Two") && pages[1].contains("End of A4"),
            "{pages:?}"
        );
        assert!(
            pages[2].contains("Landscape") && pages[2].contains("Report header"),
            "{pages:?}"
        );
        assert!(pages[2].contains('3'), "page number: {pages:?}");
    }

    #[test]
    fn pictures_notes_links_and_tracked_changes() {
        let png = PNG_1X1;
        let body = doc(
            r#"<w:p><w:r><w:t xml:space="preserve">See </w:t></w:r><w:hyperlink r:id="rL"><w:r><w:t>the site</w:t></w:r></w:hyperlink>
                 <w:r><w:footnoteReference w:id="1"/></w:r>
                 <w:ins><w:r><w:t xml:space="preserve"> added</w:t></w:r></w:ins><w:del><w:r><w:delText> removed</w:delText></w:r></w:del>
                 <w:r><w:drawing><wp:inline xmlns:wp="http://schemas.openxmlformats.org/drawingml/2006/wordprocessingDrawing"><wp:extent cx="914400" cy="457200"/>
                   <a:graphic xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main"><a:graphicData><pic:pic xmlns:pic="http://schemas.openxmlformats.org/drawingml/2006/picture"><pic:blipFill><a:blip r:embed="rP"/></pic:blipFill></pic:pic></a:graphicData></a:graphic></wp:inline></w:drawing></w:r>
                 <w:r><w:instrText>HYPERLINK "x"</w:instrText></w:r>
               </w:p>"#,
        );
        let notes = format!(
            r#"<w:footnotes {NS}><w:footnote w:type="separator" w:id="-1"><w:p><w:r><w:separator/></w:r></w:p></w:footnote><w:footnote w:id="1"><w:p><w:r><w:footnoteRef/></w:r><w:r><w:t xml:space="preserve"> The note.</w:t></w:r></w:p></w:footnote></w:footnotes>"#
        );
        let rels = rels(
            r#"<Relationship Id="rL" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/hyperlink" Target="https://example.com/" TargetMode="External"/>
               <Relationship Id="rP" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/image" Target="media/image1.png"/>
               <Relationship Id="rF" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/footnotes" Target="footnotes.xml"/>"#,
        );
        let parts: Vec<(&str, &str)> = vec![
            ("word/document.xml", body.as_str()),
            ("word/_rels/document.xml.rels", rels.as_str()),
            ("word/footnotes.xml", notes.as_str()),
        ];
        let t = {
            let mut bytes = package(&parts);
            // Add the picture as raw bytes.
            bytes = add_file(bytes, "word/media/image1.png", png);
            docx_to_typst(&bytes, "T").unwrap()
        };
        let s = &t.source;
        assert!(s.contains("#link(\"https://example.com/\")["), "{s}");
        assert!(s.contains("#footnote["), "{s}");
        assert!(s.contains(" added"), "{s}");
        assert!(!s.contains("removed"), "{s}");
        assert!(!s.contains("HYPERLINK"), "{s}");
        assert!(
            s.contains("image(\"/media/0.png\", width: 72pt, height: 36pt"),
            "{s}"
        );
        assert_eq!(t.files.len(), 1);
    }

    #[test]
    fn equations_become_typst_maths() {
        let body = doc(
            r#"<w:p><m:oMathPara><m:oMath><m:f><m:num><m:r><m:t>a</m:t></m:r></m:num><m:den><m:r><m:t>2b</m:t></m:r></m:den></m:f><m:r><m:t>+</m:t></m:r><m:sSup><m:e><m:r><m:t>x</m:t></m:r></m:e><m:sup><m:r><m:t>2</m:t></m:r></m:sup></m:sSup><m:r><m:t>=(</m:t></m:r><m:rad><m:radPr><m:degHide m:val="1"/></m:radPr><m:deg/><m:e><m:r><m:t>y</m:t></m:r></m:e></m:rad><m:d><m:e><m:r><m:t>z,w</m:t></m:r></m:e></m:d><m:func><m:fName><m:r><m:rPr><m:sty m:val="p"/></m:rPr><m:t>sin</m:t></m:r></m:fName><m:e><m:r><m:t>θ</m:t></m:r></m:e></m:func></m:oMath></m:oMathPara></w:p>"#,
        );
        let parts = [("word/document.xml", body.as_str())];
        let s = typst_of(&parts).source;
        assert!(s.contains("frac( a ,  2  b )"), "{s}");
        assert!(s.contains("attach( x , t:  2 )"), "{s}");
        assert!(s.contains("sqrt( y )"), "{s}");
        assert!(s.contains("lr(\\("), "{s}");
        assert!(s.contains("upright(\"sin\")"), "{s}");
        assert!(s.contains(" \"(\" "), "{s}");
        // And it compiles.
        let text = pdf_text(&parts).join("\n");
        // Letters come out in maths italic (𝑎 is U+1D44E).
        assert!(
            text.contains('𝑎') && text.contains("sin") && text.contains('√'),
            "{text}"
        );
    }

    #[test]
    fn damaged_and_foreign_files_say_so() {
        assert!(
            docx_to_typst(b"not a zip", "T")
                .err()
                .unwrap()
                .contains("zip")
        );
        let ole = [0xD0, 0xCF, 0x11, 0xE0, 0xA1, 0xB1, 0x1A, 0xE1, 0, 0];
        assert!(
            docx_to_typst(&ole, "T")
                .err()
                .unwrap()
                .contains("encrypted")
        );
        let other = package(&[("hello.txt", "hi")]);
        assert!(
            docx_to_typst(&other, "T")
                .err()
                .unwrap()
                .contains("document part")
        );
        let bad = package(&[("word/document.xml", "<w:document")]);
        assert!(docx_to_typst(&bad, "T").err().unwrap().contains("damaged"));
    }

    #[test]
    fn numbers_and_fonts() {
        assert_eq!(letters(1, false), "a");
        assert_eq!(letters(27, true), "AA");
        assert_eq!(roman(1994), "MCMXCIV");
        assert_eq!(format_number(3, "ordinal"), "3rd");
        assert_eq!(format_number(12, "ordinal"), "12th");
        assert_eq!(symbol_char('\u{F0B7}', Some("Symbol")), '•');
        assert_eq!(symbol_char('\u{F0A7}', Some("Wingdings")), '▪');
        assert_eq!(font_list("Calibri"), ["Calibri", "Carlito", "Inter"]);
        assert_eq!(
            font_list("Times New Roman"),
            [
                "Times New Roman",
                "Liberation Serif",
                "Tinos",
                "Source Serif 4"
            ]
        );
        assert_eq!(font_list("Consolas"), ["Consolas", "JetBrains Mono"]);
        assert_eq!(
            resolve("word/document.xml", "media/a.png"),
            "word/media/a.png"
        );
        assert_eq!(
            resolve("word/document.xml", "../customXml/x.xml"),
            "customXml/x.xml"
        );
        assert_eq!(
            resolve("word/document.xml", "/word/media/b.png"),
            "word/media/b.png"
        );
        assert_eq!(pt(12.0), "12pt");
        assert_eq!(pt(0.333), "0.33pt");
        assert_eq!(pt(f32::NAN), "0pt");
    }

    /// Every .docx under `$DOCX_DIR` typesets; PDFs go to `$DOCX_OUT` to
    /// look at. `cargo test -p mdedit-pdf every_sample -- --ignored --nocapture`
    #[test]
    #[ignore = "needs sample documents"]
    fn every_sample_typesets() {
        let Ok(dir) = std::env::var("DOCX_DIR") else {
            return;
        };
        let out = std::env::var("DOCX_OUT").ok();
        let mut db = mdedit_core::mermaid::fontdb::Database::new();
        db.load_system_fonts();
        let opts = DocxOptions {
            fonts: fonts(),
            system: Some(std::sync::Arc::new(db)),
        };
        let mut files = Vec::new();
        let mut stack = vec![std::path::PathBuf::from(dir)];
        while let Some(d) = stack.pop() {
            for e in std::fs::read_dir(&d).unwrap().flatten() {
                let p = e.path();
                if p.is_dir() {
                    stack.push(p);
                } else if p.extension().is_some_and(|x| x == "docx") {
                    files.push(p);
                }
            }
        }
        files.sort();
        let mut failed = Vec::new();
        for f in &files {
            let bytes = std::fs::read(f).unwrap();
            let start = std::time::Instant::now();
            match docx_to_pdf(&bytes, "T", &opts) {
                Ok(pdf) => {
                    println!(
                        "ok   {:>6} ms  {}",
                        start.elapsed().as_millis(),
                        f.display()
                    );
                    if let Some(out) = &out {
                        let name = f.file_stem().unwrap().to_string_lossy().to_string();
                        std::fs::write(format!("{out}/{name}.pdf"), pdf).unwrap();
                        if let Ok(t) = docx_to_typst(&bytes, "T") {
                            std::fs::write(format!("{out}/{name}.typ"), t.source).unwrap();
                        }
                    }
                }
                Err(e) => {
                    println!("FAIL {}: {e}", f.display());
                    failed.push(f.clone());
                }
            }
        }
        assert!(
            failed.is_empty(),
            "{} of {} failed",
            failed.len(),
            files.len()
        );
    }

    /// A transparent 1×1 PNG.
    const PNG_1X1: &[u8] = &[
        0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44,
        0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1F,
        0x15, 0xC4, 0x89, 0x00, 0x00, 0x00, 0x0A, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9C, 0x63, 0x00,
        0x01, 0x00, 0x00, 0x05, 0x00, 0x01, 0x0D, 0x0A, 0x2D, 0xB4, 0x00, 0x00, 0x00, 0x00, 0x49,
        0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
    ];

    fn add_file(zip_bytes: Vec<u8>, name: &str, data: &[u8]) -> Vec<u8> {
        let mut archive = zip::ZipArchive::new(Cursor::new(zip_bytes)).unwrap();
        let mut buf = Cursor::new(Vec::new());
        {
            let mut out = zip::ZipWriter::new(&mut buf);
            let opts = zip::write::SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Stored);
            for i in 0..archive.len() {
                let mut f = archive.by_index(i).unwrap();
                let mut body = Vec::new();
                f.read_to_end(&mut body).unwrap();
                out.start_file(f.name().to_string(), opts).unwrap();
                out.write_all(&body).unwrap();
            }
            out.start_file(name, opts).unwrap();
            out.write_all(data).unwrap();
            out.finish().unwrap();
        }
        buf.into_inner()
    }
}
