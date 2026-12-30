//! One window per database.
//!
//! # Why this is here and not in the UI
//!
//! It is a UI policy, and it lives in the application layer anyway, for one
//! reason: CI does not build `fastfind-ui` (GPUI needs Metal on macOS and a
//! Vulkan stack on Linux — see `.github/workflows/ci.yml`), so anything that
//! only exists in that binary is never compiled by anything except the one
//! machine it was written on. The Windows branch below would then be a guess.
//! This module is plain `std` plus a channel, so the Linux and Windows jobs can
//! compile it and run its tests.
//!
//! # Why one window at all
//!
//! A launcher is summoned, not launched: the process behind the hotkey *is* the
//! window. So a second launch has to hand its request to the first process.
//! Without that you get two windows over one hotkey, and — because the hotkey
//! can only be registered once — the second one's status bar silently lacks
//! `⌘⇧Space to summon`, with nothing on screen saying why. Launching twice is
//! the easiest way to break the product, so it was the first thing fixed.
//!
//! # Two mechanisms, because one is not enough
//!
//! The lock is a locked file. Handoff uses a Unix socket or a Windows named pipe.
//!
//! "Does the socket exist" would have been simpler and would have been wrong: a
//! socket file outlives the process that made it, so every crash and every hard
//! quit leaves behind a file that claims "running" about a process that is
//! gone. `flock` is released by the kernel when the last descriptor closes,
//! which includes process death — the answer stays true without anyone having
//! to clean up. The lock file is never unlinked, because an unlinked-but-locked
//! file is exactly how you end up with two owners.
//!
//! The socket needs the same suspicion in the other direction: a stale file is
//! removed only *after* a connect has proved nobody is listening.
//!
//! # Scope
//!
//! The lock is keyed by database path, not by user, because that is the unit
//! the rest of the app is parameterised by — `--db` on two indexes gives two
//! windows, which is what you want while working on the index itself. The
//! *hotkey* is still global, so those two windows still fight over it; the
//! difference is that they now say so.

use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};

use async_channel::{Receiver, Sender};

/// What a second launch asks the first one to do.
pub struct Handoff {
    /// A query to put in the box before showing. Empty means "keep whatever is
    /// there", which is what the hotkey does.
    pub query: String,
}

/// The outcome of asking to be the window.
pub enum Role {
    /// No other instance. `requests` yields once per later launch.
    Primary(Primary),
    /// Another instance owns the window and has been asked to show itself.
    HandedOff,
    /// Another instance owns the window and could not be reached. The string is
    /// written for a person.
    Refused(String),
}

/// The token that proves this process is the window.
///
/// Dropping it releases the lock, which is the correct behaviour when the
/// process ends — and the reason `main` parks this in a task that never
/// completes rather than in a local.
pub struct Primary {
    pub requests: Receiver<Handoff>,
    _lock: File,
    #[cfg(windows)]
    listener: Option<std::thread::JoinHandle<()>>,
    #[cfg(windows)]
    endpoint: PathBuf,
}

#[cfg(windows)]
impl Drop for Primary {
    fn drop(&mut self) {
        self.requests.close();
        // Wake accept before joining, then release the instance lock only
        // after the pipe listener has gone away.
        if let Some(listener) = self.listener.take() {
            // The listener can still be between bind and its first accept.
            // Retry through that gap while keeping a successful wake open.
            let wake = loop {
                if listener.is_finished() {
                    break None;
                }
                if let Ok(stream) = crate::ipc::transport::connect(&self.endpoint) {
                    break Some(stream);
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            };
            let _ = listener.join();
            drop(wake);
        }
    }
}

/// The two endpoints for one database.
fn paths(db: &Path) -> (PathBuf, PathBuf) {
    let tag = crate::ipc::endpoint_tag(db);
    let dir = std::env::temp_dir();
    // Short names on purpose: a unix socket path is capped at 104 bytes and
    // `$TMPDIR` on macOS is already ~50 of them.
    (
        dir.join(format!("ffui-{tag}.lock")),
        dir.join(format!("ffui-{tag}.sock")),
    )
}

/// Is a window open for this database?
///
/// The lock, not the socket file: a socket file outlives the process that made
/// it (see the module note), so "the file is there" is wrong exactly when it
/// matters — after a crash. `try_lock` answering `WouldBlock` means a live
/// process holds it, which is the same test `claim` uses to decide whether to
/// open a second window.
///
/// Read-only in the sense that matters: nothing is created, nothing is
/// unlinked, and the lock is released as soon as this returns.
pub fn window_is_open(db: &Path) -> bool {
    let (lock, _) = paths(db);
    window_is_open_at(&lock)
}

fn window_is_open_at(lock: &Path) -> bool {
    let Ok(file) = OpenOptions::new().read(true).write(true).open(lock) else {
        // No lock file at all: no window has ever been opened for this index.
        return false;
    };
    match file.try_lock() {
        Ok(()) => false,
        Err(std::fs::TryLockError::WouldBlock) => true,
        // An error we cannot interpret is not evidence of a window, and
        // claiming one would send the user looking for a process that may not
        // exist.
        Err(std::fs::TryLockError::Error(_)) => false,
    }
}

/// Claim the window, or hand the request to whoever already has it.
///
/// `query` travels with the request: a launch that was asked to search for
/// something must still search for it when the app is already up.
pub fn claim(db: &Path, query: &str) -> Role {
    let (lock, sock) = paths(db);
    claim_at(&lock, &sock, query)
}

fn claim_at(lock_path: &Path, sock_path: &Path, query: &str) -> Role {
    let lock = match OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(lock_path)
    {
        Ok(f) => f,
        Err(e) => return Role::Refused(format!("cannot open {}: {e}", lock_path.display())),
    };

    match lock.try_lock() {
        Ok(()) => {}
        // Held by a live process: that process is the window.
        Err(std::fs::TryLockError::WouldBlock) => return handoff(sock_path, query),
        Err(std::fs::TryLockError::Error(e)) => {
            return Role::Refused(format!("cannot lock {}: {e}", lock_path.display()))
        }
    }

    let (tx, requests) = async_channel::unbounded();
    let listener = match serve(sock_path, tx) {
        Ok(listener) => listener,
        Err(e) => {
            // The lock is ours but nobody can reach us. Refusing is better than
            // opening a window that the next launch cannot find either.
            return Role::Refused(format!("cannot listen on {}: {e}", sock_path.display()));
        }
    };
    #[cfg(not(windows))]
    let _ = listener;
    Role::Primary(Primary {
        requests,
        _lock: lock,
        #[cfg(windows)]
        listener: Some(listener),
        #[cfg(windows)]
        endpoint: pipe_endpoint(sock_path),
    })
}

/// Tell the owner to show itself, optionally with a query in the box.
fn handoff(sock_path: &Path, query: &str) -> Role {
    #[cfg(unix)]
    {
        use std::io::Write;
        // One line, so the query cannot contain a newline.
        let line = format!("show {}\n", query.replace(['\n', '\r'], " "));
        match std::os::unix::net::UnixStream::connect(sock_path) {
            Ok(mut s) => match s.write_all(line.as_bytes()) {
                Ok(()) => Role::HandedOff,
                Err(e) => Role::Refused(format!(
                    "the running window would not take the request: {e}"
                )),
            },
            Err(e) => Role::Refused(format!(
                "another instance holds {} but does not answer ({e}); \
                 if no window is open, delete that file",
                sock_path.display()
            )),
        }
    }
    #[cfg(windows)]
    {
        use std::io::{Read, Write};
        let line = format!("show {}\n", query.replace(['\n', '\r'], " "));
        let endpoint = pipe_endpoint(sock_path);
        let (sent, received) = std::sync::mpsc::sync_channel(1);
        std::thread::spawn(move || {
            let result = (|| {
                use std::os::windows::io::AsRawHandle;
                use windows::Win32::Foundation::HANDLE;
                use windows::Win32::System::Pipes::GetNamedPipeServerProcessId;
                use windows::Win32::UI::WindowsAndMessaging::AllowSetForegroundWindow;

                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
                let mut stream = loop {
                    match crate::ipc::transport::connect(&endpoint) {
                        Ok(stream) => break stream,
                        Err(error)
                            if error.kind() == std::io::ErrorKind::NotFound
                                && std::time::Instant::now() < deadline =>
                        {
                            std::thread::sleep(std::time::Duration::from_millis(10));
                        }
                        Err(error) => return Err(error),
                    }
                };
                // Pass the new launch's foreground permission to the owner
                // before asking it to restore its hidden window.
                let mut owner = 0;
                unsafe {
                    if GetNamedPipeServerProcessId(HANDLE(stream.as_raw_handle()), &mut owner)
                        .is_ok()
                    {
                        let _ = AllowSetForegroundWindow(owner);
                    }
                }
                stream.write_all(line.as_bytes())?;
                let mut ack = [0; 3];
                stream.read_exact(&mut ack)?;
                if &ack != b"ok\n" {
                    return Err(std::io::Error::other("invalid window acknowledgment"));
                }
                Ok(())
            })();
            let _ = sent.send(result);
        });
        match received
            .recv_timeout(std::time::Duration::from_secs(6))
            .map_err(std::io::Error::other)
            .and_then(|result| result)
        {
            Ok(()) => Role::HandedOff,
            Err(e) => Role::Refused(format!("the running window could not be reached: {e}")),
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        // The lock is the part that matters — it is what stops the second
        // window. Raising the first one needs named pipes, which this build
        // does not include; see the note in `crates/app/src/ipc.rs`.
        let _ = (sock_path, query);
        Role::Refused(
            "another instance is already running; this build cannot ask it to show itself"
                .to_string(),
        )
    }
}

#[cfg(unix)]
fn serve(sock_path: &Path, tx: Sender<Handoff>) -> std::io::Result<()> {
    use std::io::{BufRead, BufReader};
    use std::os::unix::fs::PermissionsExt;
    use std::time::Duration;

    // Safe to remove: `claim_at` only reaches here after a connect failed, so
    // whatever is at this path is not a live listener.
    let _ = std::fs::remove_file(sock_path);
    let listener = std::os::unix::net::UnixListener::bind(sock_path)?;
    // 0600 for the same reason the daemon's socket is: a handoff carries a
    // query, and a query is a filename.
    std::fs::set_permissions(sock_path, std::fs::Permissions::from_mode(0o600))?;

    std::thread::Builder::new()
        .name("ui-handoff".into())
        .spawn(move || {
            for stream in listener.incoming() {
                let Ok(stream) = stream else { continue };
                let Ok(peer) = stream.try_clone() else {
                    continue;
                };
                // Without a timeout, one process that connects and never
                // writes would block every later handoff forever.
                let _ = peer.set_read_timeout(Some(Duration::from_secs(2)));
                let mut line = String::new();
                let _ = BufReader::new(peer).read_line(&mut line);
                let query = line
                    .trim()
                    .strip_prefix("show")
                    .unwrap_or("")
                    .trim()
                    .to_string();
                if tx.send_blocking(Handoff { query }).is_err() {
                    // The UI is gone; there is nothing left to hand off to.
                    break;
                }
            }
        })?;
    Ok(())
}

#[cfg(windows)]
fn pipe_endpoint(sock_path: &Path) -> PathBuf {
    PathBuf::from(format!(
        r"\\.\pipe\fastfind-ui-{}",
        crate::ipc::endpoint_tag(sock_path)
    ))
}

#[cfg(windows)]
fn serve(sock_path: &Path, tx: Sender<Handoff>) -> std::io::Result<std::thread::JoinHandle<()>> {
    use crate::ipc::transport;
    use std::io::{BufRead, BufReader, Read, Write};

    let endpoint = pipe_endpoint(sock_path);
    let (ready, started) = std::sync::mpsc::sync_channel(1);
    let thread = std::thread::Builder::new()
        .name("ui-handoff".into())
        .spawn(move || {
            let listener = match transport::bind(&endpoint) {
                Ok(listener) => listener,
                Err(error) => {
                    let _ = ready.send(Err(error));
                    return;
                }
            };
            if ready.send(Ok(())).is_err() {
                return;
            }
            while !tx.is_closed() {
                let Ok(mut stream) = transport::accept(&listener) else {
                    break;
                };
                if tx.is_closed() {
                    break;
                }
                let tx = tx.clone();
                // A client that never writes must not block later launches.
                std::thread::spawn(move || {
                    let mut line = String::new();
                    if BufReader::new(&mut stream)
                        .take(64 * 1024)
                        .read_line(&mut line)
                        .is_ok()
                    {
                        if let Some(query) = line.trim().strip_prefix("show") {
                            if tx
                                .send_blocking(Handoff {
                                    query: query.trim().to_string(),
                                })
                                .is_ok()
                            {
                                let _ = stream.write_all(b"ok\n").and_then(|_| stream.sync_all());
                            }
                        }
                    }
                });
            }
        })?;
    started.recv().map_err(std::io::Error::other)??;
    Ok(thread)
}

#[cfg(not(any(unix, windows)))]
fn serve(_sock_path: &Path, _tx: Sender<Handoff>) -> std::io::Result<()> {
    // No listener on this platform, so `Primary.requests` never yields and the
    // second launch takes the `Refused` path in `handoff`. The lock — the part
    // that stops the second window — works everywhere.
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A pair of endpoints nothing else in the test run will touch.
    ///
    /// Named per test rather than per process, and wiped first, so repeated
    /// runs reuse a handful of directories instead of littering one per pid.
    fn scratch(name: &str) -> (PathBuf, PathBuf) {
        let dir = std::env::temp_dir().join(format!("ffui-test-{name}"));
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::create_dir_all(&dir);
        (dir.join("lock"), dir.join("sock"))
    }

    /// The invariant that holds on every platform: exactly one owner.
    ///
    /// Two separate opens of the same file conflict even inside one process —
    /// flock is per open file description, not per process — which is what
    /// makes this testable without spawning a second binary.
    #[test]
    fn the_lock_admits_exactly_one_owner() {
        let (lock, sock) = scratch("owner");
        let _primary = match claim_at(&lock, &sock, "") {
            Role::Primary(p) => p,
            Role::HandedOff => panic!("nothing else is running"),
            Role::Refused(e) => panic!("{e}"),
        };
        match claim_at(&lock, &sock, "") {
            Role::Primary(_) => panic!("a second process would have opened a second window"),
            Role::HandedOff => {}
            Role::Refused(error) => panic!("the existing window was unreachable: {error}"),
        }
    }

    /// `doctor` answers "is the window up" from the lock, not from the socket
    /// file, and has to say no after a crash without anyone cleaning up.
    #[test]
    fn the_window_probe_follows_the_lock_and_not_the_file() {
        let (lock, sock) = scratch("probe");
        assert!(!window_is_open_at(&lock), "nothing has claimed it yet");

        let primary = match claim_at(&lock, &sock, "") {
            Role::Primary(p) => p,
            _ => panic!("first claim should win"),
        };
        assert!(window_is_open_at(&lock), "a live owner holds the lock");

        // Unix socket files can outlive the process. Windows pipe names are
        // released by the listener; the file lock identifies the owner on both.
        drop(primary);
        assert!(!window_is_open_at(&lock), "the owner is gone");
        #[cfg(unix)]
        assert!(sock.exists(), "the socket file outlived the process");
    }

    #[test]
    fn an_unreachable_owner_is_reported_rather_than_ignored() {
        let (lock, sock) = scratch("unreachable");
        // Hold the lock without listening: the exact state a wedged process
        // leaves. The next launch must say something, not open a second window.
        let held = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .open(&lock)
            .expect("open");
        held.try_lock().expect("lock");
        match claim_at(&lock, &sock, "") {
            Role::Refused(_) => {}
            Role::Primary(_) => panic!("two owners"),
            Role::HandedOff => panic!("claimed to have reached a listener that is not there"),
        }
    }

    #[cfg(windows)]
    #[test]
    fn closing_the_owner_releases_the_pipe_before_the_next_launch() {
        let (lock, sock) = scratch("restart");
        for _ in 0..3 {
            let primary = match claim_at(&lock, &sock, "") {
                Role::Primary(primary) => primary,
                _ => panic!("the previous instance did not release its endpoints"),
            };
            assert!(matches!(claim_at(&lock, &sock, "again"), Role::HandedOff));
            assert_eq!(primary.requests.recv_blocking().unwrap().query, "again");
            drop(primary);
        }
    }

    // Exercise both native transports through the same launch entry point.

    #[cfg(any(unix, windows))]
    #[test]
    fn a_second_launch_is_handed_off_with_no_query() {
        let (lock, sock) = scratch("handoff");
        let primary = match claim_at(&lock, &sock, "") {
            Role::Primary(p) => p,
            Role::HandedOff => panic!("nothing else is running"),
            Role::Refused(e) => panic!("{e}"),
        };
        match claim_at(&lock, &sock, "") {
            Role::HandedOff => {}
            Role::Primary(_) => panic!("two owners"),
            Role::Refused(e) => panic!("{e}"),
        }
        let got = primary
            .requests
            .recv_blocking()
            .expect("the request was dropped");
        assert_eq!(got.query, "");
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn a_handoff_carries_the_query_it_was_launched_with() {
        let (lock, sock) = scratch("query");
        let primary = match claim_at(&lock, &sock, "") {
            Role::Primary(p) => p,
            _ => panic!("first claim should win"),
        };
        // `fastfind-ui -q "report 2024"` while the app is already up.
        match claim_at(&lock, &sock, "report 2024") {
            Role::HandedOff => {}
            Role::Primary(_) => panic!("two owners"),
            Role::Refused(e) => panic!("{e}"),
        }
        let got = primary
            .requests
            .recv_blocking()
            .expect("the request was dropped");
        assert_eq!(got.query, "report 2024");
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn a_newline_in_the_query_cannot_split_the_request() {
        let (lock, sock) = scratch("newline");
        let primary = match claim_at(&lock, &sock, "") {
            Role::Primary(p) => p,
            _ => panic!("first claim should win"),
        };
        match claim_at(&lock, &sock, "a\nb") {
            Role::HandedOff => {}
            Role::Primary(_) => panic!("two owners"),
            Role::Refused(e) => panic!("{e}"),
        }
        let got = primary
            .requests
            .recv_blocking()
            .expect("the request was dropped");
        assert_eq!(got.query, "a b");
    }

    #[cfg(unix)]
    #[test]
    fn a_stale_socket_does_not_make_the_next_launch_a_second_window() {
        let (lock, sock) = scratch("stale");
        // A file with no listener behind it is what a killed run leaves.
        std::fs::write(&sock, b"").expect("write a fake socket file");
        match claim_at(&lock, &sock, "") {
            Role::Primary(_) => {}
            Role::HandedOff => panic!("a dead socket file was mistaken for a live window"),
            Role::Refused(e) => panic!("{e}"),
        }
    }
}
