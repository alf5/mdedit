//! The Trusted Certificates section of the settings: whose signatures show
//! as verified. A person's certificate vouches for their own signatures; an
//! issuer's (a company's, say) for every Digital ID it issued.

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::{ActiveTheme as _, Disableable as _, Sizable as _};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use mdedit_core::digital_ids::TrustedCert;

use crate::state::AppState;

/// One trusted entry: a whole certificate, or (from before certificates
/// were kept) only a fingerprint.
#[derive(Clone)]
enum Entry {
    Cert(TrustedCert),
    Fingerprint(String),
}

impl Entry {
    fn fingerprint(&self) -> &str {
        match self {
            Entry::Cert(c) => c.fingerprint(),
            Entry::Fingerprint(f) => f,
        }
    }
}

pub struct TrustPanel {
    entries: Vec<Entry>,
    /// Asking before removing this one (by fingerprint).
    removing: Option<String>,
    error: Option<String>,
}

impl TrustPanel {
    pub fn new(cx: &mut Context<Self>) -> Self {
        // Trusting from a signature's details changes the list too.
        cx.observe_global::<AppState>(|this, cx| this.reload(cx))
            .detach();
        let mut panel = TrustPanel {
            entries: Vec::new(),
            removing: None,
            error: None,
        };
        panel.entries = Self::read(cx);
        panel
    }

    fn read(cx: &App) -> Vec<Entry> {
        let certs = AppState::trusted(cx).map(|s| s.list()).unwrap_or_default();
        let mut out: Vec<Entry> = certs.into_iter().map(Entry::Cert).collect();
        for fp in &AppState::prefs(cx).trusted_ids {
            if !out.iter().any(|e| e.fingerprint() == fp) {
                out.push(Entry::Fingerprint(fp.clone()));
            }
        }
        out
    }

    fn reload(&mut self, cx: &mut Context<Self>) {
        self.entries = Self::read(cx);
        cx.notify();
    }

    fn start_add(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.error = None;
        let rx = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: true,
            prompt: Some("Trust".into()),
        });
        cx.spawn_in(window, async move |this, cx| {
            let Ok(Ok(Some(paths))) = rx.await else {
                return;
            };
            this.update(cx, |this, cx| {
                for path in paths {
                    let read = std::fs::read(&path)
                        .map_err(|e| format!("Couldn't read {}: {e}", path.display()));
                    if let Err(e) = read.and_then(|data| this.add(&data, cx)) {
                        this.error = Some(e);
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Trust the certificate in a file's contents.
    fn add(&mut self, data: &[u8], cx: &mut Context<Self>) -> Result<(), String> {
        let store = AppState::trusted(cx).ok_or("There's nowhere to keep trusted certificates.")?;
        store.add(data)?;
        AppState::trust_changed(cx);
        self.reload(cx);
        Ok(())
    }

    fn remove(&mut self, fingerprint: String, cx: &mut Context<Self>) {
        self.removing = None;
        if let Some(store) = AppState::trusted(cx)
            && let Err(e) = store.remove(&fingerprint)
        {
            self.error = Some(format!("Couldn't stop trusting it: {e}"));
        }
        AppState::update_prefs(cx, |p| p.trusted_ids.retain(|f| *f != fingerprint));
        AppState::trust_changed(cx);
        self.reload(cx);
    }

    #[cfg(test)]
    pub fn names(&self) -> Vec<String> {
        self.entries
            .iter()
            .map(|e| match e {
                Entry::Cert(c) => c.signer.name.clone(),
                Entry::Fingerprint(f) => f.clone(),
            })
            .collect()
    }

    #[cfg(test)]
    pub fn add_now(&mut self, data: &[u8], cx: &mut Context<Self>) -> Result<(), String> {
        self.add(data, cx)
    }

    #[cfg(test)]
    pub fn remove_now(&mut self, fingerprint: &str, cx: &mut Context<Self>) {
        self.remove(fingerprint.to_string(), cx)
    }
}

/// A fingerprint shortened for a list: its first groups.
fn short(fp: &str) -> String {
    fp.as_bytes()
        .chunks(4)
        .take(4)
        .map(|c| String::from_utf8_lossy(c).to_uppercase())
        .collect::<Vec<_>>()
        .join(" ")
        + " …"
}

impl Render for TrustPanel {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let (muted, border, danger) = (theme.muted_foreground, theme.border, theme.danger);
        let mut list = div().flex().flex_col().gap(px(8.));
        if self.entries.is_empty() {
            list = list.child(div().text_sm().text_color(muted).child(
                "None yet. Trust someone from their signature's details, or add a certificate \
                 they gave you.",
            ));
        }
        for (i, entry) in self.entries.iter().enumerate() {
            let fp = entry.fingerprint().to_string();
            let (name, facts) = match entry {
                Entry::Cert(c) => {
                    let s = &c.signer;
                    let what = if c.issuer {
                        "Issuer: vouches for the Digital IDs it issued".to_string()
                    } else if s.self_made {
                        "Made by its owner".to_string()
                    } else {
                        format!("Issued by {}", s.issuer)
                    };
                    let mut facts = vec![what, format!("valid until {}", s.valid_to)];
                    if let Some(e) = &s.email {
                        facts.insert(0, e.clone());
                    }
                    facts.push(short(&fp));
                    (s.name.clone(), facts.join(" · "))
                }
                Entry::Fingerprint(_) => (
                    "A Digital ID trusted from a signature".to_string(),
                    format!("Only its fingerprint was kept · {}", short(&fp)),
                ),
            };
            let asking = self.removing.as_deref() == Some(fp.as_str());
            let (fp_ask, fp_yes) = (fp.clone(), fp.clone());
            list = list.child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(10.))
                    .p(px(10.))
                    .rounded(px(8.))
                    .border_1()
                    .border_color(border)
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .gap(px(2.))
                            .child(div().font_weight(FontWeight::MEDIUM).child(name))
                            .child(div().text_xs().text_color(muted).child(facts)),
                    )
                    .when(!asking, |d| {
                        d.child(
                            Button::new(("trust-remove", i))
                                .xsmall()
                                .ghost()
                                .label("Stop Trusting…")
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.removing = Some(fp_ask.clone());
                                    cx.notify();
                                })),
                        )
                    })
                    .when(asking, |d| {
                        d.child(div().text_sm().child("Show its signatures as unverified?"))
                            .child(
                                Button::new(("trust-remove-no", i))
                                    .xsmall()
                                    .ghost()
                                    .label("Keep")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.removing = None;
                                        cx.notify();
                                    })),
                            )
                            .child(
                                Button::new(("trust-remove-yes", i))
                                    .xsmall()
                                    .danger()
                                    .label("Stop Trusting")
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.remove(fp_yes.clone(), cx)
                                    })),
                            )
                    }),
            );
        }
        div()
            .flex()
            .flex_col()
            .gap(px(12.))
            .child(list)
            .child(
                div().flex().child(
                    Button::new("trust-add")
                        .small()
                        .outline()
                        .label("Add Certificate…")
                        .tooltip("A .cer, .crt or .pem file: a person's, or an issuer's")
                        .on_click(cx.listener(|this, _, window, cx| this.start_add(window, cx))),
                ),
            )
            .when_some(self.error.clone(), |d, e| {
                d.child(div().text_sm().text_color(danger).child(e))
            })
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(2.))
                    .pt(px(4.))
                    .child(
                        Checkbox::new("trust-check-revocation")
                            .label("Check for revoked Digital IDs when opening a signed PDF")
                            .checked(AppState::prefs(cx).check_revocation)
                            .on_click(cx.listener(|_, on: &bool, _, cx| {
                                let on = *on;
                                AppState::update_prefs(cx, |p| p.check_revocation = on);
                                cx.notify();
                            })),
                    )
                    .child(div().pl(px(24.)).text_xs().text_color(muted).child(
                        "Asks each signer's issuer online, which tells the issuer that \
                         someone is checking that Digital ID. Without this, use Check \
                         Revocation in a signature's details.",
                    )),
            )
            .child(eu_section(cx))
    }
}

/// The EU trusted lists: a switch, what's kept, and what went wrong.
fn eu_section(cx: &mut Context<TrustPanel>) -> impl IntoElement {
    let theme = cx.theme();
    let (muted, danger) = (theme.muted_foreground, theme.danger);
    let on = AppState::prefs(cx).eu_lists;
    let works = crate::net::https_works();
    let state = cx.global::<AppState>();
    let status = crate::eu_lists::summary(&state.eu, crate::eu_lists::now());
    let busy = state.eu.busy;
    let problems = state.eu.problems.clone();
    let explain = if works {
        "Signatures made with a qualified certificate from a provider the EU's \
         trusted lists name show as verified, and so do timestamps from \
         qualified timestamp services. mdedit fetches the lists (a few \
         megabytes in all) from the European Commission and each country \
         every week."
            .to_string()
    } else {
        format!("Not available: {}.", crate::net::NO_HTTPS)
    };
    div()
        .flex()
        .flex_col()
        .gap(px(2.))
        .pt(px(4.))
        .child(
            Checkbox::new("trust-eu-lists")
                .label("Trust qualified signatures on the EU trusted lists")
                .checked(on && works)
                .disabled(!works)
                .on_click(cx.listener(|_, on: &bool, _, cx| {
                    let on = *on;
                    AppState::update_prefs(cx, |p| p.eu_lists = on);
                    if on {
                        crate::eu_lists::start(false, cx);
                    } else {
                        AppState::trust_changed(cx);
                        cx.refresh_windows();
                    }
                    cx.notify();
                })),
        )
        .child(div().pl(px(24.)).text_xs().text_color(muted).child(explain))
        .when(on && works, |d| {
            d.child(
                div()
                    .pl(px(24.))
                    .pt(px(4.))
                    .flex()
                    .items_center()
                    .gap(px(10.))
                    .when_some(status, |d, s| d.child(div().text_sm().child(s)))
                    .child(
                        Button::new("trust-eu-update")
                            .xsmall()
                            .outline()
                            .label("Update Now")
                            .disabled(busy)
                            .on_click(cx.listener(|_, _, _, cx| {
                                crate::eu_lists::start(true, cx);
                                cx.notify();
                            })),
                    ),
            )
            .children(
                problems
                    .into_iter()
                    .map(move |p| div().pl(px(24.)).text_xs().text_color(danger).child(p)),
            )
        })
}

#[cfg(test)]
mod tests {
    use gpui_kit::{TestAppContext, VisualTestContext};
    use mdedit_core::pdf::{DigitalId, KeyKind};

    use super::TrustPanel;
    use crate::state::AppState;

    #[gpui_kit::test]
    fn certificates_are_trusted_listed_and_dropped(cx: &mut TestAppContext) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            AppState::init_ephemeral(cx);
        });
        let dir = std::env::temp_dir().join(format!("mdedit-test-trust-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        cx.update(|cx| AppState::set_ids_dir(cx, dir.clone()));
        // One trusted the old way, by fingerprint alone.
        cx.update(|cx| AppState::update_prefs(cx, |p| p.trusted_ids.push("ab".repeat(32))));
        let (panel, cx) = cx.add_window_view(|_, cx| TrustPanel::new(cx));
        let cx: &mut VisualTestContext = cx;
        assert_eq!(panel.read_with(cx, |p, _| p.names()), ["ab".repeat(32)]);

        let id = DigitalId::create("Casey Colleague", None, KeyKind::P256).unwrap();
        let fp = id.signer.fingerprint.clone();
        assert!(!cx.update(|_, cx| AppState::is_trusted(cx, &fp)));
        panel
            .update(cx, |p, cx| p.add_now(&id.certificate_der(), cx))
            .unwrap();
        assert_eq!(
            panel.read_with(cx, |p, _| p.names()),
            ["Casey Colleague".to_string(), "ab".repeat(32)]
        );
        assert!(cx.update(|_, cx| AppState::is_trusted(cx, &fp)));
        assert!(panel.update(cx, |p, cx| p.add_now(b"junk", cx)).is_err());

        panel.update(cx, |p, cx| p.remove_now(&fp, cx));
        panel.update(cx, |p, cx| p.remove_now(&"ab".repeat(32), cx));
        assert!(panel.read_with(cx, |p, _| p.names()).is_empty());
        assert!(!cx.update(|_, cx| AppState::is_trusted(cx, &fp)));
        assert!(cx.update(|_, cx| AppState::prefs(cx).trusted_ids.is_empty()));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
