# mdedit v2 — engineering notes

Findings from the M0 spike (2026-11-16, gpui-kit 0.9.1 / gpui-pre 0.3.12,
Arch, Wayland, RADV Vulkan). Kept here so later milestones don't relearn them.

## GPUI / gpui-kit

- `use gpui_kit::*;` is GPUI itself. Start with `gpui_kit::application()`,
  call `gpui_kit::init(cx)` before any window, and open windows with
  `gpui_kit::open_window(options, cx, |window, cx| view)`, which wraps the
  view in a `Root` (dialogs, sheets, notifications).
- Client-side decorations: `TitleBar::new().child(...)` with
  `WindowOptions { ..TitleBar::window_options() }`. On Linux it draws its own
  minimise/maximise/close buttons, and `on_close_window` overrides close.
- **Fonts must be explicit.** The default UI family here is "Adwaita Sans",
  which has no bold face installed, so `FontWeight::BOLD` renders regular.
  Bundle the fonts (Inter, Source Serif 4, JetBrains Mono) and name them.
- The custom editor element follows `gpui-pre/examples/input.rs`: an
  `Element` whose `prepaint` shapes text through
  `window.text_system().shape_text(text, font_size, &runs, Some(wrap), None)`,
  giving one `WrappedLine` per hard line. Its `paint` calls
  `window.handle_input(&focus, ElementInputHandler::new(bounds, entity), cx)`.
  The entity implements `EntityInputHandler` (typing and IME).
  - `shape_text` takes one font size per call, so shape each block at its
    own size. `TextRun` carries font (family, weight, style), colour,
    background, underline and strikethrough.
  - `WrappedLine::position_for_index` and `closest_index_for_position`
    handle caret placement and hit-testing. `line.size(line_height)` gives
    the wrapped height.
  - Measured: about 3 ms for the first layout and about 60 µs per frame after
    that, on a debug build of the toy document.
- Images: `img(Arc::new(Image::from_bytes(ImageFormat::Svg, bytes)))`.
- Clipboard: `ClipboardEntry` is String, Image or ExternalPaths only, and
  there is no text/html. Smart paste needs `arboard` or a platform read (M4).
- Tests: add `gpui-kit = { features = ["test-support"] }` to
  dev-dependencies and use `#[gpui_kit::test] fn t(cx: &mut TestAppContext)`
  with `cx.add_window_view`, `simulate_keystrokes("left down")` and
  `simulate_input("é")`. These are headless and pass here.
  - **Don't glob-import `gpui_kit::*` in a test module.** It brings GPUI's
    `test` macro in over Rust's `#[test]` (recursion-limit error), so import
    names explicitly.
  - Adding `test-support` to an *existing* lockfile can fail on a `taffy`
    conflict, through the optional `gpui-fast` dependency that weak features
    drag into resolution. Regenerating the lockfile resolves it.

## Mermaid: bezel-mermaid 0.2.26 (lib name `mermaid`)

- `mermaid::render(src, &Options, &impl Host) -> Result<Drawing{svg,width,height,..}, Error>`.
  `mermaid::Metrics` is the Arial width-table host. Implement `Host` over
  GPUI's text system for exact label widths.
- It is a port of **Pele 1.6.0**, while v1 vendored Pele 1.8.0.
- Set `Options::colors = Some(Colors{bg,fg,muted,line,surface,surface_alt,border,accent,critical,series:[_;8]})`
  (each `[u8;4]`), and the SVG gets concrete colours in place of every
  `var(--bezel-*)`. No post-processing is needed for resvg.
- **Text must be flattened before GPUI draws it.** usvg ignores the root
  `style="font-family:…"` and falls back to `Options::font_family`, which
  defaults to "Times New Roman". That isn't installed here, so a symbol font
  matches and labels come out as Greek. Parse with our own
  `usvg::Options { fontdb, font_family: <app sans>, .. }` and write it back
  with `tree.to_string(&WriteOptions::default())`, which turns text into
  paths. Build the fontdb once, from the bundled fonts, and cache it.
  - Debug-build cost: about 2 ms to render plus about 60 ms to flatten,
    mostly `load_system_fonts` on every call.
- The flattened SVG is also what the Typst PDF embeds, so diagrams look the
  same everywhere.

## Math: latex-rust 3.0.3

- `latex_rust::latex_to_svg(src, &MathFont::stix_two_math()?, &SvgOptions{display, ..SvgOptions::new()})`.
  It outputs glyphs as paths, needs no fonts, takes about 3 ms in debug, and
  draws correctly through `img()`.
- `render_svg_with_metrics` returns `SvgImage{width_pt,height_pt,baseline_pt}`
  for aligning inline math to the text baseline.
- HTML export keeps math-core's MathML.

## M2 findings: the shell (gpui-kit 0.9.1)

- **Dock isn't used for document tabs.** It can't veto a close (no
  unsaved-changes prompt), can't close its last panel, has no tab context
  menu, and can't put tabs in the title bar. `workspace.rs` draws its own
  panes and tabs: `h_resizable` for splits, and GPUI
  `on_drag`/`drag_over`/`on_drop` for moving tabs.
- **Keys:** write `secondary-…` and build bindings with `KeyBinding::load`,
  because `KeyBinding::new("secondary-…")` panics. Actions carrying data
  need `#[derive(gpui_kit::Action)] #[action(namespace = mdedit, no_json)]`.
- **Menus:** on Linux, `cx.set_menus` draws nothing. The ☰ button is
  `Button::dropdown_menu(|menu, window, cx| …)`, which is rebuilt every time
  it opens. Shortcut hints show automatically. `ContextMenuExt::context_menu`
  works on any element that has an id.
- **Dialogs:**
  - `window.open_dialog(cx, |dialog, …| …)` needs gpui-kit's `Root`, which
    `gpui_kit::open_window` adds.
  - `on_cancel` fires on Escape and on a backdrop click, never on
    `close_dialog`. So a button closes the dialog first and answers second.
  - A plain `Dialog` has no buttons until you give it a `DialogFooter`.
- **Closing:**
  - `window.on_window_should_close` catches the window manager closing the
    window.
  - TitleBar's own ✕ calls `remove_window`, which skips that check, so
    `TitleBar::on_close_window` dispatches `Quit` instead.
  - On Linux, `cx.activate` does nothing; use `window.activate_window()`,
    which needs an `app_id` on Wayland.
- **Theme:** start from `ThemeConfig::default()` with only the palette's
  colours set; the kit derives hover, list and tab shades from them.
  - **Setting `config.highlight` replaces the syntax palette.** Start it from
    `HighlightTheme::default_{dark,light}().style` and change only the
    editor colours.
- **File dialogs:** `cx.prompt_for_paths` and `prompt_for_new_path` take no
  type filters. Await them inside
  `cx.spawn_in(window, async move |this, cx| …)`, then call
  `this.update_in(…)`.
- **Linux file events:** `Application::on_open_urls` fires only on macOS.
  On Linux, files from later launches come through `single.rs`'s socket.
- **Text editing:** `EditorState` (with the `syntect` feature) handles
  markdown and source until M3. `set_value` emits no `Change` event;
  `insert` does.
- **Tests:**
  - Open a real rooted window with `gpui_kit::open_window` inside
    `cx.update`.
  - Drive it with `gpui_kit::test::TestWindowExt`: `press("ctrl-n")`,
    `click("dont-save")`, `render_frame`.
  - `AppState::init_ephemeral` keeps tests away from the real settings
    file.

## M3 findings: the editor

- **The model** lives in mdedit-core:
  - `buffer`: edits and selections.
  - `history`: transactions, with 800 ms typing bursts.
  - `syntax`: line kinds, spans, markup and paragraph ids, from
    pulldown-cmark offsets.
  - `display`: each row's drawn text, plus the display↔source map.
  - `edit` and `find`.
- **The view** is one custom GPUI element (`editor/element.rs`) that
  shapes only visible rows.
- **Rows, not lines.** In the rendered modes a paragraph's source lines
  flow as one row: the newline shows as a space and maps 1:1 to it. A
  hard break (`\` or two trailing spaces) ends a row. In Source mode, each
  line is its own row.
- **The caret moves in display offsets.** A position between two drawn
  stretches maps to the start of the later one, so typing after hidden
  opening markup goes inside it.
- **List markers are drawn in a margin gutter**, not as text. That gives
  hanging indents, and task boxes are clicked there.
- **Overlays** (selection toolbar, `/` menu) are
  `deferred(anchored().position(window_point))` with `.occlude()`, so a
  click on them doesn't also reach the editor's own mouse handler.
- **Dialogs and the palette:** a dialog renders beside the window's
  content, so focus its field on the dialog's *first build* (focusing an
  unrendered handle doesn't stick), and dispatch a chosen command from the
  focus handle saved before opening. gpui-kit's `Command` filters
  asynchronously, so tests must `run_until_parked` between typing and
  Enter.
- **Ligatures:** JetBrains Mono turns `<!--` into an arrow.
  `FontFeatures::disable_ligatures()` turns that off for document code.

## M4–M6 findings: widgets, files, export, shipping

- **Widgets are rows.**
  - **What they are:** tables, diagrams, display math and lone images.
  - **Closed widget:** a single row drawn by a child `AnyElement`, laid out
    with `layout_as_root` and painted at the row's origin.
  - **Open widget:** each source line becomes its own row, and the widget
    draws as a preview under the last one. Tables have no preview; the
    caret edits their source with cell navigation.
  - **Re-padding:** leaving a table re-pads it through `TableModel`.
- **Mermaid text**: usvg's default font is Times New Roman, so diagram
  labels came out as the wrong glyphs. Text is flattened with an explicit
  `font_family` and the bundled fontdb.
- **The file watcher** runs a thread, which trips GPUI's deterministic test
  scheduler. Tests use `Watch::passive` and call `check_all` by hand.
  mtime is coarse, so a same-size rewrite within one tick can go unnoticed
  in tests; test writes change the size.
- **PDF**: `mdedit-pdf` writes Typst markup and compiles it against an
  in-memory `World` (bundled fonts plus virtual files for diagram SVGs).
  - Text goes in as string literals (`#"…";`), so nothing in a document
    is ever read as Typst code.
  - A list whose items are all tasks gets `marker: []`; otherwise it shows
    a bullet and a box.
- **Print** writes through `tempfile` (random name, `O_EXCL`, mode 0600) and
  hands the file to the system viewer. No GPUI print API exists.
- **UI tests and custom elements**: `TestWindowExt::click(id)` only finds
  components and elements that call `.test_support()`, which is the last
  call in the builder chain. The status bar sits over the bottom of the
  pane, so scroll a target well clear of it before clicking.
- **Performance** (release build, 10k-line document):
  - **Per keystroke, whole frame:** 4 ms median with the outline open, 3 ms
    with it closed.
  - **Core work:** `syntax::parse` 1.7 ms, `display::rows` 0.04 ms, counts
    0.1 ms. Parse and rows are linear in size.
  - **Fixed quadratic:** `rows` once looked up each line's widget among
    all widgets.
  - **The outline sidebar** was 7 of 10 ms when it built a row for every
    heading. It is a `uniform_list` now.
  - **Re-checking:** `cargo run --release -p mdedit-core --example perf
    [lines]` measures the core. The ignored test
    `typing_stays_quick_in_a_long_document` measures a keystroke plus a
    frame (`cargo test --release -p mdedit -- --ignored typing_stays`).
- **Packaging**:
  - **Installers:** cargo-packager metadata in `crates/mdedit/Cargo.toml`,
    plus cargo-generate-rpm for the RPM. The deb template is
    `assets/mdedit.desktop` (handlebars). The RPM and AUR use
    `packaging/linux/mdedit.desktop`.
  - **Linux libraries:** the binary links libxcb and libxkbcommon(-x11).
    It dlopens Wayland, Vulkan, EGL and fontconfig, and freetype is built
    in. The packages declare all of these.
  - **Icons:** cargo-packager names a file containing `@2x` as a scale-2
    icon (`256x256@2` for a 256 px file, which is the slot for 512 px), so
    the icons are listed as plain `256x256.png` and `512x512.png`.
  - **File associations:** `role` is lower case (`"editor"`).
  - **Desktop entry:** `Categories=Utility;TextEditor;`. Office as well
    would list the app twice in menus.
  - **Binary size:** the stripped release binary is 73 MB, or 45 MB without
    the `pdf` feature, so Typst is 28 MB of it. The .deb is 31 MB.

## Tables as grids (after M6)

- **Back to v1's model.** Alfred asked for v1's table editing back, so a
  table is never opened as source in the rendered modes. It is edited in its
  grid (`editor/grid.rs`, `editor/table.rs`).
- **One row, many cells.** The grid is one editor row whose `LineLayout`
  carries a `Grid`. Each cell has its own `DisplayLine` (from
  `display::fragment`, mapped into document offsets) and its own
  `WrappedLine`.
  - **Display offsets:** cell after cell, with one spare offset between
    cells, so every offset is in exactly one cell.
  - **Lookups:** `LineLayout::to_display`, `to_source`, `point` and `index`
    hand off to the grid, which is why callers use those methods and not
    `layout.display` directly.
- **Cells keep their place.**
  - The caret snaps out of pipes and the delimiter row (`snap_to_cell`).
  - Backspace and Delete stop at a cell's edges.
  - Typing escapes `|`, and an edit across cells only empties them
    (`table_safe_edits`).
  - Block commands do nothing in a cell.
- **Controls:** custom-painted quads, with hitboxes for the pointer shapes.
  The editor keeps the hover, drag and resize-preview state. A resize pins
  every column at its drawn width, then writes all of them into
  `zen:cols` on release, as one undo step.
- **Column widths** come from each cell's text shaped unwrapped (so markup
  doesn't count), then saved widths, then scaling down to fit.
  - **Since 2.5:** a saved width is never scaled (`grid::fit_widths`): the
    others narrow in proportion, down to ten times the text size each (or
    their own width, if less), and a table still too wide scrolls
    sideways. So a resize leaves the other columns alone and the table
    grows.

## Scrolling sideways: wide tables and code that doesn't wrap (after 2.5)

- **One mechanism for both.** A row that scrolls sideways carries a
  `Sideways` in its `LineLayout`:
  - **The block's key:** the first byte of the code block's fence, or of
    the table's header line.
  - **What shows, and how far it reaches:** its visible range, and how far
    right its content reaches, from the column's left.
  - **A table's ends:** at offset 0 the range widens left for the row
    grips, and at the end right for the add-column rail. Otherwise it
    keeps to the column.
- **Offsets by block.** `hscroll` holds offsets by key, carried through
  edits like folds (`carry_folds`; undo and redo too, via
  `keeps_positions`). So do `unwrapped` code blocks.
  - **Reach builds up:** `reach` keeps each block's widest row laid out so
    far, and is cleared with the layouts.
  - **Clamped when read, never written back:** a code block's reach is
    only known once its rows on screen are laid out, so an offset written
    back mid-frame would lose the user's place after an edit. `prepare`
    places rows with the offset so far, then aligns every row of a block
    to its final offset after the loop. Only code rows, which have no
    pictures of their own, are ever moved then.
- **Shift the origin, clip the painting.** A row's `Placed` origin is moved
  left by its block's offset, so hit testing, the caret, selection, IME
  bounds and table controls all follow with no other change.
  - **What doesn't move** (cards, quote bars, guides, task boxes, header
    buttons, fold chevrons, line numbers, a diagram's preview) is placed
    from `geometry.content_x` instead.
  - **What does move** is clipped to `clip_of(row)`:
    - text, through a content mask;
    - selection, find and squiggle rectangles, by intersecting them;
    - table quads, chips and cell formulas, each tagged with its clip;
    - control hitboxes, intersected, so a hidden control can't be hit.
- **Input.**
  - A wheel event that's mostly sideways scrolls the block under the
    pointer and nothing else.
  - Shift turns an upright wheel sideways. GPUI's Wayland client already
    does that; macOS does natively.
  - The scrollbar's thumb drags, and a press on its track jumps there.
  - A click outside what shows counts as the nearest visible edge. A drag
    doesn't, so dragging past the edge selects on and scrolls.
  - `reveal_sideways` brings the caret into view whenever the vertical
    autoscroll runs.
- **Text tabs** (`Body::Text`) use gpui-kit's `set_soft_wrap`. The `wrap`
  flag lives in the body, starts as `plain`, and is shown by the status bar
  button and the View menu's check.

## PDFs (2.2)

- **Reading and drawing**: hayro 0.9, in mdedit-core (`pdf.rs`). Text and
  letter boxes come from running a page through hayro's interpreter with a
  device that records glyphs instead of painting them; words and lines are
  inferred from the gaps. Everything is in points on the page as shown
  (origin top left, y down, the page's rotation applied), so selection,
  find, links, items and signature boxes share one space.
- **The column** is laid out by hand (`pdf_view.rs`): page places follow
  from zoom and page sizes alone, only pages near the viewport are elements,
  and drawing and text extraction run on background threads. A pointer
  position maps to a page point by arithmetic.
- **Writing** (`pdf/write.rs`, pdf-writer 0.15): every save is an
  incremental update appended to the file, never a rewrite, so signatures
  over the earlier bytes stay valid. Dictionaries are rewritten by reading
  their raw syntax and changing one entry. The writer refuses hostile
  offsets and deep nesting.
- **Items** (`pdf/annot.rs`) are FreeText and Ink annotations with their own
  appearance streams, so every viewer shows them; each carries its own
  description under `/MdeditItem`, which is how mdedit finds its own items
  again. Others' annotations are left alone. The viewer draws an item from
  the same one-page preview PDF that saving writes, so what's seen is what's
  saved. Make Permanent appends page content instead (flattening).
- **Pointer shapes**: GPUI has only the system cursors (arrow, I-beam,
  crosshair, hands, resize arrows), no custom images, so a ready tool shows
  a faint preview of its item at the pointer (`ann.hover`, `ghost`) plus a
  banner in the toolbar (`mode_words`).

## Digital ID signatures (2.2)

- **Pure Rust throughout**: RustCrypto `cms`, `x509-cert` 0.2, `x509-tsp`,
  `x509-ocsp`, `rsa`, `p256`/`p384`, `sha2`, and `p12-keystore` for
  `.p12`/`.pfx`. No hardware tokens or smart cards, by decision.
- **Checking** (`pdf/signature.rs`): the CMS signature over `/ByteRange`;
  then what changed after signing, by comparing a `Snapshot` of the signed
  version (the file cut where the signature's range ends) with the whole
  file: pages, annotations, form fields, bookmarks, further signatures;
  then whether the certifying signature's DocMDP permission (read from the
  signed version, so a later update can't loosen it) allows that.
- **Exempt from DocMDP**, as PAdES says: the `/DSS` store and document
  timestamps. Only a timestamp widget that does nothing (no `/A`, `/AA` or
  `/Kids`, flat or hidden) and whose timestamp checks out is exempt;
  anything else that looks like one counts as a change.
- **Trust** (`pdf/trust.rs`) is the person's call: a certificate they
  trusted, or one an issuer they added as an issuer vouches for (within its
  dates and path length). Trusting from a signature trusts only that leaf.
  Timestamp services are recognised by bundled Mozilla roots
  (`pdf/roots/README.md`), for timestamps only; a certificate whose only
  purpose is timestamping never vouches for a person.
- **Time**: a signature's trusted time is its RFC 3161 timestamp, and
  `existed_by` is the earliest of that and any later valid document
  timestamp covering it. Validity and revocation are judged at that time
  when there is one.
- **Network** lives in the app crate only (see https below). Revocation
  fetches (`net.rs`) go only to public addresses (global IPv6 only) and
  follow no redirects, because the URLs come from certificates anyone can
  write.
- **Signing** (`pdf/sign.rs`) writes one update with a hole for the
  signature (`SIG_BYTES`), hashes around it, and fills it with
  `ETSI.CAdES.detached` CMS. Self-made Digital IDs start a day early, so a
  slow clock still accepts them; test certificates do the same
  (`trust::tests::validity`), or a second ticking over between reading the
  clock and making a certificate fails a test now and then.
- **Long-term validation** (`pdf/ltv.rs`): OCSP answers, CRLs and
  certificates go into a `/DSS` update, then a document timestamp
  (`/SubFilter /ETSI.RFC3161`, an invisible widget on page 1). It runs
  automatically after signing with trusted time, best effort.

## The picture viewer (after 2.3)

- `viewer.rs`: an entity the workspace draws over everything
  (`Workspace::viewer`), opened by `EditorEvent::View` → `DocEvent::View`
  with the document's pictures (`MarkdownEditor::pictures`, widgets in
  order: images, diagrams, display formulas). Its keys are actions in the
  `ImageViewer` context, which beats `Workspace` for the same keys.
- The hover button is a child of each widget, `group_hover` on the
  picture's frame; it acts on the mouse *press* and stops propagation, as
  the widget's own click-to-edit does, so the editor never sees it.
- **Sharp diagrams**: GPUI rasterises an `Image` SVG once at 2× and scales
  that, so past 2 device pixels per unit the part in view (plus a quarter
  each side, at most 8192 px) is drawn with resvg 0.46 (GPUI's own, so
  no new crates) in the background and laid over it. One drawing at a
  time; a stale one is redrawn when it finishes. Replaced drawings are
  `drop_image`d, or GPUI's atlas keeps them.
- Images use GPUI's asset cache (`use_asset::<ImgResourceLoader>`) for
  their size and pixels; Copy encodes those as PNG (`image` with `png`,
  which GPUI already enables).
- **Scale**: `zoom: None` shows the whole picture, recomputed as the window
  changes. On opening that stops at 100% (200% for a drawing); Fit sets
  `fill` and enlarges to the window. A wheel notch zooms by one `STEP`:
  GPUI reports a notch as 3 lines on Linux and Windows, about 1 on macOS
  (`LINES_PER_NOTCH`), and fractions from fine-grained wheels add up.

## Word documents and spreadsheets (after 2.4)

Both are read-only tabs (`Body::Word`, `Body::Sheet`): `can_save` and
`can_save_as` are false, `disk_bytes` is `None`, and a change on disk is
shown at once (`DocView::reload_view`), keeping the place.

- **Word: our own reader, typeset by Typst** (`mdedit-pdf/src/docx.rs`,
  shown by `word_view.rs` in a `PdfView::read_only`). No Rust crate lays a
  Word document out; the readers give a tree that would still have to be
  typeset. So the XML is read with roxmltree and zip, already in the
  build, and written out as Typst for the PDF path we already have.
  - Every piece of text goes in as a string literal (`lit`), never as
    markup. Each paragraph is a `#block`, and spacing is `#v(.., weak:
    true)` with after + before added as Word does. Typst allows page and
    column breaks only at the top level, so paragraphs are split there.
  - **Nesting**: Typst stops at 64 levels of show rules, and a table costs
    about four. Tables nest 8 deep (`MAX_TABLES`); deeper ones lay their
    cells out one after another. Everything nests at most 12 (`MAX_DEPTH`).
    Reading recurses too, and a crafted file nests thousands deep (POI's
    `deep-table-cell.docx` overflowed the stack). So tables past 64,
    hyperlinks, fields and content controls past 64, and wrappers past 64
    are left out (`MAX_NESTING`).
  - Equations (OMML) become Typst maths and need a maths font: STIX Two
    Math from latex-rust (`mdedit_core::math::MATH_FONT`).
  - **Fonts**: Typst only falls back to fonts it was given, so the system
    fonts the document names are loaded from the shared fontdb, with
    same-width stand-ins (`font_list`) and script fallbacks for CJK,
    Arabic, Hebrew, Thai and Devanagari.
  - **Safety**: parts are capped as they unpack (`PART_LIMIT`,
    `TOTAL_LIMIT`), DTDs are refused, links are http, https or mailto only,
    and an OLE file (encrypted, or an old `.doc`) is told apart from a
    damaged one.
- **Spreadsheets: calamine 0.40** for values, styles and merged cells. The
  layout it doesn't expose (column widths, row heights, hidden rows and
  columns, frozen panes, grid lines) is read from each sheet's XML with
  quick-xml (`sheet.rs`). Number formats are ours (`numfmt.rs`), and the
  built-in ids use our table, because calamine writes 14 as `mm-dd-yy`.
  - `open_workbook_auto_from_rs` tries every format and reports only
    "Cannot detect file format". `sheet::open` picks the reader from the
    contents (OLE, or which workbook part the zip holds), so a damaged or
    encrypted file says what is wrong. A sheet that fails to read becomes a
    tab with the reason; the others still show.
  - A sheet stops at 4 million cells (`MAX_CELLS`) and says so.
- **`sheet_view.rs`** draws only the cells in view. The cells that scroll
  are an `overflow_scroll` area sized to the sheet. The frozen panes and
  the headers are overlays offset by the scroll handle's offset at render.
  Paint order is grid lines, fills, borders, text, then the selection.
  Borders sit on the grid line, so neighbours' borders share it.
  - **Fonts**: column widths are counted in the default font's digits, so
    a font that falls back to Inter is sized so its digits are as wide as
    the real font's (`Grid::fit_fonts`). Numbers that don't fit are
    measured with `layout_line` and show as `####`.
  - The selection is a fixed blue: the sheet is white whatever the theme.
- **GPUI: `cx.notify()` while a frame is being drawn is lost**, and so is
  `window.refresh()`. A canvas that measures its bounds in prepaint must
  ask for the next frame with `window.on_next_frame(.. notify ..)`.
  Otherwise a tab first shown after it was opened stayed blank: at start
  there are enough other frames to hide it. `PdfView`'s measure had the
  same flaw.
- **Corpus**: Apache POI's test data. 114 of 130 `.docx` typeset; the rest
  are fuzzer-made or truncated (13), encrypted (2) or an XML-entity attack,
  and say so. 748 of 798
  workbooks read; the rest are password-protected, damaged, or Excel 3/4,
  which calamine doesn't read. Every one of the 71 docx-rs fixtures
  typesets.
  Run them with `DOCX_DIR=… cargo test -p mdedit-pdf --release --lib
  every_sample_typesets -- --ignored --nocapture` and `XLSX_DIR=… cargo test
  -p mdedit-core --release --lib every_sample_reads -- --ignored
  --nocapture`.

## https and the EU trusted lists (after 2.2)

- **https** is rustls 0.23 (no default features; `std`, `tls12`) with
  `rustls-graviola` as the crypto provider, through ureq 3's
  `rustls-no-provider` and webpki roots. aws-lc-rs and ring were rejected
  as C.
  - graviola asserts its CPU features and panics without them, so
    `net::https_works()` checks first (x86-64: aes, pclmulqdq, bmi1, adx,
    avx, avx2; aarch64: neon, aes, pmull, sha2). Without them https URLs
    are refused with `NO_HTTPS`, and the EU lists setting is greyed out.
  - graviola verifies no P-521, which some servers (Hungary's trusted list)
    use, so `net::crypto()` adds ECDSA P-521/SHA-512 with the `p521` crate.
  - **Public addresses only**: a ureq `Resolver` (`PublicOnly`) refuses a
    lookup if any address isn't public, so every connection (redirects
    included) is checked, with no proxy. Timestamp services may be local
    (the person typed them) and follow up to 5 redirects; revocation
    follows none; the EU lists follow up to 5, public only.
- **EU trusted lists** (`mdedit-core/src/pdf/eu_list.rs`; app side
  `eu_lists.rs`). ETSI TS 119 612. The list of lists (LOTL) is believed
  only when signed by a certificate pinned in `pdf/eu/` (taken from LOTL
  399, see its README) or one learned through the Commission's pivot lists
  (only `ec.europa.eu` URLs). Each country's list must be signed by a
  certificate the LOTL names for that territory, and its territory must
  match.
  - **XML signatures** via bergshamra 0.12 (`rustcrypto` feature), with
    `trusted_keys_only`; mdedit's own checks come first: exactly one
    `ds:Signature`, a child of the root; exactly one Reference, `URI=""`,
    with the enveloped transform and only c14n besides; no DOCTYPE or
    entities. The list is then read with the signature skipped.
  - **What vouches**: a CA/QC service whose status at the signing time
    (from `ServiceHistory`) was granted or equivalent, not limited to
    website certificates, that issued a certificate in the chain (same
    subject and key), for a signer whose certificate carries qcStatements
    with QcCompliance. TSA/QTST services recognise timestamps.
  - **Kept** in the cache folder (`eu-lists/`), written whole or not at
    all, and checked again on every read (milliseconds per list). Fetched
    again after 7 days or past the LOTL's next update; a country whose
    fetch fails keeps its old list. 6 at a time, about 40 s for all;
    Cyprus's server sometimes resets the connection.
  - bergshamra's `rustcrypto` feature brings `kryptering`, a whole second
    RustCrypto generation (0.14, post-quantum included): the release binary
    grew by about 7 MB with all of this.
  - Live tests, ignored by default: `MDEDIT_EU_OUT=dir cargo test -p mdedit
    the_real_lists -- --ignored` fetches; `MDEDIT_EU_DIR=dir cargo test -p
    mdedit-core the_real_lists -- --ignored` reads them.
