//! Laying out and painting the editor: only the lines on screen are
//! shaped; the rest keep their last measured (or estimated) height so the
//! scroll position adds up.

use gpui_kit::*;
use mdedit_core::prefs::Mode;
use mdedit_core::syntax::LineKind;

use mdedit_core::display::RowWidget;

use super::table::{Control, Drag, RAIL, controls};
use super::{Card, Geometry, HBar, LIST_INDENT, MarkdownEditor, Placed, clip_rect, max, min};
use mdedit_core::display::{self, Role};

const PAD_X: f32 = 32.;
const PAD_TOP: f32 = 28.;

/// Something painted, and the part of the window it shows in when it
/// belongs to a row that scrolls sideways.
type Clipped = (PaintQuad, Option<Bounds<Pixels>>);

/// Run `f` with painting kept inside `clip`, if there is one.
fn masked<R>(
    window: &mut Window,
    clip: Option<Bounds<Pixels>>,
    f: impl FnOnce(&mut Window) -> R,
) -> R {
    window.with_content_mask(clip.map(|bounds| ContentMask { bounds }), f)
}

fn paint_clipped(window: &mut Window, quads: &[Clipped]) {
    for (q, clip) in quads {
        masked(window, *clip, |window| window.paint_quad(q.clone()));
    }
}

/// Lucide's text-wrap icon, 13 pixels across round `center`: two lines,
/// the lower one curling back under itself. Struck through when `on` is
/// false.
fn paint_wrap_icon(window: &mut Window, center: Point<Pixels>, on: bool, ink: Hsla) {
    let s = 13. / 24.;
    let at = |x: f32, y: f32| center + point(px((x - 12.) * s), px((y - 12.) * s));
    let mut path = PathBuilder::stroke(px(1.3));
    path.move_to(at(3., 5.));
    path.line_to(at(21., 5.));
    path.move_to(at(3., 12.));
    path.line_to(at(17.5, 12.));
    // Half a circle down the right, as two quarters.
    let k = 0.5523 * 3.5;
    path.cubic_bezier_to(at(21., 15.5), at(17.5 + k, 12.), at(21., 15.5 - k));
    path.cubic_bezier_to(at(17.5, 19.), at(21., 15.5 + k), at(17.5 + k, 19.));
    path.line_to(at(13., 19.));
    path.move_to(at(16., 16.));
    path.line_to(at(13., 19.));
    path.line_to(at(16., 22.));
    path.move_to(at(3., 19.));
    path.line_to(at(9., 19.));
    if !on {
        path.move_to(at(2., 2.));
        path.line_to(at(22., 22.));
    }
    if let Ok(path) = path.build() {
        window.paint_path(path, ink);
    }
}

pub(crate) struct EditorElement {
    editor: Entity<MarkdownEditor>,
}

impl EditorElement {
    pub fn new(editor: Entity<MarkdownEditor>) -> Self {
        EditorElement { editor }
    }
}

pub(crate) struct Frame {
    lines: Vec<Placed>,
    /// Each line's clip, for those that scroll sideways.
    clips: Vec<Option<Bounds<Pixels>>>,
    widgets: Vec<(AnyElement, Option<Bounds<Pixels>>)>,
    rects: Vec<(Bounds<Pixels>, Hsla)>,
    caret: Option<Bounds<Pixels>>,
    thumb: Option<Bounds<Pixels>>,
    hitbox: Hitbox,
    caret_color: Hsla,
    thumb_color: Hsla,
    /// Cards, quote bars, rules, list guides and inline code's chips: what
    /// goes behind the text.
    deco: Vec<Clipped>,
    tasks: Vec<Task>,
    /// Code blocks' copy buttons and language buttons, and the header row
    /// each belongs to; and their wrap buttons, with whether the block
    /// wraps.
    copy: Vec<(Bounds<Pixels>, Hitbox, usize)>,
    langs: Vec<(Bounds<Pixels>, Hitbox, usize)>,
    wraps: Vec<(Bounds<Pixels>, Hitbox, usize, bool)>,
    /// The scrollbars of the blocks that scroll sideways.
    bars: Vec<(HBar, Hitbox)>,
    copy_ink: Hsla,
    copy_hover: Hsla,
    /// The block just copied, and its button's colour for that moment.
    copied: Option<usize>,
    copied_ink: Hsla,
    /// Tables: what goes under the text (header, caret cell) and over it
    /// (rules, borders, the hover controls).
    under: Vec<Clipped>,
    over: Vec<Clipped>,
    /// Pointer shapes over the table controls, and for a drag in progress.
    cursors: Vec<(Hitbox, CursorStyle)>,
    drag_cursor: Option<CursorStyle>,
    /// Fold chevrons, and the `…` after a folded block's head.
    folds: Vec<FoldMark>,
    /// Spelling and grammar: the words to underline, and in what colour.
    squiggles: Vec<(Bounds<Pixels>, Hsla)>,
    /// Source line numbers, right-aligned at the margin, and the line
    /// height each sits in.
    numbers: Vec<(ShapedLine, Point<Pixels>, Pixels)>,
}

pub(crate) struct FoldMark {
    bounds: Bounds<Pixels>,
    hitbox: Hitbox,
    folded: bool,
    pill: Option<(Bounds<Pixels>, Hitbox)>,
}

impl IntoElement for EditorElement {
    type Element = Self;
    fn into_element(self) -> Self {
        self
    }
}

/// A task's box: ZenNotes' rounded square, filled with the accent and
/// ticked when done.
pub(crate) struct Task {
    bounds: Bounds<Pixels>,
    done: bool,
    accent: Hsla,
    edge: Hsla,
    page: Hsla,
}

impl Task {
    fn paint(&self, window: &mut Window) {
        let b = self.bounds;
        let side = b.size.width;
        if !self.done {
            window.paint_quad(
                fill(b, self.page)
                    .corner_radii(px(4.))
                    .border_widths(px(1.5))
                    .border_color(self.edge),
            );
            return;
        }
        window.paint_quad(fill(b, self.accent).corner_radii(px(4.)));
        let at = |x: f32, y: f32| b.origin + point(side * x, side * y);
        let mut tick = PathBuilder::stroke(max(side * 0.13, px(1.5)));
        tick.move_to(at(0.26, 0.52));
        tick.line_to(at(0.43, 0.69));
        tick.line_to(at(0.75, 0.33));
        if let Ok(path) = tick.build() {
            window.paint_path(path, self.page);
        }
    }
}

impl MarkdownEditor {
    /// The chevrons of the foldable rows on screen (a folded one always
    /// shows; an open one when the pointer is on its row), and a folded
    /// block's `…`. Both are remembered for the press that toggles them.
    fn fold_marks(
        &mut self,
        lines: &[Placed],
        bounds: Bounds<Pixels>,
        window: &mut Window,
    ) -> Vec<FoldMark> {
        self.fold_buttons.clear();
        let mut out = Vec::new();
        for (ix, origin, l) in lines {
            let Some((head, folded)) = self.fold_mark(*ix) else {
                continue;
            };
            let side = px(14.);
            let gutter = l.gutter.as_ref().map_or(px(0.), |g| g.width() + px(8.));
            let x = max(
                self.geometry.content_x + l.indent - gutter - side - px(6.),
                bounds.left() + px(2.),
            );
            let y = origin.y + l.pad_top + (l.line_height - side) / 2.;
            let b = Bounds::new(point(x, y), size(side, side));
            let hitbox = window.insert_hitbox(b, HitboxBehavior::Normal);
            self.fold_buttons.push((b, head));
            let pill = folded.then(|| {
                let end = l.point(l.len());
                let h = l.line_height * 0.6;
                let pb = Bounds::new(
                    *origin + end + point(px(6.), (l.line_height - h) / 2.),
                    size(px(24.), h),
                );
                self.fold_buttons.push((pb, head));
                (pb, window.insert_hitbox(pb, HitboxBehavior::Normal))
            });
            out.push(FoldMark {
                bounds: b,
                hitbox,
                folded,
                pill,
            });
        }
        out
    }
}

impl MarkdownEditor {
    /// Each visible row's first source line number, faint and small, right
    /// against the margin's edge, level with the row's first line.
    fn line_numbers(
        &self,
        lines: &[Placed],
        bounds: Bounds<Pixels>,
        window: &mut Window,
    ) -> Vec<(ShapedLine, Point<Pixels>, Pixels)> {
        if !self.style.line_numbers || self.is_embedded() {
            return Vec::new();
        }
        let size = px(self.style.size * 0.72);
        // Beside a reading column, near it (clear of the chevrons and
        // heading numbers); at the window's edge when the text fills it.
        let column = if lines.is_empty() {
            bounds.left()
        } else {
            self.geometry.content_x
        };
        let right = max(bounds.left() + px(48.), column - px(60.));
        lines
            .iter()
            .map(|(ix, origin, l)| {
                let n = (self.rows[*ix].lines.start + 1).to_string();
                let run = TextRun {
                    len: n.len(),
                    font: font(self.style.mono.clone()),
                    color: self.style.colors.faint,
                    background_color: None,
                    underline: None,
                    strikethrough: None,
                };
                let shaped = window
                    .text_system()
                    .shape_line(n.into(), size, &[run], None);
                let at = point(right - shaped.width(), origin.y + l.pad_top);
                (shaped, at, l.line_height)
            })
            .collect()
    }
}

/// What `prepare` hands back: the visible rows, the widgets drawn among
/// them (laid out and placed, each with its clip), the reading column, and
/// the content height.
type Prepared = (
    Vec<Placed>,
    Vec<(AnyElement, Option<Bounds<Pixels>>)>,
    Pixels,
    Pixels,
    Pixels,
);

impl MarkdownEditor {
    fn prepare(
        &mut self,
        bounds: Bounds<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Prepared {
        // Line numbers need a margin of their own.
        let numbers = self.style.line_numbers && !self.is_embedded();
        let pad = px(if self.is_embedded() {
            12.
        } else if numbers {
            PAD_X + 36.
        } else {
            PAD_X
        });
        let avail = max(bounds.size.width - pad * 2., px(160.));
        let content_w = match self.style.width {
            Some(w) => min(px(w), avail),
            None => avail,
        };
        if self.content_w != Some(content_w) {
            self.content_w = Some(content_w);
            self.invalidate();
        }
        let content_x = bounds.left() + (bounds.size.width - content_w) / 2.;
        // Where rows that scroll sideways are clipped goes by these.
        self.geometry.content_x = content_x;
        self.geometry.bounds = bounds;
        let view_h = bounds.size.height;
        let top = px(if self.is_embedded() { 10. } else { PAD_TOP });

        if self.autoscroll {
            self.autoscroll = false;
            let ix = self.row_at(self.sel.head);
            let layout = self.layout(ix, window);
            let line_top: Pixels = top
                + self.slots[..ix]
                    .iter()
                    .map(|s| s.height)
                    .fold(px(0.), |a, b| a + b);
            let d = layout.to_display(self.sel.head);
            // On a row that scrolls sideways, its block scrolls to show the
            // caret too.
            self.reveal_sideways(&layout, d);
            let p = layout.point(d);
            let caret_top = line_top + p.y;
            let caret_bottom = caret_top + layout.line_height;
            let margin = min(px(48.), view_h / 4.);
            if std::mem::take(&mut self.scroll_to_top) {
                self.scroll_y = max(caret_top - margin, px(0.));
            } else if caret_top < self.scroll_y + margin {
                // Not above the top: near the start of a document that
                // would push the text down into empty space.
                self.scroll_y = max(caret_top - margin, px(0.));
            } else if caret_bottom > self.scroll_y + view_h - margin {
                self.scroll_y = caret_bottom - view_h + margin;
            }
        }

        let mut y = top;
        let mut lines = Vec::new();
        let mut widgets = Vec::new();
        let n = self.slots.len();
        for ix in 0..n {
            let h = self.slots[ix].height;
            if y + h >= self.scroll_y && y <= self.scroll_y + view_h {
                let layout = self.layout(ix, window);
                let fixed = point(content_x, bounds.top() + y - self.scroll_y);
                // A row that scrolls sideways is placed where its scrolled
                // text starts (put right below for a code block, whose
                // reach is only known once its rows are laid out).
                let shift = layout.sideways.map_or(px(0.), |s| self.hoffset(&s));
                let origin = fixed - point(shift, px(0.));
                let clip = self.clip_of(&layout);
                if let Some(RowWidget::Closed(w) | RowWidget::Preview(w)) = layout.widget {
                    // Lay the widget out at the column's width, under the
                    // row's text (a preview) or in place of it.
                    let mut el = self.widget_element(w, content_w, cx);
                    let space = size(
                        AvailableSpace::Definite(content_w),
                        AvailableSpace::MinContent,
                    );
                    let measured = el.layout_as_root(space, window, cx);
                    el.prepaint_at(fixed + point(px(0.), layout.text_h), window, cx);
                    widgets.push((el, None));
                    let height = layout.text_h + measured.height;
                    layout.height.set(height);
                    self.slots[ix].height = height;
                }
                // Inline formulas, on the text's baseline in the room held
                // for them.
                for (range, image, s, base) in &layout.maths {
                    let Some(r) = layout
                        .rects(
                            origin,
                            range.start,
                            range.end,
                            false,
                            content_w - layout.indent,
                        )
                        .into_iter()
                        .next()
                    else {
                        continue;
                    };
                    let line = &layout.shaped.unwrapped_layout;
                    let lh = layout.line_height;
                    let baseline = r.top() + (lh - line.ascent - line.descent) / 2. + line.ascent;
                    let at = point(r.left() + (r.size.width - s.width) / 2., baseline - *base);
                    let mut el = img(image.clone()).w(s.width).h(s.height).into_any_element();
                    el.layout_as_root(s.map(AvailableSpace::Definite), window, cx);
                    el.prepaint_at(at, window, cx);
                    widgets.push((el, clip));
                }
                // And a table's, in its cells.
                if let Some(g) = &layout.grid {
                    for (at, (_, image, s, _)) in g.pictures(origin) {
                        let mut el = img(image.clone()).w(s.width).h(s.height).into_any_element();
                        el.layout_as_root(s.map(AvailableSpace::Definite), window, cx);
                        el.prepaint_at(at, window, cx);
                        widgets.push((el, clip));
                    }
                }
                lines.push((ix, origin, layout.clone()));
                y += layout.height.get();
            } else {
                y += h;
            }
        }
        // Every row of a block that scrolls sideways at the block's offset,
        // now that the rows on screen have all been laid out.
        for (_, origin, l) in &mut lines {
            if let Some(s) = l.sideways {
                origin.x = content_x - self.hoffset(&s);
            }
        }
        // Room to scroll the last line up to the middle of the window (an
        // embed just ends).
        let total = if self.is_embedded() {
            y + px(10.)
        } else {
            y + view_h * 0.4
        };
        if self.is_embedded() && (total - self.content_h).abs() > px(0.5) {
            self.content_h = total;
            // The card holding it sizes to it.
            cx.emit(super::EditorEvent::Moved);
        }
        let max_scroll = max(total - view_h, px(0.));
        self.max_scroll = max_scroll;
        if self.scroll_y > max_scroll {
            self.scroll_y = max_scroll;
        }
        (lines, widgets, content_x, content_w, total)
    }

    /// What's drawn behind the visible rows in the rendered modes, after
    /// ZenNotes: cards behind code blocks, the frontmatter and callouts;
    /// quote bars, rules and list guides; inline code's chips; task boxes;
    /// and code blocks' copy, language and wrap buttons. All of it stays
    /// put when a row scrolls sideways, except the chips in its text.
    #[allow(clippy::type_complexity)]
    fn decorations(
        &self,
        lines: &[Placed],
        content_w: Pixels,
        window: &mut Window,
    ) -> (
        Vec<Clipped>,
        Vec<Task>,
        Vec<(Bounds<Pixels>, Hitbox, usize)>,
        Vec<(Bounds<Pixels>, Hitbox, usize)>,
        Vec<(Bounds<Pixels>, Hitbox, usize, bool)>,
    ) {
        let c = &self.style.colors;
        let (mut deco, mut tasks, mut copy, mut langs, mut wraps) =
            (Vec::new(), Vec::new(), Vec::new(), Vec::new(), Vec::new());
        let fx = self.geometry.content_x;

        // Cards: a run of rows on one, rounded where it starts and ends (a
        // card cut by the window's edge runs on past it).
        let mut i = 0;
        while i < lines.len() {
            let Some(on) = lines[i].2.card else {
                i += 1;
                continue;
            };
            let mut j = i;
            while !lines[j].2.card.is_some_and(|k| k.last)
                && j + 1 < lines.len()
                && lines[j + 1].0 == lines[j].0 + 1
                && lines[j + 1]
                    .2
                    .card
                    .is_some_and(|k| k.card == on.card && !k.first)
            {
                j += 1;
            }
            let (_, top_origin, top) = &lines[i];
            let (_, end_origin, end) = &lines[j];
            let last = end.card.is_some_and(|k| k.last);
            // A diagram's preview sits under its source's last row, off the
            // card.
            let end_h = if end.widget.is_some() {
                end.text_h
            } else {
                end.height.get()
            };
            let y0 = top_origin.y - if on.first { px(0.) } else { px(40.) };
            let y1 = end_origin.y + end_h + if last { px(0.) } else { px(40.) };
            let x0 = fx + top.card_x;
            let b = Bounds::from_corners(point(x0, y0), point(fx + content_w, y1));
            let (bg, edge) = match on.card {
                Card::Code => (
                    c.bg.blend(c.surface_alt.opacity(0.55)),
                    c.border.opacity(0.7),
                ),
                Card::Meta => (c.bg.blend(c.surface.opacity(0.5)), c.faint.opacity(0.13)),
                Card::Callout(a) => {
                    let k = c.callout(a);
                    (c.bg.blend(k.opacity(0.08)), k.opacity(0.35))
                }
            };
            deco.push((
                fill(b, bg)
                    .corner_radii(px(8.))
                    .border_widths(px(1.))
                    .border_color(edge),
                None,
            ));
            i = j + 1;
        }

        for (ix, origin, l) in lines {
            let h = l.height.get();
            if matches!(l.widget, Some(display::RowWidget::Closed(_))) {
                continue;
            }
            // Quote bars, a callout's own quote excepted.
            let bars = if l.alert.is_some() {
                l.quote.saturating_sub(1)
            } else {
                l.quote
            };
            for q in 0..bars {
                deco.push((
                    fill(
                        Bounds::new(point(fx + px(q as f32 * 20.), origin.y), size(px(3.), h)),
                        c.quote,
                    ),
                    None,
                ));
            }
            // A rule.
            if l.kind == LineKind::Hr && l.display.text.is_empty() {
                deco.push((
                    fill(
                        Bounds::new(
                            point(fx + l.indent, origin.y + h / 2. - px(1.)),
                            size(content_w - l.indent, px(2.)),
                        ),
                        c.border,
                    ),
                    None,
                ));
            }
            // Guides down a nested list, under each enclosing item's marker.
            if l.list > 1 && l.grid.is_none() && l.kind != LineKind::Blank {
                let base = l.card_x - px(l.list as f32 * LIST_INDENT);
                for level in 1..l.list {
                    let x = fx + base + px(level as f32 * LIST_INDENT - 11.);
                    deco.push((
                        fill(
                            Bounds::new(point(x, origin.y), size(px(1.), h)),
                            c.faint.opacity(0.16),
                        ),
                        None,
                    ));
                }
            }
            // A task's box, in the margin.
            if let Some(display::Gutter::Task { done, .. }) = &l.display.gutter {
                let side = px(self.style.size.round());
                let x = fx + l.indent - px(LIST_INDENT) + px(3.);
                let y = origin.y + l.pad_top + (l.line_height - side) / 2.;
                tasks.push(Task {
                    bounds: Bounds::new(point(x, y), size(side, side)),
                    done: *done,
                    accent: c.accent,
                    edge: c.border,
                    page: c.bg,
                });
            }
            // A code block's copy button, on its header.
            if l.kind == LineKind::FenceOpen && l.card.is_some_and(|k| k.first) {
                let revealed = l.display.text.starts_with('`') || l.display.text.starts_with('~');
                if !revealed {
                    let button = |right: f32| {
                        Bounds::new(
                            point(fx + content_w - px(right), origin.y + (h - px(18.)) / 2.),
                            size(px(20.), px(18.)),
                        )
                    };
                    let b = button(8. + 20.);
                    copy.push((b, window.insert_hitbox(b, HitboxBehavior::Normal), *ix));
                    // Beside it, wrapping on and off.
                    let b = button(8. + 20. + 4. + 20.);
                    let on = self.code_wraps(self.rows[*ix].lines.start);
                    wraps.push((b, window.insert_hitbox(b, HitboxBehavior::Normal), *ix, on));
                    // The language, with a chevron: a button for the menu.
                    let label = l.shaped.width();
                    let b = Bounds::new(
                        point(fx + l.indent - px(7.), origin.y + (h - px(18.)) / 2.),
                        size(label + px(7. + 3. + 8. + 5.), px(18.)),
                    );
                    langs.push((b, window.insert_hitbox(b, HitboxBehavior::Normal), *ix));
                }
            }
            // Inline code's chips: a rounded fill a little taller than the
            // text, behind each stretch of a code span (its padding too).
            if !matches!(
                l.kind,
                LineKind::Code | LineKind::FenceOpen | LineKind::FenceClose | LineKind::Meta
            ) {
                let chip_h = px(self.style.size * 1.1 + 2.);
                // Each stretch of code, and each tag (a pill, not a chip).
                let mut spans: Vec<(usize, usize, bool)> = Vec::new();
                let mut push_runs = |runs: &[display::Run], base: usize| {
                    let mut at = base;
                    for r in runs {
                        let tag = display::has(r.style, display::TAG);
                        if tag || display::has(r.style, display::CODE) || r.role == Role::Pad {
                            match spans.last_mut() {
                                Some((_, e, t)) if *e == at && *t == tag => *e = at + r.len,
                                _ => spans.push((at, at + r.len, tag)),
                            }
                        }
                        at += r.len;
                    }
                };
                match &l.grid {
                    Some(g) => {
                        for cell in &g.cells {
                            push_runs(&cell.display.runs, cell.base);
                        }
                    }
                    None => push_runs(&l.display.runs, 0),
                }
                let mut pills: Vec<Bounds<Pixels>> = Vec::new();
                // In a table that scrolls sideways, they go with its text.
                let clip = self.clip_of(l);
                for (a, b, tag) in spans {
                    for r in l.rects(*origin, a, b, false, content_w - l.indent) {
                        let band = Bounds::new(
                            point(r.left(), r.center().y - chip_h / 2.),
                            size(r.size.width, chip_h),
                        );
                        if tag {
                            pills.push(band);
                        } else {
                            deco.push((fill(band, c.code_bg).corner_radii(px(4.)), clip));
                        }
                    }
                }
                // A tag's pill reaches a little past its text, less where
                // the next one is close, so two never touch.
                let reach = |gap: Pixels| ((gap - px(2.)) / 2.).clamp(px(0.), px(4.));
                for k in 0..pills.len() {
                    let p = pills[k];
                    let near = |q: &Bounds<Pixels>| (q.top() - p.top()).abs() < px(1.);
                    let before = pills[..k]
                        .iter()
                        .filter(|q| near(q) && q.right() <= p.left())
                        .map(|q| p.left() - q.right())
                        .fold(px(8.), |a, b| if b < a { b } else { a });
                    let after = pills[k + 1..]
                        .iter()
                        .filter(|q| near(q) && q.left() >= p.right())
                        .map(|q| q.left() - p.right())
                        .fold(px(8.), |a, b| if b < a { b } else { a });
                    let (l_ext, r_ext) = (reach(before), reach(after));
                    let pill = Bounds::from_corners(
                        point(p.left() - l_ext, p.top()),
                        point(p.right() + r_ext, p.bottom()),
                    );
                    deco.push((
                        fill(pill, c.accent.opacity(0.1)).corner_radii(chip_h / 2.),
                        clip,
                    ));
                }
            }
        }
        (deco, tasks, copy, langs, wraps)
    }

    /// The scrollbars of the blocks on screen that scroll sideways and have
    /// somewhere to go: under a table, and along the bottom of a code
    /// block's card (when its end is on screen).
    fn hbars(
        &self,
        lines: &[Placed],
        content_w: Pixels,
        window: &mut Window,
    ) -> Vec<(HBar, Hitbox)> {
        let fx = self.geometry.content_x;
        let mut out: Vec<(HBar, Hitbox)> = Vec::new();
        for (k, (_, origin, l)) in lines.iter().enumerate() {
            let Some(s) = l.sideways else { continue };
            let limit = self.hlimit(&s);
            if limit <= px(0.5) || out.iter().any(|(b, _)| b.key == s.key) {
                continue;
            }
            let track = if let Some(g) = &l.grid {
                // Below the room for the add-row rail.
                let bottom = g.row_y.last().copied().unwrap_or_default();
                let y = origin.y + bottom + px(super::grid::BOTTOM - 1.);
                Bounds::new(point(fx, y), size(content_w, px(5.)))
            } else {
                // A code block's: in the row that ends its card (its
                // closing fence), if that's on screen.
                let on_code = |r: &super::LineLayout| r.card.is_some_and(|c| c.card == Card::Code);
                let Some((_, end_origin, end)) = lines[k..]
                    .iter()
                    .take_while(|(_, _, r)| on_code(r) && r.sideways.is_none_or(|t| t.key == s.key))
                    .find(|(_, _, r)| r.card.is_some_and(|c| c.last))
                else {
                    continue;
                };
                let y = end_origin.y + end.height.get() - px(9.);
                Bounds::new(
                    point(fx + s.left + px(8.), y),
                    size(s.right - s.left - px(16.), px(5.)),
                )
            };
            let visible = s.right - s.left;
            let whole = visible + limit;
            let thumb_w = max(track.size.width * (visible / whole), px(28.));
            let travel = max(track.size.width - thumb_w, px(1.));
            let off = self.hoffset(&s);
            let thumb = Bounds::new(
                point(track.left() + travel * (off / limit), track.top()),
                size(thumb_w, track.size.height),
            );
            let bar = HBar {
                key: s.key,
                track,
                thumb,
                offset: off,
                ratio: limit / travel,
            };
            // Taller than it looks, so it's easy to catch.
            let hit = track.dilate(px(3.));
            out.push((bar, window.insert_hitbox(hit, HitboxBehavior::Normal)));
        }
        out
    }

    /// The quads that draw the visible tables, and their controls when one
    /// is hovered: v1's look. Also the pointer shapes over those controls.
    #[allow(clippy::type_complexity)]
    fn paint_tables(
        &self,
        lines: &[Placed],
        focused: bool,
        window: &mut Window,
    ) -> (
        Vec<Clipped>,
        Vec<Clipped>,
        Vec<(Hitbox, CursorStyle)>,
        Option<CursorStyle>,
    ) {
        let c = &self.style.colors;
        let p = &self.style.palette;
        let accent_text = super::style::hsla(p.accent_text);
        // Tables take ZenNotes' colours, which every theme here was made from:
        // its bg-2 for the grips and, at 70%, the header; bg-1 at 90% for the
        // rails; bg-3 at 90% for the rules and edges. Those are the diagrams'
        // second surface, our soft background, and the border.
        let bg = super::style::hsla(p.bg);
        let rail = bg.blend(super::style::hsla(p.bg_soft).opacity(0.9));
        let grip = super::style::hsla(p.diagram_surface_alt);
        let edge = super::style::hsla(p.border).opacity(0.9);
        let (mut under_all, mut over_all, mut cursors) = (Vec::new(), Vec::new(), Vec::new());
        let drag = self.table_dragging();
        let drag_cursor = match drag {
            Some(Drag::Row { .. } | Drag::Col { .. }) => Some(CursorStyle::ClosedHand),
            Some(Drag::Resize { .. }) => Some(CursorStyle::ResizeColumn),
            _ => None,
        };
        for (ix, origin, l) in lines {
            let Some(g) = &l.grid else { continue };
            // A table that scrolls sideways shows only within its clip, and
            // its controls past that can't be reached.
            let clip = self.clip_of(l);
            let mut under = |q: PaintQuad| under_all.push((q, clip));
            let mut over = |q: PaintQuad| over_all.push((q, clip));
            let mut reach = |b: Bounds<Pixels>, style: CursorStyle| {
                if let Some(b) = clip_rect(b, clip) {
                    cursors.push((window.insert_hitbox(b, HitboxBehavior::Normal), style));
                }
            };
            let at = |b: Bounds<Pixels>| Bounds::new(*origin + b.origin, b.size);
            let table = at(g.bounds());
            let radius = px(6.);
            // The header's shading, then the caret's cell.
            let head = at(Bounds::from_corners(
                point(px(0.), g.row_y[0]),
                point(g.width(), g.row_y[1]),
            ));
            under(
                fill(head, bg.blend(grip.opacity(0.7))).corner_radii(Corners {
                    top_left: radius,
                    top_right: radius,
                    bottom_left: px(0.),
                    bottom_right: px(0.),
                }),
            );
            if focused
                && self.sel.is_empty()
                && let Some(k) = g.cell_at_source(self.sel.head)
            {
                let cell = at(g.cell_bounds(g.cells[k].r, g.cells[k].c));
                under(fill(cell, c.accent.opacity(0.10)));
                over(quad(
                    cell,
                    px(0.),
                    transparent_black(),
                    px(2.),
                    c.accent.opacity(0.45),
                    BorderStyle::Solid,
                ));
            }
            // Rules between rows and columns, and the border round it all.
            for y in &g.row_y[1..g.row_y.len() - 1] {
                over(fill(
                    Bounds::new(*origin + point(px(0.), *y), size(g.width(), px(1.))),
                    edge,
                ));
            }
            for x in &g.col_x[1..g.col_x.len() - 1] {
                over(fill(
                    Bounds::new(
                        point(origin.x + *x, table.top()),
                        size(px(1.), table.size.height),
                    ),
                    edge,
                ));
            }
            over(outline(table, edge, BorderStyle::Solid).corner_radii(radius));

            // The controls, while the pointer is near (or a press is on).
            let hover = self.table_hover.filter(|h| h.row == *ix);
            let active = drag.filter(|d| d.row() == *ix);
            if hover.is_none() && active.is_none() {
                continue;
            }
            let moving = matches!(active, Some(Drag::Row { .. } | Drag::Col { .. }));
            let resizing = match active {
                Some(Drag::Resize { col, .. }) => Some(col),
                _ => None,
            };
            let under_pointer = hover.and_then(|h| h.control);
            for (control, b) in controls(g) {
                let b = at(b);
                match control {
                    // A pill along the edge with a fine `+` in its middle. The
                    // one under the pointer lights up.
                    Control::AddCol | Control::AddRow => {
                        let lit = under_pointer == Some(control)
                            || matches!(active, Some(Drag::Rail { control: k, .. }) if k == control);
                        let pill = px(RAIL / 2.);
                        over(if lit {
                            fill(b, c.accent.opacity(0.85)).corner_radii(pill)
                        } else {
                            fill(b, rail)
                                .corner_radii(pill)
                                .border_widths(px(1.))
                                .border_color(edge)
                        });
                        let ink = if lit { accent_text } else { c.muted };
                        let mid = b.center();
                        over(fill(
                            Bounds::new(mid - point(px(3.5), px(0.5)), size(px(7.), px(1.))),
                            ink,
                        ));
                        over(fill(
                            Bounds::new(mid - point(px(0.5), px(3.5)), size(px(1.), px(7.))),
                            ink,
                        ));
                        reach(b, CursorStyle::PointingHand);
                    }
                    Control::ColGrip(i) | Control::RowGrip(i) => {
                        let col = matches!(control, Control::ColGrip(_));
                        let on = if col {
                            hover.and_then(|h| h.head) == Some(i)
                        } else {
                            hover.and_then(|h| h.body) == Some(i)
                        };
                        reach(b, CursorStyle::OpenHand);
                        if !on || moving || resizing.is_some() {
                            continue;
                        }
                        // A tab the length of the column (or row), flush with
                        // the table: its inner edge lies on the table's border
                        // and its ends on the rules either side.
                        let pill = if col {
                            Bounds::from_corners(
                                point(b.left(), b.top() + px(1.)),
                                point((b.right() + px(1.)).min(table.right()), b.bottom() + px(1.)),
                            )
                        } else {
                            Bounds::from_corners(
                                point(b.left() + px(1.), b.top()),
                                point(
                                    b.right() + px(1.),
                                    (b.bottom() + px(1.)).min(table.bottom()),
                                ),
                            )
                        };
                        over(
                            fill(pill, grip)
                                .corner_radii(px(4.))
                                .border_widths(px(1.))
                                .border_color(edge),
                        );
                        // ⠿ in fine dots, on its side for a column.
                        let (across, down) = if col { (3, 2) } else { (2, 3) };
                        let (dot, pitch) = (1.5, 2.75);
                        let mid = pill.center();
                        for a in 0..across {
                            for d in 0..down {
                                let x = mid.x
                                    + px((a as f32 - (across - 1) as f32 / 2.) * pitch - dot / 2.);
                                let y = mid.y
                                    + px((d as f32 - (down - 1) as f32 / 2.) * pitch - dot / 2.);
                                over(
                                    fill(Bounds::new(point(x, y), size(px(dot), px(dot))), c.muted)
                                        .corner_radii(px(dot / 2.)),
                                );
                            }
                        }
                    }
                    Control::Resize(i) => {
                        reach(b, CursorStyle::ResizeColumn);
                        let x = origin.x + g.col_x[i + 1] - px(1.);
                        if resizing == Some(i) {
                            over(fill(
                                Bounds::new(point(x, table.top()), size(px(2.), table.size.height)),
                                c.accent.opacity(0.55),
                            ));
                        } else if !moving
                            && resizing.is_none()
                            && hover.and_then(|h| h.head) == Some(i)
                        {
                            over(fill(
                                Bounds::new(point(x, b.top()), size(px(2.), b.size.height)),
                                c.accent.opacity(0.55),
                            ));
                        }
                    }
                }
            }
            // Where a dragged row or column would land.
            match active {
                Some(Drag::Row { from, to, .. }) if from != to => {
                    let y = if to > from {
                        g.row_y[to + 2]
                    } else {
                        g.row_y[to + 1]
                    };
                    over(fill(
                        Bounds::new(
                            point(table.left(), origin.y + y - px(1.)),
                            size(table.size.width, px(2.)),
                        ),
                        c.accent,
                    ));
                }
                Some(Drag::Col { from, to, .. }) if from != to => {
                    let x = if to > from {
                        g.col_x[to + 1]
                    } else {
                        g.col_x[to]
                    };
                    over(fill(
                        Bounds::new(
                            point(origin.x + x - px(1.), table.top()),
                            size(px(2.), table.size.height),
                        ),
                        c.accent,
                    ));
                }
                _ => {}
            }
        }
        (under_all, over_all, cursors, drag_cursor)
    }
}

impl Element for EditorElement {
    type RequestLayoutState = ();
    type PrepaintState = Frame;

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, ()) {
        let mut style = Style::default();
        style.size.width = relative(1.).into();
        style.size.height = relative(1.).into();
        (window.request_layout(style, [], cx), ())
    }

    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) -> Frame {
        let hitbox = window.insert_hitbox(bounds, HitboxBehavior::Normal);
        self.editor.update(cx, |ed, cx| {
            let (lines, widgets, _, content_w, total) = ed.prepare(bounds, window, cx);
            let colors = ed.style.colors.clone();
            let mut rects = Vec::new();
            let clips: Vec<Option<Bounds<Pixels>>> =
                lines.iter().map(|(_, _, l)| ed.clip_of(l)).collect();

            // Find matches, then the selection, over the visible lines.
            let sel = ed.sel.range();
            for ((ix, origin, l), clip) in lines.iter().zip(&clips) {
                let clip = *clip;
                let src = ed.row_range(*ix);
                if let Some(f) = &ed.find {
                    let first = f.matches.partition_point(|m| m.end < src.start);
                    for (i, m) in f.matches[first..].iter().enumerate() {
                        if m.start > src.end {
                            break;
                        }
                        let a = l.to_display(m.start.max(src.start));
                        let b = l.to_display(m.end.min(src.end));
                        let color = if f.current == Some(first + i) {
                            colors.find_current
                        } else {
                            colors.find
                        };
                        for r in l.rects(*origin, a, b, false, content_w - l.indent) {
                            if let Some(r) = clip_rect(r, clip) {
                                rects.push((r, color));
                            }
                        }
                    }
                }
                if !sel.is_empty() && sel.start <= src.end && sel.end >= src.start {
                    let a = l.to_display(sel.start.max(src.start));
                    let b = l.to_display(sel.end.min(src.end));
                    let to_eol = sel.end > src.end && l.grid.is_none();
                    for r in l.rects(*origin, a, b, to_eol, content_w - l.indent) {
                        if let Some(r) = clip_rect(r, clip) {
                            rects.push((r, colors.selection));
                        }
                    }
                }
            }

            // The caret, unless its row has scrolled it out of sight.
            let caret_ix = ed.row_at(ed.sel.head);
            let caret = (!ed.is_embedded())
                .then(|| {
                    lines
                        .iter()
                        .zip(&clips)
                        .find(|((ix, ..), _)| *ix == caret_ix)
                        .and_then(|((_, origin, l), clip)| {
                            let p = l.point(l.to_display(ed.sel.head));
                            let caret = Bounds::new(*origin + p, size(px(2.), l.line_height));
                            clip_rect(caret, *clip).filter(|r| r.size.width >= px(1.))
                        })
                })
                .flatten();

            let view_h = bounds.size.height;
            let thumb = (total > view_h + px(1.)).then(|| {
                let h = max(view_h * (view_h / total), px(28.));
                let y = (view_h - h) * (ed.scroll_y / (total - view_h));
                Bounds::new(
                    point(bounds.right() - px(9.), bounds.top() + y),
                    size(px(5.), h),
                )
            });

            let focused = ed.focus.is_focused(window);
            let (under, over, cursors, drag_cursor) = ed.paint_tables(&lines, focused, window);
            ed.geometry = Geometry {
                bounds,
                lines: lines.clone(),
                content_x: ed.geometry.content_x,
            };
            let folds = ed.fold_marks(&lines, bounds, window);
            let squiggles = ed.squiggles(&lines, content_w);
            let numbers = ed.line_numbers(&lines, bounds, window);
            let (deco, tasks, copy, langs, wraps) = if ed.mode == Mode::Source {
                Default::default()
            } else {
                ed.decorations(&lines, content_w, window)
            };
            let bars = ed.hbars(&lines, content_w, window);
            Frame {
                lines,
                clips,
                widgets,
                rects,
                caret,
                thumb,
                hitbox,
                caret_color: colors.accent,
                thumb_color: colors.muted.opacity(0.35),
                deco,
                tasks,
                copy,
                langs,
                wraps,
                bars,
                copy_ink: colors.muted,
                copy_hover: colors.border.opacity(0.85),
                copied: ed.copied,
                copied_ink: colors.accent,
                under,
                over,
                cursors,
                drag_cursor,
                folds,
                squiggles,
                numbers,
            }
        })
    }

    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut (),
        frame: &mut Frame,
        window: &mut Window,
        cx: &mut App,
    ) {
        let focus = self.editor.read(cx).focus.clone();
        window.handle_input(
            &focus,
            ElementInputHandler::new(bounds, self.editor.clone()),
            cx,
        );
        window.set_cursor_style(
            frame.drag_cursor.unwrap_or(CursorStyle::IBeam),
            &frame.hitbox,
        );
        // Over a link with Ctrl/Cmd held: a click follows it.
        if frame.drag_cursor.is_none() && self.editor.read(cx).link_hovered() {
            window.set_cursor_style(CursorStyle::PointingHand, &frame.hitbox);
        }
        if frame.drag_cursor.is_none() {
            for (hitbox, style) in &frame.cursors {
                window.set_cursor_style(*style, hitbox);
            }
        }

        // Mouse: press, drag-select (even outside), release, wheel.
        {
            let editor = self.editor.clone();
            let hitbox = frame.hitbox.clone();
            window.on_mouse_event(move |e: &MouseDownEvent, phase, window, cx| {
                if phase.bubble() && e.button == MouseButton::Left && hitbox.is_hovered(window) {
                    editor.update(cx, |ed, cx| ed.mouse_down(e, window, cx));
                    cx.stop_propagation();
                }
            });
            // A right press on a table cell: its menu.
            let editor = self.editor.clone();
            let hitbox = frame.hitbox.clone();
            window.on_mouse_event(move |e: &MouseDownEvent, phase, window, cx| {
                if phase.bubble()
                    && e.button == MouseButton::Right
                    && hitbox.is_hovered(window)
                    && editor.update(cx, |ed, cx| {
                        ed.table_menu_at(e.position, window, cx)
                            || ed.spell_menu_at(e.position, window, cx)
                    })
                {
                    cx.stop_propagation();
                }
            });
            let editor = self.editor.clone();
            let hitbox = frame.hitbox.clone();
            window.on_mouse_event(move |e: &MouseMoveEvent, phase, window, cx| {
                if !phase.bubble() {
                    return;
                }
                // A sideways scrollbar being dragged has the pointer to
                // itself.
                if editor.read(cx).bar_dragging() {
                    editor.update(cx, |ed, cx| ed.bar_drag_to(e.position, cx));
                    return;
                }
                let over = hitbox.is_hovered(window).then_some(e.position);
                editor.update(cx, |ed, cx| ed.hover_fold(over, cx));
                if editor.read(cx).is_selecting() {
                    if e.pressed_button == Some(MouseButton::Left) {
                        editor.update(cx, |ed, cx| ed.mouse_drag(e.position, cx));
                    } else {
                        editor.update(cx, |ed, cx| ed.mouse_up(cx));
                    }
                } else {
                    // Hovering a table shows its controls; a press on one
                    // drags.
                    editor.update(cx, |ed, cx| {
                        ed.table_pointer(e.position, cx);
                        ed.hover_link(e.position, e.modifiers, cx);
                    });
                }
            });

            let editor = self.editor.clone();
            window.on_mouse_event(move |_: &MouseUpEvent, phase, _, cx| {
                if phase.bubble() {
                    editor.update(cx, |ed, cx| {
                        if ed.bar_release() {
                            cx.notify();
                        }
                        ed.mouse_up(cx);
                        ed.table_release(cx);
                    });
                }
            });
            let editor = self.editor.clone();
            let hitbox = frame.hitbox.clone();
            window.on_mouse_event(move |e: &ScrollEvent, phase, window, cx| {
                if !phase.bubble() || !hitbox.should_handle_scroll(window) {
                    return;
                }
                let d = e.delta.pixel_delta(px(20.));
                // Shift turns a wheel sideways where the platform doesn't.
                let (dx, dy) = if e.modifiers.shift && d.x == px(0.) {
                    (d.y, px(0.))
                } else {
                    (d.x, d.y)
                };
                // Mostly sideways: the table or code block under the
                // pointer scrolls, if it can; nothing else does.
                if dx.abs() > dy.abs() {
                    if editor.update(cx, |ed, cx| ed.scroll_sideways(e.position, dx, cx)) {
                        cx.stop_propagation();
                    }
                    return;
                }
                if editor.update(cx, |ed, cx| ed.scroll(dy, cx)) {
                    cx.stop_propagation();
                }
            });
        }

        // A sideways scrollbar: a press on it scrolls, and dragging its
        // thumb follows the pointer.
        for (_, hitbox) in &frame.bars {
            window.set_cursor_style(CursorStyle::Arrow, hitbox);
        }
        if !frame.bars.is_empty() {
            let editor = self.editor.clone();
            let bars: Vec<(HBar, Hitbox)> = frame.bars.clone();
            window.on_mouse_event(move |e: &MouseDownEvent, phase, window, cx| {
                if !phase.bubble() || e.button != MouseButton::Left {
                    return;
                }
                if let Some((bar, _)) = bars.iter().find(|(_, h)| h.is_hovered(window)) {
                    editor.update(cx, |ed, cx| {
                        ed.bar_press(e.position, *bar);
                        cx.notify();
                    });
                    cx.stop_propagation();
                }
            });
        }
        // A code block's wrap button turns its wrapping on or off.
        for (_, hitbox, _, _) in &frame.wraps {
            window.set_cursor_style(CursorStyle::PointingHand, hitbox);
        }
        if !frame.wraps.is_empty() {
            let editor = self.editor.clone();
            let buttons: Vec<(Hitbox, usize)> = frame
                .wraps
                .iter()
                .map(|(_, h, ix, _)| (h.clone(), *ix))
                .collect();
            window.on_mouse_event(move |e: &MouseDownEvent, phase, window, cx| {
                if !phase.bubble() || e.button != MouseButton::Left {
                    return;
                }
                if let Some((_, ix)) = buttons.iter().find(|(h, _)| h.is_hovered(window)) {
                    editor.update(cx, |ed, cx| ed.toggle_code_wrap(*ix, cx));
                    cx.stop_propagation();
                }
            });
        }

        // A press on a code block's copy button copies the block.
        for (_, hitbox, _) in frame.copy.iter().chain(&frame.langs) {
            window.set_cursor_style(CursorStyle::PointingHand, hitbox);
        }
        for f in &frame.folds {
            window.set_cursor_style(CursorStyle::PointingHand, &f.hitbox);
            if let Some((_, h)) = &f.pill {
                window.set_cursor_style(CursorStyle::PointingHand, h);
            }
        }
        // A press on a code block's language: the menu of languages.
        if !frame.langs.is_empty() {
            let editor = self.editor.clone();
            let buttons: Vec<(Bounds<Pixels>, Hitbox, usize)> = frame.langs.clone();
            window.on_mouse_event(move |e: &MouseDownEvent, phase, window, cx| {
                if !phase.bubble() || e.button != MouseButton::Left {
                    return;
                }
                if let Some((b, _, ix)) = buttons.iter().find(|(_, h, _)| h.is_hovered(window)) {
                    let at = b.bottom_left() + point(px(0.), px(2.));
                    editor.update(cx, |ed, cx| ed.lang_menu_at(*ix, at, window, cx));
                    cx.stop_propagation();
                }
            });
        }
        if !frame.copy.is_empty() {
            let editor = self.editor.clone();
            let buttons: Vec<(Hitbox, usize)> = frame
                .copy
                .iter()
                .map(|(_, h, ix)| (h.clone(), *ix))
                .collect();
            window.on_mouse_event(move |e: &MouseDownEvent, phase, window, cx| {
                if !phase.bubble() || e.button != MouseButton::Left {
                    return;
                }
                if let Some((_, ix)) = buttons.iter().find(|(h, _)| h.is_hovered(window)) {
                    editor.update(cx, |ed, cx| ed.copy_code(*ix, cx));
                    cx.stop_propagation();
                }
            });
        }

        window.with_content_mask(Some(ContentMask { bounds }), |window| {
            // Cards, bars, rules, guides and chips, behind everything.
            paint_clipped(window, &frame.deco);
            paint_clipped(window, &frame.under);
            for (r, color) in &frame.rects {
                window.paint_quad(fill(*r, *color));
            }
            // List markers in the margin, and task boxes.
            for (_, origin, l) in &frame.lines {
                let row = origin.y + l.pad_top;
                if let Some(g) = &l.gutter {
                    let x = origin.x + l.indent - px(8.) - g.width();
                    g.paint(
                        point(x, row),
                        l.line_height,
                        TextAlign::Left,
                        None,
                        window,
                        cx,
                    )
                    .ok();
                }
            }
            for (n, at, lh) in &frame.numbers {
                n.paint(*at, *lh, TextAlign::Left, None, window, cx).ok();
            }
            for t in &frame.tasks {
                t.paint(window);
            }
            // A wavy line under each misspelt word (or doubtful phrase).
            for (r, color) in &frame.squiggles {
                let y = r.bottom() - px(2.5);
                let (step, amp) = (px(2.), px(1.2));
                let mut wave = PathBuilder::stroke(px(1.));
                let mut x = r.left();
                let mut up = true;
                wave.move_to(point(x, y));
                while x < r.right() {
                    x += step;
                    wave.line_to(point(x.min(r.right()), if up { y - amp } else { y + amp }));
                    up = !up;
                }
                if let Ok(path) = wave.build() {
                    window.paint_path(path, *color);
                }
            }
            // Fold chevrons: pointing down when open, right when folded;
            // and the `…` a folded block leaves.
            for f in &frame.folds {
                let b = f.bounds;
                if f.hitbox.is_hovered(window) {
                    window
                        .paint_quad(fill(b.dilate(px(2.)), frame.copy_hover).corner_radii(px(4.)));
                }
                let at = |x: f32, y: f32| b.origin + point(px(x), px(y));
                let mut chevron = PathBuilder::stroke(px(1.5));
                if f.folded {
                    chevron.move_to(at(5., 3.));
                    chevron.line_to(at(9., 7.));
                    chevron.line_to(at(5., 11.));
                } else {
                    chevron.move_to(at(3., 5.));
                    chevron.line_to(at(7., 9.));
                    chevron.line_to(at(11., 5.));
                }
                if let Ok(path) = chevron.build() {
                    window.paint_path(path, frame.copy_ink);
                }
                if let Some((pb, h)) = &f.pill {
                    let bg = if h.is_hovered(window) {
                        frame.copy_hover
                    } else {
                        frame.copy_hover.opacity(0.6)
                    };
                    window.paint_quad(fill(*pb, bg).corner_radii(pb.size.height / 2.));
                    let d = px(3.);
                    for k in [-1.0f32, 0., 1.] {
                        let c = pb.center() + point(px(6.) * k, px(0.));
                        window.paint_quad(
                            fill(
                                Bounds::new(c - point(d / 2., d / 2.), size(d, d)),
                                frame.copy_ink,
                            )
                            .corner_radii(d / 2.),
                        );
                    }
                }
            }
            // Code blocks' language buttons: a chevron after the label.
            for (b, hitbox, _) in &frame.langs {
                if hitbox.is_hovered(window) {
                    window.paint_quad(fill(*b, frame.copy_hover).corner_radii(px(6.)));
                }
                let at = point(b.right() - px(5. + 8.), b.center().y - px(2.));
                let mut chevron = PathBuilder::stroke(px(1.5));
                chevron.move_to(at);
                chevron.line_to(at + point(px(4.), px(4.)));
                chevron.line_to(at + point(px(8.), px(0.)));
                if let Ok(path) = chevron.build() {
                    window.paint_path(path, frame.copy_ink.opacity(0.7));
                }
            }
            // Code blocks' copy buttons.
            for (b, hitbox, ix) in &frame.copy {
                let ink = if frame.copied == Some(*ix) {
                    frame.copied_ink
                } else {
                    frame.copy_ink
                };
                if hitbox.is_hovered(window) {
                    window.paint_quad(fill(*b, frame.copy_hover).corner_radii(px(6.)));
                }
                let icon =
                    Bounds::new(b.center() - point(px(6.5), px(6.5)), size(px(13.), px(13.)));
                window
                    .paint_svg(
                        icon,
                        gpui_kit::assets::IconName::Copy.path(),
                        None,
                        TransformationMatrix::unit(),
                        ink,
                        cx,
                    )
                    .ok();
            }
            // Code blocks' wrap buttons: lines that wrap round, struck
            // through while the block's lines run on instead.
            for (b, hitbox, _, on) in &frame.wraps {
                if hitbox.is_hovered(window) {
                    window.paint_quad(fill(*b, frame.copy_hover).corner_radii(px(6.)));
                }
                let ink = if *on {
                    frame.copy_ink
                } else {
                    frame.copy_ink.opacity(0.55)
                };
                paint_wrap_icon(window, b.center(), *on, ink);
            }
            for ((_, origin, l), clip) in frame.lines.iter().zip(&frame.clips) {
                masked(window, *clip, |window| {
                    if let Some(g) = &l.grid {
                        for cell in &g.cells {
                            for line in &cell.lines {
                                line.shaped
                                    .paint(
                                        *origin + cell.origin + line.at,
                                        g.line_height,
                                        TextAlign::Left,
                                        None,
                                        window,
                                        cx,
                                    )
                                    .ok();
                            }
                        }
                        return;
                    }
                    let text_origin = *origin + point(l.indent, l.pad_top);
                    l.shaped
                        .paint(
                            text_origin,
                            l.line_height,
                            TextAlign::Left,
                            None,
                            window,
                            cx,
                        )
                        .ok();
                });
            }
            for (el, clip) in &mut frame.widgets {
                masked(window, *clip, |window| el.paint(window, cx));
            }
            paint_clipped(window, &frame.over);
            // Sideways scrollbars: a faint track, and the thumb, darker
            // under the pointer or while it's dragged.
            for (bar, hitbox) in &frame.bars {
                let r = bar.track.size.height / 2.;
                window.paint_quad(fill(bar.track, frame.thumb_color.opacity(0.35)).corner_radii(r));
                let thumb = if hitbox.is_hovered(window) {
                    frame.thumb_color.opacity(1.7)
                } else {
                    frame.thumb_color
                };
                window.paint_quad(fill(bar.thumb, thumb).corner_radii(r));
            }
            if focus.is_focused(window)
                && let Some(c) = frame.caret
            {
                window.paint_quad(fill(c, frame.caret_color));
            }
            if let Some(t) = frame.thumb {
                window.paint_quad(fill(t, frame.thumb_color).corner_radii(px(3.)));
            }
        });
    }
}
