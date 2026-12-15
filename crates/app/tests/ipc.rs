//! The daemon and its client, end to end.
//!
//! Every test starts a real server on a real socket: the value of this layer is
//! the transport, so a mock would test nothing.
//!
//! Unix only. The Windows transport (named pipes) is not implemented, so
//! `serve` returns `Unsupported` there — these tests would fail for a reason
//! that has nothing to do with what they check. Compiling them out is honest;
//! making them pass by stubbing the transport would not be.
#![cfg(unix)]

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use fastfind_app::ipc::{self, Conn, Request, ServeOptions};
use fastfind_app::SearchMode;
use fastfind_core::model::ATTR_DIRECTORY;
use fastfind_core::{IndexBuilder, LiveIndex, Snapshot};

fn fixture() -> Snapshot {
    let mut b = IndexBuilder::new(16, 1, b'/');
    b.upsert(1, 1, "/", 0, 0, 0, ATTR_DIRECTORY);
    b.upsert(2, 1, "docs", 0, 0, 0, ATTR_DIRECTORY);
    b.upsert(3, 2, "bridge.md", 120, 0, 0, 0);
    b.upsert(4, 2, "notes.txt", 80, 0, 0, 0);
    b.upsert(5, 2, "report.pdf", 500, 0, 0, 0);
    b.finish()
}

fn tmpdir(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("ff-ipc-{}-{}", std::process::id(), tag));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn start(db: &Path, idle: Option<Duration>) -> JoinHandle<()> {
    let db = db.to_path_buf();
    let live = Arc::new(LiveIndex::new(fixture()));
    std::thread::spawn(move || {
        ipc::serve(
            live,
            None,
            &db,
            ServeOptions {
                idle_exit: idle,
                on_exit: None,
            },
        )
        .expect("serve");
    })
}

/// Wait until the socket accepts, or fail loudly. A fixed sleep would make this
/// suite flaky on a loaded machine and slow everywhere else.
fn ready(db: &Path) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if ipc::probe(&ipc::endpoint(db)).is_ok() {
            return;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    panic!("daemon did not come up");
}

#[test]
fn a_request_round_trips() {
    let db = tmpdir("roundtrip");
    let h = start(&db, Some(Duration::from_millis(800)));
    ready(&db);

    let reply = ipc::query(&db, &Request::new("bridge")).unwrap();
    assert!(reply.ok, "{:?}", reply.error);
    assert_eq!(reply.nodes, 5);
    let resp = reply.response.unwrap();
    assert_eq!(resp.results.len(), 1);
    assert_eq!(resp.results[0].path, "/docs/bridge.md");
    assert_eq!(resp.mode, SearchMode::Filename);

    h.join().unwrap();
}

#[test]
fn one_connection_carries_many_requests() {
    let db = tmpdir("keepalive");
    let h = start(&db, Some(Duration::from_millis(800)));
    ready(&db);

    let mut conn = Conn::open(&db).unwrap();
    for (q, want) in [("bridge", 1), ("notes", 1), ("report", 1), ("zzz", 0)] {
        let reply = conn.send(&Request::new(q)).unwrap();
        assert!(reply.ok);
        assert_eq!(reply.response.unwrap().results.len(), want, "query {q}");
    }
    h.join().unwrap();
}

#[test]
fn a_bad_filter_is_refused_not_ignored() {
    let db = tmpdir("badfilter");
    let h = start(&db, Some(Duration::from_millis(800)));
    ready(&db);

    let mut req = Request::new("bridge");
    req.filters.push("nonsense".into());
    let reply = ipc::query(&db, &req).unwrap();
    assert!(!reply.ok);
    assert!(reply.error.unwrap().contains("bad filter"));
    h.join().unwrap();
}

#[test]
fn filters_and_modes_are_honoured_across_the_wire() {
    let db = tmpdir("filters");
    let h = start(&db, Some(Duration::from_millis(800)));
    ready(&db);

    let mut req = Request::new("bridge");
    req.filters.push("ext:md".into());
    assert_eq!(
        ipc::query(&db, &req)
            .unwrap()
            .response
            .unwrap()
            .results
            .len(),
        1
    );

    // Same query, filter that excludes it.
    let mut req = Request::new("bridge");
    req.filters.push("ext:txt".into());
    assert!(ipc::query(&db, &req)
        .unwrap()
        .response
        .unwrap()
        .results
        .is_empty());

    // Fulltext without a content index must explain itself, not fail.
    let mut req = Request::new("bridge");
    req.mode = SearchMode::FullText;
    let reply = ipc::query(&db, &req).unwrap();
    assert!(reply.ok);
    assert_eq!(reply.response.unwrap().warnings.len(), 1);
    h.join().unwrap();
}

#[test]
fn no_daemon_is_a_distinct_outcome() {
    let db = tmpdir("nodaemon");
    match ipc::query(&db, &Request::new("x")) {
        Err(ipc::ClientError::NotRunning) => {}
        other => panic!("expected NotRunning, got {other:?}"),
    }
}

#[test]
fn a_second_daemon_refuses_to_start() {
    let db = tmpdir("single");
    let h = start(&db, Some(Duration::from_millis(800)));
    ready(&db);

    let live = Arc::new(LiveIndex::new(fixture()));
    let err = ipc::serve(live, None, &db, ServeOptions::default()).unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::AddrInUse);
    h.join().unwrap();
}

#[test]
fn an_idle_daemon_shuts_down() {
    let db = tmpdir("idle");
    let h = start(&db, Some(Duration::from_millis(300)));
    ready(&db);
    // The socket must disappear once the idle timer fires, otherwise the next
    // start would probe a dead endpoint and refuse to boot.
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if ipc::probe(&ipc::endpoint(&db)).is_err() {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(
        ipc::probe(&ipc::endpoint(&db)).is_err(),
        "socket still alive"
    );
    h.join().unwrap();
}

#[test]
fn a_stale_socket_does_not_block_a_restart() {
    let db = tmpdir("stale");
    // Simulate a crash: a socket file exists but nobody accepts on it.
    #[cfg(unix)]
    {
        let ep = ipc::endpoint(&db);
        let _ = std::fs::remove_file(&ep);
        let listener = std::os::unix::net::UnixListener::bind(&ep).unwrap();
        drop(listener); // leaves the file behind, closes the socket
    }
    let h = start(&db, Some(Duration::from_millis(600)));
    ready(&db);
    assert!(ipc::query(&db, &Request::new("bridge")).unwrap().ok);
    h.join().unwrap();
}

#[test]
fn the_endpoint_fits_in_a_unix_socket_path() {
    // `sun_path` is 104 bytes on macOS. The daemon must work for an index under
    // a deep home directory, which is the normal case, not an edge case.
    let deep = PathBuf::from(
        "/Users/someone/Library/CloudStorage/OneDrive-Company/Documents/projects/very/deep/index",
    );
    let ep = ipc::endpoint(&deep);
    assert!(ep.to_string_lossy().len() < 104, "{ep:?}");
    // ...and it must be stable across calls, or the client would look elsewhere.
    assert_eq!(ep, ipc::endpoint(&deep));
}

#[test]
fn shutdown_stops_only_the_requested_database_and_closes_old_connections() {
    let db = tmpdir("shutdown");
    let other = tmpdir("shutdown-other");
    let first = start(&db, Some(Duration::from_secs(5)));
    let second = start(&other, Some(Duration::from_secs(5)));
    ready(&db);
    ready(&other);
    let mut existing = Conn::open(&db).unwrap();
    ipc::shutdown(&db).unwrap();
    let deadline = Instant::now() + Duration::from_secs(3);
    while !first.is_finished() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(first.is_finished(), "shutdown left the server running");
    first.join().unwrap();
    assert!(existing.send(&Request::new("bridge")).is_err());
    assert!(ipc::query(&other, &Request::new("notes")).unwrap().ok);
    ipc::shutdown(&other).unwrap();
    second.join().unwrap();
    ipc::shutdown(&db).unwrap();
}

#[test]
fn an_unlinked_socket_still_shuts_down_and_releases_the_server() {
    let db = tmpdir("unlinked-shutdown");
    let server = start(&db, Some(Duration::from_millis(500)));
    ready(&db);
    std::fs::remove_file(ipc::endpoint(&db)).unwrap();
    let deadline = Instant::now() + Duration::from_secs(3);
    while !server.is_finished() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(
        server.is_finished(),
        "the idle watchdog could not wake the unlinked listener"
    );
    server.join().unwrap();
}
