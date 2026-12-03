//! Reading PDFs for the viewer: page sizes, drawing pages, the text on them
//! and where each letter sits, and the links they carry.
//!
//! Everything is measured in PDF points on the page as it is shown: origin
//! top left, y down, the page's own rotation already applied. The viewer
//! scales that to the screen, so selection, find and links all share one
//! coordinate system with the drawn pages.
//!
//! Text comes from running the page through the same interpreter that draws
//! it, but with a device that records each glyph's character and box
//! instead of painting it. Words and lines are not in a PDF: they are
//! inferred here from the gaps between glyphs, which is how every viewer
//! does it and why copying from a PDF is never quite perfect.

use std::ops::Range;
use std::sync::Arc;

use hayro::hayro_interpret::font::GlyphRun;
use hayro::hayro_interpret::hayro_cmap::BfString;
use hayro::hayro_interpret::{
    BlendMode, ClipPath, Context, Device, DrawMode, DrawProps, Image, ImageDrawProps,
    InterpreterCache, InterpreterSettings, RenderContent, SoftMask, TransformExt as _,
    interpret_page,
};
use hayro::hayro_syntax::object::{Array, Dict, Name, Object, ObjectIdentifier};
use hayro::hayro_syntax::page::Page;
use hayro::hayro_syntax::{LoadPdfError, Pdf};
use hayro::kurbo::{Affine, BezPath, Point, Shape as _};
use hayro::vello_cpu::color::AlphaColor;
use hayro::vello_cpu::color::Srgb;
use hayro::vello_cpu::color::palette::css::WHITE;
use hayro::{PixmapSettings, RenderCache, RenderSettings};

mod annot;
mod eu_list;
mod ltv;
mod revocation;
mod sign;
mod signature;
mod timestamp;
mod trust;
/// A key and certificate for tests: an issuer when `ca`.
#[cfg(test)]
pub(crate) use trust::tests::cert as test_cert;
mod write;

pub use annot::{
    Editable, Item, Kind, MAX_SIZE, MIN_SIZE, SaveError, check, flatten, save, text_width,
};
pub use eu_list::{
    EuTrust, LOTL_URL, ListOfLists, Pointer, TrustedList, Vouch, lotl_signers, pivots,
    read_list_of_lists, read_trusted_list,
};
pub use ltv::{LongTerm, add_long_term, store_validation};
pub use revocation::{
    Evidence, Fetch, OnlineCheck, Request, Revocation, Whose, check_certificates_online,
};
pub use sign::{
    DigitalId, IdError, KeyKind, Look, SignError, SignSpec, SignTime, Stamp, sign, sign_preview,
    sign_with, timestamp_document,
};
pub use signature::{
    Changes, Check, Signature, SignatureKind, Signer, Status, certification, describe_certificate,
};
pub use timestamp::{REQUEST_TYPE, Timestamp, request as timestamp_request, token_from_reply};
pub use trust::{CertPath, Trust, certificate_is_issuer, read_certificate};

/// The largest side of a drawn page, in pixels. Past this a page costs more
/// memory than any screen can show.
pub const MAX_PIXELS: f32 = 8192.;

/// A rectangle on a page, in points, y down.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Rect {
    pub x0: f32,
    pub y0: f32,
    pub x1: f32,
    pub y1: f32,
}

impl Rect {
    pub fn width(&self) -> f32 {
        self.x1 - self.x0
    }

    pub fn height(&self) -> f32 {
        self.y1 - self.y0
    }

    pub fn contains(&self, x: f32, y: f32) -> bool {
        x >= self.x0 && x <= self.x1 && y >= self.y0 && y <= self.y1
    }

    pub fn union(&self, o: &Rect) -> Rect {
        Rect {
            x0: self.x0.min(o.x0),
            y0: self.y0.min(o.y0),
            x1: self.x1.max(o.x1),
            y1: self.y1.max(o.y1),
        }
    }

    fn from_kurbo(r: hayro::kurbo::Rect) -> Rect {
        Rect {
            x0: r.x0 as f32,
            y0: r.y0 as f32,
            x1: r.x1 as f32,
            y1: r.y1 as f32,
        }
    }
}

/// Why a PDF couldn't be opened.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OpenError {
    /// It's encrypted, and the password (none, the first time) isn't right.
    Password,
    /// It isn't a PDF, or is too damaged to read.
    Invalid,
}

/// A page drawn to pixels: RGBA, row by row, `width * height * 4` bytes.
pub struct Bitmap {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

/// An open PDF. It can be shared across threads: each call reads what it
/// needs, so pages can be drawn and read in parallel.
pub struct Document {
    pdf: Pdf,
    sizes: Vec<(f32, f32)>,
}

impl Document {
    /// Open `bytes`, with `password` if it's encrypted (an empty password is
    /// tried first, which is all most encrypted PDFs need).
    pub fn open(bytes: Arc<Vec<u8>>, password: &str) -> Result<Document, OpenError> {
        let pdf = Pdf::new_with_password(bytes, password).map_err(|e| match e {
            LoadPdfError::Decryption(_) => OpenError::Password,
            LoadPdfError::Invalid => OpenError::Invalid,
        })?;
        let sizes: Vec<(f32, f32)> = pdf.pages().iter().map(|p| p.render_dimensions()).collect();
        if sizes.is_empty() {
            return Err(OpenError::Invalid);
        }
        Ok(Document { pdf, sizes })
    }

    pub fn page_count(&self) -> usize {
        self.sizes.len()
    }

    /// Page `index`'s width and height in points, as shown.
    pub fn page_size(&self, index: usize) -> (f32, f32) {
        self.sizes.get(index).copied().unwrap_or((612., 792.))
    }

    /// The document's title, if it has one.
    pub fn title(&self) -> Option<String> {
        self.pdf
            .metadata()
            .title
            .as_deref()
            .map(decode_text)
            .filter(|t| !t.trim().is_empty())
    }

    fn page(&self, index: usize) -> Option<&Page<'_>> {
        self.pdf.pages().get(index)
    }

    /// Draw page `index` at `scale` pixels per point, on white. The scale is
    /// lowered if the result would pass [`MAX_PIXELS`] on either side.
    pub fn render(&self, index: usize, scale: f32) -> Option<Bitmap> {
        self.draw(index, scale, WHITE)
    }

    /// Draw page `index` on `bg`. Premultiplied, which only matters when the
    /// background isn't opaque.
    fn draw(&self, index: usize, scale: f32, bg: AlphaColor<Srgb>) -> Option<Bitmap> {
        let page = self.page(index)?;
        let (w, h) = page.render_dimensions();
        let scale = scale.min(MAX_PIXELS / w.max(h).max(1.)).max(0.01);
        let pixmap = hayro::render(
            page,
            &RenderCache::new(),
            &InterpreterSettings::default(),
            &RenderSettings::default(),
            &PixmapSettings {
                x_scale: scale,
                y_scale: scale,
                bg_color: bg,
            },
        );
        let (width, height) = (pixmap.width() as u32, pixmap.height() as u32);
        let rgba = pixmap.data_as_u8_slice().to_vec();
        Some(Bitmap {
            width,
            height,
            rgba,
        })
    }

    /// The text on page `index` and where it sits.
    pub fn text(&self, index: usize) -> PageText {
        let Some(page) = self.page(index) else {
            return PageText::default();
        };
        let (w, h) = page.render_dimensions();
        let cache = InterpreterCache::new();
        let settings = InterpreterSettings {
            // Form fields and notes are annotations; the page's own text is
            // what selection and find are for.
            render_content: RenderContent::PAGE,
            ..InterpreterSettings::default()
        };
        let mut ctx = Context::new(
            page.initial_transform(true).to_kurbo(),
            hayro::kurbo::Rect::new(0., 0., w as f64, h as f64),
            &cache,
            page.xref(),
            settings,
        );
        let mut device = TextDevice::default();
        interpret_page(page, &mut ctx, &mut device);
        PageText::build(device.glyphs)
    }

    /// The links on page `index`.
    pub fn links(&self, index: usize) -> Vec<Link> {
        let Some(page) = self.page(index) else {
            return Vec::new();
        };
        let Some(annots) = page.raw().get::<Array<'_>>(b"Annots") else {
            return Vec::new();
        };
        let to_page = page.initial_transform(true).to_kurbo();
        let mut out = Vec::new();
        for annot in annots.iter::<Dict<'_>>() {
            if annot.get::<Name<'_>>(b"Subtype").as_ref().map(Name::as_str) != Some("Link") {
                continue;
            }
            let Some(rect) = annot.get::<hayro::hayro_syntax::object::Rect>(b"Rect") else {
                continue;
            };
            let r = hayro::kurbo::Rect::new(rect.x0, rect.y0, rect.x1, rect.y1);
            let rect = Rect::from_kurbo(to_page.transform_rect_bbox(r));
            let target = match annot.get::<Dict<'_>>(b"A") {
                Some(action) => self.action_target(&action),
                None => annot
                    .get::<Object<'_>>(b"Dest")
                    .and_then(|d| self.dest_target(d, 0)),
            };
            if let Some(target) = target {
                out.push(Link { rect, target });
            }
        }
        out
    }

    fn action_target(&self, action: &Dict<'_>) -> Option<LinkTarget> {
        match action.get::<Name<'_>>(b"S")?.as_str() {
            "URI" => {
                let uri = action.get::<hayro::hayro_syntax::object::String<'_>>(b"URI")?;
                let uri = String::from_utf8_lossy(uri.as_bytes()).trim().to_string();
                // A PDF can come from anyone, and `file:` or a custom scheme
                // can launch things: only web and mail links are kept.
                crate::os::is_openable_link(&uri).then_some(LinkTarget::Uri(uri))
            }
            "GoTo" => self.dest_target(action.get::<Object<'_>>(b"D")?, 0),
            _ => None,
        }
    }

    /// Where a destination points: an explicit `[page /XYZ left top zoom]`
    /// array, or a name looked up in the document's named destinations.
    ///
    /// A name can lead to another name, or a dictionary to itself, so
    /// `depth` counts the steps: a hostile file could otherwise recurse
    /// until the stack runs out, which takes the whole app down.
    fn dest_target(&self, dest: Object<'_>, depth: u32) -> Option<LinkTarget> {
        if depth > MAX_DEST_STEPS {
            return None;
        }
        match dest {
            Object::Array(a) => self.explicit_dest(&a),
            Object::Name(n) => self.named_dest(n.as_ref(), depth + 1),
            Object::String(s) => self.named_dest(s.as_bytes(), depth + 1),
            Object::Dict(d) => self.dest_target(d.get::<Object<'_>>(b"D")?, depth + 1),
            _ => None,
        }
    }

    fn explicit_dest(&self, a: &Array<'_>) -> Option<LinkTarget> {
        let mut items = a.flex_iter();
        let page = items.next::<Dict<'_>>()?;
        let id = page.obj_id()?;
        let index = self.page_index(id)?;
        // Only /XYZ, /FitH and /FitBH say how far down the page to go.
        let kind = items.next::<Name<'_>>();
        let top = match kind.as_ref().map(Name::as_str) {
            Some("XYZ") => {
                let _left = items.next::<Object<'_>>();
                items.next::<f32>()
            }
            Some("FitH") | Some("FitBH") => items.next::<f32>(),
            _ => None,
        };
        // Destinations are in the page's own space, y up; turn the top into
        // the shown page's y.
        let top = top.and_then(|t| {
            let p = self.page(index)?;
            let to_page = p.initial_transform(true).to_kurbo();
            Some((to_page * Point::new(0., t as f64)).y.max(0.) as f32)
        });
        Some(LinkTarget::Page { index, top })
    }

    fn page_index(&self, id: ObjectIdentifier) -> Option<usize> {
        self.pdf
            .pages()
            .iter()
            .position(|p| p.raw().obj_id() == Some(id))
    }

    fn named_dest(&self, name: &[u8], depth: u32) -> Option<LinkTarget> {
        let xref = self.pdf.xref();
        let catalog = xref.get::<Dict<'_>>(xref.root_id())?;
        // PDF 1.2 and later: a name tree under /Names /Dests.
        if let Some(tree) = catalog
            .get::<Dict<'_>>(b"Names")
            .and_then(|n| n.get::<Dict<'_>>(b"Dests"))
            && let Some(dest) = name_tree_lookup(&tree, name)
        {
            return self.dest_target(dest, depth);
        }
        // PDF 1.1: a plain dictionary under /Dests.
        let dests = catalog.get::<Dict<'_>>(b"Dests")?;
        let dest = dests.get::<Object<'_>>(name)?;
        self.dest_target(dest, depth)
    }
}

/// How many names or dictionaries a destination may pass through before it
/// is given up on. Real files use one.
const MAX_DEST_STEPS: u32 = 16;
/// How many name-tree nodes one lookup may visit. Real trees hold thousands
/// of names in a few dozen nodes.
const MAX_TREE_NODES: usize = 10_000;

/// Look `key` up in a name tree. The tree comes from the file, so it may
/// loop back on itself or list the same kid many times over (which, nested,
/// would mean exponentially many visits): each node is visited at most once,
/// and only so many in all.
fn name_tree_lookup<'a>(root: &Dict<'a>, key: &[u8]) -> Option<Object<'a>> {
    let mut seen = std::collections::HashSet::new();
    let mut budget = MAX_TREE_NODES;
    name_tree_walk(root, key, 0, &mut seen, &mut budget)
}

fn name_tree_walk<'a>(
    node: &Dict<'a>,
    key: &[u8],
    depth: u32,
    seen: &mut std::collections::HashSet<ObjectIdentifier>,
    budget: &mut usize,
) -> Option<Object<'a>> {
    if depth > 32 || *budget == 0 {
        return None;
    }
    *budget -= 1;
    if let Some(id) = node.obj_id()
        && !seen.insert(id)
    {
        return None;
    }
    if let Some(names) = node.get::<Array<'a>>(b"Names") {
        let mut it = names.flex_iter();
        while let Some(k) = it.next::<hayro::hayro_syntax::object::String<'a>>() {
            let v = it.next::<Object<'a>>()?;
            if k.as_bytes() == key {
                return Some(v);
            }
        }
    }
    if let Some(kids) = node.get::<Array<'a>>(b"Kids") {
        for kid in kids.iter::<Dict<'a>>() {
            if let Some(found) = name_tree_walk(&kid, key, depth + 1, seen, budget) {
                return Some(found);
            }
        }
    }
    None
}

/// A PDF text string: UTF-16 with a byte-order mark, UTF-8 with one (PDF
/// 2.0), or otherwise PDFDocEncoding, which is Latin-1 for everything a
/// title is likely to hold.
fn decode_text(bytes: &[u8]) -> String {
    if let Some(rest) = bytes.strip_prefix(&[0xfe, 0xff]) {
        let units: Vec<u16> = rest
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&c| u16::from_be_bytes(c))
            .collect();
        return String::from_utf16_lossy(&units);
    }
    if let Some(rest) = bytes.strip_prefix(&[0xef, 0xbb, 0xbf]) {
        return String::from_utf8_lossy(rest).into_owned();
    }
    bytes.iter().map(|&b| b as char).collect()
}

/// Where a link goes.
#[derive(Clone, Debug, PartialEq)]
pub enum LinkTarget {
    /// A web or mail address; nothing else is read as a link.
    Uri(String),
    /// A page of this document, and how far down it, in points.
    Page { index: usize, top: Option<f32> },
}

#[derive(Clone, Debug, PartialEq)]
pub struct Link {
    pub rect: Rect,
    pub target: LinkTarget,
}

/// One glyph's worth of text: usually one character, sometimes a ligature
/// ("fi"), sometimes nothing (a glyph the PDF gives no meaning for). Spaces
/// the PDF only implies by a gap are added with `implied` set.
#[derive(Clone, Debug, PartialEq)]
pub struct Glyph {
    pub text: String,
    pub rect: Rect,
    pub implied: bool,
}

/// A run of glyphs read as one line.
#[derive(Clone, Debug, PartialEq)]
pub struct Line {
    pub glyphs: Range<usize>,
    pub rect: Rect,
}

/// A page's text: glyphs in reading order (the order the PDF draws them,
/// which for anything sensibly made is reading order), grouped into lines.
/// Positions in the text are glyph indices, `0..=glyphs.len()`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PageText {
    pub glyphs: Vec<Glyph>,
    pub lines: Vec<Line>,
    /// The text lowercased, lines joined by a space, for find; and where
    /// each glyph starts in it.
    search: String,
    starts: Vec<usize>,
}

impl PageText {
    fn build(raw: Vec<Glyph>) -> PageText {
        let mut glyphs: Vec<Glyph> = Vec::with_capacity(raw.len());
        let mut lines: Vec<Line> = Vec::new();
        for g in raw {
            if g.rect.width() <= 0. && g.rect.height() <= 0. {
                continue;
            }
            let same_line = glyphs.last().is_some_and(|prev| {
                let line = lines.last().expect("a glyph means a line");
                continues_line(&line.rect, prev, &g)
            });
            if same_line {
                let prev = glyphs.last().expect("checked above");
                let size = prev.rect.height().max(g.rect.height());
                let gap = g.rect.x0 - prev.rect.x1;
                let spaced = prev.text.ends_with(char::is_whitespace)
                    || g.text.starts_with(char::is_whitespace);
                if gap > size * 0.15 && !spaced {
                    let rect = Rect {
                        x0: prev.rect.x1,
                        x1: g.rect.x0,
                        y0: prev.rect.y0.min(g.rect.y0),
                        y1: prev.rect.y1.max(g.rect.y1),
                    };
                    glyphs.push(Glyph {
                        text: " ".into(),
                        rect,
                        implied: true,
                    });
                }
                let line = lines.last_mut().expect("checked above");
                line.rect = line.rect.union(&g.rect);
                glyphs.push(g);
                line.glyphs.end = glyphs.len();
            } else {
                let start = glyphs.len();
                lines.push(Line {
                    glyphs: start..start + 1,
                    rect: g.rect,
                });
                glyphs.push(g);
            }
        }
        let mut search = String::new();
        let mut starts = Vec::with_capacity(glyphs.len());
        for line in &lines {
            if !search.is_empty() {
                search.push(' ');
            }
            for g in &glyphs[line.glyphs.clone()] {
                starts.push(search.len());
                search.push_str(&g.text.to_lowercase());
            }
        }
        PageText {
            glyphs,
            lines,
            search,
            starts,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.glyphs.is_empty()
    }

    /// The position nearest to `(x, y)`: in the line under it (or the
    /// nearest line), before or after the glyph under it by which half was
    /// hit.
    pub fn position_at(&self, x: f32, y: f32) -> usize {
        let Some(line) = self.line_at(y, x) else {
            return 0;
        };
        for i in line.glyphs.clone() {
            let r = &self.glyphs[i].rect;
            if x < (r.x0 + r.x1) / 2. {
                return i;
            }
        }
        line.glyphs.end
    }

    /// The line `y` falls in; failing that, the nearest one, preferring the
    /// one `x` is beside.
    fn line_at(&self, y: f32, x: f32) -> Option<&Line> {
        let distance = |l: &Line| {
            let dy = if y < l.rect.y0 {
                l.rect.y0 - y
            } else if y > l.rect.y1 {
                y - l.rect.y1
            } else {
                0.
            };
            let dx = if x < l.rect.x0 {
                l.rect.x0 - x
            } else if x > l.rect.x1 {
                x - l.rect.x1
            } else {
                0.
            };
            // Vertical distance decides; across columns, horizontal breaks
            // the tie.
            dy * 4. + dx
        };
        self.lines
            .iter()
            .min_by(|a, b| distance(a).total_cmp(&distance(b)))
    }

    /// The word around `(x, y)`, for a double click: a run of letters and
    /// digits, or the single glyph hit if it isn't one.
    pub fn word_at(&self, x: f32, y: f32) -> Range<usize> {
        let Some(line) = self.line_at(y, x) else {
            return 0..0;
        };
        let hit = line
            .glyphs
            .clone()
            .find(|&i| x <= self.glyphs[i].rect.x1)
            .unwrap_or(line.glyphs.end.saturating_sub(1));
        let wordy = |i: usize| {
            self.glyphs[i]
                .text
                .chars()
                .any(|c| c.is_alphanumeric() || c == '_' || c == '\'')
        };
        if line.glyphs.is_empty() || !wordy(hit) {
            return hit..(hit + 1).min(line.glyphs.end);
        }
        let mut start = hit;
        while start > line.glyphs.start && wordy(start - 1) {
            start -= 1;
        }
        let mut end = hit + 1;
        while end < line.glyphs.end && wordy(end) {
            end += 1;
        }
        start..end
    }

    /// The line around `(x, y)`, for a triple click.
    pub fn line_range_at(&self, x: f32, y: f32) -> Range<usize> {
        self.line_at(y, x).map(|l| l.glyphs.clone()).unwrap_or(0..0)
    }

    /// One highlight box per line the range touches.
    pub fn rects(&self, range: Range<usize>) -> Vec<Rect> {
        let mut out = Vec::new();
        for line in &self.lines {
            let from = range.start.max(line.glyphs.start);
            let to = range.end.min(line.glyphs.end);
            if from >= to {
                continue;
            }
            let mut r = self.glyphs[from].rect;
            for g in &self.glyphs[from + 1..to] {
                r = r.union(&g.rect);
            }
            // As tall as the line, so a highlight doesn't jitter with each
            // letter's height.
            r.y0 = r.y0.min(line.rect.y0);
            r.y1 = r.y1.max(line.rect.y1);
            out.push(r);
        }
        out
    }

    /// The text in `range`, lines separated by newlines.
    pub fn text_of(&self, range: Range<usize>) -> String {
        let mut out = String::new();
        let mut first = true;
        for line in &self.lines {
            let from = range.start.max(line.glyphs.start);
            let to = range.end.min(line.glyphs.end);
            if from >= to {
                continue;
            }
            if !first {
                out.push('\n');
            }
            first = false;
            for g in &self.glyphs[from..to] {
                out.push_str(&g.text);
            }
        }
        out
    }

    /// Every case-insensitive match of `query`, as glyph ranges. Runs of
    /// whitespace in the query match any whitespace, including a line break.
    pub fn find(&self, query: &str) -> Vec<Range<usize>> {
        let needle = query.split_whitespace().collect::<Vec<_>>().join(" ");
        let needle = needle.to_lowercase();
        if needle.is_empty() {
            return Vec::new();
        }
        let mut out = Vec::new();
        let mut from = 0;
        while let Some(at) = self.search[from..].find(&needle) {
            let start = from + at;
            let end = start + needle.len();
            let g0 = self
                .starts
                .partition_point(|&s| s <= start)
                .saturating_sub(1);
            let g1 = self.starts.partition_point(|&s| s < end);
            if g0 < g1 {
                out.push(g0..g1);
            }
            from = start + needle[..].chars().next().map_or(1, char::len_utf8);
        }
        out
    }
}

/// Does `g` carry on the line whose glyphs so far span `line`, after `prev`?
/// It must sit at about the same height and not jump back to the left.
fn continues_line(line: &Rect, prev: &Glyph, g: &Glyph) -> bool {
    let overlap = line.y1.min(g.rect.y1) - line.y0.max(g.rect.y0);
    let height = g.rect.height().min(line.height()).max(0.1);
    let level = overlap >= height * 0.5;
    let forward = g.rect.x0 >= prev.rect.x0 - prev.rect.height() * 0.5;
    level && forward
}

/// A device that records glyphs instead of drawing anything.
#[derive(Default)]
struct TextDevice {
    glyphs: Vec<Glyph>,
    /// The last run seen, to skip it being drawn twice (fill, then stroke).
    last_run: Option<(usize, [f64; 6])>,
}

impl<'a> Device<'a> for TextDevice {
    fn draw_path(&mut self, _: &BezPath, _: DrawProps<'a>, _: &DrawMode) {}
    fn push_clip_path(&mut self, _: &ClipPath) {}
    fn push_transparency_group(&mut self, _: f32, _: Option<SoftMask<'a>>, _: BlendMode) {}
    fn draw_image(&mut self, _: Image<'a, '_>, _: ImageDrawProps<'a>) {}
    fn pop_clip(&mut self) {}
    fn pop_transparency_group(&mut self) {}

    fn draw_glyph_run(&mut self, run: &GlyphRun<'_, 'a>, props: DrawProps<'a>, _: &DrawMode) {
        let glyphs = run.glyphs();
        let Some(first) = glyphs.first() else {
            return;
        };
        let key = (
            glyphs.len(),
            (props.transform * first.transform()).as_coeffs(),
        );
        if self.last_run == Some(key) {
            return;
        }
        self.last_run = Some(key);
        for g in glyphs {
            let text = match g.as_unicode() {
                Some(BfString::Char(c)) => c.to_string(),
                Some(BfString::String(s)) => s,
                None => String::new(),
            };
            let advance = match &**g {
                hayro::hayro_interpret::font::Glyph::Outline(o) => o
                    .advance_width()
                    .filter(|w| *w > 0.)
                    .unwrap_or_else(|| o.outline().bounding_box().x1.max(250.) as f32),
                hayro::hayro_interpret::font::Glyph::Type3(t) => {
                    t.advance_width().filter(|w| *w > 0.).unwrap_or(500.)
                }
            };
            // Glyph space is a thousand units to the em; most fonts reach
            // about 800 up and 200 down from the baseline.
            let em = hayro::kurbo::Rect::new(0., -200., advance as f64, 800.);
            let to_page: Affine = props.transform * g.transform();
            let rect = Rect::from_kurbo(to_page.transform_rect_bbox(em));
            self.glyphs.push(Glyph {
                text,
                rect,
                implied: false,
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pdf_writer::types::{ActionType, AnnotationType};
    use pdf_writer::{Content, Finish, Name as PName, Pdf as PdfW, Rect as PRect, Ref, Str};

    /// Two US Letter pages. Page one has two lines of Helvetica text and
    /// three links (a web address, page two, and a `file:` address that must
    /// not count); page two says "Second page".
    fn sample() -> Vec<u8> {
        let mut pdf = PdfW::new();
        let unsafe_link = Ref::new(10);
        let (catalog, tree, p1, p2, font, c1, c2, l1, l2) = (
            Ref::new(1),
            Ref::new(2),
            Ref::new(3),
            Ref::new(4),
            Ref::new(5),
            Ref::new(6),
            Ref::new(7),
            Ref::new(8),
            Ref::new(9),
        );
        pdf.catalog(catalog).pages(tree);
        pdf.pages(tree).kids([p1, p2]).count(2);
        for (id, content, annots) in [(p1, c1, vec![l1, l2, unsafe_link]), (p2, c2, vec![])] {
            let mut page = pdf.page(id);
            page.media_box(PRect::new(0., 0., 612., 792.));
            page.parent(tree);
            page.contents(content);
            if !annots.is_empty() {
                page.annotations(annots);
            }
            page.resources().fonts().pair(PName(b"F1"), font);
            page.finish();
        }
        pdf.type1_font(font).base_font(PName(b"Helvetica"));
        let mut a = pdf.annotation(l1);
        a.subtype(AnnotationType::Link);
        a.rect(PRect::new(72., 690., 200., 710.));
        a.action()
            .action_type(ActionType::Uri)
            .uri(Str(b"https://example.com/"));
        a.finish();
        let mut a = pdf.annotation(l2);
        a.subtype(AnnotationType::Link);
        a.rect(PRect::new(72., 650., 200., 670.));
        a.action()
            .action_type(ActionType::GoTo)
            .destination()
            .page(p2)
            .xyz(0., 500., None);
        a.finish();
        let mut a = pdf.annotation(unsafe_link);
        a.subtype(AnnotationType::Link);
        a.rect(PRect::new(72., 600., 200., 620.));
        a.action()
            .action_type(ActionType::Uri)
            .uri(Str(b"file:///usr/bin/xterm"));
        a.finish();
        let mut text = Content::new();
        text.begin_text()
            .set_font(PName(b"F1"), 20.)
            .next_line(72., 700.)
            .show(Str(b"Hello world"))
            .next_line(0., -40.)
            .show(Str(b"Second line"))
            .end_text();
        pdf.stream(c1, &text.finish());
        let mut text = Content::new();
        text.begin_text()
            .set_font(PName(b"F1"), 20.)
            .next_line(72., 700.)
            .show(Str(b"Second page"))
            .end_text();
        pdf.stream(c2, &text.finish());
        pdf.finish()
    }

    #[test]
    fn opens_and_measures() {
        let doc = Document::open(Arc::new(sample()), "").unwrap();
        assert_eq!(doc.page_count(), 2);
        assert_eq!(doc.page_size(0), (612., 792.));
        assert_eq!(
            Document::open(Arc::new(b"not a pdf".to_vec()), "").err(),
            Some(OpenError::Invalid)
        );
    }

    #[test]
    fn draws_a_page_at_a_scale() {
        let doc = Document::open(Arc::new(sample()), "").unwrap();
        let bmp = doc.render(0, 0.5).unwrap();
        assert_eq!((bmp.width, bmp.height), (306, 396));
        assert_eq!(bmp.rgba.len(), 306 * 396 * 4);
        // Mostly white, but the text left some ink.
        assert!(bmp.rgba.chunks(4).any(|p| p[0] < 128));
        assert!(doc.render(5, 1.).is_none());
    }

    #[test]
    fn reads_text_in_lines_with_positions() {
        let doc = Document::open(Arc::new(sample()), "").unwrap();
        let text = doc.text(0);
        assert_eq!(text.lines.len(), 2);
        let all = 0..text.glyphs.len();
        assert_eq!(text.text_of(all), "Hello world\nSecond line");
        // The baseline was 92pt from the top; letters sit just above it.
        let h = &text.glyphs[0].rect;
        assert!(h.x0 > 71. && h.x0 < 73., "{h:?}");
        assert!(h.y1 > 92. && h.y1 < 100. && h.y0 < 80., "{h:?}");
    }

    #[test]
    fn positions_words_and_highlights() {
        let doc = Document::open(Arc::new(sample()), "").unwrap();
        let text = doc.text(0);
        let first = text.lines[0].rect;
        let mid_y = (first.y0 + first.y1) / 2.;
        // Left of everything: the start of the nearest line.
        assert_eq!(text.position_at(0., mid_y), 0);
        // Far right: the end of that line.
        assert_eq!(text.position_at(600., mid_y), text.lines[0].glyphs.end);
        // Below the second line: still the second line.
        let second = text.position_at(0., 300.);
        assert_eq!(second, text.lines[1].glyphs.start);
        let w = text.glyphs[7].rect; // the "o" of "world"
        let word = text.word_at((w.x0 + w.x1) / 2., mid_y);
        assert_eq!(text.text_of(word), "world");
        let all = 0..text.glyphs.len();
        assert_eq!(text.rects(all).len(), 2);
    }

    #[test]
    fn finds_across_case_and_lines() {
        let doc = Document::open(Arc::new(sample()), "").unwrap();
        let text = doc.text(0);
        let hits = text.find("WORLD");
        assert_eq!(hits.len(), 1);
        assert_eq!(text.text_of(hits[0].clone()), "world");
        let across = text.find("world  second");
        assert_eq!(across.len(), 1);
        assert_eq!(text.text_of(across[0].clone()), "world\nSecond");
        assert_eq!(text.find("line").len(), 1);
        assert!(text.find("missing").is_empty());
        assert!(text.find("  ").is_empty());
    }

    #[test]
    fn reads_links() {
        let doc = Document::open(Arc::new(sample()), "").unwrap();
        let links = doc.links(0);
        // The file: link is dropped.
        assert_eq!(links.len(), 2, "{links:?}");
        assert_eq!(
            links[0].target,
            LinkTarget::Uri("https://example.com/".into())
        );
        // y flipped: 710pt up is 82pt down.
        assert!((links[0].rect.y0 - 82.).abs() < 0.01, "{:?}", links[0].rect);
        assert_eq!(
            links[1].target,
            LinkTarget::Page {
                index: 1,
                top: Some(292.)
            }
        );
        assert!(doc.links(1).is_empty());
    }

    #[test]
    fn can_be_shared_with_background_threads() {
        fn shareable<T: Send + Sync>() {}
        shareable::<Document>();
        shareable::<PageText>();
    }

    /// One page with one link to the named destination `start`, and the
    /// catalog entries `extra` writes (its named destinations).
    fn with_named_dests(extra: impl FnOnce(&mut PdfW, Ref)) -> Vec<u8> {
        let mut pdf = PdfW::new();
        let (catalog, tree, page, link) = (Ref::new(1), Ref::new(2), Ref::new(3), Ref::new(4));
        extra(&mut pdf, catalog);
        pdf.pages(tree).kids([page]).count(1);
        let mut p = pdf.page(page);
        p.media_box(PRect::new(0., 0., 612., 792.));
        p.parent(tree);
        p.annotations([link]);
        p.finish();
        let mut a = pdf.annotation(link);
        a.subtype(AnnotationType::Link);
        a.rect(PRect::new(72., 690., 200., 710.));
        a.pair(PName(b"Dest"), PName(b"start"));
        a.finish();
        pdf.finish()
    }

    #[test]
    fn a_name_that_names_itself_is_not_followed_forever() {
        // /Dests << /start /start >>: every lookup leads back to itself.
        let bytes = with_named_dests(|pdf, catalog| {
            let mut c = pdf.indirect(catalog).dict();
            c.pair(PName(b"Type"), PName(b"Catalog"));
            c.pair(PName(b"Pages"), Ref::new(2));
            c.insert(PName(b"Dests"))
                .dict()
                .pair(PName(b"start"), PName(b"start"));
        });
        let doc = Document::open(Arc::new(bytes), "").unwrap();
        assert!(doc.links(0).is_empty());
    }

    #[test]
    fn a_name_tree_listing_kids_over_and_over_is_walked_once() {
        // Forty levels, each listing the next level twice: walked naively
        // that is 2^40 visits. "start" isn't in it.
        let bytes = with_named_dests(|pdf, catalog| {
            let first = 100;
            let mut c = pdf.indirect(catalog).dict();
            c.pair(PName(b"Type"), PName(b"Catalog"));
            c.pair(PName(b"Pages"), Ref::new(2));
            c.insert(PName(b"Names"))
                .dict()
                .pair(PName(b"Dests"), Ref::new(first));
            c.finish();
            for level in 0..40 {
                let mut node = pdf.indirect(Ref::new(first + level)).dict();
                if level < 39 {
                    let next = Ref::new(first + level + 1);
                    node.insert(PName(b"Kids")).array().items([next, next]);
                } else {
                    node.insert(PName(b"Names")).array();
                }
            }
        });
        let doc = Document::open(Arc::new(bytes), "").unwrap();
        let started = std::time::Instant::now();
        assert!(doc.links(0).is_empty());
        assert!(started.elapsed() < std::time::Duration::from_secs(2));
    }

    #[test]
    fn named_destinations_are_found() {
        let bytes = with_named_dests(|pdf, catalog| {
            let mut c = pdf.indirect(catalog).dict();
            c.pair(PName(b"Type"), PName(b"Catalog"));
            c.pair(PName(b"Pages"), Ref::new(2));
            let mut names = c.insert(PName(b"Names")).dict();
            let mut dests = names.insert(PName(b"Dests")).dict();
            let mut entries = dests.insert(PName(b"Names")).array();
            entries.item(Str(b"start"));
            entries
                .push()
                .array()
                .item(Ref::new(3))
                .item(PName(b"XYZ"))
                .item(0.)
                .item(700.)
                .item(0.);
        });
        let doc = Document::open(Arc::new(bytes), "").unwrap();
        assert_eq!(
            doc.links(0)[0].target,
            LinkTarget::Page {
                index: 0,
                top: Some(92.)
            }
        );
    }

    #[test]
    fn decodes_titles() {
        assert_eq!(decode_text(b"Plain"), "Plain");
        assert_eq!(decode_text(&[0xfe, 0xff, 0, b'H', 0, b'i']), "Hi");
        assert_eq!(decode_text(&[0xef, 0xbb, 0xbf, b'o', b'k']), "ok");
    }
}
