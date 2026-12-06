//! The daemon over a named pipe.
//!
//! `crates/app/tests/ipc.rs` covers the protocol on a unix socket and is
//! compiled out here. This file covers the part that is different on Windows —
//! the transport — and it is the only place in the suite where a pipe is really
//! opened, so it is the only thing standing between "compiles for Windows" and
//! "works on Windows".
//!
//! Four things are worth pinning, and each one is a property of the kernel
//! object rather than of our code:
//!
//! * a request round-trips, and the path that comes back uses backslashes;
//! * one connection carries many requests, because a UI sends one per
//!   keystroke and a reconnect per query would cost more than the search;
//! * a second `serve` on the same index is refused, because a pipe name has no
//!   `AddrInUse` of its own and the kernel would happily hand out a second
//!   instance;
//! * a clean exit releases the single-instance lock, because the lock is a
//!   handle and a leaked one would make the daemon impossible to restart.
//!
//! This file only compiles on Windows. A macOS `cargo check --target
//! x86_64-pc-windows-msvc --all-targets` type-checks it, which is the closest a
//! macOS machine gets to running it; the real run is the `windows-latest` CI
//! job.
#![cfg(not(unix))]

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use fastfind_app::ipc::{self, ClientError, Conn, Request, ServeOptions};
use fastfind_core::model::ATTR_DIRECTORY;
use fastfind_core::{IndexBuilder, LiveIndex, Snapshot};

fn scratch(name: &str) -> PathBuf {
    let p = std::env::temp_dir().join(format!("ff-win-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&p);
    std::fs::create_dir_all(&p).unwrap();
    p
}

/// An NTFS-shaped tree: the root record is named `C:` because that is what the
/// MFT calls it, and every path below it is spelled with backslashes.
fn fixture() -> Snapshot {
    let mut b = IndexBuilder::new(16, 1, b'\\');
    b.upsert(5, 5, "C:", 0, 0, 0, ATTR_DIRECTORY);
    b.upsert(6, 5, "docs", 0, 0, 0, ATTR_DIRECTORY);
    b.upsert(7, 6, "bridge.md", 120, 0, 0, 0);
    b.upsert(8, 6, "notes.txt", 80, 0, 0, 0);
    b.upsert(9, 6, "report.pdf", 500, 0, 0, 0);
    b.finish()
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

/// Wait until the pipe accepts, or fail loudly. A fixed sleep would be flaky on
/// a loaded runner and slow everywhere else.
fn ready(db: &Path) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        if ipc::probe(&ipc::endpoint(db)).is_ok() {
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    panic!("daemon did not come up");
}

/// The endpoint is a pipe name, not a socket path. `search` derives it from the
/// database directory, and a `/tmp/...` name on Windows would be a relative
/// path that silently points inside the current directory.
#[test]
fn the_endpoint_is_a_pipe_name() {
    let db = scratch("endpoint");
    let ep = ipc::endpoint(&db);
    assert!(
        ep.to_string_lossy().starts_with(r"\\.\pipe\fastfind-"),
        "{}",
        ep.display()
    );
}

/// This is the assertion the CLI's fallback depends on. `NotRunning` is silent;
/// anything else is printed. A missing pipe reports `ERROR_FILE_NOT_FOUND`,
/// which has to arrive as `NotFound` and not as a generic I/O error.
#[test]
fn a_missing_daemon_reads_as_not_running_so_search_falls_back_quietly() {
    let db = scratch("open");
    match ipc::Conn::open(&db) {
        Err(ClientError::NotRunning) => {}
        Err(ClientError::Io(e)) => {
            panic!("reported as an I/O error, which search would print: {e}")
        }
        Err(ClientError::Protocol(s)) => panic!("reported as a protocol error: {s}"),
        // `Conn` is deliberately not `Debug` (it holds a live stream), so this
        // arm can only describe the situation, not the value.
        Ok(_) => panic!("connected to a daemon that was never started"),
    }
}

#[test]
fn a_request_round_trips_over_a_named_pipe() {
    let db = scratch("roundtrip");
    let h = start(&db, Some(Duration::from_millis(800)));
    ready(&db);

    let reply = ipc::query(&db, &Request::new("bridge")).unwrap();
    assert!(reply.ok, "{:?}", reply.error);
    assert_eq!(reply.nodes, 5);
    let resp = reply.response.unwrap();
    assert_eq!(resp.results.len(), 1);
    // The separator comes from the snapshot, not from the host: the same index
    // read on Windows has to produce a path Windows can open.
    assert_eq!(resp.results[0].path, r"C:\docs\bridge.md");

    h.join().unwrap();
}

#[test]
fn one_connection_carries_many_requests() {
    let db = scratch("keepalive");
    let h = start(&db, Some(Duration::from_millis(800)));
    ready(&db);

    // One `Conn` for several queries is what the UI does: it opens a connection
    // on the first keystroke and keeps it. If the pipe could not do this, every
    // query would pay a `CreateFileW`.
    let mut conn = Conn::open(&db).unwrap();
    for (q, want) in [("bridge", 1), ("notes", 1), ("report", 1), ("zzz", 0)] {
        let reply = conn.send(&Request::new(q)).unwrap();
        assert!(reply.ok);
        assert_eq!(reply.response.unwrap().results.len(), want, "query {q}");
    }

    h.join().unwrap();
}

/// A pipe name has no exclusivity of its own: `CreateNamedPipeW` with
/// `PIPE_UNLIMITED_INSTANCES` succeeds even when a server is already listening,
/// so a second daemon would quietly become a second *instance* of the same pipe
/// and clients would reach whichever one won the race. The refusal has to be
/// explicit, and it has to be `AddrInUse` — the same error the unix path gets
/// from `UnixListener::bind`, so the CLI's message is the same on both.
#[test]
fn a_second_serve_is_refused_while_the_first_is_running() {
    let db = scratch("second");
    let h = start(&db, Some(Duration::from_millis(800)));
    ready(&db);

    let err = ipc::serve(
        Arc::new(LiveIndex::new(fixture())),
        None,
        &db,
        ServeOptions::default(),
    )
    .expect_err("a second daemon started on the same index");
    assert_eq!(err.kind(), std::io::ErrorKind::AddrInUse, "{err}");

    h.join().unwrap();
}

/// The single-instance lock is a handle, so it is released when the process
/// exits and *not* when the daemon returns — unless something closes it. A
/// leaked handle would leave the index unservable for the rest of the process,
/// which is exactly the kind of bug that only shows up on the second launch.
#[test]
fn a_clean_exit_releases_the_pipe_for_the_next_daemon() {
    let db = scratch("restart");

    let h = start(&db, Some(Duration::from_millis(500)));
    ready(&db);
    h.join().unwrap();

    // Nothing is listening now, and nothing is holding the lock either.
    assert!(matches!(ipc::Conn::open(&db), Err(ClientError::NotRunning)));

    let h = start(&db, Some(Duration::from_millis(500)));
    ready(&db);
    assert_eq!(
        ipc::query(&db, &Request::new("report"))
            .unwrap()
            .response
            .unwrap()
            .results
            .len(),
        1
    );
    h.join().unwrap();
}
