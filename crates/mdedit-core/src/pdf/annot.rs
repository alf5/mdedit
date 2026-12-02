//! Things added on top of a PDF's pages: text, ticks, crosses and
//! signatures, each one placed, sized and turned by hand.
//!
//! They are saved as ordinary PDF annotations (free text and ink) carrying
//! their own drawing, so every viewer shows them, appended as an update so
//! the original bytes, and any signature over them, stay as they were. Each
//! also carries its own description under `/MdeditItem`, which is how
//! mdedit finds them again to edit: an annotation another program made is
//! left alone.
//!
//! Items are placed in the same space as everything else in the viewer:
//! points on the page as shown, origin top left, y down.

use std::sync::Arc;

use hayro::hayro_interpret::util::TransformExt as _;
use hayro::hayro_syntax::object::{Array, Dict, ObjectIdentifier};
use hayro::kurbo::{Affine, Point, Rect as KRect, Vec2};
use hayro::vello_cpu::color::palette::css::TRANSPARENT;
use serde::{Deserialize, Serialize};

use super::write::{self, Obj, num};
use super::{Bitmap, Document, Rect};

/// The key an mdedit item's description is kept under in its annotation.
const KEY: &[u8] = b"MdeditItem";

/// The smallest an item may be made, in points (its `size`).
pub const MIN_SIZE: f32 = 4.;
/// The largest, which is also as far as a file is trusted.
pub const MAX_SIZE: f32 = 5000.;

/// What an item is.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum Kind {
    Text {
        text: String,
    },
    Tick,
    Cross,
    /// Strokes in the item's own box: y down, one unit is the item's
    /// height, already fitted by [`Kind::signature`].
    Signature {
        strokes: Vec<Vec<[f32; 2]>>,
    },
}

/// One thing placed on a page.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Item {
    #[serde(skip)]
    pub page: usize,
    pub kind: Kind,
    /// Where its middle is, on the page as shown.
    pub center: [f32; 2],
    /// Its scale in points: the font size of text, the side of a tick or
    /// cross, the height of a signature.
    pub size: f32,
    /// Turned clockwise, in degrees.
    pub rotation: f32,
}

/// Room left around a signature's strokes, in units of its height.
const SIGN_MARGIN: f32 = 0.06;
/// How thick a signature's strokes are, in units of its height.
const SIGN_WIDTH: f32 = 0.035;
/// How thick a tick or cross is, in units of its side.
const MARK_WIDTH: f32 = 0.12;
/// Text lines, in ems: the gap from one to the next, the baseline's depth
/// in its line, and the room either side.
const LINE: f32 = 1.2;
const BASELINE: f32 = 0.86;
const TEXT_PAD: f32 = 0.1;

const BLACK: [f32; 3] = [0., 0., 0.];
/// Signatures are in ink blue, as on paper, so they read as signed rather
/// than printed.
const INK: [f32; 3] = [0.06, 0.16, 0.5];

impl Kind {
    /// A signature from strokes drawn in any units, y down, fitted to a box
    /// one unit high. `None` if there is nothing drawn.
    pub fn signature(strokes: &[Vec<(f32, f32)>]) -> Option<Kind> {
        let points = || strokes.iter().flatten();
        points().next()?;
        let (mut x0, mut y0, mut x1, mut y1) = (f32::MAX, f32::MAX, f32::MIN, f32::MIN);
        for &(x, y) in points() {
            x0 = x0.min(x);
            y0 = y0.min(y);
            x1 = x1.max(x);
            y1 = y1.max(y);
        }
        // A flat scribble (a line, a dot) still gets some height to sit in.
        let h = (y1 - y0).max((x1 - x0) * 0.15).max(1e-3);
        let k = (1. - 2. * SIGN_MARGIN) / h;
        let dy = (h - (y1 - y0)) / 2.;
        let strokes = strokes
            .iter()
            .filter(|s| !s.is_empty())
            .map(|s| {
                s.iter()
                    .map(|&(x, y)| [(x - x0) * k + SIGN_MARGIN, (y - y0 + dy) * k + SIGN_MARGIN])
                    .collect()
            })
            .collect();
        Some(Kind::Signature { strokes })
    }

    /// The item's box for a size of one: (width, height).
    pub fn natural(&self) -> (f32, f32) {
        match self {
            Kind::Text { text } => {
                let lines: Vec<&str> = text.split('\n').collect();
                let w = lines.iter().map(|l| text_width(l)).fold(0., f32::max);
                (w.max(0.5) + 2. * TEXT_PAD, lines.len() as f32 * LINE)
            }
            Kind::Tick | Kind::Cross => (1., 1.),
            Kind::Signature { strokes } => {
                let w = strokes.iter().flatten().map(|p| p[0]).fold(0., f32::max);
                (w + SIGN_MARGIN, 1.)
            }
        }
    }

    /// The strokes it's drawn with, in its box for a size of one, y down:
    /// the lines, how thick, what colour.
    fn strokes(&self) -> (Vec<Vec<[f32; 2]>>, f32, [f32; 3]) {
        match self {
            Kind::Text { .. } => (Vec::new(), 0., BLACK),
            Kind::Tick => (
                vec![vec![[0.12, 0.55], [0.4, 0.82], [0.88, 0.18]]],
                MARK_WIDTH,
                BLACK,
            ),
            Kind::Cross => (
                vec![
                    vec![[0.18, 0.18], [0.82, 0.82]],
                    vec![[0.82, 0.18], [0.18, 0.82]],
                ],
                MARK_WIDTH,
                BLACK,
            ),
            Kind::Signature { strokes } => (strokes.clone(), SIGN_WIDTH, INK),
        }
    }
}

/// The width of a line of Helvetica, in ems.
pub fn text_width(line: &str) -> f32 {
    line.chars()
        .map(|c| HELVETICA[win_ansi(c) as usize] as f32 / 1000.)
        .sum()
}

/// A character's code in WinAnsi, the encoding the standard fonts are drawn
/// with; `?` for one it doesn't have.
pub(super) fn win_ansi(c: char) -> u8 {
    match c as u32 {
        0x20..=0x7e | 0xa1..=0xac | 0xae..=0xff => c as u8,
        0xa0 | 0x09 => b' ',
        _ => match c {
            '€' => 0x80,
            '‚' => 0x82,
            'ƒ' => 0x83,
            '„' => 0x84,
            '…' => 0x85,
            '†' => 0x86,
            '‡' => 0x87,
            'ˆ' => 0x88,
            '‰' => 0x89,
            'Š' => 0x8a,
            '‹' => 0x8b,
            'Œ' => 0x8c,
            'Ž' => 0x8e,
            '‘' => 0x91,
            '’' => 0x92,
            '“' => 0x93,
            '”' => 0x94,
            '•' => 0x95,
            '–' => 0x96,
            '—' => 0x97,
            '˜' => 0x98,
            '™' => 0x99,
            'š' => 0x9a,
            '›' => 0x9b,
            'œ' => 0x9c,
            'ž' => 0x9e,
            'Ÿ' => 0x9f,
            _ => b'?',
        },
    }
}

/// Helvetica's advance widths by WinAnsi code, in thousandths of an em
/// (from the standard font metrics).
#[rustfmt::skip]
static HELVETICA: [u16; 256] = [
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    278, 278, 355, 556, 556, 889, 667, 191, 333, 333, 389, 584, 278, 333, 278, 278,
    556, 556, 556, 556, 556, 556, 556, 556, 556, 556, 278, 278, 584, 584, 584, 556,
    1015, 667, 667, 722, 722, 667, 611, 778, 722, 278, 500, 667, 556, 833, 722, 778,
    667, 778, 722, 667, 611, 722, 667, 944, 667, 667, 611, 278, 278, 278, 469, 556,
    333, 556, 556, 500, 556, 556, 278, 556, 556, 222, 222, 500, 222, 833, 556, 556,
    556, 556, 333, 500, 278, 556, 500, 722, 500, 500, 500, 334, 260, 334, 584, 0,
    556, 0, 222, 556, 333, 1000, 556, 556, 333, 1000, 667, 333, 1000, 0, 611, 0,
    0, 222, 222, 333, 333, 350, 556, 1000, 333, 1000, 500, 333, 944, 0, 500, 667,
    0, 333, 556, 556, 556, 556, 260, 556, 333, 737, 370, 556, 584, 0, 737, 333,
    400, 584, 333, 333, 333, 556, 537, 278, 333, 333, 365, 556, 834, 834, 834, 611,
    667, 667, 667, 667, 667, 667, 1000, 722, 667, 667, 667, 667, 278, 278, 278, 278,
    722, 722, 778, 778, 778, 778, 778, 584, 778, 722, 722, 722, 722, 667, 667, 611,
    556, 556, 556, 556, 556, 556, 889, 500, 556, 556, 556, 556, 278, 278, 278, 278,
    556, 556, 556, 556, 556, 556, 556, 584, 611, 556, 556, 556, 556, 500, 556, 500,
];

/// The corners of an item's box, from the middle, in its own units:
/// top left, top right, bottom right, bottom left.
const CORNER_SIGNS: [(f64, f64); 4] = [(-1., -1.), (1., -1.), (1., 1.), (-1., 1.)];

impl Item {
    pub fn new(page: usize, kind: Kind, center: (f32, f32), size: f32) -> Item {
        Item {
            page,
            kind,
            center: [center.0, center.1],
            size: size.clamp(MIN_SIZE, MAX_SIZE),
            rotation: 0.,
        }
    }

    /// Its box's width and height in points, before turning.
    pub fn box_size(&self) -> (f32, f32) {
        let (w, h) = self.kind.natural();
        (w * self.size, h * self.size)
    }

    /// From its box (origin top left, y down, points) to the page as shown.
    pub fn to_page(&self) -> Affine {
        let (w, h) = self.box_size();
        Affine::translate((self.center[0] as f64, self.center[1] as f64))
            * Affine::rotate((self.rotation as f64).to_radians())
            * Affine::translate((-w as f64 / 2., -h as f64 / 2.))
    }

    /// The corners on the page: top left, top right, bottom right, bottom
    /// left, as the item is turned.
    pub fn corners(&self) -> [(f32, f32); 4] {
        let (w, h) = self.box_size();
        let t = self.to_page();
        let at = |x: f32, y: f32| {
            let p = t * Point::new(x as f64, y as f64);
            (p.x as f32, p.y as f32)
        };
        [at(0., 0.), at(w, 0.), at(w, h), at(0., h)]
    }

    /// The page area it covers.
    pub fn bounds(&self) -> Rect {
        let (w, h) = self.box_size();
        let r = KRect::new(0., 0., w as f64, h as f64);
        Rect::from_kurbo(self.to_page().transform_rect_bbox(r))
    }

    /// Is `(x, y)` on the page within it, give or take `slack` points?
    pub fn contains(&self, x: f32, y: f32, slack: f32) -> bool {
        let (w, h) = self.box_size();
        let p = self.to_page().inverse() * Point::new(x as f64, y as f64);
        let s = slack as f64;
        p.x >= -s && p.y >= -s && p.x <= w as f64 + s && p.y <= h as f64 + s
    }

    /// A point `out` points above the middle of its top edge, turned with
    /// it: where the handle for turning it goes.
    pub fn turn_handle(&self, out: f32) -> (f32, f32) {
        let (w, _) = self.box_size();
        let p = self.to_page() * Point::new(w as f64 / 2., -out as f64);
        (p.x as f32, p.y as f32)
    }

    /// Resize by dragging `corner` (as in [`Item::corners`]) to `to`, the
    /// opposite corner staying put and the shape kept.
    pub fn drag_corner(&mut self, corner: usize, to: (f32, f32)) {
        let corners = self.corners();
        let fixed = corners[(corner + 2) % 4];
        let (nw, nh) = self.kind.natural();
        let (sx, sy) = CORNER_SIGNS[corner % 4];
        let turn = Affine::rotate((self.rotation as f64).to_radians());
        let d = turn.inverse() * Point::new((to.0 - fixed.0) as f64, (to.1 - fixed.1) as f64);
        let (nw, nh) = (nw as f64, nh as f64);
        // How far along the box's diagonal the pointer is.
        let size = (d.x * sx * nw + d.y * sy * nh) / (nw * nw + nh * nh);
        let size = (size as f32).clamp(MIN_SIZE, MAX_SIZE);
        let half = turn * Point::new(sx * nw * size as f64 / 2., sy * nh * size as f64 / 2.);
        self.size = size;
        self.center = [fixed.0 + half.x as f32, fixed.1 + half.y as f32];
    }

    /// Turn it to face `to` from its middle (straight up is no turn). Near a
    /// quarter turn it snaps to it; with `fine` it snaps every 15 degrees.
    pub fn turn_towards(&mut self, to: (f32, f32), fine: bool) {
        let (dx, dy) = (to.0 - self.center[0], to.1 - self.center[1]);
        if dx.hypot(dy) < 1e-3 {
            return;
        }
        let mut deg = dx.atan2(-dy).to_degrees();
        let step = if fine { 15. } else { 90. };
        let snapped = (deg / step).round() * step;
        if fine || (deg - snapped).abs() < 4. {
            deg = snapped;
        }
        self.rotation = deg.rem_euclid(360.);
    }

    /// Is everything about it something a person could have made? A file
    /// can say anything, and these numbers size drawings.
    fn sane(&self) -> bool {
        let finite = self.center.iter().all(|v| v.is_finite())
            && self.size.is_finite()
            && self.rotation.is_finite();
        let kind = match &self.kind {
            Kind::Text { text } => text.len() <= 10_000 && text.split('\n').count() <= 500,
            Kind::Tick | Kind::Cross => true,
            Kind::Signature { strokes } => {
                strokes.len() <= 2_000
                    && strokes.iter().map(Vec::len).sum::<usize>() <= 200_000
                    && strokes.iter().flatten().all(|p| {
                        p.iter()
                            .all(|v| v.is_finite() && (-1.0..=1000.).contains(v))
                    })
            }
        };
        finite && kind && (MIN_SIZE..=MAX_SIZE).contains(&self.size)
    }

    /// Its drawing: a form `width` by `height` points, y up, as PDF draws.
    /// Returns the size, the resources it needs and the content.
    pub(super) fn appearance(&self) -> (f32, f32, &'static str, Vec<u8>) {
        let (w, h) = self.box_size();
        let s = self.size;
        let mut out = String::new();
        match &self.kind {
            Kind::Text { text } => {
                out.push_str(&format!("BT /Helv {} Tf 0 g\n", num(s as f64)));
                for (i, line) in text.split('\n').enumerate() {
                    let base = h - (i as f32 * LINE + BASELINE) * s;
                    let bytes: Vec<u8> = line.chars().map(win_ansi).collect();
                    out.push_str(&format!(
                        "1 0 0 1 {} {} Tm {} Tj\n",
                        num((TEXT_PAD * s) as f64),
                        num(base as f64),
                        write::hex_string(&bytes)
                    ));
                }
                out.push_str("ET");
                return (w, h, FONT_RESOURCES, out.into_bytes());
            }
            Kind::Tick | Kind::Cross | Kind::Signature { .. } => {}
        }
        let (strokes, width, [r, g, b]) = self.kind.strokes();
        out.push_str(&format!(
            "{} {} {} RG {} w 1 J 1 j\n",
            num(r as f64),
            num(g as f64),
            num(b as f64),
            num((width * s) as f64)
        ));
        let at = |p: [f32; 2]| (p[0] * s, h - p[1] * s);
        for stroke in &strokes {
            let Some(&first) = stroke.first() else {
                continue;
            };
            let p0 = at(first);
            out.push_str(&format!("{} {} m\n", num(p0.0 as f64), num(p0.1 as f64)));
            if stroke.len() == 1 {
                // A dot: round caps draw a zero-length line as one.
                out.push_str(&format!("{} {} l\n", num(p0.0 as f64), num(p0.1 as f64)));
            }
            let points: Vec<(f32, f32)> = stroke.iter().map(|&p| at(p)).collect();
            if matches!(self.kind, Kind::Signature { .. }) {
                smooth(points, &mut out);
            } else {
                for p in points.iter().skip(1) {
                    out.push_str(&format!("{} {} l\n", num(p.0 as f64), num(p.1 as f64)));
                }
            }
            out.push_str("S\n");
        }
        (w, h, "<< >>", out.into_bytes())
    }

    /// Its form's matrix and its rectangle on the page, in the page's own
    /// space (y up, unrotated), given `shown`: the page's own space to the
    /// page as shown.
    fn placement(&self, shown: Affine) -> (Affine, KRect) {
        let (w, h) = self.box_size();
        // The form is y up; the item's box is y down.
        let flip = Affine::new([1., 0., 0., -1., 0., h as f64]);
        let m = shown.inverse() * self.to_page() * flip;
        let rect = m.transform_rect_bbox(KRect::new(0., 0., w as f64, h as f64));
        (m, rect)
    }

    /// Draw it alone at `scale` pixels per point, turned as it is, on
    /// nothing: straight (not premultiplied) RGBA. The picture covers
    /// [`Item::bounds`].
    pub fn preview(&self, scale: f32) -> Option<Bitmap> {
        let b = self.bounds();
        let (bw, bh) = (b.width().max(1.) as f64, b.height().max(1.) as f64);
        // The page as shown is y down; the preview page is y up.
        let shown = Affine::new([1., 0., 0., -1., b.x0 as f64, b.y1 as f64]);
        let (m, _) = self.placement(shown);
        let (_, _, resources, content) = self.appearance();
        let mut page = format!("q {} cm\n", matrix(m)).into_bytes();
        page.extend_from_slice(&content);
        page.extend_from_slice(b"\nQ");
        let pdf = write::one_page(bw, bh, resources, &page);
        let doc = Document::open(Arc::new(pdf), "").ok()?;
        let mut bitmap = doc.draw(0, scale, TRANSPARENT)?;
        for px in bitmap.rgba.as_chunks_mut::<4>().0 {
            let a = px[3] as u32;
            if a > 0 && a < 255 {
                for c in &mut px[..3] {
                    *c = ((*c as u32 * 255 + a / 2) / a).min(255) as u8;
                }
            }
        }
        Some(bitmap)
    }
}

pub(super) const FONT_RESOURCES: &str = "<< /Font << /Helv << /Type /Font /Subtype /Type1 \
     /BaseFont /Helvetica /Encoding /WinAnsiEncoding >> >> >>";

/// A polyline as a smooth curve through the middles of its segments, which
/// takes the corners off a stroke drawn with a mouse.
fn smooth(points: Vec<(f32, f32)>, out: &mut String) {
    let n = points.len();
    if n < 3 {
        for p in points.iter().skip(1) {
            out.push_str(&format!("{} {} l\n", num(p.0 as f64), num(p.1 as f64)));
        }
        return;
    }
    let mid = |a: (f32, f32), b: (f32, f32)| ((a.0 + b.0) / 2., (a.1 + b.1) / 2.);
    let mut from = points[0];
    for i in 1..n - 1 {
        let ctrl = points[i];
        let to = mid(points[i], points[i + 1]);
        // The quadratic through `ctrl`, as the cubic PDF has.
        let c1 = (
            from.0 + (ctrl.0 - from.0) * 2. / 3.,
            from.1 + (ctrl.1 - from.1) * 2. / 3.,
        );
        let c2 = (
            to.0 + (ctrl.0 - to.0) * 2. / 3.,
            to.1 + (ctrl.1 - to.1) * 2. / 3.,
        );
        out.push_str(&format!(
            "{} {} {} {} {} {} c\n",
            num(c1.0 as f64),
            num(c1.1 as f64),
            num(c2.0 as f64),
            num(c2.1 as f64),
            num(to.0 as f64),
            num(to.1 as f64)
        ));
        from = to;
    }
    let last = points[n - 1];
    out.push_str(&format!(
        "{} {} l\n",
        num(last.0 as f64),
        num(last.1 as f64)
    ));
}

fn matrix(m: Affine) -> String {
    m.as_coeffs()
        .iter()
        .map(|&v| num(v))
        .collect::<Vec<_>>()
        .join(" ")
}

fn rect_array(r: KRect) -> String {
    format!("[{} {} {} {}]", num(r.x0), num(r.y0), num(r.x1), num(r.y1))
}

/// Why a PDF couldn't be saved with its items.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SaveError {
    /// It's encrypted: what's added would have to be encrypted too.
    Encrypted,
    /// Its end isn't where it says, so an update can't be built on it.
    Damaged,
}

impl std::fmt::Display for SaveError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            SaveError::Encrypted => "encrypted PDFs can't be annotated",
            SaveError::Damaged => "the PDF is damaged, so it can't be added to",
        })
    }
}

impl std::error::Error for SaveError {}

impl Document {
    /// The items mdedit placed in this document, to edit again.
    pub fn items(&self) -> Vec<Item> {
        let mut out = Vec::new();
        for (index, page) in self.pdf.pages().iter().enumerate() {
            let Some(annots) = page.raw().get::<Array<'_>>(b"Annots") else {
                continue;
            };
            for annot in annots.iter::<Dict<'_>>() {
                let Some(desc) = annot.get::<hayro::hayro_syntax::object::String<'_>>(KEY) else {
                    continue;
                };
                if let Ok(mut item) = serde_json::from_slice::<Item>(desc.as_bytes())
                    && item.sane()
                {
                    item.page = index;
                    out.push(item);
                }
            }
        }
        out
    }

    /// Is this annotation (raw, as in an `/Annots` array) one of mdedit's?
    fn is_ours(&self, raw: &[u8]) -> bool {
        if let Some((n, g)) = write::parse_ref(raw) {
            return self
                .pdf
                .xref()
                .get::<Dict<'_>>(ObjectIdentifier::new(n, g))
                .is_some_and(|d| d.contains_key(KEY));
        }
        write::dict_entries(raw).is_some_and(|e| e.iter().any(|(k, _)| *k == KEY))
    }
}

/// A document opened for adding to: what to draw (without mdedit's items,
/// which are drawn separately while they can be moved), the items, and
/// whether changes can be saved.
pub struct Editable {
    pub doc: Document,
    pub items: Vec<Item>,
    pub saveable: Result<(), SaveError>,
    /// Its signatures, checked, and what its certification permits.
    pub signatures: Vec<super::Signature>,
    pub certified: Option<u8>,
}

/// Can items be saved into `original`?
pub fn check(original: &[u8]) -> Result<(), SaveError> {
    match write::read_tail(original) {
        None => Err(SaveError::Damaged),
        Some(t) if t.encrypted => Err(SaveError::Encrypted),
        Some(_) => Ok(()),
    }
}

impl Document {
    /// Open `bytes` to view and add to. Items in a file that can't be
    /// saved into stay part of the page: they can't be changed anyway.
    /// Signatures are checked against the file as it is.
    pub fn open_editable(
        bytes: Arc<Vec<u8>>,
        password: &str,
    ) -> Result<Editable, super::OpenError> {
        let doc = Document::open(bytes.clone(), password)?;
        let signatures = doc.signatures(&bytes);
        let certified = super::signature::certification(&signatures);
        let saveable = check(&bytes);
        let items = if saveable.is_ok() {
            doc.items()
        } else {
            Vec::new()
        };
        let (doc, items, saveable) = if items.is_empty() {
            (doc, items, saveable)
        } else {
            match save(&bytes, &[]).map(|b| Document::open(Arc::new(b), "")) {
                Ok(Ok(bare)) => (bare, items, saveable),
                _ => (doc, Vec::new(), Err(SaveError::Damaged)),
            }
        };
        Ok(Editable {
            doc,
            items,
            saveable,
            signatures,
            certified,
        })
    }
}

/// `original` with exactly `items` on its pages: whatever mdedit added
/// before is replaced, everything else is kept, and the change is appended
/// so the original bytes are untouched.
pub fn save(original: &Arc<Vec<u8>>, items: &[Item]) -> Result<Vec<u8>, SaveError> {
    update(original, items, false)
}

/// `original` with `items` made part of its pages' own drawing: no longer
/// annotations, so no program can move, change or remove them, though the
/// earlier version stays in the file (an update is only ever appended).
/// mdedit's earlier items not in `items` are taken off.
pub fn flatten(original: &Arc<Vec<u8>>, items: &[Item]) -> Result<Vec<u8>, SaveError> {
    update(original, items, true)
}

fn update(original: &Arc<Vec<u8>>, items: &[Item], flat: bool) -> Result<Vec<u8>, SaveError> {
    let tail = write::read_tail(original).ok_or(SaveError::Damaged)?;
    if tail.encrypted {
        return Err(SaveError::Encrypted);
    }
    let doc = Document::open(original.clone(), "").map_err(|_| SaveError::Damaged)?;
    let mut next = tail.size;
    let mut objects = Vec::new();
    for (index, page) in doc.pdf.pages().iter().enumerate() {
        let raw = page.raw();
        let annots_raw = raw
            .get::<Array<'_>>(b"Annots")
            .map(|a| wrap(a.data(), b"[", b"]"));
        let annots: Vec<Vec<u8>> = annots_raw
            .as_deref()
            .and_then(write::array_items)
            .unwrap_or_default()
            .into_iter()
            .map(<[u8]>::to_vec)
            .collect();
        let ours = annots.iter().filter(|a| doc.is_ours(a)).count();
        let mine: Vec<&Item> = items.iter().filter(|i| i.page == index).collect();
        if ours == 0 && mine.is_empty() {
            continue;
        }
        let id = raw.obj_id().ok_or(SaveError::Damaged)?;
        let page_ref = format!("{} {} R", id.obj_number, id.gen_number);
        let shown = page.initial_transform(true).to_kurbo();
        let mut list: Vec<String> = annots
            .iter()
            .filter(|a| !doc.is_ours(a))
            .map(|a| String::from_utf8_lossy(a).into_owned())
            .collect();
        let mut forms = Vec::new();
        for (i, item) in mine.iter().enumerate() {
            let form = next;
            let annot = next + 1;
            next += if flat { 1 } else { 2 };
            let (m, rect) = item.placement(shown);
            let (w, h, resources, content) = item.appearance();
            objects.push(Obj {
                num: form,
                generation: 0,
                body: write::stream(
                    &format!(
                        "/Type /XObject /Subtype /Form /BBox [0 0 {} {}] /Matrix [{}] /Resources {resources}",
                        num(w as f64),
                        num(h as f64),
                        matrix(m)
                    ),
                    &content,
                ),
            });
            if flat {
                forms.push(form);
                continue;
            }
            objects.push(Obj {
                num: annot,
                generation: 0,
                body: annotation(item, &page_ref, rect, m, form, index, i).into_bytes(),
            });
            list.push(format!("{annot} 0 R"));
        }
        // The page again, with its new list of annotations, and when
        // flattening, its drawing and resources.
        let page_data = wrap(raw.data(), b"<<", b">>");
        let all = write::dict_entries(&page_data).ok_or(SaveError::Damaged)?;
        let mut replaced: Vec<&[u8]> = vec![b"Annots"];
        let mut extra = String::new();
        if !forms.is_empty() {
            replaced.extend([&b"Contents"[..], b"Resources"]);
            // The page's drawing between q and Q, so whatever state it
            // leaves behind is undone before the items are drawn.
            let (pre, post) = (next, next + 1);
            next += 2;
            objects.push(Obj {
                num: pre,
                generation: 0,
                body: write::stream("", b"q"),
            });
            let mut draw = String::from("Q\n");
            for f in &forms {
                draw.push_str(&format!("/MdeditFlat{f} Do\n"));
            }
            objects.push(Obj {
                num: post,
                generation: 0,
                body: write::stream("", draw.as_bytes()),
            });
            let old = all
                .iter()
                .find(|(k, _)| *k == b"Contents")
                .map(|(_, v)| doc.contents(v))
                .unwrap_or_default();
            extra.push_str(&format!(
                "/Contents [{pre} 0 R {} {post} 0 R]\n/Resources {}\n",
                old.join(" "),
                doc.resources_with(raw, &forms)
            ));
        }
        let entries = all
            .into_iter()
            .filter(|(k, _)| !replaced.contains(k))
            .map(|(k, v)| {
                let mut e = b"/".to_vec();
                e.extend_from_slice(k);
                e.push(b' ');
                e.extend_from_slice(v);
                e
            })
            .collect::<Vec<_>>();
        let mut body = b"<< ".to_vec();
        for e in entries {
            body.extend_from_slice(&e);
            body.push(b'\n');
        }
        body.extend_from_slice(extra.as_bytes());
        body.extend_from_slice(format!("/Annots [{}] >>", list.join(" ")).as_bytes());
        objects.push(Obj {
            num: id.obj_number,
            generation: id.gen_number,
            body,
        });
    }
    if objects.is_empty() {
        return Ok(original.to_vec());
    }
    Ok(write::append(original, &tail, objects, next))
}

impl Document {
    /// A page's `/Contents` (raw) as a list of streams.
    fn contents(&self, raw: &[u8]) -> Vec<String> {
        let text = |v: &[u8]| String::from_utf8_lossy(v).into_owned();
        if let Some((n, g)) = write::parse_ref(raw) {
            // A reference to one stream, or to an array of them.
            if let Some(a) = self
                .pdf
                .xref()
                .get::<Array<'_>>(ObjectIdentifier::new(n, g))
            {
                let data = wrap(a.data(), b"[", b"]");
                return write::array_items(&data)
                    .unwrap_or_default()
                    .into_iter()
                    .map(text)
                    .collect();
            }
            return vec![text(raw)];
        }
        write::array_items(raw)
            .unwrap_or_default()
            .into_iter()
            .map(text)
            .collect()
    }

    /// A page's resources, inherited or its own, written out whole with
    /// the forms `forms` added as `/MdeditFlat<n>` XObjects.
    fn resources_with(&self, page: &Dict<'_>, forms: &[u32]) -> String {
        let mut node = page.clone();
        let mut found = None;
        for _ in 0..32 {
            if let Some(r) = node.get::<Dict<'_>>(b"Resources") {
                found = Some(r);
                break;
            }
            match node.get::<Dict<'_>>(b"Parent") {
                Some(p) => node = p,
                None => break,
            }
        }
        let data = found.map(|r| wrap(r.data(), b"<<", b">>"));
        let entries = data
            .as_deref()
            .and_then(write::dict_entries)
            .unwrap_or_default();
        let mut out = String::from("<<");
        let mut xobjects = String::new();
        for (k, v) in entries {
            if k == b"XObject" {
                let inner = match write::parse_ref(v) {
                    Some((n, g)) => self
                        .pdf
                        .xref()
                        .get::<Dict<'_>>(ObjectIdentifier::new(n, g))
                        .map(|d| wrap(d.data(), b"<<", b">>"))
                        .unwrap_or_else(|| b"<< >>".to_vec()),
                    None => v.to_vec(),
                };
                for (xk, xv) in write::dict_entries(&inner).unwrap_or_default() {
                    xobjects.push_str(&format!(
                        " /{} {}",
                        String::from_utf8_lossy(xk),
                        String::from_utf8_lossy(xv)
                    ));
                }
                continue;
            }
            out.push_str(&format!(
                " /{} {}",
                String::from_utf8_lossy(k),
                String::from_utf8_lossy(v)
            ));
        }
        for f in forms {
            xobjects.push_str(&format!(" /MdeditFlat{f} {f} 0 R"));
        }
        out.push_str(&format!(" /XObject <<{xobjects} >> >>"));
        out
    }
}

/// `data` with `open` and `close` around it, if it hasn't them already.
fn wrap(data: &[u8], open: &[u8], close: &[u8]) -> Vec<u8> {
    let trimmed = data.trim_ascii();
    if trimmed.starts_with(open) {
        return trimmed.to_vec();
    }
    [open, trimmed, close].concat()
}

/// An item's annotation dictionary.
fn annotation(
    item: &Item,
    page: &str,
    rect: KRect,
    m: Affine,
    form: u32,
    page_index: usize,
    i: usize,
) -> String {
    let desc = serde_json::to_vec(item).unwrap_or_default();
    let common = format!(
        "/Type /Annot /Rect {} /P {page} /F 4 /NM {} /AP << /N {form} 0 R >> /{} {}",
        rect_array(rect),
        write::text_string(&format!("mdedit-{page_index}-{i}")),
        String::from_utf8_lossy(KEY),
        write::hex_string(&desc)
    );
    match &item.kind {
        Kind::Text { text } => format!(
            "<< /Subtype /FreeText {common} /Contents {} /DA (/Helv {} Tf 0 g) >>",
            write::text_string(text),
            num(item.size as f64)
        ),
        kind => {
            let (strokes, width, [r, g, b]) = kind.strokes();
            let s = item.size as f64;
            let (_, h) = item.box_size();
            let flip = Affine::new([1., 0., 0., -1., 0., h as f64]);
            // The strokes in the page's own space, which is what /InkList
            // holds; the drawing itself is the appearance.
            let to_user = m * flip.inverse();
            let ink: Vec<String> = strokes
                .iter()
                .map(|stroke| {
                    let pts: Vec<String> = stroke
                        .iter()
                        .map(|p| {
                            let q = to_user * Point::new(p[0] as f64 * s, p[1] as f64 * s);
                            format!("{} {}", num(q.x), num(q.y))
                        })
                        .collect();
                    format!("[{}]", pts.join(" "))
                })
                .collect();
            let what = match kind {
                Kind::Tick => "Tick",
                Kind::Cross => "Cross",
                _ => "Signature",
            };
            format!(
                "<< /Subtype /Ink {common} /Contents {} /InkList [{}] /C [{} {} {}] /BS << /W {} >> >>",
                write::text_string(what),
                ink.join(" "),
                num(r as f64),
                num(g as f64),
                num(b as f64),
                num(width as f64 * s * scale_of(m))
            )
        }
    }
}

/// How much `m` scales lengths (its turn left out).
fn scale_of(m: Affine) -> f64 {
    let c = m.as_coeffs();
    Vec2::new(c[0], c[1]).hypot()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Arc<Vec<u8>> {
        Arc::new(write::one_page(
            200.,
            100.,
            "<< >>",
            b"0 0 1 rg 10 10 20 20 re f",
        ))
    }

    fn close(a: (f32, f32), b: (f32, f32)) -> bool {
        (a.0 - b.0).abs() < 0.01 && (a.1 - b.1).abs() < 0.01
    }

    #[test]
    fn corners_turn_with_the_item() {
        let mut item = Item::new(0, Kind::Tick, (50., 50.), 20.);
        assert_eq!(item.corners()[0], (40., 40.));
        item.rotation = 90.;
        // A quarter turn clockwise: the top left corner goes to the top
        // right.
        assert!(close(item.corners()[0], (60., 40.)));
        assert!(item.contains(50., 50., 0.));
        assert!(!item.contains(75., 50., 2.));
    }

    #[test]
    fn dragging_a_corner_keeps_the_opposite_one() {
        let mut item = Item::new(0, Kind::Tick, (50., 50.), 20.);
        item.rotation = 30.;
        let fixed = item.corners()[0];
        let far = item.corners()[2];
        // Out along the diagonal to twice the size.
        let to = (
            fixed.0 + (far.0 - fixed.0) * 2.,
            fixed.1 + (far.1 - fixed.1) * 2.,
        );
        item.drag_corner(2, to);
        assert!((item.size - 40.).abs() < 0.01);
        assert!(close(item.corners()[0], fixed));
        assert!(close(item.corners()[2], to));
        // Not past the smallest.
        item.drag_corner(2, fixed);
        assert_eq!(item.size, MIN_SIZE);
        assert!(close(item.corners()[0], fixed));
    }

    #[test]
    fn turning_snaps() {
        let mut item = Item::new(0, Kind::Cross, (0., 0.), 20.);
        item.turn_towards((10., -0.5), false);
        assert_eq!(item.rotation, 90.);
        item.turn_towards((10., -10.), false);
        assert!((item.rotation - 45.).abs() < 0.01);
        item.turn_towards((10., -9.), true);
        assert_eq!(item.rotation, 45.);
        item.turn_towards((-0.5, -10.), false);
        assert_eq!(item.rotation, 0.);
    }

    #[test]
    fn text_is_as_wide_as_helvetica() {
        // "Hi": H 722 + i 222.
        assert!((text_width("Hi") - 0.944).abs() < 1e-4);
        let (w, h) = Kind::Text {
            text: "Hi\nthere".into(),
        }
        .natural();
        assert!(w > text_width("there") && h == 2. * LINE);
        assert_eq!(win_ansi('é'), 0xe9);
        assert_eq!(win_ansi('—'), 0x97);
        assert_eq!(win_ansi('漢'), b'?');
    }

    #[test]
    fn a_signature_fits_its_box() {
        let kind = Kind::signature(&[vec![(100., 50.), (300., 150.)], vec![(200., 100.)]]).unwrap();
        let Kind::Signature { strokes } = &kind else {
            panic!()
        };
        assert_eq!(strokes[0][0], [SIGN_MARGIN, SIGN_MARGIN]);
        assert!((strokes[0][1][1] - (1. - SIGN_MARGIN)).abs() < 1e-5);
        assert!(
            (kind.natural().0 - (2. * (1. - 2. * SIGN_MARGIN) + 2. * SIGN_MARGIN)).abs() < 1e-5
        );
        assert!(Kind::signature(&[vec![]]).is_none());
    }

    #[test]
    fn a_preview_draws_the_item_turned() {
        let mut item = Item::new(0, Kind::Text { text: "Mm".into() }, (50., 50.), 30.);
        let flat = item.preview(1.).unwrap();
        assert!(flat.width > flat.height);
        item.rotation = 90.;
        let turned = item.preview(1.).unwrap();
        assert!(turned.height > turned.width);
        // Something is drawn, in black, and the rest is clear.
        let alpha: Vec<u8> = turned.rgba.iter().skip(3).step_by(4).copied().collect();
        assert!(alpha.contains(&255) && alpha.contains(&0));
        let opaque = turned
            .rgba
            .as_chunks::<4>()
            .0
            .iter()
            .find(|p| p[3] == 255)
            .unwrap();
        assert_eq!(&opaque[..3], &[0, 0, 0]);
    }

    #[test]
    fn every_kind_has_a_preview() {
        let sig =
            Kind::signature(&[vec![(40., 120.), (120., 40.), (200., 130.), (300., 60.)]]).unwrap();
        for kind in [
            Kind::Tick,
            Kind::Cross,
            sig,
            Kind::Text { text: "x".into() },
        ] {
            let item = Item::new(0, kind.clone(), (300., 650.), 40.);
            let p = item.preview(2.5).unwrap_or_else(|| panic!("{kind:?}"));
            assert!(
                p.rgba.iter().skip(3).step_by(4).any(|&a| a > 0),
                "{kind:?} draws"
            );
        }
    }

    #[test]
    fn saved_items_come_back_and_draw_on_the_page() {
        let original = sample();
        let mut text = Item::new(
            0,
            Kind::Text {
                text: "Signed".into(),
            },
            (100., 50.),
            14.,
        );
        text.rotation = 15.;
        let tick = Item::new(0, Kind::Tick, (170., 30.), 20.);
        let saved = save(&original, &[text.clone(), tick.clone()]).unwrap();
        assert!(saved.starts_with(&original));
        let doc = Document::open(Arc::new(saved.clone()), "").unwrap();
        assert_eq!(doc.items(), [text.clone(), tick.clone()]);
        // Drawn: the tick's middle is black on the page.
        let page = doc.render(0, 1.).unwrap();
        let at = |x: u32, y: u32| {
            let i = ((y * page.width + x) * 4) as usize;
            page.rgba[i..i + 3].to_vec()
        };
        assert_eq!(at(168, 36), [0, 0, 0]);
        assert_eq!(at(170, 38), [255, 255, 255]);
        // Saved again with one fewer: replaced, not added to.
        let again = save(&Arc::new(saved), std::slice::from_ref(&tick)).unwrap();
        let doc = Document::open(Arc::new(again.clone()), "").unwrap();
        assert_eq!(doc.items(), std::slice::from_ref(&tick));
        // And taken off for drawing under the items.
        let opened = Document::open_editable(Arc::new(again), "").unwrap();
        assert_eq!(opened.items, [tick]);
        assert!(opened.saveable.is_ok());
        assert!(opened.doc.items().is_empty());
        assert_eq!(
            opened.doc.render(0, 1.).unwrap().rgba[..],
            original_render(&original)[..]
        );
    }

    fn original_render(bytes: &Arc<Vec<u8>>) -> Vec<u8> {
        Document::open(bytes.clone(), "")
            .unwrap()
            .render(0, 1.)
            .unwrap()
            .rgba
    }

    #[test]
    fn flattened_items_become_part_of_the_page() {
        let original = sample();
        let tick = Item::new(0, Kind::Tick, (170., 30.), 20.);
        let text = Item::new(
            0,
            Kind::Text {
                text: "Paid".into(),
            },
            (100., 60.),
            14.,
        );
        // Saved as items first, then flattened: no items left, but drawn.
        let saved = Arc::new(save(&original, std::slice::from_ref(&tick)).unwrap());
        let flat = flatten(&saved, &[tick.clone(), text]).unwrap();
        assert!(flat.starts_with(&saved));
        let doc = Document::open(Arc::new(flat.clone()), "").unwrap();
        assert!(doc.items().is_empty());
        let annots = doc.pdf.pages()[0].raw().get::<Array<'_>>(b"Annots");
        assert_eq!(annots.map(|a| a.iter::<Dict<'_>>().count()), Some(0));
        let page = doc.render(0, 1.).unwrap();
        let at = |x: u32, y: u32| {
            let i = ((y * page.width + x) * 4) as usize;
            page.rgba[i..i + 3].to_vec()
        };
        assert_eq!(at(168, 36), [0, 0, 0], "the tick is drawn");
        // The page's own drawing is still there: the blue square (10..30
        // up from the bottom of a 100 high page).
        assert_eq!(at(20, 80), [0, 0, 255]);
        // And the text is the page's text now, to find and copy.
        let words = doc.text(0);
        assert!(words.text_of(0..words.glyphs.len()).contains("Paid"));
        // Opened to edit, there is nothing to edit.
        let opened = Document::open_editable(Arc::new(flat), "").unwrap();
        assert!(opened.items.is_empty() && opened.saveable.is_ok());
    }

    #[test]
    fn flattening_keeps_inherited_resources_and_content_arrays() {
        // Resources on the page tree rather than the page, an XObject of
        // its own by reference, and contents as a referenced array.
        let mut pdf = write::one_page(200., 100., "<< >>", b"");
        let tail = write::read_tail(&pdf).unwrap();
        let objs = vec![
            Obj {
                num: 2,
                generation: 0,
                body: b"<< /Type /Pages /Kids [3 0 R] /Count 1 /Resources << /XObject 7 0 R >> >>"
                    .to_vec(),
            },
            Obj {
                num: 3,
                generation: 0,
                body: b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 100] /Contents 8 0 R >>"
                    .to_vec(),
            },
            Obj {
                num: 5,
                generation: 0,
                body: write::stream(
                    "/Type /XObject /Subtype /Form /BBox [0 0 10 10]",
                    b"1 0 0 rg 0 0 10 10 re f",
                ),
            },
            Obj {
                num: 6,
                generation: 0,
                body: write::stream("", b"q 4 0 0 4 100 40 cm /Box Do Q"),
            },
            Obj {
                num: 7,
                generation: 0,
                body: b"<< /Box 5 0 R >>".to_vec(),
            },
            Obj {
                num: 8,
                generation: 0,
                body: b"[6 0 R]".to_vec(),
            },
        ];
        pdf = write::append(&pdf, &tail, objs, 9);
        let original = Arc::new(pdf);
        let before = Document::open(original.clone(), "")
            .unwrap()
            .render(0, 1.)
            .unwrap();
        let red = |b: &Bitmap| {
            let i = ((50 * b.width + 120) * 4) as usize;
            b.rgba[i..i + 3].to_vec()
        };
        assert_eq!(red(&before), [255, 0, 0]);
        let tick = Item::new(0, Kind::Tick, (30., 30.), 20.);
        let flat = flatten(&original, &[tick]).unwrap();
        let after = Document::open(Arc::new(flat), "")
            .unwrap()
            .render(0, 1.)
            .unwrap();
        assert_eq!(red(&after), [255, 0, 0], "the page's own form still draws");
        let i = ((36 * after.width + 28) * 4) as usize;
        assert_eq!(after.rgba[i..i + 3], [0, 0, 0], "and so does the tick");
    }

    #[test]
    fn other_annotations_are_kept() {
        // A page with someone else's note on it, by reference and inline.
        let mut pdf = write::one_page(200., 100., "<< >>", b"");
        let tail = write::read_tail(&pdf).unwrap();
        let note = Obj {
            num: 5,
            generation: 0,
            body: b"<< /Type /Annot /Subtype /Text /Rect [0 0 10 10] /Contents (theirs) >>"
                .to_vec(),
        };
        let page = Obj {
            num: 3,
            generation: 0,
            body: b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 100] \
                    /Annots [5 0 R << /Type /Annot /Subtype /Square /Rect [1 1 2 2] >>] >>"
                .to_vec(),
        };
        pdf = write::append(&pdf, &tail, vec![note, page], 6);
        let original = Arc::new(pdf);
        let item = Item::new(0, Kind::Cross, (100., 50.), 20.);
        let saved = save(&original, std::slice::from_ref(&item)).unwrap();
        let saved = save(&Arc::new(saved), std::slice::from_ref(&item)).unwrap();
        let doc = Document::open(Arc::new(saved), "").unwrap();
        let page = &doc.pdf.pages()[0];
        let annots = page.raw().get::<Array<'_>>(b"Annots").unwrap();
        let kinds: Vec<String> = annots
            .iter::<Dict<'_>>()
            .map(|d| {
                d.get::<hayro::hayro_syntax::object::Name<'_>>(b"Subtype")
                    .unwrap()
                    .as_str()
                    .to_string()
            })
            .collect();
        assert_eq!(kinds, ["Text", "Square", "Ink"]);
        assert_eq!(doc.items(), [item]);
    }

    #[test]
    fn an_xref_stream_file_takes_an_update() {
        let mut w = pdf_writer::Pdf::new();
        let (cat, pages, page) = (
            pdf_writer::Ref::new(1),
            pdf_writer::Ref::new(2),
            pdf_writer::Ref::new(3),
        );
        w.catalog(cat).pages(pages);
        w.pages(pages).kids([page]).count(1);
        w.page(page)
            .parent(pages)
            .media_box(pdf_writer::Rect::new(0., 0., 100., 100.));
        let bytes = w.finish();
        // pdf-writer writes a table; turn it into a stream-style tail by
        // hand to check the other path.
        let tail = write::read_tail(&bytes).unwrap();
        assert!(!tail.stream);
        let tail = write::Tail {
            stream: true,
            ..tail
        };
        let updated = write::append(
            &bytes,
            &tail,
            vec![Obj {
                num: 3,
                generation: 0,
                body: b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 50 70] >>".to_vec(),
            }],
            tail.size,
        );
        let doc = Document::open(Arc::new(updated.clone()), "").unwrap();
        assert_eq!(doc.page_size(0), (50., 70.));
        let again = write::read_tail(&updated).unwrap();
        assert!(again.stream);
        assert_eq!(again.size, tail.size + 1);
    }

    #[test]
    fn a_file_says_nothing_absurd() {
        let mut item = Item::new(0, Kind::Tick, (0., 0.), 10.);
        assert!(item.sane());
        item.size = f32::NAN;
        assert!(!item.sane());
        item.size = 1e9;
        assert!(!item.sane());
    }

    #[test]
    fn encrypted_files_are_refused() {
        let pdf = write::one_page(10., 10., "<< >>", b"");
        let text =
            String::from_utf8_lossy(&pdf).replace("/Root 1 0 R", "/Root 1 0 R /Encrypt 9 0 R");
        assert_eq!(
            save(&Arc::new(text.into_bytes()), &[]),
            Err(SaveError::Encrypted)
        );
    }
}
