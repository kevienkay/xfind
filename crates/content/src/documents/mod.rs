//! Opt-in document search. The document index and its settings live beside
//! the existing filename and plain-text indexes.

mod parse;
mod review;
pub use parse::extract;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, File, Metadata};
use std::io::{self, Read};
use std::ops::Bound;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rusqlite::{params, Connection};
use serde::{Deserialize, Serialize};
use tantivy::collector::TopDocs;
use tantivy::query::{BooleanQuery, Occur, Query, RangeQuery, TermQuery};
use tantivy::schema::{
    Field, IndexRecordOption, Schema, TantivyDocument, TextFieldIndexing, TextOptions, Value, FAST,
    INDEXED, STORED, STRING,
};
use tantivy::tokenizer::{LowerCaser, TextAnalyzer};
use tantivy::{DocAddress, Index, IndexReader, IndexWriter, ReloadPolicy, Searcher, Term};

use crate::tokenizer::{self, CjkBigramTokenizer, TOKENIZER_NAME};

const MAX_INPUT: u64 = 20 << 20;
const MAX_TEXT: usize = 2 << 20;
const MAX_REPLY: u64 = 16 << 20;
const MAX_QUERY: usize = 4096;
const INDEX_DIR: &str = "index";
const RECORD: &str = "record";
pub const REFRESH_INTERVAL: Duration = Duration::from_secs(30);

type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Format {
    Pdf,
    Docx,
}

impl Format {
    fn of(path: &Path) -> Option<Self> {
        match path.extension()?.to_str()?.to_ascii_lowercase().as_str() {
            "pdf" => Some(Self::Pdf),
            "docx" => Some(Self::Docx),
            _ => None,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Pdf => "PDF",
            Self::Docx => "DOCX",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Outcome {
    Indexed,
    Truncated,
    NoText,
    TooLarge,
    Protected,
    Invalid,
    Unreadable,
    TimedOut,
    Unsupported,
}

impl Outcome {
    pub fn searchable(self) -> bool {
        matches!(self, Self::Indexed | Self::Truncated)
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Indexed => "Indexed",
            Self::Truncated => "Truncated",
            Self::NoText => "No text layer",
            Self::TooLarge => "Size limit",
            Self::Protected => "Encrypted",
            Self::Invalid => "Invalid document",
            Self::Unreadable => "Unreadable",
            Self::TimedOut => "Parser timeout",
            Self::Unsupported => "Unsupported on this platform",
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Block {
    position: u32,
    text: String,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Parsed {
    pub outcome: Outcome,
    blocks: Vec<Block>,
}

impl Parsed {
    fn new(blocks: Vec<Block>, truncated: bool) -> Self {
        let outcome = if truncated {
            Outcome::Truncated
        } else if blocks.is_empty() {
            Outcome::NoText
        } else {
            Outcome::Indexed
        };
        Self { outcome, blocks }
    }

    fn skipped(outcome: Outcome) -> Self {
        Self {
            outcome,
            blocks: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Stamp {
    size: u64,
    modified: Option<(bool, u64, u32)>,
    created: Option<(bool, u64, u32)>,
    #[cfg(unix)]
    inode: u64,
    #[cfg(unix)]
    device: u64,
    #[cfg(unix)]
    changed: (i64, i64),
}

impl Stamp {
    fn new(md: &Metadata) -> Self {
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;
        Self {
            size: md.len(),
            modified: md.modified().ok().map(signed_timestamp),
            created: md.created().ok().map(signed_timestamp),
            #[cfg(unix)]
            inode: md.ino(),
            #[cfg(unix)]
            device: md.dev(),
            #[cfg(unix)]
            changed: (md.ctime(), md.ctime_nsec()),
        }
    }
}

// Archives can contain dates earlier than 1970. Preserve both sides of
// the epoch, since serde's SystemTime representation only accepts later dates.
fn signed_timestamp(time: SystemTime) -> (bool, u64, u32) {
    match time.duration_since(UNIX_EPOCH) {
        Ok(duration) => (false, duration.as_secs(), duration.subsec_nanos()),
        Err(error) => (
            true,
            error.duration().as_secs(),
            error.duration().subsec_nanos(),
        ),
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Record {
    path: PathBuf,
    format: Format,
    stamp: Stamp,
    generation: u64,
    outcome: Outcome,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Criteria {
    #[serde(default)]
    pub filters: Vec<String>,
    pub query: String,
    pub folder: Option<PathBuf>,
    pub format: Option<Format>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rule {
    pub id: i64,
    pub criteria: Criteria,
    pub reviewed: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Hit {
    pub path: PathBuf,
    pub format: Format,
    pub generation: u64,
    pub new: bool,
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct SearchPage {
    pub hits: Vec<Hit>,
    pub generation: u64,
    pub more: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review_token: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Preview {
    pub position: u32,
    pub excerpt: String,
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Coverage {
    pub outcomes: BTreeMap<String, usize>,
    pub unavailable_folders: usize,
}

#[derive(Clone)]
pub struct Library {
    directory: PathBuf,
    excluded: Vec<PathBuf>,
}

impl Library {
    pub fn new(db: &Path, mut excluded: Vec<PathBuf>) -> Self {
        for path in &mut excluded {
            if let Ok(canonical) = path.canonicalize() {
                *path = canonical;
            }
        }
        let db = db.canonicalize().unwrap_or_else(|_| db.to_path_buf());
        excluded.push(db.clone());
        Self {
            directory: db.join("documents-v1"),
            excluded,
        }
    }

    pub fn exists(&self) -> bool {
        self.directory.join("settings.sqlite").is_file()
    }

    fn connection(&self) -> Result<Connection> {
        let mut builder = fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder.create(&self.directory)?;
        let connection = Connection::open(self.directory.join("settings.sqlite"))?;
        connection.busy_timeout(Duration::from_secs(2))?;
        connection.execute_batch(
            "PRAGMA foreign_keys = ON;
             CREATE TABLE IF NOT EXISTS folders (path TEXT PRIMARY KEY);
             CREATE TABLE IF NOT EXISTS settings (key TEXT PRIMARY KEY, value INTEGER NOT NULL);
             CREATE TABLE IF NOT EXISTS rules (
                 id INTEGER PRIMARY KEY, criteria TEXT NOT NULL UNIQUE, reviewed INTEGER NOT NULL
             );
             CREATE TABLE IF NOT EXISTS review_pages (
                 id INTEGER PRIMARY KEY AUTOINCREMENT,
                 rule_id INTEGER NOT NULL UNIQUE REFERENCES rules(id) ON DELETE CASCADE,
                 generation INTEGER NOT NULL, versions BLOB NOT NULL, more INTEGER NOT NULL,
                 require_token INTEGER NOT NULL
             );
             CREATE TABLE IF NOT EXISTS reviewed_versions (
                 rule_id INTEGER NOT NULL REFERENCES rules(id) ON DELETE CASCADE,
                 version BLOB NOT NULL, PRIMARY KEY (rule_id, version)
             ) WITHOUT ROWID;",
        )?;
        Ok(connection)
    }

    pub fn folders(&self) -> Result<Vec<PathBuf>> {
        if !self.exists() {
            return Ok(Vec::new());
        }
        let connection = self.connection()?;
        let mut statement = connection.prepare("SELECT path FROM folders ORDER BY path")?;
        let rows = statement.query_map([], |row| row.get::<_, String>(0).map(PathBuf::from))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn paused(&self) -> Result<bool> {
        if !self.exists() {
            return Ok(false);
        }
        Ok(self.connection()?.query_row(
            "SELECT EXISTS (SELECT 1 FROM settings WHERE key = 'paused')",
            [],
            |row| row.get(0),
        )?)
    }

    pub fn resume(&self) -> Result<()> {
        self.connection()?
            .execute("DELETE FROM settings WHERE key = 'paused'", [])?;
        Ok(())
    }

    pub fn add_folder(&self, path: &Path) -> Result<()> {
        let path = path.canonicalize()?;
        if path.parent().is_none() || !path.is_dir() || self.is_excluded(&path) {
            return Err("Choose a readable document folder outside excluded paths".into());
        }
        fs::read_dir(&path)?;
        let path = path
            .to_str()
            .ok_or("The folder name is not valid Unicode")?;
        self.connection()?
            .execute("INSERT OR IGNORE INTO folders VALUES (?1)", [path])?;
        Ok(())
    }

    pub fn remove_folder(&self, path: &Path) -> Result<()> {
        let path = path
            .to_str()
            .ok_or("The folder name is not valid Unicode")?;
        self.connection()?
            .execute("DELETE FROM folders WHERE path = ?1", [path])?;
        Ok(())
    }

    pub fn rules(&self) -> Result<Vec<Rule>> {
        if !self.exists() {
            return Ok(Vec::new());
        }
        let connection = self.connection()?;
        let mut statement =
            connection.prepare("SELECT id, criteria, reviewed FROM rules ORDER BY id")?;
        let mut rows = statement.query([])?;
        let mut rules = Vec::new();
        while let Some(row) = rows.next()? {
            rules.push(Rule {
                id: row.get(0)?,
                criteria: serde_json::from_str(&row.get::<_, String>(1)?)?,
                reviewed: row.get(2)?,
            });
        }
        Ok(rules)
    }

    pub fn save_rule(&self, mut criteria: Criteria) -> Result<()> {
        criteria.query = criteria.query.trim().to_owned();
        if query_tokens(&criteria.query)?.is_empty() {
            return Err("Enter a search term before saving".into());
        }
        self.connection()?.execute(
            "INSERT OR IGNORE INTO rules (criteria, reviewed) VALUES (?1, ?2)",
            params![serde_json::to_string(&criteria)?, self.generation()?],
        )?;
        Ok(())
    }

    pub fn delete_rule(&self, id: i64) -> Result<()> {
        self.connection()?
            .execute("DELETE FROM rules WHERE id = ?1", [id])?;
        Ok(())
    }

    pub fn generation(&self) -> Result<u64> {
        self.open_index()?
            .map_or(Ok(0), |index| Ok(index.load_metas()?.opstamp))
    }

    fn open_index(&self) -> Result<Option<Index>> {
        let path = self.directory.join(INDEX_DIR);
        if !path.join("meta.json").is_file() {
            return Ok(None);
        }
        let index = Index::open_in_dir(path)?;
        register_tokenizer(&index);
        Ok(Some(index))
    }

    fn is_excluded(&self, path: &Path) -> bool {
        self.excluded.iter().any(|dir| path.starts_with(dir))
    }

    fn accessible(&self, path: &Path, roots: &[PathBuf]) -> Option<Metadata> {
        if self.is_excluded(path) || !roots.iter().any(|root| path.starts_with(root)) {
            return None;
        }
        let md = path.symlink_metadata().ok()?;
        if !md.is_file() || path.canonicalize().ok()?.as_path() != path {
            return None;
        }
        Some(md)
    }

    pub fn search(
        &self,
        criteria: &Criteria,
        reviewed: Option<u64>,
        only_new: bool,
        limit: usize,
    ) -> Result<SearchPage> {
        self.search_filtered(criteria, reviewed, only_new, limit.clamp(1, 1_000), |_| {
            true
        })
    }

    pub fn search_filtered(
        &self,
        criteria: &Criteria,
        reviewed: Option<u64>,
        only_new: bool,
        limit: usize,
        accept: impl Fn(&Path) -> bool,
    ) -> Result<SearchPage> {
        self.search_records(criteria, reviewed, only_new, limit, |row| accept(&row.path))
    }

    fn search_records(
        &self,
        criteria: &Criteria,
        reviewed: Option<u64>,
        only_new: bool,
        limit: usize,
        accept: impl Fn(&Record) -> bool,
    ) -> Result<SearchPage> {
        let limit = limit.max(1);
        let Some(index) = self.open_index()? else {
            return Ok(SearchPage::default());
        };
        // Capture the review watermark before opening the reader. A
        // concurrent commit must never advance the mark past unseen results.
        let generation = index.load_metas()?.opstamp;
        let reader = open_reader(&index)?;
        let searcher = reader.searcher();
        let mut page = SearchPage {
            generation,
            ..SearchPage::default()
        };
        let roots = self.folders()?;
        let fields = Fields::get(&index)?;
        let terms = query_tokens(&criteria.query)?;
        if terms.is_empty() || roots.is_empty() {
            return Ok(page);
        }
        let mut clauses: Vec<(Occur, Box<dyn Query>)> = terms
            .into_iter()
            .map(|term| {
                (
                    Occur::Must,
                    Box::new(term_query(fields.body, &term)) as Box<dyn Query>,
                )
            })
            .collect();
        if let Some(format) = criteria.format {
            clauses.push((
                Occur::Must,
                Box::new(term_query(fields.format, format.label())),
            ));
        }
        if let Some(folder) = &criteria.folder {
            let folder = folder.to_str().ok_or("Invalid Unicode folder")?;
            clauses.push((Occur::Must, Box::new(term_query(fields.folder, folder))));
        }
        if only_new {
            let Some(reviewed) = reviewed else {
                return Ok(page);
            };
            clauses.push((
                Occur::Must,
                Box::new(RangeQuery::new(
                    Bound::Excluded(Term::from_field_u64(fields.generation, reviewed)),
                    // Do not include a commit racing the opening of the reader.
                    Bound::Included(Term::from_field_u64(fields.generation, generation)),
                )),
            ));
        }
        let query = BooleanQuery::new(clauses);
        let mut offset = 0;
        let batch = limit.max(128);
        let records = record_columns(&searcher)?;
        loop {
            let matches = searcher.search(
                &query,
                &TopDocs::with_limit(batch)
                    .and_offset(offset)
                    .order_by_score(),
            )?;
            let count = matches.len();
            for (_, address) in matches {
                let row = read_record(&records, address)?;
                let new = reviewed.is_some_and(|after| row.generation > after);
                if !accept(&row) || !self.current(&row, &roots) {
                    continue;
                }
                if page.hits.len() == limit {
                    page.more = true;
                    return Ok(page);
                }
                page.hits.push(Hit {
                    path: row.path,
                    format: row.format,
                    generation: row.generation,
                    new,
                });
            }
            if count < batch {
                return Ok(page);
            }
            offset += count;
        }
    }

    fn current(&self, row: &Record, roots: &[PathBuf]) -> bool {
        self.accessible(&row.path, roots)
            .is_some_and(|md| row.stamp == Stamp::new(&md))
            && File::open(&row.path).is_ok()
    }

    pub fn preview(&self, hit: &Hit, query: &str) -> Result<Option<Preview>> {
        self.preview_record(&hit.path, Some(hit.generation), query)
    }

    pub fn preview_path(&self, path: &Path, query: &str) -> Result<Option<Preview>> {
        self.preview_record(path, None, query)
    }

    // Resolve and read from one committed view. A saved page also requires
    // the exact file version displayed when the user selected the hit.
    fn preview_record(
        &self,
        path: &Path,
        generation: Option<u64>,
        query: &str,
    ) -> Result<Option<Preview>> {
        let Some(index) = self.open_index()? else {
            return Ok(None);
        };
        let roots = self.folders()?;
        let fields = Fields::get(&index)?;
        let reader = open_reader(&index)?;
        let searcher = reader.searcher();
        let path = path.to_str().ok_or("Invalid Unicode path")?;
        let hits = searcher.search(
            &term_query(fields.path, path),
            &TopDocs::with_limit(1).order_by_score(),
        )?;
        let Some((_, address)) = hits.first() else {
            return Ok(None);
        };
        let row = read_record(&record_columns(&searcher)?, *address)?;
        if generation.is_some_and(|expected| row.generation != expected)
            || !self.current(&row, &roots)
        {
            return Ok(None);
        }
        let document: TantivyDocument = searcher.doc(*address)?;
        let Some(bytes) = document
            .get_first(fields.blocks)
            .and_then(|value| value.as_bytes())
        else {
            return Ok(None);
        };
        let blocks: Vec<Block> = serde_json::from_slice(bytes)?;
        let terms = query_tokens(query)?;
        // Filename search asks for the beginning of a document. An empty
        // max_by_key tie would otherwise return its last page.
        let best = if terms.is_empty() {
            blocks.first()
        } else {
            blocks.iter().max_by_key(|block| {
                let lower = block.text.to_lowercase();
                terms
                    .iter()
                    .filter(|&term| lower.contains(term.as_str()))
                    .count()
            })
        };
        Ok(best.map(|block| {
            let needles: Vec<_> = terms.iter().map(String::as_str).collect();
            Preview {
                position: block.position,
                excerpt: crate::extract::snippet(&block.text, &needles, 320),
            }
        }))
    }

    pub fn coverage(&self) -> Result<Coverage> {
        let roots = self.folders()?;
        let mut coverage = Coverage {
            unavailable_folders: roots
                .iter()
                .filter(|root| self.is_excluded(root) || fs::read_dir(root).is_err())
                .count(),
            ..Coverage::default()
        };
        let Some(index) = self.open_index()? else {
            return Ok(coverage);
        };
        for record in all_records(&index)? {
            if self.is_excluded(&record.path)
                || !roots.iter().any(|root| record.path.starts_with(root))
            {
                continue;
            }
            *coverage
                .outcomes
                .entry(record.outcome.label().to_owned())
                .or_default() += 1;
        }
        Ok(coverage)
    }

    fn write_lock(&self) -> Result<File> {
        let _ = self.connection()?;
        let lock = File::options()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(self.directory.join("writer.lock"))?;
        lock.try_lock()
            .map_err(|error| format!("Document index is busy: {error}"))?;
        Ok(lock)
    }

    /// The next refresh rebuilds cached text from the selected folders. Rules
    /// keep their definitions and reset the watermark for the new index.
    pub fn clear_cache(&self) -> Result<()> {
        let _lock = self.write_lock()?;
        let mut connection = self.connection()?;
        let transaction = connection.transaction()?;
        transaction.execute("DELETE FROM review_pages", [])?;
        transaction.execute("DELETE FROM reviewed_versions", [])?;
        transaction.execute("UPDATE rules SET reviewed = 0", [])?;
        transaction.execute("INSERT OR REPLACE INTO settings VALUES ('paused', 1)", [])?;
        match fs::remove_dir_all(self.directory.join(INDEX_DIR)) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        transaction.commit()?;
        Ok(())
    }

    /// Reconcile selected directories with the last committed index. Only
    /// changed files are read and parsed. Unavailable directories never
    /// expose cached text through search or preview.
    pub fn refresh(
        &self,
        extractor: &Path,
        retry_failures: bool,
        cancel: &AtomicBool,
    ) -> Result<()> {
        let roots = self.folders()?;
        if roots.is_empty() && !self.exists() {
            return Ok(());
        }
        let _lock = self.write_lock()?;
        if self.paused()? {
            return Ok(());
        }
        let roots = self.folders()?;
        let index = match self.open_index()? {
            Some(index) => index,
            None if roots.is_empty() => return Ok(()),
            None => {
                let path = self.directory.join(INDEX_DIR);
                fs::create_dir_all(&path)?;
                let index = Index::create_in_dir(path, Fields::schema())?;
                register_tokenizer(&index);
                index
            }
        };
        let fields = Fields::get(&index)?;
        let mut generation = index.load_metas()?.opstamp + 1;
        let mut pending = 0;
        let mut previous: HashMap<_, _> = all_records(&index)?
            .into_iter()
            .map(|row| (row.path.clone(), row))
            .collect();
        let mut writer: Option<IndexWriter> = None;
        let mut seen = HashSet::new();
        let mut seen_directories = HashSet::new();
        let mut dirs = roots.clone();
        while let Some(directory) = dirs.pop() {
            if cancel.load(Ordering::Relaxed) {
                return Ok(());
            }
            if !seen_directories.insert(directory.clone())
                || self.is_excluded(&directory)
                || directory.canonicalize().ok().as_deref() != Some(&directory)
            {
                continue;
            }
            let Ok(entries) = fs::read_dir(&directory) else {
                continue;
            };
            for entry in entries.flatten() {
                if cancel.load(Ordering::Relaxed) {
                    return Ok(());
                }
                let path = entry.path();
                if self.is_excluded(&path) {
                    continue;
                }
                let Ok(kind) = entry.file_type() else {
                    continue;
                };
                if kind.is_dir() {
                    dirs.push(path);
                    continue;
                }
                let Some(format) = Format::of(&path) else {
                    continue;
                };
                if !kind.is_file() || path.to_str().is_none() || !seen.insert(path.clone()) {
                    continue;
                }
                let Some(md) = self.accessible(&path, &roots) else {
                    continue;
                };
                let stamp = Stamp::new(&md);
                let readable = File::open(&path).is_ok();
                if previous.remove(&path).is_some_and(|old| {
                    // Revisit PDFs skipped by the previous Windows/Linux reader.
                    let newly_supported =
                        format == Format::Pdf && old.outcome == Outcome::Unsupported;
                    old.stamp == stamp
                        && !newly_supported
                        && (old.outcome != Outcome::Unreadable) == readable
                        && !(retry_failures
                            && matches!(old.outcome, Outcome::TimedOut | Outcome::Invalid))
                }) {
                    continue;
                }
                let parsed = if !readable {
                    Parsed::skipped(Outcome::Unreadable)
                } else if stamp.size > MAX_INPUT {
                    Parsed::skipped(Outcome::TooLarge)
                } else {
                    run_parser(extractor, &path, cancel)
                };
                if cancel.load(Ordering::Relaxed) {
                    return Ok(());
                }
                let after = self.accessible(&path, &roots);
                if after.as_ref().map(Stamp::new).as_ref() != Some(&stamp) {
                    // An editor replaced it during extraction. Leave it for
                    // the next pass and invalidate any previously indexed text.
                    get_writer(&mut writer, &index)?
                        .delete_term(Term::from_field_text(fields.path, path.to_str().unwrap()));
                    continue;
                }
                let record = Record {
                    path,
                    format,
                    stamp,
                    generation,
                    outcome: parsed.outcome,
                };
                upsert(
                    get_writer(&mut writer, &index)?,
                    &fields,
                    &record,
                    parsed.blocks,
                )?;
                pending += 1;
                if pending == 32 {
                    generation = writer.as_mut().unwrap().commit()? + 1;
                    pending = 0;
                }
            }
        }
        for path in previous.keys() {
            if let Some(path) = path.to_str() {
                get_writer(&mut writer, &index)?
                    .delete_term(Term::from_field_text(fields.path, path));
            }
        }
        if let Some(mut writer) = writer {
            writer.commit()?;
        }
        Ok(())
    }
}

fn register_tokenizer(index: &Index) {
    index.tokenizers().register(
        TOKENIZER_NAME,
        TextAnalyzer::builder(CjkBigramTokenizer::default())
            .filter(LowerCaser)
            .build(),
    );
}

fn query_tokens(query: &str) -> Result<Vec<String>> {
    if query.len() > MAX_QUERY {
        return Err("Document query exceeds 4 KiB".into());
    }
    let mut terms: Vec<_> = tokenizer::tokens(query)
        .into_iter()
        .map(|word| word.to_lowercase())
        .collect();
    terms.sort_unstable();
    terms.dedup();
    if terms.len() > 128 {
        return Err("Use at most 128 unique search terms".into());
    }
    Ok(terms)
}

fn term_query(field: Field, text: &str) -> TermQuery {
    TermQuery::new(
        Term::from_field_text(field, text),
        IndexRecordOption::WithFreqs,
    )
}

struct Fields {
    path: Field,
    format: Field,
    folder: Field,
    generation: Field,
    record: Field,
    body: Field,
    blocks: Field,
}

impl Fields {
    fn schema() -> Schema {
        let mut builder = Schema::builder();
        builder.add_text_field("path", STRING);
        builder.add_text_field("format", STRING);
        builder.add_text_field("folder", STRING);
        builder.add_u64_field("generation", INDEXED | FAST);
        builder.add_text_field(RECORD, FAST);
        builder.add_text_field(
            "body",
            TextOptions::default().set_indexing_options(
                TextFieldIndexing::default()
                    .set_tokenizer(TOKENIZER_NAME)
                    .set_index_option(IndexRecordOption::WithFreqs),
            ),
        );
        builder.add_bytes_field("blocks", STORED);
        builder.build()
    }

    fn get(index: &Index) -> Result<Self> {
        let schema = index.schema();
        Ok(Self {
            path: schema.get_field("path")?,
            format: schema.get_field("format")?,
            folder: schema.get_field("folder")?,
            generation: schema.get_field("generation")?,
            record: schema.get_field(RECORD)?,
            body: schema.get_field("body")?,
            blocks: schema.get_field("blocks")?,
        })
    }
}

fn get_writer<'a>(
    writer: &'a mut Option<IndexWriter>,
    index: &Index,
) -> Result<&'a mut IndexWriter> {
    if writer.is_none() {
        *writer = Some(index.writer_with_num_threads(1, 20 << 20)?);
    }
    Ok(writer.as_mut().unwrap())
}

fn upsert(writer: &IndexWriter, fields: &Fields, row: &Record, blocks: Vec<Block>) -> Result<()> {
    let path = row.path.to_str().ok_or("Invalid Unicode path")?;
    let mut doc = TantivyDocument::new();
    doc.add_text(fields.path, path);
    doc.add_text(fields.format, row.format.label());
    for folder in row.path.ancestors().skip(1).filter_map(Path::to_str) {
        doc.add_text(fields.folder, folder);
    }
    doc.add_u64(fields.generation, row.generation);
    doc.add_text(fields.record, serde_json::to_string(row)?);
    for block in &blocks {
        doc.add_text(fields.body, &block.text);
    }
    doc.add_bytes(fields.blocks, &serde_json::to_vec(&blocks)?);
    writer.delete_term(Term::from_field_text(fields.path, path));
    writer.add_document(doc)?;
    Ok(())
}

fn record_columns(searcher: &Searcher) -> Result<Vec<Option<tantivy::columnar::StrColumn>>> {
    Ok(searcher
        .segment_readers()
        .iter()
        .map(|segment| segment.fast_fields().str(RECORD))
        .collect::<tantivy::Result<_>>()?)
}

fn read_record(
    columns: &[Option<tantivy::columnar::StrColumn>],
    address: DocAddress,
) -> Result<Record> {
    let column = columns[address.segment_ord as usize]
        .as_ref()
        .ok_or("Missing document metadata")?;
    let ordinal = column
        .term_ords(address.doc_id)
        .next()
        .ok_or("Missing document record")?;
    let mut json = String::new();
    column.ord_to_str(ordinal, &mut json)?;
    Ok(serde_json::from_str(&json)?)
}

fn open_reader(index: &Index) -> Result<IndexReader> {
    // Requests only need a single committed view. Avoid registering an
    // on-commit watcher for each keystroke or preview.
    Ok(index
        .reader_builder()
        .reload_policy(ReloadPolicy::Manual)
        .try_into()?)
}

fn all_records(index: &Index) -> Result<Vec<Record>> {
    let reader = open_reader(index)?;
    let searcher = reader.searcher();
    let columns = record_columns(&searcher)?;
    let mut records = Vec::new();
    for (ord, segment) in searcher.segment_readers().iter().enumerate() {
        for id in segment.doc_ids_alive() {
            records.push(read_record(&columns, DocAddress::new(ord as u32, id))?);
        }
    }
    Ok(records)
}

fn run_parser(executable: &Path, path: &Path, cancel: &AtomicBool) -> Parsed {
    let mut command = Command::new(executable);
    command
        .arg("document-extract")
        .arg(path)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x08000000 | 0x00004000); // No console, below normal priority.
    }
    let Ok(mut child) = command.spawn() else {
        return Parsed::skipped(Outcome::Invalid);
    };
    let stdout = child.stdout.take().unwrap();
    // EOF normally arrives in a few milliseconds. Wake the supervisor on
    // completion instead of paying a full polling interval per document.
    let (done, wake) = std::sync::mpsc::sync_channel(1);
    let output = std::thread::spawn(move || {
        let mut bytes = Vec::new();
        let result = stdout.take(MAX_REPLY + 1).read_to_end(&mut bytes);
        let _ = done.send(());
        result?;
        Ok::<_, io::Error>(bytes)
    });
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                return output
                    .join()
                    .ok()
                    .and_then(std::result::Result::ok)
                    .filter(|bytes| status.success() && bytes.len() as u64 <= MAX_REPLY)
                    .and_then(|bytes| serde_json::from_slice(&bytes).ok())
                    .unwrap_or_else(|| Parsed::skipped(Outcome::Invalid));
            }
            Ok(None) if !cancel.load(Ordering::Relaxed) && Instant::now() < deadline => {
                // A child can close stdout before exiting. Keep checking the
                // deadline and cancellation even after the reader is gone.
                if let Err(std::sync::mpsc::RecvTimeoutError::Disconnected) =
                    wake.recv_timeout(Duration::from_millis(10))
                {
                    std::thread::sleep(Duration::from_millis(1));
                }
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = output.join();
                return Parsed::skipped(Outcome::TimedOut);
            }
        }
    }
}
