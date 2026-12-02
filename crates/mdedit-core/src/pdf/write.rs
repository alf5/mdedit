//! Writing PDFs, just enough for annotations: reading the raw syntax of a
//! dictionary or array so it can be rewritten with one entry changed,
//! appending an update to an existing file, and making tiny one-page files
//! to preview a drawing with.
//!
//! An update is appended, never rewritten in place (PDF's "incremental
//! update"): the original bytes stay exactly as they were, so a digital
//! signature over them stays valid and the previous version is still in the
//! file.

/// PDF whitespace.
fn is_space(b: u8) -> bool {
    matches!(b, b' ' | b'\t' | b'\n' | b'\r' | b'\x0c' | b'\0')
}

fn is_delimiter(b: u8) -> bool {
    matches!(
        b,
        b'(' | b')' | b'<' | b'>' | b'[' | b']' | b'{' | b'}' | b'/' | b'%'
    )
}

/// Skip whitespace and comments from `i`.
fn skip_space(data: &[u8], mut i: usize) -> usize {
    while i < data.len() {
        if is_space(data[i]) {
            i += 1;
        } else if data[i] == b'%' {
            while i < data.len() && data[i] != b'\n' && data[i] != b'\r' {
                i += 1;
            }
        } else {
            break;
        }
    }
    i
}

/// The end of a run of regular characters (a number, keyword or name body).
fn regular_end(data: &[u8], mut i: usize) -> usize {
    while i < data.len() && !is_space(data[i]) && !is_delimiter(data[i]) {
        i += 1;
    }
    i
}

/// The end of a literal string starting at `i` (on its `(`).
fn literal_end(data: &[u8], mut i: usize) -> Option<usize> {
    let mut depth = 0usize;
    while i < data.len() {
        match data[i] {
            b'\\' => i += 1,
            b'(' => depth += 1,
            b')' => {
                depth -= 1;
                if depth == 0 {
                    return Some(i + 1);
                }
            }
            _ => {}
        }
        i += 1;
    }
    None
}

/// How deeply arrays and dictionaries may nest. Real files use a handful;
/// a hostile one could nest until the stack runs out.
const MAX_DEPTH: u32 = 64;

/// The end of the single value starting at `i` (no leading whitespace).
/// `n g R` counts as one value.
fn value_end(data: &[u8], i: usize) -> Option<usize> {
    value_end_at(data, i, 0)
}

fn value_end_at(data: &[u8], i: usize, depth: u32) -> Option<usize> {
    let b = *data.get(i)?;
    if depth > MAX_DEPTH {
        return None;
    }
    match b {
        b'(' => literal_end(data, i),
        b'<' if data.get(i + 1) == Some(&b'<') => container_end(data, i + 2, b">>", depth + 1),
        b'<' => data[i..].iter().position(|&c| c == b'>').map(|p| i + p + 1),
        b'[' => container_end(data, i + 1, b"]", depth + 1),
        b'/' => Some(regular_end(data, i + 1)),
        _ => {
            let end = regular_end(data, i);
            if end == i {
                return None;
            }
            // A number may be the start of a reference: `12 0 R`.
            let is_int = |s: &[u8]| !s.is_empty() && s.iter().all(u8::is_ascii_digit);
            if is_int(&data[i..end]) {
                let g = skip_space(data, end);
                let g_end = regular_end(data, g);
                if g_end > g && is_int(&data[g..g_end]) {
                    let r = skip_space(data, g_end);
                    if data.get(r) == Some(&b'R') && regular_end(data, r) == r + 1 {
                        return Some(r + 1);
                    }
                }
            }
            Some(end)
        }
    }
}

/// Skip values from `i` until `close` (`>>` or `]`); the index after it.
fn container_end(data: &[u8], mut i: usize, close: &[u8], depth: u32) -> Option<usize> {
    loop {
        i = skip_space(data, i);
        if data.get(i..)?.starts_with(close) {
            return Some(i + close.len());
        }
        i = value_end_at(data, i, depth)?;
    }
}

/// A dictionary's entries, raw: `<< /A 1 /B [2 3] >>` gives `("A", "1")` and
/// `("B", "[2 3]")`.
pub(crate) fn dict_entries(dict: &[u8]) -> Option<Vec<(&[u8], &[u8])>> {
    let mut i = skip_space(dict, 0);
    if !dict[i..].starts_with(b"<<") {
        return None;
    }
    i += 2;
    let mut out = Vec::new();
    loop {
        i = skip_space(dict, i);
        if dict[i..].starts_with(b">>") {
            return Some(out);
        }
        if dict.get(i) != Some(&b'/') {
            return None;
        }
        let key_end = regular_end(dict, i + 1);
        let key = &dict[i + 1..key_end];
        let v = skip_space(dict, key_end);
        let v_end = value_end(dict, v)?;
        out.push((key, &dict[v..v_end]));
        i = v_end;
    }
}

/// An array's items, raw.
pub(crate) fn array_items(array: &[u8]) -> Option<Vec<&[u8]>> {
    let mut i = skip_space(array, 0);
    if array.get(i) != Some(&b'[') {
        return None;
    }
    i += 1;
    let mut out = Vec::new();
    loop {
        i = skip_space(array, i);
        if array.get(i) == Some(&b']') {
            return Some(out);
        }
        let end = value_end(array, i)?;
        out.push(&array[i..end]);
        i = end;
    }
}

/// `12 0 R` as `(12, 0)`.
pub(crate) fn parse_ref(v: &[u8]) -> Option<(u32, i32)> {
    let s = std::str::from_utf8(v).ok()?;
    let mut parts = s.split_ascii_whitespace();
    let n = parts.next()?.parse().ok()?;
    let g = parts.next()?.parse().ok()?;
    (parts.next() == Some("R") && parts.next().is_none()).then_some((n, g))
}

/// What the end of a file says about it: where its last cross-reference
/// section is and what its trailer holds.
#[derive(Debug, PartialEq)]
pub(crate) struct Tail {
    /// Where the last cross-reference section starts.
    pub prev: usize,
    /// It's a cross-reference stream (PDF 1.5) rather than a table.
    pub stream: bool,
    pub size: u32,
    pub root: Vec<u8>,
    pub info: Option<Vec<u8>>,
    pub id: Option<Vec<u8>>,
    pub encrypted: bool,
}

/// Read the end of a PDF, or `None` if it isn't where `startxref` says (a
/// damaged file, which a reader can repair but an update can't build on).
pub(crate) fn read_tail(bytes: &[u8]) -> Option<Tail> {
    let from = bytes.len().saturating_sub(4096);
    let at = from + find_last(&bytes[from..], b"startxref")?;
    let n = skip_space(bytes, at + 9);
    let prev: usize = std::str::from_utf8(&bytes[n..regular_end(bytes, n)])
        .ok()?
        .parse()
        .ok()?;
    // The offset comes from the file: it may point anywhere.
    if prev >= bytes.len() {
        return None;
    }
    let start = skip_space(bytes, prev);
    let rest = bytes.get(start..)?;
    let (stream, dict_at) = if rest.starts_with(b"xref") {
        let t = start + find_first(rest, b"trailer")?;
        (false, skip_space(bytes, t + 7))
    } else {
        // `n g obj << ... >> stream`
        let obj = start + find_first(&rest[..rest.len().min(64)], b"obj")?;
        (true, skip_space(bytes, obj + 3))
    };
    let end = value_end(bytes, dict_at)?;
    let entries = dict_entries(&bytes[dict_at..end])?;
    let get = |k: &[u8]| {
        entries
            .iter()
            .find(|(key, _)| *key == k)
            .map(|e| e.1.to_vec())
    };
    let size = std::str::from_utf8(&get(b"Size")?)
        .ok()?
        .trim()
        .parse()
        .ok()?;
    Some(Tail {
        prev,
        stream,
        size,
        root: get(b"Root")?,
        info: get(b"Info"),
        id: get(b"ID"),
        encrypted: get(b"Encrypt").is_some(),
    })
}

fn find_last(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).rposition(|w| w == needle)
}

fn find_first(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

/// An object to write: its number, generation and body (what goes between
/// `obj` and `endobj`).
pub(crate) struct Obj {
    pub num: u32,
    pub generation: i32,
    pub body: Vec<u8>,
}

/// `original` with `objects` appended as an update. `size` is one more than
/// the highest object number now in use.
pub(crate) fn append(original: &[u8], tail: &Tail, mut objects: Vec<Obj>, size: u32) -> Vec<u8> {
    let mut out = original.to_vec();
    if !out.ends_with(b"\n") {
        out.push(b'\n');
    }
    let mut offsets: Vec<(u32, i32, usize)> = Vec::new();
    objects.sort_by_key(|o| o.num);
    for o in &objects {
        offsets.push((o.num, o.generation, out.len()));
        out.extend_from_slice(format!("{} {} obj\n", o.num, o.generation).as_bytes());
        out.extend_from_slice(&o.body);
        out.extend_from_slice(b"\nendobj\n");
    }
    let mut trailer =
        format!("/Size {} /Root ", if tail.stream { size + 1 } else { size }).into_bytes();
    trailer.extend_from_slice(&tail.root);
    if let Some(info) = &tail.info {
        trailer.extend_from_slice(b" /Info ");
        trailer.extend_from_slice(info);
    }
    if let Some(id) = &tail.id {
        trailer.extend_from_slice(b" /ID ");
        trailer.extend_from_slice(id);
    }
    trailer.extend_from_slice(format!(" /Prev {}", tail.prev).as_bytes());
    let xref_at = out.len();
    if tail.stream {
        // The original uses a cross-reference stream; so does the update,
        // listing itself too.
        let own = size;
        offsets.push((own, 0, xref_at));
        let mut data = Vec::new();
        for &(_, g, at) in &offsets {
            data.push(1u8);
            data.extend_from_slice(&(at as u32).to_be_bytes());
            data.extend_from_slice(&(g.clamp(0, 65535) as u16).to_be_bytes());
        }
        let index: Vec<String> = runs(&offsets)
            .iter()
            .map(|r| format!("{} {}", r.0, r.1))
            .collect();
        out.extend_from_slice(format!("{own} 0 obj\n<< /Type /XRef ").as_bytes());
        out.extend_from_slice(&trailer);
        out.extend_from_slice(
            format!(
                " /Index [{}] /W [1 4 2] /Length {} >>\nstream\n",
                index.join(" "),
                data.len()
            )
            .as_bytes(),
        );
        out.extend_from_slice(&data);
        out.extend_from_slice(b"\nendstream\nendobj\n");
    } else {
        out.extend_from_slice(b"xref\n");
        for (first, count) in runs(&offsets) {
            out.extend_from_slice(format!("{first} {count}\n").as_bytes());
            for &(n, g, at) in &offsets {
                if n >= first && n < first + count {
                    out.extend_from_slice(format!("{at:010} {g:05} n\r\n").as_bytes());
                }
            }
        }
        out.extend_from_slice(b"trailer\n<< ");
        out.extend_from_slice(&trailer);
        out.extend_from_slice(b" >>\n");
    }
    out.extend_from_slice(format!("startxref\n{xref_at}\n%%EOF\n").as_bytes());
    out
}

/// Runs of consecutive object numbers, as (first, count).
fn runs(offsets: &[(u32, i32, usize)]) -> Vec<(u32, u32)> {
    let mut nums: Vec<u32> = offsets.iter().map(|o| o.0).collect();
    nums.sort_unstable();
    nums.dedup();
    let mut out: Vec<(u32, u32)> = Vec::new();
    for n in nums {
        match out.last_mut() {
            Some((first, count)) if *first + *count == n => *count += 1,
            _ => out.push((n, 1)),
        }
    }
    out
}

/// A stream object's body.
pub(crate) fn stream(dict: &str, data: &[u8]) -> Vec<u8> {
    let mut out = format!("<< {dict} /Length {} >>\nstream\n", data.len()).into_bytes();
    out.extend_from_slice(data);
    out.extend_from_slice(b"\nendstream");
    out
}

/// Bytes as a PDF hex string, which needs no escaping.
pub(crate) fn hex_string(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2 + 2);
    s.push('<');
    for b in bytes {
        s.push_str(&format!("{b:02X}"));
    }
    s.push('>');
    s
}

/// Text for a PDF text string (titles, /Contents): UTF-16BE with a mark.
pub(crate) fn text_string(text: &str) -> String {
    let mut bytes = vec![0xfe, 0xff];
    for u in text.encode_utf16() {
        bytes.extend_from_slice(&u.to_be_bytes());
    }
    hex_string(&bytes)
}

/// A number as PDF writes it: no exponent, no needless digits.
pub(crate) fn num(v: f64) -> String {
    let v = if v.abs() < 1e-6 { 0. } else { v };
    let s = format!("{v:.4}");
    let s = s.trim_end_matches('0').trim_end_matches('.');
    if s == "-0" { "0".into() } else { s.into() }
}

/// A whole one-page PDF: `content` drawn on a `width` by `height` page with
/// `resources`.
pub(crate) fn one_page(width: f64, height: f64, resources: &str, content: &[u8]) -> Vec<u8> {
    let mut out = b"%PDF-1.7\n".to_vec();
    let objects = [
        b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
        b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
        format!(
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 {} {}] /Resources {resources} /Contents 4 0 R >>",
            num(width),
            num(height)
        )
        .into_bytes(),
        stream("", content),
    ];
    let mut offsets = Vec::new();
    for (i, body) in objects.iter().enumerate() {
        offsets.push(out.len());
        out.extend_from_slice(format!("{} 0 obj\n", i + 1).as_bytes());
        out.extend_from_slice(body);
        out.extend_from_slice(b"\nendobj\n");
    }
    let xref = out.len();
    out.extend_from_slice(
        format!("xref\n0 {}\n0000000000 65535 f\r\n", objects.len() + 1).as_bytes(),
    );
    for at in offsets {
        out.extend_from_slice(format!("{at:010} 00000 n\r\n").as_bytes());
    }
    out.extend_from_slice(
        format!(
            "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n",
            objects.len() + 1
        )
        .as_bytes(),
    );
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_dictionaries_and_arrays() {
        let d = b"<< /Type /Page /Annots [ 5 0 R <</A (x\\)y)>> 7 0 R ] /Rect [0 0 1 1]\n\
                  /Contents 12 0 R /S (a (nested) \\) one) /H <414243> /N << /D 1 >> /K true >>";
        let entries = dict_entries(d).unwrap();
        let keys: Vec<&[u8]> = entries.iter().map(|e| e.0).collect();
        assert_eq!(
            keys,
            [
                &b"Type"[..],
                b"Annots",
                b"Rect",
                b"Contents",
                b"S",
                b"H",
                b"N",
                b"K"
            ]
        );
        assert_eq!(entries[3].1, b"12 0 R");
        assert_eq!(entries[4].1, b"(a (nested) \\) one)");
        let annots = array_items(entries[1].1).unwrap();
        assert_eq!(annots, [&b"5 0 R"[..], b"<</A (x\\)y)>>", b"7 0 R"]);
        assert_eq!(parse_ref(annots[0]), Some((5, 0)));
        assert_eq!(parse_ref(b"5 0"), None);
        assert_eq!(array_items(b"[]").unwrap().len(), 0);
        assert_eq!(array_items(b"[1 2 R 3]").unwrap(), [&b"1 2 R"[..], b"3"]);
    }

    #[test]
    fn a_hostile_file_is_refused_not_crashed_on() {
        // An offset past the end, or one too large to add to.
        assert_eq!(read_tail(b"%PDF-1.7\nstartxref\n999999\n%%EOF"), None);
        let huge = format!("%PDF-1.7\nstartxref\n{}\n%%EOF", usize::MAX);
        assert_eq!(read_tail(huge.as_bytes()), None);
        // Nesting far past anything real.
        let deep = "[".repeat(1_000_000);
        assert_eq!(array_items(deep.as_bytes()), None);
        let deep = format!("<< /A {} >>", "<<".repeat(1_000_000));
        assert_eq!(dict_entries(deep.as_bytes()), None);
        let deep = format!(
            "%PDF-1.7\nxref\ntrailer\n<< /Size 1 /Root {} >>\nstartxref\n9\n%%EOF",
            "[".repeat(1_000_000)
        );
        assert_eq!(read_tail(deep.as_bytes()), None);
        // Unclosed, at every level.
        assert_eq!(array_items(b"[1 [2"), None);
        assert_eq!(dict_entries(b"<< /A [1"), None);
    }

    #[test]
    fn writes_numbers_plainly() {
        assert_eq!(num(1.0), "1");
        assert_eq!(num(-0.5), "-0.5");
        assert_eq!(num(1e-9), "0");
        assert_eq!(num(12.34567), "12.3457");
    }

    #[test]
    fn a_one_page_file_reads_back() {
        let pdf = one_page(100., 50., "<< >>", b"0 0 1 rg 0 0 10 10 re f");
        let tail = read_tail(&pdf).unwrap();
        assert_eq!(tail.size, 5);
        assert_eq!(tail.root, b"1 0 R");
        assert!(!tail.stream && !tail.encrypted);
        let doc = super::super::Document::open(std::sync::Arc::new(pdf), "").unwrap();
        assert_eq!(doc.page_size(0), (100., 50.));
    }

    #[test]
    fn an_update_replaces_an_object_and_keeps_the_original() {
        let pdf = one_page(100., 50., "<< >>", b"");
        let tail = read_tail(&pdf).unwrap();
        let page = Obj {
            num: 3,
            generation: 0,
            body: b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 300 200] >>".to_vec(),
        };
        let updated = append(&pdf, &tail, vec![page], tail.size);
        assert!(updated.starts_with(&pdf));
        let doc = super::super::Document::open(std::sync::Arc::new(updated.clone()), "").unwrap();
        assert_eq!(doc.page_size(0), (300., 200.));
        // And it can be updated again.
        let tail2 = read_tail(&updated).unwrap();
        assert_eq!(
            tail2.prev,
            pdf.len()
                + updated[pdf.len()..]
                    .windows(4)
                    .position(|w| w == b"xref")
                    .unwrap()
        );
        assert_eq!(tail2.size, 5);
    }
}
