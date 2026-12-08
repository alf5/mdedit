//! The PDF viewer: every page in one scrolling column, drawn as it comes
//! into view.
//!
//! Pages are laid out here, not by GPUI: each page's place follows from the
//! zoom and the page sizes alone, so the column can be thousands of pages
//! long while only the few near the viewport exist as elements, and a mouse
//! position maps to a point on a page with plain arithmetic. Drawing a page
//! and reading its text happen on background threads; until a page is drawn
//! it shows white, and while a new zoom is being drawn the old picture is
//! stretched to fit.
//!
//! Text can be selected (drag, double-click a word, triple-click a line,
//! Shift+click to extend), copied and searched; links open in the browser
//! or jump to their page. Text, ticks, crosses and signatures can be added
//! on top and saved into the file (see `annotate`).

use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::sync::Arc;

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::scroll::{ScrollableElement as _, ScrollbarAxis};
use gpui_kit::component::{ActiveTheme, IconName, Sizable as _};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use mdedit_core::pdf::{self, Document, Link, LinkTarget, OpenError, PageText};

use crate::actions::{
    Cancel, CloseFind, Copy, DocEnd, DocStart, Find, FindNext, FindPrevious, MoveDown, MoveUp,
    PageDown, PageUp, PdfFitWidth, PdfZoomIn, PdfZoomOut, SelectAll,
};
use crate::theme::UI_FONT;

mod annotate;
mod digital;
mod signed;
#[cfg(test)]
pub use annotate::Tool;
pub use signed::SignatureList;

/// Space around the column and between pages, in pixels.
const MARGIN: f32 = 16.;
const GAP: f32 = 12.;
/// Pixels per point at 100%: a point is 1/72 inch and a pixel 1/96.
const PX_PER_PT: f32 = 96. / 72.;
const MIN_ZOOM: f32 = 0.1;
const MAX_ZOOM: f32 = 8.;
/// What the zoom buttons step through.
const ZOOM_STEPS: &[f32] = &[
    0.25, 0.33, 0.5, 0.67, 0.75, 0.8, 0.9, 1.0, 1.1, 1.25, 1.5, 1.75, 2.0, 2.5, 3.0, 4.0, 5.0, 6.0,
    8.0,
];
/// Pages drawn at once; more would only slow the ones on screen.
const MAX_DRAWING: usize = 3;
/// How far a keyboard scroll moves.
const LINE_STEP: f32 = 48.;

pub enum PdfEvent {
    /// Loaded, reloaded, failed or added to: the status bar's facts or the
    /// tab's modified mark changed.
    Changed,
    /// The signature details were asked for.
    ShowSignatures,
    /// Signing is ready: save (to a new file, with `save_as`) to sign.
    Sign { save_as: bool },
    /// The Digital IDs in the settings were asked for.
    ManageIds,
    /// The read-only view's button was pressed (see `PdfView::read_only`).
    Convert,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Zoom {
    /// As wide as the viewport allows.
    FitWidth,
    /// A fixed zoom, 1.0 being the page's real size.
    Fixed(f32),
}

enum Load {
    Opening,
    Ready(Arc<Document>),
    Password { wrong: bool },
    Failed(String),
}

/// A place in the text: a page and a glyph position on it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Pos {
    pub page: usize,
    pub index: usize,
}

/// Selected text, from where the press started to where the pointer is.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Selection {
    pub anchor: Pos,
    pub head: Pos,
}

impl Selection {
    fn ordered(&self) -> (Pos, Pos) {
        if self.anchor <= self.head {
            (self.anchor, self.head)
        } else {
            (self.head, self.anchor)
        }
    }

    pub fn is_empty(&self) -> bool {
        self.anchor == self.head
    }

    /// What of page `page`, which has `len` glyphs, is selected.
    fn on_page(&self, page: usize, len: usize) -> Option<Range<usize>> {
        let (a, b) = self.ordered();
        if page < a.page || page > b.page {
            return None;
        }
        let from = if page == a.page { a.index.min(len) } else { 0 };
        let to = if page == b.page {
            b.index.min(len)
        } else {
            len
        };
        (from < to).then_some(from..to)
    }
}

/// A page drawn at some width.
struct Drawn {
    image: Arc<RenderImage>,
    width: u32,
}

/// Searching: the query, what it matched so far, and which match is shown.
struct FindState {
    input: Entity<InputState>,
    query: String,
    matches: Vec<(usize, Range<usize>)>,
    current: Option<usize>,
    /// Pages still to be read before the matches are complete.
    searching: bool,
    generation: u64,
}

/// Where everything goes at one zoom.
#[derive(Clone, Debug, PartialEq)]
struct Layout {
    /// Pixels per point.
    scale: f32,
    tops: Vec<f32>,
    lefts: Vec<f32>,
    sizes: Vec<(f32, f32)>,
    width: f32,
    height: f32,
}

impl Layout {
    fn new(doc: &Document, scale: f32, viewport: Size<Pixels>) -> Layout {
        let n = doc.page_count();
        let sizes: Vec<(f32, f32)> = (0..n)
            .map(|i| {
                let (w, h) = doc.page_size(i);
                (w * scale, h * scale)
            })
            .collect();
        let widest = sizes.iter().map(|s| s.0).fold(0., f32::max);
        let width = (widest + 2. * MARGIN).max(f32::from(viewport.width));
        let mut tops = Vec::with_capacity(n);
        let mut lefts = Vec::with_capacity(n);
        let mut y = MARGIN;
        for &(w, h) in &sizes {
            tops.push(y);
            lefts.push(((width - w) / 2.).max(MARGIN));
            y += h + GAP;
        }
        let height = (y - GAP + MARGIN).max(f32::from(viewport.height));
        Layout {
            scale,
            tops,
            lefts,
            sizes,
            width,
            height,
        }
    }

    /// The page at height `y` in the column: the one it falls in, or the
    /// one just above the gap it falls in.
    fn page_at(&self, y: f32) -> usize {
        self.tops
            .partition_point(|&t| t <= y)
            .saturating_sub(1)
            .min(self.tops.len().saturating_sub(1))
    }

    /// The page nearest the column point `(x, y)` and the point on it, in
    /// points, clamped to the page.
    fn hit(&self, x: f32, y: f32) -> (usize, f32, f32) {
        let mut page = self.page_at(y);
        // In the gap below a page, the nearer of the two pages.
        if page + 1 < self.tops.len() {
            let bottom = self.tops[page] + self.sizes[page].1;
            if y > bottom && y - bottom > self.tops[page + 1] - y {
                page += 1;
            }
        }
        let (w, h) = self.sizes[page];
        let px = (x - self.lefts[page]).clamp(0., w);
        let py = (y - self.tops[page]).clamp(0., h);
        (page, px / self.scale, py / self.scale)
    }

    /// The point `(x, y)` on a page, in points, if it is on one.
    fn on_page(&self, x: f32, y: f32) -> Option<(usize, f32, f32)> {
        let page = self.page_at(y);
        let (w, h) = *self.sizes.get(page)?;
        let (px, py) = (x - self.lefts[page], y - self.tops[page]);
        (px >= 0. && px <= w && py >= 0. && py <= h)
            .then(|| (page, px / self.scale, py / self.scale))
    }

    /// The pages overlapping column heights `from..to`.
    fn pages_between(&self, from: f32, to: f32) -> Range<usize> {
        if self.tops.is_empty() {
            return 0..0;
        }
        let first = self.page_at(from);
        let last = self.page_at(to);
        first..last + 1
    }
}

pub struct PdfView {
    /// The file as on disk. What is drawn may lack the items mdedit added,
    /// which are drawn separately while they can be changed.
    bytes: Arc<Vec<u8>>,
    load: Load,
    /// Bumped when the document is replaced, so late results for the old
    /// one are dropped.
    generation: u64,
    password: Entity<InputState>,
    pub zoom: Zoom,
    scroll: ScrollHandle,
    focus: FocusHandle,
    viewport: Size<Pixels>,
    /// The layout last drawn, to keep the same spot in view when the zoom
    /// changes.
    last: Option<Layout>,
    /// Where (in the viewport) to hold still through the next zoom change:
    /// the pointer for Ctrl+wheel, otherwise the top left.
    zoom_anchor: Option<Point<Pixels>>,
    drawn: HashMap<usize, Drawn>,
    drawing: HashSet<usize>,
    to_drop: Vec<Arc<RenderImage>>,
    texts: HashMap<usize, Arc<PageText>>,
    links: HashMap<usize, Arc<Vec<Link>>>,
    reading: HashSet<usize>,
    pub selection: Option<Selection>,
    selecting: bool,
    /// A link under the press, followed if the press ends as a click.
    pressed_link: Option<LinkTarget>,
    press_at: Option<Point<Pixels>>,
    find: Option<FindState>,
    page_input: Entity<InputState>,
    /// The page the toolbar says is current.
    current_page: usize,
    /// Bumped for each document opened in the background to replace the
    /// one shown, so only the latest is shown.
    opening: u64,
    ann: annotate::Annotations,
    signed: signed::Signed,
    digital: digital::Digital,
    /// A view of something that isn't the PDF (a Word document typeset):
    /// nothing to add to it, and maybe a button to make it something
    /// editable.
    read_only: bool,
    convert: Option<&'static str>,
    _subs: Vec<Subscription>,
}

impl EventEmitter<PdfEvent> for PdfView {}

impl Focusable for PdfView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

/// RGBA pixels as an image GPUI can draw, which wants BGRA.
fn to_render_image(bitmap: pdf::Bitmap) -> Option<Arc<RenderImage>> {
    let mut bytes = bitmap.rgba;
    for px in bytes.as_chunks_mut::<4>().0 {
        px.swap(0, 2);
    }
    let buffer = image::RgbaImage::from_raw(bitmap.width, bitmap.height, bytes)?;
    Some(Arc::new(RenderImage::new(vec![image::Frame::new(buffer)])))
}

impl PdfView {
    pub fn new(bytes: Vec<u8>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let password = cx.new(|cx| {
            InputState::new(window, cx)
                .masked(true)
                .placeholder("Password")
        });
        let page_input = cx.new(|cx| InputState::new(window, cx));
        let subs = vec![
            cx.subscribe_in(&password, window, |this, _, ev: &InputEvent, _, cx| {
                if let InputEvent::PressEnter { .. } = ev {
                    this.try_password(cx);
                }
            }),
            cx.subscribe_in(
                &page_input,
                window,
                |this, input, ev: &InputEvent, window, cx| {
                    if let InputEvent::PressEnter { .. } = ev {
                        let wanted = input.read(cx).value().trim().parse::<usize>().ok();
                        if let Some(n) = wanted {
                            this.go_to_page(n.saturating_sub(1), None, cx);
                        }
                        this.focus.focus(window, cx);
                    }
                },
            ),
        ];
        let mut view = PdfView {
            bytes: Arc::new(bytes),
            load: Load::Opening,
            generation: 0,
            password,
            zoom: Zoom::FitWidth,
            scroll: ScrollHandle::new(),
            focus: cx.focus_handle(),
            viewport: size(px(800.), px(600.)),
            last: None,
            zoom_anchor: None,
            drawn: HashMap::new(),
            drawing: HashSet::new(),
            to_drop: Vec::new(),
            texts: HashMap::new(),
            links: HashMap::new(),
            reading: HashSet::new(),
            selection: None,
            selecting: false,
            pressed_link: None,
            press_at: None,
            find: None,
            page_input,
            current_page: 0,
            opening: 0,
            ann: annotate::Annotations::new(),
            signed: signed::Signed::new(),
            digital: digital::Digital::default(),
            read_only: false,
            convert: None,
            _subs: subs,
        };
        view.open("", cx);
        view
    }

    /// Show the document without the tools to add to it, and with a
    /// button labelled `convert` that sends `PdfEvent::Convert`.
    pub fn read_only(mut self, convert: Option<&'static str>) -> Self {
        self.read_only = true;
        self.convert = convert;
        self
    }

    /// Open the bytes in the background, with `password`.
    fn open(&mut self, password: &str, cx: &mut Context<Self>) {
        let bytes = self.bytes.clone();
        let password = password.to_string();
        let generation = self.generation;
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { Document::open_editable(bytes, &password) })
                .await;
            this.update(cx, |this, cx| {
                if this.generation != generation {
                    return;
                }
                let retried = matches!(this.load, Load::Password { .. });
                this.load = match result {
                    Ok(opened) => {
                        this.ann.load(opened.items, opened.saveable);
                        this.signed.load(opened.signatures, opened.certified);
                        this.check_revocation_on_open(cx);
                        Load::Ready(Arc::new(opened.doc))
                    }
                    Err(OpenError::Password) => Load::Password { wrong: retried },
                    Err(OpenError::Invalid) => {
                        Load::Failed("This PDF couldn't be read: it may be damaged.".into())
                    }
                };
                // Let the find bar search what is now there.
                if let Some(q) = this.find.as_ref().map(|f| f.query.clone()) {
                    this.set_query(q, cx);
                }
                cx.emit(PdfEvent::Changed);
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn try_password(&mut self, cx: &mut Context<Self>) {
        let password = self.password.read(cx).value().to_string();
        self.open(&password, cx);
    }

    /// Draw the pages from `bytes` instead, keeping the place, the zoom and
    /// the items (the same file with its items made permanent, say). With
    /// `editable`, the file's own items are left out, being drawn as items;
    /// without, the pages are drawn just as they are.
    fn redraw(&mut self, bytes: Arc<Vec<u8>>, editable: bool, cx: &mut Context<Self>) {
        self.opening += 1;
        let opening = self.opening;
        let password = self.password.read(cx).value().to_string();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    if editable {
                        Document::open_editable(bytes, &password).map(|o| o.doc)
                    } else {
                        Document::open(bytes, &password)
                    }
                })
                .await;
            this.update(cx, |this, cx| {
                if let Ok(doc) = result
                    && this.opening == opening
                {
                    this.show_document(doc, cx);
                }
            })
            .ok();
        })
        .detach();
    }

    /// Draw `doc` from now on, letting go of everything read from the last.
    fn show_document(&mut self, doc: Document, cx: &mut Context<Self>) {
        self.generation += 1;
        self.load = Load::Ready(Arc::new(doc));
        self.to_drop
            .extend(self.drawn.drain().map(|(_, d)| d.image));
        self.drawing.clear();
        self.texts.clear();
        self.links.clear();
        self.reading.clear();
        self.selection = None;
        if let Some(q) = self.find.as_ref().map(|f| f.query.clone()) {
            self.set_query(q, cx);
        }
        cx.emit(PdfEvent::Changed);
        cx.notify();
    }

    /// The file changed on disk: show the new one where the old one was.
    /// A file caught half-written fails to open; the old one stays until
    /// the next change.
    pub fn reload(&mut self, bytes: Vec<u8>, cx: &mut Context<Self>) {
        let bytes = Arc::new(bytes);
        self.opening += 1;
        let opening = self.opening;
        let password = self.password.read(cx).value().to_string();
        let reading = bytes.clone();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { Document::open_editable(reading, &password) })
                .await;
            this.update(cx, |this, cx| {
                let Ok(opened) = result else {
                    return;
                };
                if this.opening != opening {
                    return;
                }
                this.bytes = bytes;
                this.ann.load(opened.items, opened.saveable);
                this.signed.load(opened.signatures, opened.certified);
                this.check_revocation_on_open(cx);
                this.show_document(opened.doc, cx);
            })
            .ok();
        })
        .detach();
    }

    pub fn document(&self) -> Option<&Arc<Document>> {
        match &self.load {
            Load::Ready(doc) => Some(doc),
            _ => None,
        }
    }

    pub fn page_count(&self) -> Option<usize> {
        self.document().map(|d| d.page_count())
    }

    pub fn byte_len(&self) -> usize {
        self.bytes.len()
    }

    /// The file as last read or saved.
    pub fn bytes(&self) -> &Arc<Vec<u8>> {
        &self.bytes
    }

    /// Pixels per point for `zoom` in the current viewport.
    fn scale_for(&self, doc: &Document) -> f32 {
        match self.zoom {
            Zoom::Fixed(z) => z * PX_PER_PT,
            Zoom::FitWidth => {
                let widest = (0..doc.page_count())
                    .map(|i| doc.page_size(i).0)
                    .fold(1., f32::max);
                // Room for the margins and the scrollbar.
                let room = f32::from(self.viewport.width) - 2. * MARGIN - 12.;
                (room / widest).clamp(MIN_ZOOM * PX_PER_PT, MAX_ZOOM * PX_PER_PT)
            }
        }
    }

    fn layout(&self) -> Option<Layout> {
        let doc = self.document()?;
        Some(Layout::new(doc, self.scale_for(doc), self.viewport))
    }

    /// The zoom as the toolbar shows it.
    pub fn zoom_percent(&self) -> Option<u32> {
        let doc = self.document()?;
        Some((self.scale_for(doc) / PX_PER_PT * 100.).round() as u32)
    }

    fn set_zoom(&mut self, zoom: Zoom, cx: &mut Context<Self>) {
        let zoom = match zoom {
            Zoom::Fixed(z) => Zoom::Fixed(z.clamp(MIN_ZOOM, MAX_ZOOM)),
            z => z,
        };
        if zoom != self.zoom {
            self.zoom = zoom;
            cx.notify();
        }
    }

    fn current_zoom(&self) -> f32 {
        self.document()
            .map(|d| self.scale_for(d) / PX_PER_PT)
            .unwrap_or(1.)
    }

    fn zoom_in(&mut self, _: &PdfZoomIn, _: &mut Window, cx: &mut Context<Self>) {
        self.step_zoom(true, cx);
    }

    fn zoom_out(&mut self, _: &PdfZoomOut, _: &mut Window, cx: &mut Context<Self>) {
        self.step_zoom(false, cx);
    }

    fn fit_width(&mut self, _: &PdfFitWidth, _: &mut Window, cx: &mut Context<Self>) {
        self.set_zoom(Zoom::FitWidth, cx);
    }

    fn step_zoom(&mut self, up: bool, cx: &mut Context<Self>) {
        let now = self.current_zoom();
        let next = if up {
            ZOOM_STEPS.iter().copied().find(|&z| z > now * 1.01)
        } else {
            ZOOM_STEPS.iter().rev().copied().find(|&z| z < now * 0.99)
        };
        if let Some(z) = next {
            self.zoom_anchor = None;
            self.set_zoom(Zoom::Fixed(z), cx);
        }
    }

    // ---------- scrolling ----------

    fn scroll_y(&self) -> f32 {
        -f32::from(self.scroll.offset().y)
    }

    fn scroll_to(&mut self, x: f32, y: f32, cx: &mut Context<Self>) {
        let layout = self.layout();
        let (max_x, max_y) = layout
            .map(|l| {
                (
                    (l.width - f32::from(self.viewport.width)).max(0.),
                    (l.height - f32::from(self.viewport.height)).max(0.),
                )
            })
            .unwrap_or((0., 0.));
        self.scroll
            .set_offset(point(px(-x.clamp(0., max_x)), px(-y.clamp(0., max_y))));
        cx.notify();
    }

    fn scroll_by(&mut self, dy: f32, cx: &mut Context<Self>) {
        let x = -f32::from(self.scroll.offset().x);
        self.scroll_to(x, self.scroll_y() + dy, cx);
    }

    /// Bring page `index` into view, `top` points down it at the top.
    pub fn go_to_page(&mut self, index: usize, top: Option<f32>, cx: &mut Context<Self>) {
        let Some(layout) = self.layout() else {
            return;
        };
        let index = index.min(layout.tops.len().saturating_sub(1));
        let y = layout.tops[index] + top.unwrap_or(0.) * layout.scale - GAP;
        let x = -f32::from(self.scroll.offset().x);
        self.scroll_to(x, y, cx);
    }

    fn move_up(&mut self, _: &MoveUp, _: &mut Window, cx: &mut Context<Self>) {
        self.scroll_by(-LINE_STEP, cx);
    }

    fn move_down(&mut self, _: &MoveDown, _: &mut Window, cx: &mut Context<Self>) {
        self.scroll_by(LINE_STEP, cx);
    }

    fn page_up(&mut self, _: &PageUp, _: &mut Window, cx: &mut Context<Self>) {
        let step = f32::from(self.viewport.height) - LINE_STEP;
        self.scroll_by(-step.max(LINE_STEP), cx);
    }

    fn page_down(&mut self, _: &PageDown, _: &mut Window, cx: &mut Context<Self>) {
        let step = f32::from(self.viewport.height) - LINE_STEP;
        self.scroll_by(step.max(LINE_STEP), cx);
    }

    fn doc_start(&mut self, _: &DocStart, _: &mut Window, cx: &mut Context<Self>) {
        self.scroll_to(0., 0., cx);
    }

    fn doc_end(&mut self, _: &DocEnd, _: &mut Window, cx: &mut Context<Self>) {
        self.scroll_to(0., f32::MAX, cx);
    }

    /// Ctrl+wheel zooms about the pointer.
    fn wheel(&mut self, ev: &ScrollEvent, _: &mut Window, cx: &mut Context<Self>) {
        if !ev.modifiers.secondary(cx) {
            return;
        }
        cx.stop_propagation();
        let dy = f32::from(ev.delta.pixel_delta(px(20.)).y);
        if dy == 0. {
            return;
        }
        let notches = (dy / 20.).clamp(-5., 5.);
        let z = self.current_zoom() * 1.1f32.powf(notches);
        self.zoom_anchor = Some(ev.position - self.scroll.bounds().origin);
        self.set_zoom(Zoom::Fixed(z), cx);
    }

    /// The zoom changed since the last frame: scroll so the anchor point
    /// shows the same spot of the same page as before.
    fn keep_anchor(&mut self, old: &Layout, new: &Layout) {
        let anchor = self.zoom_anchor.take().unwrap_or_default();
        let (ax, ay) = (f32::from(anchor.x), f32::from(anchor.y));
        let offset = self.scroll.offset();
        let (cx0, cy0) = (ax - f32::from(offset.x), ay - f32::from(offset.y));
        let (page, px_, py_) = old.hit(cx0, cy0);
        // Within the gap the clamped point is the page edge; keep how far
        // past it the anchor was, unscaled.
        let past = cy0 - (old.tops[page] + py_ * old.scale);
        let x = new.lefts[page] + px_ * new.scale - ax;
        let y = new.tops[page] + py_ * new.scale + past - ay;
        let max_x = (new.width - f32::from(self.viewport.width)).max(0.);
        let max_y = (new.height - f32::from(self.viewport.height)).max(0.);
        self.scroll
            .set_offset(point(px(-x.clamp(0., max_x)), px(-y.clamp(0., max_y))));
    }

    // ---------- drawing and reading pages ----------

    fn draw_page(&mut self, page: usize, width: u32, cx: &mut Context<Self>) {
        let Some(doc) = self.document().cloned() else {
            return;
        };
        let generation = self.generation;
        self.drawing.insert(page);
        let scale = width as f32 / doc.page_size(page).0.max(1.);
        cx.spawn(async move |this, cx| {
            let image = cx
                .background_executor()
                .spawn(async move { doc.render(page, scale).and_then(to_render_image) })
                .await;
            this.update(cx, |this, cx| {
                if this.generation != generation {
                    return;
                }
                this.drawing.remove(&page);
                if let Some(image) = image {
                    let drawn = Drawn { image, width };
                    if let Some(old) = this.drawn.insert(page, drawn) {
                        this.to_drop.push(old.image);
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Read page `page`'s text and links, if not already.
    fn read_page(&mut self, page: usize, cx: &mut Context<Self>) {
        if self.texts.contains_key(&page) || !self.reading.insert(page) {
            return;
        }
        let Some(doc) = self.document().cloned() else {
            return;
        };
        let generation = self.generation;
        cx.spawn(async move |this, cx| {
            let (text, links) = cx
                .background_executor()
                .spawn(async move { (doc.text(page), doc.links(page)) })
                .await;
            this.update(cx, |this, cx| {
                if this.generation == generation {
                    this.reading.remove(&page);
                    this.add_text(page, text, links, cx);
                }
            })
            .ok();
        })
        .detach();
    }

    fn add_text(&mut self, page: usize, text: PageText, links: Vec<Link>, cx: &mut Context<Self>) {
        let text = Arc::new(text);
        self.texts.insert(page, text.clone());
        self.links.insert(page, Arc::new(links));
        if let Some(find) = &mut self.find {
            let found: Vec<(usize, Range<usize>)> = text
                .find(&find.query)
                .into_iter()
                .map(|r| (page, r))
                .collect();
            if !found.is_empty() && !find.matches.iter().any(|(p, _)| *p == page) {
                let at = find.matches.partition_point(|(p, _)| *p < page);
                if let Some(c) = &mut find.current
                    && *c >= at
                {
                    *c += found.len();
                }
                find.matches.splice(at..at, found);
            }
        }
        cx.notify();
    }

    // ---------- selection ----------

    /// A window position as a point in the page column.
    fn column_point(&self, position: Point<Pixels>) -> (f32, f32) {
        let p = position - self.scroll.bounds().origin - self.scroll.offset();
        (f32::from(p.x), f32::from(p.y))
    }

    fn mouse_down(&mut self, ev: &MouseDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if self.items_mouse_down(ev, window, cx) {
            if self.typing(cx, window) {
                // Keep the focus in the text being typed: the view would
                // take it back once this press reaches it.
                window.prevent_default();
            } else {
                self.focus.focus(window, cx);
            }
            return;
        }
        self.focus.focus(window, cx);
        let Some(layout) = self.layout() else {
            return;
        };
        let (x, y) = self.column_point(ev.position);
        self.pressed_link = layout.on_page(x, y).and_then(|(page, px_, py_)| {
            self.links.get(&page).and_then(|links| {
                links
                    .iter()
                    .find(|l| l.rect.contains(px_, py_))
                    .map(|l| l.target.clone())
            })
        });
        self.press_at = Some(ev.position);
        let (page, px_, py_) = layout.hit(x, y);
        let Some(text) = self.texts.get(&page).cloned() else {
            self.read_page(page, cx);
            self.selection = None;
            self.selecting = true;
            cx.notify();
            return;
        };
        let at = |index| Pos { page, index };
        self.selection = Some(match ev.click_count {
            2 => {
                let w = text.word_at(px_, py_);
                Selection {
                    anchor: at(w.start),
                    head: at(w.end),
                }
            }
            n if n >= 3 => {
                let l = text.line_range_at(px_, py_);
                Selection {
                    anchor: at(l.start),
                    head: at(l.end),
                }
            }
            _ => {
                let pos = at(text.position_at(px_, py_));
                match self.selection {
                    Some(s) if ev.modifiers.shift => Selection {
                        anchor: s.anchor,
                        head: pos,
                    },
                    _ => Selection {
                        anchor: pos,
                        head: pos,
                    },
                }
            }
        });
        self.selecting = true;
        cx.notify();
    }

    fn mouse_move(&mut self, ev: &MouseMoveEvent, _: &mut Window, cx: &mut Context<Self>) {
        if self.items_mouse_move(ev, cx) {
            return;
        }
        if !self.selecting || ev.pressed_button != Some(MouseButton::Left) {
            return;
        }
        if let Some(at) = self.press_at
            && (ev.position - at).magnitude() > 4.
        {
            self.pressed_link = None;
        }
        let Some(layout) = self.layout() else {
            return;
        };
        let (x, y) = self.column_point(ev.position);
        let (page, px_, py_) = layout.hit(x, y);
        let Some(text) = self.texts.get(&page).cloned() else {
            self.read_page(page, cx);
            return;
        };
        let head = Pos {
            page,
            index: text.position_at(px_, py_),
        };
        match &mut self.selection {
            Some(s) => s.head = head,
            None => {
                self.selection = Some(Selection { anchor: head, head });
            }
        }
        cx.notify();
    }

    fn mouse_up(&mut self, _: &MouseUpEvent, window: &mut Window, cx: &mut Context<Self>) {
        if self.items_mouse_up(window, cx) {
            return;
        }
        if !self.selecting {
            return;
        }
        self.selecting = false;
        self.press_at = None;
        if let Some(target) = self.pressed_link.take() {
            self.selection = None;
            self.follow(target, cx);
        }
        if self.selection.is_some_and(|s| s.is_empty()) {
            self.selection = None;
        }
        cx.notify();
    }

    /// Is text being typed into an item, which then has the focus?
    fn typing(&self, cx: &App, window: &Window) -> bool {
        self.ann.is_typing(cx, window)
    }

    fn follow(&mut self, target: LinkTarget, cx: &mut Context<Self>) {
        match target {
            // Already filtered when the links were read; checked again here
            // because this is where something gets launched.
            LinkTarget::Uri(uri) => {
                if mdedit_core::os::is_openable_link(&uri) {
                    cx.open_url(&uri);
                }
            }
            LinkTarget::Page { index, top } => self.go_to_page(index, top, cx),
        }
    }

    fn select_all(&mut self, _: &SelectAll, _: &mut Window, cx: &mut Context<Self>) {
        let Some(n) = self.page_count() else {
            return;
        };
        self.selection = Some(Selection {
            anchor: Pos { page: 0, index: 0 },
            head: Pos {
                page: n - 1,
                index: usize::MAX,
            },
        });
        cx.notify();
    }

    /// The selected text, if every page it covers has been read.
    pub fn selected_text(&self) -> Option<String> {
        let sel = self.selection?;
        let (a, b) = sel.ordered();
        let mut parts = Vec::new();
        for page in a.page..=b.page {
            let text = self.texts.get(&page)?;
            if let Some(range) = sel.on_page(page, text.glyphs.len()) {
                parts.push(text.text_of(range));
            }
        }
        Some(parts.join("\n"))
    }

    fn copy(&mut self, _: &Copy, _: &mut Window, cx: &mut Context<Self>) {
        let Some(sel) = self.selection.filter(|s| !s.is_empty()) else {
            return;
        };
        if let Some(text) = self.selected_text() {
            cx.write_to_clipboard(ClipboardItem::new_string(text));
            return;
        }
        // Some pages of a long selection haven't been read yet: read them,
        // then copy.
        let Some(doc) = self.document().cloned() else {
            return;
        };
        let (a, b) = sel.ordered();
        let missing: Vec<usize> = (a.page..=b.page)
            .filter(|p| !self.texts.contains_key(p))
            .collect();
        let generation = self.generation;
        cx.spawn(async move |this, cx| {
            let read = cx
                .background_executor()
                .spawn(async move {
                    missing
                        .into_iter()
                        .map(|p| (p, doc.text(p), doc.links(p)))
                        .collect::<Vec<_>>()
                })
                .await;
            this.update(cx, |this, cx| {
                if this.generation != generation {
                    return;
                }
                for (p, text, links) in read {
                    this.add_text(p, text, links, cx);
                }
                if let Some(text) = this.selected_text() {
                    cx.write_to_clipboard(ClipboardItem::new_string(text));
                }
            })
            .ok();
        })
        .detach();
    }

    fn cancel(&mut self, _: &Cancel, window: &mut Window, cx: &mut Context<Self>) {
        if self.cancel_digital(cx) || self.cancel_signed(cx) || self.cancel_items(window, cx) {
            return;
        }
        if self.find.is_some() {
            self.close_find(&CloseFind, window, cx);
        } else if self.selection.take().is_some() {
            cx.notify();
        }
    }

    // ---------- find ----------

    fn open_find(&mut self, _: &Find, window: &mut Window, cx: &mut Context<Self>) {
        let seed = self
            .selected_text()
            .filter(|t| !t.is_empty() && !t.contains('\n'));
        if self.find.is_none() {
            let input = cx.new(|cx| InputState::new(window, cx).placeholder("Find in PDF"));
            let sub = cx.subscribe_in(
                &input,
                window,
                |this, input, ev: &InputEvent, _, cx| match ev {
                    InputEvent::Change => {
                        let q = input.read(cx).value().to_string();
                        this.set_query(q, cx);
                    }
                    InputEvent::PressEnter { shift, .. } => this.step_find(!shift, cx),
                    _ => {}
                },
            );
            self._subs.push(sub);
            self.find = Some(FindState {
                input,
                query: String::new(),
                matches: Vec::new(),
                current: None,
                searching: false,
                generation: 0,
            });
        }
        let input = self.find.as_ref().expect("just made").input.clone();
        if let Some(seed) = seed {
            input.update(cx, |i, cx| i.set_value(seed.clone(), window, cx));
            self.set_query(seed, cx);
        }
        input.update(cx, |i, cx| i.focus(window, cx));
        cx.notify();
    }

    fn close_find(&mut self, _: &CloseFind, window: &mut Window, cx: &mut Context<Self>) {
        self.find = None;
        self.focus.focus(window, cx);
        cx.notify();
    }

    fn find_next(&mut self, _: &FindNext, _: &mut Window, cx: &mut Context<Self>) {
        self.step_find(true, cx);
    }

    fn find_previous(&mut self, _: &FindPrevious, _: &mut Window, cx: &mut Context<Self>) {
        self.step_find(false, cx);
    }

    /// Search for `query`: at once in the pages already read, then in the
    /// rest as they are read, front to back.
    pub fn set_query(&mut self, query: String, cx: &mut Context<Self>) {
        let doc = self.document().cloned();
        let Some(find) = &mut self.find else {
            return;
        };
        find.generation += 1;
        find.query = query.clone();
        find.current = None;
        let mut pages: Vec<usize> = self.texts.keys().copied().collect();
        pages.sort_unstable();
        find.matches = pages
            .into_iter()
            .flat_map(|p| self.texts[&p].find(&query).into_iter().map(move |r| (p, r)))
            .collect();
        let Some(doc) = doc else {
            cx.notify();
            return;
        };
        if query.trim().is_empty() {
            find.searching = false;
            cx.notify();
            return;
        }
        let missing: Vec<usize> = (0..doc.page_count())
            .filter(|p| !self.texts.contains_key(p))
            .collect();
        find.searching = !missing.is_empty();
        let search = find.generation;
        let generation = self.generation;
        self.show_first_match(cx);
        if missing.is_empty() {
            cx.notify();
            return;
        }
        cx.spawn(async move |this, cx| {
            for page in missing {
                let still = this
                    .update(cx, |this, _| {
                        this.generation == generation
                            && this.find.as_ref().is_some_and(|f| f.generation == search)
                    })
                    .unwrap_or(false);
                if !still {
                    return;
                }
                let doc = doc.clone();
                let (text, links) = cx
                    .background_executor()
                    .spawn(async move { (doc.text(page), doc.links(page)) })
                    .await;
                let _ = this.update(cx, |this, cx| {
                    if this.generation == generation && !this.texts.contains_key(&page) {
                        this.add_text(page, text, links, cx);
                        this.show_first_match(cx);
                    }
                });
            }
            let _ = this.update(cx, |this, cx| {
                if let Some(f) = &mut this.find
                    && f.generation == search
                {
                    f.searching = false;
                    cx.notify();
                }
            });
        })
        .detach();
        cx.notify();
    }

    /// When matches first turn up, show the first one at or after the page
    /// in view.
    fn show_first_match(&mut self, cx: &mut Context<Self>) {
        let here = self.current_page;
        let Some(find) = &mut self.find else {
            return;
        };
        if find.current.is_some() || find.matches.is_empty() {
            return;
        }
        let i = find
            .matches
            .iter()
            .position(|(p, _)| *p >= here)
            .unwrap_or(0);
        // Only settle on an earlier page once every page has been read.
        if find.matches[i].0 < here && find.searching {
            return;
        }
        find.current = Some(i);
        self.reveal_match(cx);
    }

    fn step_find(&mut self, forward: bool, cx: &mut Context<Self>) {
        let Some(find) = &mut self.find else {
            return;
        };
        let n = find.matches.len();
        if n == 0 {
            return;
        }
        find.current = Some(match find.current {
            None => 0,
            Some(c) if forward => (c + 1) % n,
            Some(c) => (c + n - 1) % n,
        });
        self.reveal_match(cx);
    }

    /// Scroll the current match to a third of the way down the view.
    fn reveal_match(&mut self, cx: &mut Context<Self>) {
        let Some((page, range)) = self
            .find
            .as_ref()
            .and_then(|f| f.matches.get(f.current?).cloned())
        else {
            return;
        };
        let (Some(layout), Some(text)) = (self.layout(), self.texts.get(&page)) else {
            return;
        };
        let Some(r) = text.rects(range).into_iter().next() else {
            return;
        };
        let y = layout.tops[page] + r.y0 * layout.scale - f32::from(self.viewport.height) / 3.;
        let mut x = -f32::from(self.scroll.offset().x);
        let (left, right) = (
            layout.lefts[page] + r.x0 * layout.scale,
            layout.lefts[page] + r.x1 * layout.scale,
        );
        let vw = f32::from(self.viewport.width);
        if left < x || right > x + vw {
            x = left - vw / 3.;
        }
        self.scroll_to(x, y, cx);
    }

    fn find_count(&self) -> String {
        match &self.find {
            Some(f) if !f.query.trim().is_empty() => {
                let n = f.matches.len();
                let more = if f.searching { "+" } else { "" };
                match f.current {
                    _ if n == 0 && f.searching => "Searching…".into(),
                    _ if n == 0 => "No results".into(),
                    Some(i) => format!("{} of {n}{more}", i + 1),
                    None => format!("{n}{more} found"),
                }
            }
            _ => String::new(),
        }
    }

    // ---------- rendering ----------

    fn render_toolbar(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let count = self.page_count().unwrap_or(0);
        let fit = self.zoom == Zoom::FitWidth;
        let percent = self
            .zoom_percent()
            .map(|p| format!("{p}%"))
            .unwrap_or_default();
        // Keep the page box showing the page in view, unless it's being
        // typed in.
        let shown = (self.current_page + 1).to_string();
        let typing = self.page_input.focus_handle(cx).is_focused(window);
        if !typing && self.page_input.read(cx).value() != shown.as_str() {
            self.page_input
                .update(cx, |i, cx| i.set_value(shown, window, cx));
        }
        let (tools, hint) = if self.read_only {
            (Vec::new(), None)
        } else {
            (self.render_tools(cx), self.render_mode_hint(cx))
        };
        let convert = self.convert.map(|label| {
            Button::new("pdf-convert")
                .xsmall()
                .outline()
                .label(label)
                .on_click(cx.listener(|_, _, _, cx| cx.emit(PdfEvent::Convert)))
        });
        let theme = cx.theme();
        let (border, muted) = (theme.border, theme.muted_foreground);
        div()
            .flex()
            .flex_none()
            .items_center()
            .gap(px(4.))
            .h(px(36.))
            .px(px(10.))
            .border_b_1()
            .border_color(border)
            .font_family(UI_FONT)
            .text_sm()
            .child(
                div()
                    .w(px(52.))
                    .child(Input::new(&self.page_input).xsmall()),
            )
            .child(div().text_color(muted).child(format!("of {count}")))
            .child(div().flex_1())
            .child(
                Button::new("pdf-zoom-out")
                    .xsmall()
                    .ghost()
                    .icon(IconName::Minus)
                    .tooltip("Zoom Out")
                    .on_click(cx.listener(|this, _, _, cx| this.step_zoom(false, cx))),
            )
            .child(
                div()
                    .min_w(px(44.))
                    .flex()
                    .justify_center()
                    .text_color(muted)
                    .child(percent),
            )
            .child(
                Button::new("pdf-zoom-in")
                    .xsmall()
                    .ghost()
                    .icon(IconName::Plus)
                    .tooltip("Zoom In")
                    .on_click(cx.listener(|this, _, _, cx| this.step_zoom(true, cx))),
            )
            .child(
                Button::new("pdf-fit")
                    .xsmall()
                    .label("Fit Width")
                    .map(|b| if fit { b.outline() } else { b.ghost() })
                    .on_click(cx.listener(|this, _, _, cx| this.set_zoom(Zoom::FitWidth, cx))),
            )
            .child(div().flex_1())
            .children(hint)
            .children(tools)
            .children(convert)
            .child(div().w(px(8.)))
            .child(
                Button::new("pdf-find")
                    .xsmall()
                    .ghost()
                    .icon(IconName::Search)
                    .tooltip("Find")
                    .on_click(cx.listener(|this, _, window, cx| this.open_find(&Find, window, cx))),
            )
            .into_any_element()
    }

    fn render_find(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let find = self.find.as_ref()?;
        let theme = cx.theme();
        let (bg, border, muted) = (theme.popover, theme.border, theme.muted_foreground);
        let count = self.find_count();
        Some(
            div()
                .key_context("FindBar")
                .on_action(cx.listener(Self::close_find))
                .on_action(cx.listener(Self::find_next))
                .on_action(cx.listener(Self::find_previous))
                .w(px(340.))
                .flex()
                .items_center()
                .gap(px(4.))
                .p(px(8.))
                .rounded(px(10.))
                .bg(bg)
                .border_1()
                .border_color(border)
                .shadow_lg()
                .child(
                    div().flex_1().child(
                        Input::new(&find.input)
                            .small()
                            .suffix(div().text_xs().text_color(muted).child(count)),
                    ),
                )
                .child(
                    Button::new("pdf-find-prev")
                        .xsmall()
                        .ghost()
                        .icon(IconName::ChevronUp)
                        .tooltip("Previous match (Shift+Enter)")
                        .on_click(cx.listener(|this, _, _, cx| this.step_find(false, cx))),
                )
                .child(
                    Button::new("pdf-find-next")
                        .xsmall()
                        .ghost()
                        .icon(IconName::ChevronDown)
                        .tooltip("Next match (Enter)")
                        .on_click(cx.listener(|this, _, _, cx| this.step_find(true, cx))),
                )
                .child(
                    Button::new("pdf-find-close")
                        .xsmall()
                        .ghost()
                        .icon(IconName::Close)
                        .tooltip("Close (Esc)")
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.close_find(&CloseFind, window, cx)
                        })),
                )
                .into_any_element(),
        )
    }

    /// Ask for what the pages near the view need: pictures at the right
    /// width, and their text. Let go of pictures well out of view.
    fn fetch(
        &mut self,
        layout: &Layout,
        near: Range<usize>,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        let dpr = window.scale_factor();
        // Closest to the middle of the view first.
        let middle = (near.start + near.end) / 2;
        let mut order: Vec<usize> = near.clone().collect();
        order.sort_by_key(|&p| p.abs_diff(middle));
        for &page in &order {
            self.read_page(page, cx);
            if self.drawing.contains(&page) || self.drawing.len() >= MAX_DRAWING {
                continue;
            }
            let want = (layout.sizes[page].0 * dpr).round().max(1.) as u32;
            let good = self.drawn.get(&page).is_some_and(|d| {
                let ratio = d.width as f32 / want as f32;
                // Slightly too small looks soft; somewhat too big just gets
                // scaled down, which looks fine and saves a redraw.
                (0.97..=1.35).contains(&ratio)
            });
            if !good {
                self.draw_page(page, want, cx);
            }
        }
        let keep = near.start.saturating_sub(2)..near.end + 2;
        let gone: Vec<usize> = self
            .drawn
            .keys()
            .copied()
            .filter(|p| !keep.contains(p))
            .collect();
        for p in gone {
            if let Some(d) = self.drawn.remove(&p) {
                self.to_drop.push(d.image);
            }
        }
    }

    fn render_page(
        &self,
        page: usize,
        layout: &Layout,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme();
        let (selection_bg, match_bg, current_bg) = (
            theme.primary.opacity(0.28),
            theme.yellow.opacity(0.35),
            theme.yellow.opacity(0.75),
        );
        let (w, h) = layout.sizes[page];
        let scale = layout.scale;
        let boxed = |r: pdf::Rect, color: Hsla| {
            div()
                .absolute()
                .left(px(r.x0 * scale))
                .top(px(r.y0 * scale))
                .w(px(r.width() * scale))
                .h(px(r.height() * scale))
                .bg(color)
        };
        let mut el = div()
            .absolute()
            .left(px(layout.lefts[page]))
            .top(px(layout.tops[page]))
            .w(px(w))
            .h(px(h))
            .bg(gpui_kit::white())
            .shadow_md()
            .map(|d| {
                if self.placing() {
                    d.cursor_crosshair()
                } else {
                    d.cursor_text()
                }
            })
            .when_some(self.drawn.get(&page), |d, drawn| {
                d.child(img(drawn.image.clone()).absolute().size_full())
            });
        if let Some(text) = self.texts.get(&page) {
            if let Some(find) = &self.find {
                for (i, (p, range)) in find.matches.iter().enumerate() {
                    if *p != page {
                        continue;
                    }
                    let color = if find.current == Some(i) {
                        current_bg
                    } else {
                        match_bg
                    };
                    for r in text.rects(range.clone()) {
                        el = el.child(boxed(r, color));
                    }
                }
            }
            if let Some(range) = self
                .selection
                .and_then(|s| s.on_page(page, text.glyphs.len()))
            {
                for r in text.rects(range) {
                    el = el.child(boxed(r, selection_bg));
                }
            }
        }
        if let Some(links) = self.links.get(&page) {
            for (i, link) in links.iter().enumerate() {
                let tip: SharedString = match &link.target {
                    LinkTarget::Uri(u) => u.clone().into(),
                    LinkTarget::Page { index, .. } => format!("Page {}", index + 1).into(),
                };
                el = el.child(
                    boxed(link.rect, gpui_kit::transparent_black())
                        .id(("pdf-link", page * 10_000 + i))
                        .cursor_pointer()
                        .tooltip(move |window, cx| {
                            gpui_kit::component::tooltip::Tooltip::new(tip.clone())
                                .build(window, cx)
                        }),
                );
            }
        }
        el.children(self.render_items(page, layout, window, cx))
            .children(self.render_sign_box(page, layout, cx))
            .into_any_element()
    }

    fn render_message(&self, message: &str, cx: &mut Context<Self>) -> AnyElement {
        let muted = cx.theme().muted_foreground;
        div()
            .size_full()
            .flex()
            .items_center()
            .justify_center()
            .font_family(UI_FONT)
            .text_color(muted)
            .child(message.to_string())
            .into_any_element()
    }

    fn render_password(&self, wrong: bool, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let (muted, danger) = (theme.muted_foreground, theme.danger);
        div()
            .size_full()
            .flex()
            .items_center()
            .justify_center()
            .font_family(UI_FONT)
            .child(
                div()
                    .w(px(320.))
                    .flex()
                    .flex_col()
                    .gap(px(10.))
                    .child(div().text_lg().child("This PDF is protected"))
                    .child(
                        div()
                            .text_sm()
                            .text_color(muted)
                            .child("Enter its password to open it."),
                    )
                    .child(Input::new(&self.password))
                    .when(wrong, |d| {
                        d.child(
                            div()
                                .text_sm()
                                .text_color(danger)
                                .child("That password isn't right."),
                        )
                    })
                    .child(
                        Button::new("pdf-unlock")
                            .primary()
                            .label("Open")
                            .on_click(cx.listener(|this, _, _, cx| this.try_password(cx))),
                    ),
            )
            .into_any_element()
    }
}

impl Render for PdfView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        for image in self.to_drop.drain(..) {
            cx.drop_image(image, Some(window));
        }
        let theme = cx.theme();
        let canvas_bg = theme.muted;
        let root = div()
            .key_context("PdfView")
            .track_focus(&self.focus)
            .on_action(cx.listener(Self::zoom_in))
            .on_action(cx.listener(Self::zoom_out))
            .on_action(cx.listener(Self::fit_width))
            .on_action(cx.listener(Self::move_up))
            .on_action(cx.listener(Self::move_down))
            .on_action(cx.listener(Self::page_up))
            .on_action(cx.listener(Self::page_down))
            .on_action(cx.listener(Self::doc_start))
            .on_action(cx.listener(Self::doc_end))
            .on_action(cx.listener(Self::copy))
            .on_action(cx.listener(Self::select_all))
            .on_action(cx.listener(Self::open_find))
            .on_action(cx.listener(Self::find_next))
            .on_action(cx.listener(Self::find_previous))
            .on_action(cx.listener(Self::cancel))
            .on_action(cx.listener(Self::undo))
            .on_action(cx.listener(Self::redo))
            .on_action(cx.listener(Self::on_delete))
            .on_action(cx.listener(Self::on_backspace))
            .size_full()
            .flex()
            .flex_col();
        let wrong = match &self.load {
            Load::Opening => return root.child(self.render_message("Opening…", cx)),
            Load::Failed(why) => {
                let why = why.clone();
                return root.child(self.render_message(&why, cx));
            }
            Load::Password { wrong } => Some(*wrong),
            Load::Ready(_) => None,
        };
        if let Some(wrong) = wrong {
            return root.child(self.render_password(wrong, cx));
        }
        let layout = self.layout().expect("a document is open");
        if let Some(old) = self.last.take()
            && old.scale != layout.scale
        {
            self.keep_anchor(&old, &layout);
        }
        self.last = Some(layout.clone());

        let top = self.scroll_y();
        let vh = f32::from(self.viewport.height);
        self.current_page = layout.page_at(top + vh / 3.);
        let visible = layout.pages_between(top, top + vh);
        let near = visible.start.saturating_sub(1)..(visible.end + 1).min(layout.tops.len());
        self.fetch(&layout, near.clone(), window, cx);

        self.prepare_items(&layout, near.clone(), window, cx);
        self.prepare_sign_preview(window, cx);
        let pages: Vec<AnyElement> = near
            .map(|p| self.render_page(p, &layout, window, cx))
            .collect();
        let toolbar = self.render_toolbar(window, cx);
        let find = self.render_find(cx);
        let pad = self.render_pad(cx);
        let confirm = self.render_confirm(cx);
        let signed_bar = self.render_signed_bar(cx);
        let ask = self.render_ask_comments(cx);
        let long_term = self.render_long_term(cx);
        let sign_dialog = self.render_sign_dialog(cx);
        let this = cx.entity();
        let measure = canvas(
            move |bounds, window, cx| {
                let changed = this.update(cx, |v, _| {
                    std::mem::replace(&mut v.viewport, bounds.size) != bounds.size
                });
                if changed {
                    // Lay out again for the new size once this frame is
                    // done: a notification while drawing is lost.
                    let this = this.clone();
                    window.on_next_frame(move |_, cx| this.update(cx, |_, cx| cx.notify()));
                }
            },
            |_, _, _, _| {},
        )
        .absolute()
        .size_full();
        root.child(toolbar).children(signed_bar).child(
            div()
                .flex_1()
                .min_h_0()
                .relative()
                .child(measure)
                .child(
                    div()
                        .id("pdf-pages")
                        .size_full()
                        .overflow_scroll()
                        .track_scroll(&self.scroll)
                        .bg(canvas_bg)
                        .on_mouse_down(MouseButton::Left, cx.listener(Self::mouse_down))
                        .on_mouse_move(cx.listener(Self::mouse_move))
                        .on_hover(cx.listener(|this, hovered: &bool, _, cx| {
                            if !*hovered && this.ann.hover.take().is_some() {
                                cx.notify();
                            }
                        }))
                        .on_mouse_up(MouseButton::Left, cx.listener(Self::mouse_up))
                        .on_mouse_up_out(MouseButton::Left, cx.listener(Self::mouse_up))
                        .child(
                            div()
                                .relative()
                                .w(px(layout.width))
                                .h(px(layout.height))
                                .on_scroll(cx.listener(Self::wheel))
                                .children(pages),
                        ),
                )
                // On the frame around the scroll area, not the area itself:
                // a scrollbar inside it would be moved by its own scrolling.
                .scrollbar(&self.scroll, ScrollbarAxis::Both)
                .when_some(find, |d, bar| {
                    d.child(div().absolute().top(px(12.)).right(px(28.)).child(bar))
                })
                .children(pad)
                .children(confirm)
                .children(ask)
                .children(long_term)
                .children(sign_dialog),
        )
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use gpui_kit::test::{TestEventExt as _, TestWindowExt as _};
    use gpui_kit::{
        AnyWindowHandle, AppContext as _, Bounds, Entity, Modifiers, MouseButton, MouseDownEvent,
        Pixels, Point, TestAppContext, WindowBounds, WindowOptions, point, px, size,
    };

    use super::annotate::TURN_OUT;
    use super::{GAP, LINE_STEP, Load, PdfEvent, PdfView, Pos, Selection, Tool, Zoom};
    use mdedit_core::pdf::{Document, Item, Kind, Status};
    use pdf_writer::types::{ActionType, AnnotationType};
    use pdf_writer::{Content, Finish, Name, Pdf, Rect as PRect, Ref, Str};
    use std::cell::Cell;
    use std::rc::Rc;
    use std::sync::Arc;

    /// Three US Letter pages, each with a line of Helvetica: "Page one
    /// alpha", "Page two beta", "Page three gamma". Page one also has a
    /// link to page three, over its text's second line, "Go to three".
    pub(crate) fn sample_pdf() -> Vec<u8> {
        let mut pdf = Pdf::new();
        let (catalog, tree, font) = (Ref::new(1), Ref::new(2), Ref::new(3));
        let pages = [Ref::new(10), Ref::new(11), Ref::new(12)];
        let contents = [Ref::new(20), Ref::new(21), Ref::new(22)];
        let link = Ref::new(30);
        pdf.catalog(catalog).pages(tree);
        pdf.pages(tree).kids(pages).count(3);
        let words = ["Page one alpha", "Page two beta", "Page three gamma"];
        for i in 0..3 {
            let mut page = pdf.page(pages[i]);
            page.media_box(PRect::new(0., 0., 612., 792.));
            page.parent(tree);
            page.contents(contents[i]);
            if i == 0 {
                page.annotations([link]);
            }
            page.resources().fonts().pair(Name(b"F1"), font);
            page.finish();
            let mut c = Content::new();
            c.begin_text()
                .set_font(Name(b"F1"), 24.)
                .next_line(72., 700.)
                .show(Str(words[i].as_bytes()));
            if i == 0 {
                c.next_line(0., -60.).show(Str(b"Go to three"));
            }
            c.end_text();
            pdf.stream(contents[i], &c.finish());
        }
        pdf.type1_font(font).base_font(Name(b"Helvetica"));
        let mut a = pdf.annotation(link);
        a.subtype(AnnotationType::Link);
        a.rect(PRect::new(70., 630., 220., 660.));
        a.action()
            .action_type(ActionType::GoTo)
            .destination()
            .page(pages[2])
            .xyz(0., 792., None);
        a.finish();
        pdf.finish()
    }

    /// `n` plain pages, each saying "Page" and its number.
    fn many_pages(n: usize) -> Vec<u8> {
        let mut pdf = Pdf::new();
        let (catalog, tree, font) = (Ref::new(1), Ref::new(2), Ref::new(3));
        let pages: Vec<Ref> = (0..n).map(|i| Ref::new(10 + 2 * i as i32)).collect();
        pdf.catalog(catalog).pages(tree);
        pdf.pages(tree).kids(pages.iter().copied()).count(n as i32);
        for (i, &id) in pages.iter().enumerate() {
            let content = Ref::new(id.get() + 1);
            let mut page = pdf.page(id);
            page.media_box(PRect::new(0., 0., 612., 792.));
            page.parent(tree);
            page.contents(content);
            page.resources().fonts().pair(Name(b"F1"), font);
            page.finish();
            let mut c = Content::new();
            c.begin_text()
                .set_font(Name(b"F1"), 24.)
                .next_line(72., 700.)
                .show(Str(format!("Page {}", i + 1).as_bytes()))
                .end_text();
            pdf.stream(content, &c.finish());
        }
        pdf.type1_font(font).base_font(Name(b"Helvetica"));
        pdf.finish()
    }

    fn open(cx: &mut TestAppContext, bytes: Vec<u8>) -> (AnyWindowHandle, Entity<PdfView>) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::state::AppState::init_ephemeral(cx);
            crate::actions::bind_keys(cx);
        });
        let (handle, view) = cx.update(|cx| {
            gpui_kit::open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(Bounds {
                        origin: Point::default(),
                        size: size(px(800.), px(700.)),
                    })),
                    ..Default::default()
                },
                cx,
                move |window, cx| cx.new(|cx| PdfView::new(bytes, window, cx)),
            )
            .expect("open the test window")
        });
        frames(cx, handle);
        cx.update_window(handle, |_, window, cx| {
            let focus = view.read(cx).focus.clone();
            focus.focus(window, cx);
        })
        .unwrap();
        frames(cx, handle);
        (handle, view)
    }

    /// Draw, let background work finish, and draw what it produced, a few
    /// times over (a drawn page can ask for its neighbours).
    fn frames(cx: &mut TestAppContext, h: AnyWindowHandle) {
        for _ in 0..4 {
            cx.update_window(h, |_, window, cx| window.render_frame(cx))
                .unwrap();
            cx.run_until_parked();
        }
    }

    fn keys(cx: &mut TestAppContext, h: AnyWindowHandle, keys: &str) {
        cx.update_window(h, |_, window, cx| window.press(keys, cx))
            .unwrap();
        frames(cx, h);
    }

    /// Where the middle of glyph `index` on page `page` is on screen.
    fn glyph_at(
        cx: &mut TestAppContext,
        view: &Entity<PdfView>,
        page: usize,
        index: usize,
    ) -> Point<Pixels> {
        view.read_with(cx, |v, _| {
            let l = v.layout().unwrap();
            let r = v.texts[&page].glyphs[index].rect;
            let origin = v.scroll.bounds().origin + v.scroll.offset();
            origin
                + point(
                    px(l.lefts[page] + (r.x0 + r.x1) / 2. * l.scale),
                    px(l.tops[page] + (r.y0 + r.y1) / 2. * l.scale),
                )
        })
    }

    /// Where point `(x, y)` of page `page` is on screen.
    fn on_screen(
        cx: &mut TestAppContext,
        view: &Entity<PdfView>,
        page: usize,
        (x, y): (f32, f32),
    ) -> Point<Pixels> {
        view.read_with(cx, |v, _| {
            let l = v.layout().unwrap();
            let origin = v.scroll.bounds().origin + v.scroll.offset();
            origin
                + point(
                    px(l.lefts[page] + x * l.scale),
                    px(l.tops[page] + y * l.scale),
                )
        })
    }

    fn drag(cx: &mut TestAppContext, h: AnyWindowHandle, from: Point<Pixels>, to: Point<Pixels>) {
        cx.update_window(h, |_, window, cx| {
            window.pointer_down(from, MouseButton::Left, cx);
            let mid = from + (to - from) / 2.;
            window.pointer_move(mid, Some(MouseButton::Left), cx);
            window.pointer_move(to, Some(MouseButton::Left), cx);
            window.pointer_up(to, MouseButton::Left, cx);
        })
        .unwrap();
        frames(cx, h);
    }

    fn click(cx: &mut TestAppContext, h: AnyWindowHandle, at: Point<Pixels>) {
        cx.update_window(h, |_, window, cx| {
            window.pointer_down(at, MouseButton::Left, cx);
            window.pointer_up(at, MouseButton::Left, cx);
        })
        .unwrap();
        frames(cx, h);
    }

    fn use_tool(cx: &mut TestAppContext, h: AnyWindowHandle, view: &Entity<PdfView>, tool: Tool) {
        cx.update(|cx| view.update(cx, |v, cx| v.set_tool(tool, cx)));
        frames(cx, h);
    }

    fn items(cx: &mut TestAppContext, view: &Entity<PdfView>) -> Vec<Item> {
        view.read_with(cx, |v, _| v.ann.items.clone())
    }

    fn scroll_y(cx: &mut TestAppContext, view: &Entity<PdfView>) -> f32 {
        view.read_with(cx, |v, _| v.scroll_y())
    }

    #[gpui_kit::test]
    fn opens_fits_the_width_and_draws_what_is_in_view(cx: &mut TestAppContext) {
        let (h, view) = open(cx, sample_pdf());
        let dpr = cx
            .update_window(h, |_, window, _| window.scale_factor())
            .unwrap();
        view.read_with(cx, |v, _| {
            assert_eq!(v.page_count(), Some(3));
            assert_eq!(v.zoom, Zoom::FitWidth);
            let l = v.layout().unwrap();
            // The page fills the width, less the margins and scrollbar.
            let w = l.sizes[0].0;
            assert!(w > 700. && w < 800., "{w}");
            assert!(v.drawn.contains_key(&0), "page one is drawn");
            assert!(v.texts.contains_key(&0), "and its text read");
            // Drawn sharp: a pixel per device pixel.
            let drawn = &v.drawn[&0];
            assert_eq!(drawn.width, (w * dpr).round() as u32);
        });
    }

    #[gpui_kit::test]
    fn dragging_selects_text_and_copy_takes_it(cx: &mut TestAppContext) {
        let (h, view) = open(cx, sample_pdf());
        let from = glyph_at(cx, &view, 0, 0) - point(px(8.), px(0.));
        let to = glyph_at(cx, &view, 0, 7) + point(px(2.), px(0.));
        cx.update_window(h, |_, window, cx| {
            window.pointer_down(from, MouseButton::Left, cx);
            window.pointer_move(to, Some(MouseButton::Left), cx);
            window.pointer_up(to, MouseButton::Left, cx);
        })
        .unwrap();
        frames(cx, h);
        let selected = view.read_with(cx, |v, _| v.selected_text());
        assert_eq!(selected.as_deref(), Some("Page one"));
        keys(cx, h, "ctrl-c");
        let copied = cx.read_from_clipboard().and_then(|c| c.text());
        assert_eq!(copied.as_deref(), Some("Page one"));
        // Escape lets go of it.
        keys(cx, h, "escape");
        assert!(view.read_with(cx, |v, _| v.selection.is_none()));
    }

    #[gpui_kit::test]
    fn select_all_reads_every_page_before_copying(cx: &mut TestAppContext) {
        let (h, view) = open(cx, sample_pdf());
        keys(cx, h, "ctrl-a");
        keys(cx, h, "ctrl-c");
        let copied = cx.read_from_clipboard().and_then(|c| c.text());
        assert_eq!(
            copied.as_deref(),
            Some("Page one alpha\nGo to three\nPage two beta\nPage three gamma")
        );
        assert!(view.read_with(cx, |v, _| v.selection.is_some()));
    }

    #[gpui_kit::test]
    fn a_double_click_takes_the_word(cx: &mut TestAppContext) {
        let (h, view) = open(cx, sample_pdf());
        let at = glyph_at(cx, &view, 0, 10); // in "alpha"
        let ev = MouseDownEvent {
            button: MouseButton::Left,
            position: at,
            modifiers: Modifiers::default(),
            click_count: 2,
            first_mouse: false,
        };
        cx.update_window(h, |_, window, cx| {
            view.update(cx, |v, cx| v.mouse_down(&ev, window, cx))
        })
        .unwrap();
        assert_eq!(
            view.read_with(cx, |v, _| v.selected_text()).as_deref(),
            Some("alpha")
        );
    }

    #[gpui_kit::test]
    fn clicking_a_link_goes_to_its_page(cx: &mut TestAppContext) {
        let (h, view) = open(cx, sample_pdf());
        // "Go to three" is the second line.
        let line = view.read_with(cx, |v, _| v.texts[&0].lines[1].glyphs.start);
        let at = glyph_at(cx, &view, 0, line + 2);
        assert_eq!(scroll_y(cx, &view), 0.);
        cx.update_window(h, |_, window, cx| {
            window.pointer_down(at, MouseButton::Left, cx);
            window.pointer_up(at, MouseButton::Left, cx);
        })
        .unwrap();
        frames(cx, h);
        view.read_with(cx, |v, _| {
            let l = v.layout().unwrap();
            assert!(
                (v.scroll_y() - (l.tops[2] - GAP)).abs() < 1.,
                "{}",
                v.scroll_y()
            );
            assert_eq!(v.current_page, 2);
            assert!(v.selection.is_none(), "following a link selects nothing");
        });
    }

    #[gpui_kit::test]
    fn find_searches_every_page_and_steps_through(cx: &mut TestAppContext) {
        let (h, view) = open(cx, sample_pdf());
        keys(cx, h, "ctrl-f");
        cx.update_window(h, |_, window, cx| window.input("page", cx))
            .unwrap();
        frames(cx, h);
        view.read_with(cx, |v, _| {
            let f = v.find.as_ref().unwrap();
            assert_eq!(f.matches.len(), 3);
            assert!(!f.searching);
            assert_eq!(f.current, Some(0));
            assert_eq!(v.find_count(), "1 of 3");
        });
        keys(cx, h, "enter");
        keys(cx, h, "enter");
        view.read_with(cx, |v, _| {
            assert_eq!(v.find.as_ref().unwrap().current, Some(2));
            assert_eq!(v.current_page, 2, "the third match is in view");
        });
        keys(cx, h, "shift-enter");
        assert_eq!(
            view.read_with(cx, |v, _| v.find.as_ref().unwrap().current),
            Some(1)
        );
        cx.update_window(h, |_, window, cx| window.input("zzz", cx))
            .unwrap();
        frames(cx, h);
        assert_eq!(view.read_with(cx, |v, _| v.find_count()), "No results");
        keys(cx, h, "escape");
        assert!(view.read_with(cx, |v, _| v.find.is_none()));
    }

    #[gpui_kit::test]
    fn zoom_steps_and_comes_back_to_fit(cx: &mut TestAppContext) {
        let (h, view) = open(cx, sample_pdf());
        let fit = view.read_with(cx, |v, _| v.zoom_percent().unwrap());
        keys(cx, h, "ctrl-=");
        let up = view.read_with(cx, |v, _| v.zoom_percent().unwrap());
        assert!(up > fit, "{up} > {fit}");
        assert!(matches!(view.read_with(cx, |v, _| v.zoom), Zoom::Fixed(_)));
        keys(cx, h, "ctrl--");
        keys(cx, h, "ctrl--");
        assert!(view.read_with(cx, |v, _| v.zoom_percent().unwrap()) < fit);
        keys(cx, h, "ctrl-0");
        assert_eq!(view.read_with(cx, |v, _| v.zoom), Zoom::FitWidth);
        assert_eq!(view.read_with(cx, |v, _| v.zoom_percent().unwrap()), fit);
    }

    #[gpui_kit::test]
    fn zooming_keeps_the_page_in_view(cx: &mut TestAppContext) {
        let (h, view) = open(cx, sample_pdf());
        cx.update(|cx| view.update(cx, |v, cx| v.go_to_page(1, None, cx)));
        frames(cx, h);
        assert_eq!(view.read_with(cx, |v, _| v.current_page), 1);
        for _ in 0..3 {
            keys(cx, h, "ctrl--");
        }
        for _ in 0..6 {
            keys(cx, h, "ctrl-=");
        }
        view.read_with(cx, |v, _| {
            assert_eq!(v.current_page, 1);
            let l = v.layout().unwrap();
            // The top of the view is still at the top of page two.
            assert!(
                (v.scroll_y() - (l.tops[1] - GAP)).abs() < 2.,
                "{}",
                v.scroll_y()
            );
        });
    }

    #[gpui_kit::test]
    fn the_scrollbars_stay_at_the_edges_when_scrolled_sideways(cx: &mut TestAppContext) {
        let (h, view) = open(cx, sample_pdf());
        for _ in 0..4 {
            keys(cx, h, "ctrl-=");
        }
        cx.update(|cx| {
            view.update(cx, |v, cx| {
                let wide = v.layout().unwrap().width;
                assert!(wide > f32::from(v.viewport.width) + 100., "{wide}");
                v.scroll_to(200., 300., cx);
            })
        });
        frames(cx, h);
        let viewport = view.read_with(cx, |v, _| v.scroll.bounds());
        assert!(f32::from(view.read_with(cx, |v, _| v.scroll.offset().x)) < -100.);
        let mut vcx = gpui_kit::VisualTestContext::from_window(h, cx);
        let bars = vcx
            .debug_bounds("scrollbar-overlay")
            .expect("the scrollbars are drawn");
        assert_eq!(bars, viewport);
    }

    #[gpui_kit::test]
    fn keys_scroll_the_pages(cx: &mut TestAppContext) {
        let (h, view) = open(cx, sample_pdf());
        keys(cx, h, "down");
        assert_eq!(scroll_y(cx, &view), LINE_STEP);
        keys(cx, h, "pagedown");
        assert!(scroll_y(cx, &view) > 600.);
        keys(cx, h, "end");
        let bottom = view.read_with(cx, |v, _| {
            let l = v.layout().unwrap();
            l.height - f32::from(v.viewport.height)
        });
        assert!((scroll_y(cx, &view) - bottom).abs() < 1.);
        assert_eq!(view.read_with(cx, |v, _| v.current_page), 2);
        keys(cx, h, "home");
        assert_eq!(scroll_y(cx, &view), 0.);
    }

    #[gpui_kit::test]
    fn pictures_far_from_view_are_let_go(cx: &mut TestAppContext) {
        let (h, view) = open(cx, many_pages(12));
        assert!(view.read_with(cx, |v, _| v.drawn.contains_key(&0)));
        keys(cx, h, "end");
        view.read_with(cx, |v, _| {
            assert_eq!(v.current_page, 11);
            assert!(v.drawn.contains_key(&11));
            assert!(!v.drawn.contains_key(&0), "the first page let go");
            assert!(v.drawn.len() <= 6, "{} pictures kept", v.drawn.len());
            // Text is small and kept, but only pages that were near the
            // view were read.
            assert!(!v.texts.contains_key(&5));
        });
    }

    #[gpui_kit::test]
    fn a_reload_keeps_the_place_and_zoom(cx: &mut TestAppContext) {
        let (h, view) = open(cx, sample_pdf());
        keys(cx, h, "ctrl-=");
        keys(cx, h, "pagedown");
        let (zoom, y) = view.read_with(cx, |v, _| (v.zoom, v.scroll_y()));
        cx.update(|cx| view.update(cx, |v, cx| v.reload(sample_pdf(), cx)));
        frames(cx, h);
        view.read_with(cx, |v, _| {
            assert_eq!(v.zoom, zoom);
            assert_eq!(v.scroll_y(), y);
            assert!(v.document().is_some());
        });
        // A half-written file doesn't replace what's shown.
        cx.update(|cx| view.update(cx, |v, cx| v.reload(b"%PDF-1.7 trunc".to_vec(), cx)));
        frames(cx, h);
        assert_eq!(view.read_with(cx, |v, _| v.page_count()), Some(3));
    }

    #[gpui_kit::test]
    fn a_damaged_file_says_so(cx: &mut TestAppContext) {
        let (_, view) = open(cx, b"%PDF-1.7\nnot really".to_vec());
        assert!(view.read_with(cx, |v, _| matches!(v.load, Load::Failed(_))));
    }

    #[gpui_kit::test]
    fn a_ready_tool_says_so_and_shows_what_a_click_adds(cx: &mut TestAppContext) {
        let (h, view) = open(cx, sample_pdf());
        let hover = |cx: &mut TestAppContext, at| {
            cx.update_window(h, |_, window, cx| window.pointer_move(at, None, cx))
                .unwrap();
            frames(cx, h);
        };
        let ghost = |cx: &mut TestAppContext| view.read_with(cx, |v, cx| v.ghost(cx));
        let words = |cx: &mut TestAppContext| view.read_with(cx, |v, _| v.mode_words());
        let at = on_screen(cx, &view, 0, (300., 400.));
        hover(cx, at);
        assert_eq!(words(cx), None, "selecting needs no banner");
        assert!(ghost(cx).is_none());

        use_tool(cx, h, &view, Tool::Tick);
        hover(cx, at);
        assert_eq!(words(cx).map(|w| w.0), Some("Click to add ticks"));
        let g = ghost(cx).expect("a faint tick under the pointer");
        assert_eq!(g.kind, Kind::Tick);
        assert!((g.center[0] - 300.).abs() < 1. && (g.center[1] - 400.).abs() < 1.);
        // Where the click lands is where the faint one was.
        click(cx, h, at);
        assert_eq!(items(cx, &view)[0].center, g.center);
        // Over an item a press picks it up, so nothing faint shows there.
        hover(cx, at);
        assert!(ghost(cx).is_none());

        use_tool(cx, h, &view, Tool::Cross);
        let there = on_screen(cx, &view, 0, (200., 200.));
        hover(cx, there);
        assert_eq!(ghost(cx).map(|g| g.kind), Some(Kind::Cross));
        assert_eq!(words(cx).map(|w| w.0), Some("Click to add crosses"));

        // Text: typing has its own words.
        use_tool(cx, h, &view, Tool::Text);
        let at = on_screen(cx, &view, 0, (200., 500.));
        hover(cx, at);
        assert!(matches!(ghost(cx).map(|g| g.kind), Some(Kind::Text { .. })));
        click(cx, h, at);
        assert_eq!(words(cx), Some(("Type the text", "Enter", "to finish")));
        assert!(ghost(cx).is_none(), "nothing faint while typing");

        // Escape stops typing, then the tool, and the banner goes.
        keys(cx, h, "escape");
        assert_eq!(words(cx).map(|w| w.0), Some("Click where the text goes"));
        keys(cx, h, "escape");
        assert_eq!(view.read_with(cx, |v, _| v.ann.tool), Tool::Select);
        assert_eq!(words(cx), None);
    }

    #[gpui_kit::test]
    fn a_tick_is_placed_moved_sized_turned_and_undone(cx: &mut TestAppContext) {
        let (h, view) = open(cx, sample_pdf());
        use_tool(cx, h, &view, Tool::Tick);
        let at = on_screen(cx, &view, 0, (300., 400.));
        click(cx, h, at);
        let placed = items(cx, &view);
        assert_eq!(placed.len(), 1);
        assert_eq!(placed[0].kind, Kind::Tick);
        assert!((placed[0].center[0] - 300.).abs() < 1. && (placed[0].center[1] - 400.).abs() < 1.);
        view.read_with(cx, |v, _| {
            assert!(v.is_dirty());
            assert_eq!(v.ann.selected, Some(0));
            assert!(v.selection.is_none(), "placing selects no text");
        });
        let scale = view.read_with(cx, |v, _| v.layout().unwrap().scale);

        // Dragged by its middle.
        drag(cx, h, at, at + point(px(60.), px(0.)));
        let moved = items(cx, &view)[0].clone();
        assert!(
            (moved.center[0] - (300. + 60. / scale)).abs() < 0.5,
            "{moved:?}"
        );
        assert_eq!(moved.size, placed[0].size);

        // Sized by its bottom right corner, the top left staying put.
        let corners = moved.corners();
        let from = on_screen(cx, &view, 0, corners[2]);
        drag(cx, h, from, from + point(px(30.), px(30.)));
        let sized = items(cx, &view)[0].clone();
        assert!(sized.size > moved.size + 10. / scale, "{sized:?}");
        let (a, b) = (sized.corners()[0], corners[0]);
        assert!((a.0 - b.0).abs() < 0.01 && (a.1 - b.1).abs() < 0.01);

        // Turned by the handle above it, to face right: a quarter turn.
        let handle = sized.turn_handle(TURN_OUT / scale);
        let from = on_screen(cx, &view, 0, handle);
        let right = on_screen(cx, &view, 0, (sized.center[0] + 40., sized.center[1]));
        drag(cx, h, from, right);
        assert_eq!(items(cx, &view)[0].rotation, 90.);

        // Each drag is one undo step, back to where it was placed.
        for _ in 0..3 {
            keys(cx, h, "ctrl-z");
        }
        assert_eq!(items(cx, &view), placed);
        keys(cx, h, "ctrl-z");
        assert!(items(cx, &view).is_empty());
        assert!(!view.read_with(cx, |v, _| v.is_dirty()));
        keys(cx, h, "ctrl-shift-z");
        assert_eq!(items(cx, &view), placed);
    }

    #[gpui_kit::test]
    fn the_selected_item_can_be_deleted(cx: &mut TestAppContext) {
        let (h, view) = open(cx, sample_pdf());
        use_tool(cx, h, &view, Tool::Cross);
        let at = on_screen(cx, &view, 0, (200., 300.));
        click(cx, h, at);
        let at = on_screen(cx, &view, 0, (260., 300.));
        click(cx, h, at);
        assert_eq!(items(cx, &view).len(), 2, "the tool stays ready");
        keys(cx, h, "escape");
        assert_eq!(view.read_with(cx, |v, _| v.ann.tool), Tool::Select);
        let at = on_screen(cx, &view, 0, (200., 300.));
        click(cx, h, at);
        keys(cx, h, "delete");
        let left = items(cx, &view);
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].center, [260., 300.]);
        keys(cx, h, "ctrl-z");
        assert_eq!(items(cx, &view).len(), 2);
        // A click on the page away from any item lets go of it.
        let at = on_screen(cx, &view, 0, (260., 300.));
        click(cx, h, at);
        assert_eq!(view.read_with(cx, |v, _| v.ann.selected), Some(1));
        let at = on_screen(cx, &view, 0, (400., 450.));
        click(cx, h, at);
        assert_eq!(view.read_with(cx, |v, _| v.ann.selected), None);
    }

    #[gpui_kit::test]
    fn text_is_typed_where_the_page_is_clicked(cx: &mut TestAppContext) {
        let (h, view) = open(cx, sample_pdf());
        use_tool(cx, h, &view, Tool::Text);
        let at = on_screen(cx, &view, 0, (100., 500.));
        click(cx, h, at);
        assert_eq!(view.read_with(cx, |v, _| v.editing()), Some(0));
        cx.update_window(h, |_, window, cx| window.input("Approved", cx))
            .unwrap();
        frames(cx, h);
        keys(cx, h, "enter");
        let typed = items(cx, &view);
        assert_eq!(typed.len(), 1);
        assert_eq!(
            typed[0].kind,
            Kind::Text {
                text: "Approved".into()
            }
        );
        // It starts at the click, on its first line.
        let left = typed[0].corners()[0];
        assert!((left.0 - (100. - 0.1 * 14.)).abs() < 0.5, "{left:?}");
        assert_eq!(view.read_with(cx, |v, _| v.editing()), None);
        // Typing and placing were one step.
        keys(cx, h, "ctrl-z");
        assert!(items(cx, &view).is_empty());

        // Text left empty doesn't stay.
        let at = on_screen(cx, &view, 0, (100., 400.));
        click(cx, h, at);
        assert_eq!(items(cx, &view).len(), 1);
        assert_eq!(view.read_with(cx, |v, _| v.editing()), Some(0));
        keys(cx, h, "escape");
        assert!(items(cx, &view).is_empty());
    }

    #[gpui_kit::test]
    fn a_signature_is_drawn_once_and_signed_with(cx: &mut TestAppContext) {
        let (h, view) = open(cx, sample_pdf());
        use_tool(cx, h, &view, Tool::Sign);
        let area = view
            .read_with(cx, |v, _| v.pad_area())
            .expect("no signature yet: the pad opens");
        let at = |x: f32, y: f32| area.origin + point(px(x), px(y));
        cx.update_window(h, |_, window, cx| {
            window.pointer_down(at(40., 120.), MouseButton::Left, cx);
            window.pointer_move(at(120., 40.), Some(MouseButton::Left), cx);
            window.pointer_move(at(200., 130.), Some(MouseButton::Left), cx);
            window.pointer_move(at(300., 60.), Some(MouseButton::Left), cx);
            window.pointer_up(at(300., 60.), MouseButton::Left, cx);
        })
        .unwrap();
        frames(cx, h);
        cx.update_window(h, |_, window, cx| {
            view.update(cx, |v, cx| v.pad_done(window, cx))
        })
        .unwrap();
        frames(cx, h);
        let kept = cx.update(|cx| crate::state::AppState::prefs(cx).signature.clone());
        let strokes = kept.expect("kept to sign with again");
        assert_eq!(strokes.len(), 1);
        assert_eq!(strokes[0].len(), 4);
        assert!(view.read_with(cx, |v, _| v.pad_area().is_none()));
        let at = on_screen(cx, &view, 0, (300., 300.));
        click(cx, h, at);
        let signed = items(cx, &view);
        assert_eq!(signed.len(), 1);
        assert_eq!(signed[0].kind, Kind::Signature { strokes });
        // Wider than tall, like what was drawn.
        let (w, h_) = signed[0].box_size();
        assert!(w > 2. * h_, "{w} x {h_}");
        // Drawn over the page.
        assert_eq!(view.read_with(cx, |v, _| v.ann_previews()), 1);
    }

    #[gpui_kit::test]
    fn saved_items_open_again_as_items(cx: &mut TestAppContext) {
        let (h, view) = open(cx, sample_pdf());
        let tick = Item::new(0, Kind::Tick, (100., 100.), 20.);
        let mut text = Item::new(
            1,
            Kind::Text {
                text: "Paid".into(),
            },
            (300., 300.),
            18.,
        );
        text.rotation = 30.;
        cx.update(|cx| {
            view.update(cx, |v, cx| {
                v.add_item(tick.clone(), cx);
                v.add_item(text.clone(), cx);
            })
        });
        let bytes = cx.update(|cx| view.update(cx, |v, cx| v.bytes_to_save(cx).unwrap()));
        cx.update(|cx| view.update(cx, |v, cx| v.mark_saved(bytes.clone(), cx)));
        assert!(!view.read_with(cx, |v, _| v.is_dirty()));
        assert!(bytes.starts_with(&sample_pdf()), "appended, not rewritten");
        // In the file, for every viewer.
        let doc = Document::open(Arc::new(bytes.clone()), "").unwrap();
        assert_eq!(doc.items(), [tick.clone(), text.clone()]);

        let (h2, again) = open(cx, bytes);
        assert_eq!(items(cx, &again), [tick, text]);
        again.read_with(cx, |v, _| {
            assert!(!v.is_dirty());
            // Drawn as items, not also as part of the page.
            assert!(v.document().unwrap().items().is_empty());
        });
        let _ = (h, h2);
    }

    #[gpui_kit::test]
    fn making_items_permanent_draws_them_into_the_page(cx: &mut TestAppContext) {
        let (h, view) = open(cx, sample_pdf());
        let tick = Item::new(0, Kind::Tick, (100., 300.), 20.);
        let text = Item::new(
            0,
            Kind::Text {
                text: "Received".into(),
            },
            (300., 300.),
            16.,
        );
        cx.update(|cx| {
            view.update(cx, |v, cx| {
                v.add_item(tick.clone(), cx);
                v.add_item(text.clone(), cx);
                v.ask_permanent(cx);
            })
        });
        frames(cx, h);
        assert!(view.read_with(cx, |v, _| v.ann.confirming), "it asks first");
        keys(cx, h, "escape");
        assert!(!view.read_with(cx, |v, _| v.ann.confirming));
        assert_eq!(items(cx, &view).len(), 2, "and asking changes nothing");

        cx.update(|cx| view.update(cx, |v, cx| v.make_permanent(cx)));
        frames(cx, h);
        let page_text = |cx: &mut TestAppContext| {
            view.read_with(cx, |v, _| {
                let t = &v.texts[&0];
                t.text_of(0..t.glyphs.len())
            })
        };
        view.read_with(cx, |v, _| {
            assert!(v.ann.items.is_empty(), "no longer items");
            assert!(v.is_dirty(), "until saved");
        });
        assert!(page_text(cx).contains("Received"), "part of the page now");

        // Undone, they are items again and the page is as it was.
        keys(cx, h, "ctrl-z");
        assert_eq!(items(cx, &view), [tick.clone(), text.clone()]);
        assert!(!page_text(cx).contains("Received"));
        keys(cx, h, "ctrl-shift-z");
        assert!(items(cx, &view).is_empty());

        // Saved: appended to the original, with nothing left to edit.
        let bytes = cx.update(|cx| view.update(cx, |v, cx| v.bytes_to_save(cx).unwrap()));
        cx.update(|cx| view.update(cx, |v, cx| v.mark_saved(bytes.clone(), cx)));
        assert!(!view.read_with(cx, |v, _| v.is_dirty()));
        assert!(bytes.starts_with(&sample_pdf()));
        let doc = Document::open(Arc::new(bytes), "").unwrap();
        assert!(doc.items().is_empty());
        let t = doc.text(0);
        assert!(t.text_of(0..t.glyphs.len()).contains("Received"));
    }

    /// A test file made by `mdedit-core/src/pdf/testdata/make.py`.
    pub(crate) fn signed_fixture(name: &str) -> Vec<u8> {
        let dir = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../mdedit-core/src/pdf/testdata/"
        );
        std::fs::read(format!("{dir}{name}")).unwrap()
    }

    fn status(cx: &mut TestAppContext, view: &Entity<PdfView>) -> Status {
        cx.update(|cx| view.read(cx).status_of(0, cx).unwrap())
    }

    #[gpui_kit::test]
    fn a_signature_is_checked_and_its_signer_can_be_trusted(cx: &mut TestAppContext) {
        let (h, view) = open(cx, signed_fixture("signed-rsa.pdf"));
        view.read_with(cx, |v, _| {
            assert_eq!(v.signatures().len(), 1);
            assert_eq!(v.signatures()[0].who(), "Test Signer");
            assert_eq!(v.certified(), None);
        });
        assert_eq!(
            status(cx, &view),
            Status::Good {
                trusted: false,
                changed: false,
                note: None,
            },
            "intact, but nobody vouches for the ID"
        );
        let fingerprint = view.read_with(cx, |v, _| {
            v.signatures()[0]
                .signer
                .as_ref()
                .unwrap()
                .fingerprint
                .clone()
        });
        cx.update(|cx| {
            crate::state::AppState::update_prefs(cx, |p| p.trusted_ids.push(fingerprint))
        });
        assert_eq!(
            status(cx, &view),
            Status::Good {
                trusted: true,
                changed: false,
                note: None,
            }
        );
        // Details are asked for through the tab.
        let asked = Rc::new(Cell::new(false));
        let seen = asked.clone();
        let _sub = cx.update(|cx| {
            cx.subscribe(&view, move |_, ev: &PdfEvent, _| {
                if matches!(ev, PdfEvent::ShowSignatures) {
                    seen.set(true);
                }
            })
        });
        cx.update(|cx| view.update(cx, |_, cx| cx.emit(PdfEvent::ShowSignatures)));
        assert!(asked.get());

        // An unsigned file has no signatures and no bar.
        let (h2, plain) = open(cx, sample_pdf());
        assert!(plain.read_with(cx, |v, _| v.signatures().is_empty()));
        let _ = (h, h2);
    }

    #[gpui_kit::test]
    fn revocation_is_asked_about_only_when_wanted(cx: &mut TestAppContext) {
        use mdedit_core::pdf::Revocation;
        let asked = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let fake = {
            let asked = asked.clone();
            move |_: &mdedit_core::pdf::Request| {
                asked.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Err("offline".to_string())
            }
        };
        let (h, view) = open(cx, signed_fixture("signed-rsa.pdf"));
        view.update(cx, |v, _| v.signed.fetch = Arc::new(fake.clone()));
        assert_eq!(
            view.read_with(cx, |v, _| v.signatures()[0].revocation.clone()),
            Revocation::NotChecked,
            "nothing stored, and nothing asked on opening"
        );
        // Asked for: a Digital ID its owner made has no issuer to ask.
        cx.update(|cx| view.update(cx, |v, cx| v.check_revocation(0, cx)));
        cx.run_until_parked();
        view.read_with(cx, |v, _| {
            assert!(!v.checking_revocation(0));
            match &v.signatures()[0].revocation {
                Revocation::Unknown(why) => assert!(why.contains("made by its owner"), "{why}"),
                other => panic!("{other:?}"),
            }
        });
        // Wanted on opening: only signatures with an issuer are asked about.
        cx.update(|cx| crate::state::AppState::update_prefs(cx, |p| p.check_revocation = true));
        let (h2, again) = open(cx, signed_fixture("signed-rsa.pdf"));
        cx.run_until_parked();
        assert!(!again.read_with(cx, |v, _| v.checking_revocation(0)));
        assert_eq!(asked.load(std::sync::atomic::Ordering::SeqCst), 0);
        let _ = (h, h2);
    }

    #[gpui_kit::test]
    fn long_term_validation_is_asked_for_then_saved(cx: &mut TestAppContext) {
        let original = signed_fixture("signed-rsa.pdf");
        let (h, view) = open(cx, original.clone());
        cx.update(|cx| crate::state::AppState::update_prefs(cx, |p| p.timestamp_server = None));
        view.update(cx, |v, _| {
            v.signed.fetch = Arc::new(|_: &mdedit_core::pdf::Request| Err("offline".to_string()))
        });
        // A Digital ID its owner made, no timestamp and no service: there's
        // nothing to store, and it says so.
        cx.update(|cx| {
            view.update(cx, |v, cx| {
                assert!(v.can_add_long_term());
                v.ask_long_term(cx);
                v.add_long_term(false, cx);
                assert!(v.adding_long_term());
            })
        });
        cx.run_until_parked();
        view.read_with(cx, |v, _| {
            assert!(!v.adding_long_term());
            let e = v.long_term_error().expect("an error");
            assert!(e.starts_with("There was nothing to store."), "{e}");
            assert!(!v.signing_pending());
        });
        // An answer got earlier (here, a certificate) is something to store.
        let mut known = mdedit_core::pdf::Evidence::default();
        let other = mdedit_core::pdf::DigitalId::create(
            "Some Issuer",
            None,
            mdedit_core::pdf::KeyKind::P256,
        )
        .unwrap();
        assert!(known.add_cert(&other.certificate_der()));
        view.update(cx, |v, _| {
            v.signed.gathered.insert(0, known);
        });
        cx.update(|cx| view.update(cx, |v, cx| v.add_long_term(false, cx)));
        cx.run_until_parked();
        view.read_with(cx, |v, _| {
            assert!(v.long_term_error().is_none());
            assert!(v.signing_pending(), "handed to the save");
            let note = v.long_term_note().unwrap();
            assert!(note.contains("were stored"), "{note}");
        });
        let bytes = cx.update(|cx| view.update(cx, |v, cx| v.bytes_to_save(cx).unwrap()));
        assert!(bytes.starts_with(&original), "appended");
        cx.update(|cx| view.update(cx, |v, cx| v.mark_saved(bytes, cx)));
        frames(cx, h);
        assert_eq!(
            status(cx, &view),
            Status::Good {
                trusted: false,
                changed: false,
                note: None,
            },
            "storing validation data is no change"
        );
        // Escape puts the question away.
        cx.update(|cx| {
            view.update(cx, |v, cx| {
                v.ask_long_term(cx);
                assert!(v.cancel_signed(cx));
                assert!(v.long_term_error().is_none() && !v.adding_long_term());
            })
        });
    }

    #[gpui_kit::test]
    fn adding_to_a_signed_document_is_saved_after_the_signature(cx: &mut TestAppContext) {
        let original = signed_fixture("signed-rsa.pdf");
        let (h, view) = open(cx, original.clone());
        cx.update(|cx| {
            view.update(cx, |v, cx| {
                v.add_item(Item::new(0, Kind::Tick, (100., 100.), 20.), cx);
                // Drawing it into the page would break the signature.
                assert!(v.permanent_blocked().is_some());
                v.ask_permanent(cx);
                assert!(!v.ann.confirming, "not even asked");
            })
        });
        let bytes = cx.update(|cx| view.update(cx, |v, cx| v.bytes_to_save(cx).unwrap()));
        assert!(bytes.starts_with(&original), "the signed bytes are kept");
        cx.update(|cx| view.update(cx, |v, cx| v.mark_saved(bytes, cx)));
        frames(cx, h);
        // A comment is a change any signer allows unless they certified.
        assert_eq!(
            status(cx, &view),
            Status::Good {
                trusted: false,
                changed: true,
                note: None,
            }
        );
        assert!(view.read_with(cx, |v, _| v.signatures()[0].later.comments));
    }

    #[gpui_kit::test]
    fn a_locked_document_cant_be_added_to(cx: &mut TestAppContext) {
        let (h, view) = open(cx, signed_fixture("certified-p1.pdf"));
        view.read_with(cx, |v, _| {
            assert_eq!(v.certified(), Some(1));
            assert_eq!(v.tools_blocked(), Some("The signer locked this document"));
        });
        cx.update(|cx| view.update(cx, |v, cx| v.set_tool(Tool::Tick, cx)));
        assert_eq!(view.read_with(cx, |v, _| v.ann.tool), Tool::Select);
        let _ = h;
    }

    #[gpui_kit::test]
    fn comments_on_a_form_only_document_are_asked_about_once(cx: &mut TestAppContext) {
        let (h, view) = open(cx, signed_fixture("certified-p2.pdf"));
        assert_eq!(view.read_with(cx, |v, _| v.certified()), Some(2));
        cx.update(|cx| view.update(cx, |v, cx| v.set_tool(Tool::Tick, cx)));
        frames(cx, h);
        view.read_with(cx, |v, _| {
            assert_eq!(v.ann.tool, Tool::Select, "not until they say yes");
            assert_eq!(v.signed.asking, Some(Tool::Tick));
        });
        // Escape is no.
        keys(cx, h, "escape");
        view.read_with(cx, |v, _| {
            assert_eq!(v.signed.asking, None);
            assert_eq!(v.ann.tool, Tool::Select);
        });
        cx.update(|cx| view.update(cx, |v, cx| v.set_tool(Tool::Tick, cx)));
        cx.update(|cx| view.update(cx, |v, cx| v.allow_comments(cx)));
        assert_eq!(view.read_with(cx, |v, _| v.ann.tool), Tool::Tick);
        // Once said, not asked again in this tab.
        cx.update(|cx| view.update(cx, |v, cx| v.set_tool(Tool::Cross, cx)));
        view.read_with(cx, |v, _| {
            assert_eq!(v.ann.tool, Tool::Cross);
            assert_eq!(v.signed.asking, None);
        });
    }

    #[gpui_kit::test]
    fn the_signed_version_can_be_viewed_and_left(cx: &mut TestAppContext) {
        // Signed, then "Received" drawn into the page by some other app.
        let signed = signed_fixture("signed-rsa.pdf");
        let received = Item::new(
            0,
            Kind::Text {
                text: "Received".into(),
            },
            (300., 300.),
            16.,
        );
        let changed = mdedit_core::pdf::flatten(&Arc::new(signed), &[received]).unwrap();
        let (h, view) = open(cx, changed);
        assert!(
            matches!(status(cx, &view), Status::Bad(_)),
            "the pages changed"
        );
        let page_text = |cx: &mut TestAppContext| {
            view.read_with(cx, |v, _| {
                let t = &v.texts[&0];
                t.text_of(0..t.glyphs.len())
            })
        };
        assert!(page_text(cx).contains("Received"));
        let tick = Item::new(0, Kind::Tick, (100., 100.), 20.);
        cx.update(|cx| view.update(cx, |v, cx| v.add_item(tick.clone(), cx)));

        cx.update(|cx| view.update(cx, |v, cx| v.view_signed(0, cx)));
        frames(cx, h);
        view.read_with(cx, |v, _| {
            assert_eq!(v.viewing_signed(), Some(0));
            assert!(v.tools_blocked().is_some(), "an old version isn't added to");
        });
        assert!(!page_text(cx).contains("Received"), "as it was signed");
        let drawn = cx
            .update_window(h, |_, window, cx| {
                let v = view.read(cx);
                let layout = v.layout().unwrap();
                v.render_items(0, &layout, window, cx).len()
            })
            .unwrap();
        assert_eq!(drawn, 0, "today's items aren't drawn over it");

        keys(cx, h, "escape");
        frames(cx, h);
        assert_eq!(view.read_with(cx, |v, _| v.viewing_signed()), None);
        assert!(page_text(cx).contains("Received"));
        assert_eq!(items(cx, &view), [tick], "nothing lost on the way");
    }

    /// A Digital ID kept in a scratch folder for this test, unlocked with
    /// `password1`.
    pub(crate) fn digital_id(
        cx: &mut TestAppContext,
        name: &str,
    ) -> mdedit_core::digital_ids::StoredId {
        let dir = std::env::temp_dir().join(format!(
            "mdedit-test-ids-{}-{}",
            std::process::id(),
            name.replace(' ', "-")
        ));
        let _ = std::fs::remove_dir_all(&dir);
        cx.update(|cx| crate::state::AppState::set_ids_dir(cx, dir.clone()));
        mdedit_core::digital_ids::IdStore::at(dir)
            .create(name, None, "password1", mdedit_core::pdf::KeyKind::P256)
            .unwrap()
    }

    #[gpui_kit::test]
    fn a_box_is_dragged_or_clicked_for_a_digital_id_signature(cx: &mut TestAppContext) {
        let (h, view) = open(cx, sample_pdf());
        digital_id(cx, "Box Person");
        use_tool(cx, h, &view, Tool::DigitalId);
        assert_eq!(view.read_with(cx, |v, _| v.ann.tool), Tool::DigitalId);
        let (a, b) = (
            on_screen(cx, &view, 0, (100., 150.)),
            on_screen(cx, &view, 0, (340., 230.)),
        );
        drag(cx, h, a, b);
        let rect = view
            .read_with(cx, |v, _| v.sign_dialog_rect())
            .expect("the dialog opens");
        let close = |a: f32, b: f32| (a - b).abs() < 1.;
        assert!(close(rect[0], 100.) && close(rect[1], 150.), "{rect:?}");
        assert!(close(rect[2], 340.) && close(rect[3], 230.), "{rect:?}");
        assert_eq!(view.read_with(cx, |v, _| v.ann.tool), Tool::Select);
        // Escape: no dialog, nothing pending.
        keys(cx, h, "escape");
        assert!(view.read_with(cx, |v, _| v.sign_dialog_rect().is_none()));
        // A click makes a box of the usual size around it.
        use_tool(cx, h, &view, Tool::DigitalId);
        let at = on_screen(cx, &view, 0, (300., 300.));
        click(cx, h, at);
        let rect = view.read_with(cx, |v, _| v.sign_dialog_rect()).unwrap();
        assert!(
            close(rect[2] - rect[0], 220.) && close(rect[3] - rect[1], 66.),
            "{rect:?}"
        );
        assert!(close((rect[0] + rect[2]) / 2., 300.));
        assert!(
            view.read_with(cx, |v, _| v.items_len()) == 0,
            "no item placed"
        );
    }

    #[gpui_kit::test]
    fn signing_with_a_digital_id_saves_a_valid_signature(cx: &mut TestAppContext) {
        let original = sample_pdf();
        let (h, view) = open(cx, original.clone());
        let id = digital_id(cx, "Sam Signer");
        // Something added first: it's saved, then signed with the rest.
        let tick = Item::new(0, Kind::Tick, (100., 100.), 20.);
        cx.update(|cx| view.update(cx, |v, cx| v.add_item(tick.clone(), cx)));
        use_tool(cx, h, &view, Tool::DigitalId);
        let at = on_screen(cx, &view, 0, (300., 300.));
        click(cx, h, at);
        // A wrong password says so, and nothing is signed.
        cx.update_window(h, |_, window, cx| {
            view.update(cx, |v, cx| {
                v.fill_sign_dialog("wrong", false, false, window, cx)
            })
        })
        .unwrap();
        cx.update(|cx| view.update(cx, |v, cx| v.sign_now(false, cx)));
        cx.run_until_parked();
        view.read_with(cx, |v, _| {
            assert_eq!(
                v.sign_dialog_error().as_deref(),
                Some("That password isn't right for this Digital ID.")
            );
            assert!(!v.signing_pending());
        });
        let asked = Rc::new(Cell::new(None));
        let seen = asked.clone();
        let _sub = cx.update(|cx| {
            cx.subscribe(&view, move |_, ev: &PdfEvent, _| {
                if let PdfEvent::Sign { save_as } = ev {
                    seen.set(Some(*save_as));
                }
            })
        });
        cx.update_window(h, |_, window, cx| {
            view.update(cx, |v, cx| {
                v.fill_sign_dialog("password1", false, true, window, cx)
            })
        })
        .unwrap();
        cx.update(|cx| view.update(cx, |v, cx| v.sign_now(false, cx)));
        cx.run_until_parked();
        assert_eq!(asked.get(), Some(false), "the tab is asked to save");
        assert!(view.read_with(cx, |v, _| v.signing_pending()));
        // Remembered until quitting.
        let fp = id.fingerprint().to_string();
        assert!(cx.update(|cx| {
            cx.global::<crate::state::AppState>()
                .unlocked
                .contains_key(&fp)
        }));

        // The save signs.
        let bytes = cx.update(|cx| view.update(cx, |v, cx| v.bytes_to_save(cx).unwrap()));
        assert!(bytes.starts_with(&original));
        cx.update(|cx| view.update(cx, |v, cx| v.mark_saved(bytes.clone(), cx)));
        frames(cx, h);
        let doc = Document::open(Arc::new(bytes.clone()), "").unwrap();
        let sigs = doc.signatures(&bytes);
        assert_eq!(sigs.len(), 1);
        assert_eq!(sigs[0].check, mdedit_core::pdf::Check::Valid);
        assert_eq!(
            doc.items(),
            std::slice::from_ref(&tick),
            "the tick, signed along"
        );
        view.read_with(cx, |v, _| {
            assert!(!v.is_dirty());
            assert!(!v.signing_pending());
            assert_eq!(v.signatures().len(), 1);
        });
        // One's own ID is trusted: the bar is green.
        assert_eq!(
            status(cx, &view),
            Status::Good {
                trusted: true,
                changed: false,
                note: None,
            }
        );
        assert_eq!(items(cx, &view), [tick], "read back as an item");
    }

    #[gpui_kit::test]
    fn locking_when_signing_locks_the_tools(cx: &mut TestAppContext) {
        let (h, view) = open(cx, sample_pdf());
        digital_id(cx, "Lock Smith");
        use_tool(cx, h, &view, Tool::DigitalId);
        let at = on_screen(cx, &view, 0, (300., 300.));
        click(cx, h, at);
        cx.update_window(h, |_, window, cx| {
            view.update(cx, |v, cx| {
                v.fill_sign_dialog("password1", true, false, window, cx)
            })
        })
        .unwrap();
        cx.update(|cx| view.update(cx, |v, cx| v.sign_now(false, cx)));
        cx.run_until_parked();
        let bytes = cx.update(|cx| view.update(cx, |v, cx| v.bytes_to_save(cx).unwrap()));
        cx.update(|cx| view.update(cx, |v, cx| v.mark_saved(bytes, cx)));
        frames(cx, h);
        view.read_with(cx, |v, _| {
            assert_eq!(v.certified(), Some(1));
            assert_eq!(v.tools_blocked(), Some("The signer locked this document"));
        });
        // Not remembered: asked for again next time.
        assert!(cx.update(|cx| cx.global::<crate::state::AppState>().unlocked.is_empty()));
    }

    #[gpui_kit::test]
    fn trusted_time_that_cant_be_had_signs_nothing_and_says_why(cx: &mut TestAppContext) {
        let (h, view) = open(cx, sample_pdf());
        digital_id(cx, "Tess Time");
        let url = crate::timestamp::tests::server(200, b"nonsense".to_vec());
        cx.update(|cx| {
            crate::state::AppState::update_prefs(cx, |p| p.timestamp_server = Some(url))
        });
        use_tool(cx, h, &view, Tool::DigitalId);
        let at = on_screen(cx, &view, 0, (300., 300.));
        click(cx, h, at);
        cx.update_window(h, |_, window, cx| {
            view.update(cx, |v, cx| {
                v.fill_sign_dialog("password1", false, false, window, cx);
                v.ask_trusted_time(true);
                v.sign_now(false, cx);
            })
        })
        .unwrap();
        assert!(view.read_with(cx, |v, _| v.signing_busy()), "working on it");
        // The fake service answers in its own thread: wait for it.
        for _ in 0..200 {
            cx.run_until_parked();
            if !view.read_with(cx, |v, _| v.signing_busy()) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        view.read_with(cx, |v, _| {
            assert!(!v.signing_pending());
            let e = v.sign_dialog_error().expect("an error in the dialog");
            assert!(
                e.starts_with("The timestamp service's reply can't be read."),
                "{e}"
            );
            assert!(
                e.ends_with("untick trusted time to sign without it."),
                "{e}"
            );
        });
        assert!(
            cx.update(|cx| crate::state::AppState::prefs(cx).sign_timestamp),
            "remembered"
        );
        // Unticked, it signs.
        cx.update(|cx| {
            view.update(cx, |v, cx| {
                v.ask_trusted_time(false);
                v.sign_now(false, cx);
            })
        });
        cx.run_until_parked();
        assert!(view.read_with(cx, |v, _| v.signing_pending()));
        let bytes = cx.update(|cx| view.update(cx, |v, cx| v.bytes_to_save(cx).unwrap()));
        let doc = Document::open(Arc::new(bytes.clone()), "").unwrap();
        assert!(doc.signatures(&bytes)[0].timestamp.is_none());
    }

    #[gpui_kit::test]
    fn a_document_changed_while_signing_isnt_saved_signed(cx: &mut TestAppContext) {
        let (h, view) = open(cx, sample_pdf());
        digital_id(cx, "Quick Change");
        use_tool(cx, h, &view, Tool::DigitalId);
        let at = on_screen(cx, &view, 0, (300., 300.));
        click(cx, h, at);
        cx.update_window(h, |_, window, cx| {
            view.update(cx, |v, cx| {
                v.fill_sign_dialog("password1", false, false, window, cx)
            })
        })
        .unwrap();
        cx.update(|cx| view.update(cx, |v, cx| v.sign_now(false, cx)));
        cx.run_until_parked();
        // Something added before the save happened.
        let tick = Item::new(0, Kind::Tick, (50., 50.), 20.);
        cx.update(|cx| view.update(cx, |v, cx| v.add_item(tick, cx)));
        let saved = cx.update(|cx| view.update(cx, |v, cx| v.bytes_to_save(cx)));
        assert_eq!(
            saved.unwrap_err(),
            "The document changed while it was being signed. Sign it again."
        );
        assert!(!view.read_with(cx, |v, _| v.signing_pending()));
    }

    #[gpui_kit::test]
    fn without_a_digital_id_the_dialog_offers_to_set_one_up(cx: &mut TestAppContext) {
        let (h, view) = open(cx, sample_pdf());
        let dir = std::env::temp_dir().join(format!("mdedit-test-noids-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        cx.update(|cx| crate::state::AppState::set_ids_dir(cx, dir));
        use_tool(cx, h, &view, Tool::DigitalId);
        let at = on_screen(cx, &view, 0, (300., 300.));
        click(cx, h, at);
        assert!(view.read_with(cx, |v, _| v.sign_dialog_rect().is_some()));
        cx.update(|cx| view.update(cx, |v, cx| v.sign_now(false, cx)));
        cx.run_until_parked();
        assert_eq!(
            view.read_with(cx, |v, _| v.sign_dialog_error()).as_deref(),
            Some("Add a Digital ID to sign with first.")
        );
    }

    #[test]
    fn a_selection_covers_whole_pages_in_between() {
        let sel = Selection {
            anchor: Pos { page: 3, index: 5 },
            head: Pos { page: 1, index: 2 },
        };
        assert_eq!(sel.on_page(0, 10), None);
        assert_eq!(sel.on_page(1, 10), Some(2..10));
        assert_eq!(sel.on_page(2, 10), Some(0..10));
        assert_eq!(sel.on_page(3, 10), Some(0..5));
        assert_eq!(sel.on_page(4, 10), None);
        let all_of_last = Selection {
            anchor: Pos { page: 0, index: 0 },
            head: Pos {
                page: 0,
                index: usize::MAX,
            },
        };
        assert_eq!(all_of_last.on_page(0, 7), Some(0..7));
    }
}
