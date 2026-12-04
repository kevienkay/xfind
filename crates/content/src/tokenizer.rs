//! CJK-aware tokenizer: bigrams for Chinese, whole words for everything else.
//!
//! # Why bigrams and not a dictionary
//!
//! Chinese has no spaces. A dictionary segmenter (`jieba`, `cang-jie`) needs a
//! word list, a version number and a rebuild whenever the list changes; it also
//! makes the index depend on a 5 MB data file at runtime. Bigrams need none of
//! that:
//!
//! ```text
//! 南京长江大桥  →  南 京 长 江 大 桥        (unigrams)
//!                  南京 京长 长江 江大 大桥  (bigrams)
//! ```
//!
//! Any query of two or more characters is itself a bigram sequence, so it hits
//! exactly the right postings without knowing where the word boundaries are.
//! The cost is index size (roughly 2x for pure Chinese), which is the trade the
//! architecture doc makes explicitly: correctness and no external dictionary
//! first, better precision later if the corpus asks for it.
//!
//! # Mixed text
//!
//! A run of Latin letters/digits is emitted as one token, so `chrome.exe` is
//! `chrome` + `exe` and `HTTPServer` is `httpserver` (the lower-caser runs
//! after us). A CJK run never swallows the Latin run next to it, so
//! `Rust语言` indexes as `rust` + `语` + `言` + `语言`.
//!
//! # Why not `SimpleTokenizer`
//!
//! `SimpleTokenizer` splits on non-alphanumeric and treats a whole Chinese
//! sentence as one token — searching any word inside it returns nothing. That
//! is the single most visible failure mode of a "cross-platform Everything",
//! so it gets its own tokenizer rather than a config flag.

use tantivy::tokenizer::{Token, TokenStream, Tokenizer};

/// Tokenizer name registered in the index, used by both the schema and the
/// query parser. If the two ever disagree, search silently returns nothing.
pub const TOKENIZER_NAME: &str = "cjk";

/// True for characters that are written without spaces between words.
#[inline]
pub fn is_cjk(c: char) -> bool {
    matches!(c as u32,
        0x3040..=0x30FF     // hiragana + katakana
        | 0x3400..=0x4DBF   // CJK extension A
        | 0x4E00..=0x9FFF   // CJK unified ideographs
        | 0xAC00..=0xD7AF   // hangul syllables
        | 0xF900..=0xFAFF   // CJK compatibility ideographs
    )
}

#[derive(Clone, Default)]
pub struct CjkBigramTokenizer {
    token: Token,
}

pub struct CjkBigramStream<'a> {
    text: &'a str,
    chars: std::str::CharIndices<'a>,
    token: &'a mut Token,
    /// Previous CJK character of the current run, if the run is still open.
    prev_cjk: Option<(usize, char)>,
    /// Bigram to emit on the next call (the unigram was emitted first).
    pending_bigram: Option<(usize, usize)>,
    /// Start of the open Latin/digit run.
    alnum_start: Option<usize>,
    /// A character consumed while closing a run, to be re-examined.
    peeked: Option<(usize, char)>,
}

impl Tokenizer for CjkBigramTokenizer {
    type TokenStream<'a> = CjkBigramStream<'a>;

    fn token_stream<'a>(&'a mut self, text: &'a str) -> Self::TokenStream<'a> {
        self.token.reset();
        CjkBigramStream {
            text,
            chars: text.char_indices(),
            token: &mut self.token,
            prev_cjk: None,
            pending_bigram: None,
            alnum_start: None,
            peeked: None,
        }
    }
}

impl CjkBigramStream<'_> {
    fn emit(&mut self, from: usize, to: usize) {
        self.token.text.clear();
        self.token.text.push_str(&self.text[from..to]);
        self.token.offset_from = from;
        self.token.offset_to = to;
        self.token.position = self.token.position.wrapping_add(1);
        self.token.position_length = 1;
    }
}

impl TokenStream for CjkBigramStream<'_> {
    fn advance(&mut self) -> bool {
        loop {
            if let Some((from, to)) = self.pending_bigram.take() {
                self.emit(from, to);
                return true;
            }

            let (i, c) = match self.peeked.take() {
                Some(x) => x,
                None => match self.chars.next() {
                    Some(x) => x,
                    None => {
                        // End of text: close an open Latin run.
                        if let Some(start) = self.alnum_start.take() {
                            self.emit(start, self.text.len());
                            return true;
                        }
                        return false;
                    }
                },
            };

            if is_cjk(c) {
                // A CJK char terminates a Latin run without consuming it.
                if let Some(start) = self.alnum_start.take() {
                    self.peeked = Some((i, c));
                    self.emit(start, i);
                    return true;
                }
                let end = i + c.len_utf8();
                // Only adjacent CJK characters form a bigram; punctuation
                // between them breaks the run (and `prev_cjk` is cleared below).
                if let Some((pi, pc)) = self.prev_cjk {
                    if pi + pc.len_utf8() == i {
                        self.pending_bigram = Some((pi, end));
                    }
                }
                self.prev_cjk = Some((i, c));
                self.emit(i, end);
                return true;
            }

            if c.is_alphanumeric() {
                if self.alnum_start.is_none() {
                    self.alnum_start = Some(i);
                }
                self.prev_cjk = None;
                continue;
            }

            // Punctuation / whitespace: close whatever is open and skip it.
            self.prev_cjk = None;
            if let Some(start) = self.alnum_start.take() {
                self.peeked = Some((i, c));
                self.emit(start, i);
                return true;
            }
        }
    }

    fn token(&self) -> &Token {
        self.token
    }

    fn token_mut(&mut self) -> &mut Token {
        self.token
    }
}

/// Collect the tokens of `text` as strings. Test-only convenience, but public so
/// the tokenizer can be checked from an integration test without a schema.
pub fn tokens(text: &str) -> Vec<String> {
    let mut tk = CjkBigramTokenizer::default();
    let mut stream = tk.token_stream(text);
    let mut out = Vec::new();
    while stream.advance() {
        out.push(stream.token().text.clone());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chinese_gets_unigrams_and_bigrams() {
        let t = tokens("南京长江大桥");
        for want in ["南", "京", "南京", "京长", "长江", "江大", "大桥"] {
            assert!(t.contains(&want.to_string()), "{want} missing from {t:?}");
        }
        // 6 unigrams + 5 bigrams; no cross-boundary garbage.
        assert_eq!(t.len(), 11, "{t:?}");
        assert!(!t.contains(&"桥南".to_string()));
    }

    #[test]
    fn punctuation_breaks_a_cjk_run() {
        let t = tokens("长江，大桥");
        assert!(t.contains(&"长江".to_string()));
        assert!(t.contains(&"大桥".to_string()));
        // The comma must not create 江大.
        assert!(!t.contains(&"江大".to_string()), "{t:?}");
    }

    #[test]
    fn latin_runs_stay_whole_and_cjk_does_not_swallow_them() {
        assert_eq!(tokens("chrome.exe"), vec!["chrome", "exe"]);
        let t = tokens("Rust语言");
        assert!(t.contains(&"Rust".to_string()));
        assert!(t.contains(&"语言".to_string()), "{t:?}");
    }

    #[test]
    fn empty_and_punctuation_only_text_yield_nothing() {
        assert!(tokens("").is_empty());
        assert!(tokens(" ,.; ").is_empty());
    }
}
