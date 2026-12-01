//! macOS / Linux backend.
//!
//! Initial scan: `readdir` walk (see [`crate::walk`]), identity from `st_ino`.
//! That already gives rename/move stability, which is the property that matters
//! most for index correctness.
//!
//! Incremental updates are **not** implemented here yet, and this is the honest
//! architectural difference from Windows:
//!
//! * macOS `FSEvents` is a *directory-level* "something under here changed"
//!   stream. It does not tell you which file, so the correct response is
//!   re-scanning the affected subtree and reconciling — not replaying events.
//!   That is why `docs/PHASE0.md` refuses to promise "Everything-class" on macOS.
//! * Linux `inotify` is per-watch, which means you must register every
//!   directory, and the watch limit (`fs.inotify.max_user_watches`) is a hard
//!   ceiling that a 10M-file tree will hit.
//!
//! Both are Phase 4. Until then, macOS/Linux get a fast *cold* index and a
//! manual `fastfind index` refresh.

pub use crate::walk::scan;

/// FSEvents / inotify integration point (Phase 4).
///
/// Signature is fixed now so the core can be written against it later:
/// a reconcile-style batch, not an event-by-event replay.
pub trait ChangeSource {
    /// Block until changes are available, then return the directories that need
    /// reconciling.
    fn next_batch(&mut self) -> std::io::Result<Vec<std::path::PathBuf>>;
}
