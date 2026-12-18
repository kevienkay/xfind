//! Text extraction: file → normalized text, with the filters that keep the
//! pipeline from being dragged down by a 4 GB log or a JPEG.
//!
//! # The three gates
//!
//! 1. **Extension.** Only formats we know how to read as text. The list is the
//!    doc's P0 set; PDF/DOCX/XLSX/PPTX need a real parser and are P1.
//! 2. **Size.** `max_file_bytes` (default 20 MB) is the *file* size, checked
//!    before reading anything. `max_text_bytes` (default 2 MB) truncates the
//!    text we keep: a 20 MB minified JS bundle contributes 2 MB to the index and
//!    stops, instead of multiplying index size by its own length.
//! 3. **Binary sniff.** A NUL byte in the first 8 KB means "not text", whatever
//!    the extension claims. Files lie about their extension far more often than
//!    they contain a NUL in the first page.
//!
//! # Why extraction is separate from indexing
//!
//! `extract_text` never touches Tantivy. That is what lets the caller run it on
//! a worker thread and hand only finished strings to the writer — a corrupt PDF
//! or a slow NFS mount can stall an extractor, but it cannot hold the index
//! writer's lock.

use std::io::Read;
use std::path::Path;

/// File formats read as text in this phase (the doc's P0 list).
pub const TEXT_EXTS: &[&str] = &[
    // plain text and documents
    "txt",
    "md",
    "markdown",
    "rst",
    "org",
    "log",
    "csv",
    "tsv",
    "rtf", //
    // source code
    "rs",
    "c",
    "h",
    "cpp",
    "hpp",
    "cc",
    "cxx",
    "go",
    "py",
    "rb",
    "php",
    "java",
    "kt",
    "kts",
    "swift",
    "m",
    "mm",
    "cs",
    "sh",
    "bash",
    "zsh",
    "fish",
    "bat",
    "ps1",
    "lua",
    "zig",
    "vue",
    "svelte",
    "dart",
    "scala",
    "pl",
    "r",
    "jl",
    "ex",
    "exs",
    "erl",
    "hs",
    "clj",
    // web and structured text
    "js",
    "mjs",
    "cjs",
    "jsx",
    "ts",
    "tsx",
    "html",
    "htm",
    "xhtml",
    "css",
    "scss",
    "sass",
    "less",
    "json",
    "jsonl",
    "xml",
    "yaml",
    "yml",
    "toml",
    "ini",
    "conf",
    "cfg",
    "properties",
    "sql",
    "graphql",
    "gql",
    "proto",
    "gradle",
    "cmake",
    "lock",
    "env",
];

/// Formats that need a parser (P1/P2). Listed so the filter can say *why* a file
/// was skipped instead of silently ignoring it.
pub const PARSER_EXTS: &[&str] = &["pdf", "docx", "xlsx", "pptx", "epub", "odt", "ods"];

#[derive(Debug, Clone)]
pub struct ExtractConfig {
    /// Skip files larger than this without reading them.
    pub max_file_bytes: u64,
    /// Keep at most this many bytes of text per file.
    pub max_text_bytes: usize,
    /// Bytes inspected for a NUL when sniffing binary content.
    pub sniff_bytes: usize,
}

impl Default for ExtractConfig {
    fn default() -> Self {
        // The doc's initial product defaults (§4.5). They are policy, not
        // physics: the CLI exposes both numbers.
        Self {
            max_file_bytes: 20 * 1024 * 1024,
            max_text_bytes: 2 * 1024 * 1024,
            sniff_bytes: 8 * 1024,
        }
    }
}

#[derive(Debug)]
pub enum ExtractError {
    /// Extension is not in the text list (or needs a P1 parser).
    NotText,
    /// File is larger than `max_file_bytes`.
    TooLarge(u64),
    /// A NUL byte in the first page.
    Binary,
    Io(std::io::Error),
}

impl std::fmt::Display for ExtractError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ExtractError::NotText => write!(f, "not a text format"),
            ExtractError::TooLarge(n) => write!(f, "file is {n} bytes"),
            ExtractError::Binary => write!(f, "binary content"),
            ExtractError::Io(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for ExtractError {}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Extracted {
    pub text: String,
    /// The file was longer than `max_text_bytes`; the text is a prefix.
    pub truncated: bool,
    /// Bytes actually read from disk (not the file size).
    pub bytes_read: u64,
}

/// Lowercased extension of a path, or `""`.
pub fn ext_of(path: &Path) -> String {
    path.extension()
        .map(|e| e.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default()
}

/// `true` when the extension is in the text set.
pub fn is_text_ext(ext: &str) -> bool {
    TEXT_EXTS.contains(&ext.to_ascii_lowercase().as_str())
}

/// `true` when the extension is a known format that needs a P1 parser.
pub fn needs_parser(ext: &str) -> bool {
    PARSER_EXTS.contains(&ext.to_ascii_lowercase().as_str())
}

/// Cheap pre-check that avoids opening the file at all.
pub fn should_attempt(path: &Path, size: u64, cfg: &ExtractConfig) -> Result<(), ExtractError> {
    if size != u64::MAX && size > cfg.max_file_bytes {
        return Err(ExtractError::TooLarge(size));
    }
    if !is_text_ext(&ext_of(path)) {
        return Err(ExtractError::NotText);
    }
    Ok(())
}

/// Read a file as text.
///
/// UTF-8 is the expected encoding; invalid sequences are replaced rather than
/// rejected, because one bad byte in a 2 MB log should not cost the whole file.
/// (GBK/UTF-16 detection is a real need for Chinese corpora and is deliberately
/// left to a later phase — guessing an encoding wrong is worse than replacing.)
pub fn extract_text(path: &Path, cfg: &ExtractConfig) -> Result<Extracted, ExtractError> {
    let md = std::fs::metadata(path).map_err(ExtractError::Io)?;
    should_attempt(path, md.len(), cfg)?;

    let f = std::fs::File::open(path).map_err(ExtractError::Io)?;
    // Read one byte past the text budget so truncation is detectable without a
    // second stat (the file can grow between the metadata call and the read).
    let want = cfg
        .max_text_bytes
        .saturating_add(1)
        .min(md.len() as usize + 1);
    let mut buf = Vec::with_capacity(want);
    f.take(want as u64)
        .read_to_end(&mut buf)
        .map_err(ExtractError::Io)?;

    if buf.iter().take(cfg.sniff_bytes).any(|&b| b == 0) {
        return Err(ExtractError::Binary);
    }

    let truncated = buf.len() > cfg.max_text_bytes;
    if truncated {
        buf.truncate(cfg.max_text_bytes);
        // Do not split a UTF-8 sequence: back off to the last char boundary.
        while !buf.is_empty() && std::str::from_utf8(&buf).is_err() {
            let last = buf.len() - 1;
            if buf[last] & 0xC0 == 0x80 || buf[last] & 0xC0 == 0xC0 {
                buf.truncate(last);
            } else {
                break;
            }
        }
    }

    let bytes_read = buf.len() as u64;
    Ok(Extracted {
        text: String::from_utf8_lossy(&buf).into_owned(),
        truncated,
        bytes_read,
    })
}

/// A short window of `text` around the first needle, for result display.
///
/// The content index does not store the document (doc §4.2), so a snippet is
/// produced on demand from the file the app already has a path for. Only the
/// visible page is ever read this way.
pub fn snippet(text: &str, needles: &[&str], width: usize) -> String {
    let lower = text.to_lowercase();
    let mut at = None;
    for n in needles {
        if n.is_empty() {
            continue;
        }
        if let Some(p) = lower.find(&n.to_lowercase()) {
            at = Some(match at {
                Some(prev) if prev < p => prev,
                _ => p,
            });
        }
    }
    // Case conversion can change byte lengths (for example İ becomes
    // i plus a combining dot). Locate the match in the original string
    // without using offsets from its lowercase form to slice it.
    let mut lower_offset = 0;
    let before = text
        .chars()
        .take_while(|ch| {
            if lower_offset >= at.unwrap_or(0) {
                return false;
            }
            lower_offset += ch.to_lowercase().map(char::len_utf8).sum::<usize>();
            true
        })
        .count();
    let from = before.saturating_sub(width / 4);
    let mut chars = text.char_indices();
    let start = chars.nth(from).map_or(text.len(), |(offset, _)| offset);
    let end = if width == 0 {
        start
    } else {
        chars
            .nth(width - 1)
            .map_or(text.len(), |(offset, _)| offset)
    };
    let mut s = text[start..end]
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if from > 0 {
        s.insert_str(0, "…");
    }
    if end < text.len() {
        s.push('…');
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn tmp(name: &str, body: &[u8]) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("ff-extract-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let p = dir.join(name);
        fs::write(&p, body).unwrap();
        p
    }

    #[test]
    fn snippet_maps_lowercase_offsets_back_to_unicode_text() {
        let value = "İ".repeat(100) + " target";
        assert!(snippet(&value, &["target"], 20).contains("target"));
    }

    #[test]
    fn a_text_file_round_trips() {
        let p = tmp("a.txt", "hello 世界\n".as_bytes());
        let e = extract_text(&p, &ExtractConfig::default()).unwrap();
        assert_eq!(e.text, "hello 世界\n");
        assert!(!e.truncated);
    }

    #[test]
    fn binary_is_rejected_even_with_a_text_extension() {
        let p = tmp("fake.txt", b"abc\0def");
        assert!(matches!(
            extract_text(&p, &ExtractConfig::default()),
            Err(ExtractError::Binary)
        ));
    }

    #[test]
    fn size_limits_apply_to_the_file_and_to_the_text() {
        let cfg = ExtractConfig {
            max_file_bytes: 8,
            max_text_bytes: 4,
            ..Default::default()
        };
        let big = tmp("big.txt", b"0123456789");
        assert!(matches!(
            extract_text(&big, &cfg),
            Err(ExtractError::TooLarge(10))
        ));

        let cfg = ExtractConfig {
            max_file_bytes: 100,
            max_text_bytes: 4,
            ..Default::default()
        };
        let e = extract_text(&big, &cfg).unwrap();
        assert_eq!(e.text, "0123");
        assert!(e.truncated);
    }

    #[test]
    fn truncation_does_not_split_a_utf8_character() {
        // 世 is 3 bytes; a 4-byte budget must not leave half of it behind.
        let p = tmp("u.txt", "世界".as_bytes());
        let cfg = ExtractConfig {
            max_file_bytes: 100,
            max_text_bytes: 4,
            ..Default::default()
        };
        let e = extract_text(&p, &cfg).unwrap();
        assert_eq!(e.text, "世");
        assert!(e.truncated);
    }

    #[test]
    fn unknown_and_parser_formats_are_distinguished() {
        assert!(is_text_ext("rs"));
        assert!(is_text_ext("TSX"));
        assert!(!is_text_ext("png"));
        assert!(needs_parser("pdf"));
        let p = tmp("x.pdf", b"%PDF-1.7");
        assert!(matches!(
            extract_text(&p, &ExtractConfig::default()),
            Err(ExtractError::NotText)
        ));
    }

    #[test]
    fn snippet_centres_on_the_match() {
        let text = "The quick brown fox jumps over the lazy dog";
        let s = snippet(text, &["brown"], 20);
        assert!(s.contains("brown"), "{s}");
        assert!(s.starts_with('…'), "{s}");
        assert!(s.ends_with('…'), "{s}");
    }
}
