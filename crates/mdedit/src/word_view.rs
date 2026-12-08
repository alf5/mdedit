//! A Word document, shown the way Word would print it: typeset to a PDF in
//! the background (`mdedit_pdf::docx`) and shown in the PDF viewer, without
//! its tools. **Edit as Markdown** opens a copy as a new markdown document,
//! the same as File → Import Word.

use std::sync::Arc;

use gpui_kit::component::ActiveTheme;
use gpui_kit::*;

use crate::pdf_view::{PdfEvent, PdfView};
use crate::theme::UI_FONT;

pub enum WordEvent {
    /// Typeset, or couldn't be: the status bar's facts changed.
    Changed,
    /// Open a markdown copy of the document.
    EditAsMarkdown,
}

enum State {
    Typesetting,
    Failed(String),
    Ready(Entity<PdfView>),
}

pub struct WordView {
    bytes: Arc<Vec<u8>>,
    #[cfg_attr(not(feature = "pdf"), allow(dead_code))]
    title: String,
    state: State,
    /// Bumped for each typesetting, so only the latest is shown.
    #[cfg_attr(not(feature = "pdf"), allow(dead_code))]
    generation: u64,
    focus: FocusHandle,
    _subs: Vec<Subscription>,
}

impl EventEmitter<WordEvent> for WordView {}

impl Focusable for WordView {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        match &self.state {
            State::Ready(pdf) => pdf.focus_handle(cx),
            _ => self.focus.clone(),
        }
    }
}

impl WordView {
    pub fn new(bytes: Vec<u8>, title: String, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let mut view = WordView {
            bytes: Arc::new(bytes),
            title,
            state: State::Typesetting,
            generation: 0,
            focus: cx.focus_handle(),
            _subs: Vec::new(),
        };
        view.typeset(window, cx);
        view
    }

    /// The document as on disk.
    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    pub fn pdf(&self) -> Option<&Entity<PdfView>> {
        match &self.state {
            State::Ready(pdf) => Some(pdf),
            _ => None,
        }
    }

    /// The file changed on disk: typeset it again, keeping the place.
    pub fn reload(&mut self, bytes: Vec<u8>, window: &mut Window, cx: &mut Context<Self>) {
        self.bytes = Arc::new(bytes);
        self.typeset(window, cx);
    }

    #[cfg(feature = "pdf")]
    fn typeset(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.generation += 1;
        let generation = self.generation;
        let bytes = self.bytes.clone();
        let title = self.title.clone();
        let opts = mdedit_pdf::docx::DocxOptions {
            fonts: crate::theme::FONT_FILES.to_vec(),
            system: Some(crate::editor::widgets::fonts()),
        };
        let job = cx
            .background_spawn(async move { mdedit_pdf::docx::docx_to_pdf(&bytes, &title, &opts) });
        cx.spawn_in(window, async move |this, cx| {
            let result = job.await;
            this.update_in(cx, |this, window, cx| {
                if this.generation == generation {
                    this.typeset_done(result, window, cx);
                }
            })
            .ok();
        })
        .detach();
    }

    #[cfg(not(feature = "pdf"))]
    fn typeset(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.state = State::Failed(
            "This build of mdedit can't show Word documents: it was built without PDF support."
                .into(),
        );
        cx.notify();
    }

    #[cfg_attr(not(feature = "pdf"), allow(dead_code))]
    fn typeset_done(
        &mut self,
        result: Result<Vec<u8>, String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match (result, &self.state) {
            // Typeset again: the viewer keeps its place.
            (Ok(pdf), State::Ready(view)) => view.update(cx, |v, cx| v.reload(pdf, cx)),
            (Ok(pdf), _) => {
                let view =
                    cx.new(|cx| PdfView::new(pdf, window, cx).read_only(Some("Edit as Markdown")));
                self._subs
                    .push(cx.subscribe(&view, |_, _, ev: &PdfEvent, cx| match ev {
                        PdfEvent::Changed => cx.emit(WordEvent::Changed),
                        PdfEvent::Convert => cx.emit(WordEvent::EditAsMarkdown),
                        _ => {}
                    }));
                // Keep the focus where it was: in this tab, it moves to the
                // viewer.
                let had_focus = self.focus.is_focused(window);
                self.state = State::Ready(view.clone());
                if had_focus {
                    view.focus_handle(cx).focus(window, cx);
                }
            }
            (Err(e), _) => self.state = State::Failed(e),
        }
        cx.emit(WordEvent::Changed);
        cx.notify();
    }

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
}

impl Render for WordView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let content = match &self.state {
            State::Typesetting => self.render_message("Typesetting…", cx),
            State::Failed(why) => {
                let why = why.clone();
                self.render_message(&why, cx)
            }
            State::Ready(pdf) => pdf.clone().into_any_element(),
        };
        div().size_full().track_focus(&self.focus).child(content)
    }
}
