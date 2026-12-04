//! The picture viewer: an image, diagram or formula from a document, over
//! the whole window, to zoom and pan. The arrow keys step through the
//! document's others; it can copy the picture or save it to a file.
//!
//! Diagrams and formulas are SVG. GPUI draws an SVG at twice its size once,
//! which blurs when zoomed further, so past that the part in view is drawn
//! again at the zoom, in the background, and laid over it. Images are shown
//! from their own pixels.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::notification::Notification;
use gpui_kit::component::{ActiveTheme as _, Disableable as _, Sizable as _, WindowExt as _};
use gpui_kit::*;
use resvg::{tiny_skia, usvg};

use crate::actions::*;

/// The toolbar's height.
const BAR: f32 = 44.;
/// Space kept around a picture fitted to the window.
const MARGIN: f32 = 32.;
const MIN_ZOOM: f32 = 0.05;
const MAX_ZOOM: f32 = 16.;
/// One step of the zoom buttons, keys and mouse wheel.
const STEP: f32 = 1.25;
/// How many lines GPUI reports for one wheel notch: 3 on Linux and
/// Windows, where it follows the system's lines-per-notch, about 1 on macOS.
#[cfg(target_os = "macos")]
const LINES_PER_NOTCH: f32 = 1.;
#[cfg(not(target_os = "macos"))]
const LINES_PER_NOTCH: f32 = 3.;
/// The most pixels drawn at once for a sharp diagram.
const MAX_SHARP: f32 = 8192.;

/// One thing to view.
#[derive(Clone)]
pub enum Picture {
    /// An image, from a file or the web.
    Image {
        source: Resource,
        /// Its file, when it's on this computer.
        file: Option<PathBuf>,
        name: String,
    },
    /// A diagram or formula, drawn as SVG, `width` by `height` at 100%.
    Drawn {
        svg: Arc<Image>,
        width: f32,
        height: f32,
        name: String,
        /// What its file is called when saved, without the extension.
        stem: &'static str,
    },
    /// Why it can't be shown.
    Missing { name: String, why: String },
}

impl Picture {
    fn name(&self) -> &str {
        match self {
            Picture::Image { name, .. }
            | Picture::Drawn { name, .. }
            | Picture::Missing { name, .. } => name,
        }
    }
}

pub enum ViewerEvent {
    Close,
}

/// Where things went in the last frame, for the mouse.
#[derive(Clone, Copy)]
struct Layout {
    /// The space below the toolbar.
    area: Bounds<Pixels>,
    /// The picture's size at 100%.
    natural: Size<f32>,
    scale: f32,
}

impl Layout {
    fn center(&self) -> Point<Pixels> {
        self.area.center()
    }
}

/// A part of a picture, in its own units (100% pixels).
#[derive(Clone, Copy, Debug, PartialEq)]
struct Part {
    x: f32,
    y: f32,
    w: f32,
    h: f32,
}

impl Part {
    fn contains(&self, o: &Part) -> bool {
        o.x >= self.x - 0.5
            && o.y >= self.y - 0.5
            && o.x + o.w <= self.x + self.w + 0.5
            && o.y + o.h <= self.y + self.h + 0.5
    }
}

/// A part of a diagram drawn sharp at one zoom.
struct Sharp {
    at: usize,
    scale: f32,
    part: Part,
    image: Arc<RenderImage>,
}

struct Drag {
    from: Point<Pixels>,
    offset: Point<Pixels>,
    /// It started on the picture (a pan), not beside it (which closes).
    on_picture: bool,
    moved: bool,
}

pub struct Viewer {
    pictures: Vec<Picture>,
    at: usize,
    /// None shows the picture whole: as it opened, or filling the window.
    zoom: Option<f32>,
    /// Fill the window when zoom is None, even past 100%: Fit asks for
    /// this; opening shows a small picture at its own size.
    fill: bool,
    /// Where the picture's middle is, from the middle of the space.
    offset: Point<Pixels>,
    drag: Option<Drag>,
    layout: Option<Layout>,
    sharp: Option<Sharp>,
    drawing: bool,
    /// Sharp drawings replaced, to let go of in the next frame: GPUI keeps
    /// drawn pixels until told.
    to_drop: Vec<Arc<RenderImage>>,
    /// Where Save As starts: the document's folder.
    dir: Option<PathBuf>,
    pub focus: FocusHandle,
}

impl EventEmitter<ViewerEvent> for Viewer {}

impl Focusable for Viewer {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl Viewer {
    pub fn new(
        pictures: Vec<Picture>,
        at: usize,
        dir: Option<PathBuf>,
        cx: &mut Context<Self>,
    ) -> Self {
        let at = at.min(pictures.len().saturating_sub(1));
        Viewer {
            pictures,
            at,
            zoom: None,
            fill: false,
            offset: Point::default(),
            drag: None,
            layout: None,
            sharp: None,
            drawing: false,
            to_drop: Vec::new(),
            dir,
            focus: cx.focus_handle(),
        }
    }

    /// Which picture is shown, of how many, its name, and the zoom asked
    /// for (None: fitted).
    #[cfg(test)]
    pub fn shown(&self) -> (usize, usize, String, Option<f32>) {
        let name = self.picture().map_or("", Picture::name).to_string();
        (self.at, self.pictures.len(), name, self.zoom)
    }

    /// The scale last drawn at.
    #[cfg(test)]
    pub fn scale(&self) -> Option<f32> {
        self.layout.map(|l| l.scale)
    }

    fn picture(&self) -> Option<&Picture> {
        self.pictures.get(self.at)
    }

    /// The picture's size at 100%, once known; why not, if it can't be.
    fn natural(&self, window: &mut Window, cx: &mut App) -> Result<Option<Size<f32>>, String> {
        match self.picture() {
            None => Err("Nothing to show.".into()),
            Some(Picture::Drawn { width, height, .. }) => Ok(Some(size(*width, *height))),
            Some(Picture::Missing { why, .. }) => Err(why.clone()),
            Some(Picture::Image { source, .. }) => {
                match window.use_asset::<ImgResourceLoader>(source, cx) {
                    None => Ok(None),
                    Some(Ok(image)) => {
                        let s = image.size(0);
                        Ok(Some(size(s.width.0 as f32, s.height.0 as f32)))
                    }
                    Some(Err(e)) => Err(format!("This image couldn't be read ({e}).")),
                }
            }
        }
    }

    /// The scale that shows the whole picture in `area`. When it opens
    /// (`fill` false) that stops at 100% for an image, whose pixels would
    /// only grow, and at 200% for a drawing; Fit fills the space.
    fn fit(&self, area: Bounds<Pixels>, natural: Size<f32>) -> f32 {
        let most = match self.picture() {
            _ if self.fill => MAX_ZOOM,
            Some(Picture::Drawn { .. }) => 2.,
            _ => 1.,
        };
        let w = (f32::from(area.size.width) - 2. * MARGIN).max(1.) / natural.width.max(1.);
        let h = (f32::from(area.size.height) - 2. * MARGIN).max(1.) / natural.height.max(1.);
        w.min(h).min(most).max(MIN_ZOOM)
    }

    /// The picture's place at `scale`.
    fn placed(&self, l: &Layout, scale: f32) -> Bounds<Pixels> {
        let s = size(px(l.natural.width * scale), px(l.natural.height * scale));
        let c = l.center() + self.offset;
        Bounds::new(c - point(s.width / 2., s.height / 2.), s)
    }

    /// Keep the picture from being pushed out of view: one smaller than the
    /// space stays in the middle.
    fn clamp(&mut self, l: &Layout, scale: f32) {
        let slack = |pic: f32, room: f32| ((pic - room) / 2. + MARGIN).max(0.);
        let sx = slack(l.natural.width * scale, f32::from(l.area.size.width));
        let sy = slack(l.natural.height * scale, f32::from(l.area.size.height));
        let fits_x = l.natural.width * scale <= f32::from(l.area.size.width) - 2. * MARGIN;
        let fits_y = l.natural.height * scale <= f32::from(l.area.size.height) - 2. * MARGIN;
        self.offset.x = if fits_x {
            px(0.)
        } else {
            px(f32::from(self.offset.x).clamp(-sx, sx))
        };
        self.offset.y = if fits_y {
            px(0.)
        } else {
            px(f32::from(self.offset.y).clamp(-sy, sy))
        };
    }

    /// Zoom to `scale`, keeping the point under `around` where it is.
    fn zoom_to(&mut self, scale: f32, around: Option<Point<Pixels>>, cx: &mut Context<Self>) {
        let Some(l) = self.layout else { return };
        let new = scale.clamp(MIN_ZOOM, MAX_ZOOM);
        let around = around.unwrap_or_else(|| l.center());
        let c = l.center() + self.offset;
        let k = new / l.scale;
        let c2 = around - (around - c) * k;
        self.offset = c2 - l.center();
        self.zoom = Some(new);
        self.clamp(&l, new);
        self.layout = Some(Layout { scale: new, ..l });
        cx.notify();
    }

    fn zoom_by(&mut self, factor: f32, around: Option<Point<Pixels>>, cx: &mut Context<Self>) {
        if let Some(l) = self.layout {
            self.zoom_to(l.scale * factor, around, cx);
        }
    }

    fn fit_window(&mut self, cx: &mut Context<Self>) {
        self.zoom = None;
        self.fill = true;
        self.offset = Point::default();
        cx.notify();
    }

    fn go(&mut self, by: isize, cx: &mut Context<Self>) {
        let to = self.at as isize + by;
        if to < 0 || to as usize >= self.pictures.len() {
            return;
        }
        self.at = to as usize;
        self.zoom = None;
        self.fill = false;
        self.offset = Point::default();
        if let Some(old) = self.sharp.take() {
            self.to_drop.push(old.image);
        }
        self.layout = None;
        cx.notify();
    }

    fn close(&mut self, cx: &mut Context<Self>) {
        cx.emit(ViewerEvent::Close);
    }

    /// Let go of the drawings it made, as it closes.
    pub fn release(&mut self, window: &mut Window, cx: &mut App) {
        let sharp = self.sharp.take().map(|s| s.image);
        for image in self.to_drop.drain(..).chain(sharp) {
            cx.drop_image(image, Some(window));
        }
    }

    /// The picture as a PNG: a drawing at twice its size, an image at its
    /// own.
    fn png(&self, window: &mut Window, cx: &mut App) -> Result<Vec<u8>, String> {
        match self.picture() {
            Some(Picture::Drawn {
                svg, width, height, ..
            }) => {
                let rgba = draw_svg(svg.bytes(), *width, *height, 2., None)
                    .ok_or("It couldn't be drawn.")?;
                encode_png(rgba.width(), rgba.height(), rgba.into_raw())
            }
            Some(Picture::Image { source, .. }) => {
                match window.use_asset::<ImgResourceLoader>(source, cx) {
                    Some(Ok(image)) => {
                        let s = image.size(0);
                        let mut bytes = image.as_bytes(0).ok_or("It has no pixels.")?.to_vec();
                        for px in bytes.as_chunks_mut::<4>().0 {
                            px.swap(0, 2);
                        }
                        encode_png(s.width.0 as u32, s.height.0 as u32, bytes)
                    }
                    Some(Err(e)) => Err(e.to_string()),
                    None => Err("It hasn't loaded yet.".into()),
                }
            }
            Some(Picture::Missing { why, .. }) => Err(why.clone()),
            None => Err("Nothing to copy.".into()),
        }
    }

    fn copy(&mut self, _: &ViewerCopy, window: &mut Window, cx: &mut Context<Self>) {
        match self.png(window, cx) {
            Ok(png) => {
                cx.write_to_clipboard(ClipboardItem::new_image(&Image::from_bytes(
                    ImageFormat::Png,
                    png,
                )));
                window.push_notification(Notification::success("Copied the picture."), cx);
            }
            Err(e) => {
                window.push_notification(Notification::error(format!("Couldn't copy it: {e}")), cx)
            }
        }
    }

    fn save(&mut self, _: &ViewerSave, window: &mut Window, cx: &mut Context<Self>) {
        let Some(picture) = self.picture().cloned() else {
            return;
        };
        // What it's saved as, and what's written for a path chosen.
        let (name, png) = match &picture {
            Picture::Missing { why, .. } => {
                window
                    .push_notification(Notification::error(format!("Couldn't save it: {why}")), cx);
                return;
            }
            Picture::Drawn { stem, .. } => (format!("{stem}.svg"), None),
            Picture::Image {
                file: Some(file), ..
            } => (
                file.file_name()
                    .map_or("image".into(), |n| n.to_string_lossy().into_owned()),
                None,
            ),
            // From the web: what was shown, as a PNG.
            Picture::Image { source, .. } => {
                let stem = match source {
                    Resource::Uri(u) => web_stem(u.as_ref()),
                    _ => "image".to_string(),
                };
                match self.png(window, cx) {
                    Ok(png) => (format!("{stem}.png"), Some(png)),
                    Err(e) => {
                        window.push_notification(
                            Notification::error(format!("Couldn't save it: {e}")),
                            cx,
                        );
                        return;
                    }
                }
            }
        };
        let dir = self
            .dir
            .clone()
            .or_else(dirs::picture_dir)
            .or_else(dirs::home_dir)
            .unwrap_or_else(|| PathBuf::from("."));
        let rx = cx.prompt_for_new_path(&dir, Some(&name));
        cx.spawn_in(window, async move |_, cx| {
            let Ok(Ok(Some(out))) = rx.await else { return };
            let result = write_picture(&picture, png, &out);
            cx.update(|window, cx| match result {
                Ok(()) => window.push_notification(
                    Notification::success(format!("Saved {}", out.display())),
                    cx,
                ),
                Err(e) => window
                    .push_notification(Notification::error(format!("Couldn't save it: {e}")), cx),
            })
            .ok();
        })
        .detach();
    }

    /// Draw the part of a diagram in view sharp at the zoom, in the
    /// background, unless that's already drawn or being drawn.
    fn sharpen(
        &mut self,
        pic: Bounds<Pixels>,
        l: &Layout,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        let Some(Picture::Drawn {
            svg, width, height, ..
        }) = self.picture()
        else {
            return;
        };
        let (svg, width, height) = (svg.clone(), *width, *height);
        let sf = window.scale_factor();
        if l.scale * sf <= 1.9 {
            return;
        }
        let Some(seen) = intersect(pic, l.area) else {
            return;
        };
        let s = l.scale;
        let need = Part {
            x: f32::from(seen.origin.x - pic.origin.x) / s,
            y: f32::from(seen.origin.y - pic.origin.y) / s,
            w: f32::from(seen.size.width) / s,
            h: f32::from(seen.size.height) / s,
        };
        let have = self
            .sharp
            .as_ref()
            .is_some_and(|sh| sh.at == self.at && sh.scale == s && sh.part.contains(&need));
        if have || self.drawing {
            return;
        }
        // A margin around what's in view, so a little panning needs no
        // redraw; none if that would be too big to draw.
        let grow = |m: f32| {
            let x = (need.x - need.w * m).max(0.);
            let y = (need.y - need.h * m).max(0.);
            Part {
                x,
                y,
                w: (need.x + need.w * (1. + m)).min(width) - x,
                h: (need.y + need.h * (1. + m)).min(height) - y,
            }
        };
        let k = s * sf;
        let Some(part) = [grow(0.25), need]
            .into_iter()
            .find(|p| p.w * k <= MAX_SHARP && p.h * k <= MAX_SHARP)
        else {
            return;
        };
        self.drawing = true;
        let bytes = svg.bytes().to_vec();
        let at = self.at;
        let work = cx.background_spawn(async move {
            draw_svg(&bytes, width, height, k, Some(part)).and_then(|rgba| {
                let mut raw = rgba.into_raw();
                for px in raw.as_chunks_mut::<4>().0 {
                    px.swap(0, 2);
                }
                let (w, h) = ((part.w * k).ceil() as u32, (part.h * k).ceil() as u32);
                let buffer = image::RgbaImage::from_raw(w.max(1), h.max(1), raw)?;
                Some(Arc::new(RenderImage::new(vec![image::Frame::new(buffer)])))
            })
        });
        cx.spawn(async move |this, cx| {
            let image = work.await;
            this.update(cx, |v, cx| {
                v.drawing = false;
                if let Some(image) = image {
                    if v.at == at {
                        let new = Sharp {
                            at,
                            scale: s,
                            part,
                            image,
                        };
                        if let Some(old) = v.sharp.replace(new) {
                            v.to_drop.push(old.image);
                        }
                    } else {
                        v.to_drop.push(image);
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn on_wheel(&mut self, e: &ScrollEvent, _: &mut Window, cx: &mut Context<Self>) {
        match e.delta {
            // A mouse wheel zooms, a notch as far as a click on + or -.
            ScrollDelta::Lines(d) => {
                self.zoom_by(STEP.powf(d.y / LINES_PER_NOTCH), Some(e.position), cx)
            }
            // A trackpad pans, or zooms with Ctrl/Cmd held (as a pinch
            // arrives on some systems).
            ScrollDelta::Pixels(d) if e.modifiers.platform || e.modifiers.control => {
                self.zoom_by((f32::from(d.y) / 200.).exp(), Some(e.position), cx)
            }
            ScrollDelta::Pixels(d) => {
                if let Some(l) = self.layout {
                    self.offset += d;
                    self.clamp(&l, l.scale);
                    cx.notify();
                }
            }
        }
    }

    fn on_down(&mut self, e: &MouseDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        window.focus(&self.focus, cx);
        let Some(l) = self.layout else { return };
        let on_picture = self.placed(&l, l.scale).contains(&e.position);
        if e.click_count == 2 && on_picture {
            // Double-click: between 100% and filling the window.
            if (l.scale - 1.).abs() < 1e-3 {
                self.fit_window(cx);
            } else {
                self.zoom_to(1., Some(e.position), cx);
            }
            self.drag = None;
            return;
        }
        self.drag = Some(Drag {
            from: e.position,
            offset: self.offset,
            on_picture,
            moved: false,
        });
        cx.notify();
    }

    fn on_move(&mut self, e: &MouseMoveEvent, _: &mut Window, cx: &mut Context<Self>) {
        let Some(l) = self.layout else { return };
        let Some(d) = &mut self.drag else { return };
        if e.pressed_button != Some(MouseButton::Left) {
            self.drag = None;
            cx.notify();
            return;
        }
        let by = e.position - d.from;
        if f32::from(by.x).abs() + f32::from(by.y).abs() > 3. {
            d.moved = true;
        }
        if d.on_picture {
            self.offset = d.offset + by;
            self.clamp(&l, l.scale);
            cx.notify();
        }
    }

    fn on_up(&mut self, _: &MouseUpEvent, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(d) = self.drag.take() {
            // A click beside the picture closes the viewer.
            if !d.on_picture && !d.moved {
                self.close(cx);
            }
            cx.notify();
        }
    }

    fn render_bar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let (bg, border, muted) = (theme.background, theme.border, theme.muted_foreground);
        let n = self.pictures.len();
        let name = self.picture().map_or("", Picture::name).to_string();
        let zoom = self.layout.map_or(1., |l| l.scale);
        let shown = !matches!(self.picture(), Some(Picture::Missing { .. }) | None);
        let icon = |id: &'static str, icon: IconName, tip: &'static str| {
            Button::new(id).ghost().small().icon(icon).tooltip(tip)
        };
        div()
            .absolute()
            .top_0()
            .left_0()
            .right_0()
            .h(px(BAR))
            .px(px(12.))
            .flex()
            .items_center()
            .gap(px(4.))
            .bg(bg)
            .border_b_1()
            .border_color(border)
            .occlude()
            .child(
                icon("viewer-prev", IconName::ChevronLeft, "Previous (←)")
                    .disabled(self.at == 0)
                    .on_click(cx.listener(|v, _, _, cx| v.go(-1, cx))),
            )
            .child(
                div()
                    .text_sm()
                    .text_color(muted)
                    .min_w(px(48.))
                    .flex()
                    .justify_center()
                    .child(format!("{} of {n}", self.at + 1)),
            )
            .child(
                icon("viewer-next", IconName::ChevronRight, "Next (→)")
                    .disabled(self.at + 1 >= n)
                    .on_click(cx.listener(|v, _, _, cx| v.go(1, cx))),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .px(px(8.))
                    .truncate()
                    .font_weight(FontWeight::MEDIUM)
                    .child(name),
            )
            .child(
                icon("viewer-zoom-out", IconName::ZoomOut, "Zoom Out (−)")
                    .disabled(!shown)
                    .on_click(cx.listener(|v, _, _, cx| v.zoom_by(1. / STEP, None, cx))),
            )
            .child(
                Button::new("viewer-zoom")
                    .ghost()
                    .small()
                    .disabled(!shown)
                    .label(format!("{:.0}%", zoom * 100.))
                    .tooltip("Actual Size (1)")
                    .on_click(cx.listener(|v, _, _, cx| v.zoom_to(1., None, cx))),
            )
            .child(
                icon("viewer-zoom-in", IconName::ZoomIn, "Zoom In (+)")
                    .disabled(!shown)
                    .on_click(cx.listener(|v, _, _, cx| v.zoom_by(STEP, None, cx))),
            )
            .child(
                icon("viewer-fit", IconName::Scan, "Fit to Window (0)")
                    .disabled(!shown)
                    .on_click(cx.listener(|v, _, _, cx| v.fit_window(cx))),
            )
            .child(div().w(px(1.)).h(px(20.)).mx(px(6.)).bg(border))
            .child(
                icon("viewer-copy", IconName::Copy, "Copy Image")
                    .disabled(!shown)
                    .on_click(cx.listener(|v, _, window, cx| v.copy(&ViewerCopy, window, cx))),
            )
            .child(
                icon("viewer-save", IconName::Download, "Save As…")
                    .disabled(!shown)
                    .on_click(cx.listener(|v, _, window, cx| v.save(&ViewerSave, window, cx))),
            )
            .child(
                icon("viewer-close", IconName::X, "Close (Esc)")
                    .on_click(cx.listener(|v, _, _, cx| v.close(cx))),
            )
    }
}

impl Render for Viewer {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        for image in self.to_drop.drain(..) {
            cx.drop_image(image, Some(window));
        }
        let theme = cx.theme();
        let (bg, muted) = (theme.background, theme.muted_foreground);
        let vp = window.viewport_size();
        let area = Bounds::new(
            point(px(0.), px(BAR)),
            size(vp.width, (vp.height - px(BAR)).max(px(1.))),
        );
        let natural = self.natural(window, cx);
        let mut body: Vec<AnyElement> = Vec::new();
        match natural {
            Ok(Some(natural)) => {
                let fit = self.fit(area, natural);
                let scale = self.zoom.unwrap_or(fit);
                let l = Layout {
                    area,
                    natural,
                    scale,
                };
                self.clamp(&l, scale);
                self.layout = Some(l);
                let pic = self.placed(&l, scale);
                let panning = self.drag.as_ref().is_some_and(|d| d.on_picture);
                let shown: AnyElement = match self.picture() {
                    Some(Picture::Image { source, .. }) => {
                        img(ImageSource::Resource(source.clone()))
                            .size_full()
                            .object_fit(ObjectFit::Fill)
                            .into_any_element()
                    }
                    Some(Picture::Drawn { svg, .. }) => img(svg.clone())
                        .size_full()
                        .object_fit(ObjectFit::Fill)
                        .into_any_element(),
                    _ => div().into_any_element(),
                };
                body.push(
                    div()
                        .absolute()
                        .left(pic.origin.x)
                        .top(pic.origin.y)
                        .w(pic.size.width)
                        .h(pic.size.height)
                        .cursor(if panning {
                            CursorStyle::ClosedHand
                        } else {
                            CursorStyle::OpenHand
                        })
                        .child(shown)
                        .into_any_element(),
                );
                self.sharpen(pic, &l, window, cx);
                if let Some(sh) = &self.sharp
                    && sh.at == self.at
                    && sh.scale == scale
                {
                    let p = sh.part;
                    body.push(
                        div()
                            .absolute()
                            .left(pic.origin.x + px(p.x * scale))
                            .top(pic.origin.y + px(p.y * scale))
                            .w(px(p.w * scale))
                            .h(px(p.h * scale))
                            .child(
                                img(ImageSource::Render(sh.image.clone()))
                                    .size_full()
                                    .object_fit(ObjectFit::Fill),
                            )
                            .into_any_element(),
                    );
                }
            }
            Ok(None) => {
                self.layout = None;
                body.push(message("Loading…", muted, area));
            }
            Err(why) => {
                self.layout = None;
                body.push(message(&why, muted, area));
            }
        }
        div()
            .id("picture-viewer")
            .key_context("ImageViewer")
            .track_focus(&self.focus)
            .absolute()
            .top_0()
            .left_0()
            .size_full()
            .bg(bg.opacity(0.97))
            .occlude()
            .on_action(cx.listener(|v, _: &ViewerClose, _, cx| v.close(cx)))
            .on_action(cx.listener(|v, _: &ViewerPrev, _, cx| v.go(-1, cx)))
            .on_action(cx.listener(|v, _: &ViewerNext, _, cx| v.go(1, cx)))
            .on_action(cx.listener(|v, _: &ViewerZoomIn, _, cx| v.zoom_by(STEP, None, cx)))
            .on_action(cx.listener(|v, _: &ViewerZoomOut, _, cx| v.zoom_by(1. / STEP, None, cx)))
            .on_action(cx.listener(|v, _: &ViewerFit, _, cx| v.fit_window(cx)))
            .on_action(cx.listener(|v, _: &ViewerActualSize, _, cx| v.zoom_to(1., None, cx)))
            .on_action(cx.listener(Self::copy))
            .on_action(cx.listener(Self::save))
            .on_scroll(cx.listener(Self::on_wheel))
            .on_pinch(
                cx.listener(|v, e: &PinchEvent, _, cx| {
                    v.zoom_by(1. + e.delta, Some(e.position), cx)
                }),
            )
            .on_mouse_down(MouseButton::Left, cx.listener(Self::on_down))
            .on_mouse_move(cx.listener(Self::on_move))
            .on_mouse_up(MouseButton::Left, cx.listener(Self::on_up))
            .children(body)
            .child(self.render_bar(cx))
    }
}

fn message(text: &str, color: Hsla, area: Bounds<Pixels>) -> AnyElement {
    div()
        .absolute()
        .left(area.origin.x)
        .top(area.origin.y)
        .w(area.size.width)
        .h(area.size.height)
        .flex()
        .items_center()
        .justify_center()
        .px(px(MARGIN))
        .text_color(color)
        .child(text.to_string())
        .into_any_element()
}

fn intersect(a: Bounds<Pixels>, b: Bounds<Pixels>) -> Option<Bounds<Pixels>> {
    let x0 = a.left().max(b.left());
    let y0 = a.top().max(b.top());
    let x1 = a.right().min(b.right());
    let y1 = a.bottom().min(b.bottom());
    (x1 > x0 && y1 > y0).then(|| Bounds::new(point(x0, y0), size(x1 - x0, y1 - y0)))
}

/// Draw an SVG `width` by `height` at 100%, `k` device pixels to each of
/// those, whole or only `part` of it: straight (not premultiplied) RGBA.
fn draw_svg(
    bytes: &[u8],
    width: f32,
    height: f32,
    k: f32,
    part: Option<Part>,
) -> Option<image::RgbaImage> {
    let options = usvg::Options {
        fontdb: crate::editor::widgets::fonts(),
        ..Default::default()
    };
    let tree = usvg::Tree::from_data(bytes, &options).ok()?;
    let part = part.unwrap_or(Part {
        x: 0.,
        y: 0.,
        w: width,
        h: height,
    });
    let (w, h) = ((part.w * k).ceil() as u32, (part.h * k).ceil() as u32);
    let mut pixmap = tiny_skia::Pixmap::new(w.max(1), h.max(1))?;
    // SVG units to 100% pixels (they should be the same), then to device
    // pixels, less the part's corner.
    let ax = k * width / tree.size().width().max(1e-3);
    let ay = k * height / tree.size().height().max(1e-3);
    let transform = tiny_skia::Transform::from_row(ax, 0., 0., ay, -part.x * k, -part.y * k);
    resvg::render(&tree, transform, &mut pixmap.as_mut());
    let mut raw = pixmap.take();
    for px in raw.as_chunks_mut::<4>().0 {
        let a = px[3];
        if a > 0 && a < 255 {
            for c in &mut px[..3] {
                *c = ((*c as u32 * 255 + a as u32 / 2) / a as u32).min(255) as u8;
            }
        }
    }
    image::RgbaImage::from_raw(w.max(1), h.max(1), raw)
}

fn encode_png(width: u32, height: u32, rgba: Vec<u8>) -> Result<Vec<u8>, String> {
    let image = image::RgbaImage::from_raw(width, height, rgba).ok_or("It has no pixels.")?;
    let mut out = std::io::Cursor::new(Vec::new());
    image
        .write_to(&mut out, image::ImageFormat::Png)
        .map_err(|e| e.to_string())?;
    Ok(out.into_inner())
}

/// A name for an image from the web: the last part of its address, without
/// its extension.
fn web_stem(url: &str) -> String {
    let path = url.split(['?', '#']).next().unwrap_or(url);
    let last = path.rsplit('/').find(|s| !s.is_empty()).unwrap_or("image");
    let stem = Path::new(last)
        .file_stem()
        .map_or("image".into(), |s| s.to_string_lossy().into_owned());
    let clean: String = stem
        .chars()
        .filter(|c| c.is_alphanumeric() || matches!(c, '-' | '_' | '.' | ' '))
        .collect();
    if clean.trim().is_empty() || clean.contains("://") {
        "image".into()
    } else {
        clean
    }
}

/// Write `picture` to `out`: an image's own file copied, a drawing as SVG
/// (or as PNG, at twice its size, if `out` ends in .png), or `png`.
fn write_picture(picture: &Picture, png: Option<Vec<u8>>, out: &Path) -> Result<(), String> {
    let bytes = match (picture, png) {
        (_, Some(png)) => png,
        (Picture::Image { file: Some(f), .. }, None) => {
            std::fs::read(f).map_err(|e| e.to_string())?
        }
        (
            Picture::Drawn {
                svg, width, height, ..
            },
            None,
        ) => {
            let png = out
                .extension()
                .is_some_and(|e| e.eq_ignore_ascii_case("png"));
            if png {
                let rgba = draw_svg(svg.bytes(), *width, *height, 2., None)
                    .ok_or("it couldn't be drawn")?;
                encode_png(rgba.width(), rgba.height(), rgba.into_raw())?
            } else {
                svg.bytes().to_vec()
            }
        }
        _ => return Err("there's nothing to save".into()),
    };
    std::fs::write(out, bytes).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::{Part, draw_svg, web_stem, write_picture};

    const SVG: &str = r##"<svg xmlns="http://www.w3.org/2000/svg" width="20" height="10" viewBox="0 0 20 10"><rect x="10" width="10" height="10" fill="#ff0000"/></svg>"##;

    #[test]
    fn a_drawing_is_drawn_whole_or_in_part_at_any_scale() {
        let whole = draw_svg(SVG.as_bytes(), 20., 10., 2., None).unwrap();
        assert_eq!((whole.width(), whole.height()), (40, 20));
        // Left half empty, right half red.
        assert_eq!(whole.get_pixel(5, 10).0[3], 0);
        assert_eq!(whole.get_pixel(35, 10).0, [255, 0, 0, 255]);
        // Only the right half, at 4x: all red.
        let part = Part {
            x: 10.,
            y: 0.,
            w: 10.,
            h: 10.,
        };
        let right = draw_svg(SVG.as_bytes(), 20., 10., 4., Some(part)).unwrap();
        assert_eq!((right.width(), right.height()), (40, 40));
        assert_eq!(right.get_pixel(1, 1).0, [255, 0, 0, 255]);
        assert_eq!(right.get_pixel(38, 38).0, [255, 0, 0, 255]);
    }

    #[test]
    fn a_drawing_saves_as_svg_or_png() {
        let dir = tempfile::tempdir().unwrap();
        let picture = super::Picture::Drawn {
            svg: std::sync::Arc::new(gpui_kit::Image::from_bytes(
                gpui_kit::ImageFormat::Svg,
                SVG.as_bytes().to_vec(),
            )),
            width: 20.,
            height: 10.,
            name: "Mermaid diagram".into(),
            stem: "diagram",
        };
        let svg = dir.path().join("d.svg");
        write_picture(&picture, None, &svg).unwrap();
        assert_eq!(std::fs::read_to_string(&svg).unwrap(), SVG);
        let png = dir.path().join("d.PNG");
        write_picture(&picture, None, &png).unwrap();
        let back = image::load_from_memory(&std::fs::read(&png).unwrap()).unwrap();
        assert_eq!((back.width(), back.height()), (40, 20));
    }

    #[test]
    fn images_from_the_web_are_named_from_their_address() {
        assert_eq!(web_stem("https://x.org/a/cat.jpg?w=2"), "cat");
        assert_eq!(web_stem("https://x.org/a/b/"), "b");
        assert_eq!(web_stem("https://x.org/%2e%2e"), "2e2e");
        assert_eq!(web_stem("https://x.org/.."), "image");
    }
}
