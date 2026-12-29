//! End-to-end behaviour of the unified search API.

use std::fs;
use std::path::PathBuf;

use fastfind_app::{Engine, MatchedField, SearchFilter, SearchMode, SearchRequest};
use fastfind_content::{ContentDoc, ContentEngine};
use fastfind_core::model::{now_unix, ATTR_DIRECTORY};
use fastfind_core::{IndexBuilder, Snapshot};

const DIR: u32 = ATTR_DIRECTORY;
const VOLUME: u32 = 1;

fn fixture() -> Snapshot {
    let now = now_unix();
    let mut b = IndexBuilder::new(32, VOLUME, b'/');
    b.upsert(1, 1, "/", 0, now, now, DIR);
    b.upsert(2, 1, "docs", 0, now, now, DIR);
    b.upsert(3, 2, "report.md", 120, now, now, 0);
    b.upsert(4, 2, "bridge.txt", 80, now, now, 0);
    b.upsert(5, 2, "other.rs", 40, now, now, 0);
    b.upsert(6, 2, "annual-report.pdf", 500, now, now, 0);
    b.finish()
}

#[test]
fn native_paths_regex_and_everything_filters_share_the_filename_engine() {
    let mut b = IndexBuilder::new(5, 1, b'\\');
    b.upsert(1, 1, r"C:\", 0, 0, 0, DIR);
    b.upsert(2, 1, "My Work", 0, 0, 0, DIR);
    b.upsert(3, 2, "Report-12.PDF", 1024, 1700000000, 0, 0);
    b.upsert(4, 2, "reports.docx", 2048, 1700000000, 0, 0);
    let engine = Engine::new(b.finish());
    for (q, n) in [
        (r#""C:\My Work\" ext:pdf;docx"#, 2),
        (r"C:/ file:", 2),
        (r"\\?\C:\ file:Report", 2),
        ("folder:work", 1),
        ("case:Report", 1),
        ("wholeword:report", 1),
        (r"regex:^(report|invoice)-\d+\.pdf$", 1),
        ("regex:[", 0),
        ("file: size:1KB..2KB", 2),
        ("dm:2023-11-13..2023-11-16", 2),
        ("dm:2024-02-30", 0),
    ] {
        let reply = engine.search(&SearchRequest::new(q));
        assert_eq!(reply.results.len(), n, "{q}");
    }
    let engine = Engine::new(fixture());
    assert_eq!(
        engine
            .search(&SearchRequest::new("/docs/ ext:rs;txt"))
            .results
            .len(),
        2
    );
}

#[test]
fn sorting_precedes_limit_and_paging() {
    let engine = Engine::new(fixture());
    for (order, expected) in [
        ("name", "annual-report.pdf"),
        ("name:desc", "report.md"),
        ("size", "other.rs"),
        ("size:desc", "annual-report.pdf"),
        ("ext", "report.md"),
        ("path", "annual-report.pdf"),
    ] {
        let mut r = SearchRequest::new("file:").limit(1);
        r.sort = fastfind_app::Sort::parse(order);
        assert_eq!(engine.search(&r).results[0].name, expected, "{order}");
        let page = engine.search(&r.offset(1));
        assert_ne!(page.results[0].name, expected);
    }
}

fn tmpdir(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("ff-app-{}-{}", std::process::id(), tag));
    let _ = fs::remove_dir_all(&d);
    fs::create_dir_all(&d).unwrap();
    d
}

fn content_engine(dir: &PathBuf) -> ContentEngine {
    let mut e = ContentEngine::open(dir, VOLUME, 16 << 20).unwrap();
    e.upsert(&ContentDoc {
        file_id: 3,
        name: "report.md",
        ext: "md",
        content: "report 南京长江大桥",
        modified_at: 0,
        file_size: 20,
    })
    .unwrap();
    e.upsert(&ContentDoc {
        file_id: 4,
        name: "bridge.txt",
        ext: "txt",
        content: "the bridge over the river",
        modified_at: 0,
        file_size: 27,
    })
    .unwrap();
    e.upsert(&ContentDoc {
        file_id: 5,
        name: "other.rs",
        ext: "rs",
        content: "fn main() {}",
        modified_at: 0,
        file_size: 12,
    })
    .unwrap();
    e.commit().unwrap();
    e
}

#[test]
fn filename_mode_works_with_no_content_index() {
    let engine = Engine::new(fixture());
    let resp = engine.search(&SearchRequest::new("bridge"));
    assert_eq!(resp.results.len(), 1);
    assert_eq!(resp.results[0].name, "bridge.txt");
    assert_eq!(resp.results[0].matched, vec![MatchedField::Name]);
    assert!(resp.warnings.is_empty());
}

#[test]
fn structured_filters_compile_into_the_query() {
    let engine = Engine::new(fixture());
    let req = SearchRequest::new("").filter(SearchFilter::Ext(vec!["md".into()]));
    let resp = engine.search(&req);
    assert_eq!(resp.results.len(), 1);
    assert_eq!(resp.results[0].name, "report.md");

    // Filters AND with the free-text query rather than replacing it.
    let req = SearchRequest::new("report").filter(SearchFilter::Ext(vec!["pdf".into()]));
    let resp = engine.search(&req);
    assert_eq!(resp.results.len(), 1);
    assert_eq!(resp.results[0].name, "annual-report.pdf");

    // A filter that excludes everything.
    let req = SearchRequest::new("report").filter(SearchFilter::IsDir);
    assert!(engine.search(&req).results.is_empty());
}

#[test]
fn filter_parsing_accepts_the_cli_form() {
    let now = now_unix();
    assert_eq!(
        SearchFilter::parse("ext:rs,.py", now),
        Some(SearchFilter::Ext(vec!["rs".into(), "py".into()]))
    );
    assert_eq!(
        SearchFilter::parse("size:>1mb", now),
        Some(SearchFilter::Size(fastfind_core::CmpOp::Gt, 1024 * 1024))
    );
    assert!(matches!(
        SearchFilter::parse("modified:<7d", now),
        Some(SearchFilter::Modified(_))
    ));
    assert_eq!(
        SearchFilter::parse("type:image", now),
        Some(SearchFilter::Type(fastfind_core::FileType::Image))
    );
    assert_eq!(
        SearchFilter::parse("size:1kb..2kb", now),
        Some(SearchFilter::SizeRange(1024, 2048))
    );
    assert_eq!(
        SearchFilter::parse("dm:today", now),
        SearchFilter::parse("modified:today", now)
    );
    assert_eq!(SearchFilter::parse("nonsense", now), None);
}

#[test]
fn fulltext_resolves_identity_to_a_path() {
    let dir = tmpdir("fulltext");
    let engine = Engine::with_content(fixture(), content_engine(&dir.join("index")));
    let resp = engine.search(&SearchRequest::new("长江").mode(SearchMode::FullText));
    assert_eq!(resp.results.len(), 1);
    assert_eq!(resp.results[0].path, "/docs/report.md");
    assert_eq!(resp.results[0].file_id, 3, "identity, not node id");
    assert_eq!(resp.results[0].matched, vec![MatchedField::Content]);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn combined_mode_ranks_agreement_first() {
    let dir = tmpdir("combined");
    let engine = Engine::with_content(fixture(), content_engine(&dir.join("index")));
    let resp = engine.search(&SearchRequest::new("report").mode(SearchMode::Combined));
    // report.md matches both name and content; annual-report.pdf only the name.
    assert_eq!(resp.results.len(), 2);
    assert_eq!(resp.results[0].name, "report.md");
    assert_eq!(
        resp.results[0].matched,
        vec![MatchedField::Name, MatchedField::Content]
    );
    assert_eq!(resp.results[1].name, "annual-report.pdf");
    assert!(resp.results[0].score > resp.results[1].score);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn fulltext_without_an_index_explains_itself() {
    let engine = Engine::new(fixture());
    let resp = engine.search(&SearchRequest::new("bridge").mode(SearchMode::FullText));
    assert!(resp.results.is_empty());
    assert_eq!(resp.warnings.len(), 1);
    assert!(resp.warnings[0].contains("no content index"));

    // Combined degrades to filename search and says so.
    let resp = engine.search(&SearchRequest::new("bridge").mode(SearchMode::Combined));
    assert_eq!(resp.results.len(), 1);
    assert_eq!(resp.warnings.len(), 1);
}

#[test]
fn a_content_hit_without_a_native_row_is_dropped() {
    let dir = tmpdir("ghost");
    let mut content = content_engine(&dir.join("index"));
    content
        .upsert(&ContentDoc {
            file_id: 999, // never existed in the native index
            name: "ghost.txt",
            ext: "txt",
            content: "长江 ghost",
            modified_at: 0,
            file_size: 10,
        })
        .unwrap();
    content.commit().unwrap();
    let engine = Engine::with_content(fixture(), content);
    let resp = engine.search(&SearchRequest::new("长江").mode(SearchMode::FullText));
    assert_eq!(resp.results.len(), 1, "only the live file is returned");
    assert_eq!(resp.results[0].name, "report.md");
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn offset_pages_without_repeating_or_skipping() {
    let engine = Engine::new(fixture());
    let all = engine
        .search(
            &SearchRequest::new("e")
                .limit(100)
                .mode(SearchMode::Filename),
        )
        .results;
    assert!(all.len() >= 3, "{all:?}");
    for limit in [1usize, 2] {
        for page in 0..2 {
            let got = engine
                .search(
                    &SearchRequest::new("e")
                        .limit(limit)
                        .offset(page * limit)
                        .mode(SearchMode::Filename),
                )
                .results;
            let want: Vec<&str> = all
                .iter()
                .skip(page * limit)
                .take(limit)
                .map(|r| r.name.as_str())
                .collect();
            let got: Vec<&str> = got.iter().map(|r| r.name.as_str()).collect();
            assert_eq!(got, want, "limit {limit} page {page}");
        }
    }
}

#[test]
fn a_snippet_is_generated_from_the_real_file() {
    let base = tmpdir("snippet");
    fs::write(
        base.join("notes.txt"),
        "前言 南京长江大桥是铁路公路两用桥 后记",
    )
    .unwrap();

    let root = base.to_string_lossy().to_string();
    let mut b = IndexBuilder::new(8, VOLUME, b'/');
    b.upsert(1, 1, &root, 0, 0, 0, DIR);
    b.upsert(2, 1, "notes.txt", 60, 0, 0, 0);
    let snap = b.finish();

    let mut content = ContentEngine::open(base.join("index"), VOLUME, 16 << 20).unwrap();
    content
        .upsert(&ContentDoc {
            file_id: 2,
            name: "notes.txt",
            ext: "txt",
            content: "前言 南京长江大桥是铁路公路两用桥 后记",
            modified_at: 0,
            file_size: 60,
        })
        .unwrap();
    content.commit().unwrap();

    let engine = Engine::with_content(snap, content);
    let resp = engine.search(&SearchRequest::new("长江").mode(SearchMode::Combined));
    let snippet = resp.results[0].snippet.as_deref().expect("a snippet");
    assert!(snippet.contains("长江"), "{snippet}");
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn filters_apply_to_content_hits_too() {
    // Regression: filters used to be compiled into the native query only, so a
    // content hit never met them — `--filter ext:md` still returned .txt rows.
    let dir = tmpdir("filter-content");
    let engine = Engine::with_content(fixture(), content_engine(&dir.join("index")));

    // "report" matches report.md by name and content, annual-report.pdf by name.
    let resp = engine.search(
        &SearchRequest::new("report")
            .mode(SearchMode::Combined)
            .filter(SearchFilter::Ext(vec!["md".into()])),
    );
    assert_eq!(resp.results.len(), 1);
    assert_eq!(resp.results[0].name, "report.md");

    // A content-only match must obey the filter as well.
    let resp = engine.search(
        &SearchRequest::new("river")
            .mode(SearchMode::Combined)
            .filter(SearchFilter::Ext(vec!["md".into()])),
    );
    assert!(resp.results.is_empty(), "{:?}", resp.results);

    // ...and the same query without the filter does find it.
    let resp = engine.search(&SearchRequest::new("river").mode(SearchMode::Combined));
    assert_eq!(resp.results.len(), 1);
    assert_eq!(resp.results[0].name, "bridge.txt");
    let _ = fs::remove_dir_all(&dir);
}

/// The content index can hold documents for files the native snapshot no longer
/// has. Nothing deletes them unless `content` runs a collection pass, and they
/// used to consume the caller's `limit` before being dropped: asking for three
/// results returned none, with no warning and nothing on screen to explain it.
#[test]
fn stale_documents_do_not_consume_the_limit() {
    let dir = tmpdir("stale");
    let mut content = ContentEngine::open(&dir, VOLUME, 16 << 20).unwrap();
    // Forty documents for files that do not exist. Short bodies, so BM25 ranks
    // them above the three real ones — which is what made the shortfall appear.
    for i in 0..40u64 {
        content
            .upsert(&ContentDoc {
                file_id: 1_000 + i,
                name: "gone.txt",
                ext: "txt",
                content: "lighthouse",
                modified_at: 0,
                file_size: 10,
            })
            .unwrap();
    }
    for (id, name) in [(3u64, "report.md"), (4, "bridge.txt"), (5, "other.rs")] {
        content
            .upsert(&ContentDoc {
                file_id: id,
                name,
                ext: "txt",
                content: "lighthouse, and then enough further words to make this \
                          document rank below the short ones that no longer exist",
                modified_at: 0,
                file_size: 120,
            })
            .unwrap();
    }
    content.commit().unwrap();

    let engine = Engine::with_content(fixture(), content);
    let resp = engine.search(
        &SearchRequest::new("lighthouse")
            .mode(SearchMode::FullText)
            .limit(3),
    );

    let names: Vec<&str> = resp.results.iter().map(|r| r.name.as_str()).collect();
    assert_eq!(names.len(), 3, "the page must be full: {names:?}");
    assert_eq!(
        names,
        vec!["report.md", "bridge.txt", "other.rs"],
        "and full of rows that exist"
    );
    let _ = fs::remove_dir_all(&dir);
}
