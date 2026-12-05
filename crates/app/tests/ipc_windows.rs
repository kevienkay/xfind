//! What the daemon layer does on a platform with no transport.
//!
//! `ipc.rs` has a Unix socket and a Windows stub that returns `Unsupported`.
//! The stub is deliberate (named pipes need `Win32_System_Pipes`), so the thing
//! worth testing is not the missing feature but the *shape of its absence*:
//!
//! * `serve` fails loudly, because a command whose whole job is to serve must
//!   not exit zero having served nothing.
//! * `Conn::open` reports `NotRunning`, because that is what makes `search`
//!   fall back to a one-shot load silently. If it reported `Io`, every search
//!   on Windows would print a warning before answering correctly.
//!
//! This file only compiles on Windows. It cannot be checked by a macOS
//! `cargo check --target x86_64-pc-windows-msvc` run either — `--all-targets`
//! does type-check it, which is the closest a macOS machine gets.
#![cfg(not(unix))]

use std::path::PathBuf;
use std::sync::Arc;

use fastfind_app::ipc::{self, ClientError, ServeOptions};
use fastfind_core::model::ATTR_DIRECTORY;
use fastfind_core::{IndexBuilder, LiveIndex};

fn scratch(name: &str) -> PathBuf {
    let p = std::env::temp_dir().join(format!("ff-win-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&p);
    std::fs::create_dir_all(&p).unwrap();
    p
}

fn index() -> Arc<LiveIndex> {
    let mut b = IndexBuilder::new(8, 1, b'\\');
    b.upsert(1, 1, "C:", 0, 0, 0, ATTR_DIRECTORY);
    b.upsert(2, 1, "notes.txt", 10, 0, 0, 0);
    Arc::new(LiveIndex::new(b.finish()))
}

/// `fastfind serve` is the one command that must not pretend. It exits non-zero
/// with a message that names the missing piece, rather than serving nothing and
/// letting the client time out against a pipe that was never created.
#[test]
fn serve_refuses_loudly_when_the_transport_is_missing() {
    let db = scratch("serve");
    let err = ipc::serve(index(), None, &db, ServeOptions::default())
        .expect_err("serve claimed to be running without a transport");
    assert_eq!(err.kind(), std::io::ErrorKind::Unsupported, "{err}");
    assert!(
        err.to_string().contains("named pipe"),
        "the message has to say what is missing: {err}"
    );
}

/// The endpoint is still a pipe path, not a socket path. `search` derives it
/// from the database directory, and a `/tmp/...` name on Windows would be a
/// relative path that silently points somewhere inside the current directory.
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
/// anything else is printed. On Windows the transport is *always* unavailable,
/// so this decides whether every search is quiet or every search warns.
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
        Ok(_) => panic!("connected to a daemon that this build cannot have started"),
    }
}
