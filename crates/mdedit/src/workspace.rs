//! The window: title bar with tabs, the file sidebar, side-by-side panes of
//! tabs, and the status bar. It owns every open document and the flows
//! around them: open, save, close, quit.
//!
//! Tabs are drawn here rather than by gpui-kit's Dock, which can't ask
//! before closing a modified tab, can't close its last tab, and has no tab
//! context menu. With one pane its tabs sit in the title bar; split, each
//! pane gets its own strip.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::dialog::DialogFooter;
use gpui_kit::component::menu::{ContextMenuExt as _, DropdownMenu as _, PopupMenu};
use gpui_kit::component::notification::Notification;
use gpui_kit::component::{
    ActiveTheme, Icon, IconName, Sizable as _, TitleBar, WindowExt as _, h_resizable,
    resizable_panel,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use mdedit_core::prefs::{Mode, Prefs, recent_parts};
use mdedit_core::{os, project, themes};

use crate::actions::*;
use crate::doc::{DiskChoice, DocEvent, DocView};
use crate::files::{FilesEvent, FilesPanel};
use crate::pdf_view::{PdfView, SignatureList};
use crate::state::AppState;
use crate::theme;
use crate::viewer::{Picture, Viewer, ViewerEvent};
use mdedit_core::watch::{self, Watch};

/// The sidebar is dragged no narrower than this, and leaves the panes at
/// least `PANES_MIN`.
const SIDEBAR_MIN: f32 = 160.;
const PANES_MIN: f32 = 320.;
const MAX_PANES: usize = 4;

#[derive(Default)]
struct Pane {
    tabs: Vec<Entity<DocView>>,
    active: usize,
}

impl Pane {
    fn active_doc(&self) -> Option<&Entity<DocView>> {
        self.tabs.get(self.active)
    }
}

#[derive(Clone, Copy, PartialEq)]
enum SidebarTab {
    Files,
    Outline,
    Backlinks,
    /// A signed PDF's signatures; Backlinks' place while one is active.
    Signatures,
}

/// The sidebar's edge, being dragged. Nothing is drawn under the pointer.
struct SidebarResize;

impl Render for SidebarResize {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        Empty
    }
}

/// A question about unsaved changes that is waiting for its answer.
enum Pending {
    Close(Entity<DocView>),
    /// One of several tabs being closed together; the rest are in
    /// `Workspace::closing`.
    CloseAll(Entity<DocView>),
    Quit(Entity<DocView>),
}

#[derive(Clone, Copy)]
enum Answer {
    Save,
    Discard,
    Cancel,
}

/// What to do once a save has landed.
#[derive(Clone, Copy, PartialEq)]
enum Then {
    Nothing,
    Close,
    ContinueClosing,
    ContinueQuit,
}

/// A tab being dragged.
#[derive(Clone)]
struct DraggedTab {
    doc: Entity<DocView>,
    name: SharedString,
}

impl Render for DraggedTab {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        div()
            .px(px(12.))
            .py(px(5.))
            .rounded(px(6.))
            .bg(theme.popover)
            .border_1()
            .border_color(theme.border)
            .shadow_md()
            .text_sm()
            .child(self.name.clone())
    }
}

pub struct Workspace {
    focus: FocusHandle,
    panes: Vec<Pane>,
    active: usize,
    files: Entity<FilesPanel>,
    sidebar_open: bool,
    sidebar_tab: SidebarTab,
    /// The Signatures tab's list, for the PDF it was made for.
    signature_list: Option<(WeakEntity<PdfView>, Entity<SignatureList>)>,
    /// As last set by dragging its edge; drawn narrower if the window is.
    sidebar_width: f32,
    /// Its edge is being dragged, so the width is saved when it is let go.
    sidebar_resizing: bool,
    /// A file being opened at a line (a backlink followed): where to put
    /// the caret once its tab is up.
    reveal_pending: Option<(PathBuf, usize)>,
    pending: Option<Pending>,
    /// Modified tabs the user chose not to save during this quit.
    quit_discarded: HashSet<EntityId>,
    /// Modified tabs still to be asked about while closing several at once.
    closing: Vec<Entity<DocView>>,
    /// Notices files changed on disk underneath their tabs.
    watch: Watch,
    /// The picture viewer, while open, and what had focus before it.
    viewer: Option<(Entity<Viewer>, Option<FocusHandle>, Subscription)>,
    _subs: Vec<Subscription>,
    _tasks: Vec<Task<()>>,
}

impl Workspace {
    pub fn new(
        paths: Vec<PathBuf>,
        incoming: async_channel::Receiver<Vec<PathBuf>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let files = cx.new(FilesPanel::new);
        let mut subs =
            vec![
                cx.subscribe_in(&files, window, |this, _, ev: &FilesEvent, window, cx| {
                    let FilesEvent::Open(path) = ev;
                    this.open_paths(vec![path.clone()], window, cx);
                }),
            ];
        subs.push(cx.observe_window_appearance(window, |this, window, cx| {
            let id = AppState::prefs(cx).theme().to_string();
            if id.is_empty() {
                theme::apply("", window, cx);
                this.restyle(cx);
            }
        }));

        // Files handed over by later launches (see `single`).
        let ipc = cx.spawn_in(window, async move |this, cx| {
            while let Ok(paths) = incoming.recv().await {
                let alive = this.update_in(cx, |this, window, cx| {
                    window.activate_window();
                    this.open_paths(paths, window, cx);
                });
                if alive.is_err() {
                    break;
                }
            }
        });

        // Files changed underneath their tabs, reported from the watcher's
        // thread.
        let (changed_tx, changed_rx) = async_channel::unbounded::<PathBuf>();
        let report = move |p| {
            let _ = changed_tx.send_blocking(p);
        };
        // Tests check by hand: a watcher thread would race them.
        let watch = if cfg!(test) {
            Watch::passive(report)
        } else {
            Watch::new(report)
        };
        let changes = cx.spawn_in(window, async move |this, cx| {
            while let Ok(path) = changed_rx.recv().await {
                if this
                    .update_in(cx, |this, window, cx| this.disk_changed(&path, window, cx))
                    .is_err()
                {
                    break;
                }
            }
        });
        // Back in the window: look again, for filesystems that don't report
        // changes (network mounts).
        subs.push(cx.observe_window_activation(window, |this, window, cx| {
            if window.is_window_active() {
                this.files.update(cx, |f, cx| f.refresh(cx));
                let watch = this.watch.clone();
                cx.background_spawn(async move { watch.check_all() })
                    .detach();
            }
        }));

        let ws = cx.entity().downgrade();
        window.on_window_should_close(cx, move |window, cx| {
            ws.update(cx, |ws, cx| ws.request_quit(window, cx))
                .unwrap_or(true)
        });

        let (sidebar_open, sidebar_width) = {
            let p = AppState::prefs(cx);
            (p.sidebar_open, p.sidebar_width.max(SIDEBAR_MIN))
        };
        let mut this = Workspace {
            focus: cx.focus_handle(),
            panes: vec![Pane::default()],
            active: 0,
            files,
            sidebar_open,
            // With no folder open, Files has nothing to show; the outline
            // does.
            sidebar_tab: SidebarTab::Outline,
            signature_list: None,
            sidebar_width,
            sidebar_resizing: false,
            reveal_pending: None,
            pending: None,
            quit_discarded: HashSet::new(),
            closing: Vec::new(),
            watch,
            viewer: None,
            _subs: subs,
            _tasks: vec![ipc, changes],
        };
        window.focus(&this.focus, cx);
        if !paths.is_empty() {
            this.open_paths(paths, window, cx);
        }
        this
    }

    // ---------- documents ----------

    fn docs(&self) -> impl Iterator<Item = &Entity<DocView>> {
        self.panes.iter().flat_map(|p| p.tabs.iter())
    }

    fn active_doc(&self) -> Option<&Entity<DocView>> {
        self.panes.get(self.active)?.active_doc()
    }

    fn locate(&self, doc: &Entity<DocView>) -> Option<(usize, usize)> {
        self.panes.iter().enumerate().find_map(|(p, pane)| {
            pane.tabs
                .iter()
                .position(|d| d.entity_id() == doc.entity_id())
                .map(|t| (p, t))
        })
    }

    fn find_path(&self, path: &Path, cx: &App) -> Option<Entity<DocView>> {
        self.docs()
            .find(|d| d.read(cx).path.as_deref() == Some(path))
            .cloned()
    }

    fn activate_doc(&mut self, doc: &Entity<DocView>, window: &mut Window, cx: &mut Context<Self>) {
        if let Some((p, t)) = self.locate(doc) {
            self.active = p;
            self.panes[p].active = t;
            doc.focus_handle(cx).focus(window, cx);
            self.sync_files(cx);
            self.reveal_if_pending(doc, window, cx);
            cx.notify();
        }
    }

    /// Open `path` with the caret at the start of `line` (from 0).
    fn open_at(&mut self, path: PathBuf, line: usize, window: &mut Window, cx: &mut Context<Self>) {
        self.reveal_pending = Some((project::canonical(&path), line));
        self.open_paths(vec![path], window, cx);
    }

    fn reveal_if_pending(
        &mut self,
        doc: &Entity<DocView>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some((path, line)) = self.reveal_pending.clone() else {
            return;
        };
        if doc.read(cx).path.as_deref() != Some(path.as_path()) {
            return;
        }
        self.reveal_pending = None;
        if let Some(editor) = doc.read(cx).markdown().cloned() {
            editor.update(cx, |e, cx| {
                let at = e.syntax().lines.get(line).map_or(0, |l| l.range.start);
                e.reveal_offset(at, window, cx);
            });
        }
    }

    /// Show `pictures` over the window, starting at `at`.
    pub(crate) fn open_viewer(
        &mut self,
        pictures: Vec<Picture>,
        at: usize,
        dir: Option<PathBuf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let back_to = window.focused(cx);
        let viewer = cx.new(|cx| Viewer::new(pictures, at, dir, cx));
        let sub = cx.subscribe_in(&viewer, window, |this, _, ev: &ViewerEvent, window, cx| {
            let ViewerEvent::Close = ev;
            this.close_viewer(window, cx);
        });
        let focus = viewer.read(cx).focus.clone();
        focus.focus(window, cx);
        self.viewer = Some((viewer, back_to, sub));
        cx.notify();
    }

    fn close_viewer(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some((viewer, back_to, _)) = self.viewer.take() {
            viewer.update(cx, |v, cx| v.release(window, cx));
            if let Some(f) = back_to {
                f.focus(window, cx);
            }
            cx.notify();
        }
    }

    fn add_doc(&mut self, doc: Entity<DocView>, window: &mut Window, cx: &mut Context<Self>) {
        self._subs.push(
            cx.subscribe_in(&doc, window, |this, doc, ev: &DocEvent, window, cx| {
                match ev {
                    DocEvent::Disk(choice) => this.resolve_disk(doc.clone(), *choice, window, cx),
                    DocEvent::FollowWiki {
                        path: Some(path), ..
                    } => this.open_paths(vec![path.clone()], window, cx),
                    DocEvent::FollowWiki { note, path: None } => window.push_notification(
                        Notification::warning(format!("There's no note called “{note}” here.")),
                        cx,
                    ),
                    DocEvent::Open(paths) => this.open_paths(paths.clone(), window, cx),
                    DocEvent::Notice(m) => {
                        window.push_notification(Notification::warning(m.clone()), cx)
                    }
                    DocEvent::Sign { save_as } => this.sign_doc(doc.clone(), *save_as, window, cx),
                    DocEvent::ManageIds => this.manage_ids(window, cx),
                    DocEvent::View { pictures, at, dir } => {
                        this.open_viewer(pictures.clone(), *at, dir.clone(), window, cx)
                    }
                    DocEvent::ShowSignatures => {
                        this.sidebar_tab = SidebarTab::Signatures;
                        if !this.sidebar_open {
                            this.sidebar_open = true;
                            AppState::update_prefs(cx, |p| p.sidebar_open = true);
                        }
                    }
                    DocEvent::EditAsMarkdown(bytes) => {
                        this.edit_as_markdown(bytes.clone(), window, cx)
                    }
                    DocEvent::Changed => {}
                }
                cx.notify();
            }),
        );
        let root = self.files.read(cx).root().map(Path::to_path_buf);
        doc.update(cx, |d, cx| d.set_root(root, cx));
        let pane = &mut self.panes[self.active];
        let at = (pane.active + 1).min(pane.tabs.len());
        pane.tabs.insert(at, doc.clone());
        self.activate_doc(&doc, window, cx);
    }

    fn next_untitled(&self, cx: &App) -> usize {
        let taken: HashSet<usize> = self.docs().map(|d| d.read(cx).untitled_number()).collect();
        (1..).find(|n| !taken.contains(n)).unwrap_or(1)
    }

    fn sync_files(&self, cx: &mut Context<Self>) {
        let path = self.active_doc().and_then(|d| d.read(cx).path.clone());
        self.files.update(cx, |f, cx| f.set_active(path, cx));
    }

    pub fn open_paths(&mut self, paths: Vec<PathBuf>, window: &mut Window, cx: &mut Context<Self>) {
        let mut to_read = Vec::new();
        for path in paths {
            let path = project::canonical(&path);
            if path.is_dir() {
                self.set_folder(Some(path), cx);
            } else if let Some(doc) = self.find_path(&path, cx) {
                self.activate_doc(&doc, window, cx);
            } else {
                to_read.push(path);
            }
        }
        if to_read.is_empty() {
            return;
        }
        let read = cx.background_spawn(async move {
            to_read
                .into_iter()
                .map(|p| (p.clone(), project::read_any(&p)))
                .collect::<Vec<_>>()
        });
        cx.spawn_in(window, async move |this, cx| {
            let results = read.await;
            this.update_in(cx, |this, window, cx| {
                let mut opened = Vec::new();
                for (path, result) in results {
                    match result {
                        Ok(file) => {
                            // Read twice in one batch, or opened meanwhile.
                            if let Some(doc) = this.find_path(&file.path, cx) {
                                this.activate_doc(&doc, window, cx);
                                continue;
                            }
                            opened.push(file.path.clone());
                            this.stamp(&file);
                            let doc = cx.new(|cx| DocView::from_file(file, window, cx));
                            this.add_doc(doc, window, cx);
                        }
                        Err(e) => {
                            AppState::update_prefs(cx, |p| p.forget_recent(&path));
                            window.push_notification(
                                Notification::error(format!(
                                    "Couldn't open {}: {e}",
                                    path.display()
                                )),
                                cx,
                            );
                        }
                    }
                }
                AppState::update_prefs(cx, |p| p.push_recent(opened.iter().map(PathBuf::as_path)));
                this.sync_watch(cx);
            })
            .ok();
        })
        .detach();
    }

    fn set_folder(&mut self, root: Option<PathBuf>, cx: &mut Context<Self>) {
        self.sidebar_tab = if root.is_some() {
            SidebarTab::Files
        } else {
            SidebarTab::Outline
        };
        self.files.update(cx, |f, cx| f.set_root(root.clone(), cx));
        let docs: Vec<_> = self.docs().cloned().collect();
        for doc in docs {
            doc.update(cx, |d, cx| d.set_root(root.clone(), cx));
        }
        self.sync_files(cx);
        // Opening a folder shows it; closing one leaves the sidebar be.
        if root.is_some() {
            self.sidebar_open = true;
        }
        cx.notify();
    }

    // ---------- commands ----------

    fn new_file(&mut self, _: &NewFile, window: &mut Window, cx: &mut Context<Self>) {
        let n = self.next_untitled(cx);
        let doc = cx.new(|cx| DocView::untitled(n, window, cx));
        self.add_doc(doc, window, cx);
    }

    fn open(&mut self, _: &Open, window: &mut Window, cx: &mut Context<Self>) {
        let rx = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: true,
            prompt: None,
        });
        cx.spawn_in(window, async move |this, cx| {
            let Ok(Ok(Some(paths))) = rx.await else {
                return;
            };
            this.update_in(cx, |this, window, cx| this.open_paths(paths, window, cx))
                .ok();
        })
        .detach();
    }

    fn open_folder(&mut self, _: &OpenFolder, window: &mut Window, cx: &mut Context<Self>) {
        let rx = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: None,
        });
        cx.spawn_in(window, async move |this, cx| {
            let Ok(Ok(Some(mut paths))) = rx.await else {
                return;
            };
            let Some(dir) = paths.pop() else { return };
            this.update(cx, |this, cx| this.set_folder(Some(dir), cx))
                .ok();
        })
        .detach();
    }

    fn command_palette(&mut self, _: &CommandPalette, window: &mut Window, cx: &mut Context<Self>) {
        let markdown = self
            .active_doc()
            .is_some_and(|d| d.read(cx).markdown().is_some());
        crate::palette::open_commands(markdown, window, cx);
    }

    fn quick_open(&mut self, _: &QuickOpen, window: &mut Window, cx: &mut Context<Self>) {
        let recent = AppState::prefs(cx).recent.clone();
        let root = self.files.read(cx).root().map(Path::to_path_buf);
        let files = root
            .as_deref()
            .map(|r| project::walk_files(r, 5000))
            .unwrap_or_default();
        let ws = cx.entity().downgrade();
        crate::palette::open_files(
            recent,
            root,
            files,
            move |path, window, cx| {
                ws.update(cx, |ws, cx| ws.open_paths(vec![path], window, cx))
                    .ok();
            },
            window,
            cx,
        );
    }

    /// Pick a file, convert it, and open the result as a new document.
    fn import(
        &mut self,
        convert: fn(&[u8]) -> Result<String, String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let rx = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some("Import".into()),
        });
        cx.spawn_in(window, async move |this, cx| {
            let Ok(Ok(Some(paths))) = rx.await else {
                return;
            };
            let Some(path) = paths.into_iter().next() else {
                return;
            };
            let result = std::fs::read(&path)
                .map_err(|e| e.to_string())
                .and_then(|b| convert(&b));
            this.update_in(cx, |this, window, cx| match result {
                Ok(md) => {
                    let n = this.next_untitled(cx);
                    let doc = cx.new(|cx| DocView::untitled_with(n, md, cx));
                    this.add_doc(doc, window, cx);
                }
                Err(e) => window.push_notification(
                    Notification::error(format!("Couldn't import {}: {e}", path.display())),
                    cx,
                ),
            })
            .ok();
        })
        .detach();
    }

    fn import_html(&mut self, _: &ImportHtml, window: &mut Window, cx: &mut Context<Self>) {
        self.import(
            |b| {
                Ok(mdedit_core::html_import::html_to_markdown(
                    &String::from_utf8_lossy(b),
                ))
            },
            window,
            cx,
        );
    }

    fn import_word(&mut self, _: &ImportWord, window: &mut Window, cx: &mut Context<Self>) {
        self.import(mdedit_core::docx::docx_to_markdown, window, cx);
    }

    /// A Word tab's Edit as Markdown: the import, without asking which file.
    fn edit_as_markdown(
        &mut self,
        bytes: Arc<Vec<u8>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let job = cx.background_spawn(async move { mdedit_core::docx::docx_to_markdown(&bytes) });
        cx.spawn_in(window, async move |this, cx| {
            let result = job.await;
            this.update_in(cx, |this, window, cx| match result {
                Ok(md) => {
                    let n = this.next_untitled(cx);
                    let doc = cx.new(|cx| DocView::untitled_with(n, md, cx));
                    this.add_doc(doc, window, cx);
                }
                Err(e) => window.push_notification(
                    Notification::error(format!("Couldn't make markdown of this document: {e}")),
                    cx,
                ),
            })
            .ok();
        })
        .detach();
    }

    /// The active markdown document's title (its file name) and text.
    fn active_markdown(&self, cx: &App) -> Option<(String, String, Option<PathBuf>)> {
        let d = self.active_doc()?.read(cx);
        let text = d.markdown()?.read(cx).text().to_string();
        Some((d.name(), text, d.path.clone()))
    }

    /// Ask where to write an export of the active document, then write
    /// `make(title, markdown, base_dir)` there.
    fn export(
        &mut self,
        ext: &'static str,
        make: impl FnOnce(&str, &str, Option<&Path>, &App) -> Result<Vec<u8>, String> + 'static,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some((name, md, path)) = self.active_markdown(cx) else {
            return;
        };
        let stem = Path::new(&name)
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| "Untitled".into());
        let dir = path
            .as_deref()
            .and_then(Path::parent)
            .map(Path::to_path_buf)
            .or_else(dirs::document_dir)
            .or_else(dirs::home_dir)
            .unwrap_or_else(|| PathBuf::from("."));
        let rx = cx.prompt_for_new_path(&dir, Some(&format!("{stem}.{ext}")));
        cx.spawn_in(window, async move |_, cx| {
            let Ok(Ok(Some(out))) = rx.await else { return };
            cx.update(|window, cx| {
                let base = path.as_deref().and_then(Path::parent);
                let result = make(&name, &md, base, cx)
                    .and_then(|bytes| std::fs::write(&out, bytes).map_err(|e| e.to_string()));
                match result {
                    Ok(()) => window.push_notification(
                        Notification::success(format!("Exported {}", out.display())),
                        cx,
                    ),
                    Err(e) => window.push_notification(
                        Notification::error(format!("Couldn't export: {e}")),
                        cx,
                    ),
                }
            })
            .ok();
        })
        .detach();
    }

    fn export_html(&mut self, _: &ExportHtml, window: &mut Window, cx: &mut Context<Self>) {
        let root = self.files.read(cx).root().map(Path::to_path_buf);
        self.export(
            "html",
            move |name, md, path, cx| {
                // `![[Note]]` is found as the editor finds it.
                let dir = path.and_then(Path::parent).map(Path::to_path_buf);
                let index = root
                    .as_deref()
                    .or(dir.as_deref())
                    .map(mdedit_core::wiki::Index::build);
                let embed = |target: &str| {
                    mdedit_core::wiki::embed_source(
                        target,
                        dir.as_deref(),
                        root.as_deref(),
                        index.as_ref(),
                    )
                };
                let p = AppState::prefs(cx);
                let mut class = p.style.css_class().to_string();
                if p.numbered {
                    class.push_str(" md-numbered");
                }
                if p.reading_width.is_none() {
                    class.push_str(" md-full-width");
                }
                Ok(
                    mdedit_core::export::export_html_with(
                        name,
                        md,
                        class.trim(),
                        p.theme(),
                        &embed,
                    )
                    .into_bytes(),
                )
            },
            window,
            cx,
        );
    }

    /// Typeset the active document as a PDF, in the background, then
    /// `done` with the result.
    #[cfg(feature = "pdf")]
    fn typeset(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
        done: impl FnOnce(Result<Vec<u8>, String>, &mut Window, &mut App) + 'static,
    ) {
        let Some((name, md, path)) = self.active_markdown(cx) else {
            return;
        };
        let p = AppState::prefs(cx);
        let lang = std::env::var("LC_PAPER")
            .or_else(|_| std::env::var("LANG"))
            .unwrap_or_default();
        let opts = mdedit_pdf::Options {
            style: p.style,
            numbered: p.numbered,
            letter: ["en_US", "en_CA", "es_MX", "fr_CA"]
                .iter()
                .any(|l| lang.starts_with(l)),
            fonts: theme::FONT_FILES.to_vec(),
            base_dir: path
                .as_deref()
                .and_then(Path::parent)
                .map(Path::to_path_buf),
            // Paper is white: diagrams print in the light palette.
            diagrams: Some(mdedit_core::mermaid::DrawOptions {
                colors: crate::editor::widgets::diagram_colors(&themes::system_palette(false)),
                font_family: theme::UI_FONT.into(),
                font_family_mono: theme::MONO_FONT.into(),
                fontdb: crate::editor::widgets::fonts(),
            }),
        };
        window.push_notification(Notification::info("Typesetting…"), cx);
        let job =
            cx.background_spawn(async move { mdedit_pdf::markdown_to_pdf(&md, &name, &opts) });
        cx.spawn_in(window, async move |_, cx| {
            let result = job.await;
            cx.update(|window, cx| done(result, window, cx)).ok();
        })
        .detach();
    }

    fn export_pdf(&mut self, _: &ExportPdf, window: &mut Window, cx: &mut Context<Self>) {
        #[cfg(feature = "pdf")]
        {
            let Some((name, _, path)) = self.active_markdown(cx) else {
                return;
            };
            let stem = Path::new(&name)
                .file_stem()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_else(|| "Untitled".into());
            let dir = path
                .as_deref()
                .and_then(Path::parent)
                .map(Path::to_path_buf)
                .or_else(dirs::document_dir)
                .unwrap_or_else(|| PathBuf::from("."));
            let rx = cx.prompt_for_new_path(&dir, Some(&format!("{stem}.pdf")));
            cx.spawn_in(window, async move |this, cx| {
                let Ok(Ok(Some(out))) = rx.await else { return };
                this.update_in(cx, |this, window, cx| {
                    this.typeset(window, cx, move |result, window, cx| {
                        let result =
                            result.and_then(|b| std::fs::write(&out, b).map_err(|e| e.to_string()));
                        match result {
                            Ok(()) => window.push_notification(
                                Notification::success(format!("Exported {}", out.display())),
                                cx,
                            ),
                            Err(e) => window.push_notification(
                                Notification::error(format!("Couldn't export the PDF: {e}")),
                                cx,
                            ),
                        }
                    });
                })
                .ok();
            })
            .detach();
        }
        #[cfg(not(feature = "pdf"))]
        window.push_notification(
            Notification::warning("This build of mdedit has no PDF export."),
            cx,
        );
    }

    /// Print: typeset a PDF and hand it to the system's viewer, whose print
    /// dialog does the rest (and can save to a file with any paper size).
    fn print(&mut self, _: &Print, window: &mut Window, cx: &mut Context<Self>) {
        #[cfg(feature = "pdf")]
        self.typeset(window, cx, |result, window, cx| match result {
            Ok(bytes) => {
                // A fresh, randomly named file only this user can read,
                // created exclusively: a predictable name in a shared
                // temp directory could be a planted symlink.
                let written = tempfile::Builder::new()
                    .prefix("mdedit-print-")
                    .suffix(".pdf")
                    .tempfile()
                    .and_then(|mut f| {
                        std::io::Write::write_all(&mut f, &bytes)?;
                        f.keep().map_err(|e| e.error)
                    });
                match written {
                    // Kept for the viewer, which outlives this call.
                    Ok((_, path)) => cx.open_with_system(&path),
                    Err(e) => window.push_notification(Notification::error(e.to_string()), cx),
                }
            }
            Err(e) => {
                window.push_notification(Notification::error(format!("Couldn't typeset: {e}")), cx)
            }
        });
        #[cfg(not(feature = "pdf"))]
        window.push_notification(
            Notification::warning("This build of mdedit can't print."),
            cx,
        );
    }

    fn close_folder(&mut self, _: &CloseFolder, _: &mut Window, cx: &mut Context<Self>) {
        self.set_folder(None, cx);
    }

    fn open_recent(&mut self, action: &OpenRecent, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(path) = AppState::prefs(cx).recent.get(action.ix).cloned() {
            self.open_paths(vec![path], window, cx);
        }
    }

    fn clear_recent(&mut self, _: &ClearRecent, _: &mut Window, cx: &mut Context<Self>) {
        AppState::update_prefs(cx, |p| p.recent.clear());
        cx.notify();
    }

    fn save(&mut self, _: &Save, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(doc) = self.active_doc().cloned() {
            self.save_doc(doc, Then::Nothing, window, cx);
        }
    }

    fn save_as(&mut self, _: &SaveAs, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(doc) = self.active_doc().cloned() {
            self.save_doc_as(doc, Then::Nothing, window, cx);
        }
    }

    fn save_doc(
        &mut self,
        doc: Entity<DocView>,
        then: Then,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (path, can_save) = {
            let d = doc.read(cx);
            (d.path.clone(), d.can_save())
        };
        if !can_save {
            return;
        }
        match path {
            // A plain save never overwrites a file that changed underneath
            // it: it asks the changed-on-disk question instead.
            Some(path) if self.watch.changed(&path) => {
                doc.update(cx, |d, cx| {
                    d.stale = true;
                    cx.notify();
                });
                window.push_notification(
                    Notification::warning(
                        "The file changed on disk, so it wasn't overwritten. Choose what to keep.",
                    ),
                    cx,
                );
            }
            Some(path) => self.write(doc, &path, then, window, cx),
            None => self.save_doc_as(doc, then, window, cx),
        }
    }

    /// Save a PDF that is ready to be signed: signing happens as it is
    /// written. In place, unless the file changed on disk; or to a new
    /// file, `name-signed.pdf` to begin with.
    fn sign_doc(
        &mut self,
        doc: Entity<DocView>,
        save_as: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let path = doc.read(cx).path.clone();
        match (save_as, path) {
            (false, Some(path)) if self.watch.changed(&path) => {
                doc.update(cx, |d, cx| {
                    d.forget_signing(cx);
                    d.stale = true;
                    cx.notify();
                });
                window.push_notification(
                    Notification::warning(
                        "The file changed on disk, so it wasn't signed. Choose what to keep, then sign again.",
                    ),
                    cx,
                );
            }
            (false, Some(path)) => self.write(doc, &path, Then::Nothing, window, cx),
            (_, path) => {
                let dir = path
                    .as_deref()
                    .and_then(Path::parent)
                    .map(Path::to_path_buf)
                    .or_else(dirs::document_dir)
                    .or_else(dirs::home_dir)
                    .unwrap_or_else(|| PathBuf::from("."));
                let stem = path
                    .as_deref()
                    .and_then(Path::file_stem)
                    .map(|s| s.to_string_lossy().into_owned())
                    .unwrap_or_else(|| "document".into());
                let rx = cx.prompt_for_new_path(&dir, Some(&format!("{stem}-signed.pdf")));
                cx.spawn_in(window, async move |this, cx| {
                    let chosen = match rx.await {
                        Ok(Ok(Some(path))) => Some(path),
                        _ => None,
                    };
                    this.update_in(cx, |this, window, cx| match chosen {
                        Some(path) => this.write(doc, &path, Then::Nothing, window, cx),
                        None => doc.update(cx, |d, cx| d.forget_signing(cx)),
                    })
                    .ok();
                })
                .detach();
            }
        }
    }

    /// Open the settings at the Digital IDs.
    fn manage_ids(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.open_settings(&OpenSettings, window, cx);
        if let Some(page) = self
            .active_doc()
            .and_then(|d| d.read(cx).settings_page().cloned())
        {
            page.update(cx, |p, cx| p.show_ids(cx));
        }
    }

    fn save_doc_as(
        &mut self,
        doc: Entity<DocView>,
        then: Then,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let d = doc.read(cx);
        if !d.can_save_as() {
            return;
        }
        let name = match &d.path {
            Some(_) => d.name(),
            None => format!("{}.md", d.name()),
        };
        let dir = d
            .path
            .as_deref()
            .and_then(Path::parent)
            .map(Path::to_path_buf)
            .or_else(|| self.files.read(cx).root().map(Path::to_path_buf))
            .or_else(dirs::document_dir)
            .or_else(dirs::home_dir)
            .unwrap_or_else(|| PathBuf::from("."));
        let rx = cx.prompt_for_new_path(&dir, Some(&name));
        cx.spawn_in(window, async move |this, cx| {
            let Ok(Ok(Some(path))) = rx.await else { return };
            this.update_in(cx, |this, window, cx| {
                this.write(doc, &path, then, window, cx)
            })
            .ok();
        })
        .detach();
    }

    fn write(
        &mut self,
        doc: Entity<DocView>,
        path: &Path,
        then: Then,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match doc.update(cx, |d, cx| d.write_to(path, cx)) {
            Ok(()) => {
                if let Some(bytes) = doc.read(cx).disk_bytes(cx) {
                    self.watch.record_bytes(&project::canonical(path), &bytes);
                }
                self.sync_watch(cx);
                AppState::update_prefs(cx, |p| p.push_recent([path]));
                self.sync_files(cx);
                match then {
                    Then::Nothing => {}
                    Then::Close => self.remove_doc(&doc, window, cx),
                    Then::ContinueClosing => {
                        self.remove_doc(&doc, window, cx);
                        self.continue_closing(window, cx);
                    }
                    Then::ContinueQuit => self.continue_quit(window, cx),
                }
            }
            Err(e) => window.push_notification(
                Notification::error(format!("Couldn't save {}: {e}", path.display())),
                cx,
            ),
        }
    }

    fn close_tab(&mut self, _: &CloseTab, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(doc) = self.active_doc().cloned() {
            self.close_doc(doc, window, cx);
        }
    }

    fn close_other_tabs(
        &mut self,
        _: &CloseOtherTabs,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(keep) = self.active_doc().cloned() else {
            return;
        };
        let others: Vec<_> = self.panes[self.active]
            .tabs
            .iter()
            .filter(|d| d.entity_id() != keep.entity_id() && !d.read(cx).is_dirty())
            .cloned()
            .collect();
        for doc in others {
            self.remove_doc(&doc, window, cx);
        }
        self.activate_doc(&keep, window, cx);
    }

    /// Close every tab on the active side. The unmodified ones go at
    /// once; each modified one asks first, in turn, and Cancel stops there.
    fn close_all_tabs(&mut self, _: &CloseAllTabs, window: &mut Window, cx: &mut Context<Self>) {
        if self.pending.is_some() {
            return;
        }
        let Some(pane) = self.panes.get(self.active) else {
            return;
        };
        let (dirty, clean): (Vec<_>, Vec<_>) = pane
            .tabs
            .iter()
            .cloned()
            .partition(|d| d.read(cx).is_dirty());
        for doc in clean {
            self.remove_doc(&doc, window, cx);
        }
        self.closing = dirty;
        self.continue_closing(window, cx);
    }

    /// Ask about the next modified tab being closed with the others.
    fn continue_closing(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        while !self.closing.is_empty() {
            let doc = self.closing.remove(0);
            if self.locate(&doc).is_none() {
                continue;
            }
            if doc.read(cx).is_dirty() {
                self.activate_doc(&doc, window, cx);
                self.ask_save(Pending::CloseAll(doc), window, cx);
                return;
            }
            self.remove_doc(&doc, window, cx);
        }
    }

    pub fn close_doc(&mut self, doc: Entity<DocView>, window: &mut Window, cx: &mut Context<Self>) {
        if doc.read(cx).is_dirty() {
            self.activate_doc(&doc, window, cx);
            self.ask_save(Pending::Close(doc), window, cx);
        } else {
            self.remove_doc(&doc, window, cx);
        }
    }

    fn remove_doc(&mut self, doc: &Entity<DocView>, window: &mut Window, cx: &mut Context<Self>) {
        let Some((p, t)) = self.locate(doc) else {
            return;
        };
        let pane = &mut self.panes[p];
        pane.tabs.remove(t);
        if pane.active >= t && pane.active > 0 {
            pane.active -= 1;
        }
        // An emptied side folds away; the last pane stays, empty.
        if pane.tabs.is_empty() && self.panes.len() > 1 {
            self.panes.remove(p);
            if self.active >= p && self.active > 0 {
                self.active -= 1;
            }
        }
        match self.active_doc().cloned() {
            Some(next) => self.activate_doc(&next, window, cx),
            None => {
                window.focus(&self.focus, cx);
                self.sync_files(cx);
            }
        }
        self.sync_watch(cx);
        cx.notify();
    }

    // ---------- changes on disk ----------

    /// Record what `file` held when read, so later reads can tell a real
    /// change from a touch.
    fn stamp(&self, file: &project::AnyFile) {
        use project::Content;
        match &file.content {
            Content::Markdown(t) | Content::Text(t) => self.watch.record(&file.path, t),
            Content::Image { bytes, .. }
            | Content::Binary(bytes)
            | Content::Pdf(bytes)
            | Content::Word(bytes)
            | Content::Sheet(bytes) => self.watch.record_bytes(&file.path, bytes),
            Content::Oversized => {}
        }
    }

    /// Watch exactly the files that have tabs.
    fn sync_watch(&self, cx: &App) {
        let paths: Vec<PathBuf> = self
            .docs()
            .filter_map(|d| d.read(cx).path.clone())
            .collect();
        self.watch.set_paths(&paths);
    }

    fn disk_changed(&mut self, path: &Path, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(doc) = self.find_path(path, cx) {
            // A Word document or spreadsheet is only shown: show the new one.
            if doc.read(cx).is_view_only()
                && let Ok(file) = project::read_any(path)
            {
                self.stamp(&file);
                if doc.update(cx, |d, cx| d.reload_view(file, window, cx)) {
                    return;
                }
            }
            // A PDF tab without additions of its own has nothing to lose:
            // show the new file rather than asking (a LaTeX build rewriting
            // its output, say). With additions, it asks like any other.
            if doc.read(cx).pdf().is_some()
                && !doc.read(cx).is_dirty()
                && let Ok(file) = project::read_any(path)
            {
                self.stamp(&file);
                if doc.update(cx, |d, cx| d.reload_pdf(file, cx)) {
                    return;
                }
            }
            doc.update(cx, |d, cx| {
                d.stale = true;
                cx.notify();
            });
            cx.notify();
        }
    }

    /// Act on the answer to the changed-on-disk banner.
    fn resolve_disk(
        &mut self,
        doc: Entity<DocView>,
        choice: DiskChoice,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(path) = doc.read(cx).path.clone() else {
            return;
        };
        let file = match project::read_any(&path) {
            Ok(f) => f,
            Err(e) => {
                window.push_notification(
                    Notification::error(format!("Couldn't read {}: {e}", path.display())),
                    cx,
                );
                return;
            }
        };
        self.stamp(&file);
        match choice {
            DiskChoice::Reload => doc.update(cx, |d, cx| d.reload(file, window, cx)),
            DiskChoice::Keep => doc.update(cx, |d, cx| {
                d.stale = false;
                d.mark_dirty(cx);
            }),
            DiskChoice::Merge => {
                let disk = match &file.content {
                    project::Content::Markdown(t) | project::Content::Text(t) => t.clone(),
                    _ => return doc.update(cx, |d, cx| d.reload(file, window, cx)),
                };
                let (base, ours) = {
                    let d = doc.read(cx);
                    (
                        d.saved_text().unwrap_or_default(),
                        d.current_text(cx).unwrap_or_default(),
                    )
                };
                let (merged, conflicted) = watch::merge(&base, &ours, &disk);
                doc.update(cx, |d, cx| d.set_texts(merged, disk, window, cx));
                if conflicted {
                    if let Some(editor) = doc.read(cx).markdown().cloned() {
                        editor.update(cx, |e, cx| e.set_mode(Mode::Source, cx));
                    }
                    window.push_notification(
                        Notification::warning(
                            "Both sides changed the same lines: look for the <<<<<<< markers.",
                        ),
                        cx,
                    );
                }
            }
        }
        cx.notify();
    }

    // ---------- unsaved changes ----------

    fn ask_save(&mut self, pending: Pending, window: &mut Window, cx: &mut Context<Self>) {
        let doc = match &pending {
            Pending::Close(d) | Pending::CloseAll(d) | Pending::Quit(d) => d.clone(),
        };
        self.pending = Some(pending);
        let name = doc.read(cx).name();
        let ws = cx.entity().downgrade();
        window.open_dialog(cx, move |dialog, _, _| {
            let button = |id: &'static str, label: &'static str, answer: Answer| {
                let ws = ws.clone();
                Button::new(id).label(label).on_click(move |_, window, cx| {
                    // Closed first: answering may open the next question.
                    window.close_dialog(cx);
                    ws.update(cx, |ws, cx| ws.answer(answer, window, cx)).ok();
                })
            };
            let on_escape = ws.clone();
            dialog
                .title(format!("Save changes to “{name}”?"))
                .width(px(440.))
                .close_button(false)
                .child("Your changes will be lost if you don't save them.")
                .on_cancel(move |_, window, cx| {
                    on_escape
                        .update(cx, |ws, cx| ws.answer(Answer::Cancel, window, cx))
                        .ok();
                    true
                })
                .footer(
                    DialogFooter::new()
                        .child(button("dont-save", "Don't Save", Answer::Discard).ghost())
                        .child(div().flex_1())
                        .child(button("cancel", "Cancel", Answer::Cancel).outline())
                        .child(button("save", "Save", Answer::Save).primary()),
                )
        });
    }

    fn answer(&mut self, answer: Answer, window: &mut Window, cx: &mut Context<Self>) {
        let Some(pending) = self.pending.take() else {
            return;
        };
        match (pending, answer) {
            (Pending::Quit(_), Answer::Cancel) => self.quit_discarded.clear(),
            (Pending::CloseAll(_), Answer::Cancel) => self.closing.clear(),
            (_, Answer::Cancel) => {}
            (Pending::Close(doc), Answer::Discard) => self.remove_doc(&doc, window, cx),
            (Pending::Close(doc), Answer::Save) => self.save_doc(doc, Then::Close, window, cx),
            (Pending::CloseAll(doc), Answer::Discard) => {
                self.remove_doc(&doc, window, cx);
                self.continue_closing(window, cx);
            }
            (Pending::CloseAll(doc), Answer::Save) => {
                self.save_doc(doc, Then::ContinueClosing, window, cx)
            }
            (Pending::Quit(doc), Answer::Discard) => {
                self.quit_discarded.insert(doc.entity_id());
                self.continue_quit(window, cx);
            }
            (Pending::Quit(doc), Answer::Save) => {
                self.save_doc(doc, Then::ContinueQuit, window, cx)
            }
        }
    }

    /// Whether the window may close right now. With modified tabs it can't:
    /// each is asked about in turn, and the app quits after the last.
    fn request_quit(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if self.pending.is_some() {
            return false;
        }
        self.quit_discarded.clear();
        let dirty = self.docs().any(|d| d.read(cx).is_dirty());
        if dirty {
            self.continue_quit(window, cx);
            false
        } else {
            cx.quit();
            true
        }
    }

    fn continue_quit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let next = self
            .docs()
            .find(|d| d.read(cx).is_dirty() && !self.quit_discarded.contains(&d.entity_id()))
            .cloned();
        match next {
            Some(doc) => {
                self.activate_doc(&doc, window, cx);
                self.ask_save(Pending::Quit(doc), window, cx);
            }
            None => cx.quit(),
        }
    }

    fn quit(&mut self, _: &Quit, window: &mut Window, cx: &mut Context<Self>) {
        self.request_quit(window, cx);
    }

    // ---------- panes ----------

    fn toggle_sidebar(&mut self, _: &ToggleSidebar, _: &mut Window, cx: &mut Context<Self>) {
        self.sidebar_open = !self.sidebar_open;
        let open = self.sidebar_open;
        AppState::update_prefs(cx, |p| p.sidebar_open = open);
        cx.notify();
    }

    /// The sidebar width the window has room for.
    fn sidebar_width_in(&self, window: &Window) -> f32 {
        let room = f32::from(window.viewport_size().width) - PANES_MIN;
        self.sidebar_width.min(room).max(SIDEBAR_MIN)
    }

    /// The strip along the sidebar's right edge that drags it wider or
    /// narrower; a double click puts back the default width.
    fn render_sidebar_handle(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let line = cx.theme().primary.opacity(0.5);
        let done = |this: &mut Self, _: &MouseUpEvent, _: &mut Window, cx: &mut Context<Self>| {
            if std::mem::take(&mut this.sidebar_resizing) {
                let width = this.sidebar_width;
                AppState::update_prefs(cx, |p| p.sidebar_width = width);
            }
        };
        div()
            .id("sidebar-resize")
            .absolute()
            .top_0()
            .bottom_0()
            .right_0()
            .w(px(5.))
            .occlude()
            .cursor_col_resize()
            .hover(|s| s.bg(line))
            .when(self.sidebar_resizing, |d| d.bg(line))
            .on_drag(SidebarResize, |_, _, _, cx| {
                cx.stop_propagation();
                cx.new(|_| SidebarResize)
            })
            .on_mouse_up(MouseButton::Left, cx.listener(done))
            .on_mouse_up_out(MouseButton::Left, cx.listener(done))
            .on_click(cx.listener(|this, ev: &ClickEvent, _, cx| {
                if ev.click_count() == 2 {
                    this.sidebar_width = Prefs::default().sidebar_width;
                    let width = this.sidebar_width;
                    AppState::update_prefs(cx, |p| p.sidebar_width = width);
                    cx.notify();
                }
            }))
    }

    /// Split the active tab off to the right; once split, move it to the
    /// neighbouring side instead.
    fn split_right(&mut self, _: &SplitRight, window: &mut Window, cx: &mut Context<Self>) {
        let Some(doc) = self.active_doc().cloned() else {
            return;
        };
        let pane = &self.panes[self.active];
        let target = if pane.tabs.len() > 1 && self.panes.len() < MAX_PANES {
            self.panes.insert(self.active + 1, Pane::default());
            self.active + 1
        } else if self.active + 1 < self.panes.len() {
            self.active + 1
        } else if self.active > 0 {
            self.active - 1
        } else {
            return;
        };
        self.move_doc(doc, target, None, window, cx);
    }

    fn join_panes(&mut self, _: &JoinPanes, window: &mut Window, cx: &mut Context<Self>) {
        let active = self.active_doc().cloned();
        let tabs: Vec<_> = self.panes.drain(..).flat_map(|p| p.tabs).collect();
        self.panes = vec![Pane { tabs, active: 0 }];
        self.active = 0;
        if let Some(doc) = active {
            self.activate_doc(&doc, window, cx);
        }
        cx.notify();
    }

    /// Move `doc` into pane `to` at `at` (the end if None). The pane it left
    /// folds away if that emptied it.
    fn move_doc(
        &mut self,
        doc: Entity<DocView>,
        to: usize,
        at: Option<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some((from, ix)) = self.locate(&doc) else {
            return;
        };
        let mut to = to;
        let mut at = at;
        self.panes[from].tabs.remove(ix);
        if from == to
            && let Some(a) = at.as_mut()
            && *a > ix
        {
            *a -= 1;
        }
        let pane = &mut self.panes[from];
        pane.active = pane.active.min(pane.tabs.len().saturating_sub(1));
        if self.panes[from].tabs.is_empty() && self.panes.len() > 1 && from != to {
            self.panes.remove(from);
            if to > from {
                to -= 1;
            }
            at = at.map(|a| a.min(self.panes[to].tabs.len()));
        }
        let dest = &mut self.panes[to];
        let at = at.unwrap_or(dest.tabs.len()).min(dest.tabs.len());
        dest.tabs.insert(at, doc.clone());
        self.activate_doc(&doc, window, cx);
    }

    fn cycle(&mut self, delta: isize, window: &mut Window, cx: &mut Context<Self>) {
        let all: Vec<_> = self.docs().cloned().collect();
        let Some(cur) = self.active_doc() else { return };
        let Some(ix) = all.iter().position(|d| d.entity_id() == cur.entity_id()) else {
            return;
        };
        let next = (ix as isize + delta).rem_euclid(all.len() as isize) as usize;
        self.activate_doc(&all[next], window, cx);
    }

    fn next_tab(&mut self, _: &NextTab, window: &mut Window, cx: &mut Context<Self>) {
        self.cycle(1, window, cx);
    }

    fn prev_tab(&mut self, _: &PrevTab, window: &mut Window, cx: &mut Context<Self>) {
        self.cycle(-1, window, cx);
    }

    fn reveal(&mut self, _: &RevealInFileManager, window: &mut Window, cx: &mut Context<Self>) {
        let Some(path) = self.active_doc().and_then(|d| d.read(cx).path.clone()) else {
            return;
        };
        if let Some(dir) = os::containing_folder(&path)
            && let Err(e) = os::open_in_file_manager(&dir)
        {
            window.push_notification(Notification::error(e), cx);
        }
    }

    fn set_theme(&mut self, action: &SetTheme, window: &mut Window, cx: &mut Context<Self>) {
        let id = action.id.to_string();
        AppState::update_prefs(cx, |p| p.theme = id.clone());
        theme::apply(&id, window, cx);
        self.restyle(cx);
        cx.notify();
    }

    /// Colours or typography changed: every open document re-sets itself.
    fn restyle(&mut self, cx: &mut Context<Self>) {
        let docs: Vec<_> = self.docs().cloned().collect();
        for doc in docs {
            doc.update(cx, |d, cx| d.restyle(cx));
        }
    }

    /// Settings is a tab like any other, and there's only ever one.
    fn open_settings(&mut self, _: &OpenSettings, window: &mut Window, cx: &mut Context<Self>) {
        let open = self.docs().find(|d| d.read(cx).is_settings()).cloned();
        if let Some(doc) = open {
            self.activate_doc(&doc, window, cx);
            return;
        }
        let doc = cx.new(DocView::settings);
        self.add_doc(doc, window, cx);
    }

    fn prefs_changed(&mut self, _: &PrefsChanged, _: &mut Window, cx: &mut Context<Self>) {
        self.restyle(cx);
        cx.notify();
    }

    fn about(&mut self, _: &About, window: &mut Window, cx: &mut Context<Self>) {
        window.open_dialog(cx, |dialog, _, _| {
            dialog.title("mdedit").width(px(360.)).child(format!(
                "Version {}\nA Markdown editor, written in Rust.",
                env!("CARGO_PKG_VERSION")
            ))
        });
    }

    /// Alt+Z: a text tab's long lines wrap, or don't.
    fn toggle_word_wrap(
        &mut self,
        _: &ToggleWordWrap,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(doc) = self.active_doc().cloned() {
            doc.update(cx, |d, cx| d.toggle_wrap(window, cx));
            cx.notify();
        }
    }

    fn toggle_hex_overwrite(
        &mut self,
        _: &ToggleHexOverwrite,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(hex) = self.active_doc().and_then(|d| d.read(cx).hex().cloned()) {
            hex.update(cx, |h, cx| {
                let on = !h.overwrite;
                h.set_overwrite(on, cx)
            });
        }
    }

    // ---------- drawing ----------

    fn window_title(&self, cx: &App) -> String {
        match self.active_doc() {
            Some(doc) => {
                let d = doc.read(cx);
                let star = if d.is_dirty() { "*" } else { "" };
                format!("{star}{} - mdedit", d.name())
            }
            None => "mdedit".into(),
        }
    }

    fn render_tab(
        &self,
        pane: usize,
        ix: usize,
        doc: &Entity<DocView>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme();
        let d = doc.read(cx);
        let name: SharedString = d.name().into();
        let stale = d.stale;
        let dirty = d.is_dirty() || stale;
        let selected = self.panes[pane].active == ix;
        let focused_pane = pane == self.active;
        let group: SharedString = format!("tab-{}", doc.entity_id()).into();
        let warning = theme.warning;
        let (fg, muted, active_bg, hover_bg, accent, border) = (
            theme.tab_active_foreground,
            theme.tab_foreground,
            theme.tab_active,
            theme.accent,
            theme.primary,
            theme.border,
        );
        let doc_for_click = doc.clone();
        let doc_for_close = doc.clone();
        let doc_for_middle = doc.clone();
        let drag = DraggedTab {
            doc: doc.clone(),
            name: name.clone(),
        };
        div()
            .id(("tab", doc.entity_id()))
            .group(group.clone())
            .h(px(28.))
            .max_w(px(220.))
            .flex()
            .flex_none()
            .items_center()
            .gap(px(6.))
            .pl(px(12.))
            .pr(px(6.))
            .rounded(px(7.))
            .text_sm()
            .cursor_pointer()
            .text_color(if selected { fg } else { muted })
            .when(selected, |d| {
                d.bg(active_bg)
                    .border_1()
                    .border_color(border)
                    .when(focused_pane && self.panes.len() > 1, |d| {
                        d.border_color(accent.opacity(0.6))
                    })
            })
            .when(!selected, |d| d.hover(|s| s.bg(hover_bg)))
            .child(
                div()
                    .overflow_hidden()
                    .text_ellipsis()
                    .whitespace_nowrap()
                    .child(name),
            )
            .child(
                div()
                    .size(px(18.))
                    .flex_none()
                    .relative()
                    .child(
                        div()
                            .absolute()
                            .inset_0()
                            .flex()
                            .items_center()
                            .justify_center()
                            .when(!dirty, |d| d.invisible())
                            .group_hover(group.clone(), |s| s.invisible())
                            .child(div().size(px(7.)).rounded_full().bg(if stale {
                                warning
                            } else if selected {
                                fg
                            } else {
                                muted
                            })),
                    )
                    .child(
                        div()
                            .absolute()
                            .inset_0()
                            .when(!(selected && !dirty), |d| d.invisible())
                            .group_hover(group, |s| s.visible())
                            .child(
                                Button::new(("close-tab", doc.entity_id()))
                                    .ghost()
                                    .xsmall()
                                    .icon(IconName::Close)
                                    .tooltip("Close Tab")
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        cx.stop_propagation();
                                        this.close_doc(doc_for_close.clone(), window, cx);
                                    })),
                            ),
                    ),
            )
            .on_click(cx.listener(move |this, _, window, cx| {
                this.activate_doc(&doc_for_click, window, cx);
            }))
            .on_mouse_down(
                MouseButton::Middle,
                cx.listener(move |this, _, window, cx| {
                    this.close_doc(doc_for_middle.clone(), window, cx);
                }),
            )
            .on_drag(drag, |tab, _, _, cx| cx.new(|_| tab.clone()))
            .drag_over::<DraggedTab>(move |s, _, _, _| s.border_l_2().border_color(accent))
            .on_drop(cx.listener(move |this, dragged: &DraggedTab, window, cx| {
                this.move_doc(dragged.doc.clone(), pane, Some(ix), window, cx);
            }))
            .context_menu({
                let ws = cx.entity().downgrade();
                let doc = doc.clone();
                move |menu, window, cx| {
                    // The menu acts on the tab it was opened on.
                    ws.update(cx, |ws, cx| ws.activate_doc(&doc, window, cx))
                        .ok();
                    let has_path = doc.read(cx).path.is_some();
                    let split = ws
                        .read_with(cx, |ws, _| ws.panes.len() > 1)
                        .unwrap_or(false);
                    menu.menu("Close", Box::new(CloseTab))
                        .menu("Close Others", Box::new(CloseOtherTabs))
                        .menu("Close All", Box::new(CloseAllTabs))
                        .separator()
                        .menu(
                            if split {
                                "Move to Other Side"
                            } else {
                                "Split Right"
                            },
                            Box::new(SplitRight),
                        )
                        .when(split, |m| m.menu("Join Sides", Box::new(JoinPanes)))
                        .separator()
                        .menu_with_disabled(
                            "Open Containing Folder",
                            Box::new(RevealInFileManager),
                            !has_path,
                        )
                }
            })
            .into_any_element()
    }

    fn render_tab_strip(&self, pane: usize, cx: &mut Context<Self>) -> impl IntoElement {
        let tabs: Vec<_> = self.panes[pane].tabs.clone();
        let accent = cx.theme().primary;
        let mut items = Vec::with_capacity(tabs.len());
        for (ix, doc) in tabs.iter().enumerate() {
            items.push(self.render_tab(pane, ix, doc, cx));
        }
        div()
            .id(("tab-strip", pane))
            .flex()
            .items_center()
            .gap(px(2.))
            .min_w_0()
            .overflow_x_scroll()
            .children(items)
            // Empty space after the last tab: drop there to put a tab last.
            .child(
                div()
                    .id(("tab-strip-end", pane))
                    .h(px(28.))
                    .min_w(px(24.))
                    .flex_1()
                    .drag_over::<DraggedTab>(move |s, _, _, _| s.border_l_2().border_color(accent))
                    .on_drop(cx.listener(move |this, dragged: &DraggedTab, window, cx| {
                        this.move_doc(dragged.doc.clone(), pane, None, window, cx);
                    })),
            )
            // Stop the title bar from treating a press here as a window move.
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
    }

    fn render_app_menu(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let ws = cx.entity().downgrade();
        Button::new("app-menu")
            .ghost()
            .small()
            .icon(IconName::Menu)
            .tooltip("Menu")
            .dropdown_menu(move |menu, window, cx| {
                let (
                    has_doc,
                    can_save_as,
                    split,
                    sidebar,
                    has_markdown,
                    undo,
                    redo,
                    wraps,
                    has_folder,
                ) = ws
                    .read_with(cx, |ws, cx| {
                        let doc = ws.active_doc().map(|d| d.read(cx));
                        let editor = doc.and_then(|d| d.markdown()).map(|e| e.read(cx));
                        (
                            doc.is_some(),
                            doc.is_some_and(|d| d.can_save_as()),
                            ws.panes.len() > 1,
                            ws.sidebar_open,
                            editor.is_some(),
                            editor.is_some_and(|e| e.can_undo()),
                            editor.is_some_and(|e| e.can_redo()),
                            doc.and_then(|d| d.wraps()),
                            ws.files.read(cx).root().is_some(),
                        )
                    })
                    .unwrap_or_default();
                let prefs = AppState::prefs(cx);
                let recent: Vec<(usize, String)> = prefs
                    .recent
                    .iter()
                    .enumerate()
                    .map(|(ix, p)| {
                        let (name, dir) = recent_parts(p, 40);
                        (
                            ix,
                            if dir.is_empty() {
                                name
                            } else {
                                format!("{name}  —  {dir}")
                            },
                        )
                    })
                    .collect();
                let current_theme = prefs.theme().to_string();
                menu.menu("Command Palette…", Box::new(CommandPalette))
                    .menu("Quick Open…", Box::new(QuickOpen))
                    .separator()
                    .menu("New", Box::new(NewFile))
                    .menu("Open…", Box::new(Open))
                    .menu("Open Folder…", Box::new(OpenFolder))
                    .menu_with_disabled("Close Folder", Box::new(CloseFolder), !has_folder)
                    .submenu("Open Recent", window, cx, move |mut m, _, _| {
                        if recent.is_empty() {
                            return m.label("No Recent Files");
                        }
                        for (ix, label) in &recent {
                            m = m.menu(label.clone(), Box::new(OpenRecent { ix: *ix }));
                        }
                        m.separator().menu("Clear Recent", Box::new(ClearRecent))
                    })
                    .separator()
                    .menu_with_disabled("Export as HTML…", Box::new(ExportHtml), !has_markdown)
                    .menu_with_disabled("Export as PDF…", Box::new(ExportPdf), !has_markdown)
                    .menu_with_disabled("Print…", Box::new(Print), !has_markdown)
                    .separator()
                    .menu("Import HTML…", Box::new(ImportHtml))
                    .menu("Import Word Document…", Box::new(ImportWord))
                    .separator()
                    .menu_with_disabled("Save", Box::new(Save), !has_doc)
                    .menu_with_disabled("Save As…", Box::new(SaveAs), !can_save_as)
                    .separator()
                    .menu_with_disabled("Close Tab", Box::new(CloseTab), !has_doc)
                    .separator()
                    .submenu("Edit", window, cx, move |m, _, _| {
                        m.menu_with_disabled("Undo", Box::new(Undo), !undo)
                            .menu_with_disabled("Redo", Box::new(Redo), !redo)
                            .separator()
                            .menu_with_disabled("Cut", Box::new(Cut), !has_markdown)
                            .menu_with_disabled("Copy", Box::new(Copy), !has_markdown)
                            .menu_with_disabled("Paste", Box::new(Paste), !has_markdown)
                            .menu_with_disabled("Select All", Box::new(SelectAll), !has_markdown)
                            .separator()
                            .menu_with_disabled("Find…", Box::new(Find), !has_markdown)
                            .menu_with_disabled(
                                "Find and Replace…",
                                Box::new(FindReplace),
                                !has_markdown,
                            )
                    })
                    .submenu("View", window, cx, move |m, _, _| {
                        m.menu_with_check("Sidebar", sidebar, Box::new(ToggleSidebar))
                            .menu_with_check_and_disabled(
                                "Word Wrap",
                                wraps == Some(true),
                                Box::new(ToggleWordWrap),
                                wraps.is_none(),
                            )
                            .separator()
                            .menu_with_disabled(
                                if split {
                                    "Move to Other Side"
                                } else {
                                    "Split Right"
                                },
                                Box::new(SplitRight),
                                !has_doc,
                            )
                            .menu_with_disabled("Join Sides", Box::new(JoinPanes), !split)
                            .separator()
                            .menu_with_disabled("Next Document", Box::new(NextTab), !has_doc)
                            .menu_with_disabled("Previous Document", Box::new(PrevTab), !has_doc)
                    })
                    .submenu("Theme", window, cx, move |m, window, cx| {
                        theme_menu(m, &current_theme, window, cx)
                    })
                    .menu("Settings…", Box::new(OpenSettings))
                    .separator()
                    .menu("About mdedit", Box::new(About))
                    .menu("Quit", Box::new(Quit))
            })
    }

    fn render_title_bar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let single = self.panes.len() == 1;
        let muted = cx.theme().muted_foreground;
        TitleBar::new()
            .on_close_window(|_, window, cx| window.dispatch_action(Box::new(Quit), cx))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(4.))
                    .pl(px(8.))
                    .min_w_0()
                    .flex_1()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(2.))
                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            .child(self.render_app_menu(cx))
                            .child(
                                Button::new("toggle-sidebar")
                                    .ghost()
                                    .small()
                                    .icon(if self.sidebar_open {
                                        IconName::PanelLeftClose
                                    } else {
                                        IconName::PanelLeftOpen
                                    })
                                    .tooltip("Toggle Sidebar")
                                    .on_click(|_, window, cx| {
                                        window.dispatch_action(Box::new(ToggleSidebar), cx)
                                    }),
                            ),
                    )
                    .when(single, |d| d.child(self.render_tab_strip(0, cx)))
                    .when(!single, |d| {
                        d.child(div().pl(px(8.)).text_sm().text_color(muted).child("mdedit"))
                    }),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .pr(px(4.))
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .child(
                        Button::new("command-palette")
                            .ghost()
                            .small()
                            .icon(IconName::Search)
                            .tooltip("Command Palette")
                            .on_click(|_, window, cx| {
                                window.dispatch_action(Box::new(CommandPalette), cx)
                            }),
                    )
                    .child(
                        Button::new("settings")
                            .ghost()
                            .small()
                            .icon(gpui_kit::assets::IconName::Settings)
                            .tooltip("Settings")
                            .on_click(|_, window, cx| {
                                window.dispatch_action(Box::new(OpenSettings), cx)
                            }),
                    )
                    .child(
                        Button::new("new-tab")
                            .ghost()
                            .small()
                            .icon(IconName::Plus)
                            .tooltip("New Document")
                            .on_click(|_, window, cx| {
                                window.dispatch_action(Box::new(NewFile), cx)
                            }),
                    ),
            )
    }

    fn render_welcome(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let (muted, hover, border) = (theme.muted_foreground, theme.accent, theme.border);
        let recent: Vec<(usize, String, String)> = AppState::prefs(cx)
            .recent
            .iter()
            .take(6)
            .enumerate()
            .map(|(ix, p)| {
                let (n, d) = recent_parts(p, 48);
                (ix, n, d)
            })
            .collect();
        let action_row = |id: &'static str,
                          icon: IconName,
                          label: &'static str,
                          keys: &'static str,
                          action: Box<dyn Action>| {
            div()
                .id(id)
                .flex()
                .items_center()
                .gap(px(10.))
                .px(px(10.))
                .py(px(7.))
                .rounded(px(6.))
                .cursor_pointer()
                .hover(move |s| s.bg(hover))
                .child(Icon::new(icon).small().text_color(muted))
                .child(div().flex_1().child(label))
                .child(div().text_xs().text_color(muted).child(keys))
                .on_click(move |_, window, cx| window.dispatch_action(action.boxed_clone(), cx))
        };
        let mod_key = if cfg!(target_os = "macos") {
            "⌘"
        } else {
            "Ctrl+"
        };
        div()
            .size_full()
            .flex()
            .items_center()
            .justify_center()
            .child(
                div()
                    .w(px(420.))
                    .flex()
                    .flex_col()
                    .gap(px(18.))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(2.))
                            .child(
                                div()
                                    .text_2xl()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .child("mdedit"),
                            )
                            .child(
                                div()
                                    .text_color(muted)
                                    .child("A quiet place to write Markdown."),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .child(action_row(
                                "w-new",
                                IconName::Plus,
                                "New Document",
                                leak(format!("{mod_key}N")),
                                Box::new(NewFile),
                            ))
                            .child(action_row(
                                "w-open",
                                IconName::File,
                                "Open…",
                                leak(format!("{mod_key}O")),
                                Box::new(Open),
                            ))
                            .child(action_row(
                                "w-folder",
                                IconName::FolderOpen,
                                "Open Folder…",
                                leak(format!("{mod_key}Shift+K")),
                                Box::new(OpenFolder),
                            )),
                    )
                    .when(!recent.is_empty(), |d| {
                        d.child(
                            div()
                                .flex()
                                .flex_col()
                                .gap(px(2.))
                                .pt(px(12.))
                                .border_t_1()
                                .border_color(border)
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(muted)
                                        .px(px(10.))
                                        .pb(px(4.))
                                        .child("RECENT"),
                                )
                                .children(recent.into_iter().map(|(ix, name, dir)| {
                                    div()
                                        .id(("w-recent", ix))
                                        .flex()
                                        .items_baseline()
                                        .gap(px(10.))
                                        .px(px(10.))
                                        .py(px(5.))
                                        .rounded(px(6.))
                                        .cursor_pointer()
                                        .hover(move |s| s.bg(hover))
                                        .child(div().flex_none().child(name))
                                        .child(
                                            div()
                                                .text_xs()
                                                .text_color(muted)
                                                .overflow_hidden()
                                                .text_ellipsis()
                                                .whitespace_nowrap()
                                                .child(dir),
                                        )
                                        .on_click(move |_, window, cx| {
                                            window.dispatch_action(Box::new(OpenRecent { ix }), cx)
                                        })
                                })),
                        )
                    }),
            )
    }

    fn render_pane(&self, ix: usize, cx: &mut Context<Self>) -> AnyElement {
        let split = self.panes.len() > 1;
        let theme = cx.theme();
        let (border, drop_bg) = (theme.border, theme.primary.opacity(0.08));
        let content = match self.panes[ix].active_doc() {
            Some(doc) => div()
                .flex_1()
                .min_h_0()
                .child(doc.clone())
                .into_any_element(),
            None => div()
                .flex_1()
                .min_h_0()
                .child(self.render_welcome(cx))
                .into_any_element(),
        };
        div()
            .id(("pane", ix))
            .size_full()
            .flex()
            .flex_col()
            .when(split && ix > 0, |d| d.border_l_1().border_color(border))
            .on_any_mouse_down(cx.listener(move |this, _, _, cx| {
                if this.active != ix {
                    this.active = ix;
                    this.sync_files(cx);
                    cx.notify();
                }
            }))
            .when(split, |d| {
                d.child(
                    div()
                        .h(px(36.))
                        .flex()
                        .items_center()
                        .px(px(6.))
                        .bg(cx.theme().tab_bar)
                        .border_b_1()
                        .border_color(border)
                        .child(self.render_tab_strip(ix, cx)),
                )
            })
            .drag_over::<DraggedTab>(move |s, _, _, _| s.bg(drop_bg))
            .on_drop(cx.listener(move |this, dragged: &DraggedTab, window, cx| {
                this.move_doc(dragged.doc.clone(), ix, None, window, cx);
            }))
            .child(content)
            .into_any_element()
    }

    fn render_panes(&self, cx: &mut Context<Self>) -> AnyElement {
        if self.panes.len() == 1 {
            return self.render_pane(0, cx);
        }
        let mut group = h_resizable(("panes", self.panes.len()));
        for ix in 0..self.panes.len() {
            group = group.child(resizable_panel().child(self.render_pane(ix, cx)));
        }
        group.into_any_element()
    }

    fn render_status_bar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let (muted, border, bg) = (
            theme.muted_foreground,
            theme.status_bar_border,
            theme.status_bar,
        );
        let doc = self.active_doc().cloned();
        let mode = doc
            .as_ref()
            .and_then(|d| d.read(cx).markdown().cloned())
            .map(|e| (e.read(cx).mode(), e));
        let segment_bg = cx.theme().secondary;
        let (path, facts, hex_mode, wraps) = match &doc {
            Some(doc) => {
                let d = doc.read(cx);
                let path = d
                    .path
                    .as_ref()
                    .map(|p| {
                        let (name, dir) = recent_parts(p, 80);
                        if dir.is_empty() {
                            name
                        } else {
                            format!("{dir}/{name}")
                        }
                    })
                    .unwrap_or_else(|| {
                        if d.is_settings() {
                            "Changes apply at once and are saved.".into()
                        } else {
                            "Not saved yet".into()
                        }
                    });
                let hex_mode = d.hex().map(|h| h.read(cx).overwrite);
                (path, d.status(cx), hex_mode, d.wraps())
            }
            None => (String::new(), Vec::new(), None, None),
        };
        div()
            .h(px(26.))
            .flex()
            .flex_none()
            .items_center()
            .justify_between()
            .gap(px(16.))
            .px(px(12.))
            .bg(bg)
            .border_t_1()
            .border_color(border)
            .text_xs()
            .text_color(muted)
            .child(
                div()
                    .overflow_hidden()
                    .text_ellipsis()
                    .whitespace_nowrap()
                    .child(path),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(14.))
                    .children(
                        facts
                            .into_iter()
                            .map(|f| div().whitespace_nowrap().child(f)),
                    )
                    .when_some(mode, |d, (current, editor)| {
                        d.child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(1.))
                                .p(px(1.))
                                .rounded(px(6.))
                                .bg(segment_bg)
                                .children([Mode::Rendered, Mode::Live, Mode::Source].map(|m| {
                                    let editor = editor.clone();
                                    let label = match m {
                                        Mode::Rendered => "Rendered",
                                        Mode::Live => "Live",
                                        Mode::Source => "Source",
                                    };
                                    Button::new(label)
                                        .xsmall()
                                        .label(label)
                                        .map(|b| if m == current { b.outline() } else { b.ghost() })
                                        .on_click(move |_, _, cx| {
                                            editor.update(cx, |e, cx| e.set_mode(m, cx));
                                            AppState::update_prefs(cx, |p| p.mode = m);
                                        })
                                })),
                        )
                    })
                    .when_some(hex_mode, |d, overwrite| {
                        d.child(
                            Button::new("hex-mode")
                                .ghost()
                                .xsmall()
                                .label(if overwrite { "OVR" } else { "INS" })
                                .tooltip("Overwrite / insert (Insert)")
                                .on_click(|_, window, cx| {
                                    window.dispatch_action(Box::new(ToggleHexOverwrite), cx)
                                }),
                        )
                    })
                    .when_some(wraps, |d, on| {
                        d.child(
                            Button::new("word-wrap")
                                .xsmall()
                                .label("Wrap")
                                .map(|b| if on { b.outline() } else { b.ghost() })
                                .tooltip(if on {
                                    "Long lines wrap: click to stop (Alt+Z)"
                                } else {
                                    "Long lines run on: click to wrap them (Alt+Z)"
                                })
                                .on_click(|_, window, cx| {
                                    window.dispatch_action(Box::new(ToggleWordWrap), cx)
                                }),
                        )
                    }),
            )
    }
}

impl Workspace {
    /// The active tab's signed PDF, if it is one.
    fn signed_pdf(&self, cx: &App) -> Option<Entity<PdfView>> {
        let pdf = self.active_doc()?.read(cx).pdf()?.clone();
        (!pdf.read(cx).signatures().is_empty()).then_some(pdf)
    }

    /// The list for the Signatures tab, made for the active PDF.
    fn signature_list(&mut self, cx: &mut Context<Self>) -> Option<Entity<SignatureList>> {
        let Some(pdf) = self.signed_pdf(cx) else {
            self.signature_list = None;
            return None;
        };
        if let Some((of, list)) = &self.signature_list
            && of.upgrade().is_some_and(|of| of == pdf)
        {
            return Some(list.clone());
        }
        let list = cx.new(|cx| SignatureList::new(&pdf, cx));
        self.signature_list = Some((pdf.downgrade(), list.clone()));
        Some(list)
    }

    /// The tab shown: Signatures only while a signed PDF is active.
    fn shown_sidebar_tab(&self, signed: bool) -> SidebarTab {
        match self.sidebar_tab {
            SidebarTab::Signatures if !signed => SidebarTab::Backlinks,
            SidebarTab::Backlinks if signed => SidebarTab::Signatures,
            t => t,
        }
    }

    fn render_sidebar_tabs(&self, signed: bool, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let (fg, muted, active_bg) = (theme.foreground, theme.muted_foreground, theme.background);
        let tab = |id: &'static str,
                   label: &'static str,
                   which: SidebarTab,
                   current: SidebarTab,
                   cx: &mut Context<Self>| {
            let on = which == current;
            div()
                .id(id)
                .flex_1()
                .flex()
                .justify_center()
                .py(px(3.))
                .rounded(px(5.))
                .text_xs()
                .font_weight(FontWeight::MEDIUM)
                .cursor_pointer()
                .text_color(if on { fg } else { muted })
                .when(on, |d| d.bg(active_bg).shadow_xs())
                .child(label)
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.sidebar_tab = which;
                    cx.notify();
                }))
        };
        let current = self.shown_sidebar_tab(signed);
        let (third, third_label, third_id) = if signed {
            (SidebarTab::Signatures, "Signatures", "tab-signatures")
        } else {
            (SidebarTab::Backlinks, "Backlinks", "tab-backlinks")
        };
        div()
            .flex()
            .gap(px(2.))
            .mx(px(10.))
            .mt(px(10.))
            .mb(px(2.))
            .p(px(2.))
            .rounded(px(7.))
            .bg(theme.secondary)
            .child(tab("tab-files", "Files", SidebarTab::Files, current, cx))
            .child(tab(
                "tab-outline",
                "Outline",
                SidebarTab::Outline,
                current,
                cx,
            ))
            .child(tab(third_id, third_label, third, current, cx))
    }

    /// The active document's headings; the one the caret is under is
    /// marked, and a click goes there.
    fn render_outline(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let (muted, fg, hover, active_bg) = (
            theme.muted_foreground,
            theme.foreground,
            theme.sidebar_accent,
            theme.list_active,
        );
        let editor = self
            .active_doc()
            .and_then(|d| d.read(cx).markdown().cloned());
        let Some(editor) = editor else {
            return div()
                .p(px(14.))
                .text_xs()
                .text_color(muted)
                .child("Open a Markdown document to see its outline.")
                .into_any_element();
        };
        let e = editor.read(cx);
        let syntax = e.syntax();
        let caret_line = syntax.line_at(e.selection().head);
        let headings: Vec<_> = syntax
            .headings
            .iter()
            .map(|h| {
                (
                    h.level,
                    h.text.clone(),
                    syntax.lines[h.line].range.start,
                    h.line,
                )
            })
            .collect();
        if headings.is_empty() {
            return div()
                .p(px(14.))
                .text_xs()
                .text_color(muted)
                .child("No headings yet. Start a line with # to add one.")
                .into_any_element();
        }
        let current = headings
            .iter()
            .rposition(|(_, _, _, line)| *line <= caret_line);
        let top = headings.iter().map(|h| h.0).min().unwrap_or(1);
        // Only the visible headings are built: a long document's outline
        // was most of the cost of a keystroke.
        let count = headings.len();
        let headings = std::rc::Rc::new(headings);
        div()
            .size_full()
            .py(px(6.))
            .text_sm()
            .child(
                uniform_list("outline", count, move |range, _, _| {
                    range
                        .map(|i| {
                            let (level, text, start, _) = headings[i].clone();
                            let editor = editor.clone();
                            div()
                                .id(("heading", i))
                                .mx(px(6.))
                                .pl(px(10. + (level - top) as f32 * 14.))
                                .pr(px(8.))
                                .py(px(4.))
                                .rounded(px(5.))
                                .cursor_pointer()
                                .overflow_hidden()
                                .text_ellipsis()
                                .whitespace_nowrap()
                                .text_color(if level <= top { fg } else { muted })
                                .when(level <= top, |d| d.font_weight(FontWeight::MEDIUM))
                                .hover(|s| s.bg(hover))
                                .when(current == Some(i), |d| d.bg(active_bg).text_color(fg))
                                .child(if text.is_empty() {
                                    "Untitled heading".to_string()
                                } else {
                                    text
                                })
                                .on_click(move |_, window, cx| {
                                    editor.update(cx, |e, cx| e.reveal_offset(start, window, cx));
                                })
                        })
                        .collect()
                })
                .size_full(),
            )
            .into_any_element()
    }
}

impl Workspace {
    /// The notes in the open folder that link to the active document, each
    /// link with its line; a click opens the note there.
    fn render_backlinks(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let (muted, fg, hover) = (
            theme.muted_foreground,
            theme.foreground,
            theme.sidebar_accent,
        );
        let note = |msg: &'static str| {
            div()
                .p(px(14.))
                .text_xs()
                .text_color(muted)
                .child(msg)
                .into_any_element()
        };
        let Some(root) = self.files.read(cx).root().map(Path::to_path_buf) else {
            return note("Open a folder to see which notes in it link here.");
        };
        let doc = self.active_doc().map(|d| d.read(cx));
        let Some(doc) = doc.filter(|d| d.markdown().is_some()) else {
            return note("Open a Markdown document to see what links to it.");
        };
        let Some(path) = doc.path.clone() else {
            return note("Save the document to see what links to it.");
        };
        let Some(scan) = crate::scan::get(&root, cx) else {
            return note("Looking through the folder…");
        };
        let links: Vec<(PathBuf, String, usize, String)> = scan
            .backlinks(&path)
            .into_iter()
            .map(|(n, l)| {
                let name = n
                    .path
                    .file_stem()
                    .map_or(String::new(), |s| s.to_string_lossy().to_string());
                (n.path.clone(), name, l.line, l.text.clone())
            })
            .collect();
        if links.is_empty() {
            return note("No notes in the folder link here yet.");
        }
        let count = links.len();
        div()
            .id("backlinks")
            .size_full()
            .overflow_y_scroll()
            .py(px(6.))
            .child(
                div()
                    .px(px(16.))
                    .pb(px(4.))
                    .text_xs()
                    .text_color(muted)
                    .child(if count == 1 {
                        "1 link to this note".to_string()
                    } else {
                        format!("{count} links to this note")
                    }),
            )
            .children(
                links
                    .into_iter()
                    .enumerate()
                    .map(|(i, (path, name, line, text))| {
                        div()
                            .id(("backlink", i))
                            .mx(px(6.))
                            .px(px(10.))
                            .py(px(5.))
                            .rounded(px(5.))
                            .cursor_pointer()
                            .hover(|s| s.bg(hover))
                            .child(
                                div()
                                    .text_sm()
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(fg)
                                    .truncate()
                                    .child(name),
                            )
                            .child(div().text_xs().text_color(muted).line_clamp(2).child(text))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.open_at(path.clone(), line, window, cx);
                            }))
                    }),
            )
            .into_any_element()
    }
}

/// The Theme submenu: Match System, then a submenu per family.
fn theme_menu(
    menu: PopupMenu,
    current: &str,
    window: &mut Window,
    cx: &mut Context<PopupMenu>,
) -> PopupMenu {
    let mut menu = menu
        .menu_with_check(
            "Match System",
            current.is_empty(),
            Box::new(SetTheme { id: "".into() }),
        )
        .separator();
    for (family, items) in themes::FAMILIES {
        let current = current.to_string();
        let in_family = items.iter().any(|(id, _)| *id == current);
        menu = menu.submenu(
            if in_family {
                format!("{family} ✓")
            } else {
                family.to_string()
            },
            window,
            cx,
            move |mut m, _, _| {
                for (id, label) in *items {
                    m = m.menu_with_check(
                        *label,
                        *id == current,
                        Box::new(SetTheme { id: (*id).into() }),
                    );
                }
                m
            },
        );
    }
    menu
}

/// Shortcut labels live as long as the app; leaking six short strings once
/// keeps the welcome rows' builder simple.
fn leak(s: String) -> &'static str {
    Box::leak(s.into_boxed_str())
}

impl Focusable for Workspace {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl Render for Workspace {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        window.set_window_title(&self.window_title(cx));
        let sidebar_width = self.sidebar_width_in(window);
        let signatures = self.signature_list(cx);
        let shown_tab = self.shown_sidebar_tab(signatures.is_some());
        let theme = cx.theme();
        let (bg, fg, sidebar_bg, border, drop_bg) = (
            theme.background,
            theme.foreground,
            theme.sidebar,
            theme.sidebar_border,
            theme.primary.opacity(0.06),
        );
        div()
            .key_context("Workspace")
            .track_focus(&self.focus)
            .on_action(cx.listener(Self::new_file))
            .on_action(cx.listener(Self::open))
            .on_action(cx.listener(Self::open_folder))
            .on_action(cx.listener(Self::close_folder))
            .on_action(cx.listener(Self::command_palette))
            .on_action(cx.listener(Self::import_html))
            .on_action(cx.listener(Self::import_word))
            .on_action(cx.listener(Self::export_html))
            .on_action(cx.listener(Self::export_pdf))
            .on_action(cx.listener(Self::print))
            .on_action(cx.listener(Self::quick_open))
            .on_action(cx.listener(Self::open_recent))
            .on_action(cx.listener(Self::clear_recent))
            .on_action(cx.listener(Self::save))
            .on_action(cx.listener(Self::save_as))
            .on_action(cx.listener(Self::close_tab))
            .on_action(cx.listener(Self::close_other_tabs))
            .on_action(cx.listener(Self::close_all_tabs))
            .on_action(cx.listener(Self::quit))
            .on_action(cx.listener(Self::toggle_sidebar))
            .on_action(cx.listener(Self::split_right))
            .on_action(cx.listener(Self::join_panes))
            .on_action(cx.listener(Self::next_tab))
            .on_action(cx.listener(Self::prev_tab))
            .on_action(cx.listener(Self::reveal))
            .on_action(cx.listener(Self::set_theme))
            .on_action(cx.listener(Self::about))
            .on_action(cx.listener(Self::open_settings))
            .on_action(cx.listener(Self::prefs_changed))
            .on_action(cx.listener(Self::toggle_hex_overwrite))
            .on_action(cx.listener(Self::toggle_word_wrap))
            .drag_over::<ExternalPaths>(move |s, _, _, _| s.bg(drop_bg))
            .on_drop(cx.listener(|this, paths: &ExternalPaths, window, cx| {
                this.open_paths(paths.paths().to_vec(), window, cx);
            }))
            .size_full()
            .flex()
            .flex_col()
            .bg(bg)
            .text_color(fg)
            .child(self.render_title_bar(cx))
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .when(self.sidebar_resizing, |d| d.cursor_col_resize())
                    .on_drag_move(
                        cx.listener(|this, e: &DragMoveEvent<SidebarResize>, _, cx| {
                            let room = f32::from(e.bounds.size.width) - PANES_MIN;
                            let width = f32::from(e.event.position.x - e.bounds.left());
                            this.sidebar_width = width.min(room).max(SIDEBAR_MIN).round();
                            this.sidebar_resizing = true;
                            cx.notify();
                        }),
                    )
                    .when(self.sidebar_open, |d| {
                        d.child(
                            div()
                                .relative()
                                .w(px(sidebar_width))
                                .flex_none()
                                .h_full()
                                .bg(sidebar_bg)
                                .border_r_1()
                                .border_color(border)
                                .flex()
                                .flex_col()
                                .child(self.render_sidebar_tabs(signatures.is_some(), cx))
                                .child(
                                    div().flex_1().min_h_0().child(match shown_tab {
                                        SidebarTab::Files => self.files.clone().into_any_element(),
                                        SidebarTab::Outline => {
                                            self.render_outline(cx).into_any_element()
                                        }
                                        SidebarTab::Backlinks => {
                                            self.render_backlinks(cx).into_any_element()
                                        }
                                        SidebarTab::Signatures => signatures
                                            .clone()
                                            .map(|l| l.into_any_element())
                                            .unwrap_or_else(|| div().into_any_element()),
                                    }),
                                )
                                .child(self.render_sidebar_handle(cx)),
                        )
                    })
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .h_full()
                            .child(self.render_panes(cx)),
                    ),
            )
            .child(self.render_status_bar(cx))
            .when_some(self.viewer.as_ref(), |d, (v, _, _)| d.child(v.clone()))
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use gpui_kit::test::TestWindowExt as _;
    use gpui_kit::{
        AnyWindowHandle, AppContext as _, Bounds, Entity, Point, TestAppContext, WindowBounds,
        WindowOptions, px, size,
    };

    use super::{Answer, DiskChoice, Pending, Workspace};
    use crate::actions::*;
    use crate::state::AppState;

    fn setup(cx: &mut TestAppContext) -> (AnyWindowHandle, Entity<Workspace>) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            AppState::init_ephemeral(cx);
            crate::actions::bind_keys(cx);
        });
        let (_tx, rx) = async_channel::unbounded();
        let (handle, ws) = cx.update(|cx| {
            gpui_kit::open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(Bounds {
                        origin: Point::default(),
                        size: size(px(1000.), px(700.)),
                    })),
                    ..Default::default()
                },
                cx,
                move |window, cx| cx.new(|cx| Workspace::new(vec![], rx, window, cx)),
            )
            .expect("open the test window")
        });
        cx.run_until_parked();
        (handle, ws)
    }

    fn act(cx: &mut TestAppContext, handle: AnyWindowHandle, action: impl gpui_kit::Action) {
        cx.update_window(handle, |_, window, cx| {
            window.dispatch_action(Box::new(action), cx)
        })
        .unwrap();
        cx.run_until_parked();
    }

    fn tabs(cx: &mut TestAppContext, ws: &Entity<Workspace>) -> Vec<Vec<String>> {
        ws.read_with(cx, |ws, cx| {
            ws.panes
                .iter()
                .map(|p| p.tabs.iter().map(|d| d.read(cx).name()).collect())
                .collect()
        })
    }

    fn type_into_active(
        cx: &mut TestAppContext,
        handle: AnyWindowHandle,
        _ws: &Entity<Workspace>,
        text: &str,
    ) {
        cx.update_window(handle, |_, window, cx| {
            window.render_frame(cx);
            window.input(text, cx);
        })
        .unwrap();
        cx.run_until_parked();
    }

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("mdedit-ws-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[gpui_kit::test]
    fn new_documents_are_numbered_and_split_and_join(cx: &mut TestAppContext) {
        let (h, ws) = setup(cx);
        act(cx, h, NewFile);
        act(cx, h, NewFile);
        act(cx, h, NewFile);
        assert_eq!(
            tabs(cx, &ws),
            vec![vec!["Untitled", "Untitled 2", "Untitled 3"]]
        );

        act(cx, h, SplitRight);
        assert_eq!(
            tabs(cx, &ws),
            vec![vec!["Untitled", "Untitled 2"], vec!["Untitled 3"]]
        );
        // Split again: the lone tab moves back to the other side, which
        // folds the emptied pane away.
        act(cx, h, SplitRight);
        assert_eq!(tabs(cx, &ws).len(), 1);

        act(cx, h, SplitRight);
        act(cx, h, JoinPanes);
        assert_eq!(
            tabs(cx, &ws),
            vec![vec!["Untitled", "Untitled 2", "Untitled 3"]]
        );

        act(cx, h, CloseTab);
        assert_eq!(tabs(cx, &ws)[0].len(), 2);
        // The freed number is reused.
        act(cx, h, NewFile);
        assert!(tabs(cx, &ws)[0].contains(&"Untitled 3".to_string()));
    }

    #[gpui_kit::test]
    fn shortcuts_reach_the_workspace(cx: &mut TestAppContext) {
        let (h, ws) = setup(cx);
        cx.update_window(h, |_, window, cx| {
            window.press("ctrl-n", cx);
            window.press("ctrl-n", cx);
        })
        .unwrap();
        cx.run_until_parked();
        assert_eq!(tabs(cx, &ws)[0].len(), 2);
        // From inside the editor too, where the focus now is.
        cx.update_window(h, |_, window, cx| window.press("ctrl-w", cx))
            .unwrap();
        cx.run_until_parked();
        assert_eq!(tabs(cx, &ws)[0].len(), 1);
        let open = cx.update(|cx| AppState::prefs(cx).sidebar_open);
        cx.update_window(h, |_, window, cx| window.press("ctrl-shift-l", cx))
            .unwrap();
        cx.run_until_parked();
        assert_eq!(ws.read_with(cx, |ws, _| ws.sidebar_open), !open);
    }

    #[gpui_kit::test]
    fn settings_open_once_and_apply_at_once(cx: &mut TestAppContext) {
        let (h, ws) = setup(cx);
        act(cx, h, NewFile);
        for _ in 0..2 {
            cx.update_window(h, |_, window, cx| window.press("ctrl-,", cx))
                .unwrap();
            cx.run_until_parked();
        }
        assert_eq!(tabs(cx, &ws), vec![vec!["Untitled", "Settings"]]);

        cx.update_window(h, |_, window, cx| {
            window.render_frame(cx);
            window.click("theme-apple-dark", cx);
        })
        .unwrap();
        cx.run_until_parked();
        assert_eq!(
            cx.update(|cx| AppState::prefs(cx).theme.clone()),
            "apple-dark"
        );

        // The style cards are further down the page.
        cx.update_window(h, |_, window, cx| {
            window.scroll(
                "theme-apple-dark",
                gpui_kit::ScrollDelta::Pixels(gpui_kit::point(px(0.), px(-900.))),
                cx,
            );
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(h, |_, window, cx| {
            window.render_frame(cx);
            window.click("style-Manuscript", cx);
        })
        .unwrap();
        cx.run_until_parked();
        assert_eq!(
            cx.update(|cx| AppState::prefs(cx).style),
            mdedit_core::prefs::Style::Manuscript
        );
        // The open document took the new typography without being touched.
        let font = ws.read_with(cx, |ws, cx| {
            let doc = ws.panes[0].tabs[0].read(cx);
            doc.markdown().unwrap().read(cx).style().font.clone()
        });
        assert_eq!(font.as_ref(), crate::theme::SERIF_FONT);
    }

    #[gpui_kit::test]
    fn find_steps_through_matches_and_escape_closes(cx: &mut TestAppContext) {
        let (h, ws) = setup(cx);
        act(cx, h, NewFile);
        type_into_active(cx, h, &ws, "cat hat cat");
        let editor = ws.read_with(cx, |ws, cx| {
            ws.active_doc()
                .unwrap()
                .read(cx)
                .markdown()
                .cloned()
                .unwrap()
        });
        cx.update_window(h, |_, window, cx| {
            window.press("ctrl-home", cx);
            window.render_frame(cx);
            window.press("ctrl-f", cx);
            window.render_frame(cx);
            window.input("cat", cx);
            window.render_frame(cx);
            window.press("enter", cx);
        })
        .unwrap();
        cx.run_until_parked();
        let sel = editor.read_with(cx, |e, _| e.selection().range());
        assert_eq!(sel, 8..11, "Enter goes to the next match after the caret's");
        cx.update_window(h, |_, window, cx| {
            window.render_frame(cx);
            window.press("escape", cx);
        })
        .unwrap();
        cx.run_until_parked();
        assert!(
            editor.read_with(cx, |e, _| e.find.is_none()),
            "Escape closes it"
        );
    }

    #[gpui_kit::test]
    fn the_palette_runs_commands_on_the_editor(cx: &mut TestAppContext) {
        let (h, ws) = setup(cx);
        act(cx, h, NewFile);
        type_into_active(cx, h, &ws, "word");
        cx.update_window(h, |_, window, cx| {
            window.render_frame(cx);
            window.press("ctrl-a", cx);
            window.press("ctrl-shift-p", cx);
            window.render_frame(cx);
            window.render_frame(cx);
            window.input("Bold", cx);
        })
        .unwrap();
        // The palette filters in the background.
        cx.run_until_parked();
        cx.update_window(h, |_, window, cx| {
            window.render_frame(cx);
            window.press("enter", cx);
        })
        .unwrap();
        cx.run_until_parked();
        let text = ws.read_with(cx, |ws, cx| {
            let doc = ws.active_doc().unwrap().read(cx);
            doc.markdown().unwrap().read(cx).text().to_string()
        });
        assert_eq!(text, "**word**");
        assert_eq!(tabs(cx, &ws)[0].len(), 1);
    }

    #[gpui_kit::test]
    fn backlinks_list_and_follow_the_notes_linking_here(cx: &mut TestAppContext) {
        let (h, ws) = setup(cx);
        let dir = scratch("backlinks");
        std::fs::write(dir.join("Target.md"), "# Target\n").unwrap();
        std::fs::write(dir.join("one.md"), "intro\n\nsee [[Target]] here\n").unwrap();
        std::fs::write(dir.join("two.md"), "nothing\n").unwrap();
        let (d, target) = (dir.clone(), dir.join("Target.md"));
        cx.update_window(h, |_, window, cx| {
            ws.update(cx, |ws, cx| {
                ws.set_folder(Some(d), cx);
                ws.open_paths(vec![target], window, cx);
            })
        })
        .unwrap();
        cx.run_until_parked();
        let root = mdedit_core::project::canonical(&dir);
        cx.update(|cx| crate::scan::get(&root, cx));
        cx.run_until_parked();
        let scan = cx
            .update(|cx| crate::scan::get(&root, cx))
            .expect("scanned");
        let found = scan.backlinks(&mdedit_core::project::canonical(&dir.join("Target.md")));
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].1.line, 2);
        // Following one opens its note with the caret on the link's line.
        let one = dir.join("one.md");
        cx.update_window(h, |_, window, cx| {
            ws.update(cx, |ws, cx| ws.open_at(one, 2, window, cx))
        })
        .unwrap();
        cx.run_until_parked();
        let doc = ws.read_with(cx, |ws, _| ws.active_doc().cloned().unwrap());
        assert!(doc.read_with(cx, |d, _| {
            d.path.as_ref().is_some_and(|p| p.ends_with("one.md"))
        }));
        let editor = doc.read_with(cx, |d, _| d.markdown().cloned().unwrap());
        assert_eq!(editor.read_with(cx, |e, _| e.selection().head), 7);
    }

    #[gpui_kit::test]
    fn a_signed_pdf_lists_its_signatures_in_the_sidebar(cx: &mut TestAppContext) {
        let (h, ws) = setup(cx);
        let dir = scratch("signed");
        let signed = dir.join("signed.pdf");
        let plain = dir.join("plain.pdf");
        std::fs::write(
            &signed,
            crate::pdf_view::tests::signed_fixture("signed-rsa.pdf"),
        )
        .unwrap();
        std::fs::write(&plain, crate::pdf_view::tests::sample_pdf()).unwrap();
        cx.update_window(h, |_, window, cx| {
            ws.update(cx, |ws, cx| ws.open_paths(vec![signed.clone()], window, cx))
        })
        .unwrap();
        cx.run_until_parked();
        let doc = ws.read_with(cx, |ws, _| ws.active_doc().cloned().unwrap());
        let pdf = doc.read_with(cx, |d, _| d.pdf().cloned()).unwrap();
        // Details: the sidebar opens on the signatures.
        ws.update(cx, |ws, cx| {
            ws.sidebar_open = false;
            cx.notify()
        });
        pdf.update(cx, |_, cx| {
            cx.emit(crate::pdf_view::PdfEvent::ShowSignatures)
        });
        cx.run_until_parked();
        ws.read_with(cx, |ws, cx| {
            assert!(ws.sidebar_open);
            assert!(ws.signed_pdf(cx).is_some());
            assert!(ws.shown_sidebar_tab(true) == super::SidebarTab::Signatures);
            assert!(ws.signature_list.is_some(), "made when drawn");
        });

        // An unsigned PDF has no such tab: Backlinks is back in its place.
        cx.update_window(h, |_, window, cx| {
            ws.update(cx, |ws, cx| ws.open_paths(vec![plain.clone()], window, cx))
        })
        .unwrap();
        cx.run_until_parked();
        ws.read_with(cx, |ws, cx| {
            assert!(ws.signed_pdf(cx).is_none());
            assert!(ws.shown_sidebar_tab(false) == super::SidebarTab::Backlinks);
            assert!(ws.signature_list.is_none());
        });
    }

    #[gpui_kit::test]
    fn signing_with_a_digital_id_writes_the_signed_file(cx: &mut TestAppContext) {
        use mdedit_core::pdf::{Check, Document};
        let (h, ws) = setup(cx);
        let dir = scratch("sign");
        let path = dir.join("form.pdf");
        std::fs::write(&path, crate::pdf_view::tests::sample_pdf()).unwrap();
        crate::pdf_view::tests::digital_id(cx, "Disk Signer");
        cx.update_window(h, |_, window, cx| {
            ws.update(cx, |ws, cx| ws.open_paths(vec![path.clone()], window, cx))
        })
        .unwrap();
        cx.run_until_parked();
        let doc = ws.read_with(cx, |ws, _| ws.active_doc().cloned().unwrap());
        let pdf = doc.read_with(cx, |d, _| d.pdf().cloned()).unwrap();
        let sign = |cx: &mut TestAppContext, pdf: &Entity<crate::pdf_view::PdfView>| {
            cx.update_window(h, |_, window, cx| {
                pdf.update(cx, |p, cx| {
                    p.sign_box(0, [100., 100., 320., 166.], window, cx);
                    p.fill_sign_dialog("password1", false, false, window, cx);
                    p.sign_now(false, cx);
                })
            })
            .unwrap();
            cx.run_until_parked();
        };

        // Changed on disk meanwhile: not signed, and the tab says so.
        let mut theirs = crate::pdf_view::tests::sample_pdf();
        theirs.extend_from_slice(b"\n% theirs\n");
        std::fs::write(&path, &theirs).unwrap();
        sign(cx, &pdf);
        assert_eq!(std::fs::read(&path).unwrap(), theirs, "left alone");
        assert!(doc.read_with(cx, |d, _| d.stale));
        assert!(!pdf.read_with(cx, |p, _| p.signing_pending()));

        // Taken from disk: signed and saved in place.
        cx.update_window(h, |_, window, cx| {
            ws.update(cx, |ws, cx| {
                ws.resolve_disk(doc.clone(), DiskChoice::Reload, window, cx)
            })
        })
        .unwrap();
        cx.run_until_parked();
        // A fresh viewer on what's on disk now.
        let pdf = doc.read_with(cx, |d, _| d.pdf().cloned()).unwrap();
        assert_eq!(pdf.read_with(cx, |p, _| p.byte_len()), theirs.len());
        sign(cx, &pdf);
        let on_disk = std::fs::read(&path).unwrap();
        assert!(on_disk.starts_with(&theirs), "appended to");
        let signed = Document::open(std::sync::Arc::new(on_disk.clone()), "").unwrap();
        let sigs = signed.signatures(&on_disk);
        assert_eq!(sigs.len(), 1);
        assert_eq!(sigs[0].check, Check::Valid);
        assert!(!doc.read_with(cx, |d, _| d.is_dirty() || d.stale));
        assert_eq!(pdf.read_with(cx, |p, _| p.signatures().len()), 1);
        // Its own write isn't news.
        let watch = ws.read_with(cx, |ws, _| ws.watch.clone());
        watch.check_all();
        cx.run_until_parked();
        assert!(!doc.read_with(cx, |d, _| d.stale));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[gpui_kit::test]
    fn a_pdf_opens_in_the_viewer_and_follows_the_disk(cx: &mut TestAppContext) {
        let (h, ws) = setup(cx);
        let dir = scratch("pdf");
        let path = dir.join("paper.pdf");
        std::fs::write(&path, crate::pdf_view::tests::sample_pdf()).unwrap();
        cx.update_window(h, |_, window, cx| {
            ws.update(cx, |ws, cx| ws.open_paths(vec![path.clone()], window, cx))
        })
        .unwrap();
        cx.run_until_parked();
        let doc = ws.read_with(cx, |ws, _| ws.active_doc().cloned().unwrap());
        let pdf = doc
            .read_with(cx, |d, _| d.pdf().cloned())
            .expect("a PDF tab");
        assert_eq!(pdf.read_with(cx, |p, _| p.page_count()), Some(3));
        let status = doc.read_with(cx, |d, cx| d.status(cx));
        assert!(status.iter().any(|s| s == "3 pages"), "{status:?}");

        // Rewritten on disk (a build, say): shown at once, no question.
        let mut bigger = crate::pdf_view::tests::sample_pdf();
        bigger.extend_from_slice(b"\n% rebuilt\n");
        std::fs::write(&path, &bigger).unwrap();
        let watch = ws.read_with(cx, |ws, _| ws.watch.clone());
        watch.check_all();
        cx.run_until_parked();
        assert!(!doc.read_with(cx, |d, _| d.stale), "no banner for a viewer");
        assert_eq!(pdf.read_with(cx, |p, _| p.byte_len()), bigger.len());

        // Added to: modified, and saving writes the addition into the file.
        use mdedit_core::pdf::{Document, Item, Kind};
        pdf.update(cx, |p, cx| {
            p.add_item(Item::new(0, Kind::Tick, (100., 100.), 16.), cx)
        });
        cx.run_until_parked();
        assert!(doc.read_with(cx, |d, _| d.is_dirty() && d.can_save()));
        cx.update_window(h, |_, window, cx| {
            ws.update(cx, |ws, cx| ws.save(&Save, window, cx))
        })
        .unwrap();
        cx.run_until_parked();
        assert!(!doc.read_with(cx, |d, _| d.is_dirty()));
        let on_disk = std::fs::read(&path).unwrap();
        assert!(on_disk.starts_with(&bigger));
        let saved = Document::open(std::sync::Arc::new(on_disk), "").unwrap();
        assert_eq!(saved.items().len(), 1);
        // Its own write isn't news.
        watch.check_all();
        cx.run_until_parked();
        assert!(!doc.read_with(cx, |d, _| d.stale));

        // Changed on disk while it has additions: it asks, as any tab would.
        pdf.update(cx, |p, cx| {
            p.add_item(Item::new(0, Kind::Cross, (200., 100.), 16.), cx)
        });
        std::fs::write(&path, crate::pdf_view::tests::sample_pdf()).unwrap();
        watch.check_all();
        cx.run_until_parked();
        assert!(
            doc.read_with(cx, |d, _| d.stale),
            "the banner, not a reload"
        );
        assert_eq!(pdf.read_with(cx, |p, _| p.items_len()), 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[gpui_kit::test]
    fn outside_changes_are_noticed_and_merged(cx: &mut TestAppContext) {
        let (h, ws) = setup(cx);
        let dir = scratch("disk");
        let path = dir.join("n.md");
        std::fs::write(&path, "one\ntwo\nthree\n").unwrap();
        cx.update_window(h, |_, window, cx| {
            ws.update(cx, |ws, cx| ws.open_paths(vec![path.clone()], window, cx))
        })
        .unwrap();
        cx.run_until_parked();
        let doc = ws.read_with(cx, |ws, _| ws.active_doc().cloned().unwrap());
        let editor = doc.read_with(cx, |d, _| d.markdown().cloned().unwrap());
        // Our change at the top; someone else's at the bottom.
        editor.update(cx, |e, cx| e.set_text("ONE\ntwo\nthree\n".into(), cx));
        // A different size, so the change shows even within one tick of the
        // filesystem's coarse clock.
        std::fs::write(&path, "one\ntwo\nTHREE!\n").unwrap();
        let watch = ws.read_with(cx, |ws, _| ws.watch.clone());
        watch.check_all();
        cx.run_until_parked();
        assert!(doc.read_with(cx, |d, _| d.stale), "the change is noticed");

        // Saving now would lose their change: it doesn't happen.
        act(cx, h, Save);
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "one\ntwo\nTHREE!\n"
        );

        cx.update_window(h, |_, window, cx| {
            ws.update(cx, |ws, cx| {
                ws.resolve_disk(doc.clone(), DiskChoice::Merge, window, cx)
            })
        })
        .unwrap();
        cx.run_until_parked();
        assert_eq!(
            editor.read_with(cx, |e, _| e.text().to_string()),
            "ONE\ntwo\nTHREE!\n"
        );
        assert!(!doc.read_with(cx, |d, _| d.stale));
        assert!(
            doc.read_with(cx, |d, _| d.is_dirty()),
            "the merge isn't saved yet"
        );
        act(cx, h, Save);
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "ONE\ntwo\nTHREE!\n"
        );

        // A rewrite with the same bytes is not news.
        std::fs::write(&path, "ONE\ntwo\nTHREE!\n").unwrap();
        watch.check_all();
        cx.run_until_parked();
        assert!(!doc.read_with(cx, |d, _| d.stale));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Typing into a 10,000-line document, a whole frame per keystroke.
    /// Run it optimised: `cargo test --release -p mdedit -- --ignored typing_stays`.
    #[gpui_kit::test]
    #[ignore]
    fn typing_stays_quick_in_a_long_document(cx: &mut TestAppContext) {
        let chunk = "## Section\n\nA paragraph with **bold**, *italic*, `code` and a [link](https://x.y)\nthat runs onto a second line.\n\n- a bullet\n- another\n  - nested\n1. first\n- [ ] a task\n\n> A quote.\n\n| A | B |\n|---|--:|\n| a | 1 |\n\n```rust\nfn main() {}\n```\n\n";
        let mut text = String::from("# Long\n\n");
        while text.lines().count() < 10_000 {
            text.push_str(chunk);
        }
        let (h, ws) = setup(cx);
        let dir = scratch("perf");
        std::fs::write(dir.join("long.md"), &text).unwrap();
        cx.update_window(h, |_, window, cx| {
            ws.update(cx, |ws, cx| {
                ws.open_paths(vec![dir.join("long.md")], window, cx)
            })
        })
        .unwrap();
        cx.run_until_parked();
        let editor = ws.read_with(cx, |ws, cx| {
            ws.active_doc()
                .unwrap()
                .read(cx)
                .markdown()
                .unwrap()
                .clone()
        });
        let mid = text[..text.len() / 2].rfind("A paragraph").unwrap();
        cx.update_window(h, |_, window, cx| {
            editor.update(cx, |e, cx| e.reveal_offset(mid, window, cx));
            window.render_frame(cx);
        })
        .unwrap();
        cx.run_until_parked();

        let mut times = Vec::new();
        for _ in 0..40 {
            let t = std::time::Instant::now();
            cx.update_window(h, |_, window, cx| {
                window.input("x", cx);
                window.render_frame(cx);
            })
            .unwrap();
            cx.run_until_parked();
            times.push(t.elapsed().as_secs_f64() * 1000.);
        }
        times.sort_by(f64::total_cmp);
        let median = times[times.len() / 2];
        let worst = times[times.len() - 1];
        eprintln!("10k lines: keystroke + frame median {median:.1} ms, worst {worst:.1} ms");
        assert!(editor.read_with(cx, |e, _| e.text().matches('x').count() >= 40));
        let _ = std::fs::remove_dir_all(&dir);
        // A 60 Hz frame is 16.7 ms; leave room for the platform's share.
        assert!(median < 8., "median {median:.1} ms");
    }

    #[gpui_kit::test]
    fn opening_reads_each_kind_and_never_opens_twice(cx: &mut TestAppContext) {
        let (h, ws) = setup(cx);
        let dir = scratch("open");
        std::fs::write(dir.join("a.md"), "# A\n").unwrap();
        std::fs::write(dir.join("b.bin"), [0u8, 1, 2]).unwrap();
        let paths = vec![dir.join("a.md"), dir.join("b.bin")];
        cx.update_window(h, |_, window, cx| {
            ws.update(cx, |ws, cx| ws.open_paths(paths.clone(), window, cx))
        })
        .unwrap();
        cx.run_until_parked();
        assert_eq!(tabs(cx, &ws), vec![vec!["a.md", "b.bin"]]);
        assert!(ws.read_with(cx, |ws, cx| {
            ws.active_doc().unwrap().read(cx).hex().is_some()
        }));

        cx.update_window(h, |_, window, cx| {
            ws.update(cx, |ws, cx| {
                ws.open_paths(vec![dir.join("a.md")], window, cx)
            })
        })
        .unwrap();
        cx.run_until_parked();
        assert_eq!(tabs(cx, &ws), vec![vec!["a.md", "b.bin"]]);
        assert_eq!(
            ws.read_with(cx, |ws, cx| ws.active_doc().unwrap().read(cx).name()),
            "a.md"
        );
        let recent = cx.update(|cx| AppState::prefs(cx).recent.clone());
        assert_eq!(recent.len(), 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[gpui_kit::test]
    fn pictures_open_in_the_viewer_to_zoom_step_and_close(cx: &mut TestAppContext) {
        let (h, ws) = setup(cx);
        let dir = scratch("viewer");
        image::RgbaImage::from_pixel(40, 20, image::Rgba([0, 128, 255, 255]))
            .save(dir.join("dot.png"))
            .unwrap();
        std::fs::write(
            dir.join("a.md"),
            "# Pictures\n\n![A dot](dot.png)\n\n```mermaid\ngraph TD\n  A --> B\n```\n\n$$x^2$$\n",
        )
        .unwrap();
        cx.update_window(h, |_, window, cx| {
            ws.update(cx, |ws, cx| {
                ws.open_paths(vec![dir.join("a.md")], window, cx)
            })
        })
        .unwrap();
        cx.run_until_parked();
        let shown = |cx: &mut TestAppContext| {
            ws.read_with(cx, |ws, cx| {
                ws.viewer.as_ref().map(|(v, _, _)| v.read(cx).shown())
            })
        };
        assert_eq!(shown(cx), None);

        // View Image or Diagram, with the caret at the top: the first.
        cx.update_window(h, |_, window, cx| window.render_frame(cx))
            .unwrap();
        act(cx, h, crate::actions::ViewPicture);
        assert_eq!(shown(cx), Some((0, 3, "A dot".into(), None)));
        cx.update_window(h, |_, window, cx| window.render_frame(cx))
            .unwrap();
        act(cx, h, ViewerZoomIn);
        let zoomed = shown(cx).unwrap().3.unwrap();
        // The dot fits at 100% (never more for an image); one step in.
        assert!((zoomed - 1.25).abs() < 1e-4, "{zoomed}");
        // A wheel notch (3 lines here) zooms as far as one click of +.
        cx.update_window(h, |_, window, cx| {
            window.render_frame(cx);
            let middle = window.viewport_size().center();
            window.dispatch_event(
                gpui::PlatformInput::Scroll(gpui::ScrollEvent {
                    position: middle,
                    delta: gpui::ScrollDelta::Lines(gpui::point(0., 3.)),
                    ..Default::default()
                }),
                cx,
            );
        })
        .unwrap();
        let notched = shown(cx).unwrap().3.unwrap();
        assert!((notched - 1.25 * 1.25).abs() < 1e-3, "{notched}");
        // Fit fills the window, past 100% for this small dot.
        act(cx, h, ViewerFit);
        assert_eq!(shown(cx).unwrap().3, None);
        cx.update_window(h, |_, window, cx| window.render_frame(cx))
            .unwrap();
        let filled = ws.read_with(cx, |ws, cx| {
            ws.viewer.as_ref().and_then(|(v, _, _)| v.read(cx).scale())
        });
        assert!(filled.is_some_and(|s| s > 2.), "{filled:?}");

        // The arrow keys step through the others, and stop at the ends.
        cx.update_window(h, |_, window, cx| {
            window.render_frame(cx);
            window.press("left", cx);
            window.press("right", cx);
        })
        .unwrap();
        cx.run_until_parked();
        assert_eq!(shown(cx), Some((1, 3, "Mermaid diagram".into(), None)));
        act(cx, h, ViewerNext);
        act(cx, h, ViewerNext);
        assert_eq!(shown(cx), Some((2, 3, "Formula".into(), None)));

        // Esc closes it, and the text has the keys again.
        cx.update_window(h, |_, window, cx| {
            window.render_frame(cx);
            window.press("escape", cx);
        })
        .unwrap();
        cx.run_until_parked();
        assert_eq!(shown(cx), None);
        type_into_active(cx, h, &ws, "!");
        let text = ws.read_with(cx, |ws, cx| {
            let doc = ws.active_doc().unwrap().read(cx);
            doc.markdown().unwrap().read(cx).text().to_string()
        });
        assert!(text.starts_with("!# Pictures"), "{text}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[gpui_kit::test]
    fn closing_a_modified_tab_asks_first(cx: &mut TestAppContext) {
        let (h, ws) = setup(cx);
        act(cx, h, NewFile);
        type_into_active(cx, h, &ws, "hello");
        assert!(ws.read_with(cx, |ws, cx| ws.active_doc().unwrap().read(cx).is_dirty()));

        act(cx, h, CloseTab);
        assert!(ws.read_with(cx, |ws, _| ws.pending.is_some()));
        cx.update_window(h, |_, window, cx| {
            window.render_frame(cx);
            assert!(
                window.try_find("save").is_some(),
                "the question is on screen"
            );
        })
        .unwrap();
        // Through the dialog's own buttons: Cancel keeps the tab, Don't
        // Save drops it.
        cx.update_window(h, |_, window, cx| window.click("cancel", cx))
            .unwrap();
        cx.run_until_parked();
        assert_eq!(tabs(cx, &ws)[0].len(), 1);
        assert!(ws.read_with(cx, |ws, _| ws.pending.is_none()));
        act(cx, h, CloseTab);
        cx.update_window(h, |_, window, cx| {
            window.render_frame(cx);
            window.click("dont-save", cx);
        })
        .unwrap();
        cx.run_until_parked();
        assert!(tabs(cx, &ws)[0].is_empty());
    }

    #[gpui_kit::test]
    fn saving_writes_the_text_and_clears_modified(cx: &mut TestAppContext) {
        let (h, ws) = setup(cx);
        let dir = scratch("save");
        act(cx, h, NewFile);
        type_into_active(cx, h, &ws, "# Saved\n");
        let doc = ws.read_with(cx, |ws, _| ws.active_doc().cloned().unwrap());
        let path = dir.join("saved.md");
        cx.update_window(h, |_, window, cx| {
            ws.update(cx, |ws, cx| {
                ws.write(doc.clone(), &path, super::Then::Nothing, window, cx)
            })
        })
        .unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "# Saved\n");
        assert!(!doc.read_with(cx, |d, _| d.is_dirty()));
        assert_eq!(doc.read_with(cx, |d, _| d.name()), "saved.md");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[gpui_kit::test]
    fn quitting_walks_the_modified_tabs(cx: &mut TestAppContext) {
        let (h, ws) = setup(cx);
        act(cx, h, NewFile);
        type_into_active(cx, h, &ws, "one");
        act(cx, h, NewFile);
        type_into_active(cx, h, &ws, "two");
        act(cx, h, NewFile); // clean, never asked about

        let may_close = cx
            .update_window(h, |_, window, cx| {
                ws.update(cx, |ws, cx| ws.request_quit(window, cx))
            })
            .unwrap();
        assert!(!may_close);
        let asked = |cx: &mut TestAppContext| {
            ws.read_with(cx, |ws, cx| match &ws.pending {
                Some(Pending::Quit(d)) => Some(d.read(cx).name()),
                _ => None,
            })
        };
        assert_eq!(asked(cx).as_deref(), Some("Untitled"));
        cx.update_window(h, |_, window, cx| {
            ws.update(cx, |ws, cx| ws.answer(Answer::Discard, window, cx))
        })
        .unwrap();
        assert_eq!(asked(cx).as_deref(), Some("Untitled 2"));
        // Cancel stops the whole quit, and forgets the earlier answer.
        cx.update_window(h, |_, window, cx| {
            ws.update(cx, |ws, cx| ws.answer(Answer::Cancel, window, cx))
        })
        .unwrap();
        assert_eq!(asked(cx), None);
        assert!(ws.read_with(cx, |ws, _| ws.quit_discarded.is_empty()));
    }

    #[gpui_kit::test]
    fn close_all_asks_about_each_modified_tab(cx: &mut TestAppContext) {
        let (h, ws) = setup(cx);
        act(cx, h, NewFile);
        type_into_active(cx, h, &ws, "one");
        act(cx, h, NewFile); // clean: goes at once
        act(cx, h, NewFile);
        type_into_active(cx, h, &ws, "three");

        act(cx, h, CloseAllTabs);
        assert_eq!(tabs(cx, &ws), vec![vec!["Untitled", "Untitled 3"]]);
        let asked = |cx: &mut TestAppContext| {
            ws.read_with(cx, |ws, cx| match &ws.pending {
                Some(Pending::CloseAll(d)) => Some(d.read(cx).name()),
                _ => None,
            })
        };
        assert_eq!(asked(cx).as_deref(), Some("Untitled"));
        let click = |cx: &mut TestAppContext, id: &'static str| {
            cx.update_window(h, |_, window, cx| {
                window.render_frame(cx);
                window.click(id, cx);
            })
            .unwrap();
            cx.run_until_parked();
        };
        // Don't Save drops it, and the next one is asked about.
        click(cx, "dont-save");
        assert_eq!(tabs(cx, &ws), vec![vec!["Untitled 3"]]);
        assert_eq!(asked(cx).as_deref(), Some("Untitled 3"));
        // Cancel stops there, and the tab stays.
        click(cx, "cancel");
        assert_eq!(asked(cx), None);
        assert_eq!(tabs(cx, &ws), vec![vec!["Untitled 3"]]);
        assert!(ws.read_with(cx, |ws, _| ws.closing.is_empty()));
    }

    #[gpui_kit::test]
    fn close_all_saves_when_asked_and_leaves_the_other_side(cx: &mut TestAppContext) {
        let (h, ws) = setup(cx);
        let dir = scratch("close-all");
        let path = dir.join("a.md");
        std::fs::write(&path, "a\n").unwrap();
        let p = path.clone();
        cx.update_window(h, |_, window, cx| {
            ws.update(cx, |ws, cx| ws.open_paths(vec![p], window, cx))
        })
        .unwrap();
        cx.run_until_parked();
        type_into_active(cx, h, &ws, "x");
        act(cx, h, NewFile);
        act(cx, h, NewFile);
        act(cx, h, SplitRight);
        assert_eq!(
            tabs(cx, &ws),
            vec![vec!["a.md", "Untitled"], vec!["Untitled 2"]]
        );

        // From the left side's menu.
        let doc = ws.read_with(cx, |ws, _| ws.panes[0].tabs[0].clone());
        cx.update_window(h, |_, window, cx| {
            ws.update(cx, |ws, cx| ws.activate_doc(&doc, window, cx))
        })
        .unwrap();
        act(cx, h, CloseAllTabs);
        assert_eq!(tabs(cx, &ws), vec![vec!["a.md"], vec!["Untitled 2"]]);
        cx.update_window(h, |_, window, cx| {
            ws.update(cx, |ws, cx| ws.answer(Answer::Save, window, cx))
        })
        .unwrap();
        cx.run_until_parked();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "xa\n");
        // The emptied side folds away; the other keeps its tab.
        assert_eq!(tabs(cx, &ws), vec![vec!["Untitled 2"]]);
        assert!(ws.read_with(cx, |ws, _| ws.pending.is_none()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[gpui_kit::test]
    fn closing_the_folder_keeps_the_tabs(cx: &mut TestAppContext) {
        let (h, ws) = setup(cx);
        let dir = scratch("close-folder");
        std::fs::write(dir.join("note.md"), "# Note\n").unwrap();
        let (d, note) = (dir.clone(), dir.join("note.md"));
        cx.update_window(h, |_, window, cx| {
            ws.update(cx, |ws, cx| {
                ws.set_folder(Some(d), cx);
                ws.open_paths(vec![note], window, cx);
            })
        })
        .unwrap();
        cx.run_until_parked();
        assert!(ws.read_with(cx, |ws, cx| ws.files.read(cx).root().is_some()));
        // Hidden by hand: closing the folder doesn't bring it back.
        act(cx, h, ToggleSidebar);
        assert!(!ws.read_with(cx, |ws, _| ws.sidebar_open));

        act(cx, h, CloseFolder);
        ws.read_with(cx, |ws, cx| {
            assert!(ws.files.read(cx).root().is_none());
            assert!(ws.sidebar_tab == super::SidebarTab::Outline);
            assert!(!ws.sidebar_open);
        });
        assert_eq!(tabs(cx, &ws), vec![vec!["note.md"]]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[gpui_kit::test]
    fn word_wrap_turns_on_and_off_in_text_files(cx: &mut TestAppContext) {
        let (h, ws) = setup(cx);
        let dir = scratch("wrap");
        let txt = dir.join("notes.txt");
        let code = dir.join("main.rs");
        std::fs::write(&txt, "A long line of plain text.\n").unwrap();
        std::fs::write(&code, "fn main() {}\n").unwrap();
        cx.update_window(h, |_, window, cx| {
            ws.update(cx, |ws, cx| {
                ws.open_paths(vec![txt.clone(), code.clone()], window, cx)
            })
        })
        .unwrap();
        cx.update_window(h, |_, window, cx| window.render_frame(cx))
            .unwrap();
        cx.run_until_parked();
        let docs: Vec<Entity<crate::doc::DocView>> =
            ws.read_with(cx, |ws, _| ws.docs().cloned().collect());
        let wraps = |cx: &mut TestAppContext| -> Vec<Option<bool>> {
            docs.iter()
                .map(|d| d.read_with(cx, |d, _| d.wraps()))
                .collect()
        };
        // Plain text wraps to start with; code doesn't.
        assert_eq!(wraps(cx), vec![Some(true), Some(false)]);
        // The command turns the active tab's (the code's) on, and Alt+Z
        // off again.
        act(cx, h, ToggleWordWrap);
        assert_eq!(wraps(cx), vec![Some(true), Some(true)]);
        cx.update_window(h, |_, window, cx| {
            window.render_frame(cx);
            window.press("alt-z", cx);
        })
        .unwrap();
        cx.run_until_parked();
        assert_eq!(wraps(cx), vec![Some(true), Some(false)]);
        // The text's unchanged, and nothing's to save.
        assert!(!docs[1].read_with(cx, |d, _| d.is_dirty()));
    }

    #[gpui_kit::test]
    fn word_documents_and_spreadsheets_open_read_only(cx: &mut TestAppContext) {
        use crate::doc::Body;
        let (h, ws) = setup(cx);
        let dir = scratch("office");
        let sheet = dir.join("fruit.xlsx");
        let word = dir.join("letter.docx");
        std::fs::write(&sheet, crate::sheet_view::tests::sample_xlsx()).unwrap();
        let body = r#"<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:body><w:p><w:r><w:t>Dear reader</w:t></w:r></w:p></w:body></w:document>"#;
        let docx = crate::sheet_view::tests::package(&[("word/document.xml", body)]);
        std::fs::write(&word, &docx).unwrap();
        cx.update_window(h, |_, window, cx| {
            ws.update(cx, |ws, cx| {
                ws.open_paths(vec![sheet.clone(), word.clone()], window, cx)
            })
        })
        .unwrap();
        for _ in 0..3 {
            cx.update_window(h, |_, window, cx| window.render_frame(cx))
                .unwrap();
            cx.run_until_parked();
        }
        assert_eq!(tabs(cx, &ws), vec![vec!["fruit.xlsx", "letter.docx"]]);
        let docs: Vec<Entity<crate::doc::DocView>> =
            ws.read_with(cx, |ws, _| ws.docs().cloned().collect());
        for doc in &docs {
            doc.read_with(cx, |d, cx| {
                assert!(d.is_view_only());
                assert!(!d.can_save() && !d.can_save_as());
                assert_eq!(d.disk_bytes(cx), None);
                assert!(d.status(cx).iter().any(|f| f == "Read-only"));
            });
        }
        // Saving the Word tab (the active one) changes nothing.
        act(cx, h, Save);
        assert_eq!(std::fs::read(&word).unwrap(), docx);
        assert!(!docs[1].read_with(cx, |d, _| d.is_dirty()));

        let view = docs[1].read_with(cx, |d, _| match &d.body {
            Body::Word { view, .. } => view.clone(),
            _ => panic!("a Word tab"),
        });
        #[cfg(feature = "pdf")]
        {
            // Typeset: one page, in the viewer.
            let pdf = view
                .read_with(cx, |v, _| v.pdf().cloned())
                .expect("typeset");
            assert_eq!(pdf.read_with(cx, |p, _| p.page_count()), Some(1));
            assert!(docs[1].read_with(cx, |d, cx| d.status(cx).iter().any(|f| f == "1 page")));
            // Edit as Markdown opens a copy as a new document.
            pdf.update(cx, |_, cx| cx.emit(crate::pdf_view::PdfEvent::Convert));
            cx.run_until_parked();
            assert_eq!(
                tabs(cx, &ws),
                vec![vec!["fruit.xlsx", "letter.docx", "Untitled"]]
            );
            let copy = ws.read_with(cx, |ws, _| ws.active_doc().cloned().unwrap());
            let text = copy.read_with(cx, |d, cx| d.current_text(cx).unwrap());
            assert!(text.contains("Dear reader"), "{text}");
            assert!(copy.read_with(cx, |d, _| d.is_dirty()));
        }
        let _ = view;

        // A spreadsheet changed on disk is shown again, on the same sheet.
        let grid = docs[0].read_with(cx, |d, _| match &d.body {
            Body::Sheet { view, .. } => view.clone(),
            _ => panic!("a spreadsheet tab"),
        });
        grid.update(cx, |v, cx| v.show_sheet(1, cx));
        std::fs::write(&sheet, crate::sheet_view::tests::sample_xlsx()).unwrap();
        cx.update_window(h, |_, window, cx| {
            ws.update(cx, |ws, cx| ws.disk_changed(&sheet, window, cx))
        })
        .unwrap();
        cx.run_until_parked();
        assert!(
            !docs[0].read_with(cx, |d, _| d.stale),
            "no question to answer"
        );
        assert_eq!(grid.read_with(cx, |v, _| v.facts()), ["Sheet 2 of 2", "A1"]);
    }

    #[gpui_kit::test]
    fn a_spreadsheet_opened_behind_another_tab_is_drawn_when_shown(cx: &mut TestAppContext) {
        use crate::doc::Body;
        let (h, ws) = setup(cx);
        let dir = scratch("behind");
        let (a, b) = (dir.join("a.xlsx"), dir.join("b.xlsx"));
        std::fs::write(&a, crate::sheet_view::tests::sample_xlsx()).unwrap();
        std::fs::write(&b, crate::sheet_view::tests::sample_xlsx()).unwrap();
        let frames = |cx: &mut TestAppContext| {
            for _ in 0..3 {
                cx.update_window(h, |_, window, cx| window.render_frame(cx))
                    .unwrap();
                cx.run_until_parked();
            }
        };
        cx.update_window(h, |_, window, cx| {
            ws.update(cx, |ws, cx| {
                ws.open_paths(vec![a.clone(), b.clone()], window, cx)
            })
        })
        .unwrap();
        frames(cx);
        let first = ws.read_with(cx, |ws, _| ws.docs().next().cloned().unwrap());
        cx.update_window(h, |_, window, cx| {
            ws.update(cx, |ws, cx| ws.activate_doc(&first, window, cx))
        })
        .unwrap();
        frames(cx);
        let view = first.read_with(cx, |d, _| match &d.body {
            Body::Sheet { view, .. } => view.clone(),
            _ => panic!("a spreadsheet tab"),
        });
        let (rows, cols) = view.read_with(cx, |v, _| v.in_view());
        assert!(rows.len() > 10 && cols.len() > 5, "{rows:?} {cols:?}");
    }
}
