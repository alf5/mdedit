//! The Digital IDs section of the settings: the person's IDs for signing
//! PDFs, making a personal one, adding one from a `.p12`/`.pfx` file, and
//! giving others the certificate so they can trust it.

use std::path::PathBuf;

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::notification::Notification;
use gpui_kit::component::{ActiveTheme as _, Disableable as _, Sizable as _, WindowExt as _};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use mdedit_core::digital_ids::{MIN_PASSWORD, StoredId};
use mdedit_core::pdf::KeyKind;

use crate::state::AppState;

struct Create {
    name: Entity<InputState>,
    email: Entity<InputState>,
    password: Entity<InputState>,
    again: Entity<InputState>,
    busy: bool,
}

struct Import {
    file: PathBuf,
    bytes: Vec<u8>,
    password: Entity<InputState>,
}

pub struct IdsPanel {
    ids: Vec<StoredId>,
    create: Option<Create>,
    import: Option<Import>,
    /// Asking before removing this one (by fingerprint).
    removing: Option<String>,
    error: Option<String>,
    /// The timestamp service's address (made when first drawn).
    server: Option<(Entity<InputState>, Subscription)>,
    server_error: Option<String>,
}

impl IdsPanel {
    pub fn new(cx: &mut Context<Self>) -> Self {
        IdsPanel {
            ids: AppState::ids(cx).map(|s| s.list()).unwrap_or_default(),
            create: None,
            import: None,
            removing: None,
            error: None,
            server: None,
            server_error: None,
        }
    }

    fn reload(&mut self, cx: &mut Context<Self>) {
        self.ids = AppState::ids(cx).map(|s| s.list()).unwrap_or_default();
        // One's own IDs are trusted.
        AppState::trust_changed(cx);
        cx.notify();
    }

    /// The timestamp service field, made the first time it's drawn.
    fn server_input(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Entity<InputState> {
        if let Some((input, _)) = &self.server {
            return input.clone();
        }
        let input = Self::input(window, cx, "http://timestamp.digicert.com", false);
        if let Some(url) = AppState::prefs(cx).timestamp_server.clone() {
            input.update(cx, |i, cx| i.set_value(url, window, cx));
        }
        let sub = cx.subscribe(&input, |this, input, ev: &InputEvent, cx| {
            if let InputEvent::Change = ev {
                let url = input.read(cx).value().trim().to_string();
                this.set_server(&url, cx);
            }
        });
        self.server = Some((input.clone(), sub));
        input
    }

    /// Keep the timestamp service's address, if it is one (empty: none).
    fn set_server(&mut self, url: &str, cx: &mut Context<Self>) {
        let problem = (!url.is_empty())
            .then(|| crate::timestamp::url_problem(url))
            .flatten();
        if let Some(problem) = problem {
            self.server_error = Some(problem.into());
        } else {
            self.server_error = None;
            let url = (!url.is_empty()).then(|| url.to_string());
            AppState::update_prefs(cx, |p| p.timestamp_server = url);
        }
        cx.notify();
    }

    fn input(
        window: &mut Window,
        cx: &mut Context<Self>,
        hint: &str,
        masked: bool,
    ) -> Entity<InputState> {
        let hint = hint.to_string();
        cx.new(|cx| InputState::new(window, cx).placeholder(hint).masked(masked))
    }

    pub fn start_create(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.import = None;
        self.error = None;
        let name = Self::input(window, cx, "Your name, as signatures will show it", false);
        name.update(cx, |n, cx| n.focus(window, cx));
        self.create = Some(Create {
            name,
            email: Self::input(window, cx, "Optional", false),
            password: Self::input(
                window,
                cx,
                &format!("At least {MIN_PASSWORD} characters"),
                true,
            ),
            again: Self::input(window, cx, "The same again", true),
            busy: false,
        });
        cx.notify();
    }

    fn finish_create(&mut self, cx: &mut Context<Self>) {
        let Some(c) = &mut self.create else {
            return;
        };
        let name = c.name.read(cx).value().trim().to_string();
        let email = c.email.read(cx).value().trim().to_string();
        let password = c.password.read(cx).value().to_string();
        if name.is_empty() {
            self.error = Some("Enter the name signatures should show.".into());
        } else if password.chars().count() < MIN_PASSWORD {
            self.error = Some(format!(
                "Choose a password of at least {MIN_PASSWORD} characters."
            ));
        } else if password != c.again.read(cx).value().as_ref() {
            self.error = Some("The two passwords aren't the same.".into());
        } else if let Some(store) = AppState::ids(cx) {
            self.error = None;
            c.busy = true;
            // Making an RSA key takes a moment.
            let task = cx.background_spawn(async move {
                let email = (!email.is_empty()).then_some(email);
                store.create(&name, email.as_deref(), &password, KeyKind::Rsa)
            });
            cx.spawn(async move |this, cx| {
                let made = task.await;
                this.update(cx, |this, cx| {
                    match made {
                        Ok(id) => {
                            this.create = None;
                            if AppState::prefs(cx).default_id.is_none() {
                                let fp = id.fingerprint().to_string();
                                AppState::update_prefs(cx, |p| p.default_id = Some(fp));
                            }
                        }
                        Err(e) => {
                            this.error = Some(e.to_string());
                            if let Some(c) = &mut this.create {
                                c.busy = false;
                            }
                        }
                    }
                    this.reload(cx);
                })
                .ok();
            })
            .detach();
        } else {
            self.error = Some("There's nowhere to keep Digital IDs on this computer.".into());
        }
        cx.notify();
    }

    pub fn start_import(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.create = None;
        self.error = None;
        let rx = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some("Add Digital ID".into()),
        });
        cx.spawn_in(window, async move |this, cx| {
            let Ok(Ok(Some(paths))) = rx.await else {
                return;
            };
            let Some(file) = paths.into_iter().next() else {
                return;
            };
            this.update_in(cx, |this, window, cx| {
                match std::fs::read(&file) {
                    Ok(bytes) => {
                        let password = Self::input(window, cx, "The file's password", true);
                        password.update(cx, |p, cx| p.focus(window, cx));
                        this.import = Some(Import {
                            file,
                            bytes,
                            password,
                        });
                    }
                    Err(e) => this.error = Some(format!("Couldn't read {}: {e}", file.display())),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn finish_import(&mut self, cx: &mut Context<Self>) {
        let Some(i) = &self.import else {
            return;
        };
        let Some(store) = AppState::ids(cx) else {
            return;
        };
        let password = i.password.read(cx).value().to_string();
        match store.import(&i.bytes, &password) {
            Ok(id) => {
                self.import = None;
                self.error = None;
                if AppState::prefs(cx).default_id.is_none() {
                    let fp = id.fingerprint().to_string();
                    AppState::update_prefs(cx, |p| p.default_id = Some(fp));
                }
                self.reload(cx);
            }
            Err(e) => {
                self.error = Some(e.to_string());
                cx.notify();
            }
        }
    }

    fn export(&mut self, id: &StoredId, window: &mut Window, cx: &mut Context<Self>) {
        let dir = dirs::document_dir()
            .or_else(dirs::home_dir)
            .unwrap_or_else(|| PathBuf::from("."));
        let name = format!("{}.cer", id.signer.name.replace(['/', '\\'], "-"));
        let rx = cx.prompt_for_new_path(&dir, Some(&name));
        let der = id.certificate.clone();
        cx.spawn_in(window, async move |_, cx| {
            let Ok(Ok(Some(path))) = rx.await else {
                return;
            };
            let result = std::fs::write(&path, &der);
            cx.update(|window, cx| match result {
                Ok(()) => window.push_notification(
                    Notification::success(format!(
                        "Saved {}. Others can open it to trust your signatures.",
                        path.display()
                    )),
                    cx,
                ),
                Err(e) => window.push_notification(
                    Notification::error(format!("Couldn't save {}: {e}", path.display())),
                    cx,
                ),
            })
            .ok();
        })
        .detach();
    }

    fn remove(&mut self, fingerprint: String, cx: &mut Context<Self>) {
        self.removing = None;
        if let Some(store) = AppState::ids(cx)
            && let Err(e) = store.remove(&fingerprint)
        {
            self.error = Some(format!("Couldn't remove it: {e}"));
        }
        cx.global_mut::<AppState>().unlocked.remove(&fingerprint);
        if AppState::prefs(cx).default_id.as_deref() == Some(&fingerprint) {
            AppState::update_prefs(cx, |p| p.default_id = None);
        }
        self.reload(cx);
    }

    #[cfg(test)]
    pub fn ids(&self) -> &[StoredId] {
        &self.ids
    }

    /// Fill in the Create form and send it.
    #[cfg(test)]
    pub fn create_with(
        &mut self,
        name: &str,
        password: &str,
        again: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.start_create(window, cx);
        let c = self.create.as_ref().unwrap();
        for (input, text) in [(&c.name, name), (&c.password, password), (&c.again, again)] {
            let text = text.to_string();
            input.update(cx, |i, cx| i.set_value(text, window, cx));
        }
        self.finish_create(cx);
    }

    #[cfg(test)]
    pub fn server_error(&self) -> Option<&str> {
        self.server_error.as_deref()
    }

    #[cfg(test)]
    pub fn type_server(&mut self, url: &str, cx: &mut Context<Self>) {
        self.set_server(url, cx)
    }

    #[cfg(test)]
    pub fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    #[cfg(test)]
    pub fn remove_now(&mut self, fingerprint: &str, cx: &mut Context<Self>) {
        self.remove(fingerprint.to_string(), cx)
    }
}

impl Render for IdsPanel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let server = self.server_input(window, cx);
        let theme = cx.theme();
        let (muted, border, danger) = (theme.muted_foreground, theme.border, theme.danger);
        let default = AppState::prefs(cx).default_id.clone();
        let field = |label: &'static str, input: &Entity<InputState>| {
            div()
                .flex()
                .items_center()
                .gap(px(10.))
                .child(div().w(px(110.)).flex_none().text_sm().child(label))
                .child(div().flex_1().child(Input::new(input).small()))
        };
        let mut list = div().flex().flex_col().gap(px(8.));
        if self.ids.is_empty() {
            list = list.child(
                div()
                    .text_sm()
                    .text_color(muted)
                    .child("No Digital IDs yet. Make a personal one, or add one you were given."),
            );
        }
        // With one, there's nothing to choose between.
        let several = self.ids.len() > 1;
        for (i, id) in self.ids.iter().enumerate() {
            let s = &id.signer;
            let fp = id.fingerprint().to_string();
            let is_default = default.as_deref() == Some(fp.as_str());
            let who = if s.self_made {
                "Personal".to_string()
            } else {
                format!("Issued by {}", s.issuer)
            };
            let mut facts = vec![who, format!("valid until {}", s.valid_to)];
            if let Some(e) = &s.email {
                facts.insert(0, e.clone());
            }
            let asking = self.removing.as_deref() == Some(fp.as_str());
            let (fp_default, fp_remove, fp_confirm) = (fp.clone(), fp.clone(), fp.clone());
            let export_id = id.clone();
            let row = div()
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
                        .child(
                            div()
                                .flex()
                                .gap(px(6.))
                                .child(div().font_weight(FontWeight::MEDIUM).child(s.name.clone()))
                                .when(is_default && several, |d| {
                                    d.child(div().text_xs().text_color(muted).child("· default"))
                                }),
                        )
                        .child(div().text_xs().text_color(muted).child(facts.join(" · "))),
                )
                .when(!asking, |d| {
                    d.when(!is_default && several, |d| {
                        d.child(
                            Button::new(("id-default", i))
                                .xsmall()
                                .ghost()
                                .label("Make Default")
                                .on_click(cx.listener(move |_, _, _, cx| {
                                    let fp = fp_default.clone();
                                    AppState::update_prefs(cx, |p| p.default_id = Some(fp));
                                    cx.notify();
                                })),
                        )
                    })
                    .child(
                        Button::new(("id-export", i))
                            .xsmall()
                            .ghost()
                            .label("Export Certificate…")
                            .tooltip("Save the certificate (not the key) for others to trust")
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.export(&export_id, window, cx)
                            })),
                    )
                    .child(
                        Button::new(("id-remove", i))
                            .xsmall()
                            .ghost()
                            .label("Remove…")
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.removing = Some(fp_remove.clone());
                                cx.notify();
                            })),
                    )
                })
                .when(asking, |d| {
                    d.child(
                        div()
                            .text_sm()
                            .child("Remove it? Its signatures stay valid."),
                    )
                    .child(
                        Button::new(("id-remove-no", i))
                            .xsmall()
                            .ghost()
                            .label("Keep")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.removing = None;
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new(("id-remove-yes", i))
                            .xsmall()
                            .danger()
                            .label("Remove")
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.remove(fp_confirm.clone(), cx)
                            })),
                    )
                });
            list = list.child(row);
        }
        let busy = self.create.as_ref().is_some_and(|c| c.busy);
        let mut out = div().flex().flex_col().gap(px(12.)).child(list);
        if let Some(c) = &self.create {
            out = out.child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(8.))
                    .p(px(12.))
                    .rounded(px(8.))
                    .border_1()
                    .border_color(border)
                    .child(div().font_weight(FontWeight::MEDIUM).child("New personal Digital ID"))
                    .child(field("Name", &c.name))
                    .child(field("Email", &c.email))
                    .child(field("Password", &c.password))
                    .child(field("Password again", &c.again))
                    .child(div().text_xs().text_color(muted).child(
                        "Others see signatures made with it as \u{201c}identity not verified\u{201d} \
                         until they choose to trust it: give them its certificate. Keep the \
                         password safe: it can't be recovered.",
                    ))
                    .child(
                        div()
                            .flex()
                            .justify_end()
                            .gap(px(6.))
                            .child(
                                Button::new("id-create-cancel")
                                    .small()
                                    .ghost()
                                    .label("Cancel")
                                    .disabled(busy)
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.create = None;
                                        this.error = None;
                                        cx.notify();
                                    })),
                            )
                            .child(
                                Button::new("id-create-ok")
                                    .small()
                                    .primary()
                                    .label(if busy { "Making…" } else { "Create" })
                                    .disabled(busy)
                                    .on_click(cx.listener(|this, _, _, cx| this.finish_create(cx))),
                            ),
                    ),
            );
        } else if let Some(i) = &self.import {
            let name = i
                .file
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            out = out.child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(8.))
                    .p(px(12.))
                    .rounded(px(8.))
                    .border_1()
                    .border_color(border)
                    .child(
                        div()
                            .font_weight(FontWeight::MEDIUM)
                            .child(format!("Add {name}")),
                    )
                    .child(field("Password", &i.password))
                    .child(div().text_xs().text_color(muted).child(
                        "A copy is kept in mdedit's settings, still locked with this password, \
                         which isn't stored.",
                    ))
                    .child(
                        div()
                            .flex()
                            .justify_end()
                            .gap(px(6.))
                            .child(
                                Button::new("id-import-cancel")
                                    .small()
                                    .ghost()
                                    .label("Cancel")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.import = None;
                                        this.error = None;
                                        cx.notify();
                                    })),
                            )
                            .child(
                                Button::new("id-import-ok")
                                    .small()
                                    .primary()
                                    .label("Add")
                                    .on_click(cx.listener(|this, _, _, cx| this.finish_import(cx))),
                            ),
                    ),
            );
        } else {
            out = out.child(
                div()
                    .flex()
                    .gap(px(6.))
                    .child(
                        Button::new("id-create")
                            .small()
                            .outline()
                            .label("Create Personal Digital ID…")
                            .on_click(
                                cx.listener(|this, _, window, cx| this.start_create(window, cx)),
                            ),
                    )
                    .child(
                        Button::new("id-import")
                            .small()
                            .outline()
                            .label("Add from File…")
                            .tooltip("A .p12 or .pfx file, as certificate providers give them")
                            .on_click(
                                cx.listener(|this, _, window, cx| this.start_import(window, cx)),
                            ),
                    ),
            );
        }
        out.when_some(self.error.clone(), |d, e| {
            d.child(div().text_sm().text_color(danger).child(e))
        })
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(4.))
                .pt(px(8.))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(10.))
                        .child(
                            div()
                                .w(px(140.))
                                .flex_none()
                                .text_sm()
                                .child("Timestamp service"),
                        )
                        .child(div().flex_1().child(Input::new(&server).small())),
                )
                .child(div().pl(px(150.)).text_xs().text_color(muted).child(
                    "For trusted time on your signatures, which keeps them good after your \
                         Digital ID expires. Signing then asks this service for the time, sending \
                         only a fingerprint of the signature. Leave it empty to sign without.",
                ))
                .when_some(self.server_error.clone(), |d, e| {
                    d.child(div().pl(px(150.)).text_sm().text_color(danger).child(e))
                }),
        )
    }
}

#[cfg(test)]
mod tests {
    use gpui_kit::{TestAppContext, VisualTestContext};

    use super::IdsPanel;
    use crate::state::AppState;

    #[gpui_kit::test]
    fn a_personal_id_is_made_listed_made_default_and_removed(cx: &mut TestAppContext) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            AppState::init_ephemeral(cx);
        });
        let dir = std::env::temp_dir().join(format!("mdedit-test-panel-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        cx.update(|cx| AppState::set_ids_dir(cx, dir.clone()));
        let (panel, cx) = cx.add_window_view(|_, cx| IdsPanel::new(cx));
        let cx: &mut VisualTestContext = cx;
        assert!(panel.read_with(cx, |p, _| p.ids().is_empty()));

        // Passwords that don't match aren't taken.
        panel.update_in(cx, |p, window, cx| {
            p.create_with("Pat Person", "long enough", "long enougj", window, cx)
        });
        assert_eq!(
            panel
                .read_with(cx, |p, _| p.error().map(str::to_string))
                .as_deref(),
            Some("The two passwords aren't the same.")
        );
        panel.update_in(cx, |p, window, cx| {
            p.create_with("Pat Person", "long enough", "long enough", window, cx)
        });
        cx.run_until_parked();
        let ids = panel.read_with(cx, |p, _| p.ids().to_vec());
        assert_eq!(ids.len(), 1);
        assert_eq!(ids[0].signer.name, "Pat Person");
        let fp = ids[0].fingerprint().to_string();
        // The first is the default, and counts as trusted.
        assert_eq!(
            cx.update(|_, cx| AppState::prefs(cx).default_id.clone()),
            Some(fp.clone())
        );
        assert!(cx.update(|_, cx| AppState::is_trusted(cx, &fp)));
        assert!(cx.update(|_, cx| {
            AppState::ids(cx)
                .unwrap()
                .unlock(&fp, "long enough")
                .is_ok()
        }));

        // The timestamp service: an address, or nothing.
        panel.update(cx, |p, cx| p.type_server("timestamp.digicert.com", cx));
        assert!(panel.read_with(cx, |p, _| p.server_error().is_some()));
        panel.update(cx, |p, cx| {
            p.type_server("https://timestamp.digicert.com", cx)
        });
        assert!(panel.read_with(cx, |p, _| {
            p.server_error().is_some_and(|e| e.contains("try http://"))
        }));
        assert_eq!(
            cx.update(|_, cx| AppState::prefs(cx).timestamp_server.clone()),
            None
        );
        panel.update(cx, |p, cx| {
            p.type_server("http://timestamp.digicert.com", cx)
        });
        assert!(panel.read_with(cx, |p, _| p.server_error().is_none()));
        assert_eq!(
            cx.update(|_, cx| AppState::prefs(cx).timestamp_server.clone())
                .as_deref(),
            Some("http://timestamp.digicert.com")
        );
        panel.update(cx, |p, cx| p.type_server("", cx));
        assert_eq!(
            cx.update(|_, cx| AppState::prefs(cx).timestamp_server.clone()),
            None
        );

        panel.update(cx, |p, cx| p.remove_now(&fp, cx));
        assert!(panel.read_with(cx, |p, _| p.ids().is_empty()));
        assert_eq!(
            cx.update(|_, cx| AppState::prefs(cx).default_id.clone()),
            None
        );
        assert!(!cx.update(|_, cx| AppState::is_trusted(cx, &fp)));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
