//! Signed PDFs: a bar over the pages saying whether the signatures hold
//! and who made them, the list of signatures for the sidebar, a way to see
//! the document exactly as each signer signed it, and guards so adding to a
//! signed document doesn't break what its signers allowed.

use std::collections::HashMap;
use std::sync::Arc;

use gpui_kit::component::ActiveTheme as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::{Disableable as _, Sizable as _};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use mdedit_core::pdf::{Check, Evidence, Request, Revocation, Signature, Status};

use super::annotate::Tool;
use super::{PdfEvent, PdfView};
use crate::state::AppState;
use crate::theme::UI_FONT;

pub(super) struct Signed {
    pub list: Vec<Signature>,
    /// What the document's certification permits after it, if certified.
    pub certified: Option<u8>,
    /// Showing the version signature `i` signed, not the current one.
    pub viewing: Option<usize>,
    /// The person said yes to adding comments the signer didn't allow.
    comments_ok: bool,
    /// Asking that, for this tool.
    pub asking: Option<Tool>,
    /// Asking online whether signature `i`'s Digital ID was revoked.
    checking: HashMap<usize, Task<()>>,
    /// What asking online gathered, by signature: for storing in the
    /// document so it can be checked later without asking.
    pub gathered: HashMap<usize, Evidence>,
    /// How to fetch from the network (a stand-in in tests).
    pub fetch: Fetcher,
}

/// A way to fetch from the network, shared with background work.
pub type Fetcher = Arc<dyn Fn(&Request) -> Result<Vec<u8>, String> + Send + Sync>;

impl Signed {
    pub fn new() -> Self {
        Signed {
            list: Vec::new(),
            certified: None,
            viewing: None,
            comments_ok: false,
            asking: None,
            checking: HashMap::new(),
            gathered: HashMap::new(),
            fetch: Arc::new(crate::net::fetch),
        }
    }

    pub fn load(&mut self, list: Vec<Signature>, certified: Option<u8>) {
        self.list = list;
        self.certified = certified;
        self.viewing = None;
        self.asking = None;
        self.checking.clear();
        self.gathered.clear();
    }
}

fn unix_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

/// Can signature `s` be asked about online: checked, with a Digital ID an
/// issuer made?
fn askable(s: &Signature) -> bool {
    s.check == Check::Valid && s.signer.as_ref().is_some_and(|sg| !sg.self_made)
}

/// Is it one of the person's own?
fn own(cx: &App, fingerprint: &str) -> bool {
    AppState::ids(cx).is_some_and(|s| s.list().iter().any(|i| i.fingerprint() == fingerprint))
}

/// "A", "A and B", "A, B and 2 others".
fn names(list: &[Signature]) -> String {
    let mut who: Vec<&str> = Vec::new();
    for s in list {
        if !who.contains(&s.who()) {
            who.push(s.who());
        }
    }
    match who.as_slice() {
        [] => String::new(),
        [a] => a.to_string(),
        [a, b] => format!("{a} and {b}"),
        [a, b, rest @ ..] => format!("{a}, {b} and {} others", rest.len()),
    }
}

/// How bad a status is, for picking the one the bar shows.
fn rank(s: &Status) -> u8 {
    match s {
        Status::Bad(_) => 3,
        Status::Unknown(_) => 2,
        Status::Good { trusted: false, .. } => 1,
        Status::Good { trusted: true, .. } => 0,
    }
}

/// The mark, the colour and the words for a status.
fn look(s: &Status, cx: &App) -> (&'static str, Hsla, String) {
    let theme = cx.theme();
    match s {
        Status::Good {
            trusted: true,
            changed,
            ..
        } => (
            "✓",
            theme.success,
            if *changed {
                "changed since only in ways the signer allowed".into()
            } else {
                "unchanged since signing".into()
            },
        ),
        Status::Good {
            trusted: false,
            changed,
            note,
        } => {
            let why = note.as_deref().unwrap_or("identity not verified");
            (
                "!",
                theme.warning,
                if *changed {
                    format!("{why} · changed since only in ways the signer allowed")
                } else {
                    why.to_string()
                },
            )
        }
        Status::Unknown(why) => ("?", theme.muted_foreground, why.clone()),
        Status::Bad(why) => ("✕", theme.danger, why.clone()),
    }
}

/// A round mark in `color`.
fn badge(mark: &'static str, color: Hsla) -> Div {
    div()
        .flex_none()
        .size(px(16.))
        .rounded_full()
        .bg(color)
        .flex()
        .items_center()
        .justify_center()
        .text_color(gpui_kit::white())
        .text_size(px(10.))
        .font_weight(FontWeight::BOLD)
        .child(mark)
}

impl PdfView {
    pub fn signatures(&self) -> &[Signature] {
        &self.signed.list
    }

    pub fn certified(&self) -> Option<u8> {
        self.signed.certified
    }

    /// Which signed version is shown, if not the current one.
    pub fn viewing_signed(&self) -> Option<usize> {
        self.signed.viewing
    }

    pub fn status_of(&self, i: usize, cx: &App) -> Option<Status> {
        let s = self.signed.list.get(i)?;
        Some(s.status(&AppState::trust(cx)))
    }

    /// Is signature `i`'s revocation being asked about just now?
    pub fn checking_revocation(&self, i: usize) -> bool {
        self.signed.checking.contains_key(&i)
    }

    /// Ask the issuers online whether signature `i`'s Digital ID, or an
    /// issuer above it, was revoked.
    pub fn check_revocation(&mut self, i: usize, cx: &mut Context<Self>) {
        let Some(sig) = self.signed.list.get(i).cloned() else {
            return;
        };
        if self.signed.checking.contains_key(&i) || sig.check != Check::Valid {
            return;
        }
        let same = (sig.field.clone(), sig.signed_len);
        let fetch = self.signed.fetch.clone();
        let work = cx.background_spawn(async move { sig.check_online(&|r| fetch(r), unix_now()) });
        let task = cx.spawn(async move |this, cx| {
            let got = work.await;
            this.update(cx, |this, cx| {
                this.signed.checking.remove(&i);
                // The same signature still: the document wasn't reopened.
                if let Some(s) = this.signed.list.get_mut(i)
                    && (s.field.clone(), s.signed_len) == same
                {
                    s.revocation = got.revocation;
                    if !got.evidence.is_empty() {
                        this.signed.gathered.insert(i, got.evidence);
                    }
                }
                cx.notify();
            })
            .ok();
        });
        self.signed.checking.insert(i, task);
        cx.notify();
    }

    /// Ask about every signature that can be asked about, if the person
    /// wants that on opening.
    pub(super) fn check_revocation_on_open(&mut self, cx: &mut Context<Self>) {
        if !AppState::try_prefs(cx).is_some_and(|p| p.check_revocation) {
            return;
        }
        for i in 0..self.signed.list.len() {
            if askable(&self.signed.list[i]) {
                self.check_revocation(i, cx);
            }
        }
    }

    /// Show the document as signature `i` signed it.
    pub fn view_signed(&mut self, i: usize, cx: &mut Context<Self>) {
        let Some(len) = self.signed.list.get(i).map(|s| s.signed_len) else {
            return;
        };
        if len == 0 || len > self.bytes.len() {
            return;
        }
        self.finish_edit(cx);
        self.ann.selected = None;
        self.ann.tool = Tool::Select;
        self.signed.viewing = Some(i);
        // Exactly as signed: comments and all.
        self.redraw(Arc::new(self.bytes[..len].to_vec()), false, cx);
        cx.emit(PdfEvent::Changed);
        cx.notify();
    }

    /// Back from a signed version to the document as it is.
    pub fn view_current(&mut self, cx: &mut Context<Self>) {
        if self.signed.viewing.take().is_some() {
            let bytes = self.ann.base.clone().unwrap_or_else(|| self.bytes.clone());
            self.redraw(bytes, true, cx);
            cx.emit(PdfEvent::Changed);
            cx.notify();
        }
    }

    /// Why the tools can't be used just now, if they can't.
    pub(super) fn tools_blocked(&self) -> Option<&'static str> {
        if self.signed.viewing.is_some() {
            Some("This is an earlier version: go back to the current one to add to it")
        } else if self.signed.certified == Some(1) {
            Some("The signer locked this document")
        } else {
            None
        }
    }

    /// Why Make Permanent can't be used, if it can't.
    pub(super) fn permanent_blocked(&self) -> Option<&'static str> {
        (!self.signed.list.is_empty()).then_some(
            "This is signed: making additions permanent would change the signed pages, so \
             the signatures would show as broken",
        )
    }

    /// Choosing `tool` first needs a yes: the signer allowed form filling
    /// only.
    pub(super) fn needs_comment_ok(&self) -> bool {
        self.signed.certified == Some(2) && !self.signed.comments_ok
    }

    pub(super) fn ask_comments(&mut self, tool: Tool, cx: &mut Context<Self>) {
        self.signed.asking = Some(tool);
        cx.notify();
    }

    pub(super) fn allow_comments(&mut self, cx: &mut Context<Self>) {
        self.signed.comments_ok = true;
        if let Some(tool) = self.signed.asking.take() {
            self.set_tool(tool, cx);
        }
        cx.notify();
    }

    /// Escape, as far as signatures go: true if it did something.
    pub(super) fn cancel_signed(&mut self, cx: &mut Context<Self>) -> bool {
        if self.signed.asking.take().is_some() {
            cx.notify();
            true
        } else if self.signed.viewing.is_some() {
            self.view_current(cx);
            true
        } else {
            false
        }
    }

    // ---------- drawing ----------

    /// The bar over the pages of a signed document.
    pub(super) fn render_signed_bar(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        if self.signed.list.is_empty() {
            return None;
        }
        let theme = cx.theme();
        let (border, muted, bg) = (theme.border, theme.muted_foreground, theme.secondary);
        let bar = div()
            .flex()
            .flex_none()
            .items_center()
            .gap(px(8.))
            .h(px(32.))
            .px(px(12.))
            .border_b_1()
            .border_color(border)
            .bg(bg)
            .font_family(UI_FONT)
            .text_sm();
        if let Some(i) = self.signed.viewing {
            let s = &self.signed.list[i];
            let when = s
                .signed_at
                .as_deref()
                .map(|t| format!(" on {t}"))
                .unwrap_or_default();
            return Some(
                bar.child(div().flex_1().child(format!(
                    "Showing the document as {} signed it{when}.",
                    s.who()
                )))
                .child(
                    Button::new("pdf-view-current")
                        .xsmall()
                        .primary()
                        .label("Back to Current Version")
                        .on_click(cx.listener(|this, _, _, cx| this.view_current(cx))),
                )
                .into_any_element(),
            );
        }
        let statuses: Vec<Status> = (0..self.signed.list.len())
            .filter_map(|i| self.status_of(i, cx))
            .collect();
        let worst = statuses.iter().max_by_key(|s| rank(s))?;
        let (mark, color, words) = look(worst, cx);
        let mut text = format!("Signed by {} · {words}", names(&self.signed.list));
        if matches!(worst, Status::Bad(_) | Status::Unknown(_)) && self.signed.list.len() > 1 {
            let i = statuses.iter().position(|s| s == worst).unwrap_or(0);
            text = format!(
                "Signed by {} · {}: {words}",
                names(&self.signed.list),
                self.signed.list[i].who()
            );
        }
        let adding = self.ann.is_dirty() && !matches!(worst, Status::Bad(_));
        Some(
            bar.child(badge(mark, color))
                .child(div().flex_1().min_w_0().truncate().child(text))
                .when(adding, |d| {
                    d.child(
                        div()
                            .text_xs()
                            .text_color(muted)
                            .child("What you add is saved after the signatures"),
                    )
                })
                .child(
                    Button::new("pdf-signature-details")
                        .xsmall()
                        .ghost()
                        .label("Details")
                        .on_click(cx.listener(|_, _, _, cx| cx.emit(PdfEvent::ShowSignatures))),
                )
                .into_any_element(),
        )
    }

    /// The question before adding comments the signer didn't allow.
    pub(super) fn render_ask_comments(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        self.signed.asking?;
        Some(dialog(
            "pdf-ask-comments",
            "Add to a document the signer limited?",
            "The signer allowed only form filling and further signatures. If you add text, \
             ticks, crosses or a drawn signature, other apps will show the signature as \
             changed in a way the signer didn't allow.",
            None,
            vec![
                Button::new("pdf-ask-cancel")
                    .small()
                    .ghost()
                    .label("Cancel")
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.signed.asking = None;
                        cx.notify();
                    }))
                    .into_any_element(),
                Button::new("pdf-ask-ok")
                    .small()
                    .primary()
                    .label("Add Anyway")
                    .on_click(cx.listener(|this, _, _, cx| this.allow_comments(cx)))
                    .into_any_element(),
            ],
            cx,
        ))
    }
}

/// A small card over the pages asking something, with `buttons` at its
/// foot.
pub(super) fn dialog(
    id: &'static str,
    title: &str,
    body: &str,
    note: Option<&str>,
    buttons: Vec<AnyElement>,
    cx: &App,
) -> AnyElement {
    let theme = cx.theme();
    let (bg, border, muted) = (theme.popover, theme.border, theme.muted_foreground);
    div()
        .id(id)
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
                .child(div().text_base().child(title.to_string()))
                .child(div().text_sm().child(body.to_string()))
                .when_some(note, |d, n| {
                    d.child(div().text_xs().text_color(muted).child(n.to_string()))
                })
                .child(div().flex().justify_end().gap(px(6.)).children(buttons)),
        )
        .into_any_element()
}

/// The signatures of one PDF, for the sidebar.
pub struct SignatureList {
    pdf: WeakEntity<PdfView>,
    _watch: Subscription,
}

impl SignatureList {
    pub fn new(pdf: &Entity<PdfView>, cx: &mut Context<Self>) -> Self {
        SignatureList {
            pdf: pdf.downgrade(),
            _watch: cx.observe(pdf, |_, _, cx| cx.notify()),
        }
    }
}

impl Render for SignatureList {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(pdf) = self.pdf.upgrade() else {
            return div().into_any_element();
        };
        let theme = cx.theme();
        let (muted, border) = (theme.muted_foreground, theme.border);
        let view = pdf.read(cx);
        let certified = view.certified();
        let viewing = view.viewing_signed();
        let list: Vec<(Signature, Status)> = view
            .signatures()
            .iter()
            .enumerate()
            .filter_map(|(i, s)| Some((s.clone(), view.status_of(i, cx)?)))
            .collect();
        let checking: Vec<bool> = (0..list.len())
            .map(|i| view.checking_revocation(i))
            .collect();
        let mut col = div()
            .id("pdf-signature-list")
            .size_full()
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .gap(px(10.))
            .p(px(10.))
            .font_family(UI_FONT)
            .text_sm();
        if let Some(p) = certified {
            let what = match p {
                1 => "no changes",
                2 => "form filling and further signatures",
                _ => "form filling, comments and further signatures",
            };
            col = col.child(
                div()
                    .text_xs()
                    .text_color(muted)
                    .child(format!("Certified by its first signer, who allows {what}.")),
            );
        }
        for (i, (s, status)) in list.into_iter().enumerate() {
            let (mark, color, words) = look(&status, cx);
            let fact = |label: &str, value: String| {
                div()
                    .text_xs()
                    .text_color(muted)
                    .child(format!("{label} {value}"))
            };
            let mut later = Vec::new();
            if s.later.pages {
                later.push("pages");
            }
            if s.later.document {
                later.push("settings, attachments or scripts");
            }
            if s.later.removed {
                later.push("a signature removed");
            }
            if s.later.comments {
                later.push("comments");
            }
            if s.later.forms {
                later.push("form fields");
            }
            if s.later.signatures {
                later.push("signatures");
            }
            let mut card = div()
                .flex()
                .flex_col()
                .gap(px(4.))
                .p(px(10.))
                .rounded(px(8.))
                .border_1()
                .border_color(border)
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(6.))
                        .child(badge(mark, color))
                        .child(
                            div()
                                .font_weight(FontWeight::MEDIUM)
                                .child(s.who().to_string()),
                        ),
                )
                .child(div().text_xs().child(words));
            let trust = AppState::trust(cx);
            let mut trust_service = None;
            match (&s.timestamp, s.trusted_time(&trust)) {
                (Some(ts), Some(_)) => {
                    card = card.child(fact(
                        "Signed",
                        format!("{} (trusted time from {})", ts.shown, ts.service),
                    ));
                }
                (ts, _) => {
                    if let Some(t) = &s.signed_at {
                        card = card.child(fact("Signed", format!("{t} (by the signer's clock)")));
                    }
                    match ts.as_ref().map(|ts| (ts, &ts.check)) {
                        Some((ts, Check::Valid)) => {
                            card = card.child(fact(
                                "Timestamp:",
                                format!(
                                    "{} from {}, a timestamp service mdedit doesn't recognise",
                                    ts.shown, ts.service
                                ),
                            ));
                            trust_service = ts.certificate.clone();
                        }
                        Some((_, Check::Broken(why) | Check::Unsupported(why))) => {
                            card =
                                card.child(fact("Its timestamp doesn't check out:", why.clone()));
                        }
                        None => {}
                    }
                }
            }
            if let Some(r) = &s.reason {
                card = card.child(fact("Reason:", r.clone()));
            }
            if let Some(l) = &s.location {
                card = card.child(fact("Where:", l.clone()));
            }
            if !later.is_empty() {
                card = card.child(fact("Changed since:", later.join(", ")));
            }
            if let Some(signer) = &s.signer {
                let issued = if signer.self_made {
                    "Made by the signer themselves".to_string()
                } else {
                    format!("Issued by {}", signer.issuer)
                };
                card = card
                    .when_some(signer.email.clone(), |d, e| d.child(fact("Email:", e)))
                    .child(fact(
                        &issued,
                        format!("· valid {} to {}", signer.valid_from, signer.valid_to),
                    ))
                    .child(
                        div()
                            .text_xs()
                            .text_color(muted)
                            .child(format!("Fingerprint {}", grouped(&signer.fingerprint))),
                    );
            }
            if askable(&s) {
                card = card.child(fact("Revocation:", revocation_words(&s, &trust)));
            }
            let can_ask = askable(&s);
            let asking = checking[i];
            let pdf_check = pdf.clone();
            let is_trusted = s
                .signer
                .as_ref()
                .is_some_and(|sg| trust.trusts(&sg.fingerprint));
            let fingerprint = s.signer.as_ref().map(|sg| sg.fingerprint.clone());
            let mine = fingerprint.as_deref().is_some_and(|f| own(cx, f));
            // Trusted through an issuer: nothing to trust or stop trusting
            // here.
            let through_issuer = !mine && !is_trusted && s.vouched(&trust);
            let fingerprint = fingerprint.filter(|_| !mine && !through_issuer);
            let certificate = s.certificate.clone();
            let pdf_view = pdf.clone();
            let pdf_trust = pdf.clone();
            let showing = viewing == Some(i);
            card = card.child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap(px(4.))
                    .pt(px(4.))
                    .child(
                        Button::new(("pdf-sig-view", i))
                            .xsmall()
                            .outline()
                            .label(if showing {
                                "Back to Current Version"
                            } else {
                                "View Signed Version"
                            })
                            .on_click(move |_, _, cx| {
                                pdf_view.update(cx, |p, cx| {
                                    if showing {
                                        p.view_current(cx)
                                    } else {
                                        p.view_signed(i, cx)
                                    }
                                })
                            }),
                    )
                    .when(can_ask, |d| {
                        d.child(
                            Button::new(("pdf-sig-revocation", i))
                                .xsmall()
                                .ghost()
                                .label(if asking {
                                    "Checking…"
                                } else {
                                    "Check Revocation"
                                })
                                .disabled(asking)
                                .tooltip(
                                    "Ask its issuer online whether this Digital ID was revoked. \
                                     The issuer learns that someone is checking it.",
                                )
                                .on_click(move |_, _, cx| {
                                    pdf_check.update(cx, |p, cx| p.check_revocation(i, cx))
                                }),
                        )
                    })
                    .when(mine, |d| {
                        d.child(
                            div()
                                .text_xs()
                                .text_color(muted)
                                .child("One of your Digital IDs"),
                        )
                    })
                    .when(through_issuer, |d| {
                        d.child(
                            div()
                                .text_xs()
                                .text_color(muted)
                                .child("Issued by someone you trust"),
                        )
                    })
                    .when_some(fingerprint, |d, fp| {
                        d.child(
                            Button::new(("pdf-sig-trust", i))
                                .xsmall()
                                .ghost()
                                .label(if is_trusted {
                                    "Stop Trusting"
                                } else {
                                    "Trust This Identity"
                                })
                                .disabled(matches!(status, Status::Bad(_)) && !is_trusted)
                                .tooltip(if is_trusted {
                                    "Show this Digital ID as unverified again"
                                } else {
                                    "Only if you know this Digital ID is theirs: say they gave \
                                     you its fingerprint"
                                })
                                .on_click(move |_, window, cx| {
                                    let result = if is_trusted {
                                        stop_trusting(&fp, cx)
                                    } else {
                                        start_trusting(certificate.as_deref(), cx)
                                    };
                                    if let Err(e) = result {
                                        use gpui_kit::component::WindowExt as _;
                                        window.push_notification(
                                            gpui_kit::component::notification::Notification::error(
                                                e,
                                            ),
                                            cx,
                                        );
                                    }
                                    pdf_trust.update(cx, |_, cx| cx.notify());
                                }),
                        )
                    })
                    .when_some(trust_service, |d, der| {
                        let pdf = pdf.clone();
                        d.child(
                            Button::new(("pdf-sig-trust-service", i))
                                .xsmall()
                                .ghost()
                                .label("Trust This Timestamp Service")
                                .tooltip("Count the times this service gives as trusted")
                                .on_click(move |_, window, cx| {
                                    if let Err(e) = start_trusting(Some(&der), cx) {
                                        use gpui_kit::component::WindowExt as _;
                                        window.push_notification(
                                            gpui_kit::component::notification::Notification::error(
                                                e,
                                            ),
                                            cx,
                                        );
                                    }
                                    pdf.update(cx, |_, cx| cx.notify());
                                }),
                        )
                    }),
            );
            col = col.child(card);
        }
        col.into_any_element()
    }
}

/// What is known about whether a signature's Digital ID was revoked, in
/// words.
fn revocation_words(s: &Signature, trust: &mdedit_core::pdf::Trust) -> String {
    match &s.revocation {
        Revocation::NotChecked => "not checked".into(),
        Revocation::Good {
            shown,
            online: true,
            ..
        } => format!("not revoked, its issuer said at {shown}"),
        Revocation::Good { shown, .. } => {
            format!("not revoked as of {shown}, by an answer stored in the document")
        }
        Revocation::Revoked { at, .. } => {
            let problem = s.revocation.problem().unwrap_or_default();
            match s.trusted_time(trust) {
                Some(t) if t < *at => format!("{problem} That was after it was signed."),
                _ => problem,
            }
        }
        Revocation::Unknown(why) => format!("couldn't be checked. {why}"),
    }
}

/// Trust a signer's or timestamp service's certificate (DER) for its own
/// signatures: never as an issuer, whatever it says it may do. Issuers are
/// added in Settings.
fn start_trusting(certificate: Option<&[u8]>, cx: &mut App) -> Result<(), String> {
    let der = certificate.ok_or("This signature's certificate can't be read.")?;
    let store = AppState::trusted(cx).ok_or("There's nowhere to keep trusted certificates.")?;
    store.add_signer(der)?;
    AppState::trust_changed(cx);
    Ok(())
}

/// Stop trusting the certificate with this fingerprint, however it came to
/// be trusted.
fn stop_trusting(fingerprint: &str, cx: &mut App) -> Result<(), String> {
    if let Some(store) = AppState::trusted(cx) {
        store
            .remove(fingerprint)
            .map_err(|e| format!("Couldn't stop trusting it: {e}"))?;
    }
    AppState::update_prefs(cx, |p| p.trusted_ids.retain(|f| f != fingerprint));
    AppState::trust_changed(cx);
    Ok(())
}

/// A fingerprint in groups of four, so it can be read out and compared.
fn grouped(hex: &str) -> String {
    hex.as_bytes()
        .chunks(4)
        .map(|c| String::from_utf8_lossy(c).to_uppercase())
        .collect::<Vec<_>>()
        .join(" ")
}

impl PdfView {
    /// Read the signatures again (the file was saved with more in it).
    pub(super) fn refresh_signatures(&mut self, cx: &mut Context<Self>) {
        if self.signed.list.is_empty() {
            return;
        }
        let bytes = self.bytes.clone();
        let password = self.password.read(cx).value().to_string();
        cx.spawn(async move |this, cx| {
            let read = cx
                .background_executor()
                .spawn(async move {
                    let doc = mdedit_core::pdf::Document::open(bytes.clone(), &password).ok()?;
                    let list = doc.signatures(&bytes);
                    let certified = mdedit_core::pdf::certification(&list);
                    Some((bytes, list, certified))
                })
                .await;
            this.update(cx, |this, cx| {
                if let Some((of, list, certified)) = read
                    && Arc::ptr_eq(&of, &this.bytes)
                {
                    this.signed.list = list;
                    this.signed.certified = certified;
                    cx.emit(PdfEvent::Changed);
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
    }
}
