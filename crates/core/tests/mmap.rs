#![cfg(feature = "mmap")]
use fastfind_core::{search, snapshot, IndexBuilder, Mutator, Query, Snapshot, ATTR_DIRECTORY};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

struct OwnedDir(PathBuf);
static NEXT_DIR: AtomicU64 = AtomicU64::new(0);
impl OwnedDir {
    fn new() -> Self {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let id = NEXT_DIR.fetch_add(1, Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("ff-mmap-test-{}-{stamp}-{id}", std::process::id()));
        std::fs::create_dir(&path).unwrap();
        Self(path)
    }
}
impl Drop for OwnedDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn mapped_postings_survive_remapping_save_and_live_rebuild() {
    let owner = OwnedDir::new();
    let path = owner.0.join("snapshot.bin");
    let mut b = IndexBuilder::new(256, 1, b'/');
    b.upsert(1, 1, "/", 0, 0, 0, ATTR_DIRECTORY);
    for i in 0..200 {
        b.upsert(i + 2, 1, &format!("common-ab-{i}.txt"), i, 0, 0, 0);
    }
    snapshot::save(&b.finish(), &path).unwrap();
    let heap = snapshot::load(&path).unwrap();
    // SAFETY: this test owns the file and never mutates the mapped inode.
    let mut mapped = unsafe { snapshot::load_mapped(&path).unwrap() };
    let mapped_bytes: usize = mapped.index.mapped_postings().map(|b| b.len()).sum();
    assert!(mapped_bytes > 0);
    assert_eq!(
        heap.stats().index_bytes - mapped.stats().index_bytes,
        mapped_bytes
    );
    for _ in 0..2 {
        for raw in [
            "common",
            "ab",
            "txt",
            "a",
            "name:=common-ab-17.txt",
            "size:>10",
            "不存在",
        ] {
            let q = Query::parse(raw, 0);
            let (expected, es) = search(&heap, &q, 200);
            let (actual, actual_stats) = search(&mapped, &q, 200);
            assert_eq!(es.candidates, actual_stats.candidates);
            assert_eq!(
                expected
                    .iter()
                    .map(|h| (h.node, h.score))
                    .collect::<Vec<_>>(),
                actual.iter().map(|h| (h.node, h.score)).collect::<Vec<_>>()
            );
        }
        mapped.index.remap_postings().unwrap();
    }
    // Atomic replacement does not invalidate the existing mappings (Unix).
    #[cfg(unix)]
    snapshot::save(&mapped, &path).unwrap();
    let mut m = Mutator::new(&mut mapped);
    m.upsert(202, 1, "new-ab.txt", 1u64 << 40, 0, 0, 0);
    m.finish();
    let q = Query::parse("new-ab", 0);
    assert_eq!(search(&mapped, &q, 10).0.len(), 1);
    mapped.rebuild_index();
    assert_eq!(mapped.index.mapped_postings().count(), 0);
    assert_eq!(search(&mapped, &q, 10).0.len(), 1);
    let saved = owner.0.join("updated.bin");
    snapshot::save(&mapped, &saved).unwrap();
    let restored = unsafe { snapshot::load_mapped(&saved).unwrap() };
    assert_eq!(search(&restored, &q, 10).0.len(), 1);
}

#[test]
fn a_truncated_posting_arena_is_refused_before_mapping() {
    let owner = OwnedDir::new();
    let path = owner.0.join("bad.bin");
    let mut b = IndexBuilder::new(2, 1, b'/');
    b.upsert(1, 1, "/", 0, 0, 0, ATTR_DIRECTORY);
    b.upsert(2, 1, "common.txt", 1, 0, 0, 0);
    snapshot::save(&b.finish(), &path).unwrap();
    let length = std::fs::metadata(&path).unwrap().len();
    std::fs::OpenOptions::new()
        .write(true)
        .open(&path)
        .unwrap()
        .set_len(length - 1)
        .unwrap();
    // SAFETY: file contents are corrupt but remain immutable for the call.
    assert!(unsafe { snapshot::load_mapped(&path) }.is_err());
}

#[test]
fn private_backing_survives_source_rewrite_and_can_be_restored_after_rebuild() {
    let owner = OwnedDir::new();
    let path = owner.0.join("source.bin");
    snapshot::save(&generation(5, 512), &path).unwrap();
    let mut snap = snapshot::load(&path).unwrap();
    let expected = projection(&snap, "common", 600, 0);
    let heap_before = snap.index.heap_bytes();
    let mapped = snap.index.map_postings_in(&owner.0).unwrap();
    assert!(mapped > 0);
    assert_eq!(heap_before - snap.index.heap_bytes(), mapped);
    // This is safe through the public API: the source is not mapped.
    std::fs::write(&path, b"source replaced in place").unwrap();
    snap.index.remap_postings().unwrap();
    assert_eq!(projection(&snap, "common", 600, 0), expected);
    assert_eq!(
        snap.index
            .map_postings_in(&owner.0.join("missing"))
            .unwrap(),
        mapped
    );
    snapshot::save(&snap, &path).unwrap();
    assert_eq!(
        projection(&snapshot::load(&path).unwrap(), "common", 600, 0),
        expected
    );
    for _ in 0..32 {
        snap.rebuild_index();
        assert_eq!(snap.index.mapped_postings_bytes(), 0);
        assert!(snap.index.map_postings_in(&owner.0).unwrap() > 0);
        assert_eq!(projection(&snap, "common", 600, 0), expected);
    }
    drop(snap);
    assert_eq!(
        std::fs::read_dir(&owner.0).unwrap().count(),
        1,
        "backing files survived their index"
    );
}

#[test]
fn failed_private_backing_preserves_heap_data_and_search_results() {
    let owner = OwnedDir::new();
    let mut snap = generation(1, 100);
    let expected = projection(&snap, "common", 200, 0);
    let before = snap.index.heap_bytes();
    assert!(snap
        .index
        .map_postings_in(&owner.0.join("missing"))
        .is_err());
    assert_eq!(snap.index.heap_bytes(), before);
    assert_eq!(snap.index.mapped_postings_bytes(), 0);
    assert_eq!(projection(&snap, "common", 200, 0), expected);
}

// The production route owns its backing and can publish the snapshot path on
// Windows too. Raw-inode lifetime tests below remain explicit low-level tests.
fn private_snapshot(path: &std::path::Path) -> Result<Snapshot, fastfind_core::Error> {
    let mut snap = snapshot::load(path)?;
    snap.index.map_postings_in(path.parent().unwrap())?;
    Ok(snap)
}

fn generation(generation: u64, files: usize) -> Snapshot {
    let mut b = IndexBuilder::new(files + 3, 1, b'/');
    b.generation = generation;
    b.upsert(1, 1, &format!("/g{generation}"), 0, 0, 0, ATTR_DIRECTORY);
    b.upsert(2, 1, "left", 0, 0, 0, ATTR_DIRECTORY);
    b.upsert(3, 1, "right", 0, 0, 0, ATTR_DIRECTORY);
    for i in 0..files {
        b.upsert(
            i as u64 + 100,
            2 + i as u64 % 2,
            &format!("common-ab-文件-{i:05}.txt"),
            i as u64,
            0,
            0,
            0,
        );
    }
    b.finish()
}

fn projection(
    snap: &Snapshot,
    raw: &str,
    limit: usize,
    offset: usize,
) -> (Vec<(u64, String, u64, i32)>, usize) {
    let q = Query::parse(raw, 0);
    let (hits, stats) = fastfind_core::eval::search_page(snap, &q, limit, offset);
    let rows = hits
        .into_iter()
        .map(|h| {
            (
                snap.table.frn[h.node as usize],
                snap.path_of(h.node),
                snap.table.size.get(h.node as usize),
                h.score,
            )
        })
        .collect();
    (rows, stats.candidates)
}

#[test]
#[cfg(unix)]
fn retired_generations_keep_their_inode_across_replace_unlink_and_remap() {
    let owner = OwnedDir::new();
    let path = owner.0.join("current.bin");
    snapshot::save(&generation(1, 200), &path).unwrap();
    let mut old = unsafe { snapshot::load_mapped(&path).unwrap() };
    let expected = projection(&old, "common", 200, 0);
    snapshot::save(&generation(2, 400), &path).unwrap();
    let mut new = unsafe { snapshot::load_mapped(&path).unwrap() };
    std::fs::remove_file(&path).unwrap();
    for _ in 0..50 {
        old.index.remap_postings().unwrap();
        new.index.remap_postings().unwrap();
        assert_eq!(projection(&old, "common", 200, 0), expected);
        assert_eq!(projection(&new, "common", 500, 0).0.len(), 400);
        assert!(projection(&new, "common", 10, 0)
            .0
            .iter()
            .all(|r| r.1.starts_with("/g2/")));
    }
}

#[test]
fn interrupted_publication_preserves_the_previous_generation() {
    let owner = OwnedDir::new();
    let path = owner.0.join("current.bin");
    snapshot::save(&generation(1, 200), &path).unwrap();
    let old = private_snapshot(&path).unwrap();
    let expected = projection(&old, "common", 200, 0);
    // A failure before publishing the temporary file must leave current intact.
    let tmp = path.with_extension("bin.tmp");
    std::fs::create_dir(&tmp).unwrap();
    assert!(snapshot::save(&generation(2, 300), &path).is_err());
    std::fs::remove_dir(&tmp).unwrap();
    // A writer interrupted mid-write leaves an incomplete unpublished file.
    std::fs::write(&tmp, b"FFSN\x08\x00\x00\x00incomplete").unwrap();
    let current = private_snapshot(&path).unwrap();
    assert_eq!(projection(&current, "common", 200, 0), expected);
    assert!(unsafe { snapshot::load_mapped(&tmp) }.is_err());
    snapshot::save(&generation(2, 300), &path).unwrap();
    let published = private_snapshot(&path).unwrap();
    assert_eq!(projection(&published, "common", 400, 0).0.len(), 300);
    assert_eq!(projection(&old, "common", 200, 0), expected);
}

#[test]
fn concurrent_queries_observe_complete_generations_during_publication() {
    use std::sync::{Arc, Barrier, RwLock};
    let owner = OwnedDir::new();
    let path = owner.0.join("current.bin");
    snapshot::save(&generation(0, 512), &path).unwrap();
    let initial = private_snapshot(&path).unwrap();
    let current = Arc::new(RwLock::new(Arc::new(initial)));
    let barrier = Arc::new(Barrier::new(5));
    std::thread::scope(|scope| {
        for reader in 0..4 {
            let current = Arc::clone(&current);
            let barrier = Arc::clone(&barrier);
            scope.spawn(move || {
                barrier.wait();
                for i in 0..1_000 {
                    let snap = Arc::clone(&current.read().unwrap());
                    let prefix = format!("/g{}/", snap.generation);
                    let (rows, count) = projection(
                        &snap,
                        if (i + reader) % 2 == 0 {
                            "common"
                        } else {
                            "ab"
                        },
                        20,
                        i % 50,
                    );
                    assert_eq!(count, 512);
                    assert_eq!(rows.len(), 20);
                    assert!(rows.iter().all(|r| r.1.starts_with(&prefix)));
                    if i % 10 == 0 {
                        std::thread::yield_now();
                    }
                }
            });
        }
        barrier.wait();
        for g in 1..=64 {
            snapshot::save(&generation(g, 512), &path).unwrap();
            let next = private_snapshot(&path).unwrap();
            *current.write().unwrap() = Arc::new(next);
        }
    });
    assert_eq!(current.read().unwrap().generation, 64);
}

#[test]
fn live_index_readers_stay_consistent_during_updates_and_snapshot_reloads() {
    use fastfind_core::{Change, LiveIndex};
    use std::sync::{Arc, Barrier};
    let owner = OwnedDir::new();
    let path = owner.0.join("current.bin");
    snapshot::save(&generation(0, 512), &path).unwrap();
    let live = Arc::new(LiveIndex::new(unsafe {
        snapshot::load_mapped(&path).unwrap()
    }));
    let barrier = Arc::new(Barrier::new(5));
    std::thread::scope(|scope| {
        for _ in 0..4 {
            let live = Arc::clone(&live);
            let barrier = Arc::clone(&barrier);
            scope.spawn(move || {
                barrier.wait();
                for _ in 0..500 {
                    let (rows, _) = live.search_rows(&Query::parse("common", 0), 20);
                    assert_eq!(rows.len(), 20);
                    let generation = rows[0].path.split('/').nth(1).unwrap();
                    let prefix = format!("/{generation}/");
                    assert!(rows.iter().all(|r| r.path.starts_with(&prefix)));
                    std::thread::yield_now();
                }
            });
        }
        barrier.wait();
        for g in 1..=32 {
            snapshot::save(&generation(g, 512), &path).unwrap();
            let next = private_snapshot(&path).unwrap();
            live.write(|s| *s = next);
            live.apply(&[Change::Upsert {
                frn: 101,
                parent_frn: 1,
                name: format!("common-ab-updated-{g}.txt"),
                size: 1 << 42,
                mtime: 0,
                ctime: 0,
                attrs: 0,
            }]);
            live.save(&path).unwrap();
            let next = private_snapshot(&path).unwrap();
            live.write(|s| *s = next);
        }
    });
    assert_eq!(live.generation(), 32);
    assert_eq!(
        live.search_rows(&Query::parse("updated-32", 0), 10).0.len(),
        1
    );
}

#[test]
fn seeded_live_updates_and_restarts_match_heap_results() {
    use fastfind_core::{live::apply_changes, Change, ATTR_HIDDEN, SIZE_UNKNOWN};
    for seed in [1u64, 0xdead_beef, 0x1234_5678] {
        let owner = OwnedDir::new();
        let path = owner.0.join("current.bin");
        snapshot::save(&generation(0, 512), &path).unwrap();
        let mut heap = snapshot::load(&path).unwrap();
        let mut mapped = private_snapshot(&path).unwrap();
        let mut random = seed;
        let mut next = || {
            random = random.wrapping_mul(6364136223846793005).wrapping_add(1);
            random
        };
        for batch in 0..120 {
            let mut changes = Vec::new();
            for _ in 0..8 {
                let r = next();
                let frn = 100 + (r >> 16) % 700;
                changes.push(if r % 5 == 0 {
                    Change::Remove { frn }
                } else {
                    Change::Upsert {
                        frn,
                        parent_frn: 1 + (r >> 8) % 3,
                        name: format!(
                            "{}-文件-{frn}.txt",
                            if r % 2 == 0 { "rare" } else { "common-ab" }
                        ),
                        size: match r % 4 {
                            0 => SIZE_UNKNOWN,
                            1 => 1 << 42,
                            _ => r % 10_000,
                        },
                        mtime: 0,
                        ctime: 0,
                        attrs: if r % 7 == 0 { ATTR_HIDDEN } else { 0 },
                    }
                });
            }
            if batch % 17 == 0 {
                changes.push(Change::Upsert {
                    frn: 2,
                    parent_frn: if batch % 2 == 0 { 3 } else { 1 },
                    name: "left".into(),
                    size: 0,
                    mtime: 0,
                    ctime: 0,
                    attrs: ATTR_DIRECTORY,
                });
            }
            apply_changes(&mut heap, &changes);
            apply_changes(&mut mapped, &changes);
            if batch % 12 == 0 {
                snapshot::save(&mapped, &path).unwrap();
                mapped = private_snapshot(&path).unwrap();
            }
            for raw in [
                "common",
                "ab",
                "rare",
                "文件",
                "ext:txt",
                "path:left",
                "path:right",
                "size:>4GB",
                "size:<1KB",
                "!rare",
                "common | rare",
                "is:hidden",
                "a",
            ] {
                for offset in [0, 17] {
                    // Ranked candidates may include stale postings. Reloading
                    // derives a fresh name->node CSR and can reduce that count
                    // without changing a single visible result.
                    assert_eq!(
                        projection(&heap, raw, 31, offset).0,
                        projection(&mapped, raw, 31, offset).0,
                        "seed {seed}, batch {batch}, {raw}, offset {offset}"
                    );
                }
                if batch % 12 == 0 {
                    assert_eq!(
                        projection(&heap, raw, heap.table.len(), 0).0,
                        projection(&mapped, raw, mapped.table.len(), 0).0,
                        "full results: seed {seed}, batch {batch}, {raw}"
                    );
                }
            }
        }
    }
}

#[test]
fn torn_delta_replay_is_identical_for_heap_and_mapped_baselines() {
    use fastfind_core::{
        delta::{replay, DeltaLog},
        live::apply_changes,
        Change,
    };
    let owner = OwnedDir::new();
    let path = owner.0.join("baseline.bin");
    let log = owner.0.join("delta.bin");
    snapshot::save(&generation(0, 100), &path).unwrap();
    let changes: Vec<_> = (0..6)
        .map(|i| Change::Upsert {
            frn: 1_000 + i,
            parent_frn: 1,
            name: format!("new-ab-{i}.txt"),
            size: 1 << 42,
            mtime: 0,
            ctime: 0,
            attrs: 0,
        })
        .collect();
    {
        let mut writer = DeltaLog::open(&log).unwrap();
        writer.append(&changes).unwrap();
    }
    let len = std::fs::metadata(&log).unwrap().len();
    std::fs::OpenOptions::new()
        .write(true)
        .open(&log)
        .unwrap()
        .set_len(len - 3)
        .unwrap();
    let recovered = replay(&log).unwrap();
    assert!(recovered.torn_tail);
    assert_eq!(recovered.changes.len(), 5);
    let mut heap = snapshot::load(&path).unwrap();
    let mut mapped = unsafe { snapshot::load_mapped(&path).unwrap() };
    for _ in 0..2 {
        apply_changes(&mut heap, &recovered.changes);
        apply_changes(&mut mapped, &recovered.changes);
        assert_eq!(
            projection(&heap, "new-ab", 20, 0),
            projection(&mapped, "new-ab", 20, 0)
        );
        assert_eq!(projection(&mapped, "new-ab", 20, 0).0.len(), 5);
    }
}

#[test]
fn every_truncated_prefix_and_unterminated_varint_is_rejected_without_search() {
    let owner = OwnedDir::new();
    let path = owner.0.join("bad.bin");
    let mut b = IndexBuilder::new(2, 1, b'/');
    b.upsert(1, 1, "/", 0, 0, 0, ATTR_DIRECTORY);
    b.upsert(2, 1, "abc", 1, 0, 0, 0);
    let mut bytes = Vec::new();
    snapshot::write_snapshot(&b.finish(), &mut bytes).unwrap();
    for end in 0..bytes.len() {
        std::fs::write(&path, &bytes[..end]).unwrap();
        // SAFETY: each prefix stays immutable for the duration of this call.
        // Any partially-created mappings are released before the next write.
        assert!(
            unsafe { snapshot::load_mapped(&path) }.is_err(),
            "prefix {end}"
        );
    }
    // The final byte belongs to the single-entry bigram posting stream.
    // Preserve all lengths and offsets, but turn its varint into a torn value.
    *bytes.last_mut().unwrap() = 0x80;
    std::fs::write(&path, &bytes).unwrap();
    assert!(snapshot::load(&path).is_err());
    assert!(unsafe { snapshot::load_mapped(&path) }.is_err());
}
