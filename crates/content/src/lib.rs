//! Content search: the second engine.
//!
//! The native engine answers "which file is called *report*". This crate answers
//! "which file *contains* 南京长江大桥". They are separate on purpose (doc §1.2):
//!
//! * the native index is a compact column store with trigram postings, ~71
//!   bytes per file, 3.8 ms worst case at 519k files;
//! * the content index is Tantivy, with a real inverted index, BM25 and
//!   segments — tens to hundreds of bytes per *word*, only for files that have
//!   text.
//!
//! Merging them into one index would force every filename query to pay for
//! tokenization and vice versa. Instead they share exactly one thing: the
//! [`FileIdentity`] key. The content index stores the platform identity
//! (`frn` / `st_ino`), never a dense node id, so a native rebuild (which
//! renumbers every node) does not invalidate a single content document.
//!
//! ```text
//! file ──extract──▶ text ──tokenize──▶ Tantivy ──▶ [file_id, score]
//!                                                     │
//!                          FileIdentity ──▶ NodeId ───┘  (native table)
//! ```
//!
//! # Lifecycle
//!
//! ```no_run
//! use fastfind_content::{ContentDoc, ContentEngine};
//!
//! let mut e = ContentEngine::open("/tmp/ff-content", 7, 64 << 20).unwrap();
//! e.upsert(&ContentDoc {
//!     file_id: 42,
//!     name: "notes.md",
//!     ext: "md",
//!     content: "南京长江大桥",
//!     modified_at: 0,
//!     file_size: 18,
//! }).unwrap();
//! e.commit().unwrap();
//! let hits = e.search("长江", 10).unwrap();
//! assert_eq!(hits[0].file_id, 42);
//! ```

pub mod documents;
pub mod extract;
pub mod state;
pub mod tokenizer;

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use tantivy::collector::TopDocs;
use tantivy::query::{AllQuery, BooleanQuery, BoostQuery, Occur, Query, TermQuery};
use tantivy::schema::{
    Field, IndexRecordOption, NumericOptions, Schema, TantivyDocument, TextFieldIndexing,
    TextOptions, Value,
};
use tantivy::tokenizer::{LowerCaser, TextAnalyzer};
use tantivy::{Index, IndexReader, IndexWriter, ReloadPolicy, Term};

pub use extract::{ExtractConfig, ExtractError, Extracted};
pub use state::{ContentIndexRecord, IndexStatus, StateTable};
pub use tokenizer::{CjkBigramTokenizer, TOKENIZER_NAME};

use fastfind_core::VolumeId;

/// Tantivy's own directory name inside the app's data dir, per doc §8.2.
pub const INDEX_DIR: &str = "tantivy";
/// The state table's file name. Public because `doctor` reads the counts
/// without opening Tantivy, and one copy of a path is one copy to keep right.
pub const STATE_FILE: &str = "content-state.bin";
const VOLUME_FILE: &str = "volume.bin";
const DEFAULT_WRITER_BUDGET: usize = 64 << 20;

#[derive(Debug)]
pub enum ContentError {
    Tantivy(tantivy::TantivyError),
    Io(std::io::Error),
    /// The directory belongs to a different volume. Mixing identities from two
    /// volumes in one index would silently resolve `st_ino` 42 to the wrong file.
    VolumeMismatch {
        found: u32,
        expected: VolumeId,
    },
    /// The user's query could not be parsed even after escaping.
    Query(String),
    /// A read-only engine was asked to write.
    ///
    /// Tantivy's `IndexWriter` is an exclusive lock on the directory, so the
    /// daemon — which only ever queries — used to hold it from `open` until it
    /// exited. That made `fastfind content` fail with `LockBusy` for as long as
    /// the app was up, which is always, because login startup is on. The writer
    /// is now optional, and this is what the mutating methods say when it is
    /// absent: loudly, rather than pretending the write happened.
    ReadOnly,
    /// `open_read_only` was pointed at a directory with no index in it.
    NoIndex(std::path::PathBuf),
}

impl std::fmt::Display for ContentError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ContentError::Tantivy(e) => write!(f, "tantivy: {e}"),
            ContentError::Io(e) => write!(f, "io: {e}"),
            ContentError::VolumeMismatch { found, expected } => {
                write!(f, "content index belongs to volume {found}, not {expected}")
            }
            ContentError::Query(q) => write!(f, "bad query: {q}"),
            ContentError::ReadOnly => write!(f, "this content index is open for reading only"),
            ContentError::NoIndex(p) => write!(f, "no content index at {}", p.display()),
        }
    }
}

impl std::error::Error for ContentError {}

impl From<tantivy::TantivyError> for ContentError {
    fn from(e: tantivy::TantivyError) -> Self {
        ContentError::Tantivy(e)
    }
}

impl From<std::io::Error> for ContentError {
    fn from(e: std::io::Error) -> Self {
        ContentError::Io(e)
    }
}

pub type Result<T> = std::result::Result<T, ContentError>;

/// The schema fields, resolved once at open time.
#[derive(Debug, Clone, Copy)]
pub struct Fields {
    /// Platform identity. Indexed (so a re-index can delete the old document),
    /// stored and fast (so a hit can be read back without the stored content).
    pub file_id: Field,
    pub name: Field,
    pub ext: Field,
    pub content: Field,
    pub modified_at: Field,
    pub file_size: Field,
}

/// One document to index.
#[derive(Debug, Clone, Copy)]
pub struct ContentDoc<'a> {
    pub file_id: u64,
    pub name: &'a str,
    pub ext: &'a str,
    pub content: &'a str,
    pub modified_at: i64,
    pub file_size: u64,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ContentHit {
    pub file_id: u64,
    /// BM25 score. Only meaningful *within* one result set — never compare it
    /// with a native engine score (see `crates/app`'s rank fusion).
    pub score: f32,
}

/// Batch commit policy (doc §6.4).
///
/// Committing per file is a disaster: every commit creates a segment and an
/// fsync. Committing too rarely makes fresh content invisible. The defaults are
/// the doc's: 20k documents or 10 seconds, whichever comes first.
#[derive(Debug, Clone, Copy)]
pub struct CommitPolicy {
    pub max_docs: usize,
    pub max_interval: Duration,
}

impl Default for CommitPolicy {
    fn default() -> Self {
        Self {
            max_docs: 20_000,
            max_interval: Duration::from_secs(10),
        }
    }
}

/// What happened to one file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IndexOutcome {
    Indexed,
    /// Already up to date (size, mtime and hash agree).
    Unchanged,
    /// Not text, too large, binary, or a P1 format without a parser.
    Skipped,
    /// Extraction failed for an unexpected reason (recorded, not fatal).
    Failed,
}

pub struct ContentEngine {
    index: Index,
    reader: IndexReader,
    /// `None` when the index was opened for reading. Tantivy's writer is an
    /// exclusive lock on the directory, so a process that only queries must not
    /// hold one — see [`ContentError::ReadOnly`].
    writer: Option<IndexWriter>,
    fields: Fields,
    volume: VolumeId,
    state: StateTable,
    policy: CommitPolicy,
    uncommitted: usize,
    last_commit: Instant,
    dir: PathBuf,
    extract_cfg: ExtractConfig,
}

impl ContentEngine {
    /// Open (or create) a content index for `volume`, ready to index.
    pub fn open(dir: impl AsRef<Path>, volume: VolumeId, budget: usize) -> Result<Self> {
        Self::open_with(dir, volume, budget, CommitPolicy::default())
    }

    /// Open an existing content index for querying only.
    ///
    /// No writer is created, so the directory is not locked and another process
    /// may index into it while this one answers. Nothing is created either: a
    /// read-only open of a directory that has no index is an error, not a
    /// reason to make one.
    pub fn open_read_only(dir: impl AsRef<Path>, volume: VolumeId) -> Result<Self> {
        Self::open_inner(
            dir.as_ref(),
            volume,
            DEFAULT_WRITER_BUDGET,
            CommitPolicy::default(),
            false,
        )
    }

    pub fn open_with(
        dir: impl AsRef<Path>,
        volume: VolumeId,
        budget: usize,
        policy: CommitPolicy,
    ) -> Result<Self> {
        Self::open_inner(dir.as_ref(), volume, budget, policy, true)
    }

    fn open_inner(
        dir: &Path,
        volume: VolumeId,
        budget: usize,
        policy: CommitPolicy,
        writable: bool,
    ) -> Result<Self> {
        let dir = dir.to_path_buf();
        if writable {
            std::fs::create_dir_all(&dir)?;
        }
        let index_dir = dir.join(INDEX_DIR);

        // A content index is single-volume by construction. Refuse to mix.
        let vol_path = dir.join(VOLUME_FILE);
        if vol_path.exists() {
            let found = u32::from_le_bytes(std::fs::read(&vol_path)?[..4].try_into().unwrap());
            if found != volume {
                return Err(ContentError::VolumeMismatch {
                    found,
                    expected: volume,
                });
            }
        } else if writable {
            std::fs::write(&vol_path, volume.to_le_bytes())?;
        }

        let schema = build_schema();
        let exists = index_dir.join("meta.json").exists();
        let index = if exists {
            let index = Index::open_in_dir(&index_dir)?;
            // The schema in the directory is authoritative; if it disagrees with
            // the one compiled in, the layout changed and the index must be
            // rebuilt rather than read with wrong field ids.
            if index.schema() != schema {
                return Err(ContentError::Tantivy(tantivy::TantivyError::SchemaError(
                    "content schema changed; delete content-index/ to rebuild".into(),
                )));
            }
            index
        } else if writable {
            std::fs::create_dir_all(&index_dir)?;
            let index = Index::create_in_dir(&index_dir, schema.clone())?;
            index
        } else {
            return Err(ContentError::NoIndex(index_dir));
        };

        // Both indexing and query parsing must use the same analyzer. Registering
        // it on the index (not on the parser) is what guarantees that.
        index.tokenizers().register(
            TOKENIZER_NAME,
            TextAnalyzer::builder(CjkBigramTokenizer::default())
                .filter(LowerCaser)
                .build(),
        );

        let reader = index
            .reader_builder()
            .reload_policy(ReloadPolicy::Manual)
            .try_into()?;
        let writer: Option<IndexWriter> = if writable {
            Some(index.writer(budget.max(DEFAULT_WRITER_BUDGET / 8))?)
        } else {
            None
        };
        let fields = resolve_fields(&schema);

        // The state is a writer's change-detection cache, not query data. A
        // daemon only needs Tantivy's reader; loading the hash table here used
        // ~20 MiB for 195k records without serving a single query.
        let state = match writable.then(|| StateTable::load(&dir.join(STATE_FILE))) {
            None => StateTable::new(),
            Some(Ok(s)) => s,
            Some(Err(e)) if e.kind() == std::io::ErrorKind::NotFound => StateTable::new(),
            // A corrupt state file is recoverable: rebuild it by re-indexing.
            Some(Err(_)) => StateTable::new(),
        };

        Ok(Self {
            index,
            reader,
            writer,
            fields,
            volume,
            state,
            policy,
            uncommitted: 0,
            last_commit: Instant::now(),
            dir,
            extract_cfg: ExtractConfig::default(),
        })
    }

    /// Is this engine allowed to index?
    pub fn is_writable(&self) -> bool {
        self.writer.is_some()
    }

    fn writer_mut(&mut self) -> Result<&mut IndexWriter> {
        self.writer.as_mut().ok_or(ContentError::ReadOnly)
    }

    /// The underlying Tantivy index, for callers that need a custom collector.
    pub fn index(&self) -> &Index {
        &self.index
    }

    pub fn fields(&self) -> Fields {
        self.fields
    }

    pub fn volume(&self) -> VolumeId {
        self.volume
    }

    /// Writer's change-detection state; empty on query-only instances.
    pub fn state(&self) -> &StateTable {
        &self.state
    }

    pub fn set_extract_config(&mut self, cfg: ExtractConfig) {
        self.extract_cfg = cfg;
    }

    /// Documents visible to search (last commit).
    pub fn doc_count(&self) -> u64 {
        self.reader.searcher().num_docs()
    }

    /// Every `file_id` the index still holds a document for.
    ///
    /// Not a public search: this is for the one caller that needs to compare
    /// the index against the native snapshot. `TopDocs` over `AllQuery` rather
    /// than a segment walk because the reader already knows how to materialise
    /// a document by address, and the ordering of equal scores does not matter
    /// when every hit is collected.
    pub fn all_file_ids(&self) -> Result<Vec<u64>> {
        self.reader.reload()?;
        let searcher = self.reader.searcher();
        let n = searcher.num_docs() as usize;
        if n == 0 {
            return Ok(Vec::new());
        }
        let top = searcher.search(&AllQuery, &TopDocs::with_limit(n).order_by_score())?;
        let mut out = Vec::with_capacity(top.len());
        for (_score, addr) in top {
            let doc: TantivyDocument = searcher.doc(addr)?;
            if let Some(id) = doc.get_first(self.fields.file_id).and_then(|v| v.as_u64()) {
                out.push(id);
            }
        }
        Ok(out)
    }

    /// Delete every document whose `file_id` the predicate rejects.
    ///
    /// Nothing else ever removes a document. A file deleted while `content` was
    /// not running therefore stays in the index forever, and those documents
    /// are not merely dead weight: they occupy slots in `limit` and are dropped
    /// afterwards by the caller, which is how a query for 50 results returned 9.
    ///
    /// The caller must be able to answer for *every* identity in the index — a
    /// pass over one subtree cannot, because it cannot tell a file that was
    /// deleted from one it simply was not asked about. Hence the predicate
    /// rather than a list of ids.
    pub fn retain(&mut self, keep: impl Fn(u64) -> bool) -> Result<usize> {
        let ids = self.all_file_ids()?;
        let mut removed = 0;
        for id in ids {
            if keep(id) {
                continue;
            }
            let fields = self.fields;
            self.writer_mut()?
                .delete_term(Term::from_field_u64(fields.file_id, id));
            self.state.remove(id);
            self.uncommitted += 1;
            removed += 1;
        }
        Ok(removed)
    }

    /// Delete-then-add, so re-indexing the same identity replaces its document
    /// instead of duplicating it.
    pub fn upsert(&mut self, d: &ContentDoc<'_>) -> Result<()> {
        let fields = self.fields;
        let writer = self.writer_mut()?;
        writer.delete_term(Term::from_field_u64(fields.file_id, d.file_id));
        let mut doc = TantivyDocument::default();
        doc.add_u64(fields.file_id, d.file_id);
        doc.add_text(fields.name, d.name);
        doc.add_text(fields.ext, d.ext);
        doc.add_text(fields.content, d.content);
        doc.add_i64(fields.modified_at, d.modified_at);
        doc.add_u64(fields.file_size, d.file_size);
        writer.add_document(doc)?;
        self.uncommitted += 1;
        Ok(())
    }

    pub fn remove(&mut self, file_id: u64) -> Result<()> {
        let fields = self.fields;
        let writer = self.writer_mut()?;
        writer.delete_term(Term::from_field_u64(fields.file_id, file_id));
        self.uncommitted += 1;
        Ok(())
    }

    /// Commit and make the new documents visible to `search`.
    ///
    /// `ReloadPolicy::Manual` + an explicit reload makes visibility
    /// deterministic: when this returns, the next search sees the documents.
    /// `OnCommitWithDelay` would make tests (and the UI) racy for no benefit —
    /// the only writer is this engine, so it knows exactly when to reload.
    ///
    /// Except that the only writer is *not* always this engine: the daemon reads
    /// an index that `fastfind content` writes in another process. That is why
    /// [`search_page`](Self::search_page) reloads before every query instead of
    /// trusting this one.
    pub fn commit(&mut self) -> Result<usize> {
        if self.uncommitted == 0 {
            return Ok(0);
        }
        self.writer_mut()?.commit()?;
        self.reader.reload()?;
        let n = self.uncommitted;
        self.uncommitted = 0;
        self.last_commit = Instant::now();
        self.state.save(&self.dir.join(STATE_FILE))?;
        Ok(n)
    }

    /// Commit if the batch is big enough or old enough. Returns whether it did.
    pub fn maybe_commit(&mut self) -> Result<bool> {
        if self.uncommitted == 0 {
            return Ok(false);
        }
        if self.uncommitted >= self.policy.max_docs
            || self.last_commit.elapsed() >= self.policy.max_interval
        {
            self.commit()?;
            return Ok(true);
        }
        Ok(false)
    }

    /// Search `name` + `content` with BM25.
    ///
    /// # Why the query is built by hand instead of with `QueryParser`
    ///
    /// Two reasons, both discovered by testing rather than by reading docs:
    ///
    /// 1. **Syntax.** This is called with raw text from a search box. `c++`,
    ///    `foo:bar` and `(2024)` must be searched literally, not rejected as a
    ///    parse error.
    /// 2. **Phrases.** `QueryParser` turns a literal that produces several
    ///    tokens into a *phrase* query. With bigram+unigram indexing, `长江`
    ///    produces 长(pos 0), 长江(1), 江(2) and the document stores 长(3),
    ///    京长(4), 江(5), 长江(6) — the phrase requires adjacency that bigram
    ///    interleaving deliberately breaks. The symptom was the worst possible
    ///    one: two-character Chinese queries silently returned nothing.
    ///
    /// So: tokenize with the same tokenizer, then AND the terms, OR-ing each
    /// term across the two fields. Name hits carry a 2x boost, because a user
    /// typing a word usually means the filename.
    pub fn search(&self, query: &str, limit: usize) -> Result<Vec<ContentHit>> {
        self.search_page(query, limit, 0)
    }

    /// `search` with an offset. Tantivy's collector supports the offset
    /// natively, so skipped documents are never materialised.
    pub fn search_page(&self, query: &str, limit: usize, offset: usize) -> Result<Vec<ContentHit>> {
        let Some(q) = self.build_query(query) else {
            return Ok(Vec::new());
        };
        // `ReloadPolicy::Manual` means this reader only sees what was committed
        // when *it* last reloaded. The daemon never commits — it has no writer —
        // so without this it would answer from the segment set it opened with,
        // forever: `fastfind content` could add a document and the running app
        // would keep saying there is no match until it was restarted. With it,
        // the next query sees the new segment. The cost when nothing changed is
        // a stat and a parse of a small `meta.json`.
        //
        // Before `build_query`, not after: building the query is pure, and the
        // reload has to have happened by the time the searcher is taken below.
        self.reader.reload()?;
        let searcher = self.reader.searcher();
        let collector = TopDocs::with_limit(limit.max(1))
            .and_offset(offset)
            .order_by_score();
        let top = searcher.search(&q, &collector)?;
        let mut out = Vec::with_capacity(top.len());
        let mut columns = std::collections::HashMap::new();
        for (score, addr) in top {
            let column = columns.entry(addr.segment_ord).or_insert_with(|| {
                searcher
                    .segment_reader(addr.segment_ord)
                    .fast_fields()
                    .u64("file_id")
                    .ok()
            });
            let id = if let Some(column) = column {
                column.first(addr.doc_id)
            } else {
                // Older index schemas may only store the identity.
                let doc: TantivyDocument = searcher.doc(addr)?;
                doc.get_first(self.fields.file_id)
                    .and_then(|value| value.as_u64())
            };
            if let Some(id) = id {
                out.push(ContentHit { file_id: id, score });
            }
        }
        Ok(out)
    }

    /// Tokenize the query with the index tokenizer and AND the terms.
    fn build_query(&self, query: &str) -> Option<Box<dyn Query>> {
        let toks = tokenizer::tokens(query);
        if toks.is_empty() {
            return None;
        }
        let mut seen = std::collections::HashSet::new();
        let mut clauses: Vec<(Occur, Box<dyn Query>)> = Vec::new();
        for t in toks {
            // The index analyzer applies `LowerCaser` after tokenizing; the
            // query must apply exactly the same normalization or `Everything`
            // and `everything` become different terms. (Caught on a real
            // corpus: README contained "Everything", the query returned 0.)
            let t = t.to_lowercase();
            if !seen.insert(t.clone()) {
                continue;
            }
            let name = BoostQuery::new(
                Box::new(TermQuery::new(
                    Term::from_field_text(self.fields.name, &t),
                    IndexRecordOption::WithFreqs,
                )),
                2.0,
            );
            let content = TermQuery::new(
                Term::from_field_text(self.fields.content, &t),
                IndexRecordOption::WithFreqs,
            );
            let either: Box<dyn Query> = Box::new(BooleanQuery::new(vec![
                (Occur::Should, Box::new(name)),
                (Occur::Should, Box::new(content)),
            ]));
            clauses.push((Occur::Must, either));
        }
        Some(Box::new(BooleanQuery::new(clauses)))
    }

    /// Extract and index one file, updating the state table.
    ///
    /// This is the whole pipeline for one document: gates → extract → hash →
    /// change check → upsert. It never commits; the caller batches.
    pub fn index_file(
        &mut self,
        file_id: u64,
        path: &Path,
        size: u64,
        mtime: i64,
    ) -> Result<IndexOutcome> {
        if !self.is_writable() {
            return Err(ContentError::ReadOnly);
        }
        let ext = extract::ext_of(path);
        let skipped = |s: &mut Self| {
            let mut rec = ContentIndexRecord::new(file_id, [0; 32], size, mtime);
            rec.status = IndexStatus::Skipped;
            s.state.put(rec);
            IndexOutcome::Skipped
        };

        if extract::should_attempt(path, size, &self.extract_cfg).is_err() {
            return Ok(skipped(self));
        }
        let e = match extract::extract_text(path, &self.extract_cfg) {
            Ok(e) => e,
            Err(ExtractError::NotText)
            | Err(ExtractError::TooLarge(_))
            | Err(ExtractError::Binary) => {
                return Ok(skipped(self));
            }
            Err(ExtractError::Io(_)) => {
                let mut rec = ContentIndexRecord::new(file_id, [0; 32], size, mtime);
                rec.status = IndexStatus::Failed;
                self.state.put(rec);
                return Ok(IndexOutcome::Failed);
            }
        };
        let hash = state::content_hash(e.text.as_bytes());
        if !self.state.needs_index(file_id, size, mtime, Some(hash)) {
            return Ok(IndexOutcome::Unchanged);
        }
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy())
            .unwrap_or_default();
        self.upsert(&ContentDoc {
            file_id,
            name: &name,
            ext: &ext,
            content: &e.text,
            modified_at: mtime,
            file_size: size,
        })?;
        let mut rec = ContentIndexRecord::new(file_id, hash, size, mtime);
        rec.status = IndexStatus::Indexed;
        self.state.put(rec);
        Ok(IndexOutcome::Indexed)
    }

    /// Forget a file: remove its document and its state record.
    pub fn forget(&mut self, file_id: u64) -> Result<()> {
        if !self.is_writable() {
            return Err(ContentError::ReadOnly);
        }
        if self.state.remove(file_id).is_some() {
            self.remove(file_id)?;
        }
        Ok(())
    }

    /// Persist the state table without forcing a Tantivy commit.
    pub fn save_state(&self) -> Result<()> {
        if !self.is_writable() {
            return Err(ContentError::ReadOnly);
        }
        self.state.save(&self.dir.join(STATE_FILE))?;
        Ok(())
    }
}

fn build_schema() -> Schema {
    let mut b = Schema::builder();
    b.add_u64_field(
        "file_id",
        NumericOptions::default()
            .set_indexed()
            .set_stored()
            .set_fast(),
    );
    b.add_text_field(
        "name",
        TextOptions::default().set_indexing_options(
            TextFieldIndexing::default()
                .set_tokenizer(TOKENIZER_NAME)
                .set_index_option(IndexRecordOption::WithFreqsAndPositions),
        ),
    );
    b.add_text_field(
        "extension",
        TextOptions::default()
            .set_indexing_options(
                TextFieldIndexing::default()
                    .set_tokenizer("raw")
                    .set_index_option(IndexRecordOption::Basic),
            )
            .set_fast("raw"),
    );
    b.add_text_field(
        "content",
        TextOptions::default().set_indexing_options(
            TextFieldIndexing::default()
                .set_tokenizer(TOKENIZER_NAME)
                .set_index_option(IndexRecordOption::WithFreqsAndPositions),
        ),
    );
    b.add_i64_field("modified_at", NumericOptions::default().set_fast());
    b.add_u64_field("file_size", NumericOptions::default().set_fast());
    b.build()
}

fn resolve_fields(schema: &Schema) -> Fields {
    Fields {
        file_id: schema.get_field("file_id").unwrap(),
        name: schema.get_field("name").unwrap(),
        ext: schema.get_field("extension").unwrap(),
        content: schema.get_field("content").unwrap(),
        modified_at: schema.get_field("modified_at").unwrap(),
        file_size: schema.get_field("file_size").unwrap(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmpdir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("ff-content-{}-{}", std::process::id(), tag));
        let _ = std::fs::remove_dir_all(&d);
        d
    }

    fn doc<'a>(id: u64, name: &'a str, content: &'a str) -> ContentDoc<'a> {
        ContentDoc {
            file_id: id,
            name,
            ext: "txt",
            content,
            modified_at: 0,
            file_size: content.len() as u64,
        }
    }

    #[test]
    fn chinese_english_and_filename_are_all_searchable() {
        let dir = tmpdir("search");
        let mut e = ContentEngine::open(&dir, 1, 16 << 20).unwrap();
        e.upsert(&doc(1, "桥.txt", "南京长江大桥是一座铁路公路两用桥"))
            .unwrap();
        e.upsert(&doc(2, "notes.md", "the bridge over the river thames"))
            .unwrap();
        e.upsert(&doc(3, "unrelated.txt", "完全无关的内容"))
            .unwrap();
        e.commit().unwrap();

        // Chinese bigram: matches only the first document.
        let hits = e.search("长江", 10).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].file_id, 1);

        // English word.
        let hits = e.search("bridge", 10).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].file_id, 2);

        // Filename, even though the body says nothing about it.
        let hits = e.search("notes", 10).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].file_id, 2);

        // A word that is not there.
        assert!(e.search("量子力学", 10).unwrap().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_reindex_replaces_instead_of_duplicating() {
        let dir = tmpdir("replace");
        let mut e = ContentEngine::open(&dir, 1, 16 << 20).unwrap();
        e.upsert(&doc(1, "a.txt", "alpha beta")).unwrap();
        e.commit().unwrap();
        assert_eq!(e.doc_count(), 1);

        e.upsert(&doc(1, "a.txt", "gamma delta")).unwrap();
        e.commit().unwrap();
        assert_eq!(e.doc_count(), 1, "delete+add must not duplicate");
        assert!(e.search("alpha", 10).unwrap().is_empty());
        assert_eq!(e.search("gamma", 10).unwrap().len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn removal_is_visible_after_commit() {
        let dir = tmpdir("remove");
        let mut e = ContentEngine::open(&dir, 1, 16 << 20).unwrap();
        e.upsert(&doc(5, "a.txt", "ephemeral")).unwrap();
        e.commit().unwrap();
        assert_eq!(e.search("ephemeral", 10).unwrap().len(), 1);
        e.remove(5).unwrap();
        e.commit().unwrap();
        assert!(e.search("ephemeral", 10).unwrap().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_second_engine_on_another_volume_is_refused() {
        let dir = tmpdir("volume");
        drop(ContentEngine::open(&dir, 3, 16 << 20).unwrap());
        let err = ContentEngine::open(&dir, 4, 16 << 20).err();
        assert!(matches!(
            err,
            Some(ContentError::VolumeMismatch {
                found: 3,
                expected: 4
            })
        ));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_index_survives_a_reopen() {
        let dir = tmpdir("reopen");
        {
            let mut e = ContentEngine::open(&dir, 1, 16 << 20).unwrap();
            e.upsert(&doc(9, "persist.txt", "持久化")).unwrap();
            e.commit().unwrap();
        }
        let e = ContentEngine::open(&dir, 1, 16 << 20).unwrap();
        assert_eq!(e.search("持久化", 10).unwrap()[0].file_id, 9);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_pipeline_skips_binaries_and_unchanged_files() {
        let dir = tmpdir("pipeline");
        let files = dir.join("files");
        std::fs::create_dir_all(&files).unwrap();
        std::fs::write(files.join("a.txt"), "hello world").unwrap();
        std::fs::write(files.join("b.bin"), b"\x00\x01\x02").unwrap();

        let mut e = ContentEngine::open(dir.join("index"), 1, 16 << 20).unwrap();
        let a = files.join("a.txt");
        let st = std::fs::metadata(&a).unwrap();
        let mtime = 100;
        assert_eq!(
            e.index_file(1, &a, st.len(), mtime).unwrap(),
            IndexOutcome::Indexed
        );
        // Second pass, same size/mtime: no work.
        assert_eq!(
            e.index_file(1, &a, st.len(), mtime).unwrap(),
            IndexOutcome::Unchanged
        );
        // Binary extension: skipped, not failed.
        assert_eq!(
            e.index_file(2, &files.join("b.bin"), 3, mtime).unwrap(),
            IndexOutcome::Skipped
        );
        e.commit().unwrap();
        assert_eq!(e.search("hello", 10).unwrap()[0].file_id, 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn query_case_is_folded_like_the_index() {
        let dir = tmpdir("case");
        let mut e = ContentEngine::open(&dir, 1, 16 << 20).unwrap();
        e.upsert(&doc(1, "a.txt", "Everything is a file search tool"))
            .unwrap();
        e.commit().unwrap();
        assert_eq!(e.search("Everything", 10).unwrap().len(), 1);
        assert_eq!(e.search("EVERYTHING", 10).unwrap().len(), 1);
        assert_eq!(e.search("everything", 10).unwrap().len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn query_syntax_is_text_not_a_language() {
        // `c++` must not be a parse error, and `foo:bar` must not be read as a
        // field query. Both used to be true of the QueryParser path.
        let dir = tmpdir("escape");
        let mut e = ContentEngine::open(&dir, 1, 16 << 20).unwrap();
        e.upsert(&doc(1, "c.txt", "c++ templates and foo bar"))
            .unwrap();
        e.commit().unwrap();
        assert_eq!(e.search("c++", 10).unwrap().len(), 1);
        assert_eq!(e.search("foo:bar", 10).unwrap().len(), 1);
        assert_eq!(e.search("(2024)", 10).unwrap().len(), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The daemon only queries, and `fastfind content` only writes. Both used to
    /// open with a writer, and Tantivy's writer is an exclusive lock on the
    /// directory — so `content` failed with `LockBusy` whenever the app was
    /// running, which with login startup is always.
    #[test]
    fn a_reader_can_open_while_a_writer_holds_the_directory() {
        let dir = tmpdir("readonly");
        let mut writer = ContentEngine::open(&dir, 1, 16 << 20).unwrap();
        writer.upsert(&doc(1, "a.txt", "alpha")).unwrap();
        let mut rec = ContentIndexRecord::new(1, [7; 32], 12, 123);
        rec.status = IndexStatus::Indexed;
        writer.state.put(rec);
        writer.commit().unwrap();

        let reader = ContentEngine::open_read_only(&dir, 1).expect("no writer, no lock");

        // And the reader must not be able to write, rather than silently
        // accepting a document nobody will ever see.
        let mut reader = reader;
        assert!(
            reader.state().is_empty(),
            "queries must not retain the writer's state"
        );
        assert!(matches!(reader.save_state(), Err(ContentError::ReadOnly)));
        assert!(matches!(reader.forget(1), Err(ContentError::ReadOnly)));
        assert!(matches!(
            reader.index_file(1, &dir.join("a.txt"), 12, 123),
            Err(ContentError::ReadOnly)
        ));
        assert_eq!(
            StateTable::load(&dir.join(STATE_FILE)).unwrap().get(1),
            Some(&rec)
        );
        assert!(matches!(
            reader.upsert(&doc(2, "b.txt", "beta")),
            Err(ContentError::ReadOnly)
        ));
        assert!(matches!(reader.commit(), Ok(0)), "nothing was pending");
        assert_eq!(reader.search("alpha", 10).unwrap().len(), 1);
    }

    /// E3: a reader that is already open has to see a document another engine
    /// committed afterwards. `ReloadPolicy::Manual` means the reader's view is
    /// frozen at its last `reload`, and the daemon never commits — so without a
    /// reload before each query the app would keep answering from the segments
    /// it opened with, forever.
    #[test]
    fn a_reader_sees_a_document_committed_after_it_opened() {
        let dir = tmpdir("reload");
        let mut writer = ContentEngine::open(&dir, 1, 16 << 20).unwrap();
        writer.upsert(&doc(1, "a.txt", "alpha")).unwrap();
        writer.commit().unwrap();

        let reader = ContentEngine::open_read_only(&dir, 1).unwrap();
        assert_eq!(reader.search("zeppelin", 10).unwrap().len(), 0);

        writer.upsert(&doc(2, "b.txt", "a zeppelin")).unwrap();
        writer.commit().unwrap();

        assert_eq!(
            reader.search("zeppelin", 10).unwrap().len(),
            1,
            "the reader never saw the commit"
        );
    }

    /// A read-only open must not create anything: pointing it at a directory
    /// with no index is an error, not a reason to make one.
    #[test]
    fn a_read_only_open_does_not_create_an_index() {
        let dir = tmpdir("noindex");
        assert!(matches!(
            ContentEngine::open_read_only(&dir, 1),
            Err(ContentError::NoIndex(_))
        ));
        assert!(!dir.join(INDEX_DIR).exists(), "it created the index anyway");
    }

    /// Nothing else deletes a document. A file removed while `content` was not
    /// running leaves its document behind, and it stays until something
    /// compares the index against the tree — which is `retain`.
    #[test]
    fn retain_removes_only_what_the_caller_rejects() {
        let dir = tmpdir("retain");
        let mut e = ContentEngine::open(&dir, 1, 16 << 20).unwrap();
        for id in 1..=5u64 {
            e.upsert(&doc(id, "n.txt", "lighthouse")).unwrap();
        }
        e.commit().unwrap();
        assert_eq!(e.doc_count(), 5);

        let mut ids = e.all_file_ids().unwrap();
        ids.sort_unstable();
        assert_eq!(ids, vec![1, 2, 3, 4, 5], "every identity, sorted");

        // 1, 2 and 5 are gone from the tree; 3 and 4 remain.
        let removed = e.retain(|id| id == 3 || id == 4).unwrap();
        assert_eq!(removed, 3);
        e.commit().unwrap();
        assert_eq!(e.doc_count(), 2);
        assert_eq!(e.search("lighthouse", 10).unwrap().len(), 2);
        assert_eq!(e.all_file_ids().unwrap().len(), 2, "and not just hidden");
        // The state table follows, or the next pass would skip re-extraction.
        assert!(e.state().get(1).is_none());

        // A predicate that keeps everything is a no-op, not a rebuild.
        assert_eq!(e.retain(|_| true).unwrap(), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn retain_needs_a_writer() {
        let dir = tmpdir("retain-ro");
        let mut w = ContentEngine::open(&dir, 1, 16 << 20).unwrap();
        w.upsert(&doc(1, "a.txt", "alpha")).unwrap();
        w.commit().unwrap();
        drop(w);

        let mut r = ContentEngine::open_read_only(&dir, 1).unwrap();
        assert!(matches!(r.retain(|_| false), Err(ContentError::ReadOnly)));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
