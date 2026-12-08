//! Adding to a PDF: text, ticks, crosses and signatures placed on its
//! pages, each moved by dragging, sized by its corners and turned by the
//! handle above it.
//!
//! The items live here as a list while the tab is open, drawn over the
//! pages from the same drawing that saving writes into the file, so what
//! is seen is what is saved. Saving appends them to the file as standard
//! annotations (see `mdedit_core::pdf::save`).
//!
//! "Make Permanent" (what PDF tools call flattening) draws the items into
//! the pages themselves instead, after which no program can move or remove
//! them. Until saved, and through undo even after, the flattened file is
//! kept here as the base the next save builds on.

use std::collections::HashMap;
use std::hash::{Hash as _, Hasher as _};
use std::sync::Arc;

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_kit::component::{ActiveTheme as _, Disableable as _, Sizable as _};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use mdedit_core::pdf::{Item, Kind, SaveError};

use super::{Layout, PdfEvent, PdfView, to_render_image};
use crate::state::AppState;
use crate::theme::UI_FONT;

/// What a press on a page does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tool {
    /// Select text, and pick up items.
    Select,
    Text,
    Tick,
    Cross,
    /// Draw a signature (an annotation, not a Digital ID signature).
    Sign,
    /// Pick the place for a Digital ID signature.
    DigitalId,
}

/// New items' sizes, in points: text's font size, a mark's side, a
/// signature's height.
const TEXT_SIZE: f32 = 14.;
const MARK_SIZE: f32 = 16.;
const SIGN_SIZE: f32 = 40.;
/// How far a handle reaches, and the turning handle's distance above the
/// item, in pixels.
const HANDLE: f32 = 7.;
pub(super) const TURN_OUT: f32 = 22.;
/// Undo steps kept.
const MAX_UNDO: usize = 200;
/// The signature pad's drawing area, in pixels.
const PAD_W: f32 = 480.;
const PAD_H: f32 = 180.;

/// What a drag is doing to item `index`.
#[derive(Clone, Copy, Debug)]
enum Grip {
    /// Moving it, held this far from its middle (points).
    Move {
        dx: f32,
        dy: f32,
    },
    /// Sizing it by a corner.
    Corner(usize),
    Turn,
}

struct Drag {
    index: usize,
    grip: Grip,
    /// The items before the drag, for undo.
    before: Vec<Item>,
}

struct Editing {
    index: usize,
    input: Entity<InputState>,
    /// The items before the editing began (before the item existed, for a
    /// new one), for undo.
    before: Vec<Item>,
    _sub: Subscription,
}

/// The signature pad: strokes in pixels in its drawing area.
struct Pad {
    strokes: Vec<Vec<(f32, f32)>>,
    drawing: bool,
    area: Bounds<Pixels>,
    /// Where to put the signature once drawn.
    place: Option<(usize, f32, f32)>,
}

/// A point to undo or redo to.
struct State {
    base: Option<Arc<Vec<u8>>>,
    items: Vec<Item>,
}

pub(super) struct Annotations {
    pub items: Vec<Item>,
    /// The items as in the file, to tell whether there are changes.
    saved: Vec<Item>,
    /// The file to save the items into, when not the one on disk: the
    /// pages with items made permanent.
    pub base: Option<Arc<Vec<u8>>>,
    undo: Vec<State>,
    redo: Vec<State>,
    /// Asking whether to make the items permanent.
    pub confirming: bool,
    pub selected: Option<usize>,
    pub tool: Tool,
    drag: Option<Drag>,
    editing: Option<Editing>,
    pad: Option<Pad>,
    /// Whether changes can be saved into this file.
    pub saveable: Result<(), SaveError>,
    previews: HashMap<u64, (Arc<RenderImage>, bool)>,
    /// Where the pointer is over a page while a tool is ready (page and
    /// point on it), for a faint picture of what a click would add.
    pub hover: Option<(usize, f32, f32)>,
}

impl Annotations {
    pub fn new() -> Self {
        Annotations {
            items: Vec::new(),
            saved: Vec::new(),
            base: None,
            confirming: false,
            undo: Vec::new(),
            redo: Vec::new(),
            selected: None,
            tool: Tool::Select,
            drag: None,
            editing: None,
            pad: None,
            saveable: Ok(()),
            previews: HashMap::new(),
            hover: None,
        }
    }

    /// A newly opened file's items.
    pub fn load(&mut self, items: Vec<Item>, saveable: Result<(), SaveError>) {
        self.saved = items.clone();
        self.items = items;
        self.base = None;
        self.confirming = false;
        self.saveable = saveable;
        self.undo.clear();
        self.redo.clear();
        self.selected = None;
        self.drag = None;
        self.editing = None;
        if self.saveable.is_err() {
            self.tool = Tool::Select;
        }
    }

    pub fn is_dirty(&self) -> bool {
        self.items != self.saved || self.base.is_some()
    }

    pub fn mark_saved(&mut self) {
        self.saved = self.items.clone();
        self.base = None;
    }

    /// Is text being typed into an item?
    pub fn is_typing(&self, cx: &App, window: &Window) -> bool {
        self.editing
            .as_ref()
            .is_some_and(|e| e.input.focus_handle(cx).is_focused(window))
    }
}

/// Are these the same file (not merely equal bytes)?
fn same(a: &Option<Arc<Vec<u8>>>, b: &Option<Arc<Vec<u8>>>) -> bool {
    match (a, b) {
        (Some(a), Some(b)) => Arc::ptr_eq(a, b),
        (None, None) => true,
        _ => false,
    }
}

/// What an item's picture depends on: everything but where it is.
fn preview_key(item: &Item, scale: f32) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    format!("{:?}", item.kind).hash(&mut h);
    item.size.to_bits().hash(&mut h);
    item.rotation.to_bits().hash(&mut h);
    scale.to_bits().hash(&mut h);
    h.finish()
}

impl PdfView {
    pub fn is_dirty(&self) -> bool {
        self.ann.is_dirty()
    }

    pub fn set_tool(&mut self, tool: Tool, cx: &mut Context<Self>) {
        if self.ann.saveable.is_err() || self.tools_blocked().is_some() {
            return;
        }
        if tool == Tool::DigitalId {
            self.start_digital_signing(cx);
            return;
        }
        if tool != Tool::Select && tool != self.ann.tool && self.needs_comment_ok() {
            self.ask_comments(tool, cx);
            return;
        }
        self.finish_edit(cx);
        self.ann.tool = if self.ann.tool == tool {
            Tool::Select
        } else {
            tool
        };
        if self.ann.tool == Tool::Sign
            && AppState::try_prefs(cx).is_none_or(|p| p.signature.is_none())
        {
            self.open_pad(None, cx);
        }
        cx.notify();
    }

    /// The file with the items in it, for saving.
    pub fn bytes_to_save(&mut self, cx: &mut Context<Self>) -> Result<Vec<u8>, String> {
        let bytes = self.unsigned_bytes(cx)?;
        // Signed as the last step, so the signature covers the rest.
        self.sign_if_asked(bytes)
    }

    /// The file with what's been added, before any signing.
    pub(super) fn unsigned_bytes(&mut self, cx: &mut Context<Self>) -> Result<Vec<u8>, String> {
        self.finish_edit(cx);
        self.ann.saveable.map_err(|e| e.to_string())?;
        let base = self.ann.base.as_ref().unwrap_or(&self.bytes);
        mdedit_core::pdf::save(base, &self.ann.items).map_err(|e| e.to_string())
    }

    /// Ask before making the items permanent.
    pub fn ask_permanent(&mut self, cx: &mut Context<Self>) {
        self.finish_edit(cx);
        if self.ann.saveable.is_ok()
            && !self.ann.items.is_empty()
            && self.permanent_blocked().is_none()
        {
            self.ann.confirming = true;
            cx.notify();
        }
    }

    /// Draw the items into the pages: they stop being items.
    pub fn make_permanent(&mut self, cx: &mut Context<Self>) {
        self.ann.confirming = false;
        self.finish_edit(cx);
        if self.ann.items.is_empty()
            || self.ann.saveable.is_err()
            || self.permanent_blocked().is_some()
        {
            return;
        }
        let base = self.ann.base.clone().unwrap_or_else(|| self.bytes.clone());
        let Ok(flat) = mdedit_core::pdf::flatten(&base, &self.ann.items) else {
            return;
        };
        let before = State {
            base: self.ann.base.replace(Arc::new(flat)),
            items: std::mem::take(&mut self.ann.items),
        };
        self.ann.undo.push(before);
        self.ann.redo.clear();
        self.ann.selected = None;
        self.ann.tool = Tool::Select;
        self.show_base(cx);
        cx.emit(PdfEvent::Changed);
        cx.notify();
    }

    /// Draw the pages from the current base.
    fn show_base(&mut self, cx: &mut Context<Self>) {
        let bytes = self.ann.base.clone().unwrap_or_else(|| self.bytes.clone());
        self.redraw(bytes, true, cx);
    }

    /// Go back or forward to `to`, keeping where things are now in `keep`.
    fn restore(&mut self, to: State, cx: &mut Context<Self>) -> State {
        let redraw = !same(&to.base, &self.ann.base);
        let now = State {
            base: std::mem::replace(&mut self.ann.base, to.base),
            items: std::mem::replace(&mut self.ann.items, to.items),
        };
        if redraw {
            self.show_base(cx);
        }
        self.ann.selected = None;
        cx.emit(PdfEvent::Changed);
        cx.notify();
        now
    }

    /// `bytes` were written: they are the file now.
    pub fn mark_saved(&mut self, bytes: Vec<u8>, cx: &mut Context<Self>) {
        if std::mem::take(&mut self.digital.just_signed) {
            // Signed: read afresh, with the new signature, and undo starts
            // over (it can't take back a signature).
            self.ann.mark_saved();
            self.reload(bytes, cx);
            cx.emit(PdfEvent::Changed);
            return;
        }
        self.bytes = Arc::new(bytes);
        self.ann.mark_saved();
        self.refresh_signatures(cx);
        cx.emit(PdfEvent::Changed);
        cx.notify();
    }

    // ---------- changing the list ----------

    /// Record `before` as the state to undo to, if it differs.
    fn push_undo(&mut self, before: Vec<Item>, cx: &mut Context<Self>) {
        if before == self.ann.items {
            return;
        }
        self.ann.undo.push(State {
            base: self.ann.base.clone(),
            items: before,
        });
        if self.ann.undo.len() > MAX_UNDO {
            self.ann.undo.remove(0);
        }
        self.ann.redo.clear();
        cx.emit(PdfEvent::Changed);
    }

    pub(super) fn undo(
        &mut self,
        _: &crate::actions::Undo,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.finish_edit(cx);
        if let Some(prev) = self.ann.undo.pop() {
            let now = self.restore(prev, cx);
            self.ann.redo.push(now);
        }
    }

    pub(super) fn redo(
        &mut self,
        _: &crate::actions::Redo,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.finish_edit(cx);
        if let Some(next) = self.ann.redo.pop() {
            let now = self.restore(next, cx);
            self.ann.undo.push(now);
        }
    }

    pub(super) fn delete_item(&mut self, cx: &mut Context<Self>) {
        self.finish_edit(cx);
        let Some(i) = self.ann.selected.take() else {
            return;
        };
        if i < self.ann.items.len() {
            let before = self.ann.items.clone();
            self.ann.items.remove(i);
            self.push_undo(before, cx);
            cx.notify();
        }
    }

    pub(super) fn on_delete(
        &mut self,
        _: &crate::actions::Delete,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.delete_item(cx);
    }

    pub(super) fn on_backspace(
        &mut self,
        _: &crate::actions::Backspace,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.delete_item(cx);
    }

    /// Escape, as far as items go: true if it did something.
    pub(super) fn cancel_items(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if self.ann.confirming {
            self.ann.confirming = false;
        } else if self.ann.pad.take().is_some() {
            if self.ann.tool == Tool::Sign
                && AppState::try_prefs(cx).is_none_or(|p| p.signature.is_none())
            {
                self.ann.tool = Tool::Select;
            }
        } else if self.ann.editing.is_some() {
            self.finish_edit(cx);
            self.focus.focus(window, cx);
        } else if self.ann.tool != Tool::Select {
            self.ann.tool = Tool::Select;
        } else if self.ann.selected.take().is_none() {
            return false;
        }
        cx.notify();
        true
    }

    // ---------- the pointer ----------

    /// A column point as a point on page `page`, in points, not clamped.
    pub(super) fn page_point(layout: &Layout, page: usize, x: f32, y: f32) -> (f32, f32) {
        (
            (x - layout.lefts[page]) / layout.scale,
            (y - layout.tops[page]) / layout.scale,
        )
    }

    /// A press on the pages: true if it was about items, and so not the
    /// start of a text selection.
    pub(super) fn items_mouse_down(
        &mut self,
        ev: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.viewing_signed().is_some() || self.read_only {
            return false;
        }
        let Some(layout) = self.layout() else {
            return false;
        };
        let (x, y) = self.column_point(ev.position);
        if self.digital_mouse_down(&layout, x, y) {
            cx.notify();
            return true;
        }
        let reach = HANDLE / layout.scale;
        // A press in the text being typed is the input's.
        if let Some(e) = &self.ann.editing
            && let Some(item) = self.ann.items.get(e.index)
        {
            let (px_, py_) = Self::page_point(&layout, item.page, x, y);
            if item.contains(px_, py_, reach) {
                return true;
            }
        }
        self.finish_edit(cx);
        if self.ann.saveable.is_err() {
            return false;
        }
        // The selected item's handles first: they reach outside it.
        if let Some(i) = self.ann.selected
            && let Some(item) = self.ann.items.get(i)
        {
            let (px_, py_) = Self::page_point(&layout, item.page, x, y);
            let near = |p: (f32, f32)| (p.0 - px_).hypot(p.1 - py_) <= reach;
            let grip = if near(item.turn_handle(TURN_OUT / layout.scale)) {
                Some(Grip::Turn)
            } else {
                item.corners().into_iter().position(near).map(Grip::Corner)
            };
            if let Some(grip) = grip {
                self.start_drag(i, grip, cx);
                return true;
            }
        }
        let Some((page, px_, py_)) = layout.on_page(x, y) else {
            return false;
        };
        // The topmost item under the pointer.
        let hit = self
            .ann
            .items
            .iter()
            .rposition(|it| it.page == page && it.contains(px_, py_, 2. / layout.scale));
        if let Some(i) = hit {
            self.ann.selected = Some(i);
            self.selection = None;
            let item = &self.ann.items[i];
            if ev.click_count >= 2 && matches!(item.kind, Kind::Text { .. }) {
                self.start_edit(i, self.ann.items.clone(), window, cx);
            } else {
                let (dx, dy) = (px_ - item.center[0], py_ - item.center[1]);
                self.start_drag(i, Grip::Move { dx, dy }, cx);
            }
            cx.notify();
            return true;
        }
        if self.ann.tool != Tool::Select {
            self.selection = None;
            self.place(page, px_, py_, window, cx);
            return true;
        }
        if self.ann.selected.take().is_some() {
            cx.notify();
        }
        false
    }

    fn start_drag(&mut self, index: usize, grip: Grip, cx: &mut Context<Self>) {
        self.ann.drag = Some(Drag {
            index,
            grip,
            before: self.ann.items.clone(),
        });
        self.ann.selected = Some(index);
        cx.notify();
    }

    /// True while an item is being dragged.
    pub(super) fn items_mouse_move(&mut self, ev: &MouseMoveEvent, cx: &mut Context<Self>) -> bool {
        if let Some(layout) = self.layout() {
            let (x, y) = self.column_point(ev.position);
            let hover = (ev.pressed_button.is_none() && self.ann.tool != Tool::Select)
                .then(|| layout.on_page(x, y))
                .flatten()
                // Over an item a press picks it up instead.
                .filter(|&(page, px_, py_)| {
                    !self
                        .ann
                        .items
                        .iter()
                        .any(|it| it.page == page && it.contains(px_, py_, 2. / layout.scale))
                });
            if hover != self.ann.hover {
                self.ann.hover = hover;
                cx.notify();
            }
            if self.digital_mouse_move(&layout, x, y) {
                cx.notify();
                return true;
            }
        }
        let Some((index, grip)) = self.ann.drag.as_ref().map(|d| (d.index, d.grip)) else {
            return false;
        };
        if ev.pressed_button != Some(MouseButton::Left) {
            return true;
        }
        let Some(layout) = self.layout() else {
            return true;
        };
        let (x, y) = self.column_point(ev.position);
        let Some(item) = self.ann.items.get_mut(index) else {
            return true;
        };
        let (px_, py_) = Self::page_point(&layout, item.page, x, y);
        match grip {
            Grip::Move { dx, dy } => {
                let (w, h) = layout.sizes[item.page];
                let (w, h) = (w / layout.scale, h / layout.scale);
                item.center = [(px_ - dx).clamp(0., w), (py_ - dy).clamp(0., h)];
            }
            Grip::Corner(c) => item.drag_corner(c, (px_, py_)),
            Grip::Turn => item.turn_towards((px_, py_), ev.modifiers.shift),
        }
        cx.notify();
        true
    }

    pub(super) fn items_mouse_up(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if self.digital_mouse_up(window, cx) {
            return true;
        }
        let Some(drag) = self.ann.drag.take() else {
            return false;
        };
        self.push_undo(drag.before, cx);
        cx.notify();
        true
    }

    /// Put the current tool's item at `(x, y)` on `page`.
    fn place(&mut self, page: usize, x: f32, y: f32, window: &mut Window, cx: &mut Context<Self>) {
        let before = self.ann.items.clone();
        let item = match self.ann.tool {
            Tool::Select | Tool::DigitalId => return,
            Tool::Tick => Item::new(page, Kind::Tick, (x, y), MARK_SIZE),
            Tool::Cross => Item::new(page, Kind::Cross, (x, y), MARK_SIZE),
            Tool::Sign => {
                let strokes = AppState::try_prefs(cx).and_then(|p| p.signature.clone());
                match strokes.filter(|s| !s.is_empty()) {
                    Some(strokes) => {
                        Item::new(page, Kind::Signature { strokes }, (x, y), SIGN_SIZE)
                    }
                    None => {
                        self.open_pad(Some((page, x, y)), cx);
                        return;
                    }
                }
            }
            Tool::Text => {
                // Typed text starts where the press was, on its first line.
                let mut item = Item::new(
                    page,
                    Kind::Text {
                        text: String::new(),
                    },
                    (x, y),
                    TEXT_SIZE,
                );
                let (w, h) = item.box_size();
                item.center = [x + w / 2. - 0.1 * TEXT_SIZE, y + h / 2. - 0.6 * TEXT_SIZE];
                self.ann.items.push(item);
                let i = self.ann.items.len() - 1;
                self.ann.selected = Some(i);
                self.start_edit(i, before, window, cx);
                return;
            }
        };
        self.ann.items.push(item);
        self.ann.selected = Some(self.ann.items.len() - 1);
        self.push_undo(before, cx);
        cx.notify();
    }

    // ---------- typing text ----------

    fn start_edit(
        &mut self,
        index: usize,
        before: Vec<Item>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(Kind::Text { text }) = self.ann.items.get(index).map(|i| &i.kind) else {
            return;
        };
        let text = text.clone();
        let input = cx.new(|cx| InputState::new(window, cx));
        input.update(cx, |i, cx| {
            i.set_value(text, window, cx);
            i.focus(window, cx);
        });
        let sub = cx.subscribe_in(
            &input,
            window,
            |this, input, ev: &InputEvent, window, cx| match ev {
                InputEvent::Change => {
                    let text = input.read(cx).value().to_string();
                    this.set_edited_text(text, cx);
                }
                InputEvent::PressEnter { .. } => {
                    this.finish_edit(cx);
                    this.focus.focus(window, cx);
                }
                InputEvent::Blur => this.finish_edit(cx),
                InputEvent::Focus => {}
            },
        );
        self.ann.editing = Some(Editing {
            index,
            input,
            before,
            _sub: sub,
        });
        cx.notify();
    }

    /// The text being typed changed: the item grows from its top left.
    fn set_edited_text(&mut self, text: String, cx: &mut Context<Self>) {
        let Some(index) = self.ann.editing.as_ref().map(|e| e.index) else {
            return;
        };
        let Some(item) = self.ann.items.get_mut(index) else {
            return;
        };
        let corner = item.corners()[0];
        item.kind = Kind::Text {
            text: text.replace(['\n', '\r'], " "),
        };
        let (w, h) = item.box_size();
        let turn = (item.rotation as f64).to_radians();
        let (s, c) = (turn.sin() as f32, turn.cos() as f32);
        let (hx, hy) = (w / 2., h / 2.);
        item.center = [corner.0 + hx * c - hy * s, corner.1 + hx * s + hy * c];
        cx.notify();
    }

    /// Stop typing: an item left empty goes.
    pub(super) fn finish_edit(&mut self, cx: &mut Context<Self>) {
        let Some(editing) = self.ann.editing.take() else {
            return;
        };
        let empty = matches!(
            self.ann.items.get(editing.index).map(|i| &i.kind),
            Some(Kind::Text { text }) if text.trim().is_empty()
        );
        if empty {
            self.ann.items.remove(editing.index);
            self.ann.selected = None;
        }
        self.push_undo(editing.before, cx);
        cx.notify();
    }

    // ---------- the signature pad ----------

    fn open_pad(&mut self, place: Option<(usize, f32, f32)>, cx: &mut Context<Self>) {
        self.ann.pad = Some(Pad {
            strokes: Vec::new(),
            drawing: false,
            area: Bounds::default(),
            place,
        });
        cx.notify();
    }

    /// Draw a new signature to sign with from now on.
    pub fn redraw_signature(&mut self, cx: &mut Context<Self>) {
        self.open_pad(None, cx);
    }

    fn pad_point(&self, position: Point<Pixels>) -> Option<(f32, f32)> {
        let pad = self.ann.pad.as_ref()?;
        let p = position - pad.area.origin;
        Some((
            f32::from(p.x).clamp(0., PAD_W),
            f32::from(p.y).clamp(0., PAD_H),
        ))
    }

    fn pad_down(&mut self, ev: &MouseDownEvent, _: &mut Window, cx: &mut Context<Self>) {
        let Some(p) = self.pad_point(ev.position) else {
            return;
        };
        if let Some(pad) = &mut self.ann.pad {
            pad.strokes.push(vec![p]);
            pad.drawing = true;
        }
        cx.stop_propagation();
        cx.notify();
    }

    fn pad_move(&mut self, ev: &MouseMoveEvent, _: &mut Window, cx: &mut Context<Self>) {
        let Some(p) = self.pad_point(ev.position) else {
            return;
        };
        if let Some(pad) = &mut self.ann.pad
            && pad.drawing
            && ev.pressed_button == Some(MouseButton::Left)
            && let Some(stroke) = pad.strokes.last_mut()
        {
            // Skip points too close to matter.
            if stroke
                .last()
                .is_none_or(|q| (q.0 - p.0).hypot(q.1 - p.1) >= 1.5)
            {
                stroke.push(p);
                cx.notify();
            }
        }
    }

    fn pad_up(&mut self, _: &MouseUpEvent, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(pad) = &mut self.ann.pad {
            pad.drawing = false;
        }
        cx.notify();
    }

    /// Keep the pad's signature and sign with it.
    pub(super) fn pad_done(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(pad) = self.ann.pad.take() else {
            return;
        };
        let Some(Kind::Signature { strokes }) = Kind::signature(&pad.strokes) else {
            return;
        };
        AppState::update_prefs(cx, |p| p.signature = Some(strokes));
        self.ann.tool = Tool::Sign;
        if let Some((page, x, y)) = pad.place {
            self.place(page, x, y, window, cx);
        }
        self.focus.focus(window, cx);
        cx.notify();
    }

    // ---------- drawing ----------

    /// Make sure the items on `pages` have pictures at this scale, and let
    /// go of the rest.
    pub(super) fn prepare_items(
        &mut self,
        layout: &Layout,
        pages: std::ops::Range<usize>,
        window: &Window,
        cx: &App,
    ) {
        let scale = layout.scale * window.scale_factor();
        let editing = self.ann.editing.as_ref().map(|e| e.index);
        let ghost = self.ghost(cx);
        let previews = &mut self.ann.previews;
        for entry in previews.values_mut() {
            entry.1 = false;
        }
        for (i, item) in self.ann.items.iter().enumerate() {
            if !pages.contains(&item.page) || Some(i) == editing {
                continue;
            }
            let key = preview_key(item, scale);
            if let Some(entry) = previews.get_mut(&key) {
                entry.1 = true;
            } else if let Some(img) = item.preview(scale).and_then(to_render_image) {
                previews.insert(key, (img, true));
            }
        }
        if let Some(item) = ghost {
            let key = preview_key(&item, scale);
            if let Some(entry) = previews.get_mut(&key) {
                entry.1 = true;
            } else if let Some(img) = item.preview(scale).and_then(to_render_image) {
                previews.insert(key, (img, true));
            }
        }
        self.to_drop
            .extend(previews.extract_if(|_, e| !e.1).map(|(_, e)| e.0));
    }

    /// The items on `page`, and the selected one's handles, as children of
    /// the page.
    pub(super) fn render_items(
        &self,
        page: usize,
        layout: &Layout,
        window: &Window,
        cx: &App,
    ) -> Vec<AnyElement> {
        // An earlier version is shown as it was, without today's items.
        if self.viewing_signed().is_some() {
            return Vec::new();
        }
        let scale = layout.scale;
        let dpr_scale = scale * window.scale_factor();
        let editing = self.ann.editing.as_ref();
        let mut out = Vec::new();
        for (i, item) in self.ann.items.iter().enumerate() {
            if item.page != page {
                continue;
            }
            if let Some(e) = editing.filter(|e| e.index == i) {
                out.push(self.render_typing(item, &e.input, scale, cx));
                continue;
            }
            let b = item.bounds();
            if let Some((img_, _)) = self.ann.previews.get(&preview_key(item, dpr_scale)) {
                out.push(
                    img(img_.clone())
                        .absolute()
                        .left(px(b.x0 * scale))
                        .top(px(b.y0 * scale))
                        .w(px(b.width() * scale))
                        .h(px(b.height() * scale))
                        .into_any_element(),
                );
            }
            if self.ann.saveable.is_ok() {
                out.push(
                    div()
                        .absolute()
                        .left(px(b.x0 * scale))
                        .top(px(b.y0 * scale))
                        .w(px(b.width() * scale))
                        .h(px(b.height() * scale))
                        .cursor_move()
                        .into_any_element(),
                );
            }
        }
        if let Some(item) = self
            .ann
            .selected
            .and_then(|i| self.ann.items.get(i))
            .filter(|it| it.page == page && editing.is_none())
        {
            out.push(self.render_handles(item, scale, cx));
        }
        if let Some(ghost) = self.ghost(cx).filter(|g| g.page == page)
            && let Some((img_, _)) = self.ann.previews.get(&preview_key(&ghost, dpr_scale))
        {
            let b = ghost.bounds();
            out.push(
                img(img_.clone())
                    .absolute()
                    .left(px(b.x0 * scale))
                    .top(px(b.y0 * scale))
                    .w(px(b.width() * scale))
                    .h(px(b.height() * scale))
                    .opacity(0.45)
                    .into_any_element(),
            );
        }
        out
    }

    /// What a click where the pointer is would add, shown faintly so the
    /// tool that's ready can be seen where it acts.
    pub(super) fn ghost(&self, cx: &App) -> Option<Item> {
        let (page, x, y) = self.ann.hover?;
        if self.ann.editing.is_some()
            || self.ann.pad.is_some()
            || self.ann.confirming
            || self.ann.saveable.is_err()
            || self.viewing_signed().is_some()
        {
            return None;
        }
        Some(match self.ann.tool {
            Tool::Select | Tool::DigitalId => return None,
            Tool::Tick => Item::new(page, Kind::Tick, (x, y), MARK_SIZE),
            Tool::Cross => Item::new(page, Kind::Cross, (x, y), MARK_SIZE),
            Tool::Sign => {
                let strokes = AppState::try_prefs(cx)?
                    .signature
                    .clone()
                    .filter(|s| !s.is_empty())?;
                Item::new(page, Kind::Signature { strokes }, (x, y), SIGN_SIZE)
            }
            Tool::Text => {
                // Starting where typed text would.
                let mut item = Item::new(
                    page,
                    Kind::Text {
                        text: "Text".into(),
                    },
                    (x, y),
                    TEXT_SIZE,
                );
                let (w, h) = item.box_size();
                item.center = [x + w / 2. - 0.1 * TEXT_SIZE, y + h / 2. - 0.6 * TEXT_SIZE];
                item
            }
        })
    }

    fn render_typing(
        &self,
        item: &Item,
        input: &Entity<InputState>,
        scale: f32,
        cx: &App,
    ) -> AnyElement {
        let (w, h) = item.box_size();
        let primary = cx.theme().primary;
        let font = item.size * scale;
        div()
            .absolute()
            .left(px((item.center[0] - w / 2.) * scale))
            .top(px((item.center[1] - h / 2.) * scale))
            .min_w(px(w * scale + font * 2.))
            .h(px(h * scale))
            .flex()
            .items_center()
            .border_1()
            .border_color(primary)
            .bg(gpui_kit::white())
            .text_color(gpui_kit::black())
            .font_family("Helvetica")
            .text_size(px(font))
            .child(Input::new(input).appearance(false).h_full())
            .into_any_element()
    }

    fn render_handles(&self, item: &Item, scale: f32, cx: &App) -> AnyElement {
        let primary = cx.theme().primary;
        let corners = item.corners();
        let top = {
            let (a, b) = (corners[0], corners[1]);
            ((a.0 + b.0) / 2., (a.1 + b.1) / 2.)
        };
        let turn = item.turn_handle(TURN_OUT / scale);
        canvas(
            |_, _, _| {},
            move |bounds, _, window, _| {
                let at = |p: (f32, f32)| bounds.origin + point(px(p.0 * scale), px(p.1 * scale));
                let mut outline = PathBuilder::stroke(px(1.));
                outline.move_to(at(corners[0]));
                for &c in &corners[1..] {
                    outline.line_to(at(c));
                }
                outline.close();
                outline.move_to(at(top));
                outline.line_to(at(turn));
                if let Ok(path) = outline.build() {
                    window.paint_path(path, primary);
                }
                let dot = |p: (f32, f32), round: bool| {
                    let c = at(p);
                    let r = px(4.5);
                    let q = fill(
                        Bounds::new(c - point(r, r), size(r * 2., r * 2.)),
                        gpui_kit::white(),
                    )
                    .border_widths(px(1.5))
                    .border_color(primary);
                    if round { q.corner_radii(r) } else { q }
                };
                for &c in &corners {
                    window.paint_quad(dot(c, false));
                }
                window.paint_quad(dot(turn, true));
            },
        )
        .absolute()
        .size_full()
        .into_any_element()
    }

    /// Sign ▾: draw a signature, sign with a Digital ID, or manage IDs.
    fn render_sign_menu(&self, why: Option<String>, cx: &mut Context<Self>) -> AnyElement {
        let tool = self.ann.tool;
        let this = cx.entity().downgrade();
        Button::new("pdf-tool-sign")
            .xsmall()
            .map(|b| {
                if matches!(tool, Tool::Sign | Tool::DigitalId) {
                    b.outline()
                } else {
                    b.ghost()
                }
            })
            .label("Sign")
            .dropdown_caret(true)
            .disabled(why.is_some())
            .tooltip(why.unwrap_or_else(|| "Sign this document".into()))
            .dropdown_menu(move |menu, _, _| {
                let (draw, digital, manage) = (this.clone(), this.clone(), this.clone());
                menu.item(
                    PopupMenuItem::new("Draw Signature")
                        .checked(tool == Tool::Sign)
                        .on_click(move |_, _, cx| {
                            draw.update(cx, |v, cx| v.set_tool(Tool::Sign, cx)).ok();
                        }),
                )
                .item(
                    PopupMenuItem::new("Sign with Digital ID…").on_click(move |_, _, cx| {
                        digital
                            .update(cx, |v, cx| v.set_tool(Tool::DigitalId, cx))
                            .ok();
                    }),
                )
                .separator()
                .item(
                    PopupMenuItem::new("Manage Digital IDs…").on_click(move |_, _, cx| {
                        manage.update(cx, |_, cx| cx.emit(PdfEvent::ManageIds)).ok();
                    }),
                )
            })
            .into_any_element()
    }

    /// What a click on the pages will do and how to stop, while it isn't
    /// the usual selecting: `(what, the key that stops, what it does)`.
    pub(super) fn mode_words(&self) -> Option<(&'static str, &'static str, &'static str)> {
        if self.ann.editing.is_some() {
            return Some(("Type the text", "Enter", "to finish"));
        }
        if self.ann.pad.is_some() || self.ann.confirming || self.digital.dialog.is_some() {
            return None;
        }
        Some(match self.ann.tool {
            Tool::Select => return None,
            Tool::Text => ("Click where the text goes", "Esc", "to stop"),
            Tool::Tick => ("Click to add ticks", "Esc", "to stop"),
            Tool::Cross => ("Click to add crosses", "Esc", "to stop"),
            Tool::Sign => ("Click where your signature goes", "Esc", "to stop"),
            Tool::DigitalId => ("Drag a box for the signature, or click", "Esc", "to cancel"),
        })
    }

    /// The banner saying what a click on the pages will do, beside the
    /// tool buttons, with a way to stop.
    pub(super) fn render_mode_hint(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let (what, key, stop) = self.mode_words()?;
        let theme = cx.theme();
        let (accent, fg, muted, border, bg) = (
            theme.primary,
            theme.foreground,
            theme.muted_foreground,
            theme.border,
            theme.background,
        );
        Some(
            div()
                .id("pdf-mode-hint")
                .flex()
                .min_w_0()
                .items_center()
                .gap(px(6.))
                .h(px(26.))
                .pl(px(10.))
                .pr(px(2.))
                .mr(px(6.))
                .rounded_full()
                .bg(accent.opacity(0.14))
                .border_1()
                .border_color(accent.opacity(0.55))
                .text_sm()
                .text_color(fg)
                .child(
                    div()
                        .min_w_0()
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_ellipsis()
                        .font_weight(FontWeight::MEDIUM)
                        .child(what),
                )
                .child(
                    div()
                        .flex_none()
                        .px(px(5.))
                        .rounded(px(4.))
                        .border_1()
                        .border_color(border)
                        .bg(bg)
                        .text_xs()
                        .child(key),
                )
                .child(
                    div()
                        .flex_none()
                        .whitespace_nowrap()
                        .text_color(muted)
                        .child(stop),
                )
                .child(
                    Button::new("pdf-mode-stop")
                        .xsmall()
                        .ghost()
                        .icon(gpui_kit::component::IconName::Close)
                        .tooltip("Stop (Esc)")
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.cancel_items(window, cx);
                        })),
                )
                .into_any_element(),
        )
    }

    /// The tool buttons for the toolbar.
    pub(super) fn render_tools(&self, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let tool = self.ann.tool;
        let why = self.tools_blocked().map(String::from).or_else(|| {
            self.ann.saveable.err().map(|e| {
                let mut s = e.to_string();
                if let Some(f) = s.get_mut(0..1) {
                    f.make_ascii_uppercase();
                }
                s
            })
        });
        let permanent_why = why.clone().or(self.permanent_blocked().map(String::from));
        let button = |id: &'static str, t: Tool, tip: &'static str| {
            Button::new(id)
                .xsmall()
                .map(|b| if tool == t { b.outline() } else { b.ghost() })
                .disabled(why.is_some())
                .tooltip(why.clone().unwrap_or_else(|| tip.into()))
                .on_click(cx.listener(move |this, _, _, cx| this.set_tool(t, cx)))
        };
        let mut out = vec![
            button("pdf-tool-text", Tool::Text, "Add text")
                .label("Text")
                .into_any_element(),
            button("pdf-tool-tick", Tool::Tick, "Add ticks")
                .icon(gpui_kit::component::IconName::Check)
                .into_any_element(),
            button("pdf-tool-cross", Tool::Cross, "Add crosses")
                .icon(gpui_kit::component::IconName::Close)
                .into_any_element(),
            self.render_sign_menu(why.clone(), cx),
        ];
        out.push(
            Button::new("pdf-make-permanent")
                .xsmall()
                .ghost()
                .label("Make Permanent")
                .disabled(permanent_why.is_some() || self.ann.items.is_empty())
                .tooltip(permanent_why.unwrap_or_else(|| {
                    "Make what you added part of the page, so it can't be moved, changed or \
                     removed"
                        .into()
                }))
                .on_click(cx.listener(|this, _, _, cx| this.ask_permanent(cx)))
                .into_any_element(),
        );
        if tool == Tool::Sign {
            out.push(
                Button::new("pdf-new-signature")
                    .xsmall()
                    .ghost()
                    .label("New Signature")
                    .on_click(cx.listener(|this, _, _, cx| this.redraw_signature(cx)))
                    .into_any_element(),
            );
        }
        out
    }

    /// The signature pad, over the pages, if it's open.
    pub(super) fn render_pad(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let pad = self.ann.pad.as_ref()?;
        let theme = cx.theme();
        let (bg, border, muted) = (theme.popover, theme.border, theme.muted_foreground);
        let strokes = pad.strokes.clone();
        let empty = strokes.is_empty();
        let this = cx.entity();
        let area = canvas(
            move |bounds, _, cx| {
                this.update(cx, |v, _| {
                    if let Some(pad) = &mut v.ann.pad {
                        pad.area = bounds;
                    }
                });
            },
            move |bounds, _, window, _| {
                let ink = gpui_kit::rgb(0x10_28_80);
                for stroke in &strokes {
                    let mut path = PathBuilder::stroke(px(2.5));
                    let at = |p: (f32, f32)| bounds.origin + point(px(p.0), px(p.1));
                    path.move_to(at(stroke[0]));
                    if stroke.len() == 1 {
                        path.line_to(at((stroke[0].0 + 0.5, stroke[0].1)));
                    }
                    for &p in &stroke[1..] {
                        path.line_to(at(p));
                    }
                    if let Ok(p) = path.build() {
                        window.paint_path(p, ink);
                    }
                }
            },
        )
        .size_full();
        let baseline = div()
            .absolute()
            .left(px(24.))
            .right(px(24.))
            .top(px(PAD_H * 0.72))
            .h(px(1.))
            .bg(gpui_kit::rgb(0xc8_c8_c8));
        Some(
            div()
                .id("pdf-signature-pad")
                .absolute()
                .inset_0()
                .flex()
                .items_center()
                .justify_center()
                .bg(gpui_kit::black().opacity(0.25))
                .occlude()
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(10.))
                        .p(px(14.))
                        .rounded(px(10.))
                        .bg(bg)
                        .border_1()
                        .border_color(border)
                        .shadow_lg()
                        .font_family(UI_FONT)
                        .child(div().text_base().child("Draw your signature"))
                        .child(
                            div()
                                .id("pdf-signature-area")
                                .relative()
                                .w(px(PAD_W))
                                .h(px(PAD_H))
                                .rounded(px(6.))
                                .bg(gpui_kit::white())
                                .border_1()
                                .border_color(border)
                                .cursor_crosshair()
                                .child(baseline)
                                .child(area)
                                .on_mouse_down(MouseButton::Left, cx.listener(Self::pad_down))
                                .on_mouse_move(cx.listener(Self::pad_move))
                                .on_mouse_up(MouseButton::Left, cx.listener(Self::pad_up))
                                .on_mouse_up_out(MouseButton::Left, cx.listener(Self::pad_up)),
                        )
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(6.))
                                .child(
                                    div()
                                        .flex_1()
                                        .text_xs()
                                        .text_color(muted)
                                        .child("Kept on this computer to sign with again."),
                                )
                                .child(
                                    Button::new("pdf-pad-clear")
                                        .small()
                                        .ghost()
                                        .label("Clear")
                                        .disabled(empty)
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            if let Some(pad) = &mut this.ann.pad {
                                                pad.strokes.clear();
                                            }
                                            cx.notify();
                                        })),
                                )
                                .child(
                                    Button::new("pdf-pad-cancel")
                                        .small()
                                        .ghost()
                                        .label("Cancel")
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.cancel_items(window, cx);
                                        })),
                                )
                                .child(
                                    Button::new("pdf-pad-done")
                                        .small()
                                        .primary()
                                        .label("Use Signature")
                                        .disabled(empty)
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.pad_done(window, cx)
                                        })),
                                ),
                        ),
                )
                .into_any_element(),
        )
    }

    /// Add `item`, as if placed by hand.
    #[cfg(test)]
    pub fn add_item(&mut self, item: Item, cx: &mut Context<Self>) {
        let before = self.ann.items.clone();
        self.ann.items.push(item);
        self.push_undo(before, cx);
        cx.notify();
    }

    #[cfg(test)]
    pub(super) fn pad_area(&self) -> Option<Bounds<Pixels>> {
        self.ann.pad.as_ref().map(|p| p.area)
    }

    #[cfg(test)]
    pub fn items_len(&self) -> usize {
        self.ann.items.len()
    }

    #[cfg(test)]
    pub(super) fn ann_previews(&self) -> usize {
        self.ann.previews.len()
    }

    #[cfg(test)]
    pub(super) fn editing(&self) -> Option<usize> {
        self.ann.editing.as_ref().map(|e| e.index)
    }

    /// The question before making items permanent, over the pages.
    pub(super) fn render_confirm(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        if !self.ann.confirming {
            return None;
        }
        let theme = cx.theme();
        let (bg, border, muted) = (theme.popover, theme.border, theme.muted_foreground);
        Some(
            div()
                .id("pdf-confirm-permanent")
                .absolute()
                .inset_0()
                .flex()
                .items_center()
                .justify_center()
                .bg(gpui_kit::black().opacity(0.25))
                .occlude()
                .child(
                    div()
                        .w(px(400.))
                        .flex()
                        .flex_col()
                        .gap(px(10.))
                        .p(px(16.))
                        .rounded(px(10.))
                        .bg(bg)
                        .border_1()
                        .border_color(border)
                        .shadow_lg()
                        .font_family(UI_FONT)
                        .child(div().text_base().child("Make your additions permanent?"))
                        .child(div().text_sm().child(
                            "Your text, ticks, crosses and signature become part of the page \
                             itself. Everyone still sees them, but they can no longer be moved, \
                             changed or removed, here or in any other app.",
                        ))
                        .child(
                            div()
                                .text_xs()
                                .text_color(muted)
                                .child("You can undo this until you close the tab."),
                        )
                        .child(
                            div()
                                .flex()
                                .justify_end()
                                .gap(px(6.))
                                .child(
                                    Button::new("pdf-permanent-cancel")
                                        .small()
                                        .ghost()
                                        .label("Cancel")
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.ann.confirming = false;
                                            cx.notify();
                                        })),
                                )
                                .child(
                                    Button::new("pdf-permanent-ok")
                                        .small()
                                        .primary()
                                        .label("Make Permanent")
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.make_permanent(cx);
                                            this.focus.focus(window, cx);
                                        })),
                                ),
                        ),
                )
                .into_any_element(),
        )
    }

    /// Whether the pages want a crosshair: a tool is ready to place.
    pub(super) fn placing(&self) -> bool {
        self.ann.tool != Tool::Select
    }
}
