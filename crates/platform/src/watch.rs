//! Filesystem change notification.
//!
//! The backend contract is deliberately dumb: give me the *paths* that changed.
//! It does not interpret renames, and it does not know about inodes. That is on
//! purpose — see `Watch::recv_batch` and the caller in the CLI, which resolves
//! each path by stat-ing it:
//!
//! * path exists  → upsert (the FRN makes a rename a no-op update, not a
//!   delete + insert, so a rename needs no special handling at all)
//! * path missing → resolve `(parent, name)` through the index, then tombstone
//!
//! This "reconcile a path" model is what makes the pipeline robust: macOS
//! FSEvents coalesces events, inotify duplicates them, and both report rename
//! halves inconsistently. Stat-ing the end state is immune to all of it.
//!
//! Platform backends underneath: FSEvents (macOS), ReadDirectoryChangesW
//! (Windows), inotify (Linux).

use std::path::{Path, PathBuf};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};

use notify::{Config, Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher};

/// A live watch registration. Dropping it stops the events.
pub struct Watch {
    // Kept alive purely for its side effect: dropping the watcher unregisters.
    _watcher: RecommendedWatcher,
    rx: Receiver<PathBuf>,
}

impl Watch {
    /// Block until something happens, then keep collecting until the filesystem
    /// goes quiet for `quiet` (or `max` elapses).
    ///
    /// Debouncing is not an optimisation here, it is a correctness requirement:
    /// writing one file emits create + modify + chmod on some platforms, and a
    /// `mkdir -p a/b/c` emits events in an order nobody guarantees.
    ///
    /// Returns `None` when `first_timeout` expires or the channel closes.
    pub fn recv_batch(
        &self,
        first_timeout: Option<Duration>,
        quiet: Duration,
        max: Duration,
    ) -> Option<Vec<PathBuf>> {
        let first = match first_timeout {
            Some(t) => self.rx.recv_timeout(t).ok()?,
            None => self.rx.recv().ok()?,
        };
        let started = Instant::now();
        let mut out = vec![first];
        loop {
            if started.elapsed() >= max {
                break;
            }
            let left = max.saturating_sub(started.elapsed());
            match self.rx.recv_timeout(quiet.min(left)) {
                Ok(p) => out.push(p),
                Err(RecvTimeoutError::Timeout) => break,
                Err(RecvTimeoutError::Disconnected) => break,
            }
        }
        // Deduplicate: the same file usually produces several events.
        out.sort();
        out.dedup();
        Some(out)
    }
}

/// Watch `root` recursively.
pub fn watch(root: &Path) -> notify::Result<Watch> {
    let (tx, rx) = channel();
    let mut watcher = RecommendedWatcher::new(
        move |res: notify::Result<Event>| {
            let Ok(ev) = res else { return };
            // Access events are noise: every `stat` we do ourselves would
            // otherwise feed back into the pipeline.
            if matches!(ev.kind, EventKind::Access(_)) {
                return;
            }
            for p in ev.paths {
                let _ = tx.send(p);
            }
        },
        Config::default(),
    )?;
    watcher.watch(root, RecursiveMode::Recursive)?;
    Ok(Watch {
        _watcher: watcher,
        rx,
    })
}

/// Number of pending events without blocking. Used to report back-pressure.
impl Watch {
    #[allow(dead_code)]
    pub fn pending(&self) -> usize {
        self.rx.try_iter().count()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn sees_a_created_file() {
        let base = std::env::temp_dir().join(format!("ff-watch-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();

        let w = watch(&base).expect("watch");
        // Registration is not instantaneous on every platform.
        std::thread::sleep(Duration::from_millis(150));
        fs::write(base.join("hello.txt"), b"hi").unwrap();

        let batch = w
            .recv_batch(
                Some(Duration::from_secs(5)),
                Duration::from_millis(120),
                Duration::from_millis(400),
            )
            .expect("an event");
        assert!(
            batch.iter().any(|p| p.ends_with("hello.txt")),
            "batch was {batch:?}"
        );

        let _ = fs::remove_dir_all(&base);
    }
}
