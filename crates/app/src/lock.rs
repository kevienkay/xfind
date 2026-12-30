//! One writer at a time, per volume.
//!
//! The bug this exists for: `fastfind index /` succeeds while the daemon is
//! running, and then the daemon writes its in-memory tree back over the new
//! snapshot on its next save tick — ten seconds later, silently. `built_at` went
//! B1 → B2 → B1. A rebuild that reports success and is then undone is worse than
//! one that refuses, because the rebuild is what every error message in this
//! project tells the user to run.
//!
//! Comparing a generation number before saving would only narrow the window: the
//! daemon would still be holding a tree that no longer matches the file, and it
//! would still be the one that decides. A lock is the only mechanism that
//! answers the question the two processes actually disagree about — *who is
//! allowed to write this file* — before either of them starts.
//!
//! It is also what makes two daemons impossible rather than merely unlikely.
//! The IPC endpoint already rejects a second one, but only after both have
//! resumed and written; the lock is taken before either touches the snapshot.
//!
//! `std::fs::File::try_lock` is advisory and per open file description, which is
//! exactly the semantics wanted: it is not inherited by children, it is released
//! when the process dies for any reason, and there is no stale-lock problem to
//! clean up.

use std::fmt;
use std::fs::{File, OpenOptions, TryLockError};
use std::io::Read;
use std::path::{Path, PathBuf};

/// The lock file's name inside `<volume>/native-index/`.
pub const LOCK_FILE: &str = "lock";

/// Who holds it, as `"<pid> <command>"`.
///
/// A second file, which is not the obvious design and is here for one reason:
/// on Windows `try_lock` takes a `LockFileEx` on the *whole* file, and a read of
/// a locked range fails — so the pid cannot live in the file it describes. The
/// first Windows CI run of this module is how that was found; on unix a second
/// open would have read the text happily, so nothing local could have caught it.
///
/// A stale `lock.pid` is harmless: it is only read while `lock` is held, and the
/// process that holds `lock` wrote it on the way in.
const HOLDER_FILE: &str = "lock.pid";

/// A held claim on one volume's native index. Dropping it releases the lock.
#[derive(Debug)]
pub struct VolumeLock {
    /// Held only to keep the lock: closing it releases the claim.
    _file: File,
    path: PathBuf,
}

#[derive(Debug)]
pub enum LockError {
    /// Someone else holds it. `pid` is what that process wrote, when it got as
    /// far as writing one — a process that died between locking and writing
    /// leaves the field empty, and it can only be empty while the lock is held
    /// for the microseconds in between.
    Busy {
        path: PathBuf,
        holder: Option<Holder>,
    },
    Io(std::io::Error),
}

/// Who wrote the lock file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Holder {
    pub pid: u32,
    /// `argv[0]`'s file name. Enough to tell `fastfind serve` from `fastfind
    /// index`, which is the whole point of printing it.
    pub command: Option<String>,
}

impl fmt::Display for LockError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            LockError::Busy { holder, .. } => {
                write!(f, "the index is being written by ")?;
                match holder {
                    Some(Holder {
                        pid,
                        command: Some(c),
                    }) => write!(f, "`{c}` (pid {pid})")?,
                    Some(Holder { pid, command: None }) => write!(f, "pid {pid}")?,
                    None => write!(f, "another process")?,
                }
                // The daemon is the likely holder and the only one a user
                // starts without meaning to, so name the way out of it.
                write!(
                    f,
                    "\n  if that is the daemon, quit it (menu bar → Quit) and run this again"
                )
            }
            LockError::Io(e) => write!(f, "cannot lock the index: {e}"),
        }
    }
}

impl std::error::Error for LockError {}

impl VolumeLock {
    /// Take the lock for the volume whose `native-index` directory is
    /// `native_dir`. Never blocks: the caller is a command that should say what
    /// it found rather than hang.
    pub fn acquire(native_dir: &Path) -> Result<Self, LockError> {
        std::fs::create_dir_all(native_dir).map_err(LockError::Io)?;
        let path = native_dir.join(LOCK_FILE);
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)
            .map_err(LockError::Io)?;

        try_lock(&file, &path, native_dir)?;

        // Say who we are, for the message the next process will print. Failure
        // here is not worth failing the command over: the lock is already held,
        // and the only loss is a less specific message.
        let _ = std::fs::write(
            native_dir.join(HOLDER_FILE),
            format!("{} {}", std::process::id(), command_name()),
        );

        Ok(Self { _file: file, path })
    }

    /// Check for a writer without creating a lock file or changing its owner.
    pub fn check_available(native_dir: &Path) -> Result<(), LockError> {
        let path = native_dir.join(LOCK_FILE);
        match OpenOptions::new().read(true).write(true).open(&path) {
            Ok(file) => try_lock(&file, &path, native_dir),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(LockError::Io(e)),
        }
    }

    /// Where the lock lives. For tests and for messages that want the path.
    pub fn path(&self) -> &Path {
        &self.path
    }
}

fn try_lock(file: &File, path: &Path, native_dir: &Path) -> Result<(), LockError> {
    match file.try_lock() {
        Ok(()) => Ok(()),
        Err(TryLockError::WouldBlock) => Err(LockError::Busy {
            path: path.to_path_buf(),
            holder: read_holder(&native_dir.join(HOLDER_FILE)),
        }),
        Err(TryLockError::Error(e)) => Err(LockError::Io(e)),
    }
}

/// `fastfind serve`, from `argv`. The subcommand is the part that matters: every
/// writer in this project is the same binary, so the file name alone would say
/// "fastfind" and leave the reader to guess which invocation to quit.
fn command_name() -> String {
    let mut args = std::env::args();
    let exe = args
        .next()
        .map(|a| {
            Path::new(&a)
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or(a)
        })
        .unwrap_or_else(|| "unknown".into());
    match args.next() {
        Some(sub) if !sub.starts_with('-') => format!("{exe} {sub}"),
        _ => exe,
    }
}

fn read_holder(path: &Path) -> Option<Holder> {
    let mut f = File::open(path).ok()?;
    let mut s = String::new();
    f.read_to_string(&mut s).ok()?;
    let mut it = s.split_whitespace();
    let pid = it.next()?.parse().ok()?;
    // Everything after the pid, because the command is `fastfind serve` — two
    // words — and taking only one of them is the difference between naming the
    // process to quit and naming the binary.
    let command: Vec<&str> = it.collect();
    let command = if command.is_empty() {
        None
    } else {
        Some(command.join(" "))
    };
    Some(Holder { pid, command })
}

#[cfg(test)]
mod tests {
    use super::*;

    // One thing to know before adding a test to this binary: **do not spawn a
    // process here.** `Command::output()` forks, fork copies every open file
    // descriptor, and a copy keeps an `flock` alive until the child execs — so
    // while any test is starting a subprocess, every lock in this binary looks
    // held to the tests running beside it. The failures are exactly the two
    // below, in the "still busy after it was dropped" direction, and they were
    // 8 for 8 runs with one spawning test added and 0 for 8 without it. Put
    // the spawn in an integration test, where it gets its own process.
    fn tmp(name: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!("ff-lock-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    #[test]
    fn a_second_acquire_is_refused_while_the_first_is_held() {
        let dir = tmp("busy");
        let first = VolumeLock::acquire(&dir).expect("first acquire");
        let second = VolumeLock::acquire(&dir);
        match second {
            Err(LockError::Busy { holder, .. }) => {
                // Our own pid: the two handles are in one process, but they are
                // different open file descriptions, so `flock` treats them the
                // way it would treat two processes. That is the property the
                // daemon and the CLI rely on.
                let holder = holder.expect("the holder wrote its pid");
                assert_eq!(holder.pid, std::process::id());
            }
            other => panic!("expected Busy, got {other:?}"),
        }
        drop(first);
    }

    #[test]
    fn dropping_the_lock_lets_the_next_one_in() {
        let dir = tmp("released");
        {
            let _held = VolumeLock::acquire(&dir).expect("first acquire");
        }
        let again = VolumeLock::acquire(&dir).expect("after release");
        // And the file is reused, not duplicated.
        assert_eq!(again.path(), dir.join(LOCK_FILE));
    }

    #[test]
    fn the_busy_message_names_the_process_that_holds_it() {
        let dir = tmp("message");
        let _held = VolumeLock::acquire(&dir).unwrap();
        let e = VolumeLock::acquire(&dir).unwrap_err();
        let text = e.to_string();
        assert!(text.contains(&std::process::id().to_string()), "{text}");
        assert!(text.contains("quit it"), "{text}");
    }
}
