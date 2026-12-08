//! Excel number formats: how a cell's value reads, from its format code.
//!
//! A code has up to four sections (`positive;negative;zero;text`), each
//! made of digit placeholders (`0 # ?`), a decimal point, thousands
//! separators, `%`, `E+00`, fractions (`# ?/?`), date and time parts (`yyyy
//! mm dd hh:mm:ss AM/PM`, elapsed `[h]`), literal text (`"…"`, `\x`), colours
//! (`[Red]`) and conditions (`[>=100]`). Locale tags (`[$-409]`) are
//! skipped and currency tags (`[$€-407]`) give their symbol. Names of
//! months and days are English.

/// A value as a format code shows it, with the colour the code asks for.
#[derive(Clone, Debug, PartialEq)]
pub struct Formatted {
    pub text: String,
    pub color: Option<[u8; 3]>,
}

impl Formatted {
    fn plain(text: String) -> Self {
        Formatted { text, color: None }
    }
}

/// The format code of one of Excel's built-in formats.
pub fn builtin(id: u32) -> Option<&'static str> {
    Some(match id {
        0 => "General",
        1 => "0",
        2 => "0.00",
        3 => "#,##0",
        4 => "#,##0.00",
        9 => "0%",
        10 => "0.00%",
        11 => "0.00E+00",
        12 => "# ?/?",
        13 => "# ??/??",
        14 => "m/d/yyyy",
        15 => "d-mmm-yy",
        16 => "d-mmm",
        17 => "mmm-yy",
        18 => "h:mm AM/PM",
        19 => "h:mm:ss AM/PM",
        20 => "h:mm",
        21 => "h:mm:ss",
        22 => "m/d/yyyy h:mm",
        37 => "#,##0 ;(#,##0)",
        38 => "#,##0 ;[Red](#,##0)",
        39 => "#,##0.00;(#,##0.00)",
        40 => "#,##0.00;[Red](#,##0.00)",
        45 => "mm:ss",
        46 => "[h]:mm:ss",
        47 => "mmss.0",
        48 => "##0.0E+0",
        49 => "@",
        _ => return None,
    })
}

/// Whether a code shows dates or times.
pub fn is_date(code: &str) -> bool {
    let section = split_sections(code).into_iter().next().unwrap_or_default();
    tokenize(&section)
        .tokens
        .iter()
        .any(|t| matches!(t, Tok::Date(_)))
}

/// Excel's "General": integers as they are, other numbers to about ten
/// significant digits, very large or small ones in scientific notation.
pub fn general(v: f64) -> String {
    if !v.is_finite() {
        return "#NUM!".into();
    }
    if v == 0. {
        return "0".into();
    }
    let a = v.abs();
    if !(1e-9..1e11).contains(&a) {
        let s = format!("{v:.5E}");
        // `1.23450E11` → `1.2345E+11`
        let (mant, exp) = s.split_once('E').unwrap_or((&s, "0"));
        let mant = trim_zeros(mant);
        let exp: i32 = exp.parse().unwrap_or(0);
        return format!("{mant}E{}{:02}", if exp < 0 { '-' } else { '+' }, exp.abs());
    }
    if v.fract() == 0. {
        return format!("{}", v as i64);
    }
    let int_digits = (a.log10().floor() as i32 + 1).max(1);
    let decimals = (10 - int_digits).clamp(0, 10) as usize;
    trim_zeros(&format!("{v:.decimals$}")).to_string()
}

fn trim_zeros(s: &str) -> &str {
    if s.contains('.') {
        s.trim_end_matches('0').trim_end_matches('.')
    } else {
        s
    }
}

/// A number in `code`. Dates count days from 1900 (or 1904).
pub fn format_number(v: f64, code: &str, date1904: bool) -> Formatted {
    let code = code.trim();
    if code.is_empty() || code.eq_ignore_ascii_case("general") {
        return Formatted::plain(general(v));
    }
    let sections = split_sections(code);
    let parsed: Vec<Section> = sections.iter().map(|s| tokenize(s)).collect();
    let (section, abs) = pick(&parsed, v);
    let Some(section) = section else {
        return Formatted::plain(general(v));
    };
    let value = if abs { v.abs() } else { v };
    let text = render(section, value, date1904);
    Formatted {
        text,
        color: section.color,
    }
}

/// Text in `code`: its fourth section, or the first if that has `@`.
pub fn format_text(text: &str, code: &str) -> Formatted {
    let sections = split_sections(code);
    let section = match sections.len() {
        4 => Some(tokenize(&sections[3])),
        1 => {
            let s = tokenize(&sections[0]);
            s.tokens.iter().any(|t| matches!(t, Tok::Text)).then_some(s)
        }
        _ => None,
    };
    let Some(section) = section else {
        return Formatted::plain(text.to_string());
    };
    let mut out = String::new();
    for t in &section.tokens {
        match t {
            Tok::Text => out.push_str(text),
            Tok::Lit(s) => out.push_str(s),
            _ => {}
        }
    }
    Formatted {
        text: out,
        color: section.color,
    }
}

/// The section for `v`, and whether it shows the value without its sign.
fn pick(sections: &[Section], v: f64) -> (Option<&Section>, bool) {
    if sections.iter().any(|s| s.condition.is_some()) {
        for s in sections.iter().take(3) {
            if let Some((op, n)) = &s.condition {
                let hit = match op.as_str() {
                    ">" => v > *n,
                    ">=" => v >= *n,
                    "<" => v < *n,
                    "<=" => v <= *n,
                    "=" => v == *n,
                    "<>" => v != *n,
                    _ => false,
                };
                if hit {
                    return (
                        Some(s),
                        v < 0. && s.condition.as_ref().is_some_and(|c| c.1 <= 0.),
                    );
                }
            }
        }
        // The first section without a condition takes the rest.
        let rest = sections
            .iter()
            .take(3)
            .find(|s| s.condition.is_none() && !s.is_text_only());
        return (rest.or(sections.first()), false);
    }
    let numeric: Vec<&Section> = sections.iter().take(3).collect();
    match numeric.len() {
        0 => (None, false),
        1 => (numeric.first().copied(), false),
        2 => {
            if v < 0. {
                (Some(numeric[1]), true)
            } else {
                (Some(numeric[0]), false)
            }
        }
        _ => {
            if v < 0. {
                (Some(numeric[1]), true)
            } else if v == 0. {
                (Some(numeric[2]), false)
            } else {
                (Some(numeric[0]), false)
            }
        }
    }
}

/// Split at `;` outside quotes, escapes and brackets.
fn split_sections(code: &str) -> Vec<String> {
    let mut out = vec![String::new()];
    let mut chars = code.chars();
    let mut quoted = false;
    let mut bracket = false;
    while let Some(c) = chars.next() {
        let cur = out.last_mut().expect("a section");
        match c {
            '"' => {
                quoted = !quoted;
                cur.push(c);
            }
            '\\' if !quoted => {
                cur.push(c);
                if let Some(n) = chars.next() {
                    cur.push(n);
                }
            }
            '[' if !quoted => {
                bracket = true;
                cur.push(c);
            }
            ']' if !quoted => {
                bracket = false;
                cur.push(c);
            }
            ';' if !quoted && !bracket => out.push(String::new()),
            c => cur.push(c),
        }
    }
    out
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum DatePart {
    Year2,
    Year4,
    /// `m` to `mmmmm`.
    Month(u8),
    Day(u8),
    Hour(u8),
    Minute(u8),
    Second(u8),
    /// `[h]`, `[m]`, `[s]`: elapsed time.
    ElapsedH(u8),
    ElapsedM(u8),
    ElapsedS(u8),
    /// `.0`, `.00`... after seconds.
    SubSecond(u8),
    /// `AM/PM` (true) or `A/P`.
    AmPm(bool),
}

#[derive(Clone, Debug, PartialEq)]
enum Tok {
    Lit(String),
    /// `0`, `#` or `?`.
    Digit(char),
    Point,
    Comma,
    Percent,
    /// `E+` or `E-`.
    Exp(bool),
    Slash,
    /// `@`
    Text,
    Date(DatePart),
    General,
}

#[derive(Default)]
struct Section {
    tokens: Vec<Tok>,
    color: Option<[u8; 3]>,
    condition: Option<(String, f64)>,
}

impl Section {
    fn is_text_only(&self) -> bool {
        self.tokens.iter().any(|t| matches!(t, Tok::Text))
            && !self
                .tokens
                .iter()
                .any(|t| matches!(t, Tok::Digit(_) | Tok::Date(_) | Tok::General))
    }
}

fn color_named(name: &str) -> Option<[u8; 3]> {
    Some(match name.to_ascii_lowercase().as_str() {
        "black" => [0, 0, 0],
        "blue" => [0, 0, 255],
        "cyan" => [0, 255, 255],
        "green" => [0, 128, 0],
        "magenta" => [255, 0, 255],
        "red" => [255, 0, 0],
        "white" => [255, 255, 255],
        "yellow" => [255, 255, 0],
        _ => return None,
    })
}

fn tokenize(section: &str) -> Section {
    let mut s = Section::default();
    let chars: Vec<char> = section.chars().collect();
    let mut i = 0;
    let push_lit = |toks: &mut Vec<Tok>, text: &str| {
        if let Some(Tok::Lit(prev)) = toks.last_mut() {
            prev.push_str(text);
        } else {
            toks.push(Tok::Lit(text.to_string()));
        }
    };
    while i < chars.len() {
        let c = chars[i];
        let lower = c.to_ascii_lowercase();
        match c {
            '"' => {
                let end = chars[i + 1..]
                    .iter()
                    .position(|&x| x == '"')
                    .map_or(chars.len(), |p| i + 1 + p);
                let text: String = chars[i + 1..end].iter().collect();
                push_lit(&mut s.tokens, &text);
                i = end + 1;
                continue;
            }
            '\\' => {
                if let Some(n) = chars.get(i + 1) {
                    push_lit(&mut s.tokens, &n.to_string());
                }
                i += 2;
                continue;
            }
            '_' => {
                // Space as wide as the next character.
                push_lit(&mut s.tokens, " ");
                i += 2;
                continue;
            }
            '*' => {
                // Repeat the next character to fill the cell: left out.
                i += 2;
                continue;
            }
            '[' => {
                let end = chars[i + 1..]
                    .iter()
                    .position(|&x| x == ']')
                    .map_or(chars.len(), |p| i + 1 + p);
                let inner: String = chars[i + 1..end].iter().collect();
                let lower_inner = inner.to_ascii_lowercase();
                if let Some(c) = color_named(&inner) {
                    s.color = Some(c);
                } else if lower_inner.starts_with("color") {
                    // Palette colours: left as the cell's own.
                } else if let Some(rest) = inner.strip_prefix('$') {
                    // `[$€-407]` shows `€`; `[$-409]` is just a locale.
                    let symbol = rest.split('-').next().unwrap_or("");
                    if !symbol.is_empty() {
                        push_lit(&mut s.tokens, symbol);
                    }
                } else if let Some(op) = ["<=", ">=", "<>", "<", ">", "="]
                    .iter()
                    .find(|op| inner.starts_with(**op))
                {
                    if let Ok(n) = inner[op.len()..].trim().parse::<f64>() {
                        s.condition = Some((op.to_string(), n));
                    }
                } else if !lower_inner.is_empty() && lower_inner.chars().all(|c| c == 'h') {
                    s.tokens
                        .push(Tok::Date(DatePart::ElapsedH(lower_inner.len() as u8)));
                } else if !lower_inner.is_empty() && lower_inner.chars().all(|c| c == 'm') {
                    s.tokens
                        .push(Tok::Date(DatePart::ElapsedM(lower_inner.len() as u8)));
                } else if !lower_inner.is_empty() && lower_inner.chars().all(|c| c == 's') {
                    s.tokens
                        .push(Tok::Date(DatePart::ElapsedS(lower_inner.len() as u8)));
                }
                i = end + 1;
                continue;
            }
            '0' | '#' | '?' => s.tokens.push(Tok::Digit(c)),
            '.' => {
                // After seconds, `.0` is fractions of a second.
                let after_seconds = matches!(
                    s.tokens.iter().rev().find(|t| !matches!(t, Tok::Lit(_))),
                    Some(Tok::Date(DatePart::Second(_) | DatePart::ElapsedS(_)))
                );
                let zeros = chars[i + 1..].iter().take_while(|&&x| x == '0').count();
                if after_seconds && zeros > 0 {
                    s.tokens
                        .push(Tok::Date(DatePart::SubSecond(zeros.min(3) as u8)));
                    i += 1 + zeros;
                    continue;
                }
                s.tokens.push(Tok::Point);
            }
            ',' => s.tokens.push(Tok::Comma),
            '%' => s.tokens.push(Tok::Percent),
            '/' => {
                let digits_before = matches!(s.tokens.last(), Some(Tok::Digit(_)));
                let digits_after = chars
                    .get(i + 1)
                    .is_some_and(|x| matches!(x, '0' | '#' | '?') || x.is_ascii_digit());
                if digits_before && digits_after {
                    s.tokens.push(Tok::Slash);
                } else {
                    push_lit(&mut s.tokens, "/");
                }
            }
            '@' => s.tokens.push(Tok::Text),
            'E' | 'e'
                if matches!(chars.get(i + 1), Some('+' | '-'))
                    && s.tokens.iter().any(|t| matches!(t, Tok::Digit(_))) =>
            {
                s.tokens.push(Tok::Exp(chars[i + 1] == '+'));
                i += 2;
                continue;
            }
            _ if section[char_offset(&chars, i)..]
                .to_ascii_lowercase()
                .starts_with("general") =>
            {
                s.tokens.push(Tok::General);
                i += 7;
                continue;
            }
            _ if section[char_offset(&chars, i)..]
                .to_ascii_lowercase()
                .starts_with("am/pm") =>
            {
                s.tokens.push(Tok::Date(DatePart::AmPm(true)));
                i += 5;
                continue;
            }
            _ if section[char_offset(&chars, i)..]
                .to_ascii_lowercase()
                .starts_with("a/p") =>
            {
                s.tokens.push(Tok::Date(DatePart::AmPm(false)));
                i += 3;
                continue;
            }
            _ if matches!(lower, 'y' | 'm' | 'd' | 'h' | 's') => {
                let run = chars[i..]
                    .iter()
                    .take_while(|x| x.to_ascii_lowercase() == lower)
                    .count();
                let n = run.min(255) as u8;
                let part = match lower {
                    'y' => {
                        if run <= 2 {
                            DatePart::Year2
                        } else {
                            DatePart::Year4
                        }
                    }
                    'm' => DatePart::Month(n.min(5)),
                    'd' => DatePart::Day(n.min(4)),
                    'h' => DatePart::Hour(n.min(2)),
                    _ => DatePart::Second(n.min(2)),
                };
                s.tokens.push(Tok::Date(part));
                i += run;
                continue;
            }
            ' ' | '-' | '+' | '(' | ')' | ':' | '$' | '€' | '£' | '¥' | '^' | '\'' | '{' | '}'
            | '<' | '>' | '=' | '!' | '&' | '~' => push_lit(&mut s.tokens, &c.to_string()),
            c => push_lit(&mut s.tokens, &c.to_string()),
        }
        i += 1;
    }
    // `m` after an hour or before seconds is minutes.
    let n = s.tokens.len();
    for k in 0..n {
        if let Tok::Date(DatePart::Month(len)) = s.tokens[k]
            && len <= 2
        {
            let prev = s.tokens[..k]
                .iter()
                .rev()
                .find(|t| matches!(t, Tok::Date(_)));
            let next = s.tokens[k + 1..].iter().find(|t| matches!(t, Tok::Date(_)));
            let minute = matches!(
                prev,
                Some(Tok::Date(DatePart::Hour(_) | DatePart::ElapsedH(_)))
            ) || matches!(
                next,
                Some(Tok::Date(DatePart::Second(_) | DatePart::ElapsedS(_)))
            );
            if minute {
                s.tokens[k] = Tok::Date(DatePart::Minute(len));
            }
        }
    }
    s
}

fn char_offset(chars: &[char], i: usize) -> usize {
    chars[..i].iter().map(|c| c.len_utf8()).sum()
}

fn render(section: &Section, v: f64, date1904: bool) -> String {
    let toks = &section.tokens;
    if toks.iter().any(|t| matches!(t, Tok::Date(_))) {
        return render_date(toks, v, date1904).unwrap_or_else(|| "#".repeat(8));
    }
    if toks.iter().any(|t| matches!(t, Tok::General)) {
        let mut out = String::new();
        for t in toks {
            match t {
                Tok::General => out.push_str(&general(v)),
                Tok::Lit(s) => out.push_str(s),
                _ => {}
            }
        }
        return out;
    }
    if !toks.iter().any(|t| matches!(t, Tok::Digit(_))) {
        // Only literal text: shown as it is.
        let mut out = String::new();
        for t in toks {
            if let Tok::Lit(s) = t {
                out.push_str(s);
            }
        }
        return out;
    }
    if toks.iter().any(|t| matches!(t, Tok::Slash)) {
        return render_fraction(toks, v);
    }
    render_decimal(toks, v)
}

/// Digits, a point, thousands and percent, maybe an exponent.
fn render_decimal(toks: &[Tok], v: f64) -> String {
    let mut value = v;
    let percents = toks.iter().filter(|t| matches!(t, Tok::Percent)).count();
    for _ in 0..percents {
        value *= 100.;
    }
    let exp_at = toks.iter().position(|t| matches!(t, Tok::Exp(_)));
    let mantissa_toks = &toks[..exp_at.unwrap_or(toks.len())];
    let point = mantissa_toks.iter().position(|t| matches!(t, Tok::Point));
    let int_toks = &mantissa_toks[..point.unwrap_or(mantissa_toks.len())];
    let frac_toks = point.map(|p| &mantissa_toks[p + 1..]).unwrap_or(&[]);
    // A comma after the last integer digit divides by a thousand; one
    // between digits groups thousands.
    let last_digit = int_toks.iter().rposition(|t| matches!(t, Tok::Digit(_)));
    let first_digit = int_toks.iter().position(|t| matches!(t, Tok::Digit(_)));
    let mut grouping = false;
    if let (Some(first), Some(last)) = (first_digit, last_digit) {
        for (k, t) in int_toks.iter().enumerate() {
            if matches!(t, Tok::Comma) {
                if k > first && k < last {
                    grouping = true;
                } else if k > last {
                    value /= 1000.;
                }
            }
        }
    }
    let decimals = frac_toks
        .iter()
        .filter(|t| matches!(t, Tok::Digit(_)))
        .count();
    let int_places: Vec<char> = int_toks
        .iter()
        .filter_map(|t| match t {
            Tok::Digit(c) => Some(*c),
            _ => None,
        })
        .collect();

    let mut exponent = 0i32;
    if let Some(at) = exp_at {
        if value != 0. {
            // Integer digits before the point decide the exponent's step.
            let step = int_places.len().max(1) as i32;
            let mag = value.abs().log10().floor() as i32;
            exponent = if step > 1 {
                mag.div_euclid(step) * step
            } else {
                mag - (int_places.len() as i32 - 1).max(0)
            };
            value /= 10f64.powi(exponent);
        }
        let _ = at;
    }

    let negative = value < 0.;
    let scaled = (value.abs() * 10f64.powi(decimals as i32)).round();
    let mut digits = format!("{scaled:.0}");
    if digits.len() <= decimals {
        digits = format!("{}{digits}", "0".repeat(decimals + 1 - digits.len()));
    }
    let (int_digits, frac_digits) = digits.split_at(digits.len() - decimals);
    // Re-round when rounding pushed the mantissa to the next power.
    let int_digits = int_digits.trim_start_matches('0').to_string();

    // The integer part: placeholders filled from the right.
    let min_int = int_places.iter().filter(|c| **c == '0').count();
    let mut int_str = int_digits.clone();
    if int_str.len() < min_int {
        int_str = format!("{}{int_str}", "0".repeat(min_int - int_str.len()));
    }
    let q_pad = int_places
        .iter()
        .take(int_places.len().saturating_sub(int_str.len()))
        .filter(|c| **c == '?')
        .count();
    if grouping {
        int_str = group(&int_str);
    }

    let mut out = String::new();
    let mut placed_int = false;
    let int_count = int_places.len();
    let mut seen = 0;
    // Positional fill of the integer placeholders when there's no
    // grouping and literals sit between them (phone numbers and the like).
    let positional = !grouping
        && int_toks
            .iter()
            .skip(first_digit.unwrap_or(0))
            .take(
                last_digit
                    .map_or(0, |l| l + 1)
                    .saturating_sub(first_digit.unwrap_or(0)),
            )
            .any(|t| matches!(t, Tok::Lit(_)));
    let int_chars: Vec<char> = int_str.chars().collect();
    let lead = int_chars.len().saturating_sub(int_count.saturating_sub(1));
    for t in int_toks {
        match t {
            Tok::Digit(_) if positional => {
                if seen == 0 {
                    out.extend(int_chars.iter().take(lead.max(if int_count == 1 {
                        int_chars.len()
                    } else {
                        0
                    })));
                    if int_count == 1 {
                        seen += 1;
                        continue;
                    }
                } else {
                    let idx = lead + seen - 1;
                    if let Some(c) = int_chars.get(idx) {
                        out.push(*c);
                    }
                }
                seen += 1;
            }
            Tok::Digit(_) => {
                if !placed_int {
                    out.push_str(&" ".repeat(q_pad));
                    out.push_str(&int_str);
                    placed_int = true;
                }
            }
            Tok::Lit(s) => out.push_str(s),
            Tok::Percent => out.push('%'),
            _ => {}
        }
    }
    if point.is_some() {
        out.push('.');
        let places: Vec<char> = frac_toks
            .iter()
            .filter_map(|t| match t {
                Tok::Digit(c) => Some(*c),
                _ => None,
            })
            .collect();
        let mut frac: Vec<char> = frac_digits.chars().collect();
        // Trailing `#` drop zeros; `?` turn them to spaces.
        for k in (0..places.len()).rev() {
            if frac.get(k) == Some(&'0') && k + 1 == frac.len() {
                match places[k] {
                    '#' => {
                        frac.pop();
                    }
                    '?' => {
                        frac[k] = ' ';
                    }
                    _ => break,
                }
            } else {
                break;
            }
        }
        let mut fi = 0;
        for t in frac_toks {
            match t {
                Tok::Digit(_) => {
                    if let Some(c) = frac.get(fi) {
                        out.push(*c);
                    }
                    fi += 1;
                }
                Tok::Lit(s) => out.push_str(s),
                Tok::Percent => out.push('%'),
                _ => {}
            }
        }
    }
    if let Some(at) = exp_at {
        let plus = matches!(toks[at], Tok::Exp(true));
        let exp_digits = toks[at + 1..]
            .iter()
            .filter(|t| matches!(t, Tok::Digit(_)))
            .count()
            .max(1);
        out.push('E');
        if exponent < 0 {
            out.push('-');
        } else if plus {
            out.push('+');
        }
        out.push_str(&format!("{:0width$}", exponent.abs(), width = exp_digits));
        for t in &toks[at + 1..] {
            match t {
                Tok::Lit(s) => out.push_str(s),
                Tok::Percent => out.push('%'),
                _ => {}
            }
        }
    }
    if negative && out.chars().any(|c| c.is_ascii_digit() && c != '0') {
        out.insert(0, '-');
    }
    out
}

fn group(digits: &str) -> String {
    let mut out = String::new();
    let n = digits.len();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (n - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// `# ?/?`, `?/8` and the like.
fn render_fraction(toks: &[Tok], v: f64) -> String {
    let slash = toks
        .iter()
        .position(|t| matches!(t, Tok::Slash))
        .unwrap_or(0);
    // A denominator that's a literal number is fixed.
    let after = &toks[slash + 1..];
    let fixed: Option<u64> = after.iter().find_map(|t| match t {
        Tok::Lit(s) => s.trim().parse().ok(),
        _ => None,
    });
    let den_places = after
        .iter()
        .take_while(|t| matches!(t, Tok::Digit(_)))
        .count()
        .max(1);
    // Is there a whole-number part (digits, then a space, then the
    // numerator)?
    let before = &toks[..slash];
    let gap = before.iter().rposition(|t| matches!(t, Tok::Lit(_)));
    let whole_part = gap.is_some_and(|g| before[..g].iter().any(|t| matches!(t, Tok::Digit(_))));
    let negative = v < 0.;
    let a = v.abs();
    let (whole, frac) = if whole_part {
        (a.trunc(), a.fract())
    } else {
        (0., a)
    };
    let (num, den) = match fixed {
        Some(d) if d > 0 => (((frac * d as f64).round()) as u64, d),
        _ => best_fraction(frac, 10u64.pow(den_places as u32) - 1),
    };
    let (whole, num) = if !whole_part && num == 0 && whole == 0. {
        (0., 0)
    } else {
        (whole, num)
    };
    let mut out = String::new();
    if negative {
        out.push('-');
    }
    if whole_part {
        if whole > 0. || num == 0 {
            out.push_str(&format!("{whole:.0}"));
        }
        if num != 0 {
            if whole > 0. {
                out.push(' ');
            }
            out.push_str(&format!("{num}/{den}"));
        }
    } else {
        out.push_str(&format!("{num}/{den}"));
    }
    out
}

/// The closest fraction with a denominator up to `max`.
fn best_fraction(x: f64, max: u64) -> (u64, u64) {
    let mut best = (x.round() as u64, 1u64);
    let mut err = (x - best.0 as f64).abs();
    for d in 1..=max.max(1) {
        let n = (x * d as f64).round();
        let e = (x - n / d as f64).abs();
        if e < err - 1e-12 {
            err = e;
            best = (n as u64, d);
        }
        if err < 1e-12 {
            break;
        }
    }
    best
}

const MONTHS: [&str; 12] = [
    "January",
    "February",
    "March",
    "April",
    "May",
    "June",
    "July",
    "August",
    "September",
    "October",
    "November",
    "December",
];
const DAYS: [&str; 7] = [
    "Sunday",
    "Monday",
    "Tuesday",
    "Wednesday",
    "Thursday",
    "Friday",
    "Saturday",
];

/// A date from its serial number: year, month, day, weekday (0 is
/// Sunday).
pub fn civil(days: i64, date1904: bool) -> (i64, u32, u32, u32) {
    // Excel's 1900 system counts a 29 February 1900 that never was.
    if !date1904 && days == 60 {
        return (1900, 2, 29, 3);
    }
    let days_since_epoch = if date1904 {
        days + days_from_civil(1904, 1, 1)
    } else if days < 60 {
        days + days_from_civil(1899, 12, 31)
    } else {
        days - 1 + days_from_civil(1899, 12, 31)
    };
    let (y, m, d) = civil_from_days(days_since_epoch);
    let weekday = (days_since_epoch + 4).rem_euclid(7) as u32;
    (y, m, d, weekday)
}

/// Days since 1970-01-01 (Howard Hinnant's algorithm).
fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let m = m as i64;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719468;
    let era = z.div_euclid(146097);
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

fn render_date(toks: &[Tok], v: f64, date1904: bool) -> Option<String> {
    if !v.is_finite() || v < 0. || v > 2_958_466. {
        return None;
    }
    let sub = toks
        .iter()
        .find_map(|t| match t {
            Tok::Date(DatePart::SubSecond(n)) => Some(*n),
            _ => None,
        })
        .unwrap_or(0);
    // Round to the smallest unit shown.
    let unit = 10f64.powi(sub as i32);
    let total = (v * 86400. * unit).round() / unit;
    let days = (total / 86400.).floor();
    let secs_of_day = total - days * 86400.;
    let (y, mo, d, wd) = civil(days as i64, date1904);
    let whole = secs_of_day.floor() as u64;
    let (h, mi, s) = (whole / 3600, (whole / 60) % 60, whole % 60);
    let frac = secs_of_day - whole as f64;
    let ampm = toks
        .iter()
        .any(|t| matches!(t, Tok::Date(DatePart::AmPm(_))));
    let mut out = String::new();
    for t in toks {
        match t {
            Tok::Lit(s) => out.push_str(s),
            Tok::Date(p) => match p {
                DatePart::Year2 => out.push_str(&format!("{:02}", y.rem_euclid(100))),
                DatePart::Year4 => out.push_str(&format!("{y:04}")),
                DatePart::Month(1) => out.push_str(&mo.to_string()),
                DatePart::Month(2) => out.push_str(&format!("{mo:02}")),
                DatePart::Month(3) => out.push_str(&MONTHS[mo as usize - 1][..3]),
                DatePart::Month(4) => out.push_str(MONTHS[mo as usize - 1]),
                DatePart::Month(_) => out.push_str(&MONTHS[mo as usize - 1][..1]),
                DatePart::Day(1) => out.push_str(&d.to_string()),
                DatePart::Day(2) => out.push_str(&format!("{d:02}")),
                DatePart::Day(3) => out.push_str(&DAYS[wd as usize][..3]),
                DatePart::Day(_) => out.push_str(DAYS[wd as usize]),
                DatePart::Hour(n) => {
                    let hh = if ampm {
                        let x = h % 12;
                        if x == 0 { 12 } else { x }
                    } else {
                        h
                    };
                    if *n >= 2 {
                        out.push_str(&format!("{hh:02}"));
                    } else {
                        out.push_str(&hh.to_string());
                    }
                }
                DatePart::Minute(n) => {
                    if *n >= 2 {
                        out.push_str(&format!("{mi:02}"));
                    } else {
                        out.push_str(&mi.to_string());
                    }
                }
                DatePart::Second(n) => {
                    if *n >= 2 {
                        out.push_str(&format!("{s:02}"));
                    } else {
                        out.push_str(&s.to_string());
                    }
                }
                DatePart::ElapsedH(n) => {
                    let total_h = (total / 3600.).floor() as u64;
                    out.push_str(&format!("{total_h:0width$}", width = *n as usize));
                }
                DatePart::ElapsedM(n) => {
                    let total_m = (total / 60.).floor() as u64;
                    out.push_str(&format!("{total_m:0width$}", width = *n as usize));
                }
                DatePart::ElapsedS(n) => {
                    let total_s = total.floor() as u64;
                    out.push_str(&format!("{total_s:0width$}", width = *n as usize));
                }
                DatePart::SubSecond(n) => {
                    let digits = format!("{:.*}", *n as usize, frac);
                    out.push_str(digits.trim_start_matches('0'));
                }
                DatePart::AmPm(full) => {
                    let pm = h >= 12;
                    out.push_str(match (full, pm) {
                        (true, false) => "AM",
                        (true, true) => "PM",
                        (false, false) => "A",
                        (false, true) => "P",
                    });
                }
            },
            // Elapsed-time formats may carry digits for fractions.
            Tok::Digit(c) => out.push(*c),
            Tok::Point => out.push('.'),
            Tok::Comma => out.push(','),
            Tok::Percent => out.push('%'),
            Tok::Slash => out.push('/'),
            _ => {}
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn f(v: f64, code: &str) -> String {
        format_number(v, code, false).text
    }

    #[test]
    fn general_numbers() {
        assert_eq!(general(42.), "42");
        assert_eq!(general(-3.5), "-3.5");
        // Eleven characters at most, as in a standard-width column.
        assert_eq!(general(1. / 3.), "0.333333333");
        assert_eq!(general(123456.789), "123456.789");
        assert_eq!(general(1e12), "1E+12");
        assert_eq!(general(0.000_000_000_12), "1.2E-10");
        assert_eq!(f(7., "General"), "7");
    }

    #[test]
    fn decimals_thousands_percent_and_scientific() {
        assert_eq!(f(1234.567, "0"), "1235");
        assert_eq!(f(1234.567, "0.00"), "1234.57");
        assert_eq!(f(1234.567, "#,##0"), "1,235");
        assert_eq!(f(1234567.891, "#,##0.00"), "1,234,567.89");
        assert_eq!(f(-1234.5, "#,##0.00"), "-1,234.50");
        assert_eq!(f(0.256, "0%"), "26%");
        assert_eq!(f(0.256, "0.0%"), "25.6%");
        assert_eq!(f(12345., "0.00E+00"), "1.23E+04");
        assert_eq!(f(0.00012, "0.00E+00"), "1.20E-04");
        assert_eq!(f(0.5, "#.##"), ".5");
        assert_eq!(f(2.5, "0.0#"), "2.5");
        assert_eq!(f(5., "000"), "005");
        assert_eq!(f(1500000., "#,##0,,\"M\""), "2M");
        assert_eq!(f(12.5, "\"$\"#,##0.00"), "$12.50");
        assert_eq!(f(12.5, "[$€-407] #,##0.00"), "€ 12.50");
        assert_eq!(f(5555551234., "(###) ###-####"), "(555) 555-1234");
    }

    #[test]
    fn sections_colors_and_conditions() {
        let code = "#,##0.00;[Red](#,##0.00);\"zero\"";
        assert_eq!(f(1234.5, code), "1,234.50");
        let neg = format_number(-1234.5, code, false);
        assert_eq!(neg.text, "(1,234.50)");
        assert_eq!(neg.color, Some([255, 0, 0]));
        assert_eq!(f(0., code), "zero");
        assert_eq!(f(150., "[>100]\"big\";[<=100]0"), "big");
        assert_eq!(f(50., "[>100]\"big\";[<=100]0"), "50");
        assert_eq!(format_text("abc", "0;0;0;\"<\"@\">\"").text, "<abc>");
        assert_eq!(format_text("abc", "@").text, "abc");
        assert_eq!(format_text("abc", "0.00").text, "abc");
        assert_eq!(f(-5., "0_);(0)"), "(5)");
        assert_eq!(f(5., "0_);(0)"), "5 ");
    }

    #[test]
    fn dates_and_times() {
        // 45000 is 15 March 2023, a Wednesday.
        assert_eq!(f(45000., "yyyy-mm-dd"), "2023-03-15");
        assert_eq!(f(45000., "d mmm yyyy"), "15 Mar 2023");
        assert_eq!(f(45000., "dddd, mmmm d"), "Wednesday, March 15");
        assert_eq!(f(45000., "m/d/yy"), "3/15/23");
        assert_eq!(f(45000.75, "h:mm AM/PM"), "6:00 PM");
        assert_eq!(f(45000.5, "hh:mm:ss"), "12:00:00");
        assert_eq!(f(1.5, "[h]:mm"), "36:00");
        assert_eq!(f(0.000_011_574, "mm:ss.0"), "00:01.0");
        assert_eq!(f(60., "yyyy-mm-dd"), "1900-02-29");
        assert_eq!(f(61., "yyyy-mm-dd"), "1900-03-01");
        assert_eq!(f(1., "yyyy-mm-dd"), "1900-01-01");
        assert_eq!(format_number(0., "yyyy-mm-dd", true).text, "1904-01-01");
        assert!(is_date("yyyy-mm-dd"));
        assert!(is_date("[h]:mm:ss"));
        assert!(!is_date("#,##0.00"));
        assert!(!is_date("\"day\" 0"));
    }

    #[test]
    fn fractions() {
        assert_eq!(f(1.5, "# ?/?"), "1 1/2");
        assert_eq!(f(0.75, "?/?"), "3/4");
        assert_eq!(f(2.333, "# ??/??"), "2 1/3");
        assert_eq!(f(0.3, "# ?/8"), "2/8");
        assert_eq!(f(3., "# ?/?"), "3");
    }

    #[test]
    fn builtins() {
        assert_eq!(builtin(14), Some("m/d/yyyy"));
        assert_eq!(builtin(4), Some("#,##0.00"));
        assert_eq!(builtin(99), None);
    }
}
