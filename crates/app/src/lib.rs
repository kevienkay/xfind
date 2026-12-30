//! The application layer: one search request, two engines, one result list.
//!
//! This crate is what a UI (or the CLI) talks to. It owns the policy that the
//! engines deliberately do not:
//!
//! * **mode selection** — filename only, content only, or both;
//! * **structured filters** — an ext/size/type filter is compiled to the same
//!   expression the query language produces, so there is exactly one filter
//!   implementation;
//! * **fusion** — native scores are integer heuristics (exact > prefix >
//!   substring, minus depth), content scores are BM25. They are not comparable.
//!   Ranking fusion therefore uses ranks, not raw scores (see [`RRF_K`]);
//! * **resolution** — the content index is keyed by platform identity, so a hit
//!   is mapped back to a path through the native table, and a hit whose file
//!   disappeared between the two engines is dropped rather than shown as a
//!   ghost.
//!
//! ```no_run
//! use fastfind_app::{Engine, SearchMode, SearchRequest};
//! use fastfind_core::IndexBuilder;
//!
//! let mut b = IndexBuilder::new(16, 1, b'/');
//! b.upsert(1, 1, "/", 0, 0, 0, 0x10);
//! b.upsert(2, 1, "report.md", 10, 0, 0, 0);
//! let engine = Engine::new(b.finish());
//! let resp = engine.search(&SearchRequest {
//!     query: "report".into(),
//!     mode: SearchMode::Filename,
//!     ..Default::default()
//! });
//! assert_eq!(resp.results.len(), 1);
//! ```

pub mod config;
pub mod file_ops;
mod sort;
pub use sort::{Column, Sort};
pub mod content_search;
pub mod ipc;
pub mod lock;
pub mod login;
pub mod paths;
pub mod process;
pub mod single;

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Instant;

use fastfind_content::extract::{extract_text, snippet, ExtractConfig};
use fastfind_content::ContentEngine;
use fastfind_core::eval::{eval_node, search_page, Hit};
use fastfind_core::model::{is_dir, is_hidden, SIZE_UNKNOWN, TIME_UNKNOWN};
use fastfind_core::{
    parse_size, parse_time, CmpOp, Expr, FileType, Kind, Matcher, NodeId, Pattern, Query, Snapshot,
    TimeField, TimeSpec,
};

/// Reciprocal-rank-fusion constant, from the original TREC work (Cormack et al.
/// 2009). 60 is the value everyone uses; it makes the top few ranks dominate
/// without letting rank 1 swamp the agreement of ranks 2–10.
pub const RRF_K: f32 = 60.0;

/// A content hit that has been resolved to a node in the snapshot and passed
/// the structured filters.
///
/// Resolving before the caller's `limit` is what makes the limit mean "rows the
/// user can see" rather than "documents Tantivy happened to return".
struct ContentRow {
    node: NodeId,
    frn: u64,
    score: f32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SearchMode {
    /// Names and paths only. Works with no content index at all.
    Filename,
    /// Contents only. Requires a content index.
    FullText,
    /// Both, fused. Degrades to `Filename` when there is no content index.
    Combined,
}

impl SearchMode {
    pub fn as_str(self) -> &'static str {
        match self {
            SearchMode::Filename => "filename",
            SearchMode::FullText => "fulltext",
            SearchMode::Combined => "combined",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Some(match s.to_ascii_lowercase().as_str() {
            "filename" | "name" | "file" => SearchMode::Filename,
            "fulltext" | "text" | "content" => SearchMode::FullText,
            "combined" | "all" | "both" => SearchMode::Combined,
            _ => return None,
        })
    }
}

/// A filter that a UI can express with a checkbox, compiled to the same AST the
/// query language uses.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SearchFilter {
    /// Extension set; each member is an exact extension (`rs`) or a glob (`p*`).
    Ext(Vec<String>),
    /// Substring of the full path.
    Path(String),
    Size(CmpOp, u64),
    SizeRange(u64, u64),
    Modified(TimeSpec),
    Created(TimeSpec),
    Type(FileType),
    IsDir,
    IsFile,
    IsHidden,
}

impl SearchFilter {
    /// Parse the `key:value` form used on the command line (`ext:rs,py`,
    /// `size:>1mb`, `modified:<7d`, `type:image`, `is:dir`).
    pub fn parse(s: &str, now: i64) -> Option<Self> {
        let (key, value) = s.split_once(':')?;
        let value = value.trim();
        Some(match key.to_ascii_lowercase().as_str() {
            "ext" => {
                let list: Vec<String> = value
                    .split([',', ';'])
                    .map(|x| x.trim().trim_start_matches('.').to_string())
                    .filter(|x| !x.is_empty())
                    .collect();
                if list.is_empty() {
                    return None;
                }
                SearchFilter::Ext(list)
            }
            "path" => SearchFilter::Path(value.to_string()),
            "size" if value.contains("..") => {
                let (a, b) = value.split_once("..")?;
                let ((CmpOp::Eq, lo), (CmpOp::Eq, hi)) = (parse_size(a)?, parse_size(b)?) else {
                    return None;
                };
                SearchFilter::SizeRange(lo, hi)
            }
            "size" => {
                let (op, n) = parse_size(value)?;
                SearchFilter::Size(op, n)
            }
            "modified" | "dm" => SearchFilter::Modified(parse_time(value, now)?),
            "created" | "dc" => SearchFilter::Created(parse_time(value, now)?),
            "type" => SearchFilter::Type(FileType::parse(value)?),
            "is" => match value.to_ascii_lowercase().as_str() {
                "dir" | "directory" | "folder" => SearchFilter::IsDir,
                "file" => SearchFilter::IsFile,
                "hidden" => SearchFilter::IsHidden,
                _ => return None,
            },
            _ => return None,
        })
    }

    fn to_expr(&self) -> Expr {
        match self {
            SearchFilter::Ext(list) => Expr::Or(
                list.iter()
                    .map(|e| Expr::Term(Matcher::Ext(Pattern::for_ext(e))))
                    .collect(),
            ),
            SearchFilter::Path(p) => Expr::Term(Matcher::Path(Pattern::for_path(p))),
            SearchFilter::Size(op, n) => Expr::Term(Matcher::Size(*op, *n)),
            SearchFilter::SizeRange(lo, hi) => Expr::And(vec![
                Expr::Term(Matcher::Size(CmpOp::Ge, *lo)),
                Expr::Term(Matcher::Size(CmpOp::Le, *hi)),
            ]),
            SearchFilter::Modified(s) => Expr::Term(Matcher::Time(TimeField::Modified, *s)),
            SearchFilter::Created(s) => Expr::Term(Matcher::Time(TimeField::Created, *s)),
            SearchFilter::Type(t) => Expr::Term(Matcher::Type(*t)),
            SearchFilter::IsDir => Expr::Term(Matcher::Kind(Kind::Dir)),
            SearchFilter::IsFile => Expr::Term(Matcher::Kind(Kind::File)),
            SearchFilter::IsHidden => Expr::Term(Matcher::Kind(Kind::Hidden)),
        }
    }
}

#[derive(Debug, Clone)]
pub struct SearchRequest {
    /// Free text. In `Filename` mode this is the native query language; in
    /// `FullText`/`Combined` it is plain text (a search box, not a syntax).
    pub query: String,
    pub mode: SearchMode,
    pub filters: Vec<SearchFilter>,
    pub sort: Option<Sort>,
    pub limit: usize,
    pub offset: usize,
    /// Generate a content snippet for content-matched rows. Off by default for
    /// filename mode, where there is no content match to centre it on.
    pub snippets: bool,
}

impl Default for SearchRequest {
    fn default() -> Self {
        Self {
            query: String::new(),
            mode: SearchMode::Filename,
            filters: Vec::new(),
            sort: None,
            limit: 20,
            offset: 0,
            snippets: false,
        }
    }
}

impl SearchRequest {
    pub fn new(query: impl Into<String>) -> Self {
        Self {
            query: query.into(),
            ..Default::default()
        }
    }

    pub fn mode(mut self, mode: SearchMode) -> Self {
        self.mode = mode;
        if mode != SearchMode::Filename {
            self.snippets = true;
        }
        self
    }

    pub fn filter(mut self, f: SearchFilter) -> Self {
        self.filters.push(f);
        self
    }

    pub fn limit(mut self, n: usize) -> Self {
        self.limit = n;
        self
    }

    pub fn offset(mut self, n: usize) -> Self {
        self.offset = n;
        self
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MatchedField {
    Name,
    Content,
}

/// The wire shape of one result row.
///
/// This is a public contract, not an internal type: `--json` prints it and the
/// daemon sends it over a socket. Renaming a field is a breaking change.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct SearchResult {
    /// Platform identity ([`fastfind_core::FileIdentity::key`]).
    pub file_id: u64,
    pub name: String,
    pub path: String,
    /// Fused score. Comparable only within this response.
    pub score: f32,
    /// The native engine's own score, when this file matched by name.
    ///
    /// Unlike [`score`](Self::score) this one *is* comparable across responses
    /// and across volumes: it is a function of the file alone — kind of match,
    /// name length, depth, hidden bit, age — and never of the corpus. That is
    /// what lets a daemon holding one index per disk answer a single query over
    /// all of them by merging on this number, and get exactly the order one big
    /// index would have produced.
    pub native_score: Option<i32>,
    pub matched: Vec<MatchedField>,
    pub snippet: Option<String>,
    pub size: Option<u64>,
    pub modified_at: Option<i64>,
    pub is_dir: bool,
    /// The volume this file is on is not mounted right now.
    ///
    /// Not a property of the file — it is a property of the machine at the
    /// moment of the query — so it is set by whoever knows the volumes, after
    /// the search. `serde(default)` for the same reason `build` has it: a
    /// daemon from before this field must still answer.
    ///
    /// Why it exists: an external disk that is unplugged leaves its rows in the
    /// index, and a row that looks exactly like every other row but cannot be
    /// opened is worse than no row. A client that knows can say so; one that
    /// does not is guessing from `stat` on a path it was about to open anyway.
    #[serde(default)]
    pub volume_missing: bool,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct SearchResponse {
    pub results: Vec<SearchResult>,
    pub mode: SearchMode,
    /// Candidates the engines considered before ranking (native only).
    pub candidates: usize,
    /// `true` when the native side did not rank at all: `results` is the first
    /// page in index order and `candidates` is the exact number of matches.
    ///
    /// Only a one-byte name query takes this path, and it is the one case where
    /// the count is the answer — see `fastfind_core::eval`. `serde(default)`
    /// because a daemon started before this field existed must still answer.
    #[serde(default)]
    pub unranked: bool,
    pub took_ms: f64,
    /// Non-fatal degradations, e.g. "fulltext requested without a content
    /// index". The UI should show these; they explain an empty result list.
    pub warnings: Vec<String>,
}

pub struct Engine {
    snap: Arc<Snapshot>,
    content: Option<ContentEngine>,
}

impl Engine {
    pub fn new(snap: Snapshot) -> Self {
        Self {
            snap: Arc::new(snap),
            content: None,
        }
    }

    pub fn with_content(snap: Snapshot, content: ContentEngine) -> Self {
        Self {
            snap: Arc::new(snap),
            content: Some(content),
        }
    }

    pub fn snapshot(&self) -> &Snapshot {
        &self.snap
    }

    pub fn content(&self) -> Option<&ContentEngine> {
        self.content.as_ref()
    }

    pub fn search(&self, req: &SearchRequest) -> SearchResponse {
        self.search_with(&self.snap, self.content.as_ref(), req)
    }

    /// An engine that owns nothing: every search supplies the snapshot and the
    /// content index.
    ///
    /// This exists for the daemon. It holds a `LiveIndex`, whose snapshot is
    /// behind a write lock and must not be cloned (40 MB at 500k nodes); a
    /// search therefore runs *inside* a read lock, with the snapshot passed in.
    pub fn detached() -> Self {
        let mut b = fastfind_core::IndexBuilder::new(1, 0, b'/');
        b.upsert(0, 0, "/", 0, 0, 0, fastfind_core::model::ATTR_DIRECTORY);
        Self {
            snap: Arc::new(b.finish()),
            content: None,
        }
    }

    /// Search a snapshot this engine does not own.
    ///
    /// `content` is a parameter rather than a field for the same reason: a
    /// daemon keeps its `ContentEngine` behind a mutex (it owns a Tantivy
    /// `IndexWriter`, which is not `Sync`), so it can only lend a reference.
    pub fn search_with(
        &self,
        snap: &Snapshot,
        content: Option<&ContentEngine>,
        req: &SearchRequest,
    ) -> SearchResponse {
        let started = Instant::now();
        let limit = req.limit.max(1);
        let mut warnings = Vec::new();

        // `keep` per engine: enough rows that a fused page after offset is still
        // correct. Fusing two lists of `offset + limit` and then slicing is not
        // the same as fusing full lists, but it is the standard approximation
        // and it is exact whenever one engine dominates the other.
        let keep = limit.saturating_add(req.offset).min(10_000);

        let native = if req.mode != SearchMode::FullText {
            let q = self.native_query(req);
            let (hits, stats) = match req.sort.filter(|_| req.mode == SearchMode::Filename) {
                Some(sort) => {
                    fastfind_core::eval::ordered_hits(snap, &q, keep, |n| sort.node_key(snap, n))
                }
                None => search_page(snap, &q, keep, 0),
            };
            (hits, stats.candidates, stats.unranked)
        } else {
            (Vec::new(), 0, false)
        };

        // Filters are applied to the native query (so they narrow the
        // candidate set) *and* to every content-derived row, because a content
        // hit never went through the native evaluator. One expression, one
        // meaning — see `eval_node`.
        let now = fastfind_core::model::now_unix();
        let filter = self.filter_expr(req);

        let content = match req.mode {
            SearchMode::Filename => None,
            SearchMode::FullText | SearchMode::Combined => match content {
                Some(engine) => {
                    match self.content_rows(snap, engine, &req.query, keep, &filter, now) {
                        Ok(rows) => Some(rows),
                        Err(e) => {
                            warnings.push(format!("content search failed: {e}"));
                            None
                        }
                    }
                }
                None => {
                    warnings.push(match req.mode {
                        SearchMode::FullText => {
                            "no content index; build one with `fastfind content <path>`".into()
                        }
                        _ => "no content index; showing filename matches only".into(),
                    });
                    None
                }
            },
        };

        let results = match (req.mode, content) {
            (SearchMode::Filename, _) => self.rows_from_native(snap, &native.0, &filter, now),
            (SearchMode::FullText, Some(rows)) => self.rows_from_content(snap, rows, req),
            (SearchMode::FullText, None) => Vec::new(),
            (SearchMode::Combined, Some(rows)) => {
                self.fuse(snap, &native.0, &rows, req, &filter, now)
            }
            (SearchMode::Combined, None) => self.rows_from_native(snap, &native.0, &filter, now),
        };

        let page: Vec<SearchResult> = results.into_iter().skip(req.offset).take(limit).collect();

        SearchResponse {
            results: page,
            mode: req.mode,
            candidates: native.1,
            // Only when the page actually came from that engine: a fused or
            // content-only answer is ordered by something else, so calling it
            // unranked would misdescribe what the rows are.
            unranked: native.2 && req.mode == SearchMode::Filename,
            took_ms: started.elapsed().as_secs_f64() * 1000.0,
            warnings,
        }
    }

    fn filter_expr(&self, req: &SearchRequest) -> Option<Expr> {
        let mut parts: Vec<Expr> = req.filters.iter().map(|f| f.to_expr()).collect();
        match parts.len() {
            0 => None,
            1 => parts.pop(),
            _ => Some(Expr::And(parts)),
        }
    }

    fn passes(&self, snap: &Snapshot, filter: &Option<Expr>, node: NodeId, now: i64) -> bool {
        match filter {
            None => true,
            Some(e) => eval_node(snap, e, node, now),
        }
    }

    /// Parse the native query and AND every structured filter into it.
    fn native_query(&self, req: &SearchRequest) -> Query {
        let now = fastfind_core::model::now_unix();
        let base = Query::parse(&req.query, now);
        if req.filters.is_empty() {
            return base;
        }
        let mut parts = Vec::with_capacity(req.filters.len() + 1);
        // An empty free-text query must not constrain anything.
        if !req.query.trim().is_empty() {
            parts.push(base.expr);
        }
        parts.extend(req.filters.iter().map(|f| f.to_expr()));
        Query {
            expr: if parts.len() == 1 {
                parts.pop().unwrap()
            } else {
                Expr::And(parts)
            },
            raw: base.raw,
            now,
        }
    }

    fn row(
        &self,
        snap: &Snapshot,
        node: NodeId,
        score: f32,
        native_score: Option<i32>,
        matched: Vec<MatchedField>,
    ) -> SearchResult {
        let t = &snap.table;
        let i = node as usize;
        let name = String::from_utf8_lossy(snap.names.get(t.name[i])).into_owned();
        let size = t.size.get(i);
        let size = (size != SIZE_UNKNOWN).then_some(size);
        let mtime = t.mtime_at(node);
        let modified_at = (mtime != TIME_UNKNOWN).then_some(mtime);
        SearchResult {
            file_id: t.frn[i],
            path: snap.path_of(node),
            name,
            score,
            native_score,
            matched,
            snippet: None,
            size,
            modified_at,
            is_dir: is_dir(t.attrs_of(node)),
            // Set by the caller that knows the volumes: `Engine` searches one
            // snapshot and has no idea whether the disk under it is still there.
            volume_missing: false,
        }
    }

    fn rows_from_native(
        &self,
        snap: &Snapshot,
        hits: &[Hit],
        filter: &Option<Expr>,
        now: i64,
    ) -> Vec<SearchResult> {
        hits.iter()
            .filter(|h| self.passes(snap, filter, h.node, now))
            .map(|h| {
                self.row(
                    snap,
                    h.node,
                    h.score as f32,
                    Some(h.score),
                    vec![MatchedField::Name],
                )
            })
            .collect()
    }

    /// Content hits, resolved to snapshot nodes and filtered, `want` of them.
    ///
    /// Paging rather than one call is the fix for a silent shortfall: the index
    /// can hold documents the snapshot no longer has (nothing deletes them
    /// unless `content` runs a collection pass), and each one used to consume a
    /// slot in `keep` before being dropped here. Ask for 50, get 9 — with
    /// nothing saying why. Now the page is filled from further down the result
    /// list, so `limit` counts rows the caller can actually see.
    ///
    /// The batch doubles so a mostly-stale index costs O(log n) round trips
    /// rather than one per row; `SCAN_CAP` bounds the pathological case where
    /// the whole index is stale.
    fn content_rows(
        &self,
        snap: &Snapshot,
        engine: &ContentEngine,
        query: &str,
        want: usize,
        filter: &Option<Expr>,
        now: i64,
    ) -> Result<Vec<ContentRow>, fastfind_content::ContentError> {
        const SCAN_CAP: usize = 100_000;
        let mut out: Vec<ContentRow> = Vec::with_capacity(want.min(4096));
        let mut seen: std::collections::HashSet<u64> = std::collections::HashSet::new();
        let mut offset = 0usize;
        let mut batch = want.max(64);
        loop {
            let hits = engine.search_page(query, batch, offset)?;
            let got = hits.len();
            for h in hits {
                let Some(node) = snap
                    .node_by_identity(fastfind_core::FileIdentity::new(snap.volume_id, h.file_id))
                else {
                    // The content index still has a document for a file the
                    // native index no longer knows. Drop it: a ghost row with
                    // no path is worse than one fewer result.
                    continue;
                };
                if !seen.insert(h.file_id) {
                    continue;
                }
                if !self.passes(snap, filter, node, now) {
                    continue;
                }
                out.push(ContentRow {
                    node,
                    frn: h.file_id,
                    score: h.score,
                });
                if out.len() >= want {
                    return Ok(out);
                }
            }
            offset += got;
            if got < batch || offset >= SCAN_CAP {
                break;
            }
            batch = (batch * 2).min(8_192);
        }
        Ok(out)
    }

    fn rows_from_content(
        &self,
        snap: &Snapshot,
        rows: Vec<ContentRow>,
        req: &SearchRequest,
    ) -> Vec<SearchResult> {
        let needles = if req.snippets {
            tokenize_needles(&req.query)
        } else {
            Vec::new()
        };
        rows.into_iter()
            .map(|r| {
                // Content-only: no native score, so a cross-volume merge puts it
                // after every name match rather than inventing a rank for it.
                let mut row = self.row(snap, r.node, r.score, None, vec![MatchedField::Content]);
                if req.snippets {
                    row.snippet = self.make_snippet(&row.path, &needles);
                }
                row
            })
            .collect()
    }

    /// Reciprocal rank fusion.
    ///
    /// `1/(k + rank)` per list, summed. Ranks start at 1. A document that is
    /// rank 1 in both lists scores 2/61 ≈ 0.0328; one that is rank 1 in a single
    /// list scores 1/61 ≈ 0.0164. Raw scores are never compared, which is the
    /// whole point: the native engine's "exact name" bonus and BM25 live on
    /// different scales and have no calibration between them.
    fn fuse(
        &self,
        snap: &Snapshot,
        native: &[Hit],
        content: &[ContentRow],
        req: &SearchRequest,
        filter: &Option<Expr>,
        now: i64,
    ) -> Vec<SearchResult> {
        let mut fused: HashMap<u64, (f32, bool, bool, NodeId, Option<i32>)> = HashMap::new();
        for (rank, h) in native.iter().enumerate() {
            let frn = snap.table.frn[h.node as usize];
            let e = fused
                .entry(frn)
                .or_insert((0.0, false, false, h.node, None));
            e.0 += 1.0 / (RRF_K + rank as f32 + 1.0);
            e.1 = true;
            e.4 = Some(h.score);
        }
        for (rank, r) in content.iter().enumerate() {
            let e = fused
                .entry(r.frn)
                .or_insert((0.0, false, false, r.node, None));
            e.0 += 1.0 / (RRF_K + rank as f32 + 1.0);
            e.2 = true;
        }

        let needles = if req.snippets {
            tokenize_needles(&req.query)
        } else {
            Vec::new()
        };
        let mut rows: Vec<SearchResult> = fused
            .into_values()
            .filter(|(_, _, _, node, _)| self.passes(snap, filter, *node, now))
            .map(|(score, in_name, in_content, node, native_score)| {
                let mut matched = Vec::new();
                if in_name {
                    matched.push(MatchedField::Name);
                }
                if in_content {
                    matched.push(MatchedField::Content);
                }
                let mut row = self.row(snap, node, score, native_score, matched);
                if in_content && req.snippets {
                    row.snippet = self.make_snippet(&row.path, &needles);
                }
                row
            })
            .collect();
        // Deterministic tie-break: path, then identity. Without it the same
        // query can return a different order run to run (HashMap iteration).
        rows.sort_by(|a, b| {
            b.score
                .partial_cmp(&a.score)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.path.cmp(&b.path))
                .then_with(|| a.file_id.cmp(&b.file_id))
        });
        rows
    }

    fn make_snippet(&self, path: &str, needles: &[String]) -> Option<String> {
        read_snippet(path.as_ref(), needles)
    }
}

pub fn content_excerpt(path: &std::path::Path, query: &str) -> Option<String> {
    read_snippet(path, &tokenize_needles(query))
}

fn read_snippet(path: &std::path::Path, needles: &[String]) -> Option<String> {
    let text = extract_text(path, &ExtractConfig::default()).ok()?;
    let refs: Vec<&str> = needles.iter().map(String::as_str).collect();
    Some(snippet(&text.text, &refs, 160))
}

/// Split a free-text query into words for snippet centring. Uses the same
/// tokenizer as the index, so a snippet is centred on a token that actually
/// exists in the index.
fn tokenize_needles(q: &str) -> Vec<String> {
    let toks = fastfind_content::tokenizer::tokens(q);
    // Prefer the longest tokens: "长江" is a better anchor than "长".
    let mut toks = toks;
    toks.sort_by_key(|t| std::cmp::Reverse(t.chars().count()));
    toks.dedup();
    toks.truncate(4);
    toks
}

/// `true` when the node would be hidden from a default listing. Exposed because
/// both the UI and the CLI need the same definition.
pub fn is_hidden_node(snap: &Snapshot, node: NodeId) -> bool {
    is_hidden(snap.table.attrs_of(node))
}
