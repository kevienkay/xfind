//! Merge text and document indexes before pagination, using source ranks.
use std::collections::HashMap;
use std::path::Path;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use fastfind_content::documents::{self, Criteria, Format, Library};
use fastfind_core::{FileType, Pattern};

use crate::{
    config::Config, paths, MatchedField, SearchFilter, SearchMode, SearchRequest, SearchResponse,
    SearchResult, RRF_K,
};

pub fn library(db: &Path) -> Library {
    Library::new(db, Config::load(db).excludes(paths::home().as_deref()))
}

/// Apply the same saved filters before pagination in the CLI and desktop.
pub fn changes(
    library: &Library,
    rule: &documents::Rule,
    limit: usize,
) -> Result<documents::SearchPage, Box<dyn std::error::Error + Send + Sync>> {
    let filters = rule
        .criteria
        .filters
        .iter()
        .map(|filter| {
            SearchFilter::parse(filter, fastfind_core::model::now_unix())
                .ok_or_else(|| format!("Invalid saved filter {filter}"))
        })
        .collect::<std::result::Result<Vec<_>, _>>()?;
    library.changes_filtered(rule, limit, |path| matches_filters(path, &filters))
}

/// The response contains the prefix requested from the text engine. The caller
/// applies offset/limit after this function has merged both sources.
pub fn merge(db: &Path, request: &SearchRequest, response: &mut SearchResponse) {
    if request.mode == SearchMode::Filename {
        return;
    }
    let started = Instant::now();
    let library = library(db);
    if !library.exists() {
        return;
    }
    let want = request.offset.saturating_add(request.limit);
    let allows = |extension: &str| {
        request.filters.iter().all(|filter| match filter {
            SearchFilter::Ext(values) => values
                .iter()
                .any(|value| Pattern::for_ext(value).matches(extension.as_bytes())),
            SearchFilter::Type(kind) => *kind == FileType::Document,
            SearchFilter::IsDir => false,
            _ => true,
        })
    };
    let format = match (allows("pdf"), allows("docx")) {
        (false, false) => return,
        (true, false) => Some(Format::Pdf),
        (false, true) => Some(Format::Docx),
        (true, true) => None,
    };
    let criteria = Criteria {
        query: request.query.clone(),
        format,
        ..Criteria::default()
    };
    let docs = match library.search_filtered(&criteria, None, false, want, |path| {
        matches_filters(path, &request.filters)
    }) {
        Ok(page) => page,
        Err(error) => {
            response.warnings.push(format!("Document index: {error}"));
            return;
        }
    };
    response
        .warnings
        .retain(|warning| !warning.starts_with("no content index"));
    if docs.hits.is_empty() {
        response.took_ms += started.elapsed().as_secs_f64() * 1000.;
        return;
    }
    let mut merged: HashMap<String, SearchResult> = HashMap::new();
    for (rank, mut row) in response.results.drain(..).enumerate() {
        row.score = 1.0 / (RRF_K + rank as f32 + 1.0);
        merged.insert(row.path.clone(), row);
    }
    for (rank, hit) in docs.hits.into_iter().enumerate() {
        let path = hit.path.to_string_lossy().into_owned();
        let score = 1.0 / (RRF_K + rank as f32 + 1.0);
        if let Some(row) = merged.get_mut(&path) {
            row.score += score;
            continue;
        }
        let Ok(metadata) = hit.path.metadata() else {
            continue;
        };
        // Paths identify standalone document hits outside a native snapshot.
        let file_id = path.bytes().fold(0xcbf29ce484222325u64, |hash, byte| {
            (hash ^ byte as u64).wrapping_mul(0x100000001b3)
        });
        let snippet = if request.snippets {
            library
                .preview(&hit, &request.query)
                .ok()
                .flatten()
                .map(|preview| {
                    let location = if hit.format == fastfind_content::documents::Format::Pdf {
                        "Page"
                    } else {
                        "Paragraph"
                    };
                    format!("{location} {} · {}", preview.position, preview.excerpt)
                })
        } else {
            None
        };
        merged.insert(
            path.clone(),
            SearchResult {
                file_id,
                name: hit
                    .path
                    .file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .into_owned(),
                path,
                score,
                native_score: None,
                matched: vec![MatchedField::Content],
                snippet,
                size: Some(metadata.len()),
                modified_at: metadata.modified().ok().map(timestamp),
                is_dir: false,
                volume_missing: false,
            },
        );
    }
    let mut rows: Vec<_> = merged.into_values().collect();
    rows.sort_by(|a, b| {
        b.native_score
            .cmp(&a.native_score)
            .then_with(|| b.score.total_cmp(&a.score))
            .then_with(|| a.path.cmp(&b.path))
    });
    response.results = rows;
    response.unranked = false;
    response.took_ms += started.elapsed().as_secs_f64() * 1000.;
}

fn timestamp(time: SystemTime) -> i64 {
    match time.duration_since(UNIX_EPOCH) {
        Ok(duration) => duration.as_secs().min(i64::MAX as u64) as i64,
        Err(error) => -(error.duration().as_secs().min(i64::MAX as u64) as i64),
    }
}

pub fn matches_filters(path: &Path, filters: &[SearchFilter]) -> bool {
    if filters.is_empty() {
        return true;
    }
    let Ok(metadata) = path.metadata() else {
        return false;
    };
    let ext = path
        .extension()
        .and_then(|ext| ext.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let full_path = path.to_string_lossy();
    filters.iter().all(|filter| match filter {
        SearchFilter::Ext(extensions) => extensions
            .iter()
            .any(|ext_filter| Pattern::for_ext(ext_filter).matches(ext.as_bytes())),
        SearchFilter::Path(pattern) => {
            Pattern::for_path(pattern).matches_path(full_path.as_bytes())
        }
        SearchFilter::SizeRange(lo, hi) => (*lo..=*hi).contains(&metadata.len()),
        SearchFilter::Size(op, size) => op.test_u64(metadata.len(), *size),
        SearchFilter::Modified(spec) => metadata
            .modified()
            .ok()
            .is_some_and(|value| spec.test(timestamp(value), fastfind_core::model::now_unix())),
        SearchFilter::Created(spec) => metadata
            .created()
            .ok()
            .is_some_and(|value| spec.test(timestamp(value), fastfind_core::model::now_unix())),
        SearchFilter::Type(kind) => FileType::from_ext(&ext) == *kind,
        SearchFilter::IsDir => false,
        SearchFilter::IsFile => true,
        SearchFilter::IsHidden => {
            #[cfg(windows)]
            {
                use std::os::windows::fs::MetadataExt;
                metadata.file_attributes() & 2 != 0
            }
            #[cfg(not(windows))]
            {
                path.file_name()
                    .is_some_and(|name| name.as_encoded_bytes().starts_with(b"."))
            }
        }
    })
}
