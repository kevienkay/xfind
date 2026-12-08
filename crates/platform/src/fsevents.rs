//! Replaying the FSEvents journal: what changed while the process was not
//! running.
//!
//! # Why this exists
//!
//! The pruned walk in `walk.rs` is O(directories), and it is O(directories)
//! *cold*: 444,642 directories on a whole-disk index, 33 µs each, 16.4 seconds,
//! every single start. It has to be, because a directory's mtime is the only
//! evidence that something inside it changed, so every directory must be
//! stat-ed to find the few that did.
//!
//! macOS keeps a journal of changes (`fseventsd`), keyed by a monotonically
//! increasing event id. Asking for "everything after id N" returns the paths
//! that changed, which turns the same problem into O(changes): 16.4 s → the
//! cost of stat-ing a few hundred paths. Windows has the same thing and the
//! same design (`usn.rs`, `Strategy::Journal`); this is the macOS half.
//!
//! # What is trusted, and what is not
//!
//! The journal is a bounded ring. When it drops events — the database was
//! purged, the volume was unmounted and remounted, the machine was off long
//! enough, the client fell behind — FSEvents *says so*, per event, with
//! `MustScanSubDirs` / `UserDropped` / `KernelDropped`. A replay that reports
//! any of those is not a partial answer, it is no answer: the caller must walk.
//!
//! That is why [`Replay::untrusted`] exists and why it is a `Some` rather than
//! a silent fallback. A quiet fallback is how the mount-point bug (§4.5) stayed
//! invisible for a week: the index was rebuilt every start and nothing said why.
//!
//! # Why raw FFI
//!
//! The alternative is `objc2-core-services`, two more crates and two more
//! version lines for four functions and one callback. This crate's dependencies
//! are `notify` and `libc`; FSEvents is a C API in CoreServices, and the
//! declaration below is the whole of what is needed. The unsafe blocks are
//! small and each says what makes it sound.

#![cfg(target_os = "macos")]

use std::ffi::{c_char, c_void, CStr};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{channel, RecvTimeoutError, Sender};
use std::sync::Mutex;
use std::time::{Duration, Instant};

// ------------------------------------------------------------ constants ----

/// `kFSEventStreamCreateFlagFileEvents`: report the file, not just its
/// directory. Without this every event is "something in this directory
/// changed", and the caller would have to `readdir` to find out what.
const CREATE_FILE_EVENTS: u32 = 0x0000_0010;
/// `kFSEventStreamCreateFlagWatchRoot`: report the root being moved or deleted.
const CREATE_WATCH_ROOT: u32 = 0x0000_0004;
/// `kFSEventStreamCreateFlagNoDefer`: deliver without waiting out the latency.
const CREATE_NO_DEFER: u32 = 0x0000_0002;

const EVENT_MUST_SCAN_SUBDIRS: u32 = 0x0000_0001;
const EVENT_USER_DROPPED: u32 = 0x0000_0002;
const EVENT_KERNEL_DROPPED: u32 = 0x0000_0004;
const EVENT_IDS_WRAPPED: u32 = 0x0000_0008;
const EVENT_HISTORY_DONE: u32 = 0x0000_0010;
const EVENT_ROOT_CHANGED: u32 = 0x0000_0020;

/// Everything that means "this replay cannot be trusted to be complete".
const UNTRUSTWORTHY: u32 = EVENT_MUST_SCAN_SUBDIRS
    | EVENT_USER_DROPPED
    | EVENT_KERNEL_DROPPED
    | EVENT_IDS_WRAPPED
    | EVENT_ROOT_CHANGED;

/// `kCFStringEncodingUTF8`.
const CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;

// ------------------------------------------------------------------ ffi ----

type CFAllocatorRef = *const c_void;
type CFArrayRef = *const c_void;
type CFStringRef = *const c_void;
type CFIndex = isize;
type FSEventStreamRef = *const c_void;
type FSEventStreamEventId = u64;
type FSEventStreamEventFlags = u32;

/// `FSEventStreamContext`, with the three callbacks left null.
///
/// Null `retain`/`release` means the framework does not own `info`, so the box
/// it points at must outlive the stream — which is exactly how it is used here:
/// created before `FSEventStreamCreate`, dropped after `FSEventStreamRelease`.
#[repr(C)]
struct FSEventStreamContext {
    version: CFIndex,
    info: *mut c_void,
    retain: *const c_void,
    release: *const c_void,
    copy_description: *const c_void,
}

type Callback = extern "C" fn(
    FSEventStreamRef,
    *mut c_void,
    usize,
    *mut c_void,
    *const FSEventStreamEventFlags,
    *const FSEventStreamEventId,
);

#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    fn CFStringCreateWithBytes(
        alloc: CFAllocatorRef,
        bytes: *const u8,
        len: CFIndex,
        encoding: u32,
        external: u8,
    ) -> CFStringRef;
    /// With null `callbacks` the array stores the pointers without retaining
    /// them, so the strings must outlive it — see `replay`.
    fn CFArrayCreate(
        alloc: CFAllocatorRef,
        values: *const CFStringRef,
        count: CFIndex,
        callbacks: *const c_void,
    ) -> CFArrayRef;
    fn CFRelease(cf: *const c_void);
}

#[link(name = "CoreServices", kind = "framework")]
extern "C" {
    fn FSEventStreamCreate(
        alloc: CFAllocatorRef,
        callback: Callback,
        context: *const FSEventStreamContext,
        paths: CFArrayRef,
        since: FSEventStreamEventId,
        latency: f64,
        flags: u32,
    ) -> FSEventStreamRef;
    fn FSEventStreamSetDispatchQueue(stream: FSEventStreamRef, queue: *mut c_void);
    fn FSEventStreamStart(stream: FSEventStreamRef) -> u8;
    fn FSEventStreamStop(stream: FSEventStreamRef);
    fn FSEventStreamInvalidate(stream: FSEventStreamRef);
    fn FSEventStreamRelease(stream: FSEventStreamRef);
    fn FSEventsGetCurrentEventId() -> FSEventStreamEventId;
}

extern "C" {
    fn dispatch_queue_create(label: *const c_char, attr: *const c_void) -> *mut c_void;
    fn dispatch_release(obj: *mut c_void);
    fn dispatch_sync_f(queue: *mut c_void, context: *mut c_void, work: extern "C" fn(*mut c_void));
}

/// The work item `dispatch_sync_f` needs in order to be a barrier.
extern "C" fn nothing(_: *mut c_void) {}

// ------------------------------------------------------------- the API ----

/// What one replay found.
pub struct Replay {
    /// Paths that changed, in event order, possibly with duplicates.
    pub paths: Vec<PathBuf>,
    /// The highest event id actually seen.
    ///
    /// This is the value to persist — not `FSEventStreamGetLatestEventId`,
    /// which can have advanced past events this replay did not deliver. Saving
    /// a later id would skip them forever.
    pub last_event_id: u64,
    /// Why the replay is incomplete, if it is. `Some` means "walk instead".
    pub untrusted: Option<String>,
    /// Events seen, before de-duplication. Reported so a caller can tell
    /// "nothing changed" from "nothing was replayed".
    pub events: usize,
}

/// The id of the newest event on the volume right now.
///
/// Taken *before* a build, and stored, this is the marker a later replay starts
/// from. Taken before a mutation in a test, it is the marker that mutation must
/// appear after.
pub fn current_event_id() -> u64 {
    unsafe { FSEventsGetCurrentEventId() }
}

/// How long to wait between passes while `fseventsd` catches up.
///
/// Measured, not guessed: twenty writes in a burst, replayed in a loop, showed
/// eighteen paths at 13.7 ms and all twenty at 29.8 ms. The journal is written
/// by `fseventsd` *after* the change, and a pass ends at `HistoryDone`, which
/// means "the end of what is written" rather than "the end of what happened".
const SETTLE_POLL: Duration = Duration::from_millis(15);

/// How many extra passes a replay will spend waiting for `fseventsd`.
///
/// The gap these close was found by CI, not by reading the docs: six writes and a
/// rename issued immediately before a replay delivered two of them. The marker
/// was correct — the next replay found the rest — but this one had already
/// reported "here is what changed", and a prefix of the changes is
/// indistinguishable from all of them.
///
/// What it costs, measured on `/` with the loop and without it: a replay 200 ids
/// behind is 7.5 ms → 52 ms, 5,000 behind is 16.7 ms → 54 ms, 50,000 behind is
/// 139 ms → 311 ms. Each extra pass re-reads the journal from the last matching
/// id, because the stream's own cursor is not observable — so the price is one
/// more scan, paid only while a pass is still turning up paths. A replay that
/// finds nothing costs what it always did.
///
/// Six rounds is a ceiling, not a target: the loop stops as soon as a pass comes
/// back empty, which is normally the second one. A machine writing fast enough to
/// outlast it still gets a correct marker, so the next catch-up collects the
/// remainder; what it must not get is a silent prefix.
///
/// There is no cheaper signal. `FSEventStreamGetLatestEventId` was the obvious
/// candidate and does not work: it counts only the events the path filter let
/// through, so it sits at the last delivered id and never shows the gap.
const SETTLE_ROUNDS: u32 = 6;

/// One pass over the journal: a stream at `since`, read to `HistoryDone`.
struct Pass {
    paths: Vec<PathBuf>,
    /// The highest id delivered. This, and only this, may be persisted.
    last_event_id: u64,
    events: usize,
    untrusted: Option<String>,
}

/// Replay everything that happened under `root` after `since`.
///
/// `timeout` bounds the whole replay: a machine that was off for a month has a
/// month of events, and a launcher may not spend a minute reading them. On
/// timeout the replay is reported as untrusted, which sends the caller to the
/// walk — slow, but correct, and the next checkpoint starts from a fresh id.
pub fn replay(root: &Path, since: u64, timeout: Duration) -> Replay {
    let mut out = Replay {
        paths: Vec::new(),
        last_event_id: since,
        untrusted: None,
        events: 0,
    };

    // The root must be stat-able and be a directory: an unmounted volume would
    // otherwise replay an empty journal and look like "nothing changed".
    let root_dev = match std::fs::symlink_metadata(root) {
        Ok(md) => {
            use std::os::unix::fs::MetadataExt;
            md.dev()
        }
        Err(e) => {
            out.untrusted = Some(format!("cannot stat the root: {e}"));
            return out;
        }
    };

    // A marker ahead of the journal is not "nothing changed" — it is a journal
    // that was reset, or a checkpoint from a volume that is not this one.
    // FSEvents answers a future id with an immediate `HistoryDone` and no
    // events, which would read as a clean, empty replay; this test caught
    // exactly that. Zero is the other end: `sinceWhen = 0` means "every
    // directory since the beginning of time", which is never what a caller
    // wants and always means there is no usable checkpoint.
    let current = current_event_id();
    if since == 0 {
        out.untrusted = Some("no checkpoint event id to replay from".into());
        return out;
    }
    if since > current {
        out.untrusted = Some(format!(
            "the checkpoint's event id {since} is ahead of the journal's {current}"
        ));
        return out;
    }

    let deadline = Instant::now() + timeout;
    // What the journal looked like when the replay began: the settle loop only
    // waits for activity that arrived after this point.
    let began = current;
    let mut cursor = since;
    let mut rounds = 0;
    loop {
        let pass = one_pass(root, cursor, deadline, timeout);
        out.events += pass.events;
        out.last_event_id = out.last_event_id.max(pass.last_event_id);
        // `HistoryDone` says the stream reached the end of what `fseventsd` has
        // written. Whether the pass found anything is the only signal that more
        // may still be on its way — so a quiet pass ends the replay, and a pass
        // that found paths is worth repeating after a pause.
        let found = !pass.paths.is_empty();
        out.paths.extend(pass.paths);
        if let Some(why) = pass.untrusted {
            out.untrusted = Some(why);
            break;
        }
        // Restart from the last *delivered* id. Starting behind it is safe —
        // reconciling a path twice is a no-op — but starting ahead would skip
        // the events in between, which is the one mistake that cannot be undone.
        cursor = out.last_event_id;
        if !found {
            // Nothing reached the journal in time for this pass. If nothing at
            // all was generated since the replay began, that is the answer and
            // the loop is done. If ids did move, the changes are still in
            // `fseventsd` and one more look is worth fifteen milliseconds —
            // "nothing changed" for a burst written a moment ago is exactly the
            // failure this loop exists to prevent.
            if rounds > 0 || current_event_id() == began {
                break;
            }
        }
        rounds += 1;
        if rounds >= SETTLE_ROUNDS || Instant::now() >= deadline {
            break;
        }
        std::thread::sleep(SETTLE_POLL);
    }

    // A replay is a whole volume's history; `/System/Volumes/Data` is a second
    // view of files that are already indexed under `/Users`, and `/Volumes/x`
    // belongs to someone else's numbering space. `walk.rs` refuses to descend
    // into both for the same reason, and the events arrive here without that
    // filter — so apply it, once, before anything stats these paths.
    out.paths.retain(|p| {
        if is_alternate_view(p) {
            return false;
        }
        match std::fs::symlink_metadata(p) {
            Ok(md) => {
                use std::os::unix::fs::MetadataExt;
                md.dev() == root_dev
            }
            // Gone already: that is a deletion event, and the caller resolves
            // it through the index. Keep it.
            Err(_) => true,
        }
    });
    out.paths.sort();
    out.paths.dedup();
    out
}

/// One stream, from `since` to `HistoryDone`, then torn down.
///
/// Separate from [`replay`] because the stream has to be created and released in
/// one place (see [`create_stream`]) and because a replay may need more than one
/// of them.
fn one_pass(root: &Path, since: u64, deadline: Instant, timeout: Duration) -> Pass {
    let mut out = Pass {
        paths: Vec::new(),
        last_event_id: since,
        events: 0,
        untrusted: None,
    };

    let (tx, rx) = channel::<Msg>();
    let sink = Box::into_raw(Box::new(Sink { tx: Mutex::new(tx) }));

    // SAFETY: every pointer below is either from a C constructor whose failure
    // is checked, or the boxed sink, which outlives the stream (it is reclaimed
    // after `FSEventStreamRelease`).
    unsafe {
        let ctx = FSEventStreamContext {
            version: 0,
            info: sink as *mut c_void,
            retain: std::ptr::null(),
            release: std::ptr::null(),
            copy_description: std::ptr::null(),
        };
        let stream = create_stream(root, since, &ctx);
        if stream.is_null() {
            drop(Box::from_raw(sink));
            out.untrusted = Some("FSEventStreamCreate failed".into());
            return out;
        }

        let label = c"dev.fastfind.fsevents";
        let queue = dispatch_queue_create(label.as_ptr(), std::ptr::null());
        FSEventStreamSetDispatchQueue(stream, queue);
        if FSEventStreamStart(stream) == 0 {
            FSEventStreamInvalidate(stream);
            FSEventStreamRelease(stream);
            dispatch_release(queue);
            drop(Box::from_raw(sink));
            out.untrusted = Some("FSEventStreamStart failed".into());
            return out;
        }

        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                // Not an error: a big replay is exactly the case the walk
                // handles, and a partial list would be a lie.
                out.untrusted = Some(format!(
                    "the journal replay did not finish in {} ms",
                    timeout.as_millis()
                ));
                break;
            }
            match rx.recv_timeout(left) {
                Ok(msg) => {
                    out.events += 1;
                    out.last_event_id = out.last_event_id.max(msg.id);
                    if msg.flags & UNTRUSTWORTHY != 0 {
                        out.untrusted = Some(explain_drop(msg.flags));
                        break;
                    }
                    if msg.flags & EVENT_HISTORY_DONE != 0 {
                        break;
                    }
                    if !msg.path.as_os_str().is_empty() {
                        out.paths.push(msg.path);
                    }
                }
                Err(RecvTimeoutError::Timeout) => {
                    out.untrusted = Some(format!(
                        "the journal replay went quiet for {} ms",
                        timeout.as_millis()
                    ));
                    break;
                }
                Err(RecvTimeoutError::Disconnected) => break,
            }
        }

        FSEventStreamStop(stream);
        FSEventStreamInvalidate(stream);
        FSEventStreamRelease(stream);

        // `FSEventStreamStop` does not wait for a callback that is already
        // running, and the sink is the next thing freed. Syncing an empty work
        // item onto the queue waits for everything dispatched so far — the only
        // barrier available short of leaking the sink. This is not theoretical:
        // two replays in one process segfaulted on the second, because the first
        // one's callback landed after its `Sink` was dropped.
        dispatch_sync_f(queue, std::ptr::null_mut(), nothing);
        dispatch_release(queue);
        drop(Box::from_raw(sink));
    }

    out
}

fn explain_drop(flags: u32) -> String {
    let mut why = Vec::new();
    if flags & EVENT_MUST_SCAN_SUBDIRS != 0 {
        why.push("a directory changed too much to enumerate");
    }
    if flags & EVENT_USER_DROPPED != 0 {
        why.push("the client fell behind and events were dropped");
    }
    if flags & EVENT_KERNEL_DROPPED != 0 {
        why.push("the kernel buffer overflowed");
    }
    if flags & EVENT_IDS_WRAPPED != 0 {
        why.push("event ids wrapped");
    }
    if flags & EVENT_ROOT_CHANGED != 0 {
        why.push("the watched root moved");
    }
    format!("the journal lost events ({})", why.join(", "))
}

/// `/System/Volumes` is a firmlink: the same files, reachable twice.
///
/// Kept in step with `walk::is_alternate_view`, which is private; the two must
/// agree or a replay and a walk disagree about what the index contains.
fn is_alternate_view(path: &Path) -> bool {
    path.starts_with("/System/Volumes")
}

// ----------------------------------------------------------- the pieces ----

struct Sink {
    /// `Sender` is not `Sync`, and the callback arrives on a dispatch thread.
    tx: Mutex<Sender<Msg>>,
}

struct Msg {
    path: PathBuf,
    flags: u32,
    id: u64,
}

extern "C" fn on_events(
    _stream: FSEventStreamRef,
    info: *mut c_void,
    count: usize,
    paths: *mut c_void,
    flags: *const FSEventStreamEventFlags,
    ids: *const FSEventStreamEventId,
) {
    if info.is_null() || paths.is_null() || flags.is_null() || ids.is_null() {
        return;
    }
    // SAFETY: the framework hands over `count` valid entries in each array, and
    // the strings are valid for the duration of this call (the header says so:
    // "will be deallocated by the framework after your callback returns").
    unsafe {
        let sink = &*(info as *const Sink);
        let paths = paths as *const *const c_char;
        let Ok(tx) = sink.tx.lock() else { return };
        for i in 0..count {
            let raw = *paths.add(i);
            let path = if raw.is_null() {
                PathBuf::new()
            } else {
                PathBuf::from(std::ffi::OsStr::from_bytes(CStr::from_ptr(raw).to_bytes()))
            };
            // A closed receiver means the caller gave up (timeout); dropping
            // the rest is the point.
            if tx
                .send(Msg {
                    path,
                    flags: *flags.add(i),
                    id: *ids.add(i),
                })
                .is_err()
            {
                break;
            }
        }
    }
}

/// Build a stream watching one path, from `since`.
///
/// One function rather than three because of an ownership trap: `CFArrayCreate`
/// with null callbacks does *not* retain its values, so a string released after
/// the array is created leaves the array holding a dangling pointer, and
/// `FSEventStreamCreate` reads it — a segfault, not an error. Creating and
/// releasing all three in one place makes the order impossible to get wrong.
///
/// Returns null on failure.
unsafe fn create_stream(
    path: &Path,
    since: u64,
    context: *const FSEventStreamContext,
) -> FSEventStreamRef {
    let bytes = path.as_os_str().as_bytes();
    let string = CFStringCreateWithBytes(
        std::ptr::null(),
        bytes.as_ptr(),
        bytes.len() as CFIndex,
        CF_STRING_ENCODING_UTF8,
        0,
    );
    if string.is_null() {
        return std::ptr::null();
    }
    let array = CFArrayCreate(std::ptr::null(), &string, 1, std::ptr::null());
    if array.is_null() {
        CFRelease(string);
        return std::ptr::null();
    }
    let stream = FSEventStreamCreate(
        std::ptr::null(),
        on_events,
        context,
        array,
        since,
        // No coalescing window: a replay is a batch already, and waiting out
        // the latency only adds it to every call.
        0.0,
        CREATE_FILE_EVENTS | CREATE_WATCH_ROOT | CREATE_NO_DEFER,
    );
    CFRelease(array);
    CFRelease(string);
    stream
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("ff-fsev-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// The whole feature in one test: take a marker, change things, replay from
    /// the marker, and find the changes.
    ///
    /// The 200 ms sleep after taking the marker is not padding: the journal is
    /// written by `fseventsd`, and a marker taken in the same millisecond as a
    /// change can land on either side of it.
    #[test]
    fn a_replay_reports_what_changed_after_the_marker() {
        let dir = temp_dir("basic");
        fs::write(dir.join("before.txt"), b"x").unwrap();
        std::thread::sleep(Duration::from_millis(200));
        let marker = current_event_id();
        std::thread::sleep(Duration::from_millis(200));

        fs::write(dir.join("after.txt"), b"hello").unwrap();
        fs::create_dir_all(dir.join("sub")).unwrap();
        fs::write(dir.join("sub/inside.txt"), b"hello").unwrap();
        fs::remove_file(dir.join("before.txt")).unwrap();
        std::thread::sleep(Duration::from_millis(500));

        let r = replay(&dir, marker, Duration::from_secs(15));
        assert!(r.untrusted.is_none(), "{:?}", r.untrusted);
        let names: Vec<String> = r
            .paths
            .iter()
            .filter_map(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
            .collect();
        assert!(names.iter().any(|n| n == "after.txt"), "{names:?}");
        assert!(names.iter().any(|n| n == "inside.txt"), "{names:?}");
        assert!(names.iter().any(|n| n == "before.txt"), "{names:?}");
        assert!(r.last_event_id > marker);
        let _ = fs::remove_dir_all(&dir);
    }

    /// A marker in the future cannot be replayed, and must say so rather than
    /// returning an empty list that reads as "nothing changed".
    #[test]
    fn an_impossible_marker_is_reported_not_silently_empty() {
        let dir = temp_dir("future");
        let r = replay(&dir, u64::MAX - 1, Duration::from_millis(800));
        // Either the replay times out waiting for an id it will never see, or
        // FSEvents reports dropped events. Both are `untrusted`; an `Ok` with
        // no paths would be the bug.
        assert!(r.untrusted.is_some(), "paths={:?}", r.paths);
        let _ = fs::remove_dir_all(&dir);
    }

    /// A root that does not exist is not "nothing changed".
    #[test]
    fn a_missing_root_is_untrusted() {
        let r = replay(
            Path::new("/nonexistent-fastfind-test"),
            1,
            Duration::from_secs(1),
        );
        assert!(r.untrusted.is_some());
        assert!(r.paths.is_empty());
    }

    /// The firmlink view is the same files under a second name.
    #[test]
    fn the_firmlink_view_is_filtered_out() {
        assert!(is_alternate_view(Path::new("/System/Volumes/Data/Users")));
        assert!(!is_alternate_view(Path::new("/Users")));
    }

    /// Two replays in one process, which is what the settle loop does.
    ///
    /// This segfaulted on the second one before the dispatch queue was drained:
    /// `FSEventStreamStop` does not wait for a callback that is already running,
    /// and the sink is freed right after the stream is released. The CLI only
    /// ever called `replay` once per process, so nothing had noticed.
    #[test]
    fn a_second_replay_in_the_same_process_is_not_a_use_after_free() {
        let dir = temp_dir("twice");
        fs::write(dir.join("a.txt"), b"x").unwrap();
        std::thread::sleep(Duration::from_millis(300));
        let marker = current_event_id();
        std::thread::sleep(Duration::from_millis(100));
        fs::write(dir.join("b.txt"), b"y").unwrap();
        std::thread::sleep(Duration::from_millis(300));

        for _ in 0..3 {
            let r = replay(&dir, marker, Duration::from_secs(5));
            assert!(r.untrusted.is_none(), "{:?}", r.untrusted);
            assert!(
                r.paths.iter().any(|p| p.ends_with("b.txt")),
                "{:?}",
                r.paths
            );
        }
        let _ = fs::remove_dir_all(&dir);
    }
}
