//! The daemon's wire protocol, and the two ends of it.
//!
//! # Why a daemon at all
//!
//! Loading a 500k-node snapshot costs ~17 ms; searching it costs ~0.06 ms. A
//! one-shot CLI therefore spends 99.6% of its wall time on I/O, and the
//! documented "P50 < 1 ms" target is unreachable no matter how fast the
//! evaluator gets. One long-lived process pays the load once.
//!
//! # The protocol
//!
//! One JSON object per line, request then response, on a local socket. It is
//! deliberately boring:
//!
//! ```text
//! > {"query":"report","mode":"combined","limit":20,"offset":0,"filters":["ext:md"],"snippets":true}
//! < {"ok":true,"error":null,"nodes":519518,"response":{"results":[...],...}}
//! ```
//!
//! Three decisions worth defending:
//!
//! * **Line-delimited, not length-prefixed.** A human can test the daemon with
//!   `nc -U /tmp/fastfind-xxxx.sock` and type a request by hand. Length prefixes
//!   buy nothing here — queries are a few hundred bytes.
//! * **`filters` are strings in CLI form** (`"ext:md"`, `"size:>1mb"`), not a
//!   structured type. There is then exactly one filter syntax in the product,
//!   parsed by exactly one function; a structured form would immediately drift
//!   from the CLI's.
//! * **Keep-alive.** A UI opens one connection and sends a request per
//!   keystroke. Reconnecting per query would add a syscall round trip to a
//!   60 µs search.
//!
//! # Where the socket lives
//!
//! Not in the index directory: Unix socket paths are capped at 104 bytes
//! (`sun_path`), and a real index lives at
//! `~/.fastfind/Users_alice_Library_CloudStorage_...`, which overflows. The
//! endpoint is therefore `/tmp/fastfind-<hash>.sock`, where the hash is over the
//! canonical index path. Windows uses the same hash for a named pipe.
//!
//! # What this module does not do
//!
//! It does not watch the filesystem and it does not load the index. Both need
//! `fastfind-platform`, which the application layer does not depend on. The
//! caller (the CLI) builds the `LiveIndex`, spawns the watcher, and hands the
//! result here — so the layering stays `platform → core → content → app`.

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use fastfind_content::ContentEngine;
use fastfind_core::model::now_unix;
use fastfind_core::LiveIndex;

use crate::{Engine, SearchFilter, SearchMode, SearchRequest, SearchResponse, SearchResult};

/// One request. Field names are the wire format.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct Request {
    #[serde(default)]
    pub query: String,
    #[serde(default = "default_mode")]
    pub mode: SearchMode,
    #[serde(default = "default_limit")]
    pub limit: usize,
    #[serde(default)]
    pub offset: usize,
    /// Filters in CLI form: `ext:md`, `size:>1mb`, `path:src`, `modified:<7d`.
    #[serde(default)]
    pub filters: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sort: Option<crate::Sort>,
    #[serde(default)]
    pub snippets: bool,
}

fn default_mode() -> SearchMode {
    SearchMode::Filename
}
fn default_limit() -> usize {
    20
}

impl Default for Request {
    fn default() -> Self {
        Self {
            query: String::new(),
            mode: SearchMode::Filename,
            limit: default_limit(),
            offset: 0,
            filters: Vec::new(),
            sort: None,
            snippets: false,
        }
    }
}

impl Request {
    pub fn new(query: impl Into<String>) -> Self {
        Self {
            query: query.into(),
            ..Default::default()
        }
    }
}

/// Which binary a process is running, as far as another process can tell.
///
/// There is no build number to read: this is built from source with `cargo`, so
/// a binary's only identity is its own file — where it is, how big it is, and
/// when it was written. That is enough for the one question that matters: *is
/// the daemon running the same binary I am?*
///
/// Without it, "the daemon is 40% slower on `a`" is unfalsifiable: a long-lived
/// process, a cold page cache and a stale binary all look the same from
/// outside. On this machine the daemon had been up since the previous evening
/// while the code moved on, and nothing in any output said so.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Build {
    pub exe: String,
    pub size: u64,
    /// Seconds since the epoch, from the file's mtime.
    pub mtime: i64,
}

impl Build {
    /// The running binary's own identity.
    pub fn of_current_exe() -> Option<Build> {
        let exe = std::env::current_exe().ok()?;
        let md = std::fs::metadata(&exe).ok()?;
        Some(Build {
            exe: exe.display().to_string(),
            size: md.len(),
            mtime: md
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_secs() as i64)
                .unwrap_or(0),
        })
    }
}

/// What the daemon's build is, compared with this process's.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BuildState {
    /// Same file, same size, same mtime.
    Same,
    /// A different file: the daemon is running a binary that has since been
    /// replaced, so it is not the code the user is reading.
    Stale { daemon: Build, mine: Option<Build> },
    /// The daemon did not say — every daemon built before this field existed.
    Unreported,
}

/// Compare a reply's build with the one this process is running.
pub fn compare_builds(daemon: Option<&Build>, mine: Option<&Build>) -> BuildState {
    match daemon {
        None => BuildState::Unreported,
        Some(d) => match mine {
            Some(m) if m == d => BuildState::Same,
            _ => BuildState::Stale {
                daemon: d.clone(),
                mine: mine.cloned(),
            },
        },
    }
}

/// One response.
///
/// `ok == false` means the daemon understood the request and refused it (a bad
/// filter, a content index that failed to open). A daemon that is not running
/// produces no response at all — see [`ClientError::NotRunning`].
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct Reply {
    pub ok: bool,
    pub error: Option<String>,
    /// Node count of the live index, so a UI can show "519,518 files indexed"
    /// without a second call.
    pub nodes: usize,
    pub response: Option<SearchResponse>,
    /// Which binary answered. `#[serde(default)]` because a daemon started
    /// before this field existed sends a reply without it, and refusing to
    /// parse that would turn a stale daemon into an unusable one — the opposite
    /// of what this field is for.
    #[serde(default)]
    pub build: Option<Build>,
    /// Immutable posting bytes currently mapped across the served volumes.
    #[serde(default)]
    pub mapped_bytes: usize,
}

/// The running binary, resolved once: `Reply` is built per request, and a
/// `stat` per query is not free on a path that is measured in milliseconds.
fn self_build() -> Option<Build> {
    static ONCE: std::sync::OnceLock<Option<Build>> = std::sync::OnceLock::new();
    ONCE.get_or_init(Build::of_current_exe).clone()
}

impl Reply {
    fn ok(response: SearchResponse, nodes: usize) -> Self {
        Self {
            ok: true,
            error: None,
            nodes,
            response: Some(response),
            build: self_build(),
            mapped_bytes: 0,
        }
    }

    fn err(message: impl Into<String>) -> Self {
        Self {
            ok: false,
            error: Some(message.into()),
            nodes: 0,
            response: None,
            build: self_build(),
            mapped_bytes: 0,
        }
    }
}

// --------------------------------------------------------------- endpoint ---

/// FNV-1a. Chosen over `DefaultHasher` because that one is explicitly allowed
/// to change between Rust releases, and an endpoint that moves when the
/// toolchain updates would leave stale sockets behind.
fn fnv1a(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        h ^= b as u64;
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

/// A stable, path-safe name for one database.
///
/// Exposed because a second endpoint needs to agree with this one: the UI's
/// single-instance lock is keyed by the same tag (see `apps/ui/src/single.rs`),
/// and two hash functions that must agree are two hash functions that will
/// eventually disagree.
pub fn endpoint_tag(db: &Path) -> String {
    let canonical = std::fs::canonicalize(db).unwrap_or_else(|_| db.to_path_buf());
    format!(
        "{:016x}",
        fnv1a(canonical.as_os_str().to_string_lossy().as_bytes())
    )
}

/// The directory unix sockets live in.
///
/// `/tmp` rather than `$TMPDIR`: a unix socket path is capped at 104 bytes and
/// `$TMPDIR` on macOS is already ~50 of them. Exposed because a second reader
/// has to look where `endpoint` writes — `doctor` counts what is left there,
/// and counting a different directory would report zero forever.
#[cfg(not(windows))]
pub fn socket_dir() -> &'static Path {
    Path::new("/tmp")
}

/// Where the daemon listens for one index directory.
pub fn endpoint(db: &Path) -> PathBuf {
    let tag = endpoint_tag(db);
    #[cfg(windows)]
    {
        PathBuf::from(format!(r"\\.\pipe\fastfind-{tag}"))
    }
    #[cfg(not(windows))]
    {
        socket_dir().join(format!("fastfind-{tag}.sock"))
    }
}

// ---------------------------------------------------------------- serving ---

/// How the daemon should behave.
#[derive(Default)]
pub struct ServeOptions {
    /// Exit after this long with no requests. `None` means stay up.
    ///
    /// Off by default: the whole point is that the next query is free. Tests
    /// and battery-conscious deployments turn it on.
    pub idle_exit: Option<Duration>,
    /// Called once before the process exits normally (SIGTERM is not caught —
    /// see `serve`).
    pub on_exit: Option<Box<dyn FnOnce() + Send>>,
}

/// One indexed filesystem, as the daemon holds it.
///
/// The daemon serves one of these per disk. They are kept separate rather than
/// merged into one index because the native identity of a file (its inode, its
/// MFT record number) is only unique *within* a volume — inode 2 is the root of
/// every filesystem there is. Merging would need a composite key through the
/// engine's hottest path; keeping them apart needs only that the merge order be
/// meaningful, and it is: the native score is a function of the file alone.
pub struct Volume {
    pub live: Arc<LiveIndex>,
    /// The content index for *this* volume, if one was built. A Tantivy index
    /// is opened for one volume and refuses documents from another, so this
    /// cannot be shared across volumes.
    pub content: Option<ContentEngine>,
    /// The tree this volume's snapshot describes.
    ///
    /// Kept so a query can say whether the disk is still there: an external
    /// volume that is unplugged leaves its snapshot in memory, and its rows in
    /// every answer, with paths that no longer open. The check is one `stat`
    /// per volume per query — the alternative is asking the mount table, which
    /// would call a directory that was indexed directly (`index /tmp/x`) a
    /// missing volume.
    pub root: PathBuf,
}

/// Everything a request handler needs. One per daemon, shared by connections.
struct Ctx {
    db: PathBuf,
    /// `Mutex` because `ContentEngine` owns a Tantivy `IndexWriter`, which is
    /// `Send` but not `Sync`. Contention is a non-issue: a content search holds
    /// it for ~300 µs and this is a single-user desktop tool.
    volumes: Vec<Mutex<Volume>>,
    engine: Engine,
    started: Instant,
    last_request: AtomicU64,
    shutdown: std::sync::atomic::AtomicBool,
}

/// Is the disk this volume lives on still here?
///
/// The root is the only path that answers it, and one `stat` per volume per
/// query is the price. The mount table would be the other way, and it is the
/// wrong one: a directory that was indexed directly (`fastfind index /tmp/x`)
/// is not a mount point and never will be.
///
/// An empty root means the snapshot did not record one. Not knowing is not the
/// same as knowing it is gone — claiming it would mark every row of a working
/// index as unopenable.
fn volume_gone(root: &Path) -> bool {
    !root.as_os_str().is_empty() && !root.exists()
}

impl Ctx {
    fn answer(&self, req: &Request) -> Reply {
        self.last_request
            .store(self.started.elapsed().as_millis() as u64, Ordering::Relaxed);

        let now = now_unix();
        let mut filters = Vec::with_capacity(req.filters.len());
        for f in &req.filters {
            match SearchFilter::parse(f, now) {
                Some(x) => filters.push(x),
                None => return Reply::err(format!("bad filter {f:?}")),
            }
        }
        let sreq = SearchRequest {
            query: req.query.clone(),
            mode: req.mode,
            filters,
            sort: req.sort,
            limit: req.limit.max(1),
            offset: req.offset,
            snippets: req.snippets,
        };

        let started = Instant::now();
        let mut merged: Vec<SearchResult> = Vec::new();
        let mut nodes = 0usize;
        let mut candidates = 0usize;
        let mut mapped_bytes = 0usize;
        // Every volume has to agree before the merged page can be called
        // unranked: one volume that ranked its rows and one that did not is a
        // merge, and the merge orders by native score.
        let mut all_unranked = true;
        let mut warnings: Vec<String> = Vec::new();

        // Ask each volume for enough rows to fill the window *after* the merge.
        // A volume's tenth row can outrank another's first, so asking each for
        // `limit` would drop rows that belong on screen.
        let per_volume = SearchRequest {
            offset: 0,
            limit: sreq.offset.saturating_add(sreq.limit),
            ..sreq.clone()
        };

        for slot in &self.volumes {
            let vol = slot.lock().unwrap_or_else(|e| e.into_inner());
            nodes += vol.live.node_count();
            // One `stat`, once per volume per query. The root is the only path
            // that answers "is this disk still here", and a query that returns
            // rows nobody can open is the failure this flag exists to name.
            let missing = volume_gone(&vol.root);
            // Search inside the read lock: a rebuild renumbers nodes, so
            // resolving ids outside it can name a different file. See
            // `LiveIndex::search_rows`.
            let mut r = vol.live.read(|s| {
                mapped_bytes += s.index.mapped_postings_bytes();
                self.engine
                    .search_with(s, vol.content.as_ref(), &per_volume)
            });
            for row in &mut r.results {
                row.volume_missing = missing;
            }
            candidates += r.candidates;
            all_unranked &= r.unranked;
            warnings.extend(r.warnings);
            merged.extend(r.results);
        }

        // The merge order.
        //
        // `SearchResult::score` is reciprocal-rank fusion and is explicitly only
        // comparable inside one response, so it cannot order a merge. The native
        // score can: it is `kind + name length + depth + hidden + age`, every
        // term a property of the file. Two files with the same name therefore
        // get the same score whichever disk they are on, which is what makes
        // this merge produce the order one big index would have produced.
        //
        // Content-only hits have no native score and sort after every name
        // match — a deliberate degradation, and the reason a content hit does
        // not appear above a name match just because it came from volume zero.
        merged.sort_by(|a, b| {
            if let Some(sort) = sreq.sort.filter(|_| sreq.mode == SearchMode::Filename) {
                return sort
                    .row_key(a)
                    .cmp(&sort.row_key(b))
                    .then_with(|| a.path.cmp(&b.path));
            }
            b.native_score
                .cmp(&a.native_score)
                .then_with(|| {
                    b.score
                        .partial_cmp(&a.score)
                        .unwrap_or(std::cmp::Ordering::Equal)
                })
                .then_with(|| {
                    if sreq.mode == SearchMode::FullText {
                        // Stable sort preserves each content engine's DocAddress
                        // tie order. Sorting a truncated prefix by path changes
                        // ranks when a later page requests a longer prefix.
                        std::cmp::Ordering::Equal
                    } else {
                        a.path.cmp(&b.path).then_with(|| a.file_id.cmp(&b.file_id))
                    }
                })
        });

        let mut response = SearchResponse {
            results: merged,
            mode: sreq.mode,
            candidates,
            unranked: all_unranked && !self.volumes.is_empty(),
            took_ms: started.elapsed().as_secs_f64() * 1000.0,
            warnings,
        };
        crate::content_search::merge(&self.db, &sreq, &mut response);
        response.results = response
            .results
            .into_iter()
            .skip(sreq.offset)
            .take(sreq.limit)
            .collect();
        let mut reply = Reply::ok(response, nodes);
        reply.mapped_bytes = mapped_bytes;
        reply
    }
}

/// `SIGTERM`/`SIGINT` set this, and the accept loop acts on it.
///
/// A handler cannot unlink a socket, take a lock, or allocate: only a store to
/// an atomic is async-signal-safe. So the handler stores, and the loop that owns
/// the socket does the cleanup — which also means the cleanup runs on the same
/// thread that bound the endpoint, in the same order as a normal exit.
#[cfg(unix)]
mod stop {
    use std::sync::atomic::{AtomicBool, Ordering};

    static REQUESTED: AtomicBool = AtomicBool::new(false);

    extern "C" fn on_signal(_sig: libc::c_int) {
        REQUESTED.store(true, Ordering::SeqCst);
    }

    /// Idempotent, and cheap enough to call on every `serve`.
    pub fn install() {
        // SAFETY: the handler only stores to an atomic, which is the whole list
        // of things POSIX allows in one.
        unsafe {
            let handler = on_signal as *const () as libc::sighandler_t;
            libc::signal(libc::SIGTERM, handler);
            libc::signal(libc::SIGINT, handler);
        }
    }

    pub fn requested() -> bool {
        REQUESTED.load(Ordering::SeqCst)
    }
}

/// Serve requests until the socket closes or the idle timeout fires.
///
/// # Shutdown and durability
///
/// `SIGTERM` and `SIGINT` are caught, but only to remove the socket: the process
/// then exits without writing the snapshot, which is safe because the snapshot
/// is a cache and every applied batch is already in the change log. Losing the
/// snapshot costs a replay, not data.
///
/// The socket is the part that must not be left behind. A file in `/tmp` that
/// nothing answers on is indistinguishable from a daemon that is up, to anything
/// that looks at the filesystem instead of connecting — and `doctor` counted
/// 111 of them before this handler existed.
pub fn serve(
    live: Arc<LiveIndex>,
    content: Option<ContentEngine>,
    db: &Path,
    opts: ServeOptions,
) -> std::io::Result<()> {
    // Derived from the snapshot rather than taken as an argument: this wrapper
    // serves one index, and the snapshot already says which tree that is. An
    // index with no recorded root leaves it empty, which `answer` reads as "not
    // known" rather than as a missing volume.
    let root = live
        .read(|s| {
            s.root_path()
                .map(|r| PathBuf::from(String::from_utf8_lossy(r).into_owned()))
        })
        .unwrap_or_default();
    serve_volumes(
        vec![Volume {
            live,
            content,
            root,
        }],
        db,
        opts,
    )
}

/// Serve one index per disk.
///
/// The socket lives in `db`, so every volume indexed under the same database is
/// reachable at one endpoint and one connection answers for all of them. That
/// is the whole point: the client asks "where is report.pdf" and does not know
/// or care which disk it is on.
pub fn serve_volumes(volumes: Vec<Volume>, db: &Path, opts: ServeOptions) -> std::io::Result<()> {
    let ep = endpoint(db);

    // Single instance, and the ordering matters: probe *before* unlinking, or
    // we would steal the socket of a healthy daemon and leave its clients
    // talking to a corpse.
    if probe(&ep).is_ok() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::AddrInUse,
            "a daemon is already serving this index",
        ));
    }

    // Before binding, and after the probe above: whatever is in the socket
    // directory and answers nothing is a corpse from a hard kill, and this is
    // the only process that will ever be in a position to know.
    #[cfg(not(windows))]
    {
        let swept = sweep_stale_sockets(socket_dir(), &ep);
        if swept > 0 {
            eprintln!("removed {swept} socket(s) nothing was listening on");
        }
    }

    let ctx = Arc::new(Ctx {
        db: db.to_owned(),
        volumes: volumes.into_iter().map(Mutex::new).collect(),
        engine: Engine::detached(),
        started: Instant::now(),
        last_request: AtomicU64::new(0),
        shutdown: std::sync::atomic::AtomicBool::new(false),
    });

    #[cfg(unix)]
    stop::install();

    let listener = Arc::new(bind(&ep)?);
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));

    // One watchdog for both ways this loop can end early — the idle timer and a
    // signal. Both have to wake a blocking `accept`, and a real connection is
    // the only wakeup that does not add latency to the *next* query, which is
    // the number this daemon exists to protect.
    {
        let ctx = Arc::clone(&ctx);
        let stop = Arc::clone(&stop);
        let ep = ep.clone();
        #[cfg(unix)]
        let listener = Arc::clone(&listener);
        let idle = opts.idle_exit;
        std::thread::spawn(move || loop {
            std::thread::sleep(Duration::from_millis(250));
            let idle_due = idle.is_some_and(|idle| {
                let idle_ms = ctx.started.elapsed().as_millis() as u64
                    - ctx.last_request.load(Ordering::Relaxed);
                Duration::from_millis(idle_ms) >= idle
            });
            #[cfg(unix)]
            let asked = stop::requested();
            #[cfg(not(unix))]
            let asked = false;
            if idle_due || asked || ctx.shutdown.load(Ordering::SeqCst) {
                stop.store(true, Ordering::SeqCst);
                #[cfg(unix)]
                wake_listener(&listener, &ep);
                #[cfg(not(unix))]
                let _ = connect(&ep);
                return;
            }
        });
    }

    loop {
        match accept(&listener) {
            Ok(stream) => {
                if stop.load(Ordering::SeqCst) {
                    break;
                }
                let ctx = Arc::clone(&ctx);
                std::thread::spawn(move || handle(stream, ctx));
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    let _ = unlink(&ep);
    if let Some(f) = opts.on_exit {
        f();
    }
    Ok(())
}

/// Read requests from one connection until the peer hangs up.
fn handle(stream: Stream, ctx: Arc<Ctx>) {
    let mut writer = match stream.try_clone() {
        Ok(s) => s,
        Err(_) => return,
    };
    let reader = BufReader::new(stream);
    for line in reader.lines() {
        let Ok(line) = line else { break };
        if line.trim().is_empty() {
            continue;
        }
        if ctx.shutdown.load(Ordering::SeqCst) {
            break;
        }
        if serde_json::from_str::<Control>(&line).is_ok() {
            ctx.shutdown.store(true, Ordering::SeqCst);
            let _ = writer.write_all(b"{\"stopping\":true}\n");
            let _ = writer.flush();
            break;
        }
        let reply = match serde_json::from_str::<Request>(&line) {
            Ok(req) => ctx.answer(&req),
            Err(e) => Reply::err(format!("bad request: {e}")),
        };
        let mut out = match serde_json::to_string(&reply) {
            Ok(s) => s,
            Err(e) => format!(r#"{{"ok":false,"error":"encode: {e}","nodes":0,"response":null}}"#),
        };
        out.push('\n');
        if writer.write_all(out.as_bytes()).is_err() {
            break;
        }
        let _ = writer.flush();
    }
}

// ---------------------------------------------------------------- client ---

#[derive(Debug)]
pub enum ClientError {
    /// Nothing is listening: the caller should fall back to a one-shot search.
    NotRunning,
    Io(std::io::Error),
    Protocol(String),
}

impl std::fmt::Display for ClientError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ClientError::NotRunning => write!(f, "no daemon is running for this index"),
            ClientError::Io(e) => write!(f, "{e}"),
            ClientError::Protocol(s) => write!(f, "protocol error: {s}"),
        }
    }
}

impl std::error::Error for ClientError {}

/// A kept-open connection to the daemon.
///
/// A UI sends one request per keystroke; opening a socket each time would add a
/// connect round trip to a 60 µs search. The daemon reads line by line, so one
/// connection carries any number of requests.
pub struct Conn {
    stream: Stream,
    reader: BufReader<Stream>,
}

impl Conn {
    pub fn open(db: &Path) -> Result<Self, ClientError> {
        let stream = connect(&endpoint(db)).map_err(|e| {
            if is_not_running(&e) {
                ClientError::NotRunning
            } else {
                ClientError::Io(e)
            }
        })?;
        let reader = BufReader::new(stream.try_clone().map_err(ClientError::Io)?);
        Ok(Self { stream, reader })
    }
    pub fn send(&mut self, req: &Request) -> Result<Reply, ClientError> {
        let mut line =
            serde_json::to_string(req).map_err(|e| ClientError::Protocol(e.to_string()))?;
        line.push('\n');
        self.stream
            .write_all(line.as_bytes())
            .map_err(ClientError::Io)?;
        self.stream.flush().map_err(ClientError::Io)?;

        let mut buf = String::new();
        self.reader.read_line(&mut buf).map_err(|e| {
            // A daemon that died mid-request looks like a closed socket; either
            // way the caller falls back to a one-shot search.
            if is_not_running(&e) {
                ClientError::NotRunning
            } else {
                ClientError::Io(e)
            }
        })?;
        if buf.is_empty() {
            return Err(ClientError::NotRunning);
        }
        serde_json::from_str(&buf).map_err(|e| ClientError::Protocol(e.to_string()))
    }
}

#[derive(serde::Deserialize)]
#[serde(tag = "command", rename_all = "lowercase")]
enum Control {
    Shutdown,
}

/// Stop this database's daemon so its indexes can be rebuilt exclusively.
/// Old daemons answer without `stopping`, and are refused rather than killed.
/// The caller must also wait for the volume locks to be released.
pub fn shutdown(db: &Path) -> Result<(), ClientError> {
    request_shutdown(db).map(|_| ())
}

/// Return whether a running daemon accepted the shutdown request.
pub fn request_shutdown(db: &Path) -> Result<bool, ClientError> {
    let mut conn = match Conn::open(db) {
        Ok(conn) => conn,
        Err(ClientError::NotRunning) => return Ok(false),
        Err(e) => return Err(e),
    };
    #[cfg(unix)]
    {
        conn.stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .map_err(ClientError::Io)?;
        conn.stream
            .set_write_timeout(Some(Duration::from_secs(5)))
            .map_err(ClientError::Io)?;
    }
    conn.stream
        .write_all(b"{\"command\":\"shutdown\"}\n")
        .map_err(ClientError::Io)?;
    conn.stream.flush().map_err(ClientError::Io)?;
    let mut response = String::new();
    if conn
        .reader
        .read_line(&mut response)
        .map_err(ClientError::Io)?
        == 0
    {
        return Ok(false);
    }
    #[derive(serde::Deserialize)]
    struct Stopping {
        stopping: bool,
    }
    match serde_json::from_str::<Stopping>(&response) {
        Ok(reply) if reply.stopping => Ok(true),
        _ => Err(ClientError::Protocol(
            "The running index service needs an update. Quit it before rebuilding.".into(),
        )),
    }
}

/// Ask the daemon one question and hang up.
pub fn query(db: &Path, req: &Request) -> Result<Reply, ClientError> {
    Conn::open(db)?.send(req)
}

/// Is the daemon up? Used by `serve` for single-instance and by tests.
pub fn probe(ep: &Path) -> std::io::Result<()> {
    connect(ep).map(|_| ())
}

/// Socket files in `dir` that nothing is listening on, and the oldest one.
///
/// A unix socket file is not removed when the process that bound it dies, so
/// every hard kill and every test run leaves one behind. `live` is the endpoint
/// of the daemon that is up right now and is never counted.
///
/// `probe` is the test for "nothing is listening": it connects, which is what
/// `serve` itself does before unlinking a stale endpoint. `dir` is a parameter
/// rather than `socket_dir()` so this can be tested without depending on what
/// else on the machine happens to be running.
#[cfg(not(windows))]
pub fn leftover_sockets(dir: &Path, live: &Path) -> (usize, Option<std::time::SystemTime>) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return (0, None);
    };
    let mut count = 0usize;
    let mut oldest: Option<std::time::SystemTime> = None;
    for ent in rd.flatten() {
        let name = ent.file_name();
        let name = name.to_string_lossy();
        if !name.starts_with("fastfind-") || !name.ends_with(".sock") {
            continue;
        }
        let path = ent.path();
        if path == live {
            continue;
        }
        if probe(&path).is_ok() {
            // A daemon for some other database, still alive.
            continue;
        }
        count += 1;
        let when = ent
            .metadata()
            .and_then(|m| m.modified())
            .unwrap_or(std::time::UNIX_EPOCH);
        if oldest.map(|o| when < o).unwrap_or(true) {
            oldest = Some(when);
        }
    }
    (count, oldest)
}

/// Remove socket files nothing answers on. Returns how many went.
///
/// `SIGKILL` is the case no handler can cover: the daemon dies without running
/// anything, and the file in `/tmp` outlives it. One test run per day leaves one
/// per crash, and `doctor` counted 111 of them before this existed.
///
/// The test is `probe`, run twice with a pause in between. Once would be the
/// same test `bind` uses on its own endpoint, and it would accept the same race:
/// a daemon in the microseconds between `bind` and its first `accept` answers
/// nothing. `bind` may take that risk with its own file — the worst case is that
/// it removes a corpse it was about to replace. Here the file belongs to
/// somebody else, so 20 ms buys the difference between "not answering yet" and
/// "not there".
///
/// Bounded at 32 per start: this runs before the endpoint is bound, and a
/// machine with a hundred corpses should not make the first start after the fix
/// take two seconds. The next start gets the rest.
#[cfg(not(windows))]
pub fn sweep_stale_sockets(dir: &Path, live: &Path) -> usize {
    const AT_MOST: usize = 32;
    const SETTLE: std::time::Duration = std::time::Duration::from_millis(20);

    let Ok(rd) = std::fs::read_dir(dir) else {
        return 0;
    };
    let mut swept = 0usize;
    for ent in rd.flatten() {
        if swept >= AT_MOST {
            break;
        }
        let name = ent.file_name();
        let name = name.to_string_lossy();
        if !name.starts_with("fastfind-") || !name.ends_with(".sock") {
            continue;
        }
        let path = ent.path();
        if path == live || probe(&path).is_ok() {
            continue;
        }
        std::thread::sleep(SETTLE);
        if probe(&path).is_ok() {
            continue;
        }
        if std::fs::remove_file(&path).is_ok() {
            swept += 1;
        }
    }
    swept
}

/// A pipe is a name in `\\.\pipe\`, not a file, so nothing accumulates.
#[cfg(windows)]
pub fn leftover_sockets(_dir: &Path, _live: &Path) -> (usize, Option<std::time::SystemTime>) {
    (0, None)
}

fn is_not_running(e: &std::io::Error) -> bool {
    use std::io::ErrorKind::*;
    matches!(
        e.kind(),
        // A missing endpoint is the normal "no daemon" answer on both platforms:
        // `ENOENT` for a unix socket, `ERROR_FILE_NOT_FOUND` for a named pipe
        // (see `transport::connect`). The rest cover a daemon that died between
        // the connect and the first read.
        //
        // `Unsupported` is in the list for targets that have neither transport.
        // It is a fact about the build, not a condition to report: every search
        // would otherwise print "daemon unusable" before answering correctly
        // from disk. `serve` still returns the error, so the one command that
        // actually needs a transport is the one that says so.
        NotFound
            | ConnectionRefused
            | ConnectionReset
            | BrokenPipe
            | AddrNotAvailable
            | Unsupported
    )
}

// ------------------------------------------------------------- transport ---
//
// Four calls — `bind`, `accept`, `connect`, `unlink` — over a byte stream. The
// protocol above does not know which one it is sitting on; the only thing that
// leaks through is the endpoint name, and that is decided by `endpoint()`.

#[cfg(unix)]
mod transport {
    use std::path::Path;

    pub type Stream = std::os::unix::net::UnixStream;
    pub struct Listener {
        socket: std::os::unix::net::UnixListener,
        wake_read: Stream,
        wake_write: Stream,
    }

    pub fn bind(ep: &Path) -> std::io::Result<Listener> {
        use std::os::unix::fs::PermissionsExt;
        // Stale socket from a crashed daemon: the probe above already proved
        // nobody is listening, so removing it cannot steal a live endpoint.
        let _ = std::fs::remove_file(ep);
        let socket = std::os::unix::net::UnixListener::bind(ep)?;
        // 0600: a socket in /tmp is otherwise connectable by any local user, and
        // a search daemon reveals filenames.
        std::fs::set_permissions(ep, std::fs::Permissions::from_mode(0o600))?;
        let (wake_read, wake_write) = Stream::pair()?;
        Ok(Listener {
            socket,
            wake_read,
            wake_write,
        })
    }

    pub fn connect(ep: &Path) -> std::io::Result<Stream> {
        Stream::connect(ep)
    }

    pub fn accept(l: &Listener) -> std::io::Result<Stream> {
        use std::os::fd::AsRawFd;
        let mut fds = [
            libc::pollfd {
                fd: l.socket.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: l.wake_read.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        // SAFETY: both descriptors remain owned by `l` for this call, and the
        // writable pollfd array has the count supplied to poll.
        if unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, -1) } < 0 {
            return Err(std::io::Error::last_os_error());
        }
        if fds[1].revents != 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::ConnectionAborted,
                "index service stopped",
            ));
        }
        l.socket.accept().map(|(s, _)| s)
    }

    pub fn wake_listener(l: &Listener, _ep: &Path) {
        use std::io::Write;
        let _ = (&l.wake_write).write_all(&[1]);
    }

    pub fn unlink(ep: &Path) -> std::io::Result<()> {
        std::fs::remove_file(ep)
    }
}

#[cfg(windows)]
pub(crate) mod transport {
    //! Named pipes.
    //!
    //! Three things differ from a Unix socket, and each one had to be
    //! reconstructed rather than translated:
    //!
    //! * **There is no file.** A pipe is a name in `\\.\pipe\`, so `unlink` has
    //!   nothing to remove and `bind` has no `AddrInUse` to fail with. Without a
    //!   replacement, a second `fastfind serve` would quietly create a *second
    //!   instance of the same pipe* — the kernel allows 255 — and clients would
    //!   reach whichever one won the race. A named mutex is that replacement:
    //!   it is per logon session, which is exactly the scope of one daemon per
    //!   user.
    //! * **Instances, not connections.** A server is a stack of pipe instances;
    //!   `accept` creates one and waits on it. So `accept` takes `&self`, and
    //!   closing a connection is just dropping the handle.
    //! * **The DACL is the creating token's**, which grants that user (and
    //!   administrators) and not other interactive users. That is the equivalent
    //!   of the `0600` the Unix side sets by hand; `PIPE_REJECT_REMOTE_CLIENTS`
    //!   closes the SMB path on top of it.
    //!
    //! Everything here is byte mode. Message mode would preserve write
    //! boundaries, and the protocol does not want them: it is line-delimited on
    //! purpose, and a reader that trusts message boundaries would break on any
    //! transport that does not have them.

    use std::fs::File;
    use std::io;
    use std::os::windows::io::{FromRawHandle, RawHandle};
    use std::path::Path;
    use std::time::{Duration, Instant};

    use windows::core::{Error as WinError, HSTRING};
    use windows::Win32::Foundation::{
        CloseHandle, GetLastError, ERROR_ALREADY_EXISTS, ERROR_FILE_NOT_FOUND, ERROR_NO_DATA,
        ERROR_PIPE_BUSY, ERROR_PIPE_CONNECTED, HANDLE, INVALID_HANDLE_VALUE,
    };
    use windows::Win32::Storage::FileSystem::{
        CreateFileW, FILE_FLAGS_AND_ATTRIBUTES, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
        PIPE_ACCESS_DUPLEX,
    };
    use windows::Win32::System::Pipes::{
        ConnectNamedPipe, CreateNamedPipeW, WaitNamedPipeW, NAMED_PIPE_MODE, PIPE_READMODE_BYTE,
        PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_UNLIMITED_INSTANCES, PIPE_WAIT,
    };
    use windows::Win32::System::Threading::CreateMutexW;

    pub type Stream = File;

    /// How long `connect` keeps waiting for a free instance before giving up.
    ///
    /// A busy daemon is a live daemon; reporting it as dead would send the
    /// caller off to load a 242 MB snapshot, which is the exact cost this whole
    /// module exists to avoid.
    const BUSY_TIMEOUT: Duration = Duration::from_secs(5);

    const BUF: u32 = 64 * 1024;

    pub struct Listener {
        name: HSTRING,
        /// Held for the life of the daemon. This is the single-instance lock.
        guard: HANDLE,
    }

    impl Drop for Listener {
        fn drop(&mut self) {
            // Closing it releases the lock, so the next `serve` on the same
            // index can start. Leaking it would make a crashed-then-restarted
            // daemon work but a *cleanly exited* one impossible to restart
            // inside the same process — which is every test.
            unsafe {
                let _ = CloseHandle(self.guard);
            }
        }
    }

    pub fn bind(ep: &Path) -> io::Result<Listener> {
        let name = HSTRING::from(ep.as_os_str().to_string_lossy().as_ref());
        if !ep.as_os_str().to_string_lossy().starts_with(r"\\.\pipe\") {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("not a pipe name: {}", ep.display()),
            ));
        }
        let tag = ep
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default();
        let mutex = HSTRING::from(format!(r"Local\fastfind-serve-{tag}"));
        // `CreateMutexW` succeeds whether or not the mutex already existed; the
        // error code is the only signal that someone else got here first, and
        // windows-rs reads it without clearing it.
        let guard = unsafe { CreateMutexW(None, false, &mutex) }.map_err(os_error)?;
        if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
            unsafe {
                let _ = CloseHandle(guard);
            }
            return Err(io::Error::new(
                io::ErrorKind::AddrInUse,
                "a daemon is already serving this index",
            ));
        }
        Ok(Listener { name, guard })
    }

    /// Wait for one client and hand back a stream for it.
    ///
    /// Each call creates a fresh instance. Reusing one would need a
    /// `DisconnectNamedPipe` between clients, and a disconnect races with a
    /// client that is already writing; a new instance has no such window.
    ///
    /// There is one honest gap: between this call returning and the next
    /// instance being published, the name does not exist, so a client arriving
    /// in that window is told "no such pipe". Closing it properly means a
    /// waiter thread per instance — the only way to guarantee every published
    /// instance has someone blocked on it. Two instances and one waiter is
    /// worse than none: a client that picks the instance nobody is waiting on
    /// hangs until the next client arrives. So the gap stays, and `connect`
    /// retries through it instead.
    pub fn accept(l: &Listener) -> io::Result<Stream> {
        loop {
            let h = unsafe {
                CreateNamedPipeW(
                    &l.name,
                    PIPE_ACCESS_DUPLEX,
                    pipe_mode(),
                    PIPE_UNLIMITED_INSTANCES,
                    BUF,
                    BUF,
                    0,
                    None,
                )
            };
            if h == INVALID_HANDLE_VALUE {
                return Err(io::Error::last_os_error());
            }
            match unsafe { ConnectNamedPipe(h, None) } {
                Ok(()) => return Ok(to_stream(h)),
                // A client connected between the create and this call. Windows
                // reports the good case as an error; treating it as a failure
                // would drop a connection that is already established.
                Err(e) if win32(&e) == ERROR_PIPE_CONNECTED.0 => return Ok(to_stream(h)),
                // The previous client hung up before this instance was ready.
                // That instance is dead, so try another rather than tear down
                // the accept loop over it.
                Err(e) if win32(&e) == ERROR_NO_DATA.0 => unsafe {
                    let _ = CloseHandle(h);
                },
                Err(e) => {
                    unsafe {
                        let _ = CloseHandle(h);
                    }
                    return Err(os_error(e));
                }
            }
        }
    }

    pub fn connect(ep: &Path) -> io::Result<Stream> {
        let name = HSTRING::from(ep.as_os_str().to_string_lossy().as_ref());
        let deadline = Instant::now() + BUSY_TIMEOUT;
        // A live server is only in the namespace while an instance is waiting,
        // and there is a gap of one `thread::spawn` between accepting a client
        // and publishing the next instance. Without this retry a client that
        // lands in that gap is told "no daemon" and pays a full snapshot load —
        // the exact cost this module exists to avoid. Ten milliseconds is two
        // orders of magnitude more than the gap and small next to the 200 ms
        // fallback it protects.
        let absent_until = Instant::now() + Duration::from_millis(10);
        loop {
            match unsafe {
                CreateFileW(
                    &name,
                    GENERIC_READ | GENERIC_WRITE,
                    FILE_SHARE_READ | FILE_SHARE_WRITE,
                    None,
                    OPEN_EXISTING,
                    FILE_FLAGS_AND_ATTRIBUTES(0),
                    None,
                )
            } {
                Ok(h) => return Ok(to_stream(h)),
                // Every instance is in use. `WaitNamedPipeW` blocks until one
                // frees up; without it a busy daemon looks like a dead one.
                Err(e) if win32(&e) == ERROR_PIPE_BUSY.0 && Instant::now() < deadline => unsafe {
                    let _ = WaitNamedPipeW(&name, 250);
                },
                Err(e) if win32(&e) == ERROR_FILE_NOT_FOUND.0 && Instant::now() < absent_until => {
                    std::thread::sleep(Duration::from_millis(1));
                }
                Err(e) => return Err(os_error(e)),
            }
        }
    }

    pub fn unlink(_ep: &Path) -> io::Result<()> {
        // A pipe is a kernel object, not a file. It disappears when the last
        // handle closes, which `Listener::drop` has already arranged.
        Ok(())
    }

    fn pipe_mode() -> NAMED_PIPE_MODE {
        PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS
    }

    fn to_stream(h: HANDLE) -> Stream {
        // Ownership moves to the `File`: it closes the handle on drop, and
        // `File::try_clone` duplicates it for the writer half.
        unsafe { File::from_raw_handle(h.0 as RawHandle) }
    }

    /// The Win32 code inside a `windows` error, without the `HRESULT` dressing.
    fn win32(e: &WinError) -> u32 {
        (e.code().0 & 0xFFFF) as u32
    }

    /// Keep the error kind, so `is_not_running` can recognise `ERROR_FILE_NOT_FOUND`
    /// as "no daemon" instead of "something went wrong".
    fn os_error(e: WinError) -> io::Error {
        io::Error::from_raw_os_error(win32(&e) as i32)
    }

    const GENERIC_READ: u32 = 0x8000_0000;
    const GENERIC_WRITE: u32 = 0x4000_0000;
}

#[cfg(not(any(unix, windows)))]
mod transport {
    //! No transport on this target. `serve` says so instead of serving nothing.

    use std::io;
    use std::path::Path;

    pub type Stream = std::net::TcpStream;
    pub type Listener = std::net::TcpListener;

    fn err() -> io::Error {
        io::Error::new(
            io::ErrorKind::Unsupported,
            "the daemon needs a unix socket or a named pipe, and this target has neither",
        )
    }

    pub fn bind(_ep: &Path) -> io::Result<Listener> {
        Err(err())
    }
    pub fn connect(_ep: &Path) -> io::Result<Stream> {
        Err(err())
    }
    pub fn accept(_l: &Listener) -> io::Result<Stream> {
        Err(err())
    }
    pub fn unlink(_ep: &Path) -> io::Result<()> {
        Err(err())
    }
}

#[cfg(unix)]
use transport::wake_listener;
pub use transport::Stream;
use transport::{accept, bind, connect, unlink};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sorted_pages_merge_every_volume_before_truncation() {
        let volumes = [("a", [1, 9, 4]), ("b", [2, 8, 6])]
            .into_iter()
            .map(|(root, sizes)| {
                let mut b = fastfind_core::IndexBuilder::new(4, 1, b'/');
                b.upsert(
                    1,
                    1,
                    root,
                    fastfind_core::SIZE_UNKNOWN,
                    0,
                    0,
                    fastfind_core::ATTR_DIRECTORY,
                );
                for (i, size) in sizes.into_iter().enumerate() {
                    b.upsert(i as u64 + 2, 1, &format!("item{i}"), size, 0, 0, 0);
                }
                Mutex::new(Volume {
                    live: Arc::new(LiveIndex::new(b.finish())),
                    root: PathBuf::new(),
                    content: None,
                })
            })
            .collect();
        let ctx = Ctx {
            db: PathBuf::new(),
            volumes,
            engine: Engine::detached(),
            started: Instant::now(),
            last_request: AtomicU64::new(0),
            shutdown: false.into(),
        };
        let mut req: Request = serde_json::from_str(r#"{"query":"i","limit":2}"#).unwrap();
        assert!(req.sort.is_none());
        req.sort = crate::Sort::parse("size:desc");
        for (offset, want) in [(0, vec![9, 8]), (2, vec![6, 4]), (4, vec![2, 1])] {
            req.offset = offset;
            let rows = ctx.answer(&req).response.unwrap().results;
            assert_eq!(
                rows.iter().map(|r| r.size.unwrap()).collect::<Vec<_>>(),
                want
            );
        }
    }

    /// Three answers, and the third is the one that has to be distinguishable:
    /// "no root recorded" is not "the disk is gone". A daemon that conflates
    /// them marks every row of a working index as unopenable.
    #[test]
    fn a_volume_is_gone_only_when_its_root_is_missing() {
        let base = std::env::temp_dir().join(format!("ff-vol-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();

        assert!(!volume_gone(&base), "a mounted tree is not gone");
        assert!(!volume_gone(Path::new("")), "no recorded root is not gone");

        std::fs::remove_dir_all(&base).unwrap();
        assert!(
            volume_gone(&base),
            "an unplugged volume leaves a root that no longer exists"
        );
    }

    /// A daemon started before the field existed sends a reply without it.
    /// Refusing to parse that would turn "I cannot tell you my build" into
    /// "this daemon is unusable", which is the opposite of what it is for.
    #[test]
    fn a_reply_from_a_daemon_without_a_build_still_parses() {
        let json = r#"{"ok":true,"error":null,"nodes":7,"response":null}"#;
        let r: Reply = serde_json::from_str(json).expect("an older reply must parse");
        assert_eq!(r.nodes, 7);
        assert_eq!(r.build, None);
        assert_eq!(r.mapped_bytes, 0);
        assert_eq!(
            compare_builds(r.build.as_ref(), None),
            BuildState::Unreported
        );
    }

    /// The identity of a binary built from source is its file: same size and
    /// same mtime is the same build, anything else is not.
    #[test]
    fn a_build_is_compared_by_file_size_and_mtime() {
        let a = Build {
            exe: "/x/fastfind".into(),
            size: 10,
            mtime: 100,
        };
        let same = a.clone();
        let newer = Build {
            mtime: 200,
            ..a.clone()
        };
        let bigger = Build {
            size: 11,
            ..a.clone()
        };
        assert_eq!(compare_builds(Some(&a), Some(&same)), BuildState::Same);
        assert_eq!(
            compare_builds(Some(&a), Some(&newer)),
            BuildState::Stale {
                daemon: a.clone(),
                mine: Some(newer)
            }
        );
        assert!(matches!(
            compare_builds(Some(&a), Some(&bigger)),
            BuildState::Stale { .. }
        ));
        // The daemon answered and this process cannot say what it is: the
        // daemon's answer is the only one there is, and it is not provably this
        // file, so it is reported rather than assumed equal.
        assert!(matches!(
            compare_builds(Some(&a), None),
            BuildState::Stale { .. }
        ));
    }

    /// The two ways this can be wrong are both silent: counting the daemon that
    /// is up (so the number never reaches zero) or missing the ones that died
    /// (so it never grows). One live endpoint, one dead file, and one name that
    /// is not ours.
    #[cfg(unix)]
    #[test]
    fn leftovers_are_the_sockets_nobody_answers_on() {
        let dir = std::env::temp_dir().join(format!("ff-ipc-leftover-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        // Alive: a bound listener, which is what a running daemon has.
        let live = dir.join("fastfind-aaaa.sock");
        let _listener = std::os::unix::net::UnixListener::bind(&live).unwrap();

        // Dead: a socket file whose process is gone. `bind` then drop leaves
        // exactly that, and connecting to it is refused.
        let dead = dir.join("fastfind-bbbb.sock");
        {
            let _l = std::os::unix::net::UnixListener::bind(&dead).unwrap();
        }

        // Not ours: same suffix, wrong prefix.
        std::fs::write(dir.join("other-cccc.sock"), b"").unwrap();

        let (count, oldest) = leftover_sockets(&dir, &live);
        assert_eq!(count, 1, "only the dead one counts");
        assert!(oldest.is_some());

        // A live endpoint is not a leftover whether or not it is the one
        // excluded: the question is "does anything still answer here", not
        // "is this the daemon I already know about".
        let (count, _) = leftover_sockets(&dir, Path::new("/nonexistent.sock"));
        assert_eq!(
            count, 1,
            "a socket something answers on is never a leftover"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The sweep is the other half of `leftover_sockets`: that one reports, this
    /// one removes, and it must never remove a socket something answers on.
    #[cfg(unix)]
    #[test]
    fn the_sweep_removes_the_dead_and_leaves_the_living() {
        let dir = std::env::temp_dir().join(format!("ff-ipc-sweep-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let live = dir.join("fastfind-live.sock");
        let _listener = std::os::unix::net::UnixListener::bind(&live).unwrap();

        let dead = dir.join("fastfind-dead.sock");
        {
            let _l = std::os::unix::net::UnixListener::bind(&dead).unwrap();
        }

        let other = dir.join("other-not-ours.sock");
        std::fs::write(&other, b"").unwrap();

        assert_eq!(sweep_stale_sockets(&dir, &live), 1, "only the dead one");
        assert!(dead.exists() == false, "the corpse should be gone");
        assert!(live.exists(), "a live endpoint must survive");
        assert!(other.exists(), "a name that is not ours must survive");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_missing_directory_is_zero_not_an_error() {
        let (count, oldest) =
            leftover_sockets(Path::new("/nonexistent-dir-for-ff"), Path::new("/x"));
        assert_eq!(count, 0);
        assert!(oldest.is_none());
    }
}
