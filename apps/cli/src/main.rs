//! `fastfind` — Phase 0 command line.
//!
//! Deliberately UI-free. Before any Tauri window exists, this is the tool that
//! answers the only question that matters for the project: *is the engine fast
//! and correct enough to be worth building a product around?*
//!
//! ```text
//! fastfind index  <path> [--db DIR]
//! fastfind search <query> [--db DIR] [--limit N] [--stat] [--json]
//! fastfind stats  [--db DIR]
//! fastfind bench  [--db DIR] [-n ITER] [--limit N]
//! fastfind verify [--db DIR]
//! ```

use std::path::{Path, PathBuf};
use std::time::Instant;

use fastfind_core::checkpoint::Checkpoint;
use fastfind_core::model::{is_dir, now_unix, SIZE_UNKNOWN, TIME_UNKNOWN};
use fastfind_core::{search, snapshot, IndexBuilder, Query, Snapshot};

fn main() {
    let argv: Vec<String> = std::env::args().skip(1).collect();
    if argv.is_empty() {
        usage();
        std::process::exit(2);
    }
    let code = match argv[0].as_str() {
        "index" => cmd_index(&argv[1..]),
        "search" => cmd_search(&argv[1..]),
        "stats" => cmd_stats(&argv[1..]),
        "bench" => cmd_bench(&argv[1..]),
        "verify" => cmd_verify(&argv[1..]),
        "-h" | "--help" | "help" => {
            usage();
            0
        }
        "-V" | "--version" | "version" => {
            println!("fastfind {}", env!("CARGO_PKG_VERSION"));
            0
        }
        other => {
            eprintln!("unknown command: {other}");
            usage();
            2
        }
    };
    std::process::exit(code);
}

fn usage() {
    eprintln!(
        "fastfind {} — instant local file search

USAGE
  fastfind index  <path>            build or rebuild the index for <path>
  fastfind search <query>           query the index
  fastfind stats                    index statistics and memory footprint
  fastfind bench                    latency benchmark suite
  fastfind verify                   check index invariants

OPTIONS
  --db <dir>        index directory (default: ~/.fastfind)
  --limit <n>       max results (default 20)
  --stat            fill size/mtime by stat-ing the result files
  --json            machine-readable output
  -n <iterations>   bench iterations (default 200)

QUERY SYNTAX
  chrome                  substring on the file name
  name:=chrome.exe        exact name
  *.png  chrome*  rep?rt  wildcards
  ext:png,mp4             extension set
  path:project            substring on the full path
  size:>1GB  size:<10mb   size comparison
  modified:<7d  created:>2024-01-01
  type:image  is:dir  is:hidden
  a b                     AND      a | b   OR      !a  -a   NOT      (a|b) c",
        env!("CARGO_PKG_VERSION")
    );
}

// ------------------------------------------------------------- commands ----

fn cmd_index(argv: &[String]) -> i32 {
    let args = Args::parse(argv);
    let target = match args.pos.first() {
        Some(t) => t.clone(),
        None => {
            eprintln!("index: missing <path>");
            return 2;
        }
    };
    let db = args.db_dir();
    let root = std::fs::canonicalize(&target).unwrap_or_else(|_| PathBuf::from(&target));

    println!("scanning {}", root.display());
    let volume_id = fnv32(root.to_string_lossy().as_bytes());
    let mut builder = IndexBuilder::new(1 << 16, volume_id, fastfind_platform::separator());

    let scan_started = Instant::now();
    let report = match fastfind_platform::scan(&root, &mut |e| {
        builder.upsert(
            e.frn,
            e.parent_frn,
            e.name,
            e.size,
            e.mtime,
            e.ctime,
            e.attrs,
        );
    }) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("scan failed: {e}");
            return 1;
        }
    };
    let scan_ms = scan_started.elapsed();

    let build_started = Instant::now();
    let snap = builder.finish();
    let build_ms = build_started.elapsed();

    let stats = snap.stats();
    let dir = volume_dir(&db, &root);
    let snap_path = dir.join("snapshot.bin");
    if let Err(e) = snapshot::save(&snap, &snap_path) {
        eprintln!("cannot write snapshot: {e}");
        return 1;
    }
    let snap_bytes = std::fs::metadata(&snap_path).map(|m| m.len()).unwrap_or(0);

    let mut cp = Checkpoint::new(volume_id);
    cp.generation = snap.generation;
    cp.node_count = stats.nodes as u64;
    cp.index_version = fastfind_core::checkpoint::INDEX_VERSION;
    if let Err(e) = cp.save(&dir.join("checkpoint.bin")) {
        eprintln!("cannot write checkpoint: {e}");
        return 1;
    }

    println!(
        "  files      {:>12}\n  dirs       {:>12}\n  scan       {:>12}\n  build      {:>12}",
        num(report.files),
        num(report.dirs),
        ms(scan_ms),
        ms(build_ms)
    );
    if report.errors > 0 {
        println!("  skipped    {:>12} (unreadable)", num(report.errors));
    }
    println!(
        "  nodes      {:>12}\n  names      {:>12}  arena {}\n  index      {:>12}  {} trigrams, {} postings\n  total RAM  {:>12}",
        num(stats.nodes as u64),
        num(stats.names as u64),
        human_bytes(stats.name_arena_bytes as u64),
        human_bytes(stats.index_bytes as u64),
        num(stats.trigrams as u64),
        num(stats.postings as u64),
        human_bytes(stats.total_bytes() as u64)
    );
    println!(
        "  snapshot   {:>12}  {}\n  checkpoint {:>12}  generation {}",
        human_bytes(snap_bytes),
        snap_path.display(),
        "written",
        snap.generation
    );
    0
}

fn cmd_search(argv: &[String]) -> i32 {
    let args = Args::parse(argv);
    if args.pos.is_empty() {
        eprintln!("search: missing <query>");
        return 2;
    }
    let query = args.pos.join(" ");
    let limit: usize = args
        .flag("limit")
        .and_then(|s| s.parse().ok())
        .unwrap_or(20);
    let db = args.db_dir();
    let dir = find_index_dir(&db, args.flag("volume"));
    let snap_path = dir.join("snapshot.bin");

    let load_started = Instant::now();
    let snap = match snapshot::load(&snap_path) {
        Ok(s) => s,
        Err(e) => {
            eprintln!(
                "no usable index at {}\n  {e}\n  run: fastfind index <path>",
                snap_path.display()
            );
            return 1;
        }
    };
    let load_us = load_started.elapsed().as_micros();

    let now = now_unix();
    let q = Query::parse(&query, now);
    let search_started = Instant::now();
    let (hits, stats) = search(&snap, &q, limit);
    let took_us = search_started.elapsed().as_micros();

    if args.has("json") {
        print_json(&snap, &hits, took_us, load_us, &stats);
    } else {
        for h in &hits {
            let path = snap.path_of(h.node);
            let mut size = snap.table.size[h.node as usize];
            let mut mtime = snap.table.mtime[h.node as usize];
            // Phase 0 bridge for the metadata gap: stat only the rows we show.
            if args.has("stat") && size == SIZE_UNKNOWN {
                if let Ok(md) = std::fs::metadata(&path) {
                    size = if md.is_dir() { SIZE_UNKNOWN } else { md.len() };
                    mtime = md
                        .modified()
                        .ok()
                        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                        .map(|d| d.as_secs() as i64)
                        .unwrap_or(TIME_UNKNOWN);
                }
            }
            println!(
                "{:>10}  {:>16}  {}",
                size_label(size),
                fmt_time(mtime),
                path
            );
        }
        eprintln!(
            "\n{} hit(s) · {} candidate(s){} · search {} · load {}",
            hits.len(),
            num(stats.candidates as u64),
            if stats.full_scan { " (full scan)" } else { "" },
            us(took_us),
            ms(std::time::Duration::from_micros(load_us as u64))
        );
    }
    0
}

fn cmd_stats(argv: &[String]) -> i32 {
    let args = Args::parse(argv);
    let db = args.db_dir();
    let dir = find_index_dir(&db, args.flag("volume"));
    let snap_path = dir.join("snapshot.bin");
    let snap = match snapshot::load(&snap_path) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("no usable index at {}: {e}", snap_path.display());
            return 1;
        }
    };
    let s = snap.stats();
    let bytes = std::fs::metadata(&snap_path).map(|m| m.len()).unwrap_or(0);
    println!("index       {}", snap_path.display());
    println!("built       {}", fmt_time(snap.built_at));
    println!("generation  {}", snap.generation);
    println!("nodes       {}", num(s.nodes as u64));
    println!("  files     {}", num(s.files as u64));
    println!("  dirs      {}", num(s.dirs as u64));
    println!("roots       {}", snap.roots.len());
    println!(
        "names       {} unique (arena {})",
        num(s.names as u64),
        human_bytes(s.name_arena_bytes as u64)
    );
    println!("table       {}", human_bytes(s.table_bytes as u64));
    println!("name index  {}", human_bytes(s.index_bytes as u64));
    println!("  trigrams  {}", num(s.trigrams as u64));
    println!("  postings  {}", num(s.postings as u64));
    println!("total RAM   {}", human_bytes(s.total_bytes() as u64));
    println!("snapshot    {}", human_bytes(bytes));
    println!(
        "per node    {:.1} bytes (excluding name arena)",
        s.table_bytes as f64 / s.nodes.max(1) as f64
    );
    0
}

fn cmd_bench(argv: &[String]) -> i32 {
    let args = Args::parse(argv);
    let db = args.db_dir();
    let iter: usize = args.flag("n").and_then(|s| s.parse().ok()).unwrap_or(200);
    let limit: usize = args
        .flag("limit")
        .and_then(|s| s.parse().ok())
        .unwrap_or(20);
    let dir = find_index_dir(&db, args.flag("volume"));
    let snap_path = dir.join("snapshot.bin");

    let t = Instant::now();
    let snap = match snapshot::load(&snap_path) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("no usable index at {}: {e}", snap_path.display());
            return 1;
        }
    };
    let load_ms = t.elapsed().as_secs_f64() * 1000.0;

    let queries = [
        "chrome",
        "name:=chrome.exe",
        "chrome*",
        "*.png",
        "ext:rs",
        "path:project",
        "size:>1MB",
        "modified:<7d",
        "type:image",
        "a",
        "zzzz-no-such-file",
    ];

    println!(
        "snapshot {} · {} nodes · {} names · load {:.1} ms · {} iterations\n",
        human_bytes(std::fs::metadata(&snap_path).map(|m| m.len()).unwrap_or(0)),
        num(snap.table.len() as u64),
        num(snap.names.len() as u64),
        load_ms,
        iter
    );
    println!(
        "{:<26} {:>9} {:>9} {:>9} {:>10} {:>8}",
        "query", "p50", "p95", "min", "candidates", "hits"
    );
    println!("{}", "-".repeat(76));

    let now = now_unix();
    for raw in queries {
        let q = Query::parse(raw, now);
        let mut samples: Vec<u128> = Vec::with_capacity(iter);
        let mut candidates = 0usize;
        let mut hits = 0usize;
        for _ in 0..iter {
            let t = Instant::now();
            let (h, st) = search(&snap, &q, limit);
            samples.push(t.elapsed().as_nanos());
            candidates = st.candidates;
            hits = h.len();
        }
        samples.sort_unstable();
        let p = |q: f64| samples[((samples.len() - 1) as f64 * q) as usize];
        println!(
            "{:<26} {:>9} {:>9} {:>9} {:>10} {:>8}",
            raw,
            ns(p(0.50)),
            ns(p(0.95)),
            ns(samples[0]),
            num(candidates as u64),
            hits
        );
    }
    0
}

fn cmd_verify(argv: &[String]) -> i32 {
    let args = Args::parse(argv);
    let db = args.db_dir();
    let dir = find_index_dir(&db, args.flag("volume"));
    let snap_path = dir.join("snapshot.bin");
    let snap = match snapshot::load(&snap_path) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("no usable index at {}: {e}", snap_path.display());
            return 1;
        }
    };

    let mut problems = 0;
    let n = snap.table.len();
    for node in 0..n {
        let p = snap.table.parent[node];
        if p != fastfind_core::NODE_NONE && (p as usize) >= n {
            eprintln!("node {node}: parent {p} out of range");
            problems += 1;
        }
        // Every chain must terminate; a cycle would hang path reconstruction.
        let mut cur = node as u32;
        let mut hops = 0;
        loop {
            let p = snap.table.parent[cur as usize];
            if p == fastfind_core::NODE_NONE || p == cur {
                break;
            }
            cur = p;
            hops += 1;
            if hops > 4096 {
                eprintln!("node {node}: parent chain too deep (possible cycle)");
                problems += 1;
                break;
            }
        }
        let nid = snap.table.name[node];
        if (nid as usize) >= snap.names.len() {
            eprintln!("node {node}: name id {nid} out of range");
            problems += 1;
        }
    }

    // Every node must be reachable from a root, and every node must appear in
    // exactly one name posting list.
    let mut seen = vec![false; n];
    let children = fastfind_core::table::ChildrenIndex::build(&snap.table);
    let mut stack: Vec<u32> = snap.roots.clone();
    while let Some(node) = stack.pop() {
        if seen[node as usize] {
            continue;
        }
        seen[node as usize] = true;
        for &c in children.children(node) {
            if !seen[c as usize] {
                stack.push(c);
            }
        }
    }
    let orphans = seen.iter().filter(|s| !**s).count();
    if orphans > 0 {
        eprintln!("{orphans} node(s) unreachable from any root");
        problems += orphans as i32;
    }

    let mut posted = 0usize;
    for nid in 0..snap.names.len() as u32 {
        posted += snap.index.nodes_with_name(nid).len();
    }
    if posted != n {
        eprintln!("name postings cover {posted} nodes, table has {n}");
        problems += 1;
    }

    if problems == 0 {
        println!(
            "ok · {} nodes · {} roots · {} names · all chains terminate, all postings consistent",
            num(n as u64),
            snap.roots.len(),
            num(snap.names.len() as u64)
        );
        0
    } else {
        eprintln!("{problems} problem(s) found");
        1
    }
}

// -------------------------------------------------------------- helpers ----

fn print_json(
    snap: &Snapshot,
    hits: &[fastfind_core::Hit],
    took_us: u128,
    load_us: u128,
    stats: &fastfind_core::SearchStats,
) {
    let mut out = String::from("{\"results\":[");
    for (i, h) in hits.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        out.push_str(&format!(
            "{{\"path\":\"{}\",\"score\":{},\"size\":{},\"is_dir\":{}}}",
            escape(&snap.path_of(h.node)),
            h.score,
            snap.table.size[h.node as usize],
            is_dir(snap.table.attrs[h.node as usize])
        ));
    }
    out.push_str(&format!(
        "],\"took_us\":{took_us},\"load_us\":{load_us},\"candidates\":{}}}",
        stats.candidates
    ));
    println!("{out}");
}

fn escape(s: &str) -> String {
    let mut o = String::with_capacity(s.len() + 8);
    for c in s.chars() {
        match c {
            '"' => o.push_str("\\\""),
            '\\' => o.push_str("\\\\"),
            '\n' => o.push_str("\\n"),
            c if (c as u32) < 0x20 => o.push_str(&format!("\\u{:04x}", c as u32)),
            c => o.push(c),
        }
    }
    o
}

fn fnv32(b: &[u8]) -> u32 {
    let mut h: u32 = 0x811c_9dc5;
    for &c in b {
        h ^= c as u32;
        h = h.wrapping_mul(0x0100_0193);
    }
    h
}

fn default_db() -> PathBuf {
    let home = std::env::var("HOME")
        .or_else(|_| std::env::var("USERPROFILE"))
        .unwrap_or_else(|_| ".".to_string());
    PathBuf::from(home).join(".fastfind")
}

fn slug(path: &Path) -> String {
    let s = path.to_string_lossy();
    let mut out = String::with_capacity(64);
    let mut last_sep = false;
    for c in s.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c);
            last_sep = false;
        } else if !last_sep {
            out.push('_');
            last_sep = true;
        }
        if out.len() >= 64 {
            break;
        }
    }
    let trimmed = out.trim_matches('_').to_string();
    if trimmed.is_empty() {
        "root".to_string()
    } else {
        trimmed
    }
}

fn volume_dir(db: &Path, root: &Path) -> PathBuf {
    db.join(slug(root))
}

/// With one index on disk, use it. With several, prefer `--volume`, else the
/// most recently built one.
fn find_index_dir(db: &Path, volume: Option<&str>) -> PathBuf {
    if let Some(v) = volume {
        return db.join(slug(Path::new(v)));
    }
    let mut best: Option<(std::time::SystemTime, PathBuf)> = None;
    if let Ok(rd) = std::fs::read_dir(db) {
        for ent in rd.flatten() {
            let p = ent.path().join("snapshot.bin");
            if let Ok(md) = std::fs::metadata(&p) {
                if let Ok(modified) = md.modified() {
                    if best.as_ref().map(|(t, _)| modified > *t).unwrap_or(true) {
                        best = Some((modified, ent.path()));
                    }
                }
            }
        }
    }
    best.map(|(_, p)| p).unwrap_or_else(|| db.to_path_buf())
}

fn num(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(c);
    }
    out
}

fn human_bytes(n: u64) -> String {
    const U: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut v = n as f64;
    let mut i = 0;
    while v >= 1024.0 && i < U.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 {
        format!("{n} B")
    } else {
        format!("{v:.1} {}", U[i])
    }
}

fn size_label(size: u64) -> String {
    if size == SIZE_UNKNOWN {
        "-".to_string()
    } else {
        human_bytes(size)
    }
}

fn ms(d: std::time::Duration) -> String {
    if d.as_secs() >= 1 {
        format!("{:.2} s", d.as_secs_f64())
    } else {
        format!("{} ms", d.as_millis())
    }
}

fn us(us: u128) -> String {
    if us >= 1000 {
        format!("{:.2} ms", us as f64 / 1000.0)
    } else {
        format!("{us} µs")
    }
}

fn ns(n: u128) -> String {
    if n >= 1_000_000 {
        format!("{:.2} ms", n as f64 / 1_000_000.0)
    } else if n >= 1000 {
        format!("{:.1} µs", n as f64 / 1000.0)
    } else {
        format!("{n} ns")
    }
}

fn fmt_time(ts: i64) -> String {
    if ts == TIME_UNKNOWN {
        return "-".to_string();
    }
    let days = ts.div_euclid(86_400);
    let secs = ts.rem_euclid(86_400);
    let (y, m, d) = civil_from_days(days);
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}",
        y,
        m,
        d,
        secs / 3600,
        (secs % 3600) / 60
    )
}

fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (if m <= 2 { y + 1 } else { y }, m, d)
}

struct Args {
    pos: Vec<String>,
    flags: Vec<(String, String)>,
}

impl Args {
    fn parse(argv: &[String]) -> Args {
        let mut pos = Vec::new();
        let mut flags = Vec::new();
        let mut i = 0;
        while i < argv.len() {
            let a = &argv[i];
            if let Some(rest) = a.strip_prefix("--") {
                if let Some((k, v)) = rest.split_once('=') {
                    flags.push((k.to_string(), v.to_string()));
                } else if i + 1 < argv.len() && !argv[i + 1].starts_with('-') {
                    flags.push((rest.to_string(), argv[i + 1].clone()));
                    i += 1;
                } else {
                    flags.push((rest.to_string(), "true".to_string()));
                }
            } else if a == "-n" && i + 1 < argv.len() {
                flags.push(("n".to_string(), argv[i + 1].clone()));
                i += 1;
            } else {
                pos.push(a.clone());
            }
            i += 1;
        }
        Args { pos, flags }
    }

    fn flag(&self, key: &str) -> Option<&str> {
        self.flags
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.as_str())
    }

    fn has(&self, key: &str) -> bool {
        self.flags.iter().any(|(k, _)| k == key)
    }

    fn db_dir(&self) -> PathBuf {
        self.flag("db")
            .map(PathBuf::from)
            .unwrap_or_else(default_db)
    }
}
