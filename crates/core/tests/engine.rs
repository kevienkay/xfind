//! End-to-end behaviour of the search core: build → query → persist → reload.

use fastfind_core::eval::search_page;
use fastfind_core::model::{now_unix, ATTR_DIRECTORY, SIZE_UNKNOWN, TIME_UNKNOWN};
use fastfind_core::{search, snapshot, IndexBuilder, Query, Snapshot};

const DIR: u32 = ATTR_DIRECTORY;

#[test]
fn one_byte_results_count_current_names_once_before_and_after_reload() {
    use fastfind_core::{live::apply_changes, Change};
    let mut b = IndexBuilder::new(8, 1, b'/');
    b.upsert(1, 1, "/", 0, 0, 0, DIR);
    b.upsert(2, 1, "alpha", 1, 0, 0, 0);
    b.upsert(3, 1, "zzz", 1, 0, 0, 0);
    b.upsert(4, 1, "beta", 1, 0, 0, 0);
    let mut snap = b.finish();
    let changes: Vec<_> = [(2, "zzz"), (3, "beta"), (44, "beta")]
        .into_iter()
        .map(|(frn, name)| Change::Upsert {
            frn,
            parent_frn: 1,
            name: name.into(),
            size: 1,
            mtime: 0,
            ctime: 0,
            attrs: 0,
        })
        .collect();
    apply_changes(&mut snap, &changes);
    let check = |snap: &Snapshot| {
        let (hits, stats) = search(snap, &Query::parse("a", 0), 20);
        assert!(stats.unranked);
        assert_eq!(stats.candidates, 3);
        let mut frns: Vec<_> = hits
            .iter()
            .map(|h| snap.table.frn[h.node as usize])
            .collect();
        frns.sort_unstable();
        assert_eq!(frns, [3, 4, 44]);
    };
    check(&snap);
    // Simulate an older v8 writer, which only knew deleted/root bits. The
    // loader must derive delta membership instead of relying on serialized bit 2.
    for flags in &mut snap.table.flags {
        *flags &= fastfind_core::FLAG_DELETED | fastfind_core::FLAG_ROOT;
    }
    let mut bytes = Vec::new();
    snapshot::write_snapshot(&snap, &mut bytes).unwrap();
    // The membership flag is derived from delta even on older v8 writers.
    let loaded = snapshot::read_snapshot(&bytes).unwrap();
    check(&loaded);
    check(&IndexBuilder::from_snapshot(&loaded).finish());
    snap.rebuild_index();
    check(&snap);
}

#[test]
fn compact_sizes_match_scalar_predicates_including_large_files_and_unknown() {
    use fastfind_core::{eval_node, ATTR_HIDDEN};
    let mut b = IndexBuilder::new(16, 1, b'/');
    b.upsert(1, 1, "/", SIZE_UNKNOWN, 0, 0, DIR);
    for (i, size) in [
        0,
        1,
        u32::MAX as u64 - 2,
        u32::MAX as u64 - 1,
        u32::MAX as u64,
        1u64 << 40,
        u64::MAX - 1,
        SIZE_UNKNOWN,
    ]
    .into_iter()
    .enumerate()
    {
        b.upsert(
            i as u64 + 2,
            1,
            &format!("f{i}"),
            size,
            0,
            0,
            if i % 2 == 0 { ATTR_HIDDEN } else { 0 },
        );
    }
    let snap = b.finish();
    for op in ["<", "<=", ">", ">=", "="] {
        for bound in [0, 1, u32::MAX as u64 - 1, 1u64 << 40] {
            for shape in [
                format!("size:{op}{bound}"),
                format!("is:hidden size:{op}{bound}"),
                format!("size:{op}{bound} is:hidden"),
                format!("size:{op}{bound} | is:hidden"),
            ] {
                let q = Query::parse(&shape, 0);
                let mut expected: Vec<_> = (0..snap.table.len() as u32)
                    .filter(|&n| eval_node(&snap, &q.expr, n, q.now))
                    .collect();
                let mut actual: Vec<_> = search(&snap, &q, 100)
                    .0
                    .into_iter()
                    .map(|h| h.node)
                    .collect();
                expected.sort_unstable();
                actual.sort_unstable();
                assert_eq!(actual, expected, "{shape}");
            }
        }
    }
}

fn tree() -> Snapshot {
    let mut b = IndexBuilder::new(64, 7, b'/');
    let now = now_unix();
    // frn, parent_frn, name, size, mtime
    b.upsert(1, 1, "/", 0, now, now, DIR);
    b.upsert(2, 1, "Users", 0, now, now, DIR);
    b.upsert(3, 2, "Kevin", 0, now, now, DIR);
    b.upsert(4, 3, "Documents", 0, now, now, DIR);
    b.upsert(5, 4, "test.txt", 120, now - 100, now, 0);
    b.upsert(6, 4, "notes.md", 4_000, now - 90 * 86_400, now, 0);
    b.upsert(7, 3, "Downloads", 0, now, now, DIR);
    b.upsert(8, 7, "chrome_setup.exe", 90_000_000, now - 3600, now, 0);
    b.upsert(
        9,
        7,
        "video.mp4",
        2 * 1024 * 1024 * 1024,
        now - 86_400,
        now,
        0,
    );
    b.upsert(10, 2, "Program Files", 0, now, now, DIR);
    b.upsert(11, 10, "Chrome", 0, now, now, DIR);
    b.upsert(12, 11, "chrome.exe", 18_000, now - 7200, now, 0);
    b.finish()
}

fn names(snap: &Snapshot, q: &str) -> Vec<String> {
    let query = Query::parse(q, now_unix());
    let (hits, _) = search(snap, &query, 50);
    hits.iter()
        .map(|h| snap.path_of(h.node))
        .collect::<Vec<_>>()
}

#[test]
fn paths_are_reconstructed_from_parent_links() {
    let snap = tree();
    assert!(names(&snap, "name:=test.txt")[0].ends_with("/Users/Kevin/Documents/test.txt"));
    assert_eq!(
        names(&snap, "name:=chrome.exe")[0],
        "/Users/Program Files/Chrome/chrome.exe"
    );
}

#[test]
fn substring_prefix_and_exact() {
    let snap = tree();
    // Substring: two files plus the directory literally named "Chrome".
    assert_eq!(names(&snap, "chrome").len(), 3);
    // Prefix matches names that start with it (case-insensitively).
    assert_eq!(names(&snap, "chrome*").len(), 3);
    // A prefix that only one entry satisfies.
    assert_eq!(names(&snap, "chrome_*").len(), 1);
    assert_eq!(names(&snap, "name:=chrome.exe").len(), 1);
    // Suffix / glob.
    assert_eq!(names(&snap, "*.txt").len(), 1);
    assert_eq!(names(&snap, "*.mp4").len(), 1);
}

#[test]
fn ranking_prefers_exact_then_short_names() {
    let snap = tree();
    let q = Query::parse("chrome", now_unix());
    let (hits, _) = search(&snap, &q, 10);
    // The exact name match ranks first: the directory called "Chrome".
    assert!(snap.path_of(hits[0].node).ends_with("/Chrome"));
    // Among the non-exact matches, the shorter name wins.
    let exe = hits
        .iter()
        .position(|h| snap.path_of(h.node).ends_with("chrome.exe"))
        .unwrap();
    let setup = hits
        .iter()
        .position(|h| snap.path_of(h.node).ends_with("chrome_setup.exe"))
        .unwrap();
    assert!(exe < setup, "chrome.exe should outrank chrome_setup.exe");
}

#[test]
fn filters() {
    let snap = tree();
    assert_eq!(names(&snap, "ext:mp4").len(), 1);
    assert_eq!(names(&snap, "size:>1GB").len(), 1);
    assert_eq!(names(&snap, "size:<1mb is:file").len(), 3); // test.txt, notes.md, chrome.exe
    assert_eq!(names(&snap, "type:image").len(), 0);
    assert_eq!(names(&snap, "type:executable").len(), 2);
    assert_eq!(names(&snap, "is:dir").len(), 7);
    // Only notes.md is older than 30 days.
    assert_eq!(names(&snap, "modified:>30d").len(), 1);
}

#[test]
fn path_and_boolean() {
    let snap = tree();
    // Two files under it, plus the Downloads directory itself.
    assert_eq!(names(&snap, "path:Downloads").len(), 3);
    assert_eq!(names(&snap, "path:Downloads chrome").len(), 1);
    assert_eq!(names(&snap, "chrome | video").len(), 4);
    assert_eq!(names(&snap, "ext:mp4 | ext:exe").len(), 3);
    // Only the "Chrome" directory is a chrome match without .exe.
    assert_eq!(names(&snap, "!ext:exe chrome").len(), 1);
}

#[test]
fn rename_keeps_node_identity() {
    let mut b = IndexBuilder::new(8, 1, b'/');
    b.upsert(1, 1, "/", 0, 0, 0, DIR);
    b.upsert(2, 1, "a", 0, 0, 0, DIR);
    b.upsert(3, 2, "old.txt", 10, 0, 0, 0);
    let node_before = b.table.node_for_frn(3).unwrap();

    // Move + rename in one operation: FRN is unchanged, so it is an in-place edit.
    b.rename(3, 1, "new.txt");
    let node_after = b.table.node_for_frn(3).unwrap();
    assert_eq!(node_before, node_after);

    let snap = b.finish();
    assert_eq!(snap.path_of(node_after), "/new.txt");
    assert!(names(&snap, "old").is_empty());
    assert_eq!(names(&snap, "new").len(), 1);
}

#[test]
fn delete_marks_and_compaction_drops_the_subtree() {
    let mut b = IndexBuilder::new(8, 1, b'/');
    b.upsert(1, 1, "/", 0, 0, 0, DIR);
    b.upsert(2, 1, "dir", 0, 0, 0, DIR);
    b.upsert(3, 2, "child.txt", 1, 0, 0, 0);
    b.upsert(4, 1, "keep.txt", 1, 0, 0, 0);
    b.remove(2);
    let snap = b.finish();
    // The deleted node is skipped by search...
    assert!(names(&snap, "child").is_empty());
    assert_eq!(names(&snap, "keep").len(), 1);
}

#[test]
fn snapshot_roundtrip_preserves_results() {
    let snap = tree();
    let mut buf: Vec<u8> = Vec::new();
    snapshot::write_snapshot(&snap, &mut buf).unwrap();
    let reloaded = snapshot::read_snapshot(&buf).unwrap();

    assert_eq!(reloaded.table.len(), snap.table.len());
    assert_eq!(reloaded.names.len(), snap.names.len());
    assert_eq!(reloaded.roots, snap.roots);

    for q in ["chrome", "*.txt", "path:Downloads", "size:>1mb", "ext:exe"] {
        let a = names(&snap, q);
        let b = names(&reloaded, q);
        assert_eq!(a, b, "query {q} differs after reload");
    }
}

#[test]
fn verify_invariants_hold() {
    let snap = tree();
    let n = snap.table.len();
    let mut posted = 0;
    for nid in 0..snap.names.len() as u32 {
        posted += snap.index.nodes_with_name(nid).len();
    }
    assert_eq!(posted, n, "every node appears in exactly one posting list");

    for node in 0..n {
        let mut cur = node as u32;
        let mut hops = 0;
        loop {
            let p = snap.table.parent[cur as usize];
            if p == fastfind_core::NODE_NONE || p == cur {
                break;
            }
            cur = p;
            hops += 1;
            assert!(hops < 64, "parent chain must terminate");
        }
    }
}

#[test]
fn unknown_metadata_does_not_match_time_filters() {
    // The NTFS USN path cannot report sizes or timestamps; a time filter must
    // not silently match those rows. This is the "metadata gap" in code form.
    let mut b = IndexBuilder::new(4, 1, b'\\');
    b.upsert(1, 1, "C:", 0, TIME_UNKNOWN, TIME_UNKNOWN, DIR);
    b.upsert(
        2,
        1,
        "no-meta.txt",
        SIZE_UNKNOWN,
        TIME_UNKNOWN,
        TIME_UNKNOWN,
        0,
    );
    let snap = b.finish();

    assert_eq!(names(&snap, "modified:<7d").len(), 0);
    assert_eq!(names(&snap, "size:>0").len(), 0);
    // But a plain name search still works, which is the whole point.
    assert_eq!(names(&snap, "no-meta").len(), 1);
}

// ------------------------------------------------- subtree ranges -------

#[test]
fn subtrees_are_contiguous_ranges() {
    let snap = tree();
    let root = snap.roots[0];
    assert_eq!(snap.subtree(root), root..snap.table.len() as u32);

    for &(dir, end) in &snap.dir_end {
        assert!(end > dir, "an empty subtree is still the dir itself");
        assert!(end <= snap.table.len() as u32);
        // Every node in the range must really be under `dir`, and every node
        // outside it must not be. This is the invariant `path:` relies on.
        for node in 0..snap.table.len() as u32 {
            let mut cur = node;
            let mut under = false;
            loop {
                if cur == dir {
                    under = true;
                    break;
                }
                let p = snap.table.parent[cur as usize];
                if p == fastfind_core::NODE_NONE || p == cur {
                    break;
                }
                cur = p;
            }
            assert_eq!(
                under,
                (node >= dir && node < end),
                "node {node} vs dir {dir}"
            );
        }
    }

    // A file's subtree is itself.
    let f = snap
        .resolve_path(b"/Users/Kevin/Documents/test.txt")
        .unwrap();
    assert_eq!(snap.subtree(f), f..f + 1);
}

#[test]
fn path_query_does_not_scan_the_table() {
    let snap = tree();
    let q = Query::parse("path:Documents", now_unix());
    let (hits, stats) = search(&snap, &q, 50);
    assert!(
        !stats.full_scan,
        "path: must be answered by subtree expansion"
    );
    // Documents itself, test.txt and notes.md.
    assert_eq!(hits.len(), 3);
    // Candidates are the subtree, not the 12-node corpus.
    assert!(stats.candidates <= 4, "candidates = {}", stats.candidates);
}

#[test]
fn path_query_still_matches_a_name_that_spans_directories() {
    let snap = tree();
    // A needle containing a separator cannot be resolved from component names;
    // the engine must fall back to a scan rather than return a wrong (empty) set.
    let q = Query::parse("path:Documents/test", now_unix());
    let (hits, stats) = search(&snap, &q, 50);
    assert!(stats.full_scan);
    assert_eq!(hits.len(), 1);
}

#[test]
fn path_seed_matches_a_brute_force_scan() {
    // The seed is a superset construction (component name -> subtree), so the
    // only way to be sure it is not *missing* answers is to compare it against
    // evaluating every node.
    let mut b = IndexBuilder::new(1024, 1, b'/');
    b.upsert(1, 1, "/", 0, 0, 0, DIR);
    let mut frn = 2u64;
    let dir_names = [
        "project",
        "projects",
        "proj",
        "src",
        "build",
        "vendor",
        "node_modules",
    ];
    let file_names = [
        "main.rs",
        "project.toml",
        "readme.md",
        "a.png",
        "x-project.js",
    ];
    let mut dirs: Vec<u64> = vec![1];
    for (i, name) in dir_names.iter().enumerate() {
        b.upsert(frn, 1, name, 0, 0, 0, DIR);
        dirs.push(frn);
        frn += 1;
        if i % 2 == 0 {
            // A nested level so subtrees are more than one deep.
            let child = format!("{name}-sub");
            b.upsert(frn, frn - 1, &child, 0, 0, 0, DIR);
            dirs.push(frn);
            frn += 1;
        }
    }
    for &d in &dirs[1..] {
        for (i, n) in file_names.iter().enumerate() {
            b.upsert(frn, d, n, i as u64, 0, 0, 0);
            frn += 1;
        }
    }
    let snap = b.finish();

    for needle in [
        "project",
        "proj",
        "src",
        "vendor",
        "node_modules",
        "sub",
        "zzz",
    ] {
        let q = Query::parse(&format!("path:{needle}"), now_unix());
        let (hits, stats) = search(&snap, &q, 10_000);
        assert!(!stats.full_scan);

        let mut got: Vec<String> = hits.iter().map(|h| snap.path_of(h.node)).collect();
        got.sort();
        let mut want: Vec<String> = (0..snap.table.len() as u32)
            .filter(|&n| !snap.table.is_deleted(n))
            .map(|n| snap.path_of(n))
            .filter(|p| p.to_lowercase().contains(needle))
            .collect();
        want.sort();
        assert_eq!(got, want, "path:{needle}");
    }
}

// ------------------------------------------------------- live index ------
fn live_names(live: &fastfind_core::LiveIndex, q: &str) -> Vec<String> {
    let query = Query::parse(q, now_unix());
    let (hits, _) = live.search(&query, 50);
    live.read(|s| hits.iter().map(|h| s.path_of(h.node)).collect())
}

fn up(frn: u64, parent_frn: u64, name: &str) -> fastfind_core::Change {
    fastfind_core::Change::Upsert {
        frn,
        parent_frn,
        name: name.to_string(),
        size: 1,
        mtime: 0,
        ctime: 0,
        attrs: 0,
    }
}

#[test]
fn path_query_finds_a_directory_created_after_the_build() {
    let live = fastfind_core::LiveIndex::new(tree());
    // Neither node has a posting yet: the index predates both.
    live.apply(&[up(30, 7, "newproj"), up(31, 30, "main.rs")]);
    assert_eq!(live.delta_len(), 2);
    let mut got = live_names(&live, "path:newproj");
    got.sort();
    assert_eq!(
        got,
        vec![
            "/Users/Kevin/Downloads/newproj".to_string(),
            "/Users/Kevin/Downloads/newproj/main.rs".to_string()
        ]
    );
}

#[test]
fn moving_a_directory_restores_subtree_ranges() {
    let live = fastfind_core::LiveIndex::new(tree());
    // Documents (frn 4) moves under Downloads (frn 7), bringing test.txt and
    // notes.md with it. Those two are *not* in the delta, so the subtree range
    // for their new ancestor is stale until the batch rebuilds the layout.
    let st = live.apply(&[up(4, 7, "Documents")]);
    assert!(st.rebuilt, "a directory move must rebuild the DFS layout");
    // Downloads itself + its two files + the moved Documents + its two files.
    assert_eq!(live_names(&live, "path:Downloads").len(), 6);
    // A needle with a separator falls back to a scan, which must still be right.
    assert_eq!(live_names(&live, "path:Downloads/Documents").len(), 3);
}

#[test]
fn delta_survives_save_and_reload() {
    // A node inserted after the last index build has no postings. Persisting the
    // delta is what keeps it findable across a restart without a rebuild.
    let live = fastfind_core::LiveIndex::new(tree());
    live.apply(&[fastfind_core::Change::Upsert {
        frn: 99,
        parent_frn: 7,
        name: "brand-new.log".to_string(),
        size: 1,
        mtime: 0,
        ctime: 0,
        attrs: 0,
    }]);
    assert_eq!(live.delta_len(), 1);

    let mut buf: Vec<u8> = Vec::new();
    live.read(|s| snapshot::write_snapshot(s, &mut buf).unwrap());
    let reloaded = snapshot::read_snapshot(&buf).unwrap();

    assert_eq!(reloaded.delta.len(), 1);
    assert_eq!(names(&reloaded, "brand-new").len(), 1);
    assert_eq!(
        names(&reloaded, "brand-new")[0],
        "/Users/Kevin/Downloads/brand-new.log"
    );
}

#[test]
fn live_index_tracks_rename_and_delete() {
    let live = fastfind_core::LiveIndex::new(tree());
    let node = live.read(|s| s.resolve_path(b"/Users/Kevin/Documents/test.txt").unwrap());

    // Rename in place: same FRN, new name.
    live.apply(&[fastfind_core::Change::Upsert {
        frn: 5,
        parent_frn: 4,
        name: "renamed.txt".to_string(),
        size: 120,
        mtime: 0,
        ctime: 0,
        attrs: 0,
    }]);
    assert!(live_names(&live, "test.txt").is_empty());
    assert_eq!(
        live_names(&live, "renamed"),
        vec!["/Users/Kevin/Documents/renamed.txt".to_string()]
    );
    assert_eq!(
        live.read(|s| s.resolve_path(b"/Users/Kevin/Documents/renamed.txt")),
        Some(node),
        "the node id must be stable across a rename"
    );

    live.apply(&[fastfind_core::Change::Remove { frn: 5 }]);
    assert!(live_names(&live, "renamed").is_empty());
    assert!(live.read(|s| s
        .resolve_path(b"/Users/Kevin/Documents/renamed.txt")
        .is_none()));
}

#[test]
fn deleting_a_directory_hides_the_whole_subtree() {
    let live = fastfind_core::LiveIndex::new(tree());
    assert_eq!(live_names(&live, "chrome").len(), 3);

    // Documents/ holds test.txt and notes.md.
    live.apply(&[fastfind_core::Change::Remove { frn: 4 }]);
    assert!(live_names(&live, "test.txt").is_empty());
    assert!(live_names(&live, "notes").is_empty());
    // Siblings elsewhere are untouched.
    assert_eq!(live_names(&live, "chrome").len(), 3);
}

#[test]
fn incremental_results_match_a_full_rebuild() {
    // The strongest invariant: after any batch, a live index must answer exactly
    // like an index built from scratch with the same final state.
    let live = fastfind_core::LiveIndex::new(tree());
    live.apply(&[
        fastfind_core::Change::Upsert {
            frn: 20,
            parent_frn: 7,
            name: "added.txt".to_string(),
            size: 5,
            mtime: 0,
            ctime: 0,
            attrs: 0,
        },
        fastfind_core::Change::Remove { frn: 6 },
        fastfind_core::Change::Upsert {
            frn: 8,
            parent_frn: 7,
            name: "chrome_final.exe".to_string(),
            size: 90_000_000,
            mtime: 0,
            ctime: 0,
            attrs: 0,
        },
    ]);

    for q in ["chrome", "*.txt", "path:Downloads", "ext:exe", "added"] {
        let mut a = live_names(&live, q);
        let mut b = names(
            &live.read(|s| {
                // Force a rebuild through a full snapshot round trip.
                let mut buf = Vec::new();
                snapshot::write_snapshot(s, &mut buf).unwrap();
                let mut fresh = snapshot::read_snapshot(&buf).unwrap();
                fresh.compact();
                fresh
            }),
            q,
        );
        a.sort();
        b.sort();
        assert_eq!(a, b, "query {q} differs between live and rebuilt");
    }
}

#[test]
fn a_needle_past_the_trigram_prefix_is_still_found() {
    // The trigram index only covers the first 48 bytes of a name, to stay
    // bounded on pathological ones. A name longer than that still has to be
    // findable, or the candidate set stops being a superset of the answer and
    // the query silently returns nothing.
    let mut b = IndexBuilder::new(8, 1, b'/');
    let now = now_unix();
    b.upsert(1, 1, "/", 0, now, now, DIR);
    let long = format!("{}-needle.txt", "a".repeat(60));
    b.upsert(2, 1, &long, 10, now, now, 0);
    let snap = b.finish();
    assert_eq!(names(&snap, "needle"), vec!["/".to_string() + &long]);
}

#[test]
fn a_node_added_after_the_build_is_not_trusted_for_a_path_seed() {
    // `path:` seeds are "by construction": every node in the seed is under a
    // directory whose name contains the needle, so the predicate does not have to
    // run again. That reasoning covers the seed only. A node added since the
    // build has no postings and lands in `delta`; trusting it would return a file
    // that is nowhere near the directory the query asked for.
    use fastfind_core::{Change, LiveIndex};

    let mut b = IndexBuilder::new(16, 1, b'/');
    let now = now_unix();
    b.upsert(1, 1, "/", 0, now, now, DIR);
    b.upsert(2, 1, "Documents", 0, now, now, DIR);
    b.upsert(3, 2, "report.txt", 10, now, now, 0);
    let live = LiveIndex::new(b.finish());
    live.apply(&[Change::Upsert {
        frn: 99,
        parent_frn: 1,
        name: "elsewhere.txt".into(),
        size: 10,
        mtime: now,
        ctime: now,
        attrs: 0,
    }]);

    let q = Query::parse("path:Documents", now);
    let (hits, _) = live.read(|s| search(s, &q, 20));
    let found: Vec<String> = hits
        .iter()
        .map(|h| live.read(|s| s.path_of(h.node)))
        .collect();
    // `/Documents` itself is a legitimate hit — its own path contains the
    // needle. The file that was added outside it is not.
    assert!(
        found.contains(&"/Documents/report.txt".to_string()),
        "{found:?}"
    );
    assert!(
        !found.iter().any(|p| p.contains("elsewhere")),
        "a delta node was trusted without being evaluated: {found:?}"
    );
}

/// Every node the expression truly matches, found the slow way.
///
/// The candidate generators (`path:` subtrees, ext trigrams, column bitsets) are
/// only allowed to shrink the search space, never to decide it — so the check
/// that matters is "does the indexed answer equal the exhaustive one".
fn brute_force(snap: &Snapshot, q: &str) -> Vec<String> {
    let now = now_unix();
    let query = Query::parse(q, now);
    let mut out: Vec<String> = (0..snap.table.len() as u32)
        .filter(|&n| !snap.table.is_deleted(n))
        .filter(|&n| fastfind_core::eval::matches(snap, &query.expr, n, now))
        .map(|n| snap.path_of(n))
        .collect();
    out.sort();
    out
}

fn indexed(snap: &Snapshot, q: &str) -> Vec<String> {
    let query = Query::parse(q, now_unix());
    let (hits, _) = search(snap, &query, 10_000);
    let mut out: Vec<String> = hits.iter().map(|h| snap.path_of(h.node)).collect();
    out.sort();
    out
}

#[test]
fn every_candidate_generator_agrees_with_a_brute_force_scan() {
    let snap = tree();
    for q in [
        "size:>1MB",
        "size:<1KB",
        "size:>10kb",
        "modified:<7d",
        "created:<1d",
        "is:dir",
        "is:file",
        "is:hidden",
        "size:>1KB modified:<30d",
        "ext:txt",
        "ext:exe",
        "ext:mp4,txt",
        "type:image",
        "type:video",
        "type:other",
        "ext:txt size:>100",
        "path:Documents",
        "path:Documents size:>1KB",
        "chrome",
        // One and two characters: too short for a trigram, so these are answered
        // by scanning the unique names and are marked "proven by construction".
        "a",
        "e",
        "ch",
        "om",
        "modified:>1d",
        "created:>1d",
        "size:>1MB",
    ] {
        assert_eq!(indexed(&snap, q), brute_force(&snap, q), "query {q:?}");
    }
}

#[test]
fn ext_matches_an_extension_not_a_substring_of_one() {
    let mut b = IndexBuilder::new(8, 1, b'/');
    let now = now_unix();
    b.upsert(1, 1, "/", 0, now, now, DIR);
    b.upsert(2, 1, "lib.rs", 10, now, now, 0);
    b.upsert(3, 1, "lib.rsx", 10, now, now, 0);
    b.upsert(4, 1, "notes.tar.gz", 10, now, now, 0);
    let snap = b.finish();
    assert_eq!(names(&snap, "ext:rs"), vec!["/lib.rs".to_string()]);
    assert_eq!(names(&snap, "ext:gz"), vec!["/notes.tar.gz".to_string()]);
    assert_eq!(names(&snap, "ext:rs,gz").len(), 2);
    // Wildcards still work.
    assert_eq!(names(&snap, "ext:rs*").len(), 2);
}

#[test]
fn a_metadata_query_does_not_evaluate_every_node() {
    // The whole point of the column bitset: the scan touches the columns, but the
    // expression only runs on the survivors.
    let snap = tree();
    let q = Query::parse("size:>1KB", now_unix());
    let (_hits, stats) = search(&snap, &q, 50);
    assert!(stats.prefiltered, "no column prefilter was used");
    assert!(!stats.full_scan);
    assert!(
        stats.candidates < snap.table.len(),
        "candidates = {}, nodes = {}",
        stats.candidates,
        snap.table.len()
    );
}

#[test]
fn an_undated_file_fails_both_directions_of_a_time_filter() {
    // `modified:>7d` must not match a record the scanner could not date, for the
    // same reason `modified:<7d` does not: the index does not know when the file
    // was written, so neither answer can be proven. The column mask used to map
    // "unknown" to a sentinel age, which made `>` true for every undated record
    // — and on the NTFS path that is every record.
    let mut b = IndexBuilder::new(8, 1, b'/');
    let now = now_unix();
    b.upsert(1, 1, "/", 0, now, now, DIR);
    b.upsert(2, 1, "dated.txt", 10, now - 90 * 86_400, now, 0);
    b.upsert(3, 1, "undated.txt", 10, TIME_UNKNOWN, TIME_UNKNOWN, 0);
    let snap = b.finish();

    for q in [
        "modified:<7d",
        "modified:>7d",
        "modified:>0d",
        "created:<7d",
        "created:>7d",
    ] {
        let got = names(&snap, q);
        assert!(
            !got.iter().any(|p| p.contains("undated")),
            "query {q:?} matched an undated file: {got:?}"
        );
    }
    assert_eq!(names(&snap, "modified:>7d"), vec!["/dated.txt".to_string()]);
    // Only the root is recent; the 90-day-old file and the undated one are not.
    assert_eq!(names(&snap, "modified:<7d"), vec!["/".to_string()]);
}

#[test]
fn a_one_byte_query_counts_every_match_and_ranks_nothing() {
    // Two million of three million names contain an "a". Ranking that set is
    // 43 ms spent producing an order nobody can predict, so the answer is the
    // count and a first page in index order — and the count has to be the real
    // one, or the number on screen is another guess.
    let snap = tree();
    let all = brute_force(&snap, "a");

    let q = Query::parse("a", now_unix());
    let (hits, stats) = search(&snap, &q, 2);
    assert!(stats.unranked, "a one-byte query should not be ranked");
    assert_eq!(
        stats.candidates,
        all.len(),
        "the count must be every match, not the page"
    );
    assert_eq!(hits.len(), 2.min(all.len()));

    // Paging stays coherent: the deeper page starts with the shallower one.
    let (deeper, _) = search(&snap, &q, 5);
    let shallow: Vec<u32> = hits.iter().map(|h| h.node).collect();
    assert_eq!(
        deeper
            .iter()
            .take(shallow.len())
            .map(|h| h.node)
            .collect::<Vec<u32>>(),
        shallow
    );
    let (second, _) = search_page(&snap, &q, 2, 2);
    assert_eq!(
        second.iter().map(|h| h.node).collect::<Vec<u32>>(),
        deeper
            .iter()
            .skip(2)
            .take(2)
            .map(|h| h.node)
            .collect::<Vec<u32>>(),
        "offset must be a slice of the same order"
    );

    // Two characters still have a selective answer, and are still ranked.
    let (_, two) = search(&snap, &Query::parse("ab", now_unix()), 2);
    assert!(!two.unranked, "two characters are ranked");
}

#[test]
fn the_top_n_heap_returns_the_same_prefix_as_a_full_sort() {
    // The heap rejects a candidate that cannot beat the worst kept score before
    // touching the heap at all. That shortcut has to be invisible: for every
    // limit, the answer must be the first `limit` entries of the full ranking,
    // including the tie-break (score descending, then node id ascending).
    let snap = tree();
    for q in [
        "chrome",
        "*.png",
        "ext:txt",
        "size:>1",
        "is:file",
        "a",
        "e",
        "path:Documents",
        "modified:<30d",
    ] {
        let query = Query::parse(q, now_unix());
        let (all, _) = search(&snap, &query, 10_000);
        for k in [1usize, 2, 3, 5, 10] {
            let (top, _) = search(&snap, &query, k);
            let want: Vec<u32> = all.iter().take(k).map(|h| h.node).collect();
            let got: Vec<u32> = top.iter().map(|h| h.node).collect();
            assert_eq!(got, want, "query {q:?} limit {k}");
        }
    }
}

#[test]
fn a_live_update_keeps_the_stored_depth_correct() {
    // Depth is part of the ranking key and it is stored, not derived, so the
    // incremental path has to maintain it. If it does not, the order of results
    // changes silently after the first filesystem event — and the only symptom
    // is "the search got worse", which nobody would connect to this.
    use fastfind_core::{Change, LiveIndex};

    let mut b = IndexBuilder::new(16, 1, b'/');
    let now = now_unix();
    b.upsert(1, 1, "/", 0, now, now, DIR);
    b.upsert(2, 1, "a", 0, now, now, DIR);
    b.upsert(3, 2, "b", 0, now, now, DIR);
    b.upsert(4, 3, "c.txt", 10, now, now, 0);
    let live = LiveIndex::new(b.finish());

    let depth = |frn: u64| live.read(|s| s.depth_of(s.table.node_for_frn(frn).unwrap()));
    let path = |frn: u64| live.read(|s| s.path_of(s.table.node_for_frn(frn).unwrap()));
    assert_eq!(depth(1), 0);
    assert_eq!(depth(4), 3);

    // A new file under an existing directory: one node, no rebuild.
    live.apply(&[Change::Upsert {
        frn: 5,
        parent_frn: 4,
        name: "d.txt".into(),
        size: 10,
        mtime: now,
        ctime: now,
        attrs: 0,
    }]);
    assert_eq!(depth(5), 4);

    // A directory moves: its whole subtree changes depth, and those nodes are
    // not in the delta, so this is the case that needs the rebuild.
    live.apply(&[Change::Upsert {
        frn: 3,
        parent_frn: 1,
        name: "b".into(),
        size: 0,
        mtime: now,
        ctime: now,
        attrs: DIR,
    }]);
    assert_eq!(path(4), "/b/c.txt");
    assert_eq!(depth(4), 2);
    assert_eq!(depth(5), 3);

    // Out of order: the child arrives before its parent, so the parent link is
    // only resolved at the end of the batch.
    live.apply(&[
        Change::Upsert {
            frn: 7,
            parent_frn: 6,
            name: "child.txt".into(),
            size: 1,
            mtime: now,
            ctime: now,
            attrs: 0,
        },
        Change::Upsert {
            frn: 6,
            parent_frn: 2,
            name: "late".into(),
            size: 0,
            mtime: now,
            ctime: now,
            attrs: DIR,
        },
    ]);
    assert_eq!(path(7), "/a/late/child.txt");
    assert_eq!(depth(6), 2);
    assert_eq!(depth(7), 3);
}

#[test]
fn a_nested_directory_with_the_same_name_is_not_duplicated() {
    // The `path:` seed now emits merged subtree ranges instead of a sorted list
    // of every node id. A directory whose name matches but which sits inside
    // another matched directory contributes a range the outer one already
    // covers, and a *file* whose name matches can sit inside a matched
    // directory. Neither may be emitted twice: a duplicate is scored twice and
    // can then appear twice in the result list.
    let mut b = IndexBuilder::new(16, 1, b'/');
    let now = now_unix();
    b.upsert(1, 1, "/", 0, now, now, DIR);
    b.upsert(2, 1, "src", 0, now, now, DIR);
    b.upsert(3, 2, "src", 0, now, now, DIR);
    b.upsert(4, 3, "a.txt", 10, now, now, 0);
    b.upsert(5, 3, "src", 10, now, now, 0); // a file named src, inside src/src
    let snap = b.finish();

    let mut got = names(&snap, "path:src");
    got.sort();
    assert_eq!(
        got,
        vec![
            "/src".to_string(),
            "/src/src".to_string(),
            "/src/src/a.txt".to_string(),
            "/src/src/src".to_string(),
        ]
    );
}

#[test]
fn a_page_is_the_middle_slice_of_the_full_ranking() {
    // Paging must be a view of one ranking, not a second query: page 3 has to be
    // exactly `all[2*limit .. 3*limit]`, including the tie-break order. If the
    // heap kept only `limit` entries, the second page would silently repeat the
    // first — the classic top-N pagination bug.
    use fastfind_core::search_page;

    let snap = tree();
    let q = Query::parse("e", now_unix());
    let (all, _) = search(&snap, &q, 10_000);
    assert!(all.len() > 8, "fixture too small to page");
    for limit in [1usize, 2, 3] {
        for page in 0..3 {
            let offset = page * limit;
            let (got, _) = search_page(&snap, &q, limit, offset);
            let want: Vec<u32> = all
                .iter()
                .skip(offset)
                .take(limit)
                .map(|h| h.node)
                .collect();
            let got: Vec<u32> = got.iter().map(|h| h.node).collect();
            assert_eq!(got, want, "limit {limit} page {page}");
        }
    }
    // Past the end: empty, not a panic and not a repeat of page 0.
    let (past, _) = search_page(&snap, &q, 5, 10_000);
    assert!(past.is_empty());
}

// ------------------------------------------------------- windows paths ---

/// The same tree, spelled the way NTFS spells it.
///
/// `sep` is a byte in the snapshot, not a compile-time constant, so the Windows
/// path layout is testable on macOS and Linux — which matters because CI's macOS
/// and Linux jobs are the only ones that run on every push, and a path rebuilt
/// with the wrong separator is the kind of bug that shows up as "the row opens
/// the wrong file", not as a failure.
fn windows_tree() -> Snapshot {
    let mut b = IndexBuilder::new(64, 7, b'\\');
    let now = now_unix();
    b.upsert(5, 5, "C:", 0, now, now, DIR);
    b.upsert(6, 5, "Users", 0, now, now, DIR);
    b.upsert(7, 6, "Kevin", 0, now, now, DIR);
    b.upsert(8, 7, "Documents", 0, now, now, DIR);
    b.upsert(9, 8, "notes.md", 4_000, now - 90 * 86_400, now, 0);
    b.upsert(10, 7, "Downloads", 0, now, now, DIR);
    b.upsert(11, 10, "chrome_setup.exe", 90_000_000, now - 3600, now, 0);
    b.finish()
}

#[test]
fn paths_use_the_windows_separator_and_do_not_double_the_root() {
    let snap = windows_tree();
    let hits = names(&snap, "name:=notes.md");
    // The MFT root record is named `C:`, and `path_into` must not append a
    // separator after it — `C:\\Users` is a different (and unopenable) path.
    assert_eq!(hits, vec![r"C:\Users\Kevin\Documents\notes.md"]);
    assert_eq!(
        names(&snap, "name:=chrome_setup.exe"),
        vec![r"C:\Users\Kevin\Downloads\chrome_setup.exe"]
    );
}

#[test]
fn a_windows_path_is_searchable_by_its_backslash_components() {
    let snap = windows_tree();
    // `path:` splits on the snapshot's own separator, so the same query text
    // means "under a directory named Downloads" on both platforms. The directory
    // itself is a hit too: its own path contains the needle.
    assert_eq!(
        names(&snap, r"path:Downloads"),
        vec![
            r"C:\Users\Kevin\Downloads",
            r"C:\Users\Kevin\Downloads\chrome_setup.exe"
        ]
    );
    assert_eq!(names(&snap, r"path:Documents").len(), 2);
}

#[test]
fn a_drive_letter_root_reports_itself_as_the_root() {
    let snap = windows_tree();
    assert_eq!(snap.root_path(), Some(&b"C:"[..]));
    assert!(snap.describes(b"C:"));
    // The volume id is what keeps two drives' snapshots apart.
    assert_eq!(snap.volume_id, 7);
}
