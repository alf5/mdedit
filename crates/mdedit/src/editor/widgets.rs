//! Blocks drawn as something other than text: mermaid diagrams, display
//! formulas and images. Each is drawn in place of its source until the
//! caret goes into it; then the source shows, a diagram or formula keeping
//! a live preview under it. Tables are grids, edited in place (`grid.rs`,
//! `table.rs`).

use std::hash::{Hash, Hasher};
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};

use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use mdedit_core::mermaid::{self, Colors, DrawOptions, fontdb};
use mdedit_core::syntax::{DiagramKind, WidgetKind};
use mdedit_core::{math, os};

use super::{EditorEvent, MarkdownEditor};
use crate::theme::{FONT_FILES, MONO_FONT, UI_FONT};
use crate::viewer::Picture as Viewed;
use gpui_kit::component::Icon;
use gpui_kit::component::Sizable as _;
use gpui_kit::component::tooltip::Tooltip;

/// A drawn diagram or formula, or why there isn't one.
pub(crate) type Picture = Result<(Arc<Image>, f32, f32), String>;

/// The diagram renderer's fonts: the app's own, so labels are measured and
/// outlined in the face the rest of the UI uses.
pub(crate) fn fonts() -> Arc<fontdb::Database> {
    static DB: OnceLock<Arc<fontdb::Database>> = OnceLock::new();
    DB.get_or_init(|| {
        let mut db = fontdb::Database::new();
        for f in FONT_FILES {
            db.load_font_data(f.to_vec());
        }
        db.set_sans_serif_family(UI_FONT);
        db.set_monospace_family(MONO_FONT);
        Arc::new(db)
    })
    .clone()
}

fn hash_of(parts: &[&dyn Fn(&mut std::collections::hash_map::DefaultHasher)]) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    for p in parts {
        p(&mut h);
    }
    h.finish()
}

/// A palette's colours as a diagram's, as ZenNotes draws them: shapes on its
/// bg-2 edged in bg-3, lines in grey-1, and its series of accents.
pub(crate) fn diagram_colors(p: &mdedit_core::themes::Palette) -> Colors {
    Colors {
        bg: p.bg,
        fg: p.text,
        muted: p.text_muted,
        line: p.text_muted,
        surface: p.diagram_surface_alt,
        surface_alt: p.bg_soft,
        border: p.border,
        accent: p.accent,
        critical: p.danger,
        series: [
            p.accent,
            p.alert_note,
            p.alert_tip,
            p.alert_important,
            p.alert_warning,
            p.alert_caution,
            p.aqua,
            p.text,
        ],
    }
}

impl MarkdownEditor {
    /// Where the document's relative images are looked up.
    pub fn set_base_dir(&mut self, dir: Option<PathBuf>, cx: &mut Context<Self>) {
        if self.base_dir != dir {
            self.base_dir = dir;
            // Wiki links look for their notes from here.
            self.wiki_index = None;
            self.invalidate();
            cx.notify();
        }
    }

    /// The widget (index into `syntax.widgets`) whose lines hold `pos`.
    pub(crate) fn widget_at(&self, pos: usize) -> Option<usize> {
        let line = self.syntax.line_at(pos);
        self.syntax
            .widgets
            .iter()
            .position(|w| w.lines.contains(&line))
    }

    /// A diagram's picture (drawn by `kind`), or a formula's (`None`).
    fn picture(&mut self, body: &str, kind: Option<DiagramKind>) -> Picture {
        let key = hash_of(&[
            &|h| body.hash(h),
            &|h| kind.hash(h),
            &|h| format!("{:?}", self.style.palette).hash(h),
            &|h| self.style.size.to_bits().hash(h),
        ]);
        if let Some(p) = self.pictures.get(&key) {
            return p.clone();
        }
        let p = match kind {
            Some(kind) => self.draw_diagram(body, kind),
            None => self.draw_math(body),
        };
        if self.pictures.len() > 200 {
            self.pictures.clear();
        }
        self.pictures.insert(key, p.clone());
        p
    }

    fn draw_diagram(&self, body: &str, kind: DiagramKind) -> Picture {
        let p = &self.style.palette;
        let opts = DrawOptions {
            colors: diagram_colors(p),
            font_family: UI_FONT.into(),
            font_family_mono: MONO_FONT.into(),
            fontdb: fonts(),
        };
        let d = match kind {
            DiagramKind::Mermaid => mermaid::draw(body, &opts)?,
            DiagramKind::D2 => mdedit_core::d2::draw(body, p.dark, &opts)?,
            DiagramKind::Plot => {
                let hex = |c: [u8; 4]| format!("#{:02x}{:02x}{:02x}", c[0], c[1], c[2]);
                let colors = mdedit_core::plot::PlotColors {
                    text: hex(p.text),
                    muted: hex(p.text_muted),
                    grid: hex(p.border),
                    series: [
                        p.accent,
                        p.alert_caution,
                        p.alert_tip,
                        p.alert_important,
                        p.alert_warning,
                        p.aqua,
                    ]
                    .map(hex)
                    .to_vec(),
                };
                mdedit_core::plot::draw(body, &colors, &opts)?
            }
        };
        Ok((
            Arc::new(Image::from_bytes(ImageFormat::Svg, d.svg.into_bytes())),
            d.width as f32,
            d.height as f32,
        ))
    }

    fn draw_math(&self, body: &str) -> Picture {
        let p = &self.style.palette;
        // Points to pixels: CSS's 96 / 72.
        let size_pt = self.style.size * 0.75 * 1.15;
        let m = math::draw(
            body,
            true,
            size_pt as f64,
            [p.text[0], p.text[1], p.text[2]],
        )?;
        Ok((
            Arc::new(Image::from_bytes(ImageFormat::Svg, m.svg.into_bytes())),
            m.width_pt as f32 * 4. / 3.,
            m.height_pt as f32 * 4. / 3.,
        ))
    }

    /// The element widget `w` is drawn as, `width` wide at most.
    pub(crate) fn widget_element(
        &mut self,
        w: usize,
        width: Pixels,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let kind = self.syntax.widgets[w].kind.clone();
        let c = self.style.colors.clone();
        match kind {
            // Tables are grids (`grid.rs`); this is one that couldn't be read.
            WidgetKind::Table => div()
                .w(width)
                .py(px(6.))
                .text_color(c.muted)
                .child("This table couldn't be read.")
                .into_any_element(),
            WidgetKind::Diagram { ref body, .. } | WidgetKind::Math { ref body } => {
                let drawn_by = match kind {
                    WidgetKind::Diagram { kind, .. } => Some(kind),
                    _ => None,
                };
                let diagram = drawn_by.is_some();
                let body = body.clone();
                let src = self.text[body.clone()].to_string();
                let start = body.start;
                let editor = cx.entity().downgrade();
                let open = move |_: &MouseDownEvent, window: &mut Window, cx: &mut App| {
                    editor
                        .update(cx, |e, cx| e.reveal_offset(start, window, cx))
                        .ok();
                };
                let group = SharedString::from(format!("picture-{w}"));
                let button = self.view_button(w, &group, cx);
                match self.picture(&src, drawn_by) {
                    Ok((image, w_px, h_px)) if diagram => {
                        let scale = (f32::from(width) / w_px).min(1.0);
                        div()
                            .w(width)
                            .flex()
                            .justify_center()
                            .py(px(self.style.size * 0.5))
                            .cursor_pointer()
                            .on_mouse_down(MouseButton::Left, open)
                            .child(
                                div()
                                    .relative()
                                    .group(group.clone())
                                    .child(img(image).w(px(w_px * scale)).h(px(h_px * scale)))
                                    .children(button),
                            )
                            .into_any_element()
                    }
                    // A formula on a card of its own, as ZenNotes sets it.
                    Ok((image, w_px, h_px)) => {
                        let em = self.style.size;
                        let inner = f32::from(width) - em * 2.2 - 2.;
                        let scale = (inner / w_px).min(1.0);
                        div()
                            .w(width)
                            .py(px(em * 0.5))
                            .cursor_pointer()
                            .on_mouse_down(MouseButton::Left, open)
                            .child(
                                div()
                                    .relative()
                                    .group(group.clone())
                                    .w_full()
                                    .flex()
                                    .justify_center()
                                    .px(px(em * 1.1))
                                    .py(px(em * 0.9))
                                    .rounded(px(12.))
                                    .border_1()
                                    .border_color(c.surface_alt.opacity(0.7))
                                    .bg(c.bg.blend(c.surface.opacity(0.7)))
                                    .child(img(image).w(px(w_px * scale)).h(px(h_px * scale)))
                                    .children(button),
                            )
                            .into_any_element()
                    }
                    Err(e) => div()
                        .w(width)
                        .my(px(6.))
                        .px(px(12.))
                        .py(px(8.))
                        .rounded(px(6.))
                        .border_1()
                        .border_color(c.danger)
                        .text_color(c.danger)
                        .text_sm()
                        .cursor_pointer()
                        .on_mouse_down(MouseButton::Left, open)
                        .child(if diagram {
                            format!("Diagram: {e}")
                        } else {
                            format!("Formula: {e}")
                        })
                        .into_any_element(),
                }
            }
            WidgetKind::Embed { target } => {
                let line = self.syntax.widgets[w].lines.start;
                let start = self.syntax.lines[line].range.start;
                self.embed_element(&target, Some(start), width, cx)
            }
            WidgetKind::Image {
                url,
                alt,
                wiki,
                size,
            } => {
                let remote_waiting;
                let found = self.image_ref(&url, wiki);
                let source: Option<ImageSource> = match found {
                    os::ImageRef::Local(path) => {
                        remote_waiting = false;
                        Some(path.into())
                    }
                    os::ImageRef::Remote(u) if self.allow_remote => {
                        remote_waiting = false;
                        Some(SharedUri::from(u).into())
                    }
                    os::ImageRef::Remote(_) => {
                        remote_waiting = true;
                        None
                    }
                    os::ImageRef::Refused => {
                        remote_waiting = false;
                        None
                    }
                };
                let line = self.syntax.widgets[w].lines.start;
                let start = self.syntax.lines[line].range.start;
                let editor = cx.entity().downgrade();
                let group = SharedString::from(format!("picture-{w}"));
                let button = self.view_button(w, &group, cx);
                let placeholder = {
                    let c = c.clone();
                    let alt = if alt.is_empty() {
                        url.clone()
                    } else {
                        alt.clone()
                    };
                    move || {
                        div()
                            .px(px(10.))
                            .py(px(6.))
                            .rounded(px(5.))
                            .bg(c.code_bg)
                            .text_color(c.muted)
                            .text_sm()
                            .child(if remote_waiting {
                                format!("🖼 {alt} — click to load images from the web")
                            } else {
                                format!("🖼 {alt}")
                            })
                            .into_any_element()
                    }
                };
                div()
                    .w(width)
                    .flex()
                    .items_start()
                    .py(px(8.))
                    .cursor_pointer()
                    .on_mouse_down(MouseButton::Left, move |_, window, cx| {
                        editor
                            .update(cx, |e, cx| {
                                if remote_waiting {
                                    // Asked for: this document's web images load.
                                    e.allow_remote = true;
                                    cx.notify();
                                } else {
                                    e.reveal_offset(start, window, cx);
                                }
                            })
                            .ok();
                    })
                    .child(match source {
                        // In a rounded frame, as ZenNotes shows an image.
                        Some(s) => div()
                            .relative()
                            .group(group.clone())
                            .flex()
                            .rounded(px(14.))
                            .border_1()
                            .border_color(c.surface_alt)
                            .bg(c.bg.opacity(0.94))
                            .child(
                                img(s)
                                    .max_w(width - px(2.))
                                    .when_some(size, |i, (w, h)| {
                                        // A size asked for: that width (no
                                        // wider than the column), its own
                                        // shape unless a height is given too.
                                        let i = i.w(px(w as f32).min(width - px(2.)));
                                        match h {
                                            Some(h) => i.h(px(h as f32)),
                                            None => i,
                                        }
                                    })
                                    .when(size.is_none(), |i| i.max_h(px(560.)))
                                    .rounded(px(13.))
                                    .object_fit(if size.is_some_and(|(_, h)| h.is_some()) {
                                        ObjectFit::Fill
                                    } else {
                                        ObjectFit::ScaleDown
                                    })
                                    .with_fallback(placeholder),
                            )
                            .children(button)
                            .into_any_element(),
                        None => placeholder(),
                    })
                    .into_any_element()
            }
        }
    }

    /// Where an image is: `![[name]]` is found as a wiki link's note is.
    fn image_ref(&mut self, url: &str, wiki: bool) -> os::ImageRef {
        if wiki {
            self.wiki_note(url)
                .map_or(os::ImageRef::Refused, os::ImageRef::Local)
        } else {
            os::resolve_image(url, self.base_dir.as_deref())
        }
    }

    /// The button that opens widget `w` in the viewer: in its top right
    /// corner, seen only while the pointer is over it. None in an embed.
    fn view_button(
        &self,
        w: usize,
        group: &SharedString,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        if self.is_embedded() {
            return None;
        }
        let c = &self.style.colors;
        let editor = cx.entity().downgrade();
        Some(
            div()
                .id(("view-picture", w))
                .absolute()
                .top(px(8.))
                .right(px(8.))
                .size(px(26.))
                .rounded(px(6.))
                .flex()
                .items_center()
                .justify_center()
                .bg(c.bg.opacity(0.92))
                .border_1()
                .border_color(c.surface_alt)
                .text_color(c.muted)
                .opacity(0.)
                .group_hover(group.clone(), |s| s.opacity(1.))
                .hover(|s| s.bg(c.surface))
                .cursor_pointer()
                .tooltip(|window, cx| Tooltip::new("View").build(window, cx))
                // On the press, so the picture under it isn't opened for
                // editing.
                .on_mouse_down(MouseButton::Left, move |_, _, cx| {
                    cx.stop_propagation();
                    editor.update(cx, |e, cx| e.view_picture(w, cx)).ok();
                })
                .child(Icon::new(gpui_kit::assets::IconName::Maximize2).xsmall())
                .into_any_element(),
        )
    }

    /// The document's images, diagrams and formulas, in order, for the
    /// viewer; and where widget `w` is among them.
    pub(crate) fn pictures(&mut self, w: usize) -> (Vec<Viewed>, usize) {
        let mut out = Vec::new();
        let mut at = 0;
        for i in 0..self.syntax.widgets.len() {
            let kind = self.syntax.widgets[i].kind.clone();
            let picture = match kind {
                WidgetKind::Image { url, alt, wiki, .. } => {
                    let name = if alt.trim().is_empty() {
                        url.rsplit(['/', '\\']).next().unwrap_or(&url).to_string()
                    } else {
                        alt
                    };
                    match self.image_ref(&url, wiki) {
                        os::ImageRef::Local(path) => Viewed::Image {
                            source: Resource::Path(path.clone().into()),
                            file: Some(path),
                            name,
                        },
                        os::ImageRef::Remote(u) if self.allow_remote => Viewed::Image {
                            source: Resource::Uri(SharedUri::from(u)),
                            file: None,
                            name,
                        },
                        os::ImageRef::Remote(_) => Viewed::Missing {
                            name,
                            why: "Images from the web aren't loaded for this document. Click \
                                  it in the document to load them."
                                .into(),
                        },
                        os::ImageRef::Refused => Viewed::Missing {
                            name,
                            why: "This image can't be shown.".into(),
                        },
                    }
                }
                WidgetKind::Diagram { body, kind } => {
                    let (name, stem) = match kind {
                        DiagramKind::Mermaid => ("Mermaid diagram", "diagram"),
                        DiagramKind::D2 => ("D2 diagram", "diagram"),
                        DiagramKind::Plot => ("Plot", "plot"),
                    };
                    let src = self.text[body].to_string();
                    drawn(self.picture(&src, Some(kind)), name, stem)
                }
                WidgetKind::Math { body } => {
                    let src = self.text[body].to_string();
                    drawn(self.picture(&src, None), "Formula", "formula")
                }
                _ => continue,
            };
            if i == w {
                at = out.len();
            }
            out.push(picture);
        }
        (out, at)
    }

    /// Open widget `w` in the viewer.
    pub(crate) fn view_picture(&mut self, w: usize, cx: &mut Context<Self>) {
        let (pictures, at) = self.pictures(w);
        if pictures.is_empty() {
            return;
        }
        cx.emit(EditorEvent::View {
            pictures,
            at,
            dir: self.base_dir.clone(),
        });
    }

    /// View Image or Diagram: the one at the caret, else the next after
    /// it, else the first.
    pub(crate) fn view_at_caret(&mut self, cx: &mut Context<Self>) {
        let line = self.syntax.line_at(self.sel.head.min(self.text.len()));
        let is_picture = |k: &WidgetKind| {
            matches!(
                k,
                WidgetKind::Image { .. } | WidgetKind::Diagram { .. } | WidgetKind::Math { .. }
            )
        };
        let widgets = &self.syntax.widgets;
        let found = widgets
            .iter()
            .position(|wd| is_picture(&wd.kind) && wd.lines.contains(&line))
            .or_else(|| {
                widgets
                    .iter()
                    .position(|wd| is_picture(&wd.kind) && wd.lines.start >= line)
            })
            .or_else(|| widgets.iter().position(|wd| is_picture(&wd.kind)));
        match found {
            Some(w) => self.view_picture(w, cx),
            None => cx.emit(EditorEvent::Notice(
                "There are no images or diagrams in this document.".into(),
            )),
        }
    }
}

/// A drawing for the viewer, or why there isn't one.
fn drawn(p: Picture, name: &str, stem: &'static str) -> Viewed {
    match p {
        Ok((svg, width, height)) => Viewed::Drawn {
            svg,
            width,
            height,
            name: name.into(),
            stem,
        },
        Err(why) => Viewed::Missing {
            name: name.into(),
            why,
        },
    }
}
