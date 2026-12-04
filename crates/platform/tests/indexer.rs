//! The unified backend interface, exercised through the native implementation.

use std::fs;

use fastfind_platform::{indexer, FilesystemIndexer};

#[test]
fn scan_metadata_and_watch_agree_on_one_file() {
    let base = std::env::temp_dir().join(format!("ff-indexer-{}", std::process::id()));
    let _ = fs::remove_dir_all(&base);
    fs::create_dir_all(base.join("sub")).unwrap();
    fs::write(base.join("sub").join("a.txt"), b"hello").unwrap();

    let ix = indexer();

    // Initial scan: the file and both directories come back, borrowed.
    let mut seen = Vec::new();
    let report = ix
        .initial_scan(&base, &mut |e| seen.push((e.name.to_string(), e.attrs)))
        .unwrap();
    assert!(report.files >= 1);
    assert!(seen.iter().any(|(n, _)| n == "a.txt"));

    // One-path resolution, which is all a watcher event costs.
    let md = ix
        .get_file_metadata(&base.join("sub").join("a.txt"))
        .unwrap();
    assert_eq!(md.size, 5);
    assert!(!md.is_dir());
    assert!(ix.get_file_metadata(&base.join("sub")).unwrap().is_dir());

    // The change stream is a real registration, not a stub.
    let stream = ix.watch_changes(&base).unwrap();
    std::thread::sleep(std::time::Duration::from_millis(150));
    fs::write(base.join("sub").join("b.txt"), b"x").unwrap();
    let batch = stream
        .recv_batch(
            Some(std::time::Duration::from_secs(5)),
            std::time::Duration::from_millis(120),
            std::time::Duration::from_millis(500),
        )
        .expect("an event");
    assert!(batch.iter().any(|p| p.ends_with("b.txt")), "{batch:?}");

    let _ = fs::remove_dir_all(&base);
}
