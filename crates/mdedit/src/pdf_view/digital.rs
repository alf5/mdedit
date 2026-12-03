//! Signing with a Digital ID: a box dragged (or clicked) onto a page, the
//! dialog that picks the ID and what the box shows, and the signing.
//!
//! Signing happens in the background, since trusted time means asking a
//! timestamp service over the network. The signed file is then handed to
//! the tab's next save (see `bytes_to_save`), so Sign & Save and Sign & Save
//! As go through the same saving as everything else.

use std::sync::Arc;

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_kit::component::radio::Radio;
use gpui_kit::component::{ActiveTheme as _, Disableable as _, Sizable as _};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use mdedit_core::digital_ids::StoredId;
use mdedit_core::pdf::{DigitalId, Evidence, Look, SignError, SignSpec, SignTime};

use super::annotate::Tool;
use super::{Layout, PdfEvent, PdfView, to_render_image};
use crate::state::AppState;
use crate::theme::UI_FONT;

/// A click (rather than a drag) makes a box this size, in points.
const DEFAULT_BOX: (f32, f32) = (220., 66.);
/// Smaller than this, a drag counts as a click.
const MIN_DRAG: f32 = 12.;
/// The preview's height in the dialog, in pixels.
const PREVIEW_H: f32 = 96.;

/// A box being dragged out on a page, in points.
pub(super) struct Placing {
    page: usize,
    from: (f32, f32),
    to: (f32, f32),
}

pub(super) struct SignDialog {
    page: usize,
    /// Left, top, right, bottom on the page as shown, in points.
    pub rect: [f32; 4],
    ids: Vec<StoredId>,
    chosen: usize,
    password: Entity<InputState>,
    remember: bool,
    reason: Entity<InputState>,
    drawn: bool,
    lock: bool,
    /// Ask for trusted time.
    timestamp: bool,
    error: Option<String>,
    /// Signing now: what it's doing, and the work (dropped to cancel).
    busy: Option<(String, Task<()>)>,
    preview: Option<(String, Arc<RenderImage>)>,
}

/// A signed file, waiting for the save.
struct Ready {
    /// The file it was signed on top of: the save must still be that.
    unsigned: Vec<u8>,
    signed: Vec<u8>,
}

#[derive(Default)]
pub(super) struct Digital {
    placing: Option<Placing>,
    pub dialog: Option<SignDialog>,
    /// What the next save writes, once signed.
    ready: Option<Ready>,
    /// The last save signed: the file is read afresh after.
    pub just_signed: bool,
}

/// The box a click at `(x, y)` makes: the usual size, centred there and
/// kept on a page `pw` by `ph` points.
fn click_box(x: f32, y: f32, pw: f32, ph: f32) -> [f32; 4] {
    let (w, h) = (DEFAULT_BOX.0.min(pw), DEFAULT_BOX.1.min(ph));
    let left = (x - w / 2.).clamp(0., pw - w);
    let top = (y - h / 2.).clamp(0., ph - h);
    [left, top, left + w, top + h]
}

impl PdfView {
    /// Pick the place for a Digital ID signature.
    pub fn start_digital_signing(&mut self, cx: &mut Context<Self>) {
        if self.tools_blocked().is_some() || self.ann.saveable.is_err() {
            return;
        }
        self.finish_edit(cx);
        self.ann.selected = None;
        self.ann.tool = Tool::DigitalId;
        cx.notify();
    }

    pub(super) fn digital_mouse_down(&mut self, layout: &Layout, x: f32, y: f32) -> bool {
        if self.ann.tool != Tool::DigitalId {
            return false;
        }
        if let Some((page, px_, py_)) = layout.on_page(x, y) {
            self.digital.placing = Some(Placing {
                page,
                from: (px_, py_),
                to: (px_, py_),
            });
        }
        true
    }

    pub(super) fn digital_mouse_move(&mut self, layout: &Layout, x: f32, y: f32) -> bool {
        let Some(p) = &mut self.digital.placing else {
            return false;
        };
        let (w, h) = layout.sizes[p.page];
        let (w, h) = (w / layout.scale, h / layout.scale);
        let (px_, py_) = Self::page_point(layout, p.page, x, y);
        p.to = (px_.clamp(0., w), py_.clamp(0., h));
        true
    }

    pub(super) fn digital_mouse_up(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let Some(p) = self.digital.placing.take() else {
            return false;
        };
        let Some(layout) = self.layout() else {
            return true;
        };
        let (pw, ph) = layout.sizes[p.page];
        let (pw, ph) = (pw / layout.scale, ph / layout.scale);
        let (x0, x1) = (p.from.0.min(p.to.0), p.from.0.max(p.to.0));
        let (y0, y1) = (p.from.1.min(p.to.1), p.from.1.max(p.to.1));
        let rect = if x1 - x0 < MIN_DRAG && y1 - y0 < MIN_DRAG {
            click_box(p.from.0, p.from.1, pw, ph)
        } else {
            [x0, y0, x1.max(x0 + MIN_DRAG), y1.max(y0 + MIN_DRAG)]
        };
        self.ann.tool = Tool::Select;
        self.open_sign_dialog(p.page, rect, window, cx);
        true
    }

    fn open_sign_dialog(
        &mut self,
        page: usize,
        rect: [f32; 4],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let ids = AppState::ids(cx).map(|s| s.list()).unwrap_or_default();
        let prefs = AppState::prefs(cx).clone();
        let chosen = prefs
            .default_id
            .as_ref()
            .and_then(|fp| ids.iter().position(|i| i.fingerprint() == fp))
            .unwrap_or(0);
        let password = cx.new(|cx| {
            InputState::new(window, cx)
                .masked(true)
                .placeholder("The Digital ID's password")
        });
        let reason = cx.new(|cx| {
            let mut s =
                InputState::new(window, cx).placeholder("Optional, e.g. I approve this document");
            if let Some(r) = &prefs.sign_reason {
                s.set_value(r.clone(), window, cx);
            }
            s
        });
        password.update(cx, |p, cx| p.focus(window, cx));
        self.digital.dialog = Some(SignDialog {
            page,
            rect,
            ids,
            chosen,
            password,
            remember: false,
            reason,
            drawn: prefs.sign_drawn && prefs.signature.is_some(),
            lock: false,
            timestamp: prefs.sign_timestamp && prefs.timestamp_server.is_some(),
            error: None,
            busy: None,
            preview: None,
        });
        cx.notify();
    }

    /// Close the dialog without signing.
    pub(super) fn cancel_digital(&mut self, cx: &mut Context<Self>) -> bool {
        let busy = self.digital.dialog.take().is_some()
            || self.digital.placing.take().is_some()
            || self.ann.tool == Tool::DigitalId;
        if busy {
            self.ann.tool = Tool::Select;
            cx.notify();
        }
        busy
    }

    /// The chosen ID, unlocked: remembered, or opened with the password.
    fn unlock_chosen(&mut self, cx: &mut Context<Self>) -> Result<Arc<DigitalId>, String> {
        let d = self.digital.dialog.as_ref().ok_or_else(String::new)?;
        let stored = d
            .ids
            .get(d.chosen)
            .ok_or("Add a Digital ID to sign with first.")?;
        let fp = stored.fingerprint().to_string();
        if let Some(id) = cx.global::<AppState>().unlocked.get(&fp) {
            return Ok(id.clone());
        }
        let password = d.password.read(cx).value().to_string();
        let store = AppState::ids(cx).ok_or("There's nowhere to keep Digital IDs.")?;
        let id = Arc::new(store.unlock(&fp, &password).map_err(|e| e.to_string())?);
        if d.remember {
            cx.global_mut::<AppState>().unlocked.insert(fp, id.clone());
        }
        Ok(id)
    }

    /// The dialog's Sign & Save (or Save As): sign in the background, then
    /// ask the tab to save.
    pub(super) fn sign_and_save(&mut self, save_as: bool, cx: &mut Context<Self>) {
        if self
            .digital
            .dialog
            .as_ref()
            .is_none_or(|d| d.busy.is_some())
        {
            return;
        }
        let fail = |this: &mut Self, e: String, cx: &mut Context<Self>| {
            if let Some(d) = &mut this.digital.dialog {
                d.error = Some(e);
            }
            cx.notify();
        };
        let id = match self.unlock_chosen(cx) {
            Ok(id) => id,
            Err(e) => return fail(self, e, cx),
        };
        if let Err(e) = id.usable_at(std::time::SystemTime::now()) {
            return fail(self, e, cx);
        }
        let unsigned = match self.unsigned_bytes(cx) {
            Ok(b) => b,
            Err(e) => return fail(self, e, cx),
        };
        let lock = self.signatures().is_empty();
        let Some(d) = self.digital.dialog.as_mut() else {
            return;
        };
        let drawn = AppState::prefs(cx)
            .signature
            .clone()
            .filter(|s| d.drawn && !s.is_empty());
        let reason = d.reason.read(cx).value().trim().to_string();
        let reason = (!reason.is_empty()).then_some(reason);
        let server = AppState::prefs(cx)
            .timestamp_server
            .clone()
            .filter(|_| d.timestamp);
        let (drawn_pref, timestamp) = (d.drawn, d.timestamp);
        let spec = SignSpec {
            page: d.page,
            rect: d.rect,
            look: drawn.map_or(Look::Name, Look::Drawn),
            reason: reason.clone(),
            location: None,
            lock: d.lock && lock,
        };
        AppState::update_prefs(cx, |p| {
            p.default_id = Some(id.signer.fingerprint.clone());
            p.sign_reason = reason;
            p.sign_drawn = drawn_pref;
            p.sign_timestamp = timestamp;
        });
        let doing = match &server {
            Some(url) => format!("Getting trusted time from {}…", crate::timestamp::host(url)),
            None => "Signing…".to_string(),
        };
        let original = Arc::new(unsigned.clone());
        let fetch = self.signed.fetch.clone();
        let work = cx.background_spawn(async move {
            let stamp = |value: &[u8]| match &server {
                Some(url) => crate::timestamp::fetch(url, value),
                None => Err(String::new()),
            };
            let stamp: Option<mdedit_core::pdf::Stamp<'_>> =
                server.is_some().then_some(&stamp as _);
            let signed =
                mdedit_core::pdf::sign_with(&original, &id, &spec, &SignTime::now(), stamp)?;
            if server.is_none() {
                return Ok(signed);
            }
            // With trusted time, what's needed to check it for years too,
            // as far as it can be had: signed is signed either way.
            let lasting = mdedit_core::pdf::add_long_term(
                &Arc::new(signed.clone()),
                &Evidence::default(),
                &|r| fetch(r),
                None,
                super::signed::unix_now(),
                true,
            );
            Ok(lasting.map_or(signed, |l| l.bytes))
        });
        let task = cx.spawn(async move |this, cx| {
            let result = work.await;
            this.update(cx, |this, cx| {
                let Some(d) = this.digital.dialog.as_mut() else {
                    return;
                };
                d.busy = None;
                match result {
                    Ok(signed) => {
                        this.digital.dialog = None;
                        this.save_signed(unsigned, signed, save_as, cx);
                    }
                    Err(SignError::Timestamp(e)) => {
                        d.error = Some(format!(
                            "{e} Try again, or untick trusted time to sign without it."
                        ));
                    }
                    Err(e) => d.error = Some(e.to_string()),
                }
                cx.notify();
            })
            .ok();
        });
        if let Some(d) = self.digital.dialog.as_mut() {
            d.error = None;
            d.busy = Some((doing, task));
        }
        cx.notify();
    }

    /// Have the tab save `signed`, made from `unsigned` (what it would
    /// save now): in place, or as a new file.
    pub(super) fn save_signed(
        &mut self,
        unsigned: Vec<u8>,
        signed: Vec<u8>,
        save_as: bool,
        cx: &mut Context<Self>,
    ) {
        self.digital.ready = Some(Ready { unsigned, signed });
        cx.emit(PdfEvent::Sign { save_as });
    }

    /// The save that was to sign didn't happen (cancelled, or the file
    /// changed on disk): forget the request.
    pub fn forget_signing(&mut self, cx: &mut Context<Self>) {
        if self.digital.ready.take().is_some() {
            cx.notify();
        }
    }

    /// Is a signing waiting for the save?
    #[cfg(test)]
    pub fn signing_pending(&self) -> bool {
        self.digital.ready.is_some()
    }

    /// Signing in the background just now?
    #[cfg(test)]
    pub fn signing_busy(&self) -> bool {
        self.digital
            .dialog
            .as_ref()
            .is_some_and(|d| d.busy.is_some())
    }

    #[cfg(test)]
    pub fn ask_trusted_time(&mut self, on: bool) {
        if let Some(d) = &mut self.digital.dialog {
            d.timestamp = on;
        }
    }

    /// The dialog's box, if it's open.
    #[cfg(test)]
    pub fn sign_dialog_rect(&self) -> Option<[f32; 4]> {
        self.digital.dialog.as_ref().map(|d| d.rect)
    }

    #[cfg(test)]
    pub fn sign_dialog_error(&self) -> Option<String> {
        self.digital.dialog.as_ref().and_then(|d| d.error.clone())
    }

    /// Type into the dialog: the password, and the lock choice.
    #[cfg(test)]
    pub fn fill_sign_dialog(
        &mut self,
        password: &str,
        lock: bool,
        remember: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(d) = &mut self.digital.dialog {
            d.lock = lock;
            d.remember = remember;
            let pw = password.to_string();
            d.password.update(cx, |i, cx| i.set_value(pw, window, cx));
        }
    }

    /// Open the dialog on a box, as the mouse would.
    #[cfg(test)]
    pub fn sign_box(
        &mut self,
        page: usize,
        rect: [f32; 4],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_sign_dialog(page, rect, window, cx)
    }

    #[cfg(test)]
    pub fn sign_now(&mut self, save_as: bool, cx: &mut Context<Self>) {
        self.sign_and_save(save_as, cx)
    }

    /// For saving: `bytes` as signed, if the dialog signed them.
    pub(super) fn sign_if_asked(&mut self, bytes: Vec<u8>) -> Result<Vec<u8>, String> {
        self.digital.just_signed = false;
        let Some(ready) = self.digital.ready.take() else {
            return Ok(bytes);
        };
        if ready.unsigned != bytes {
            return Err("The document changed while it was being signed. Sign it again.".into());
        }
        self.digital.just_signed = true;
        Ok(ready.signed)
    }

    // ---------- drawing ----------

    /// The box being placed, or waiting in the dialog, on `page`.
    pub(super) fn render_sign_box(
        &self,
        page: usize,
        layout: &Layout,
        cx: &App,
    ) -> Option<AnyElement> {
        let rect = match (&self.digital.placing, &self.digital.dialog) {
            (Some(p), _) if p.page == page => [
                p.from.0.min(p.to.0),
                p.from.1.min(p.to.1),
                p.from.0.max(p.to.0),
                p.from.1.max(p.to.1),
            ],
            (_, Some(d)) if d.page == page => d.rect,
            // Before the press: the box a click there would make, faintly.
            (None, None) if self.ann.tool == Tool::DigitalId => match self.ann.hover {
                Some((p, x, y)) if p == page => {
                    let (pw, ph) = layout.sizes[page];
                    click_box(x, y, pw / layout.scale, ph / layout.scale)
                }
                _ => return None,
            },
            _ => return None,
        };
        let faint = self.digital.placing.is_none() && self.digital.dialog.is_none();
        let s = layout.scale;
        let accent = cx.theme().primary;
        Some(
            div()
                .when(faint, |d| d.opacity(0.5))
                .absolute()
                .left(px(rect[0] * s))
                .top(px(rect[1] * s))
                .w(px((rect[2] - rect[0]) * s))
                .h(px((rect[3] - rect[1]) * s))
                .border_2()
                .border_dashed()
                .border_color(accent)
                .bg(accent.opacity(0.08))
                .into_any_element(),
        )
    }

    /// Keep the dialog's preview up to date.
    pub(super) fn prepare_sign_preview(&mut self, window: &Window, cx: &App) {
        let Some(d) = &self.digital.dialog else {
            return;
        };
        let Some(stored) = d.ids.get(d.chosen) else {
            return;
        };
        let name = stored.signer.name.clone();
        let reason = d.reason.read(cx).value().trim().to_string();
        let drawn = AppState::prefs(cx)
            .signature
            .clone()
            .filter(|s| d.drawn && !s.is_empty());
        let look = drawn.map_or(Look::Name, Look::Drawn);
        let when = SignTime::now().shown;
        // The minute shown changes; the rest only as the person changes it.
        let key = format!("{name}|{reason}|{look:?}|{when}|{:?}", d.rect);
        if d.preview.as_ref().is_some_and(|(k, _)| *k == key) {
            return;
        }
        let (w, h) = (d.rect[2] - d.rect[0], d.rect[3] - d.rect[1]);
        let scale = PREVIEW_H / h.max(1.) * window.scale_factor();
        let reason = (!reason.is_empty()).then_some(reason);
        let img =
            mdedit_core::pdf::sign_preview(w, h, &look, &name, &when, reason.as_deref(), scale)
                .and_then(to_render_image);
        if let Some(d) = &mut self.digital.dialog {
            if let Some((_, old)) = d.preview.take() {
                self.to_drop.push(old);
            }
            d.preview = img.map(|i| (key, i));
        }
    }

    pub(super) fn render_sign_dialog(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let d = self.digital.dialog.as_ref()?;
        let theme = cx.theme();
        let (bg, border, muted, danger) = (
            theme.popover,
            theme.border,
            theme.muted_foreground,
            theme.danger,
        );
        let label = |t: &'static str| div().w(px(96.)).flex_none().text_color(muted).child(t);
        let row = || div().flex().items_center().gap(px(8.));
        let mut card = div()
            .id("pdf-sign-dialog")
            .w(px(520.))
            .flex()
            .flex_col()
            .gap(px(12.))
            .p(px(18.))
            .rounded(px(10.))
            .bg(bg)
            .border_1()
            .border_color(border)
            .shadow_lg()
            .font_family(UI_FONT)
            .text_sm()
            .child(
                div()
                    .text_base()
                    .font_weight(FontWeight::SEMIBOLD)
                    .child("Sign with Digital ID"),
            );
        let cancel = Button::new("pdf-sign-cancel")
            .small()
            .ghost()
            .label("Cancel")
            .on_click(cx.listener(|this, _, _, cx| {
                this.cancel_digital(cx);
            }));
        if d.ids.is_empty() {
            card = card
                .child(div().child(
                    "You need a Digital ID to sign with. Make a personal one in a moment, or \
                     add one you have as a .p12 or .pfx file.",
                ))
                .child(
                    div().flex().justify_end().gap(px(6.)).child(cancel).child(
                        Button::new("pdf-sign-add")
                            .small()
                            .primary()
                            .label("Set Up a Digital ID…")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.cancel_digital(cx);
                                cx.emit(PdfEvent::ManageIds);
                            })),
                    ),
                );
            return Some(overlay(card.into_any_element()));
        }
        let stored = &d.ids[d.chosen.min(d.ids.len() - 1)];
        let title = |s: &StoredId| {
            if s.signer.self_made {
                format!("{} (personal)", s.signer.name)
            } else {
                format!("{} · {}", s.signer.name, s.signer.issuer)
            }
        };
        let unlocked = cx
            .global::<AppState>()
            .unlocked
            .contains_key(stored.fingerprint());
        let this = cx.entity().downgrade();
        let choices: Vec<(usize, String, bool)> = d
            .ids
            .iter()
            .enumerate()
            .map(|(i, s)| (i, title(s), i == d.chosen))
            .collect();
        let only = title(stored);
        let picker = Button::new("pdf-sign-id")
            .small()
            .outline()
            .label(only.clone())
            .dropdown_menu(move |mut menu, _, _| {
                for (i, label, on) in &choices {
                    let (i, this) = (*i, this.clone());
                    menu = menu.item(PopupMenuItem::new(label.clone()).checked(*on).on_click(
                        move |_, _, cx| {
                            this.update(cx, |v, cx| {
                                if let Some(d) = &mut v.digital.dialog {
                                    d.chosen = i;
                                    d.error = None;
                                }
                                cx.notify();
                            })
                            .ok();
                        },
                    ));
                }
                menu
            });
        card = card.child(
            row()
                .child(label("Digital ID"))
                .child(div().flex_1().min_w_0().map(|el| {
                    // One ID: nothing to choose, so just its name.
                    if d.ids.len() < 2 {
                        el.text_sm().overflow_hidden().text_ellipsis().child(only)
                    } else {
                        el.child(picker)
                    }
                }))
                .child(
                    Button::new("pdf-sign-manage")
                        .small()
                        .ghost()
                        .label("Add…")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.cancel_digital(cx);
                            cx.emit(PdfEvent::ManageIds);
                        })),
                ),
        );
        card = if unlocked {
            card.child(
                row()
                    .child(label("Password"))
                    .child(
                        div()
                            .flex_1()
                            .text_color(muted)
                            .child("Unlocked until mdedit quits"),
                    )
                    .child(
                        Button::new("pdf-sign-forget")
                            .small()
                            .ghost()
                            .label("Lock")
                            .on_click(cx.listener(|this, _, _, cx| {
                                if let Some(fp) = this.digital.dialog.as_ref().and_then(|d| {
                                    d.ids.get(d.chosen).map(|s| s.fingerprint().to_string())
                                }) {
                                    cx.global_mut::<AppState>().unlocked.remove(&fp);
                                }
                                cx.notify();
                            })),
                    ),
            )
        } else {
            card.child(
                row()
                    .child(label("Password"))
                    .child(div().flex_1().child(Input::new(&d.password).small()))
                    .child(
                        Checkbox::new("pdf-sign-remember")
                            .label("Remember until I quit")
                            .checked(d.remember)
                            .on_click(cx.listener(|this, on: &bool, _, cx| {
                                if let Some(d) = &mut this.digital.dialog {
                                    d.remember = *on;
                                }
                                cx.notify();
                            })),
                    ),
            )
        };
        if let Some((_, img)) = &d.preview {
            let (w, h) = (d.rect[2] - d.rect[0], d.rect[3] - d.rect[1]);
            let shown_w = PREVIEW_H * w / h.max(1.);
            let (pw, ph) = if shown_w > 480. {
                (480., 480. * h / w.max(1.))
            } else {
                (shown_w, PREVIEW_H)
            };
            card = card.child(
                div()
                    .flex()
                    .justify_center()
                    .p(px(8.))
                    .rounded(px(6.))
                    .bg(gpui_kit::white())
                    .border_1()
                    .border_color(border)
                    .child(img_element(img.clone(), pw, ph)),
            );
        }
        let has_drawn = AppState::prefs(cx)
            .signature
            .as_ref()
            .is_some_and(|s| !s.is_empty());
        card = card.child(
            row()
                .child(label("Show"))
                .child(
                    Radio::new("pdf-sign-drawn")
                        .label("Drawn signature and name")
                        .checked(d.drawn)
                        .disabled(!has_drawn)
                        .on_click(cx.listener(|this, _, _, cx| {
                            if let Some(d) = &mut this.digital.dialog {
                                d.drawn = true;
                            }
                            cx.notify();
                        })),
                )
                .child(
                    Radio::new("pdf-sign-name")
                        .label("Name only")
                        .checked(!d.drawn)
                        .on_click(cx.listener(|this, _, _, cx| {
                            if let Some(d) = &mut this.digital.dialog {
                                d.drawn = false;
                            }
                            cx.notify();
                        })),
                ),
        );
        if !has_drawn {
            card =
                card.child(div().text_xs().text_color(muted).pl(px(104.)).child(
                    "To show a drawn signature, draw one first with Sign › Draw Signature.",
                ));
        }
        card = card.child(
            row()
                .child(label("Reason"))
                .child(div().flex_1().child(Input::new(&d.reason).small())),
        );
        if self.signatures().is_empty() {
            card = card.child(
                div().flex().gap(px(8.)).child(label("Afterwards")).child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(4.))
                        .child(
                            Radio::new("pdf-sign-open")
                                .label("Others may fill in forms, comment and sign")
                                .checked(!d.lock)
                                .on_click(cx.listener(|this, _, _, cx| {
                                    if let Some(d) = &mut this.digital.dialog {
                                        d.lock = false;
                                    }
                                    cx.notify();
                                })),
                        )
                        .child(
                            Radio::new("pdf-sign-lock")
                                .label("Nothing may change (lock the document)")
                                .checked(d.lock)
                                .on_click(cx.listener(|this, _, _, cx| {
                                    if let Some(d) = &mut this.digital.dialog {
                                        d.lock = true;
                                    }
                                    cx.notify();
                                })),
                        ),
                ),
            );
        }
        let server = AppState::prefs(cx).timestamp_server.clone();
        card = card.child(
            row().child(label("Trusted time")).child(match &server {
                Some(url) => Checkbox::new("pdf-sign-timestamp")
                    .label(format!(
                        "Add trusted time from {}",
                        crate::timestamp::host(url)
                    ))
                    .checked(d.timestamp)
                    .on_click(cx.listener(|this, on: &bool, _, cx| {
                        if let Some(d) = &mut this.digital.dialog {
                            d.timestamp = *on;
                            d.error = None;
                        }
                        cx.notify();
                    }))
                    .into_any_element(),
                None => div()
                    .flex_1()
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .child(
                        div()
                            .text_xs()
                            .text_color(muted)
                            .child("Choose a timestamp service to add it."),
                    )
                    .child(
                        Button::new("pdf-sign-tsa")
                            .xsmall()
                            .ghost()
                            .label("Settings…")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.cancel_digital(cx);
                                cx.emit(PdfEvent::ManageIds);
                            })),
                    )
                    .into_any_element(),
            }),
        );
        if server.is_some() && d.timestamp {
            card = card.child(div().text_xs().text_color(muted).pl(px(104.)).child(
                "Shows when it was signed, and stores what's needed to check it for years, so \
                 the signature stays good after the Digital ID expires. Only a fingerprint of \
                 the signature is sent.",
            ));
        }
        let busy = d.busy.as_ref().map(|(doing, _)| doing.clone());
        let note = if self.ann.is_dirty() {
            "Signing saves the file. What you've added is saved first, and is part of what you sign."
        } else {
            "Signing saves the file."
        };
        card = card
            .child(div().text_xs().text_color(muted).child(note))
            .when_some(d.error.clone(), |c, e| {
                c.child(div().text_color(danger).child(e))
            })
            .when_some(busy.clone(), |c, doing| {
                c.child(div().text_color(muted).child(doing))
            })
            .child(
                div()
                    .flex()
                    .justify_end()
                    .gap(px(6.))
                    .child(cancel)
                    .child(
                        Button::new("pdf-sign-save-as")
                            .small()
                            .outline()
                            .label("Sign & Save As…")
                            .disabled(busy.is_some())
                            .on_click(cx.listener(|this, _, _, cx| this.sign_and_save(true, cx))),
                    )
                    .child(
                        Button::new("pdf-sign-save")
                            .small()
                            .primary()
                            .label("Sign & Save")
                            .disabled(busy.is_some())
                            .on_click(cx.listener(|this, _, _, cx| this.sign_and_save(false, cx))),
                    ),
            );
        Some(overlay(card.into_any_element()))
    }
}

fn img_element(image: Arc<RenderImage>, w: f32, h: f32) -> impl IntoElement {
    gpui_kit::img(ImageSource::Render(image)).w(px(w)).h(px(h))
}

fn overlay(card: AnyElement) -> AnyElement {
    div()
        .id("pdf-sign-overlay")
        .absolute()
        .inset_0()
        .flex()
        .items_center()
        .justify_center()
        .bg(gpui_kit::black().opacity(0.25))
        .occlude()
        .child(card)
        .into_any_element()
}
