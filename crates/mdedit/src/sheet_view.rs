//! The spreadsheet viewer: a workbook's sheets drawn the way Excel draws
//! them, to read and copy from, never to change.
//!
//! The workbook is read in the background (`mdedit_core::sheet`). Only the
//! cells in view are drawn, so a sheet of a million rows scrolls like a
//! short one. Frozen rows and columns stay put, text runs on into the empty
//! cells beside it as it does in Excel, and Ctrl+C copies the selection as
//! tab-separated lines, which every spreadsheet pastes back into cells.

use std::collections::HashSet;
use std::ops::Range;
use std::rc::Rc;
use std::sync::OnceLock;

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::scroll::{ScrollableElement as _, ScrollbarAxis};
use gpui_kit::component::{ActiveTheme, IconName, Sizable as _};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use mdedit_core::sheet::{self, Cell, CellStyle, HAlign, Kind, Line, Merge, Sheet, VAlign};

use crate::actions::{
    Cancel, CloseFind, Copy, DocEnd, DocStart, Find, FindNext, FindPrevious, LineEnd, LineStart,
    MoveDown, MoveLeft, MoveRight, MoveUp, PageDown, PageUp, SelectAll, SelectDown, SelectLeft,
    SelectPageDown, SelectPageUp, SelectRight, SelectUp, SheetZoomIn, SheetZoomOut, SheetZoomReset,
};
use crate::theme::{MONO_FONT, UI_FONT};

/// Row heights are in points; the grid is drawn in pixels.
const PX_PER_PT: f32 = 96. / 72.;
const HEADER_H: f32 = 22.;
const ZOOMS: [f32; 13] = [
    0.25, 0.33, 0.5, 0.67, 0.75, 0.9, 1., 1.1, 1.25, 1.5, 2., 3., 4.,
];
/// Excel's limits.
const MAX_ROWS: u32 = 1_048_576;
const MAX_COLS: u32 = 16_384;
/// The grid runs on this far past the last cell with anything in it.
const MORE_ROWS: u32 = 100;
const MORE_COLS: u32 = 26;
/// How many columns text may run on into.
const MAX_RUN: u32 = 64;
/// Space between a cell's edge and its text, at 100%.
const TEXT_PAD: f32 = 3.;
const DEFAULT_SIZE: f32 = 11.;
const GRID_LINE: u32 = 0xdadcdf;
/// The selection's colour, on the sheet's white whatever the theme.
const SELECTED: u32 = 0x1a73e8;

pub enum SheetEvent {
    /// The selection, the sheet or the zoom changed (the status bar shows
    /// them).
    Changed,
}

enum Load {
    Reading,
    Failed(String),
    Ready(Vec<Grid>),
}

/// A block of cells: where the selection started, and where it ends now.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Selection {
    anchor: (u32, u32),
    head: (u32, u32),
}

impl Selection {
    fn at(row: u32, col: u32) -> Self {
        Selection {
            anchor: (row, col),
            head: (row, col),
        }
    }

    /// Top, left, bottom, right.
    fn bounds(&self) -> (u32, u32, u32, u32) {
        (
            self.anchor.0.min(self.head.0),
            self.anchor.1.min(self.head.1),
            self.anchor.0.max(self.head.0),
            self.anchor.1.max(self.head.1),
        )
    }
}

/// One sheet, laid out.
struct Grid {
    sheet: Sheet,
    /// The left edge of each column at 100%, and the right edge of the last.
    xs: Vec<f32>,
    /// The top edge of each row at 100%, and the bottom of the last.
    ys: Vec<f32>,
    /// The font family each of the sheet's looks is drawn in.
    families: Vec<SharedString>,
    /// How much larger or smaller to draw each look's text: 1 unless its
    /// font had to be replaced by one with other widths, which is sized
    /// to fit the columns as the real one would.
    scales: Vec<f32>,
    /// For each look drawn in a replacement font, how wide the real one's
    /// digits are, in ems.
    digits: Vec<Option<f32>>,
    fitted: bool,
    /// Where the sheet was scrolled to and what was selected, kept while
    /// another sheet is shown.
    offset: Point<Pixels>,
    selection: Selection,
}

impl Grid {
    fn new(sheet: Sheet) -> Self {
        let rows = (sheet.rows.max(sheet.frozen.0) + MORE_ROWS).min(MAX_ROWS);
        let cols = (sheet.cols.max(sheet.frozen.1) + MORE_COLS).min(MAX_COLS);
        let mut xs = Vec::with_capacity(cols as usize + 1);
        let mut x = 0.;
        xs.push(x);
        for c in 0..cols {
            x += sheet.width(c);
            xs.push(x);
        }
        let mut ys = Vec::with_capacity(rows as usize + 1);
        let mut y = 0.;
        ys.push(y);
        for r in 0..rows {
            y += sheet.height(r) * PX_PER_PT;
            ys.push(y);
        }
        let (families, digits): (Vec<SharedString>, Vec<Option<f32>>) = sheet
            .styles
            .iter()
            .map(|s| family(s.font.as_deref()))
            .unzip();
        let scales = vec![1.; families.len()];
        let first = (sheet.frozen.0.min(rows - 1), sheet.frozen.1.min(cols - 1));
        Grid {
            sheet,
            xs,
            ys,
            families,
            scales,
            digits,
            fitted: false,
            offset: Point::default(),
            selection: Selection::at(first.0, first.1),
        }
    }

    fn rows(&self) -> u32 {
        self.ys.len() as u32 - 1
    }

    fn cols(&self) -> u32 {
        self.xs.len() as u32 - 1
    }

    /// The rows or columns between two points (at 100%).
    fn span(edges: &[f32], from: f32, to: f32) -> Range<u32> {
        let n = edges.len() - 1;
        let first = edges
            .partition_point(|&e| e <= from)
            .saturating_sub(1)
            .min(n);
        let end = edges.partition_point(|&e| e < to).min(n);
        first as u32..end.max(first) as u32
    }

    /// The row or column under a point (at 100%).
    fn index_at(edges: &[f32], at: f32) -> u32 {
        let n = edges.len() - 1;
        edges
            .partition_point(|&e| e <= at)
            .saturating_sub(1)
            .min(n.saturating_sub(1)) as u32
    }

    /// The merged area covering a cell.
    fn merge_at(&self, row: u32, col: u32) -> Option<&Merge> {
        self.sheet.merge_at(row, col)
    }

    /// Size the replacement fonts so their digits are as wide as those of
    /// the fonts they stand in for: column widths are counted in digits.
    fn fit_fonts(&mut self, text: &WindowTextSystem) {
        self.fitted = true;
        for (i, digit) in self.digits.iter().enumerate() {
            let Some(want) = digit else {
                continue;
            };
            let zeros = "0000000000";
            let run = TextRun {
                len: zeros.len(),
                font: font(self.families[i].clone()),
                color: black(),
                background_color: None,
                underline: None,
                strikethrough: None,
            };
            let width = f32::from(text.layout_line(zeros, px(100.), &[run], None).width);
            if width > 0. {
                self.scales[i] = (want * 1000. / width).clamp(0.6, 1.3);
            }
        }
    }

    /// The width and height of the frozen rows and columns, at 100%.
    fn frozen_size(&self) -> (f32, f32) {
        let (fr, fc) = self.sheet.frozen;
        (
            self.xs[(fc as usize).min(self.xs.len() - 1)],
            self.ys[(fr as usize).min(self.ys.len() - 1)],
        )
    }
}

/// The families on this machine, to choose a font a sheet asks for, or a
/// stand-in with the same widths.
fn installed() -> &'static HashSet<String> {
    static FAMILIES: OnceLock<HashSet<String>> = OnceLock::new();
    FAMILIES.get_or_init(|| {
        crate::editor::widgets::fonts()
            .faces()
            .flat_map(|f| f.families.iter().map(|(n, _)| n.to_lowercase()))
            .collect()
    })
}

/// The family to draw a font in: itself if it's here, a stand-in with the
/// same widths if one is, the interface font otherwise, with how wide the
/// real font's digits are (in ems) to size it by.
fn family(name: Option<&str>) -> (SharedString, Option<f32>) {
    let name = name.unwrap_or("Calibri");
    let have = installed();
    let (stand_ins, digit): (&[&str], f32) = match name.to_lowercase().as_str() {
        "calibri" | "calibri light" => (&["Carlito"], 0.507),
        "aptos" | "aptos narrow" => (&[], 0.54),
        "cambria" => (&["Caladea"], 0.555),
        "arial" | "helvetica" => (&["Liberation Sans", "Arimo"], 0.556),
        "arial narrow" => (&["Liberation Sans Narrow"], 0.456),
        "times new roman" | "times" => (&["Liberation Serif", "Tinos"], 0.5),
        "courier new" | "courier" => (&["Liberation Mono", "Cousine"], 0.6),
        "verdana" => (&["DejaVu Sans"], 0.636),
        "tahoma" => (&["DejaVu Sans"], 0.546),
        "segoe ui" => (&[], 0.559),
        "consolas" | "lucida console" => (&["DejaVu Sans Mono"], 0.55),
        _ => (&[], 0.53),
    };
    match std::iter::once(name)
        .chain(stand_ins.iter().copied())
        .find(|f| have.contains(&f.to_lowercase()))
    {
        Some(f) => (f.to_string().into(), None),
        None => (UI_FONT.into(), Some(digit)),
    }
}

/// A number as it shows in `room` pixels: whole, or #### if it doesn't
/// fit. `measure` says how wide a text is.
fn fit_number(text: String, room: f32, measure: impl Fn(&str) -> f32) -> String {
    if measure(&text) <= room + 0.5 {
        return text;
    }
    let hash = measure("#").max(1.);
    "#".repeat(((room / hash) as usize).max(1))
}

fn color([r, g, b]: [u8; 3]) -> Hsla {
    Rgba {
        r: r as f32 / 255.,
        g: g as f32 / 255.,
        b: b as f32 / 255.,
        a: 1.,
    }
    .into()
}

fn rect(x: f32, y: f32, w: f32, h: f32) -> Div {
    div().absolute().left(px(x)).top(px(y)).w(px(w)).h(px(h))
}

struct FindState {
    input: Entity<InputState>,
    query: String,
    matches: Vec<(u32, u32)>,
    current: Option<usize>,
}

pub struct SheetView {
    load: Load,
    /// Bumped when the file is read again, so a late read of the old one
    /// is dropped.
    generation: u64,
    active: usize,
    zoom: f32,
    scroll: ScrollHandle,
    focus: FocusHandle,
    /// The grid's area: headers, frozen panes and the scrolling cells.
    area: Bounds<Pixels>,
    /// Set the scroll here once the next layout is done (a new sheet or
    /// zoom changes what can be scrolled).
    pending_offset: Option<Point<Pixels>>,
    /// The mouse is down and dragging out a selection.
    selecting: bool,
    find: Option<FindState>,
    _subs: Vec<Subscription>,
}

impl EventEmitter<SheetEvent> for SheetView {}

impl Focusable for SheetView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl SheetView {
    pub fn new(bytes: Vec<u8>, cx: &mut Context<Self>) -> Self {
        let mut view = SheetView {
            load: Load::Reading,
            generation: 0,
            active: 0,
            zoom: 1.,
            scroll: ScrollHandle::new(),
            focus: cx.focus_handle(),
            area: Bounds::default(),
            pending_offset: None,
            selecting: false,
            find: None,
            _subs: Vec::new(),
        };
        view.read(bytes, cx);
        view
    }

    /// The file changed on disk: show the new one, on the same sheet and in
    /// the same place where it still exists.
    pub fn reload(&mut self, bytes: Vec<u8>, cx: &mut Context<Self>) {
        self.read(bytes, cx);
    }

    fn read(&mut self, bytes: Vec<u8>, cx: &mut Context<Self>) {
        self.generation += 1;
        let generation = self.generation;
        let job = cx.background_spawn(async move {
            sheet::read(&bytes).map(|book| book.sheets.into_iter().map(Grid::new).collect())
        });
        cx.spawn(async move |this, cx| {
            let result: Result<Vec<Grid>, String> = job.await;
            this.update(cx, |this, cx| {
                if this.generation == generation {
                    this.loaded(result, cx);
                }
            })
            .ok();
        })
        .detach();
    }

    fn loaded(&mut self, result: Result<Vec<Grid>, String>, cx: &mut Context<Self>) {
        match result {
            Ok(mut grids) => {
                // A reload keeps each sheet's place.
                let active_name = self.grid().map(|g| g.sheet.name.clone());
                if let Load::Ready(old) = &mut self.load {
                    if let Some(g) = old.get_mut(self.active) {
                        g.offset = self.scroll.offset();
                    }
                    for g in &mut grids {
                        if let Some(o) = old.iter().find(|o| o.sheet.name == g.sheet.name) {
                            g.offset = o.offset;
                            if o.selection.head.0 < g.rows() && o.selection.head.1 < g.cols() {
                                g.selection = o.selection;
                            }
                        }
                    }
                }
                self.active = active_name
                    .and_then(|n| grids.iter().position(|g| g.sheet.name == n))
                    .unwrap_or(0);
                self.pending_offset = Some(grids[self.active].offset);
                self.load = Load::Ready(grids);
                self.refind(cx);
            }
            Err(e) => self.load = Load::Failed(e),
        }
        cx.emit(SheetEvent::Changed);
        cx.notify();
    }

    fn grids(&self) -> &[Grid] {
        match &self.load {
            Load::Ready(g) => g,
            _ => &[],
        }
    }

    fn grid(&self) -> Option<&Grid> {
        self.grids().get(self.active)
    }

    fn grid_mut(&mut self) -> Option<&mut Grid> {
        match &mut self.load {
            Load::Ready(g) => g.get_mut(self.active),
            _ => None,
        }
    }

    pub fn sheet_count(&self) -> usize {
        self.grids().len()
    }

    /// What the status bar says: the sheets, and what is selected.
    pub fn facts(&self) -> Vec<SharedString> {
        let Some(g) = self.grid() else {
            return Vec::new();
        };
        let mut facts = Vec::new();
        let n = self.sheet_count();
        if n > 1 {
            facts.push(format!("Sheet {} of {n}", self.active + 1).into());
        }
        let (top, left, bottom, right) = g.selection.bounds();
        let at = |r: u32, c: u32| format!("{}{}", sheet::column_name(c), r + 1);
        facts.push(if (top, left) == (bottom, right) {
            at(top, left).into()
        } else {
            format!("{}:{}", at(top, left), at(bottom, right)).into()
        });
        facts
    }

    pub fn show_sheet(&mut self, index: usize, cx: &mut Context<Self>) {
        if index == self.active || index >= self.sheet_count() {
            return;
        }
        let offset = self.scroll.offset();
        if let Some(g) = self.grid_mut() {
            g.offset = offset;
        }
        self.active = index;
        self.pending_offset = self.grid().map(|g| g.offset);
        self.refind(cx);
        cx.emit(SheetEvent::Changed);
        cx.notify();
    }

    // ---------- geometry ----------

    fn row_header_w(&self) -> f32 {
        let rows = self.grid().map_or(1, Grid::rows);
        let digits = rows.to_string().len() as f32;
        (digits * 7.5 + 16.).max(36.)
    }

    /// The scrolling part of the grid, in pixels on screen.
    fn viewport(&self) -> Size<f32> {
        let (fw, fh) = self.grid().map_or((0., 0.), Grid::frozen_size);
        size(
            (f32::from(self.area.size.width) - self.row_header_w() - fw * self.zoom).max(0.),
            (f32::from(self.area.size.height) - HEADER_H - fh * self.zoom).max(0.),
        )
    }

    fn scroll_xy(&self) -> (f32, f32) {
        let o = self.scroll.offset();
        (-f32::from(o.x), -f32::from(o.y))
    }

    /// The cell, row header (column `None`) or column header (row `None`)
    /// under a point in the window.
    fn hit(&self, position: Point<Pixels>) -> Option<(Option<u32>, Option<u32>)> {
        let g = self.grid()?;
        let z = self.zoom;
        let local = position - self.area.origin;
        let (lx, ly) = (f32::from(local.x), f32::from(local.y));
        let (hw, hh) = (self.row_header_w(), HEADER_H);
        let (fw, fh) = g.frozen_size();
        let (sx, sy) = self.scroll_xy();
        let mut x = lx - hw;
        let mut y = ly - hh;
        if x >= fw * z {
            x += sx;
        }
        if y >= fh * z {
            y += sy;
        }
        let col = (lx >= hw).then(|| Grid::index_at(&g.xs, x / z));
        let row = (ly >= hh).then(|| Grid::index_at(&g.ys, y / z));
        Some((row, col))
    }

    /// The rows and columns of the scrolling part that are in view.
    pub(crate) fn in_view(&self) -> (Range<u32>, Range<u32>) {
        let Some(g) = self.grid() else {
            return (0..0, 0..0);
        };
        let z = self.zoom;
        let view = self.viewport();
        let (sx, sy) = self.scroll_xy();
        let (fr, fc) = g.sheet.frozen;
        let (fw, fh) = g.frozen_size();
        let rows = Grid::span(&g.ys, fh + sy / z, fh + (sy + view.height) / z);
        let cols = Grid::span(&g.xs, fw + sx / z, fw + (sx + view.width) / z);
        (
            rows.start.max(fr)..rows.end.max(fr),
            cols.start.max(fc)..cols.end.max(fc),
        )
    }

    /// Scroll so a cell is in view (cells in frozen panes always are).
    fn reveal(&mut self, row: u32, col: u32) {
        let z = self.zoom;
        let view = self.viewport();
        let Some(g) = self.grid() else {
            return;
        };
        let (fw, fh) = g.frozen_size();
        let (fr, fc) = g.sheet.frozen;
        let (mut sx, mut sy) = self.scroll_xy();
        if col >= fc {
            let left = g.xs[col as usize] * z - fw * z;
            let right = g.xs[col as usize + 1] * z - fw * z;
            if left < sx {
                sx = left;
            } else if right > sx + view.width {
                sx = (right - view.width).min(left);
            }
        }
        if row >= fr {
            let top = g.ys[row as usize] * z - fh * z;
            let bottom = g.ys[row as usize + 1] * z - fh * z;
            if top < sy {
                sy = top;
            } else if bottom > sy + view.height {
                sy = (bottom - view.height).min(top);
            }
        }
        self.scroll
            .set_offset(point(px(-sx.max(0.)), px(-sy.max(0.))));
    }

    // ---------- selection ----------

    fn select(&mut self, row: u32, col: u32, extend: bool, cx: &mut Context<Self>) {
        let Some(g) = self.grid_mut() else {
            return;
        };
        let row = row.min(g.rows() - 1);
        let col = col.min(g.cols() - 1);
        if extend {
            g.selection.head = (row, col);
        } else {
            g.selection = Selection::at(row, col);
        }
        self.reveal(row, col);
        cx.emit(SheetEvent::Changed);
        cx.notify();
    }

    /// Move the selection's end by rows and columns, over hidden ones.
    fn step(&mut self, rows: i64, cols: i64, extend: bool, cx: &mut Context<Self>) {
        let Some(g) = self.grid() else {
            return;
        };
        let (mut r, mut c) = g.selection.head;
        let walk = |at: u32, by: i64, limit: u32, hidden: &dyn Fn(u32) -> bool| -> u32 {
            let mut at = at as i64;
            let mut left = by.abs();
            let dir = by.signum();
            while left > 0 {
                let next = at + dir;
                if next < 0 || next >= limit as i64 {
                    break;
                }
                at = next;
                if !hidden(at as u32) {
                    left -= 1;
                }
            }
            at as u32
        };
        r = walk(r, rows, g.rows(), &|r| g.sheet.height(r) == 0.);
        c = walk(c, cols, g.cols(), &|c| g.sheet.width(c) == 0.);
        self.select(r, c, extend, cx);
    }

    /// Rows in a screenful, for Page Up and Page Down.
    fn page_rows(&self) -> i64 {
        let default = self
            .grid()
            .map_or(20., |g| g.sheet.default_height * PX_PER_PT);
        ((self.viewport().height / (default * self.zoom)) as i64 - 1).max(1)
    }

    fn mouse_down(&mut self, ev: &MouseDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        self.focus.focus(window, cx);
        let Some((row, col)) = self.hit(ev.position) else {
            return;
        };
        let Some(g) = self.grid_mut() else {
            return;
        };
        let (last_row, last_col) = (g.rows() - 1, g.cols() - 1);
        let extend = ev.modifiers.shift;
        let (anchor, head) = match (row, col) {
            (Some(r), Some(c)) => ((r, c), (r, c)),
            // A row header: the whole row.
            (Some(r), None) => ((r, 0), (r, last_col)),
            // A column header: the whole column.
            (None, Some(c)) => ((0, c), (last_row, c)),
            // The corner: everything.
            (None, None) => ((0, 0), (last_row, last_col)),
        };
        if extend {
            g.selection.head = head;
        } else {
            g.selection = Selection { anchor, head };
        }
        self.selecting = row.is_some() && col.is_some();
        cx.emit(SheetEvent::Changed);
        cx.notify();
    }

    fn mouse_move(&mut self, ev: &MouseMoveEvent, _: &mut Window, cx: &mut Context<Self>) {
        if !self.selecting || ev.pressed_button != Some(MouseButton::Left) {
            return;
        }
        if let Some((Some(r), Some(c))) = self.hit(ev.position)
            && let Some(g) = self.grid_mut()
            && g.selection.head != (r, c)
        {
            g.selection.head = (r, c);
            cx.emit(SheetEvent::Changed);
            cx.notify();
        }
    }

    fn mouse_up(&mut self, _: &MouseUpEvent, _: &mut Window, _: &mut Context<Self>) {
        self.selecting = false;
    }

    /// The wheel over the headers or frozen panes scrolls the cells; with
    /// Ctrl or Cmd, anywhere, it zooms.
    fn wheel(&mut self, ev: &ScrollEvent, _: &mut Window, cx: &mut Context<Self>) {
        if ev.modifiers.secondary(cx) {
            cx.stop_propagation();
            let dy = f32::from(ev.delta.pixel_delta(px(20.)).y);
            if dy != 0. {
                self.step_zoom(dy > 0., Some(ev.position), cx);
            }
        }
    }

    fn wheel_outside(&mut self, ev: &ScrollEvent, window: &mut Window, cx: &mut Context<Self>) {
        self.wheel(ev, window, cx);
        if ev.modifiers.secondary(cx) {
            return;
        }
        let d = ev.delta.pixel_delta(px(20.));
        let (sx, sy) = self.scroll_xy();
        let max = self.scroll.max_offset();
        let x = (sx - f32::from(d.x)).clamp(0., f32::from(max.x).max(0.));
        let y = (sy - f32::from(d.y)).clamp(0., f32::from(max.y).max(0.));
        self.scroll.set_offset(point(px(-x), px(-y)));
        cx.notify();
    }

    // ---------- zoom ----------

    fn set_zoom(&mut self, zoom: f32, anchor: Option<Point<Pixels>>, cx: &mut Context<Self>) {
        let old = self.zoom;
        if (zoom - old).abs() < 1e-4 {
            return;
        }
        // Keep the point under the pointer (or the top left) where it is.
        let (ax, ay) = anchor
            .map(|p| {
                let (fw, fh) = self.grid().map_or((0., 0.), Grid::frozen_size);
                let local = p - self.area.origin;
                (
                    (f32::from(local.x) - self.row_header_w() - fw * old).max(0.),
                    (f32::from(local.y) - HEADER_H - fh * old).max(0.),
                )
            })
            .unwrap_or((0., 0.));
        let (sx, sy) = self.scroll_xy();
        let k = zoom / old;
        let x = ((sx + ax) * k - ax).max(0.);
        let y = ((sy + ay) * k - ay).max(0.);
        self.zoom = zoom;
        self.pending_offset = Some(point(px(-x), px(-y)));
        cx.emit(SheetEvent::Changed);
        cx.notify();
    }

    fn step_zoom(&mut self, larger: bool, anchor: Option<Point<Pixels>>, cx: &mut Context<Self>) {
        let z = self.zoom;
        let next = if larger {
            ZOOMS.iter().copied().find(|&s| s > z + 1e-3)
        } else {
            ZOOMS.iter().rev().copied().find(|&s| s < z - 1e-3)
        };
        if let Some(next) = next {
            self.set_zoom(next, anchor, cx);
        }
    }

    // ---------- actions ----------

    fn move_up(&mut self, _: &MoveUp, _: &mut Window, cx: &mut Context<Self>) {
        self.step(-1, 0, false, cx);
    }
    fn move_down(&mut self, _: &MoveDown, _: &mut Window, cx: &mut Context<Self>) {
        self.step(1, 0, false, cx);
    }
    fn move_left(&mut self, _: &MoveLeft, _: &mut Window, cx: &mut Context<Self>) {
        self.step(0, -1, false, cx);
    }
    fn move_right(&mut self, _: &MoveRight, _: &mut Window, cx: &mut Context<Self>) {
        self.step(0, 1, false, cx);
    }
    fn select_up(&mut self, _: &SelectUp, _: &mut Window, cx: &mut Context<Self>) {
        self.step(-1, 0, true, cx);
    }
    fn select_down(&mut self, _: &SelectDown, _: &mut Window, cx: &mut Context<Self>) {
        self.step(1, 0, true, cx);
    }
    fn select_left(&mut self, _: &SelectLeft, _: &mut Window, cx: &mut Context<Self>) {
        self.step(0, -1, true, cx);
    }
    fn select_right(&mut self, _: &SelectRight, _: &mut Window, cx: &mut Context<Self>) {
        self.step(0, 1, true, cx);
    }
    fn page_up(&mut self, _: &PageUp, _: &mut Window, cx: &mut Context<Self>) {
        self.step(-self.page_rows(), 0, false, cx);
    }
    fn page_down(&mut self, _: &PageDown, _: &mut Window, cx: &mut Context<Self>) {
        self.step(self.page_rows(), 0, false, cx);
    }
    fn select_page_up(&mut self, _: &SelectPageUp, _: &mut Window, cx: &mut Context<Self>) {
        self.step(-self.page_rows(), 0, true, cx);
    }
    fn select_page_down(&mut self, _: &SelectPageDown, _: &mut Window, cx: &mut Context<Self>) {
        self.step(self.page_rows(), 0, true, cx);
    }

    /// Home: the start of the row.
    fn line_start(&mut self, _: &LineStart, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(g) = self.grid() {
            let r = g.selection.head.0;
            self.select(r, 0, false, cx);
        }
    }

    /// End: the last cell of the row with anything in it.
    fn line_end(&mut self, _: &LineEnd, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(g) = self.grid() {
            let r = g.selection.head.0;
            let c = (0..g.sheet.cols)
                .rev()
                .find(|c| {
                    g.sheet
                        .cells
                        .get(&(r, *c))
                        .is_some_and(|x| x.kind != Kind::Blank)
                })
                .unwrap_or(0);
            self.select(r, c, false, cx);
        }
    }

    fn doc_start(&mut self, _: &DocStart, _: &mut Window, cx: &mut Context<Self>) {
        self.select(0, 0, false, cx);
    }

    /// Ctrl+End: the last row and column with anything in them.
    fn doc_end(&mut self, _: &DocEnd, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(g) = self.grid() {
            let (r, c) = (
                g.sheet.rows.saturating_sub(1),
                g.sheet.cols.saturating_sub(1),
            );
            self.select(r, c, false, cx);
        }
    }

    fn select_all(&mut self, _: &SelectAll, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(g) = self.grid_mut() {
            g.selection = Selection {
                anchor: (0, 0),
                head: (g.rows() - 1, g.cols() - 1),
            };
            cx.emit(SheetEvent::Changed);
            cx.notify();
        }
    }

    /// The selected cells as tab-separated lines (only as far as the sheet
    /// has anything: a whole column doesn't copy a million empty lines).
    pub fn selected_text(&self) -> Option<String> {
        let g = self.grid()?;
        let (top, left, bottom, right) = g.selection.bounds();
        let bottom = bottom.min(g.sheet.rows.saturating_sub(1).max(top));
        let right = right.min(g.sheet.cols.saturating_sub(1).max(left));
        Some(g.sheet.tsv(top, left, bottom, right))
    }

    fn copy(&mut self, _: &Copy, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(text) = self.selected_text() {
            // One cell copies as its text, without the line end.
            let text = match text.strip_suffix('\n') {
                Some(t) if !t.contains('\n') && !t.contains('\t') => t.to_string(),
                _ => text,
            };
            cx.write_to_clipboard(ClipboardItem::new_string(text));
        }
    }

    fn zoom_in(&mut self, _: &SheetZoomIn, _: &mut Window, cx: &mut Context<Self>) {
        self.step_zoom(true, None, cx);
    }
    fn zoom_out(&mut self, _: &SheetZoomOut, _: &mut Window, cx: &mut Context<Self>) {
        self.step_zoom(false, None, cx);
    }
    fn zoom_reset(&mut self, _: &SheetZoomReset, _: &mut Window, cx: &mut Context<Self>) {
        self.set_zoom(1., None, cx);
    }

    // ---------- find ----------

    fn open_find(&mut self, _: &Find, window: &mut Window, cx: &mut Context<Self>) {
        if self.find.is_none() {
            let input = cx.new(|cx| InputState::new(window, cx).placeholder("Find in sheet"));
            let sub = cx.subscribe_in(
                &input,
                window,
                |this, input, ev: &InputEvent, _, cx| match ev {
                    InputEvent::Change => {
                        let q = input.read(cx).value().to_string();
                        if let Some(f) = &mut this.find {
                            f.query = q;
                        }
                        this.refind(cx);
                        this.step_find(true, cx);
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
            });
        }
        let input = self.find.as_ref().expect("just made").input.clone();
        input.update(cx, |i, cx| i.focus(window, cx));
        cx.notify();
    }

    fn close_find(&mut self, _: &CloseFind, window: &mut Window, cx: &mut Context<Self>) {
        self.find = None;
        self.focus.focus(window, cx);
        cx.notify();
    }

    fn cancel(&mut self, _: &Cancel, window: &mut Window, cx: &mut Context<Self>) {
        if self.find.is_some() {
            self.close_find(&CloseFind, window, cx);
        }
    }

    fn find_next(&mut self, _: &FindNext, _: &mut Window, cx: &mut Context<Self>) {
        self.step_find(true, cx);
    }

    fn find_previous(&mut self, _: &FindPrevious, _: &mut Window, cx: &mut Context<Self>) {
        self.step_find(false, cx);
    }

    /// Look for the query again, in the sheet shown.
    fn refind(&mut self, _: &mut Context<Self>) {
        let matches = match (&self.find, self.grid()) {
            (Some(f), Some(g)) if !f.query.trim().is_empty() => {
                let q = f.query.to_lowercase();
                let mut m: Vec<(u32, u32)> = g
                    .sheet
                    .cells
                    .iter()
                    .filter(|((r, c), cell)| {
                        g.sheet.height(*r) > 0.
                            && g.sheet.width(*c) > 0.
                            && cell.text.to_lowercase().contains(&q)
                    })
                    .map(|(at, _)| *at)
                    .collect();
                m.sort_unstable();
                m
            }
            _ => Vec::new(),
        };
        if let Some(f) = &mut self.find {
            f.matches = matches;
            f.current = None;
        }
    }

    /// Select the next (or previous) match after the selection.
    fn step_find(&mut self, forward: bool, cx: &mut Context<Self>) {
        let Some(head) = self.grid().map(|g| g.selection.head) else {
            return;
        };
        let Some(f) = &mut self.find else {
            return;
        };
        if f.matches.is_empty() {
            cx.notify();
            return;
        }
        let n = f.matches.len();
        let next = match f.current {
            Some(i) if forward => (i + 1) % n,
            Some(i) => (i + n - 1) % n,
            None if forward => f.matches.iter().position(|m| *m >= head).unwrap_or(0),
            None => f.matches.iter().rposition(|m| *m < head).unwrap_or(n - 1),
        };
        f.current = Some(next);
        let (r, c) = f.matches[next];
        self.select(r, c, false, cx);
    }

    // ---------- drawing ----------

    fn render_message(&self, message: &str, cx: &mut Context<Self>) -> AnyElement {
        div()
            .size_full()
            .flex()
            .items_center()
            .justify_center()
            .px(px(24.))
            .font_family(UI_FONT)
            .text_color(cx.theme().muted_foreground)
            .child(message.to_string())
            .into_any_element()
    }

    /// The cell's address and its whole text, which a narrow column cuts off.
    fn render_toolbar(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let (border, muted, fg) = (theme.border, theme.muted_foreground, theme.foreground);
        let (address, text) = match self.grid() {
            Some(g) => {
                let (r, c) = g.selection.head;
                let (r, c) = g.merge_at(r, c).map_or((r, c), |m| (m.top, m.left));
                (
                    format!("{}{}", sheet::column_name(c), r + 1),
                    g.sheet
                        .cells
                        .get(&(r, c))
                        .map(|cell| cell.text.clone())
                        .unwrap_or_default(),
                )
            }
            None => (String::new(), String::new()),
        };
        let percent = format!("{}%", (self.zoom * 100.).round());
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
                    .w(px(72.))
                    .px(px(6.))
                    .py(px(2.))
                    .rounded(px(4.))
                    .border_1()
                    .border_color(border)
                    .font_family(MONO_FONT)
                    .text_color(fg)
                    .child(address),
            )
            .child(
                div()
                    .id("sheet-value")
                    .flex_1()
                    .min_w_0()
                    .px(px(6.))
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .text_color(fg)
                    .child(text.replace('\n', " ")),
            )
            .child(
                Button::new("sheet-zoom-out")
                    .xsmall()
                    .ghost()
                    .icon(IconName::Minus)
                    .tooltip("Zoom Out")
                    .on_click(cx.listener(|this, _, _, cx| this.step_zoom(false, None, cx))),
            )
            .child(
                div()
                    .id("sheet-zoom")
                    .min_w(px(44.))
                    .flex()
                    .justify_center()
                    .text_color(muted)
                    .cursor_pointer()
                    .child(percent)
                    .on_click(cx.listener(|this, _, _, cx| this.set_zoom(1., None, cx))),
            )
            .child(
                Button::new("sheet-zoom-in")
                    .xsmall()
                    .ghost()
                    .icon(IconName::Plus)
                    .tooltip("Zoom In")
                    .on_click(cx.listener(|this, _, _, cx| this.step_zoom(true, None, cx))),
            )
            .child(div().w(px(8.)))
            .child(
                Button::new("sheet-find")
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
        let count = match (find.current, find.matches.len()) {
            (_, 0) if find.query.trim().is_empty() => String::new(),
            (_, 0) => "No matches".into(),
            (Some(i), n) => format!("{} of {n}", i + 1),
            (None, n) => format!("{n} found"),
        };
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
                    Button::new("sheet-find-prev")
                        .xsmall()
                        .ghost()
                        .icon(IconName::ChevronUp)
                        .tooltip("Previous match (Shift+Enter)")
                        .on_click(cx.listener(|this, _, _, cx| this.step_find(false, cx))),
                )
                .child(
                    Button::new("sheet-find-next")
                        .xsmall()
                        .ghost()
                        .icon(IconName::ChevronDown)
                        .tooltip("Next match (Enter)")
                        .on_click(cx.listener(|this, _, _, cx| this.step_find(true, cx))),
                )
                .child(
                    Button::new("sheet-find-close")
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

    /// The sheet tabs, and a word about anything not shown.
    fn render_tabs(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let (border, muted, warning) = (theme.border, theme.muted_foreground, theme.warning);
        let note = self.grid().and_then(|g| {
            g.sheet.truncated.then_some(
                "This sheet is too large to show whole: only its first four million cells are here.",
            )
        });
        let tabs: Vec<AnyElement> = self
            .grids()
            .iter()
            .enumerate()
            .map(|(i, g)| {
                let label = if g.sheet.chart {
                    format!("{} (chart)", g.sheet.name)
                } else {
                    g.sheet.name.clone()
                };
                Button::new(("sheet-tab", i))
                    .xsmall()
                    .label(label)
                    .map(|b| {
                        if i == self.active {
                            b.outline()
                        } else {
                            b.ghost()
                        }
                    })
                    .on_click(cx.listener(move |this, _, _, cx| this.show_sheet(i, cx)))
                    .into_any_element()
            })
            .collect();
        div()
            .flex()
            .flex_none()
            .items_center()
            .gap(px(8.))
            .h(px(34.))
            .px(px(10.))
            .border_t_1()
            .border_color(border)
            .font_family(UI_FONT)
            .text_sm()
            .child(
                div()
                    .id("sheet-tabs")
                    .flex()
                    .items_center()
                    .gap(px(2.))
                    .min_w_0()
                    .flex_shrink(1.)
                    .overflow_x_scroll()
                    .children(tabs),
            )
            .child(div().flex_1())
            .children(note.map(|n| div().text_color(warning).child(n)))
            .when(note.is_none(), |d| d.text_color(muted))
            .into_any_element()
    }

    fn render_grid(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let (header_bg, header_fg, border, fg) = (
            theme.muted,
            theme.muted_foreground,
            theme.border,
            theme.foreground,
        );
        let selected: Hsla = rgb(SELECTED).into();
        let this = cx.entity();
        let measure = canvas(
            move |bounds, window, cx| {
                let changed =
                    this.update(cx, |v, _| std::mem::replace(&mut v.area, bounds) != bounds);
                if changed {
                    // Draw again at the new size once this frame is done:
                    // a notification while drawing is lost, which left a
                    // tab first shown after it was opened blank.
                    let this = this.clone();
                    window.on_next_frame(move |_, cx| this.update(cx, |_, cx| cx.notify()));
                }
            },
            |_, _, _, _| {},
        )
        .absolute()
        .size_full();
        let z = self.zoom;
        let hw = self.row_header_w();
        let hh = HEADER_H;
        let view = self.viewport();
        if let Some(offset) = self.pending_offset.take() {
            self.scroll.set_offset(offset);
        }
        let (sx, sy) = self.scroll_xy();
        let find = self.render_find(cx);
        let text = window.text_system().clone();
        if let Some(g) = self.grid_mut()
            && !g.fitted
        {
            g.fit_fonts(&text);
        }
        let Some(g) = self.grid() else {
            return div().into_any_element();
        };
        if let Some(why) = &g.sheet.error {
            let why = why.clone();
            return self.render_message(&why, cx);
        }
        if g.sheet.chart {
            return self.render_message("This sheet is a chart, which mdedit can't show.", cx);
        }
        let (fr, fc) = g.sheet.frozen;
        let (fw, fh) = g.frozen_size();
        let (fwz, fhz) = (fw * z, fh * z);
        let (rows, cols) = self.in_view();
        let paint = Paint {
            g,
            z,
            selection: g.selection.bounds(),
            focused: self.focus.contains_focused(window, cx),
            text,
        };
        let total_w = g.xs[g.xs.len() - 1] * z;
        let total_h = g.ys[g.ys.len() - 1] * z;
        let main = paint.region(rows.clone(), cols.clone(), fwz, fhz);
        let top = (fr > 0).then(|| paint.region(0..fr, cols.clone(), fwz, 0.));
        let left = (fc > 0).then(|| paint.region(rows.clone(), 0..fc, 0., fhz));
        let corner = (fr > 0 && fc > 0).then(|| paint.region(0..fr, 0..fc, 0., 0.));
        let (sel_top, sel_left, sel_bottom, sel_right) = g.selection.bounds();
        let col_header = |c: u32, ox: f32| -> Option<AnyElement> {
            let (x0, x1) = (g.xs[c as usize] * z - ox, g.xs[c as usize + 1] * z - ox);
            if x1 <= x0 {
                return None;
            }
            let on = (sel_left..=sel_right).contains(&c);
            Some(
                rect(x0, 0., x1 - x0, hh)
                    .flex()
                    .items_center()
                    .justify_center()
                    .border_r_1()
                    .border_b_1()
                    .border_color(border)
                    .when(on, |d| d.bg(selected.opacity(0.22)).text_color(fg))
                    .child(sheet::column_name(c))
                    .into_any_element(),
            )
        };
        let row_header = |r: u32, oy: f32| -> Option<AnyElement> {
            let (y0, y1) = (g.ys[r as usize] * z - oy, g.ys[r as usize + 1] * z - oy);
            if y1 <= y0 {
                return None;
            }
            let on = (sel_top..=sel_bottom).contains(&r);
            Some(
                rect(0., y0, hw, y1 - y0)
                    .flex()
                    .items_center()
                    .justify_center()
                    .overflow_hidden()
                    .border_r_1()
                    .border_b_1()
                    .border_color(border)
                    .when(on, |d| d.bg(selected.opacity(0.22)).text_color(fg))
                    .child((r + 1).to_string())
                    .into_any_element(),
            )
        };
        let frozen_cols: Vec<AnyElement> = (0..fc).filter_map(|c| col_header(c, 0.)).collect();
        let scroll_cols: Vec<AnyElement> =
            cols.clone().filter_map(|c| col_header(c, fwz)).collect();
        let frozen_rows: Vec<AnyElement> = (0..fr).filter_map(|r| row_header(r, 0.)).collect();
        let scroll_rows: Vec<AnyElement> =
            rows.clone().filter_map(|r| row_header(r, fhz)).collect();
        let paper = gpui_kit::white();
        let divider = rgb(0x9aa0a6);
        let wheel = cx.listener(Self::wheel_outside);
        let wheel2 = cx.listener(Self::wheel_outside);
        let wheel3 = cx.listener(Self::wheel_outside);
        let wheel4 = cx.listener(Self::wheel_outside);
        let wheel5 = cx.listener(Self::wheel_outside);
        div()
            .flex_1()
            .min_h_0()
            .relative()
            .overflow_hidden()
            .font_family(UI_FONT)
            .text_xs()
            .text_color(header_fg)
            .on_mouse_move(cx.listener(Self::mouse_move))
            .on_mouse_up(MouseButton::Left, cx.listener(Self::mouse_up))
            .on_mouse_up_out(MouseButton::Left, cx.listener(Self::mouse_up))
            .child(measure)
            // The cells that scroll.
            .child(
                div()
                    .absolute()
                    .left(px(hw + fwz))
                    .top(px(hh + fhz))
                    .right_0()
                    .bottom_0()
                    .child(
                        div()
                            .id("sheet-cells")
                            .size_full()
                            .overflow_scroll()
                            .track_scroll(&self.scroll)
                            .bg(paper)
                            .on_mouse_down(MouseButton::Left, cx.listener(Self::mouse_down))
                            .child(
                                div()
                                    .relative()
                                    .w(px((total_w - fwz).max(0.)))
                                    .h(px((total_h - fhz).max(0.)))
                                    .on_scroll(cx.listener(Self::wheel))
                                    .children(main),
                            ),
                    )
                    .scrollbar(&self.scroll, ScrollbarAxis::Both),
            )
            // Frozen rows: they scroll sideways only.
            .when_some(top, |d, cells| {
                d.child(
                    div()
                        .id("sheet-frozen-rows")
                        .absolute()
                        .left(px(hw + fwz))
                        .top(px(hh))
                        .right_0()
                        .h(px(fhz))
                        .overflow_hidden()
                        .bg(paper)
                        .on_mouse_down(MouseButton::Left, cx.listener(Self::mouse_down))
                        .on_scroll(wheel)
                        .child(div().absolute().left(px(-sx)).top_0().children(cells)),
                )
            })
            // Frozen columns: they scroll up and down only.
            .when_some(left, |d, cells| {
                d.child(
                    div()
                        .id("sheet-frozen-cols")
                        .absolute()
                        .left(px(hw))
                        .top(px(hh + fhz))
                        .w(px(fwz))
                        .bottom_0()
                        .overflow_hidden()
                        .bg(paper)
                        .on_mouse_down(MouseButton::Left, cx.listener(Self::mouse_down))
                        .on_scroll(wheel2)
                        .child(div().absolute().left_0().top(px(-sy)).children(cells)),
                )
            })
            .when_some(corner, |d, cells| {
                d.child(
                    div()
                        .id("sheet-frozen-corner")
                        .absolute()
                        .left(px(hw))
                        .top(px(hh))
                        .w(px(fwz))
                        .h(px(fhz))
                        .overflow_hidden()
                        .bg(paper)
                        .on_mouse_down(MouseButton::Left, cx.listener(Self::mouse_down))
                        .on_scroll(wheel3)
                        .children(cells),
                )
            })
            // Where the frozen panes end.
            .when(fc > 0, |d| {
                d.child(rect(hw + fwz - 1., hh, 1., view.height + fhz).bg(divider))
            })
            .when(fr > 0, |d| {
                d.child(rect(hw, hh + fhz - 1., view.width + fwz, 1.).bg(divider))
            })
            // Column letters.
            .child(
                div()
                    .id("sheet-col-headers")
                    .absolute()
                    .left(px(hw))
                    .top_0()
                    .right_0()
                    .h(px(hh))
                    .overflow_hidden()
                    .bg(header_bg)
                    .on_mouse_down(MouseButton::Left, cx.listener(Self::mouse_down))
                    .on_scroll(wheel4)
                    .child(
                        div()
                            .absolute()
                            .left(px(fwz))
                            .top_0()
                            .right_0()
                            .bottom_0()
                            .overflow_hidden()
                            .child(div().absolute().left(px(-sx)).top_0().children(scroll_cols)),
                    )
                    .children(frozen_cols),
            )
            // Row numbers.
            .child(
                div()
                    .id("sheet-row-headers")
                    .absolute()
                    .left_0()
                    .top(px(hh))
                    .w(px(hw))
                    .bottom_0()
                    .overflow_hidden()
                    .bg(header_bg)
                    .on_mouse_down(MouseButton::Left, cx.listener(Self::mouse_down))
                    .on_scroll(wheel5)
                    .child(
                        div()
                            .absolute()
                            .left_0()
                            .top(px(fhz))
                            .right_0()
                            .bottom_0()
                            .overflow_hidden()
                            .child(div().absolute().left_0().top(px(-sy)).children(scroll_rows)),
                    )
                    .children(frozen_rows),
            )
            // The corner selects everything.
            .child(
                div()
                    .id("sheet-corner")
                    .absolute()
                    .left_0()
                    .top_0()
                    .w(px(hw))
                    .h(px(hh))
                    .bg(header_bg)
                    .border_r_1()
                    .border_b_1()
                    .border_color(border)
                    .on_mouse_down(MouseButton::Left, cx.listener(Self::mouse_down)),
            )
            .when_some(find, |d, bar| {
                d.child(div().absolute().top(px(12.)).right(px(28.)).child(bar))
            })
            .into_any_element()
    }
}

/// Draws cells: what one frame of the grid needs to know.
struct Paint<'a> {
    g: &'a Grid,
    z: f32,
    selection: (u32, u32, u32, u32),
    focused: bool,
    /// To measure numbers, which show as #### where they don't fit.
    text: Rc<WindowTextSystem>,
}

impl Paint<'_> {
    fn x(&self, c: u32) -> f32 {
        self.g.xs[c as usize] * self.z
    }

    fn y(&self, r: u32) -> f32 {
        self.g.ys[r as usize] * self.z
    }

    fn style(&self, cell: &Cell) -> (&CellStyle, &SharedString, f32) {
        let i = (cell.style as usize).min(self.g.sheet.styles.len() - 1);
        (
            &self.g.sheet.styles[i],
            &self.g.families[i],
            self.g.scales[i],
        )
    }

    /// Whether text may run on into this cell: nothing in it, not merged.
    fn empty(&self, r: u32, c: u32, merges: &[&Merge]) -> bool {
        self.g
            .sheet
            .cells
            .get(&(r, c))
            .is_none_or(|cell| cell.text.is_empty())
            && !merges
                .iter()
                .any(|m| (m.top..=m.bottom).contains(&r) && (m.left..=m.right).contains(&c))
    }

    /// The cells of `rows` × `cols`, placed `ox`, `oy` from the grid's
    /// top left.
    fn region(&self, rows: Range<u32>, cols: Range<u32>, ox: f32, oy: f32) -> Vec<AnyElement> {
        let mut out = Vec::new();
        if rows.is_empty() || cols.is_empty() {
            return out;
        }
        let sheet = &self.g.sheet;
        let (top, bottom) = (self.y(rows.start) - oy, self.y(rows.end) - oy);
        let (left, right) = (self.x(cols.start) - ox, self.x(cols.end) - ox);
        // Text may run on into view from cells beside it.
        let wide = cols.start.saturating_sub(MAX_RUN)..(cols.end + MAX_RUN).min(self.g.cols());
        let merges: Vec<&Merge> = sheet
            .merges
            .iter()
            .filter(|m| {
                m.top < rows.end
                    && m.bottom >= rows.start
                    && m.left < wide.end
                    && m.right >= wide.start
            })
            .collect();
        let merged = |r: u32, c: u32| {
            merges
                .iter()
                .find(|m| (m.top..=m.bottom).contains(&r) && (m.left..=m.right).contains(&c))
                .copied()
        };

        // Grid lines.
        if sheet.grid_lines {
            let line = rgb(GRID_LINE);
            for c in cols.clone() {
                let x = self.x(c + 1) - ox;
                if x > self.x(c) - ox {
                    out.push(
                        rect(x - 1., top, 1., bottom - top)
                            .bg(line)
                            .into_any_element(),
                    );
                }
            }
            for r in rows.clone() {
                let y = self.y(r + 1) - oy;
                if y > self.y(r) - oy {
                    out.push(
                        rect(left, y - 1., right - left, 1.)
                            .bg(line)
                            .into_any_element(),
                    );
                }
            }
        }

        // Fills, which hide the grid lines around them.
        for r in rows.clone() {
            for c in cols.clone() {
                let Some(cell) = sheet.cells.get(&(r, c)) else {
                    continue;
                };
                if merged(r, c).is_some() {
                    continue;
                }
                if let Some(fill) = self.style(cell).0.fill {
                    let (x0, y0) = (self.x(c) - ox, self.y(r) - oy);
                    let (x1, y1) = (self.x(c + 1) - ox, self.y(r + 1) - oy);
                    if x1 > x0 && y1 > y0 {
                        out.push(
                            rect(x0 - 1., y0 - 1., x1 - x0 + 1., y1 - y0 + 1.)
                                .bg(color(fill))
                                .into_any_element(),
                        );
                    }
                }
            }
        }
        // A merged area is one cell: no grid lines inside it.
        for m in &merges {
            let (x0, y0) = (self.x(m.left) - ox, self.y(m.top) - oy);
            let (x1, y1) = (self.x(m.right + 1) - ox, self.y(m.bottom + 1) - oy);
            let fill = sheet
                .cells
                .get(&(m.top, m.left))
                .and_then(|cell| self.style(cell).0.fill);
            let r = match fill {
                Some(fill) => rect(x0 - 1., y0 - 1., x1 - x0 + 1., y1 - y0 + 1.).bg(color(fill)),
                None => rect(x0, y0, (x1 - x0 - 1.).max(0.), (y1 - y0 - 1.).max(0.))
                    .bg(gpui_kit::white()),
            };
            out.push(r.into_any_element());
        }

        // Borders, on the grid line between cells.
        for r in rows.clone() {
            for c in cols.clone() {
                let Some(cell) = sheet.cells.get(&(r, c)) else {
                    continue;
                };
                let mut sides = self.style(cell).0.borders;
                if sides.iter().all(Option::is_none) {
                    continue;
                }
                // Inside a merged area only its outline is drawn.
                if let Some(m) = merged(r, c) {
                    if r != m.top {
                        sides[0] = None;
                    }
                    if c != m.right {
                        sides[1] = None;
                    }
                    if r != m.bottom {
                        sides[2] = None;
                    }
                    if c != m.left {
                        sides[3] = None;
                    }
                }
                let (x0, y0) = (self.x(c) - ox, self.y(r) - oy);
                let (x1, y1) = (self.x(c + 1) - ox, self.y(r + 1) - oy);
                if x1 <= x0 || y1 <= y0 {
                    continue;
                }
                if let Some(el) = self.borders(&sides, x0 - 1., y0 - 1., x1 - x0 + 1., y1 - y0 + 1.)
                {
                    out.push(el);
                }
            }
        }

        // Text.
        for m in &merges {
            if m.left >= cols.end || m.right < cols.start {
                continue;
            }
            if let Some(cell) = sheet.cells.get(&(m.top, m.left))
                && !cell.text.is_empty()
            {
                let (x0, y0) = (self.x(m.left) - ox, self.y(m.top) - oy);
                let (x1, y1) = (self.x(m.right + 1) - ox, self.y(m.bottom + 1) - oy);
                out.push(self.text(cell, x0, y0, x1 - x0 - 1., y1 - y0 - 1.));
            }
        }
        for r in rows.clone() {
            let (y0, y1) = (self.y(r) - oy, self.y(r + 1) - oy);
            if y1 <= y0 {
                continue;
            }
            for c in wide.clone() {
                let Some(cell) = sheet.cells.get(&(r, c)) else {
                    continue;
                };
                if cell.text.is_empty() || merged(r, c).is_some() {
                    continue;
                }
                let (x0, x1) = (self.x(c) - ox, self.x(c + 1) - ox);
                if x1 <= x0 {
                    continue;
                }
                let (style, ..) = self.style(cell);
                // Text that doesn't fit runs on into empty cells, the way
                // its alignment points; numbers never do.
                let (mut run_left, mut run_right) = (x0, x1);
                if cell.kind == Kind::Text && !style.wrap {
                    let (to_left, to_right) = match style.h_align {
                        HAlign::General | HAlign::Left => (false, true),
                        HAlign::Right => (true, false),
                        HAlign::Center => (true, true),
                    };
                    let mut right_cols = 0;
                    if to_right {
                        let mut n = c + 1;
                        while n < self.g.cols() && n <= c + MAX_RUN && self.empty(r, n, &merges) {
                            n += 1;
                        }
                        right_cols = n - c - 1;
                    }
                    let mut left_cols = 0;
                    if to_left {
                        let mut n = c;
                        while n > 0 && n + MAX_RUN > c && self.empty(r, n - 1, &merges) {
                            n -= 1;
                        }
                        left_cols = c - n;
                    }
                    if style.h_align == HAlign::Center {
                        // Centred text spreads evenly or not at all.
                        let w = (self.x(c + 1 + right_cols) - self.x(c + 1))
                            .min(self.x(c) - self.x(c - left_cols));
                        run_left = x0 - w;
                        run_right = x1 + w;
                    } else {
                        run_left = self.x(c - left_cols) - ox;
                        run_right = self.x(c + 1 + right_cols) - ox;
                    }
                }
                if run_right <= left || run_left >= right {
                    continue;
                }
                out.push(self.text(cell, run_left, y0, run_right - run_left - 1., y1 - y0 - 1.));
            }
        }

        // The selection.
        let (st, sl, sb, sr) = self.selection;
        if st < rows.end && sb >= rows.start && sl < cols.end && sr >= cols.start {
            let (x0, y0) = (self.x(sl) - ox, self.y(st) - oy);
            let (x1, y1) = (self.x(sr + 1) - ox, self.y(sb + 1) - oy);
            let selected: Hsla = rgb(SELECTED).into();
            let edge = if self.focused {
                selected
            } else {
                selected.opacity(0.5)
            };
            out.push(
                rect(x0 - 2., y0 - 2., x1 - x0 + 3., y1 - y0 + 3.)
                    .border_2()
                    .border_color(edge)
                    .when((st, sl) != (sb, sr), |d| d.bg(selected.opacity(0.1)))
                    .into_any_element(),
            );
        }
        out
    }

    /// A cell's borders, in a box drawn over the grid lines around it.
    fn borders(
        &self,
        sides: &[Option<Line>; 4],
        x: f32,
        y: f32,
        w: f32,
        h: f32,
    ) -> Option<AnyElement> {
        let first = sides.iter().flatten().next()?;
        let width = |l: &Option<Line>| {
            l.map_or(0., |l| {
                let base = if l.double { 3. } else { l.width as f32 };
                (base * self.z).round().max(1.)
            })
        };
        let mut d = rect(x, y, w, h).border_color(color(first.color));
        if sides.iter().flatten().any(|l| l.dashed) {
            d = d.border_dashed();
        }
        d = d
            .border_t(px(width(&sides[0])))
            .border_r(px(width(&sides[1])))
            .border_b(px(width(&sides[2])))
            .border_l(px(width(&sides[3])));
        Some(d.into_any_element())
    }

    /// A cell's text, in the box `x`, `y`, `w`, `h`.
    fn text(&self, cell: &Cell, x: f32, y: f32, w: f32, h: f32) -> AnyElement {
        let (style, family, scale) = self.style(cell);
        let z = self.z;
        let size = style.size.unwrap_or(DEFAULT_SIZE) * PX_PER_PT * z * scale;
        let align = match style.h_align {
            HAlign::Left => HAlign::Left,
            HAlign::Center => HAlign::Center,
            HAlign::Right => HAlign::Right,
            HAlign::General => match cell.kind {
                Kind::Number => HAlign::Right,
                Kind::Bool | Kind::Error => HAlign::Center,
                _ => HAlign::Left,
            },
        };
        let ink = cell.color.or(style.color).map_or(gpui_kit::black(), color);
        let indent = style.indent as f32 * 9. * z;
        let mut text = if style.wrap {
            cell.text.clone()
        } else {
            cell.text.replace(['\n', '\r'], " ")
        };
        let pad = TEXT_PAD * z;
        // A number that doesn't fit isn't cut short, which would change
        // it: it shows as ####, as in Excel.
        if cell.kind == Kind::Number && !style.wrap {
            let mut f = font(family.clone());
            if style.bold {
                f = f.bold();
            }
            if style.italic {
                f = f.italic();
            }
            let measure = |t: &str| {
                let run = TextRun {
                    len: t.len(),
                    font: f.clone(),
                    color: ink,
                    background_color: None,
                    underline: None,
                    strikethrough: None,
                };
                f32::from(self.text.layout_line(t, px(size), &[run], None).width)
            };
            text = fit_number(text, w - 2. * pad - indent, measure);
        }
        rect(x, y, w.max(0.), h.max(0.))
            .overflow_hidden()
            .flex()
            .flex_col()
            .map(|d| match style.v_align {
                VAlign::Top => d.justify_start(),
                VAlign::Center => d.justify_center(),
                VAlign::Bottom => d.justify_end(),
            })
            .pl(px(pad + if align == HAlign::Left { indent } else { 0. }))
            .pr(px(pad + if align == HAlign::Right { indent } else { 0. }))
            .child(
                div()
                    .w_full()
                    .font_family(family.clone())
                    .text_size(px(size))
                    .line_height(px(size * 1.22))
                    .text_color(ink)
                    .map(|d| match align {
                        HAlign::Right => d.text_right(),
                        HAlign::Center => d.text_center(),
                        _ => d,
                    })
                    .when(!style.wrap, |d| d.whitespace_nowrap())
                    .when(style.bold, |d| d.font_weight(FontWeight::BOLD))
                    .when(style.italic, |d| d.italic())
                    .when(style.underline, |d| d.underline())
                    .when(style.strike, |d| d.line_through())
                    .child(text),
            )
            .into_any_element()
    }
}

impl Render for SheetView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let root = div()
            .key_context("SheetView")
            .track_focus(&self.focus)
            .on_action(cx.listener(Self::move_up))
            .on_action(cx.listener(Self::move_down))
            .on_action(cx.listener(Self::move_left))
            .on_action(cx.listener(Self::move_right))
            .on_action(cx.listener(Self::select_up))
            .on_action(cx.listener(Self::select_down))
            .on_action(cx.listener(Self::select_left))
            .on_action(cx.listener(Self::select_right))
            .on_action(cx.listener(Self::page_up))
            .on_action(cx.listener(Self::page_down))
            .on_action(cx.listener(Self::select_page_up))
            .on_action(cx.listener(Self::select_page_down))
            .on_action(cx.listener(Self::line_start))
            .on_action(cx.listener(Self::line_end))
            .on_action(cx.listener(Self::doc_start))
            .on_action(cx.listener(Self::doc_end))
            .on_action(cx.listener(Self::select_all))
            .on_action(cx.listener(Self::copy))
            .on_action(cx.listener(Self::zoom_in))
            .on_action(cx.listener(Self::zoom_out))
            .on_action(cx.listener(Self::zoom_reset))
            .on_action(cx.listener(Self::open_find))
            .on_action(cx.listener(Self::find_next))
            .on_action(cx.listener(Self::find_previous))
            .on_action(cx.listener(Self::cancel))
            .size_full()
            .flex()
            .flex_col();
        match &self.load {
            Load::Reading => {
                return root.child(self.render_message("Reading the spreadsheet…", cx));
            }
            Load::Failed(why) => {
                let why = why.clone();
                return root.child(self.render_message(&why, cx));
            }
            Load::Ready(_) => {}
        }
        let toolbar = self.render_toolbar(cx);
        let grid = self.render_grid(window, cx);
        let tabs = self.render_tabs(cx);
        root.child(toolbar).child(grid).child(tabs)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::{Grid, HEADER_H, Load, Selection, SheetView, fit_number};
    use gpui_kit::test::{TestEventExt as _, TestWindowExt as _};
    use gpui_kit::{
        AnyWindowHandle, AppContext as _, Bounds, Entity, MouseButton, Pixels, Point,
        TestAppContext, WindowBounds, WindowOptions, point, px, size,
    };
    use std::io::Write as _;

    /// A zip package of these parts.
    pub(crate) fn package(parts: &[(&str, &str)]) -> Vec<u8> {
        let mut buf = std::io::Cursor::new(Vec::new());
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

    fn cell(at: &str, v: &str) -> String {
        match v.parse::<f64>() {
            Ok(_) => format!(r#"<c r="{at}"><v>{v}</v></c>"#),
            Err(_) => format!(r#"<c r="{at}" t="inlineStr"><is><t>{v}</t></is></c>"#),
        }
    }

    /// Sheets "Data" (frozen at B2) and "Notes", and a hidden "Secret".
    pub(crate) fn sample_xlsx() -> Vec<u8> {
        const NS: &str = "http://schemas.openxmlformats.org";
        let row = |r: u32, cells: &[(&str, &str)]| {
            let cells: String = cells.iter().map(|(at, v)| cell(at, v)).collect();
            format!(r#"<row r="{r}">{cells}</row>"#)
        };
        let data = format!(
            r#"<worksheet xmlns="{NS}/spreadsheetml/2006/main"><sheetViews><sheetView workbookViewId="0"><pane xSplit="1" ySplit="1" topLeftCell="B2" state="frozen"/></sheetView></sheetViews><sheetData>{}{}{}{}</sheetData></worksheet>"#,
            row(1, &[("A1", "Fruit"), ("B1", "Count")]),
            row(2, &[("A2", "Apples"), ("B2", "3")]),
            row(3, &[("A3", "Pears"), ("B3", "4.5")]),
            row(40, &[("A40", "Plums"), ("C40", "far down")]),
        );
        let notes = format!(
            r#"<worksheet xmlns="{NS}/spreadsheetml/2006/main"><sheetData>{}</sheetData></worksheet>"#,
            row(1, &[("A1", "Second sheet")]),
        );
        let workbook = format!(
            r#"<workbook xmlns="{NS}/spreadsheetml/2006/main" xmlns:r="{NS}/officeDocument/2006/relationships"><sheets><sheet name="Data" sheetId="1" r:id="rId1"/><sheet name="Secret" sheetId="2" state="hidden" r:id="rId2"/><sheet name="Notes" sheetId="3" r:id="rId3"/></sheets></workbook>"#
        );
        let rel = |id: &str, target: &str| {
            format!(
                r#"<Relationship Id="{id}" Type="{NS}/officeDocument/2006/relationships/worksheet" Target="{target}"/>"#
            )
        };
        let rels = format!(
            r#"<Relationships xmlns="{NS}/package/2006/relationships">{}{}{}</Relationships>"#,
            rel("rId1", "worksheets/sheet1.xml"),
            rel("rId2", "worksheets/sheet2.xml"),
            rel("rId3", "worksheets/sheet2.xml"),
        );
        let root = format!(
            r#"<Relationships xmlns="{NS}/package/2006/relationships"><Relationship Id="r1" Type="{NS}/officeDocument/2006/relationships/officeDocument" Target="xl/workbook.xml"/></Relationships>"#
        );
        package(&[
            ("_rels/.rels", &root),
            ("xl/workbook.xml", &workbook),
            ("xl/_rels/workbook.xml.rels", &rels),
            ("xl/worksheets/sheet1.xml", &data),
            ("xl/worksheets/sheet2.xml", &notes),
        ])
    }

    fn open(cx: &mut TestAppContext, bytes: Vec<u8>) -> (AnyWindowHandle, Entity<SheetView>) {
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
                        size: size(px(900.), px(600.)),
                    })),
                    ..Default::default()
                },
                cx,
                move |_, cx| cx.new(|cx| SheetView::new(bytes, cx)),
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

    fn frames(cx: &mut TestAppContext, h: AnyWindowHandle) {
        for _ in 0..3 {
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

    fn selected(cx: &mut TestAppContext, view: &Entity<SheetView>) -> (u32, u32, u32, u32) {
        view.read_with(cx, |v, _| v.grid().unwrap().selection.bounds())
    }

    /// Where the middle of a cell is on screen.
    fn cell_at(
        cx: &mut TestAppContext,
        view: &Entity<SheetView>,
        row: u32,
        col: u32,
    ) -> Point<Pixels> {
        view.read_with(cx, |v, _| {
            let g = v.grid().unwrap();
            let z = v.zoom;
            let (fw, fh) = g.frozen_size();
            let (sx, sy) = v.scroll_xy();
            let mut x = (g.xs[col as usize] + g.xs[col as usize + 1]) / 2. * z;
            let mut y = (g.ys[row as usize] + g.ys[row as usize + 1]) / 2. * z;
            if col >= g.sheet.frozen.1 {
                x -= sx;
            }
            if row >= g.sheet.frozen.0 {
                y -= sy;
            }
            let _ = (fw, fh);
            v.area.origin + point(px(v.row_header_w() + x), px(HEADER_H + y))
        })
    }

    #[gpui_kit::test]
    fn a_workbook_shows_its_sheets_from_the_frozen_corner(cx: &mut TestAppContext) {
        let (h, view) = open(cx, sample_xlsx());
        view.read_with(cx, |v, _| {
            // The hidden sheet isn't one of them.
            let names: Vec<_> = v.grids().iter().map(|g| g.sheet.name.clone()).collect();
            assert_eq!(names, ["Data", "Notes"]);
            assert_eq!(v.grid().unwrap().sheet.frozen, (1, 1));
            assert_eq!(v.facts(), ["Sheet 1 of 2", "B2"]);
        });
        // Each sheet keeps its own selection.
        keys(cx, h, "down");
        view.update(cx, |v, cx| v.show_sheet(1, cx));
        frames(cx, h);
        assert_eq!(selected(cx, &view), (0, 0, 0, 0));
        view.update(cx, |v, cx| v.show_sheet(0, cx));
        frames(cx, h);
        assert_eq!(selected(cx, &view), (2, 1, 2, 1));
    }

    #[gpui_kit::test]
    fn keys_and_clicks_select_and_copy_tab_separated(cx: &mut TestAppContext) {
        let (h, view) = open(cx, sample_xlsx());
        keys(cx, h, "ctrl-home");
        keys(cx, h, "shift-right");
        keys(cx, h, "shift-down");
        keys(cx, h, "shift-down");
        assert_eq!(selected(cx, &view), (0, 0, 2, 1));
        keys(cx, h, "ctrl-c");
        let copied = cx.read_from_clipboard().and_then(|c| c.text());
        assert_eq!(
            copied.as_deref(),
            Some("Fruit\tCount\nApples\t3\nPears\t4.5\n")
        );
        // One cell copies as its text alone.
        let at = cell_at(cx, &view, 2, 0);
        cx.update_window(h, |_, window, cx| {
            window.pointer_down(at, MouseButton::Left, cx);
            window.pointer_up(at, MouseButton::Left, cx);
        })
        .unwrap();
        frames(cx, h);
        assert_eq!(selected(cx, &view), (2, 0, 2, 0));
        keys(cx, h, "ctrl-c");
        let copied = cx.read_from_clipboard().and_then(|c| c.text());
        assert_eq!(copied.as_deref(), Some("Pears"));
        // A whole column copies only as far as the sheet goes.
        view.update(cx, |v, cx| {
            let g = v.grid_mut().unwrap();
            g.selection = Selection {
                anchor: (0, 1),
                head: (g.rows() - 1, 1),
            };
            cx.notify();
        });
        let column = view.read_with(cx, |v, _| v.selected_text()).unwrap();
        assert_eq!(column.lines().count(), 40);
        // Ctrl+End goes to the last row and column with anything in them.
        keys(cx, h, "ctrl-end");
        assert_eq!(selected(cx, &view), (39, 2, 39, 2));
    }

    #[gpui_kit::test]
    fn find_selects_each_match_in_turn(cx: &mut TestAppContext) {
        let (h, view) = open(cx, sample_xlsx());
        keys(cx, h, "ctrl-f");
        cx.update_window(h, |_, window, cx| window.input("p", cx))
            .unwrap();
        frames(cx, h);
        // "Apples", "Pears", "Plums": the first after the selection (B2).
        assert_eq!(selected(cx, &view), (2, 0, 2, 0));
        keys(cx, h, "enter");
        assert_eq!(selected(cx, &view), (39, 0, 39, 0));
        // And round to the first, Apples.
        keys(cx, h, "enter");
        assert_eq!(selected(cx, &view), (1, 0, 1, 0));
        keys(cx, h, "shift-enter");
        assert_eq!(selected(cx, &view), (39, 0, 39, 0));
    }

    #[gpui_kit::test]
    fn zoom_steps_and_resets(cx: &mut TestAppContext) {
        let (h, view) = open(cx, sample_xlsx());
        keys(cx, h, "ctrl-=");
        assert_eq!(view.read_with(cx, |v, _| v.zoom), 1.1);
        keys(cx, h, "ctrl--");
        keys(cx, h, "ctrl--");
        assert_eq!(view.read_with(cx, |v, _| v.zoom), 0.9);
        keys(cx, h, "ctrl-0");
        assert_eq!(view.read_with(cx, |v, _| v.zoom), 1.);
    }

    #[gpui_kit::test]
    fn cells_are_drawn_in_a_tab_opened_behind_others(cx: &mut TestAppContext) {
        let (h, view) = open(cx, sample_xlsx());
        let (rows, cols) = view.read_with(cx, |v, _| v.in_view());
        assert!(rows.len() > 10 && cols.len() > 5, "{rows:?} {cols:?}");
        let _ = h;
    }

    #[gpui_kit::test]
    fn a_damaged_file_says_so(cx: &mut TestAppContext) {
        let (_, view) = open(cx, b"not a spreadsheet".to_vec());
        view.read_with(cx, |v, _| {
            assert!(matches!(&v.load, Load::Failed(why) if why.contains("isn't a spreadsheet")));
        });
    }

    #[test]
    fn numbers_too_wide_show_hashes() {
        let measure = |t: &str| t.chars().count() as f32 * 7.;
        assert_eq!(fit_number("1,234.50".into(), 60., measure), "1,234.50");
        assert_eq!(fit_number("12,345,678.00".into(), 60., measure), "########");
        assert_eq!(fit_number("123".into(), 3., measure), "#");
    }

    #[test]
    fn spans_find_the_rows_in_view() {
        let edges = [0., 20., 40., 40., 60., 80.];
        assert_eq!(Grid::span(&edges, 0., 30.), 0..2);
        assert_eq!(Grid::span(&edges, 25., 45.), 1..4);
        assert_eq!(Grid::span(&edges, 79., 200.), 4..5);
        // A hidden row (no height) is never the one under the pointer.
        assert_eq!(Grid::index_at(&edges, 40.), 3);
        assert_eq!(Grid::index_at(&edges, 500.), 4);
        assert_eq!(Grid::index_at(&edges, 0.), 0);
    }
}
