//! Query language: lexer, parser, AST.
//!
//! Supported today:
//!
//! ```text
//! chrome                      substring on name (Everything default)
//! chrome.exe                  still substring
//! name:=chrome.exe            exact
//! chrome*                     prefix
//! *.png                       suffix / glob
//! report?2024*                glob
//! ext:png  ext:png,mp4        extension set
//! path:project                substring on the full path
//! size:>1GB  size:<10mb       size comparison
//! modified:<7d  created:>2024-01-01
//! type:image  is:dir  is:hidden
//! a b                         implicit AND
//! a | b                       OR
//! !a  -a                      NOT
//! (a | b) c                   grouping
//! ```

use crate::model::{fold_byte, FileType, TIME_UNKNOWN};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CmpOp {
    Lt,
    Le,
    Gt,
    Ge,
    Eq,
}

impl CmpOp {
    #[inline]
    pub fn test_i64(self, a: i64, b: i64) -> bool {
        match self {
            CmpOp::Lt => a < b,
            CmpOp::Le => a <= b,
            CmpOp::Gt => a > b,
            CmpOp::Ge => a >= b,
            CmpOp::Eq => a == b,
        }
    }

    #[inline]
    pub fn test_u64(self, a: u64, b: u64) -> bool {
        match self {
            CmpOp::Lt => a < b,
            CmpOp::Le => a <= b,
            CmpOp::Gt => a > b,
            CmpOp::Ge => a >= b,
            CmpOp::Eq => a == b,
        }
    }
}

/// How a text pattern should be matched. The variants are ordered from most to
/// least selective, which is also the ranking order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Pattern {
    Exact(Vec<u8>),
    Prefix(Vec<u8>),
    Suffix(Vec<u8>),
    Substring(Vec<u8>),
    Glob(Vec<u8>),
}

impl Pattern {
    /// Parse a raw (already lowercased) value into the cheapest matcher that is
    /// still equivalent. `=foo` forces exact; `*`/`?` imply a wildcard form.
    pub fn parse(raw: &str) -> Pattern {
        let lower = crate::model::fold_case(raw);
        let b = lower.as_bytes();
        if let Some(rest) = lower.strip_prefix('=') {
            return Pattern::Exact(rest.as_bytes().to_vec());
        }
        let stars = b.iter().filter(|&&c| c == b'*').count();
        let qmarks = b.iter().any(|&c| c == b'?');
        if stars == 0 && !qmarks {
            return Pattern::Substring(b.to_vec());
        }
        if stars == 1 && !qmarks && b.last() == Some(&b'*') && b[0] != b'*' {
            return Pattern::Prefix(b[..b.len() - 1].to_vec());
        }
        if stars == 1
            && !qmarks
            && b.first() == Some(&b'*')
            && b.len() > 1
            && b.last() != Some(&b'*')
        {
            return Pattern::Suffix(b[1..].to_vec());
        }
        if stars == 2
            && !qmarks
            && b.first() == Some(&b'*')
            && b.last() == Some(&b'*')
            && b.len() > 2
        {
            return Pattern::Substring(b[1..b.len() - 1].to_vec());
        }
        Pattern::Glob(b.to_vec())
    }

    /// Do not feed the Win32 extended-length prefix's question mark to
    /// the glob matcher. UNC shares retain their leading double slash.
    pub fn for_path(value: &str) -> Pattern {
        if let Some(share) = value.strip_prefix(r"\\?\UNC\") {
            return Pattern::parse(&format!(r"\\{share}"));
        }
        let path = value.strip_prefix(r"\\?\").unwrap_or(value);
        if path.as_bytes().get(1) == Some(&b':') {
            return Pattern::parse(&path.replace('/', "\\"));
        }
        Pattern::parse(path)
    }

    /// Match either spelling of an extended drive or UNC path.
    pub fn matches_path(&self, raw: &[u8]) -> bool {
        if let Some(share) = raw.strip_prefix(br"\\?\UNC\") {
            return self.matches(&[br"\\", share].concat());
        }
        self.matches(raw.strip_prefix(br"\\?\").unwrap_or(raw))
    }

    /// Parse an \x60ext:\x60 value.
    ///
    /// A bare word is an *exact* extension, not a substring of one. `ext:rs`
    /// used to go through the generic parser and match `lib.rsx` as well, which
    /// is not what "extension set" means — and it also kept two-byte extensions
    /// out of the trigram index, since "rs" is too short to be a needle while
    /// ".rs" is not. Wildcards still work: `ext:p*`.
    pub fn for_ext(raw: &str) -> Pattern {
        let lower = crate::model::fold_case(raw);
        if lower.starts_with('=') || lower.contains(['*', '?']) {
            Pattern::parse(raw)
        } else {
            Pattern::Exact(lower.into_bytes())
        }
    }

    /// Longest run of literal bytes, used to seed the trigram index for globs.
    pub fn longest_literal(&self) -> &[u8] {
        match self {
            Pattern::Exact(v) | Pattern::Prefix(v) | Pattern::Suffix(v) | Pattern::Substring(v) => {
                v
            }
            Pattern::Glob(v) => {
                let mut best = (0usize, 0usize);
                let mut start = None;
                for (i, &c) in v.iter().enumerate() {
                    match c {
                        b'*' | b'?' => {
                            if let Some(s) = start.take() {
                                if i - s > best.1 - best.0 {
                                    best = (s, i);
                                }
                            }
                        }
                        _ => {
                            if start.is_none() {
                                start = Some(i);
                            }
                        }
                    }
                }
                if let Some(s) = start {
                    if v.len() - s > best.1 - best.0 {
                        best = (s, v.len());
                    }
                }
                &v[best.0..best.1]
            }
        }
    }

    pub fn matches(&self, text: &[u8]) -> bool {
        match self {
            Pattern::Exact(p) => eq_fold(text, p),
            Pattern::Prefix(p) => starts_with_fold(text, p),
            Pattern::Suffix(p) => ends_with_fold(text, p),
            Pattern::Substring(p) => contains_fold(text, p),
            Pattern::Glob(p) => glob_match_fold(p, text),
        }
    }
}

// ---- case-insensitive primitives -------------------------------------------
//
// `Pattern` always holds *folded* bytes. These helpers fold the haystack side,
// so the corpus can keep its original casing for display.

#[inline]
pub fn eq_fold(hay: &[u8], folded: &[u8]) -> bool {
    hay.len() == folded.len() && starts_with_fold(hay, folded)
}

#[inline]
pub fn starts_with_fold(hay: &[u8], folded: &[u8]) -> bool {
    if hay.len() < folded.len() {
        return false;
    }
    hay[..folded.len()]
        .iter()
        .zip(folded)
        .all(|(&a, &b)| fold_byte(a) == b)
}

#[inline]
pub fn ends_with_fold(hay: &[u8], folded: &[u8]) -> bool {
    if hay.len() < folded.len() {
        return false;
    }
    let start = hay.len() - folded.len();
    hay[start..]
        .iter()
        .zip(folded)
        .all(|(&a, &b)| fold_byte(a) == b)
}

/// Case-insensitive substring test: `hay` is raw, `folded` is already folded.
///
/// This runs once per candidate name, and a one-character query has no n-gram
/// to enter through, so it runs over every name in the index: 1.37M here, 16M
/// bytes. Byte-at-a-time through `fold_byte` that was 30–56 ms — the whole cost
/// of `q`, `a` and the verification pass of a two-character query.
///
/// Folding only maps `A`-`Z` onto `a`-`z`, so for a lowercase first byte the
/// test `fold(c) == f` is exactly `(c | 0x20) == f`: the only two bytes that
/// fold to `f` are `f` and `f - 0x20`. That makes the search for the first byte
/// a word-wide equality test, which the classic zero-byte trick answers in five
/// instructions per eight bytes. The rest of the needle is still checked one
/// byte at a time, because it only runs at a candidate position.
#[inline]
pub fn contains_fold(hay: &[u8], folded: &[u8]) -> bool {
    let n = folded.len();
    if n == 0 {
        return true;
    }
    if n > hay.len() {
        return false;
    }
    let f = folded[0];
    // One byte is the whole query in the most common case by far — a person
    // types `a` and waits. The general path below costs the outer loop, a
    // re-slice and a `zip().all()` verify per candidate, and for one byte that
    // is all overhead around a single `find_fold_byte`.
    //
    // Measured on 3.2M nodes, 200 iterations: 33.7 ms -> 31.5 ms, about 6%. Not
    // the third of the query that the shape of the code suggests, which is the
    // useful part of the measurement: `a` spends its time on 2.1M candidates
    // rather than on the byte comparison, so the lever is the candidate count
    // and not the scan. Kept anyway — it is six lines and it removes a slice
    // that cannot be needed.
    if n == 1 {
        return if f.is_ascii_lowercase() {
            find_fold_byte(hay, f).is_some()
        } else {
            hay.contains(&f)
        };
    }
    let last = hay.len() - n;
    let mut i = 0;
    while i <= last {
        let found = if f.is_ascii_lowercase() {
            find_fold_byte(&hay[i..=last], f)
        } else {
            // Nothing folds *to* a non-lowercase byte, so this is an exact
            // match — including for UTF-8 lead bytes, which never equal a
            // lowercase ASCII byte anyway.
            hay[i..=last].iter().position(|&c| c == f)
        };
        let Some(off) = found else { return false };
        let p = i + off;
        if hay[p..p + n]
            .iter()
            .zip(folded)
            .all(|(&a, &b)| fold_byte(a) == b)
        {
            return true;
        }
        i = p + 1;
    }
    false
}

/// First index in `hay` whose ASCII fold is `f`, where `f` is a lowercase
/// letter.
#[inline]
fn find_fold_byte(hay: &[u8], f: u8) -> Option<usize> {
    const LO: u64 = 0x0101_0101_0101_0101;
    const HI: u64 = 0x8080_8080_8080_8080;
    let want = f as u64 * LO;
    let mut i = 0;
    while i + 8 <= hay.len() {
        let word = u64::from_le_bytes(hay[i..i + 8].try_into().unwrap()) | (0x20 * LO);
        let x = word ^ want;
        // Byte is zero iff the eight bytes equal `want` after folding.
        let hit = x.wrapping_sub(LO) & !x & HI;
        if hit != 0 {
            return Some(i + (hit.trailing_zeros() as usize >> 3));
        }
        i += 8;
    }
    hay[i..]
        .iter()
        .position(|&c| fold_byte(c) == f)
        .map(|p| i + p)
}

/// Case-insensitive glob: `pat` is folded, `text` is raw.
pub fn glob_match_fold(pat: &[u8], text: &[u8]) -> bool {
    let (mut p, mut t) = (0usize, 0usize);
    let (mut star, mut mark) = (usize::MAX, 0usize);
    while t < text.len() {
        if p < pat.len() && (pat[p] == b'?' || pat[p] == fold_byte(text[t])) {
            p += 1;
            t += 1;
        } else if p < pat.len() && pat[p] == b'*' {
            star = p;
            mark = t;
            p += 1;
        } else if star != usize::MAX {
            p = star + 1;
            mark += 1;
            t = mark;
        } else {
            return false;
        }
    }
    while p < pat.len() && pat[p] == b'*' {
        p += 1;
    }
    p == pat.len()
}

#[inline]
pub fn contains(hay: &[u8], needle: &[u8]) -> bool {
    if needle.is_empty() {
        return true;
    }
    if needle.len() > hay.len() {
        return false;
    }
    // memchr-style scan on the first byte, then a slice compare.
    let first = needle[0];
    let last = hay.len() - needle.len();
    let mut i = 0;
    while i <= last {
        match hay[i..=last].iter().position(|&c| c == first) {
            Some(off) => {
                let p = i + off;
                if &hay[p..p + needle.len()] == needle {
                    return true;
                }
                i = p + 1;
            }
            None => return false,
        }
    }
    false
}

/// Iterative wildcard matcher supporting `*` and `?`. No recursion, no
/// allocation, linear-ish with single-star backtracking.
pub fn glob_match(pat: &[u8], text: &[u8]) -> bool {
    let (mut p, mut t) = (0usize, 0usize);
    let (mut star, mut mark) = (usize::MAX, 0usize);
    while t < text.len() {
        if p < pat.len() && (pat[p] == b'?' || pat[p] == text[t]) {
            p += 1;
            t += 1;
        } else if p < pat.len() && pat[p] == b'*' {
            star = p;
            mark = t;
            p += 1;
        } else if star != usize::MAX {
            p = star + 1;
            mark += 1;
            t = mark;
        } else {
            return false;
        }
    }
    while p < pat.len() && pat[p] == b'*' {
        p += 1;
    }
    p == pat.len()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Dir,
    File,
    Hidden,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TimeField {
    Modified,
    Created,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TimeSpec {
    /// Age in seconds, e.g. `modified:<7d` -> Age(Lt, 604800).
    Age(CmpOp, i64),
    /// Absolute unix timestamp.
    At(CmpOp, i64),
    /// Half-open local calendar interval.
    Between(i64, i64),
}

impl TimeSpec {
    #[inline]
    pub fn test(&self, ts: i64, now: i64) -> bool {
        if ts == TIME_UNKNOWN {
            // No timestamp recorded (NTFS USN enumeration): a time filter cannot
            // be proven, so it does not match. See docs/PHASE0.md, "metadata gap".
            return false;
        }
        match *self {
            TimeSpec::Age(op, secs) => op.test_i64(now - ts, secs),
            TimeSpec::At(op, abs) => op.test_i64(ts, abs),
            TimeSpec::Between(start, end) => (start..end).contains(&ts),
        }
    }
}

/// Compile once per query, never once per candidate.
#[derive(Debug, Clone)]
pub struct NameRegex(pub regex::Regex);
impl PartialEq for NameRegex {
    fn eq(&self, other: &Self) -> bool {
        self.0.as_str() == other.0.as_str()
    }
}
impl Eq for NameRegex {}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Matcher {
    Regex(NameRegex),
    Name(Pattern),
    Path(Pattern),
    Ext(Pattern),
    Size(CmpOp, u64),
    Time(TimeField, TimeSpec),
    Type(FileType),
    Kind(Kind),
    /// Parsed but not implemented in the filename engine (e.g. `content:`).
    Unsupported(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Expr {
    And(Vec<Expr>),
    Or(Vec<Expr>),
    Not(Box<Expr>),
    Term(Matcher),
}

#[derive(Debug, Clone)]
pub struct Query {
    pub expr: Expr,
    pub raw: String,
    pub now: i64,
}

impl Query {
    pub fn parse(input: &str, now: i64) -> Query {
        let tokens = lex(input);
        let mut p = Parser {
            toks: tokens,
            pos: 0,
            now,
        };
        Query {
            expr: p.parse_or(),
            raw: input.to_string(),
            now,
        }
    }
}

// ---------------------------------------------------------------- lexer ----

#[derive(Debug, Clone, PartialEq, Eq)]
enum Tok {
    Word(String),
    LParen,
    RParen,
    Not,
    Or,
}

fn lex(input: &str) -> Vec<Tok> {
    let mut out = Vec::new();
    let mut buf = String::new();
    let mut in_quote = false;

    let flush = |buf: &mut String, out: &mut Vec<Tok>| {
        if !buf.is_empty() {
            out.push(Tok::Word(std::mem::take(buf)));
        }
    };

    for c in input.chars() {
        match c {
            '"' => {
                in_quote = !in_quote;
            }
            _ if in_quote => buf.push(c),
            // Keep regex groups and alternatives together until whitespace.
            '(' | ')' | '|' | '!'
                if buf
                    .get(..6)
                    .is_some_and(|s| s.eq_ignore_ascii_case("regex:")) =>
            {
                buf.push(c)
            }
            '(' => {
                flush(&mut buf, &mut out);
                out.push(Tok::LParen);
            }
            ')' => {
                flush(&mut buf, &mut out);
                out.push(Tok::RParen);
            }
            '|' => {
                flush(&mut buf, &mut out);
                out.push(Tok::Or);
            }
            c if c.is_whitespace() => {
                flush(&mut buf, &mut out);
            }
            '!' => {
                flush(&mut buf, &mut out);
                out.push(Tok::Not);
            }
            _ => buf.push(c),
        }
    }
    flush(&mut buf, &mut out);
    out
}

// --------------------------------------------------------------- parser ----

struct Parser {
    toks: Vec<Tok>,
    pos: usize,
    now: i64,
}

impl Parser {
    fn peek(&self) -> Option<&Tok> {
        self.toks.get(self.pos)
    }

    fn parse_or(&mut self) -> Expr {
        let mut items = vec![self.parse_and()];
        while let Some(Tok::Or) = self.peek() {
            self.pos += 1;
            items.push(self.parse_and());
        }
        if items.len() == 1 {
            items.pop().unwrap()
        } else {
            Expr::Or(items)
        }
    }

    fn parse_and(&mut self) -> Expr {
        let mut items = Vec::new();
        loop {
            match self.peek() {
                None | Some(Tok::RParen) | Some(Tok::Or) => break,
                _ => items.push(self.parse_unary()),
            }
        }
        match items.len() {
            0 => Expr::And(Vec::new()),
            1 => items.pop().unwrap(),
            _ => Expr::And(items),
        }
    }

    fn parse_unary(&mut self) -> Expr {
        match self.peek() {
            Some(Tok::Not) => {
                self.pos += 1;
                Expr::Not(Box::new(self.parse_unary()))
            }
            Some(Tok::LParen) => {
                self.pos += 1;
                let e = self.parse_or();
                if let Some(Tok::RParen) = self.peek() {
                    self.pos += 1;
                }
                e
            }
            Some(Tok::Word(w)) => {
                let w = w.clone();
                self.pos += 1;
                // Leading '-' is an inline NOT: `-ext:tmp`.
                if let Some(rest) = w.strip_prefix('-') {
                    if !rest.is_empty() {
                        return Expr::Not(Box::new(self.parse_term(rest)));
                    }
                }
                self.parse_term(&w)
            }
            _ => {
                self.pos += 1;
                Expr::And(Vec::new())
            }
        }
    }

    fn parse_term(&mut self, word: &str) -> Expr {
        self.parse_matcher_expr(word)
    }

    /// Returns an `Expr` rather than a single `Matcher` because some fields
    /// expand: `ext:png,mp4` becomes an OR of two exact extension tests.
    fn parse_matcher_expr(&self, word: &str) -> Expr {
        // Check drive paths before aliases such as c: (created) or e: (extension).
        let bytes = word.as_bytes();
        let drive = bytes.len() >= 2
            && bytes[0].is_ascii_alphabetic()
            && bytes[1] == b':'
            && (bytes.len() == 2 || matches!(bytes[2], b'/' | b'\\'));
        if drive
            || word.starts_with(['/', '\\'])
            || (!word.contains(':') && word.contains(['/', '\\']))
        {
            return Expr::Term(Matcher::Path(Pattern::for_path(word)));
        }
        let (field, value) = match word.find(':') {
            Some(i) if i > 0 && !word[..i].contains(['*', '?']) => (&word[..i], &word[i + 1..]),
            _ => ("", word),
        };
        let lfield = field.to_ascii_lowercase();
        if matches!(lfield.as_str(), "file" | "folder" | "dir") {
            let kind = if lfield == "file" {
                Kind::File
            } else {
                Kind::Dir
            };
            let term = Expr::Term(Matcher::Kind(kind));
            return if value.is_empty() {
                term
            } else {
                Expr::And(vec![term, Expr::Term(Matcher::Name(Pattern::parse(value)))])
            };
        }
        if matches!(lfield.as_str(), "size" | "s") {
            if let Some((a, b)) = value.split_once("..") {
                if let (Some((CmpOp::Eq, lo)), Some((CmpOp::Eq, hi))) =
                    (parse_size(a), parse_size(b))
                {
                    return Expr::And(vec![
                        Expr::Term(Matcher::Size(CmpOp::Ge, lo)),
                        Expr::Term(Matcher::Size(CmpOp::Le, hi)),
                    ]);
                }
                return Expr::Term(Matcher::Unsupported(word.into()));
            }
        }
        if matches!(lfield.as_str(), "ext" | "e") && value.contains([',', ';']) {
            let parts: Vec<Expr> = value
                .split([',', ';'])
                .filter(|s| !s.is_empty())
                .map(|s| Expr::Term(Matcher::Ext(Pattern::for_ext(s))))
                .collect();
            return match parts.len() {
                0 => Expr::Term(Matcher::Unsupported(word.to_string())),
                1 => parts.into_iter().next().unwrap(),
                _ => Expr::Or(parts),
            };
        }
        Expr::Term(self.matcher(lfield.as_str(), value, word))
    }

    fn matcher(&self, field: &str, value: &str, word: &str) -> Matcher {
        match field {
            "regex" | "case" | "wholeword" | "ww" => {
                let pattern = match field {
                    "case" => regex::escape(value),
                    "regex" => format!("(?i){value}"),
                    _ => format!(r"(?i)\b{}\b", regex::escape(value)),
                };
                regex::RegexBuilder::new(&pattern)
                    .size_limit(2 << 20)
                    .build()
                    .map(|r| Matcher::Regex(NameRegex(r)))
                    .unwrap_or_else(|_| Matcher::Unsupported(word.into()))
            }
            "" | "name" | "n" => Matcher::Name(Pattern::parse(value)),
            "path" | "p" | "in" => Matcher::Path(Pattern::for_path(value)),
            "ext" | "e" => Matcher::Ext(Pattern::for_ext(value)),
            "size" | "s" => match parse_size(value) {
                Some((op, v)) => Matcher::Size(op, v),
                None => Matcher::Unsupported(word.to_string()),
            },
            "modified" | "mtime" | "m" | "dm" => match parse_time(value, self.now) {
                Some(spec) => Matcher::Time(TimeField::Modified, spec),
                None => Matcher::Unsupported(word.to_string()),
            },
            "created" | "ctime" | "c" | "dc" => match parse_time(value, self.now) {
                Some(spec) => Matcher::Time(TimeField::Created, spec),
                None => Matcher::Unsupported(word.to_string()),
            },
            "type" | "t" => match FileType::parse(&value.to_ascii_lowercase()) {
                Some(t) => Matcher::Type(t),
                None => Matcher::Ext(Pattern::parse(value)),
            },
            "is" | "kind" => match value.to_ascii_lowercase().as_str() {
                "dir" | "folder" => Matcher::Kind(Kind::Dir),
                "file" => Matcher::Kind(Kind::File),
                "hidden" => Matcher::Kind(Kind::Hidden),
                _ => Matcher::Unsupported(word.to_string()),
            },
            // Recognised but out of scope for the filename engine.
            "content" | "text" | "body" => Matcher::Unsupported(word.to_string()),
            _ => Matcher::Name(Pattern::parse(word)),
        }
    }
}

/// Parse a size expression (`>1mb`, `<10k`, `=0`), without the `size:` prefix.
///
/// Public so the application layer can build structured filters from typed
/// values without re-implementing the unit table.
pub fn parse_size(v: &str) -> Option<(CmpOp, u64)> {
    let (op, rest) = split_op(v)?;
    let rest = rest.trim();
    let digits_end = rest
        .find(|c: char| !c.is_ascii_digit() && c != '.')
        .unwrap_or(rest.len());
    let num: f64 = rest[..digits_end].parse().ok()?;
    let unit = rest[digits_end..].trim().to_ascii_lowercase();
    let mult: f64 = match unit.as_str() {
        "" | "b" => 1.0,
        "k" | "kb" | "kib" => 1024.0,
        "m" | "mb" | "mib" => 1024.0 * 1024.0,
        "g" | "gb" | "gib" => 1024.0 * 1024.0 * 1024.0,
        "t" | "tb" | "tib" => 1024.0 * 1024.0 * 1024.0 * 1024.0,
        _ => return None,
    };
    let bytes = num * mult;
    (bytes.is_finite() && bytes < u64::MAX as f64).then_some((op, bytes as u64))
}

/// Parse a time expression (`<7d`, `>2024-01-01`), without the field prefix.
pub fn parse_time(v: &str, now: i64) -> Option<TimeSpec> {
    let lower = v.trim().to_ascii_lowercase();
    use chrono::{Local, NaiveDate};
    let date = |s: &str| match s {
        "today" => Some(
            chrono::DateTime::from_timestamp(now, 0)?
                .with_timezone(&Local)
                .date_naive(),
        ),
        "yesterday" => chrono::DateTime::from_timestamp(now, 0)?
            .with_timezone(&Local)
            .date_naive()
            .pred_opt(),
        _ if s.len() == 10 => NaiveDate::parse_from_str(s, "%Y-%m-%d").ok(),
        _ => None,
    };
    let midnight = |d: NaiveDate| {
        Some(
            d.and_hms_opt(0, 0, 0)?
                .and_local_timezone(Local)
                .earliest()?
                .timestamp(),
        )
    };
    if let Some((a, b)) = lower.split_once("..") {
        return Some(TimeSpec::Between(
            midnight(date(a)?)?,
            midnight(date(b)?.succ_opt()?)?,
        ));
    }
    if let Some(d) = date(&lower) {
        return Some(TimeSpec::Between(midnight(d)?, midnight(d.succ_opt()?)?));
    }
    match lower.as_str() {
        "thisweek" | "week" => return Some(TimeSpec::Age(CmpOp::Le, 7 * 86_400)),
        "thismonth" | "month" => return Some(TimeSpec::Age(CmpOp::Le, 30 * 86_400)),
        "thisyear" | "year" => return Some(TimeSpec::Age(CmpOp::Le, 365 * 86_400)),
        _ => {}
    }

    let (op, rest) = split_op(&lower)?;
    let rest = rest.trim();

    // Explicit comparisons and ranges use the same local day boundary.
    if let Some(day) = date(rest) {
        let start = midnight(day)?;
        let end = midnight(day.succ_opt()?)?;
        return Some(match op {
            CmpOp::Eq => TimeSpec::Between(start, end),
            CmpOp::Gt => TimeSpec::At(CmpOp::Ge, end),
            CmpOp::Le => TimeSpec::At(CmpOp::Lt, end),
            _ => TimeSpec::At(op, start),
        });
    }

    // Relative age: 7d / 2h / 30m / 45s.
    let digits_end = rest
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(rest.len());
    let num: i64 = rest[..digits_end].parse().ok()?;
    let mult = match rest[digits_end..].trim() {
        "s" | "sec" => 1,
        "m" | "min" => 60,
        "h" | "hour" => 3_600,
        "d" | "day" => 86_400,
        "w" | "week" => 7 * 86_400,
        "mo" | "month" => 30 * 86_400,
        "y" | "year" => 365 * 86_400,
        _ => return None,
    };
    Some(TimeSpec::Age(op, num.checked_mul(mult)?))
}

fn split_op(v: &str) -> Option<(CmpOp, &str)> {
    let v = v.trim();
    for (pat, op) in [
        (">=", CmpOp::Ge),
        ("<=", CmpOp::Le),
        (">", CmpOp::Gt),
        ("<", CmpOp::Lt),
        ("=", CmpOp::Eq),
        ("", CmpOp::Eq),
    ] {
        if let Some(rest) = v.strip_prefix(pat) {
            return Some((op, rest));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: i64 = 1_700_000_000;

    fn term(q: &str) -> Matcher {
        match Query::parse(q, NOW).expr {
            Expr::Term(m) => m,
            other => panic!("expected term, got {other:?}"),
        }
    }

    #[test]
    fn date_windows_end_at_next_local_midnight() {
        let today = parse_time("today", NOW).unwrap();
        let yesterday = parse_time("yesterday", NOW).unwrap();
        assert!(today.test(NOW, NOW));
        assert!(!yesterday.test(NOW, NOW));
        let TimeSpec::Between(start, end) = yesterday else {
            panic!()
        };
        assert!(yesterday.test(start, NOW));
        assert!(!yesterday.test(end, NOW));
        assert!(today.test(end, NOW));
        assert!(parse_time("2024-02-30", NOW).is_none());
        assert!(parse_time("999999999999999999d", NOW).is_none());
    }

    #[test]
    fn bare_word_is_substring() {
        assert_eq!(
            term("chrome"),
            Matcher::Name(Pattern::Substring(b"chrome".to_vec()))
        );
    }

    #[test]
    fn wildcards() {
        assert_eq!(
            term("chrome*"),
            Matcher::Name(Pattern::Prefix(b"chrome".to_vec()))
        );
        assert_eq!(
            term("*.png"),
            Matcher::Name(Pattern::Suffix(b".png".to_vec()))
        );
        assert_eq!(
            term("*chrome*"),
            Matcher::Name(Pattern::Substring(b"chrome".to_vec()))
        );
        assert_eq!(
            term("rep?rt*"),
            Matcher::Name(Pattern::Glob(b"rep?rt*".to_vec()))
        );
    }

    #[test]
    fn exact_operator() {
        assert_eq!(
            term("name:=chrome.exe"),
            Matcher::Name(Pattern::Exact(b"chrome.exe".to_vec()))
        );
    }

    #[test]
    fn sizes() {
        assert_eq!(
            term("size:>1GB"),
            Matcher::Size(CmpOp::Gt, 1024 * 1024 * 1024)
        );
        assert_eq!(
            term("size:<10mb"),
            Matcher::Size(CmpOp::Lt, 10 * 1024 * 1024)
        );
        assert_eq!(term("size:1024"), Matcher::Size(CmpOp::Eq, 1024));
    }

    #[test]
    fn times() {
        assert_eq!(
            term("modified:<7d"),
            Matcher::Time(TimeField::Modified, TimeSpec::Age(CmpOp::Lt, 7 * 86_400))
        );
        let TimeSpec::Between(start, end) = parse_time("2024-01-01", NOW).unwrap() else {
            panic!()
        };
        assert_eq!(
            term("created:>2024-01-01"),
            Matcher::Time(TimeField::Created, TimeSpec::At(CmpOp::Ge, end))
        );
        assert_eq!(
            parse_time("=2024-01-01", NOW),
            Some(TimeSpec::Between(start, end))
        );
        let inclusive = parse_time("<=2024-01-01", NOW).unwrap();
        assert!(inclusive.test(end - 1, NOW));
        assert!(!inclusive.test(end, NOW));
    }

    #[test]
    fn grouping_and_not() {
        let q = Query::parse("(a | b) !c", NOW);
        match q.expr {
            Expr::And(v) => {
                assert_eq!(v.len(), 2);
                assert!(matches!(v[0], Expr::Or(_)));
                assert!(matches!(v[1], Expr::Not(_)));
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn globs() {
        assert!(glob_match(b"*.png", b"logo.png"));
        assert!(glob_match(b"rep?rt*", b"report-2024.pdf"));
        assert!(!glob_match(b"*.png", b"logo.jpg"));
        assert!(glob_match(b"a*b*c", b"axxbyyc"));
    }

    #[test]
    fn contains_edge() {
        assert!(contains(b"chrome.exe", b"rome"));
        assert!(!contains(b"chrome.exe", b"zzz"));
        assert!(contains(b"abc", b""));
        assert!(!contains(b"ab", b"abc"));
    }

    /// The word-at-a-time first-byte search must be indistinguishable from the
    /// byte-at-a-time one it replaced — including at the edges of an eight-byte
    /// block, where a hand-written SWAR loop is most likely to be wrong.
    #[test]
    fn contains_fold_agrees_with_a_naive_scan() {
        fn naive(hay: &[u8], folded: &[u8]) -> bool {
            if folded.is_empty() {
                return true;
            }
            if folded.len() > hay.len() {
                return false;
            }
            (0..=hay.len() - folded.len()).any(|i| {
                hay[i..i + folded.len()]
                    .iter()
                    .zip(folded)
                    .all(|(&a, &b)| crate::model::fold_byte(a) == b)
            })
        }

        let hays: [&[u8]; 12] = [
            b"",
            b"a",
            b"q",
            b"qq",
            b"QQQ",
            b"abcdefgh",
            b"abcdefghi",
            b"chrome.exe",
            b"Report-2024.PDF",
            b"aaaaaaaaaaaaaaaaq",
            "南京长江大桥.txt".as_bytes(),
            b"\xff\xfe\x80Q",
        ];
        let needles: [&[u8]; 10] = [
            b"", b"a", b"q", b"Q", b"ab", b"pdf", b"exe", b"gh", b"bridge", b"\xe5",
        ];
        for hay in hays {
            for needle in needles {
                let folded = crate::model::fold_bytes(needle);
                assert_eq!(
                    contains_fold(hay, &folded),
                    naive(hay, &folded),
                    "hay {:?} needle {:?}",
                    String::from_utf8_lossy(hay),
                    String::from_utf8_lossy(&folded)
                );
            }
        }
    }

    /// A hit exactly at the end, and one exactly at a block boundary, are the
    /// two places a SWAR loop loses the tail.
    #[test]
    fn contains_fold_finds_the_last_positions() {
        assert!(contains_fold(b"xxxxxxxq", b"q"));
        assert!(contains_fold(b"xxxxxxxxq", b"q"));
        assert!(contains_fold(b"xxxxxxxab", b"ab"));
        assert!(contains_fold(b"abcdefghijklmnopab", b"ab"));
        assert!(!contains_fold(b"cdefghijklmnopqr", b"ab"));
        // The first byte matches eight times and the rest never does.
        assert!(contains_fold(b"aaaaaaaaq", b"aq"));
        assert!(!contains_fold(b"aaaaaaaa", b"aq"));
    }
}
