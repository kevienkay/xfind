//! End-to-end behaviour of the search core: build → query → persist → reload.

use fastfind_core::model::{now_unix, ATTR_DIRECTORY, SIZE_UNKNOWN, TIME_UNKNOWN};
use fastfind_core::{search, snapshot, IndexBuilder, Query, Snapshot};

const DIR: u32 = ATTR_DIRECTORY;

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
    let node_before = b.table.frn_map.get(3).unwrap();

    // Move + rename in one operation: FRN is unchanged, so it is an in-place edit.
    b.rename(3, 1, "new.txt");
    let node_after = b.table.frn_map.get(3).unwrap();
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
