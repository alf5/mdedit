//! The selection toolbar: which of its buttons make sense for a selection,
//! which formats the selection already has, and turning a format on or off
//! so that what the button shows and what a click does always agree.
//!
//! A lit button has to undo its format, wherever in the formatted text the
//! selection sits. The parse kept for drawing only knows how each character
//! looks, not which `**` closes which span, so turning a format off reads
//! the elements again with pulldown-cmark: only the block of lines around
//! the selection, since inline formats never cross a blank line.

use std::ops::Range;

use pulldown_cmark::{BrokenLink, CowStr, Event, Parser, Tag, TagEnd};

use crate::buffer::{Change, Edit, Selection, line_start, map_pos};
use crate::edit::{Prefix, line_prefix};
use crate::syntax::{LineKind, MarkupKind, Syntax, options};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Inline {
    Bold,
    Italic,
    Strike,
    Code,
    Link,
}

impl Inline {
    pub const ALL: [Inline; 5] = [
        Inline::Bold,
        Inline::Italic,
        Inline::Strike,
        Inline::Code,
        Inline::Link,
    ];

    /// What wraps a selection to give it this format. Links are made by
    /// the editor, which asks for the address.
    fn marker(self) -> &'static str {
        match self {
            Inline::Bold => "**",
            Inline::Italic => "*",
            Inline::Strike => "~~",
            Inline::Code => "`",
            Inline::Link => "",
        }
    }
}

/// The formats the whole selection has.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Active {
    pub bold: bool,
    pub italic: bool,
    pub strike: bool,
    pub code: bool,
    pub link: bool,
}

impl Active {
    pub fn has(&self, f: Inline) -> bool {
        match f {
            Inline::Bold => self.bold,
            Inline::Italic => self.italic,
            Inline::Strike => self.strike,
            Inline::Code => self.code,
            Inline::Link => self.link,
        }
    }

    fn set(&mut self, f: Inline, on: bool) {
        match f {
            Inline::Bold => self.bold = on,
            Inline::Italic => self.italic = on,
            Inline::Strike => self.strike = on,
            Inline::Code => self.code = on,
            Inline::Link => self.link = on,
        }
    }
}

/// What the toolbar over a selection offers.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Toolbar {
    pub active: Active,
    /// Inside inline code, where only the code button means anything:
    /// `**` there is just two asterisks.
    pub code_only: bool,
    /// H1–H3: the selection is plain paragraphs and ATX headings.
    pub headings: bool,
    /// The level every selected line already is, lit among H1–H3.
    pub level: Option<u8>,
    /// Quote and list: the selection is plain paragraphs only.
    pub blocks: bool,
}

/// What the toolbar shows for `sel`, or `None` for no toolbar: nothing
/// selected, or a selection in code, frontmatter, raw HTML or a formula,
/// where formatting would only type markup into the text.
pub fn toolbar(text: &str, syntax: &Syntax, sel: Selection) -> Option<Toolbar> {
    if sel.is_empty() || syntax.lines.is_empty() {
        return None;
    }
    let r = sel.range();
    if syntax
        .maths
        .iter()
        .any(|m| m.start <= r.start && r.end <= m.end)
    {
        return None;
    }
    let first = syntax.line_at(r.start);
    let last = syntax.line_at(r.end);
    let mut plain = true;
    let mut levels = Vec::new();
    for l in first..=last {
        let line = &syntax.lines[l];
        // A selection ending at a line's very start doesn't take it in.
        if l > first && l == last && r.end == line.range.start {
            break;
        }
        match line.kind {
            LineKind::Code
            | LineKind::FenceOpen
            | LineKind::FenceClose
            | LineKind::Meta
            | LineKind::Html => return None,
            LineKind::Blank => {}
            _ if line.quote > 0 || line.list > 0 => plain = false,
            LineKind::Paragraph => levels.push(0),
            LineKind::Heading(n) => {
                let setext = syntax
                    .lines
                    .get(l + 1)
                    .is_some_and(|n| n.kind == LineKind::SetextUnderline);
                if setext {
                    plain = false;
                } else {
                    levels.push(n);
                }
            }
            LineKind::Table | LineKind::Hr | LineKind::SetextUnderline => plain = false,
        }
    }
    let active = active(text, syntax, sel);
    let plain = plain && !levels.is_empty();
    let level = levels
        .first()
        .copied()
        .filter(|&n| n > 0 && levels.iter().all(|&m| m == n));
    Some(Toolbar {
        active,
        code_only: active.code,
        headings: plain && !active.code,
        level: level.filter(|_| plain),
        blocks: plain && !active.code && levels.iter().all(|&n| n == 0),
    })
}

/// One inline element of the source: its whole range, and the delimiters
/// at either end of it (`**`, `` ` ``, `[` and `](url)`).
#[derive(Clone, Debug, PartialEq, Eq)]
struct Element {
    kind: Inline,
    range: Range<usize>,
    open: Range<usize>,
    close: Range<usize>,
}

impl Element {
    fn content(&self) -> Range<usize> {
        self.open.end..self.close.start
    }
}

/// The lines around `r` that its inline elements can belong to: out to a
/// blank line or code, which no inline format crosses.
fn chunk(syntax: &Syntax, r: &Range<usize>) -> Range<usize> {
    let stop = |k: LineKind| {
        matches!(
            k,
            LineKind::Blank
                | LineKind::Code
                | LineKind::FenceOpen
                | LineKind::FenceClose
                | LineKind::Meta
        )
    };
    let mut first = syntax.line_at(r.start);
    while first > 0 && !stop(syntax.lines[first - 1].kind) {
        first -= 1;
    }
    let mut last = syntax.line_at(r.end);
    while last + 1 < syntax.lines.len() && !stop(syntax.lines[last + 1].kind) {
        last += 1;
    }
    syntax.lines[first].range.start..syntax.lines[last].range.end
}

/// The inline elements of the block around `r`, in source order.
fn elements(text: &str, syntax: &Syntax, r: &Range<usize>) -> Vec<Element> {
    let block = chunk(syntax, r);
    let base = block.start;
    let frag = &text[block];
    // A reference link's definition can be anywhere in the document, so
    // the block alone doesn't know it; the full parse does.
    let mut known = |link: BrokenLink| {
        let span = link.span.start + base..link.span.end + base;
        syntax
            .links
            .iter()
            .any(|l| span.start <= l.range.start && l.range.end <= span.end)
            .then(|| (CowStr::from(""), CowStr::from("")))
    };
    let parser = Parser::new_with_broken_link_callback(frag, options(), Some(&mut known));
    let mut out = Vec::new();
    // An open link, and the extent of what's inside it so far.
    let mut link: Option<(Range<usize>, Option<Range<usize>>)> = None;
    for (ev, range) in parser.into_offset_iter() {
        let range = range.start + base..range.end + base;
        if let Some((outer, inner)) = &mut link
            && *outer != range
        {
            *inner = Some(match inner.take() {
                Some(i) => i.start.min(range.start)..i.end.max(range.end),
                None => range.clone(),
            });
        }
        match ev {
            Event::Start(Tag::Strong) => out.push(delimited(Inline::Bold, range, 2)),
            Event::Start(Tag::Emphasis) => out.push(delimited(Inline::Italic, range, 1)),
            Event::Start(Tag::Strikethrough) => {
                let n = if text[range.clone()].starts_with("~~") {
                    2
                } else {
                    1
                };
                out.push(delimited(Inline::Strike, range, n));
            }
            Event::Start(Tag::Link { .. }) => {
                link = Some((range, None));
            }
            Event::End(TagEnd::Link) => {
                if let Some((outer, inner)) = link.take() {
                    // An empty link's text: remove all of it.
                    let inner = inner.unwrap_or(outer.end..outer.end);
                    out.push(Element {
                        kind: Inline::Link,
                        open: outer.start..inner.start,
                        close: inner.end..outer.end,
                        range: outer,
                    });
                }
            }
            Event::Code(_) => {
                let s = &text[range.clone()];
                let ticks = s.len() - s.trim_start_matches('`').len();
                let inner = &s[ticks..s.len() - ticks];
                // `` a`b ``: one space of padding inside each run.
                let pad = usize::from(
                    inner.len() > 2
                        && inner.starts_with(' ')
                        && inner.ends_with(' ')
                        && !inner.trim().is_empty(),
                );
                let n = ticks + pad;
                out.push(Element {
                    kind: Inline::Code,
                    open: range.start..range.start + n,
                    close: range.end - n..range.end,
                    range,
                });
            }
            _ => {}
        }
    }
    out.sort_by_key(|e| (e.range.start, std::cmp::Reverse(e.range.end)));
    out
}

fn delimited(kind: Inline, range: Range<usize>, n: usize) -> Element {
    Element {
        kind,
        open: range.start..range.start + n,
        close: range.end - n..range.end,
        range,
    }
}

/// Is every character of `gap` blank, or a list, quote or heading marker?
/// Those can sit between formatted stretches of a selection across lines.
fn ignorable(text: &str, syntax: &Syntax, gap: Range<usize>) -> bool {
    let mut at = gap.start;
    for m in syntax.markup_in(gap.clone()) {
        let block = matches!(
            m.kind,
            MarkupKind::Bullet
                | MarkupKind::Number
                | MarkupKind::TaskBox(_)
                | MarkupKind::QuotePrefix
                | MarkupKind::HeadingPrefix
        );
        if !block || m.range.end <= at {
            continue;
        }
        let s = m.range.start.max(at).min(gap.end);
        if !text[at..s].trim().is_empty() {
            return false;
        }
        at = m.range.end.min(gap.end);
    }
    text[at..gap.end].trim().is_empty()
}

/// Whether the elements of `kind` cover every character of `r` that is
/// not blank or a block marker.
fn covers(text: &str, syntax: &Syntax, els: &[Element], kind: Inline, r: &Range<usize>) -> bool {
    let mut at = r.start;
    let mut any = false;
    for e in els.iter().filter(|e| e.kind == kind) {
        if e.range.end <= at || e.range.start >= r.end {
            continue;
        }
        if e.range.start > at && !ignorable(text, syntax, at..e.range.start) {
            return false;
        }
        any = true;
        at = at.max(e.range.end);
        if at >= r.end {
            break;
        }
    }
    any && (at >= r.end || ignorable(text, syntax, at..r.end))
}

/// The formats every word of the selection has.
pub fn active(text: &str, syntax: &Syntax, sel: Selection) -> Active {
    let mut out = Active::default();
    if sel.is_empty() {
        return out;
    }
    let r = sel.range();
    let els = elements(text, syntax, &r);
    for f in Inline::ALL {
        out.set(f, covers(text, syntax, &els, f, &r));
    }
    out
}

/// The outermost elements of `kind` that overlap `r`.
fn touching(els: &[Element], kind: Inline, r: &Range<usize>) -> Vec<Element> {
    let mut out: Vec<Element> = Vec::new();
    for e in els.iter().filter(|e| e.kind == kind) {
        if e.range.start >= r.end || e.range.end <= r.start {
            continue;
        }
        if out.last().is_some_and(|o| o.range.end >= e.range.end) {
            continue;
        }
        out.push(e.clone());
    }
    out
}

/// The toolbar's button for `kind` pressed with `sel` selected: take the
/// format off if the whole selection has it, otherwise put it on all of
/// it. `None` for a link to make, which needs an address the editor asks
/// for, and for no selection, where the plain marker commands apply.
pub fn toggle(text: &str, syntax: &Syntax, sel: Selection, kind: Inline) -> Option<Change> {
    if sel.is_empty() {
        return None;
    }
    let r = sel.range();
    let els = elements(text, syntax, &r);
    if covers(text, syntax, &els, kind, &r) {
        return Some(remove(text, &els, sel, kind));
    }
    if kind == Inline::Link {
        return None;
    }
    Some(apply(text, &els, sel, kind))
}

/// Take `kind` off the selection. A link or a code span goes as a whole;
/// bold, italic and strikethrough come off just the selected stretch, so
/// selecting one word of a bold sentence and unbolding it leaves the rest
/// bold.
fn remove(text: &str, els: &[Element], sel: Selection, kind: Inline) -> Change {
    let r = sel.range();
    let mut edits = Vec::new();
    for e in touching(els, kind, &r) {
        let content = e.content();
        let s = r.start.max(content.start);
        let t = r.end.min(content.end);
        if matches!(kind, Inline::Link | Inline::Code) || s >= t {
            edits.push(Edit::delete(e.open.clone()));
            edits.push(Edit::delete(e.close.clone()));
            continue;
        }
        // Where the stretch before the selection ends, not counting space
        // and the openers of anything that runs on into the selection; and
        // where the stretch after it starts, likewise for closers.
        let left_end = trim_end(text, els, content.start, s);
        let right_start = trim_start(text, els, t, content.end);
        // `__` can't close or open mid-word; `**` can, and looks the same.
        let marker = if text[e.open.clone()].starts_with('_') {
            "*".repeat(e.open.len())
        } else {
            text[e.open.clone()].to_string()
        };
        let keep = |edits: &mut Vec<Edit>, range: Range<usize>| {
            if text[range.clone()] != marker {
                edits.push(Edit::replace(range, marker.clone()));
            }
        };
        if left_end > content.start {
            keep(&mut edits, e.open.clone());
            edits.push(Edit::insert(left_end, marker.clone()));
        } else {
            edits.push(Edit::delete(e.open.clone()));
        }
        if right_start < content.end {
            edits.push(Edit::insert(right_start, marker.clone()));
            keep(&mut edits, e.close.clone());
        } else {
            edits.push(Edit::delete(e.close.clone()));
        }
    }
    let selection = Selection::new(
        map_pos(sel.anchor, &edits, sel.anchor <= sel.head),
        map_pos(sel.head, &edits, sel.head < sel.anchor),
    );
    Change { edits, selection }
}

/// `from..to` without trailing space or openers of elements that end past
/// `to`.
fn trim_end(text: &str, els: &[Element], from: usize, mut to: usize) -> usize {
    loop {
        let t = text[from..to].trim_end().len() + from;
        let t = els
            .iter()
            .find(|e| e.open.end == t && e.open.start >= from && e.range.end > to)
            .map_or(t, |e| e.open.start);
        if t == to {
            return to;
        }
        to = t;
    }
}

/// `from..to` without leading space or closers of elements that start
/// before `from`.
fn trim_start(text: &str, els: &[Element], mut from: usize, to: usize) -> usize {
    loop {
        let f = to - text[from..to].trim_start().len();
        let f = els
            .iter()
            .find(|e| e.close.start == f && e.close.end <= to && e.range.start < from)
            .map_or(f, |e| e.close.end);
        if f == from {
            return from;
        }
        from = f;
    }
}

/// Put `kind` on the whole selection. Elements of the same kind that it
/// overlaps merge into it, so bolding across the edge of a bold word gives
/// one bold stretch instead of `**` nested in `**`. Each line is wrapped on
/// its own, after its list, quote or heading marker.
fn apply(text: &str, els: &[Element], sel: Selection, kind: Inline) -> Change {
    let r = sel.range();
    let merged = touching(els, kind, &r);
    let start = merged
        .iter()
        .map(|e| e.range.start)
        .fold(r.start, usize::min);
    let end = merged.iter().map(|e| e.range.end).fold(r.end, usize::max);
    let drop: Vec<Range<usize>> = merged
        .iter()
        .flat_map(|e| [e.open.clone(), e.close.clone()])
        .collect();
    let marker = kind.marker();
    let mut out = String::new();
    let mut first_in = None;
    let mut last_in = 0;
    let mut next = start;
    for (i, piece) in text[start..end].split('\n').enumerate() {
        if i > 0 {
            out.push('\n');
        }
        let at = next;
        next += piece.len() + 1;
        // The kept text of this line, as source ranges.
        let mut kept = String::new();
        let mut pos = at;
        let mut skip = if at == line_start(text, at) {
            block_prefix(piece)
        } else {
            0
        };
        for d in drop
            .iter()
            .filter(|d| d.start >= at && d.end <= at + piece.len())
        {
            kept.push_str(&text[pos..d.start]);
            pos = d.end;
        }
        kept.push_str(&text[pos..at + piece.len()]);
        skip = skip.min(kept.len());
        let (prefix, body) = kept.split_at(skip);
        out.push_str(prefix);
        let lead = body.len() - body.trim_start().len();
        let trimmed = body.trim();
        out.push_str(&body[..lead]);
        if trimmed.is_empty() {
            out.push_str(&body[lead..]);
            continue;
        }
        out.push_str(marker);
        let from = start + out.len();
        first_in.get_or_insert(from);
        out.push_str(trimmed);
        last_in = start + out.len();
        out.push_str(marker);
        out.push_str(&body[lead + trimmed.len()..]);
    }
    let from = first_in.unwrap_or(start);
    let to = last_in.max(from);
    let selection = if sel.reversed() {
        Selection::new(to, from)
    } else {
        Selection::new(from, to)
    };
    Change {
        edits: vec![Edit::replace(start..end, out)],
        selection,
    }
}

/// How much of a line is its block markers: indent, then any run of
/// quote, list, task and heading prefixes.
fn block_prefix(line: &str) -> usize {
    let mut at = 0;
    loop {
        let (indent, prefix, len) = line_prefix(&line[at..]);
        if prefix == Prefix::None {
            return at;
        }
        at += indent + len;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::buffer::apply as apply_edits;
    use crate::syntax::parse;

    /// `text` with the selection marked by `«` and `»`.
    fn split(marked: &str) -> (String, Selection) {
        let a = marked.find('«').unwrap();
        let b = marked.find('»').unwrap() - '«'.len_utf8();
        (marked.replace(['«', '»'], ""), Selection::new(a, b))
    }

    fn mark(text: &str, sel: Selection) -> String {
        let r = sel.range();
        format!(
            "{}«{}»{}",
            &text[..r.start],
            &text[r.clone()],
            &text[r.end..]
        )
    }

    fn press(marked: &str, kind: Inline) -> String {
        let (mut text, sel) = split(marked);
        let syntax = parse(&text);
        let c = toggle(&text, &syntax, sel, kind).expect("a change");
        apply_edits(&mut text, &c.edits);
        mark(&text, c.selection)
    }

    fn bar(marked: &str) -> Option<Toolbar> {
        let (text, sel) = split(marked);
        toolbar(&text, &parse(&text), sel)
    }

    fn lit(marked: &str) -> Active {
        bar(marked).expect("a toolbar").active
    }

    #[test]
    fn lights_what_the_whole_selection_has() {
        assert!(lit("a **«bold»** c").bold);
        assert!(lit("a «**bold**» c").bold);
        assert!(!lit("a **«bold** c»").bold);
        assert!(lit("**a *«b»* c**").bold);
        assert!(lit("**a *«b»* c**").italic);
        assert!(!lit("**a «*b* c»**").italic);
        assert!(lit("***«bi»***").italic);
        assert!(lit("x ~«s»~ y").strike);
        assert!(lit("see [«the» site](http://u)").link);
        assert!(lit("see [[«Note»]]").link);
        assert!(lit("run `«ls»` now").code);
        // Across list items, the bullets between don't count.
        assert!(lit("- **«a**\n- **b»**").bold);
        assert_eq!(lit("plain «text» here"), Active::default());
    }

    #[test]
    fn unbolding_part_of_a_bold_stretch_leaves_the_rest_bold() {
        assert_eq!(
            press("**one «two» three**", Inline::Bold),
            "**one** «two» **three**"
        );
        assert_eq!(press("**«one» two**", Inline::Bold), "«one» **two**");
        assert_eq!(press("**one «two»**", Inline::Bold), "**one** «two»");
        assert_eq!(press("a **«bold»** c", Inline::Bold), "a «bold» c");
        assert_eq!(press("a «**bold**» c", Inline::Bold), "a «bold» c");
        assert_eq!(press("__one «two»__", Inline::Bold), "**one** «two»");
        assert_eq!(press("**ab«cd»ef**", Inline::Bold), "**ab**«cd»**ef**");
    }

    #[test]
    fn unformatting_keeps_other_formats_nested_right() {
        assert_eq!(press("***«bi»***", Inline::Italic), "**«bi»**");
        assert_eq!(press("***«bi»***", Inline::Bold), "*«bi»*");
        assert_eq!(press("*a **«b»** c*", Inline::Italic), "*a* **«b»** *c*");
        assert_eq!(press("*x **y** «z»*", Inline::Italic), "*x **y*** «z»");
    }

    #[test]
    fn bolding_across_a_bold_edge_merges() {
        assert_eq!(press("«a **bo»ld** c", Inline::Bold), "**«a bold»** c");
        assert_eq!(press("a «b» c", Inline::Bold), "a **«b»** c");
        assert_eq!(press("a «b »c", Inline::Italic), "a *«b»* c");
    }

    #[test]
    fn each_line_is_wrapped_after_its_marker() {
        assert_eq!(press("- «a\n- b»", Inline::Bold), "- **«a**\n- **b»**");
        assert_eq!(press("«> a\n> b»", Inline::Strike), "> ~~«a~~\n> ~~b»~~");
        assert_eq!(press("«# Title»", Inline::Italic), "# *«Title»*");
    }

    #[test]
    fn links_and_code_come_off_whole() {
        assert_eq!(
            press("see [the «site»](http://u)", Inline::Link),
            "see the «site»"
        );
        assert_eq!(press("see [[t|«al»]]", Inline::Link), "see «al»");
        assert_eq!(
            press("see <«http://x.y»>", Inline::Link),
            "see «http://x.y»"
        );
        assert_eq!(press("run `l«s»` now", Inline::Code), "run l«s» now");
        assert_eq!(press("run «`ls`» now", Inline::Code), "run «ls» now");
        let (text, sel) = split("plain «text»");
        assert!(toggle(&text, &parse(&text), sel, Inline::Link).is_none());
    }

    #[test]
    fn a_reference_link_defined_elsewhere_still_counts() {
        let marked = "see [«x»][r] here\n\nmore\n\n[r]: http://u";
        assert!(lit(marked).link);
        assert_eq!(
            press(marked, Inline::Link),
            "see «x» here\n\nmore\n\n[r]: http://u"
        );
    }

    #[test]
    fn which_buttons_show_where() {
        let full = bar("plain «text»").unwrap();
        assert!(full.headings && full.blocks && full.level.is_none());
        let h = bar("## Some «title»").unwrap();
        assert!(h.headings && !h.blocks);
        assert_eq!(h.level, Some(2));
        for inline_only in [
            "- an «item»",
            "1. an «item»",
            "- [ ] a «task»",
            "> a «quote»",
            "> [!NOTE]\n> a «callout»",
            "| a | b |\n|---|---|\n| «c» | d |",
            "Setext «title»\n===",
            "«para\n- item»",
        ] {
            let b = bar(inline_only).unwrap();
            assert!(!b.headings && !b.blocks, "{inline_only}");
        }
        let code = bar("run `«ls»` now").unwrap();
        assert!(code.code_only && !code.headings && !code.blocks);
        for none in [
            "```\n«code»\n```",
            "---\ntitle: «x»\n---\nbody",
            "a $«x^2»$ b",
            "«text\n```\ncode»\n```",
        ] {
            assert!(bar(none).is_none(), "{none}");
        }
    }
}
