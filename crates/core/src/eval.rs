//! Query evaluation: seed candidate set from the index, then filter and rank.
//!
//! The execution shape mirrors how the index is built:
//!
//! ```text
//! query ──▶ pick most selective name pattern ──▶ index lookup ──▶ [node ids]
//!                                                                     │
//!                                       remaining predicates ◀────────┘
//!                                                                     │
//!                                              score + top-N heap ◀────┘
//! ```
//!
//! Two things keep a query that has no usable name term off the generic
//! evaluator: `ext:`/`type:` are answered from the unique names (an extension is
//! the tail of a name), and column-only predicates (`size:`, `modified:`,
//! `is:dir`, …) are turned into a bitset before anything is scored. Both are
//! candidate generators, so they can only ever hand the evaluator a superset.
//! See docs/PHASE3.md for why neither of them is an inverted index.

use std::cmp::Reverse;
use std::collections::BinaryHeap;

use crate::engine::Snapshot;
use crate::model::*;
use crate::query::*;
use crate::table::FileTable;

#[derive(Debug, Clone, Copy)]
pub struct Hit {
    pub node: NodeId,
    pub score: i32,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct SearchStats {
    /// Size of the candidate set produced by the index.
    pub candidates: usize,
    /// How many full predicate evaluations actually ran.
    pub evaluated: usize,
    /// `true` when every node in the table was visited.
    pub full_scan: bool,
    /// `true` when a column bitset narrowed the scan before evaluation. The two
    /// are mutually exclusive: a prefiltered query still walks the columns, but
    /// it does not evaluate the expression per node.
    pub prefiltered: bool,
    /// `true` when the page is *not* ranked: it is the first `limit` matches in
    /// index order, and `candidates` is the exact number of matches.
    ///
    /// Only the one-byte query takes this path — see `one_byte_name_query`.
    pub unranked: bool,
}

/// Keep the smallest keys from the complete match set. The caller supplies
/// a stable tie-breaker shared with its cross-volume merge.
pub fn ordered_hits<K: Ord>(
    snap: &Snapshot,
    q: &Query,
    keep: usize,
    mut key: impl FnMut(NodeId) -> K,
) -> (Vec<Hit>, SearchStats) {
    let mut heap = BinaryHeap::new();
    let mut stats = SearchStats::default();
    let mut ctx = Ctx {
        snap,
        now: q.now,
        buf: Vec::new(),
        spans: Vec::new(),
    };
    let mut visit = |node| {
        if snap.table.is_deleted(node) || !ctx.eval(&q.expr, node) {
            return;
        }
        stats.evaluated += 1;
        let item = (key(node), node);
        if heap.len() < keep {
            heap.push(item)
        } else if let Some(mut worst) = heap.peek_mut() {
            if item < *worst {
                *worst = item;
            }
        }
    };
    if let Some(seed) = seed_candidates(snap, &q.expr) {
        for &node in &seed.nodes {
            visit(node);
        }
        for &node in &snap.delta {
            if seed.nodes.binary_search(&node).is_err() {
                visit(node);
            }
        }
    } else {
        stats.full_scan = true;
        for node in 0..snap.table.len() as NodeId {
            visit(node);
        }
    }
    stats.candidates = stats.evaluated;
    (
        heap.into_sorted_vec()
            .into_iter()
            .map(|(_, node)| Hit { node, score: 0 })
            .collect(),
        stats,
    )
}

/// Top `limit` hits.
pub fn search(snap: &Snapshot, q: &Query, limit: usize) -> (Vec<Hit>, SearchStats) {
    search_page(snap, q, limit, 0)
}

/// Top `limit` hits, skipping the first `offset`.
///
/// Paging is done *inside* the ranking pass, not by re-running the query: the
/// heap keeps `limit + offset` entries and the first `offset` are dropped after
/// the sort. Skipping results therefore costs memory proportional to the page
/// depth, not a second scan of the corpus — which matters because a broad query
/// has no cheap way to resume "after this node".
pub fn search_page(
    snap: &Snapshot,
    q: &Query,
    limit: usize,
    offset: usize,
) -> (Vec<Hit>, SearchStats) {
    let limit = limit.max(1);
    let keep = limit.saturating_add(offset);
    let mut stats = SearchStats::default();

    // Before the seed, because the seed is the expensive half: for a one-byte
    // needle `scan_names` builds a two-million-node candidate list that the
    // ranked path then scores one node at a time. This path does not need the
    // list at all — it counts matches and keeps the first page — so building it
    // would be the whole cost with none of the benefit.
    if let Some(needle) = one_byte_name_query(&q.expr) {
        return index_order_page(snap, q, needle, limit, offset, stats);
    }

    let (seed, kind, literal, proven) = match seed_candidates(snap, &q.expr) {
        Some(seed) => {
            stats.candidates = seed.nodes.len();
            (
                Some(seed.nodes),
                seed.kind,
                seed.literal,
                // A bare `path:foo` is answered by "every node under a directory
                // whose name contains foo", a bare `ext:`/`type:` by "every node
                // whose extension is one of these", and a short name needle by a
                // scan of the unique names with the same `contains` test the
                // evaluator would run. All three constructions *prove* the
                // matcher, so the per-candidate work — rebuilding a path,
                // re-deriving an extension, re-scanning the name — is skipped.
                seed.by_construction && fully_proven(&q.expr),
            )
        }
        None => {
            stats.full_scan = true;
            (None, MatchKind::Substring, Vec::new(), false)
        }
    };

    let mut ctx = Ctx {
        snap,
        now: q.now,
        buf: Vec::with_capacity(256),
        spans: Vec::with_capacity(32),
    };
    // A top-N heap of `(score, Reverse(node))`: the minimum is the lowest score,
    // and among equal scores the *largest* node id, so a tie at the boundary
    // evicts the later node. That is exactly the order the final sort produces
    // (score descending, then node id ascending), which is what makes "keep the
    // best N as you go" equivalent to "score everything, then sort".
    let mut heap: BinaryHeap<Reverse<Key>> = BinaryHeap::with_capacity(keep + 1);
    // The worst key currently kept. `None` until the heap fills, which is what
    // makes the early-out below free for small candidate sets.
    let mut floor: Option<Key> = None;

    // `trusted` is passed per node rather than captured: it is only sound for
    // nodes the seed actually produced. A node added since the index was built
    // has no postings, so its presence in `delta` proves nothing about whether it
    // matches — skipping the predicate for those would return false positives
    // (a file created outside `Documents/` answering `path:Documents`).
    let mut consider = |node: NodeId, ctx: &mut Ctx, trusted: bool| {
        let t = &ctx.snap.table;
        if t.is_deleted(node) {
            return;
        }
        if !(trusted || ctx.eval(&q.expr, node)) {
            return;
        }
        stats.evaluated += 1;

        let i = node as usize;
        // One name lookup serves both the match-kind upgrade and the length
        // bonus. They used to be two independent `names.get` calls on the same
        // node — two dependent loads of the same cache line, and on a broad
        // query that is 350k of them.
        let name = ctx.snap.names.get(t.name[i]);
        // A substring query whose needle equals the whole name is really an
        // exact hit — rank it that way. Without this, a directory named exactly
        // "Chrome" sorts below "chrome_setup.exe".
        let eff = if literal.is_empty() {
            kind
        } else if eq_fold(name, &literal) {
            MatchKind::Exact
        } else if starts_with_fold(name, &literal) {
            MatchKind::Prefix
        } else {
            kind
        };
        let depth = t.depth[i].min(10) as i32;
        let key: Key = (score(t, i, name.len(), depth, eff, ctx.now), Reverse(node));

        // Reject before touching the heap. Pushing and then popping is two sift
        // operations per candidate, and on a query that matches a third of the
        // corpus almost every one of them is a candidate that was never going to
        // make the top 20.
        if let Some(f) = floor {
            if key <= f {
                return;
            }
        }
        heap.push(Reverse(key));
        if heap.len() > keep {
            heap.pop();
        }
        if heap.len() == keep {
            floor = heap.peek().map(|r| r.0);
        }
    };

    match seed {
        Some(nodes) => {
            for &node in &nodes {
                consider(node, &mut ctx, proven);
            }
            // The index is only a candidate generator. Nodes inserted or renamed
            // since it was built have no postings, so they are evaluated here.
            // `delta` is empty on a freshly built snapshot, which is the common
            // case and costs one branch.
            if !snap.delta.is_empty() {
                for &node in &snap.delta {
                    if nodes.binary_search(&node).is_err() {
                        consider(node, &mut ctx, false);
                    }
                }
                stats.candidates += snap.delta.len();
            }
        }
        None => {
            // No name term at all: `size:>1GB`, `modified:<7d`, `is:dir`. The
            // generic evaluator costs a call and an enum dispatch per node, which
            // on a 500k-node corpus is 60x the cost of touching the column
            // itself. Turn the column predicates into a byte mask first and only
            // the survivors reach the evaluator.
            let narrow = column_candidates(snap, &q.expr, q.now);
            match narrow {
                Some(nodes) => {
                    stats.prefiltered = true;
                    stats.full_scan = false;
                    stats.candidates = nodes.len();
                    for node in nodes {
                        consider(node, &mut ctx, false);
                    }
                }
                None => {
                    for node in 0..snap.table.len() as NodeId {
                        consider(node, &mut ctx, false);
                    }
                }
            }
        }
    }

    let mut hits: Vec<Hit> = heap
        .into_iter()
        .map(|Reverse((score, Reverse(node)))| Hit { node, score })
        .collect();

    hits.sort_unstable_by(|a, b| b.score.cmp(&a.score).then(a.node.cmp(&b.node)));
    if offset > 0 {
        // The heap kept `limit + offset`, so after the sort the page is a
        // contiguous slice. Draining in place avoids a second allocation.
        let skip = offset.min(hits.len());
        hits.drain(..skip);
    }
    (hits, stats)
}

/// Does one node satisfy `expr`?
///
/// The engines disagree about how to *find* candidates — the native engine seeds
/// from trigrams, the content engine from BM25 — but a filter has to mean the
/// same thing in both. This is that one meaning: the same `Matcher` code the
/// native scan runs, callable on a single node.
///
/// Cost is a path reconstruction for `path:` and nothing else for the rest, so
/// it is meant for a result page (tens of rows), not a corpus.
pub fn eval_node(snap: &Snapshot, expr: &Expr, node: NodeId, now: i64) -> bool {
    let mut ctx = Ctx {
        snap,
        now,
        buf: Vec::with_capacity(256),
        spans: Vec::with_capacity(32),
    };
    ctx.eval(expr, node)
}

// ------------------------------------------------------- column pre-filter ---

/// A predicate that reads exactly one table column.
///
/// These are the terms that can be answered without names, paths or scoring, so
/// the whole corpus can be tested in a single pass over contiguous memory. The
/// point is not that the pass is cheap — it is that everything *else* the
/// evaluator does per node (a call, an enum dispatch, a deleted-check, a branch
/// on the match kind) costs an order of magnitude more than the column read.
#[derive(Clone, Copy)]
enum ColPred {
    Size(CmpOp, u64),
    Modified(TimeSpec),
    Created(TimeSpec),
    Dir,
    File,
    Hidden,
}

impl ColPred {
    fn from_matcher(m: &Matcher) -> Option<ColPred> {
        Some(match m {
            Matcher::Size(op, want) => ColPred::Size(*op, *want),
            Matcher::Time(TimeField::Modified, s) => ColPred::Modified(*s),
            Matcher::Time(TimeField::Created, s) => ColPred::Created(*s),
            Matcher::Kind(Kind::Dir) => ColPred::Dir,
            Matcher::Kind(Kind::File) => ColPred::File,
            Matcher::Kind(Kind::Hidden) => ColPred::Hidden,
            _ => return None,
        })
    }

    /// Write one byte per node: 1 = passes, 0 = does not.
    ///
    /// `FIRST` selects between "this is the only predicate" and "and this into
    /// what the earlier predicates already decided". It is a const parameter so
    /// the loop body is a plain store in both cases.
    ///
    /// Bytes rather than bits, and the comparison resolved *before* the loop
    /// rather than inside it. Both are the difference between a vectorised pass
    /// and a scalar one, measured at 0.07 vs 0.44 ns per node (14x on a
    /// 500k-node column):
    ///
    /// - `acc[i] = (cond) as u8` is a branch-free store; `bits[i >> 6] |= 1 << (i
    ///   & 63)` has a variable shift and a read-modify-write.
    /// - A `match` on `CmpOp` or `TimeSpec` inside the loop is not unswitched by
    ///   LLVM, so every node pays a branch on a loop-invariant value and the
    ///   loop stays scalar. Dispatching first and passing a monomorphised closure
    ///   keeps one comparison per node.
    fn mark<const FIRST: bool>(self, t: &FileTable, now: i64, acc: &mut [u8]) {
        match self {
            ColPred::Size(op, want) => {
                // Keep the hot pass entirely u32, including the bound. Large
                // files are rare and patched afterwards; preserve earlier AND
                // predicates before overwriting their compact sentinels.
                let previous: Vec<u8> = if FIRST {
                    Vec::new()
                } else {
                    t.size
                        .large()
                        .iter()
                        .map(|&(node, _)| acc[node as usize])
                        .collect()
                };
                let col = t.size.small();
                let valid = crate::sizes::LARGE;
                if want < valid as u64 {
                    let bound = want as u32;
                    match op {
                        CmpOp::Lt => set::<FIRST, _>(acc, col, |s| s < bound),
                        CmpOp::Le => set::<FIRST, _>(acc, col, |s| s <= bound),
                        CmpOp::Gt => set::<FIRST, _>(acc, col, |s| s < valid && s > bound),
                        CmpOp::Ge => set::<FIRST, _>(acc, col, |s| s < valid && s >= bound),
                        CmpOp::Eq => set::<FIRST, _>(acc, col, |s| s == bound),
                    }
                } else {
                    match op {
                        CmpOp::Lt | CmpOp::Le => set::<FIRST, _>(acc, col, |s| s < valid),
                        _ => set::<FIRST, _>(acc, col, |_| false),
                    }
                }
                for (i, &(node, size)) in t.size.large().iter().enumerate() {
                    let passes = op.test_u64(size, want) as u8;
                    acc[node as usize] = if FIRST { passes } else { previous[i] & passes };
                }
            }

            ColPred::Modified(spec) => match spec {
                TimeSpec::Age(op, secs) => {
                    time_mask::<FIRST>(acc, &t.mtime, op, secs, |ts| now - ts)
                }
                TimeSpec::Between(a, b) => {
                    time_mask::<FIRST>(acc, &t.mtime, CmpOp::Ge, a, |ts| ts);
                    time_mask::<false>(acc, &t.mtime, CmpOp::Lt, b, |ts| ts)
                }
                TimeSpec::At(op, abs) => time_mask::<FIRST>(acc, &t.mtime, op, abs, |ts| ts),
            },
            ColPred::Created(spec) => match spec {
                TimeSpec::Age(op, secs) => {
                    time_mask::<FIRST>(acc, &t.ctime, op, secs, |ts| now - ts)
                }
                TimeSpec::Between(a, b) => {
                    time_mask::<FIRST>(acc, &t.ctime, CmpOp::Ge, a, |ts| ts);
                    time_mask::<false>(acc, &t.ctime, CmpOp::Lt, b, |ts| ts)
                }
                TimeSpec::At(op, abs) => time_mask::<FIRST>(acc, &t.ctime, op, abs, |ts| ts),
            },
            ColPred::Dir => set::<FIRST, _>(acc, &t.attrs, |a| is_dir(a as u32)),
            ColPred::File => set::<FIRST, _>(acc, &t.attrs, |a| !is_dir(a as u32)),
            ColPred::Hidden => set::<FIRST, _>(acc, &t.attrs, |a| is_hidden(a as u32)),
        }
    }
}

/// Mark a timestamp column.
///
/// The `TIME_UNKNOWN` test is not optional for *any* comparison: an unknown
/// timestamp has to fail `modified:>7d` just as it fails `modified:<7d`, because
/// the index does not know when the file was written. Mapping it to a sentinel
/// age instead would silently make `>` match every record the scanner could not
/// date — which on the NTFS path is all of them (docs/PHASE0.md, "metadata gap").
#[inline]
fn time_mask<const FIRST: bool>(
    acc: &mut [u8],
    col: &[u32],
    op: CmpOp,
    bound: i64,
    v: impl Fn(i64) -> i64,
) {
    match op {
        CmpOp::Lt => set::<FIRST, _>(acc, col, |ts| {
            ts != TIME_STAMP_UNKNOWN && v(ts as i64) < bound
        }),
        CmpOp::Le => set::<FIRST, _>(acc, col, |ts| {
            ts != TIME_STAMP_UNKNOWN && v(ts as i64) <= bound
        }),
        CmpOp::Gt => set::<FIRST, _>(acc, col, |ts| {
            ts != TIME_STAMP_UNKNOWN && v(ts as i64) > bound
        }),
        CmpOp::Ge => set::<FIRST, _>(acc, col, |ts| {
            ts != TIME_STAMP_UNKNOWN && v(ts as i64) >= bound
        }),
        CmpOp::Eq => set::<FIRST, _>(acc, col, |ts| {
            ts != TIME_STAMP_UNKNOWN && v(ts as i64) == bound
        }),
    }
}

/// One comparison per node, with the comparison already chosen.
#[inline]
fn set<const FIRST: bool, T: Copy>(acc: &mut [u8], col: &[T], f: impl Fn(T) -> bool) {
    for (slot, &v) in acc.iter_mut().zip(col) {
        if FIRST {
            *slot = f(v) as u8;
        } else {
            *slot &= f(v) as u8;
        }
    }
}

/// Column predicates that every match must satisfy.
///
/// Only terms reachable through top-level `AND`s qualify: under `OR` a predicate
/// is one alternative among several, and under `NOT` it is the opposite, so
/// using either as a filter would throw real matches away.
fn collect_col_preds(e: &Expr, out: &mut Vec<ColPred>) {
    match e {
        Expr::Term(m) => {
            if let Some(p) = ColPred::from_matcher(m) {
                out.push(p);
            }
        }
        Expr::And(v) => {
            for x in v {
                collect_col_preds(x, out);
            }
        }
        _ => {}
    }
}

/// Nodes that survive the column predicates, or `None` when the expression has
/// none and the caller has to scan.
///
/// The result is a superset of the true match set — every predicate used here is
/// necessary, so no match can be dropped — which is the only property a
/// candidate generator has to have.
fn column_candidates(snap: &Snapshot, e: &Expr, now: i64) -> Option<Vec<NodeId>> {
    let mut preds: Vec<ColPred> = Vec::new();
    collect_col_preds(e, &mut preds);
    let (first, rest) = preds.split_first()?;

    let t = &snap.table;
    let n = t.len();
    let mut acc = vec![0u8; n];
    first.mark::<true>(t, now, &mut acc);
    for p in rest {
        p.mark::<false>(t, now, &mut acc);
    }

    let mut out: Vec<NodeId> = Vec::new();
    // Eight nodes per branch instead of one. On a sparse predicate (0.6% of a
    // 500k corpus) a single-byte loop is one unpredictable-taken branch per
    // node; a word at a time makes 99.99% of the iterations a compare and a
    // skip, and only the rare non-zero word is expanded.
    let mut base: NodeId = 0;
    for chunk in acc.chunks_exact(8) {
        if u64::from_ne_bytes(chunk.try_into().unwrap()) != 0 {
            for (k, &v) in chunk.iter().enumerate() {
                if v != 0 {
                    let node = base + k as NodeId;
                    if !t.is_deleted(node) {
                        out.push(node);
                    }
                }
            }
        }
        base += 8;
    }
    for (k, &v) in acc[base as usize..].iter().enumerate() {
        if v != 0 {
            let node = base + k as NodeId;
            if !t.is_deleted(node) {
                out.push(node);
            }
        }
    }
    Some(out)
}

// ------------------------------------------------------------ ext / type ---

/// What an `ext:`/`type:` term accepts, as a test over an extension.
enum ExtSel<'a> {
    /// `ext:png`, `ext:png,mp4` — one or more patterns, any of which may match.
    Any(Vec<&'a Pattern>),
    /// `type:image` — a category, i.e. a fixed set of extensions.
    Type(FileType),
}

impl ExtSel<'_> {
    fn test(&self, ext: &[u8]) -> bool {
        match self {
            ExtSel::Any(ps) => ps.iter().any(|p| p.matches(ext)),
            ExtSel::Type(t) => FileType::from_ext_bytes(ext) == *t,
        }
    }

    /// Trigram needles that every acceptable name must contain.
    ///
    /// `None` means "not every member of this selection can be looked up", and
    /// the caller must fall back to the name scan: seeding from a partial set of
    /// needles would silently drop the members it could not name.
    ///
    /// A two-byte extension is looked up as `".rs"`, because the dot makes it
    /// three bytes. That is only sound when the pattern is anchored at the start
    /// of the extension: `ext:rs` means "extension *contains* rs", and a name
    /// like `lib.rsx` would be missed by a `".rs"` lookup, so the substring form
    /// has to keep the name scan.
    fn needles(&self) -> Option<Vec<Vec<u8>>> {
        let mut out: Vec<Vec<u8>> = Vec::new();
        let mut add = |lit: &[u8], anchored: bool| -> bool {
            match lit.len() {
                0 | 1 => false,
                2 if anchored => {
                    let mut n = Vec::with_capacity(3);
                    n.push(b'.');
                    n.extend_from_slice(lit);
                    out.push(n);
                    true
                }
                2 => false,
                _ => {
                    out.push(lit.to_vec());
                    true
                }
            }
        };
        let ok = match self {
            ExtSel::Any(ps) => {
                !ps.is_empty()
                    && ps.iter().all(|p| {
                        let anchored = matches!(p, Pattern::Exact(_) | Pattern::Prefix(_));
                        add(Pattern::longest_literal(p), anchored)
                    })
            }
            // `type:other` has no extension list by definition — "everything not
            // in a category" cannot be enumerated, so it has to be scanned.
            ExtSel::Type(t) => {
                !t.exts().is_empty() && t.exts().iter().all(|e| add(e.as_bytes(), true))
            }
        };
        if ok {
            Some(out)
        } else {
            None
        }
    }
}

/// The extension terms a seed may be built from.
///
/// `And` is searched because an ext term inside it is still necessary; `Or` only
/// qualifies when *every* branch is an ext term, otherwise a branch like `path:`
/// could match files with any extension at all.
fn ext_selection(e: &Expr) -> Option<ExtSel<'_>> {
    match e {
        Expr::Term(Matcher::Ext(p)) => Some(ExtSel::Any(vec![p])),
        Expr::Term(Matcher::Type(t)) => Some(ExtSel::Type(*t)),
        Expr::Or(v) => {
            let mut ps = Vec::with_capacity(v.len());
            for x in v {
                match x {
                    Expr::Term(Matcher::Ext(p)) => ps.push(p),
                    _ => return None,
                }
            }
            if ps.is_empty() {
                None
            } else {
                Some(ExtSel::Any(ps))
            }
        }
        Expr::And(v) => v.iter().find_map(ext_selection),
        _ => None,
    }
}

/// Candidates for `ext:` / `type:` without visiting every node.
///
/// An extension is the tail of a name, so the 132k unique names are enough — a
/// quarter of the nodes on a 500k corpus — and the name arena is contiguous, so
/// the reads are sequential where `ext_of(node)` per node is a random jump into
/// it. Extensions of three bytes or more also have a trigram, which turns the
/// scan into a posting-list walk; shorter ones (`.rs`, `.c`) fall back to the
/// name scan, which is still 4x cheaper than the node scan.
fn seed_from_ext(snap: &Snapshot, sel: &ExtSel) -> Seed {
    let idx = &snap.index;
    let mut ids: Vec<NameId> = Vec::new();

    match sel.needles() {
        Some(needles) => {
            for needle in &needles {
                if let Some(cands) = idx.substring_candidates(needle) {
                    ids.extend_from_slice(&cands);
                }
            }
            ids.sort_unstable();
            ids.dedup();
            // The trigram only proves the bytes are *somewhere* in the name; the
            // extension test is what makes it exact.
            ids.retain(|&nid| sel.test(ext_of_name(snap.names.get(nid))));
        }
        None => {
            // Some member of the selection has no trigram (`ext:c`, `ext:p*`).
            // Walk the names instead — still a quarter of the nodes.
            for &nid in idx.all_names() {
                if sel.test(ext_of_name(snap.names.get(nid))) {
                    ids.push(nid);
                }
            }
        }
    }

    let mut out: Vec<NodeId> = Vec::new();
    idx.collect_nodes_unsorted(&ids, &mut out);
    Seed {
        nodes: sorted_if_needed(snap, out),
        // Same ranking the full scan would have used: no literal, so every hit
        // scores as a plain substring match.
        kind: MatchKind::Substring,
        literal: Vec::new(),
        by_construction: true,
    }
}

/// Expressions whose candidate set *is* the answer, so membership needs no
/// further proof. Only shapes that the seed was built from on purpose belong
/// here — anything with a second term has to be evaluated.
fn fully_proven(e: &Expr) -> bool {
    match e {
        Expr::Term(Matcher::Path(Pattern::Substring(_))) => true,
        Expr::Term(Matcher::Ext(_)) | Expr::Term(Matcher::Type(_)) => true,
        // The seed is built from this very name pattern, and `by_construction`
        // records whether that build was exact for the pattern in question.
        Expr::Term(Matcher::Name(_)) => true,
        Expr::Or(v) => !v.is_empty() && v.iter().all(|x| matches!(x, Expr::Term(Matcher::Ext(_)))),
        _ => false,
    }
}

/// Does `node` satisfy `expr`, evaluated at `now`?
///
/// The single-node form of what the evaluator does per candidate, exposed so a
/// test can compare an indexed query against a brute-force scan. Slow by design:
/// it rebuilds paths and re-derives extensions for one node.
pub fn matches(snap: &Snapshot, expr: &Expr, node: NodeId, now: i64) -> bool {
    let mut ctx = Ctx {
        snap,
        now,
        buf: Vec::with_capacity(256),
        spans: Vec::with_capacity(32),
    };
    ctx.eval(expr, node)
}

struct Ctx<'a> {
    snap: &'a Snapshot,
    now: i64,
    buf: Vec<u8>,
    spans: Vec<(u32, u32)>,
}

impl Ctx<'_> {
    fn eval(&mut self, e: &Expr, node: NodeId) -> bool {
        match e {
            Expr::And(v) => v.iter().all(|x| self.eval(x, node)),
            Expr::Or(v) => v.iter().any(|x| self.eval(x, node)),
            Expr::Not(x) => !self.eval(x, node),
            Expr::Term(m) => self.term(m, node),
        }
    }

    fn term(&mut self, m: &Matcher, node: NodeId) -> bool {
        let snap = self.snap;
        let t = &snap.table;
        let i = node as usize;
        match m {
            Matcher::Regex(r) => {
                std::str::from_utf8(snap.names.get(t.name[i])).is_ok_and(|s| r.0.is_match(s))
            }
            Matcher::Name(p) => p.matches(snap.names.get(t.name[i])),
            Matcher::Path(p) => {
                snap.path_into_scratch(node, &mut self.spans, &mut self.buf);
                if snap.sep == b'\\' {
                    p.matches_path(&self.buf)
                } else {
                    p.matches(&self.buf)
                }
            }
            Matcher::Ext(p) => p.matches(snap.ext_of(node)),
            Matcher::Size(op, want) => {
                let size = t.size.get(i);
                size != SIZE_UNKNOWN && op.test_u64(size, *want)
            }
            Matcher::Time(field, spec) => {
                let ts = match field {
                    TimeField::Modified => t.mtime_at(node),
                    TimeField::Created => t.ctime_at(node),
                };
                spec.test(ts, self.now)
            }
            Matcher::Type(want) => FileType::from_ext_bytes(snap.ext_of(node)) == *want,
            Matcher::Kind(Kind::Dir) => t.is_dir_node(node),
            Matcher::Kind(Kind::File) => !t.is_dir_node(node),
            Matcher::Kind(Kind::Hidden) => is_hidden(t.attrs_of(node)),
            Matcher::Unsupported(_) => false,
        }
    }
}

// ------------------------------------------------------------ seed / rank ---

/// Ranking key: score first, then node id *descending*, so that the heap's
/// minimum is the entry a new candidate has to beat and ties keep the earlier
/// node — the same order the final sort produces.
type Key = (i32, Reverse<NodeId>);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MatchKind {
    Exact,
    Prefix,
    Substring,
    Suffix,
    Glob,
}

impl MatchKind {
    fn base_score(self) -> i32 {
        match self {
            MatchKind::Exact => 1000,
            MatchKind::Prefix => 700,
            MatchKind::Substring => 500,
            MatchKind::Suffix => 450,
            MatchKind::Glob => 400,
        }
    }
}

/// Selectivity rank used to decide which name term drives the index lookup.
fn pattern_rank(p: &Pattern) -> u8 {
    match p {
        Pattern::Exact(_) => 6,
        Pattern::Prefix(_) => 5,
        Pattern::Substring(v) if v.len() >= 4 => 4,
        Pattern::Substring(_) => 3,
        Pattern::Suffix(v) if v.len() >= 4 => 3,
        Pattern::Suffix(_) => 2,
        Pattern::Glob(v) => {
            let lit = Pattern::longest_literal(p);
            let _ = v;
            if lit.len() >= 4 {
                3
            } else {
                1
            }
        }
    }
}

fn best_pattern(e: &Expr) -> Option<&Pattern> {
    match e {
        Expr::And(v) => v
            .iter()
            .filter_map(best_pattern)
            .max_by_key(|p| pattern_rank(p)),
        Expr::Term(Matcher::Name(p)) => Some(p),
        // A term under OR cannot be used as a seed: the other branch may match
        // files this pattern never reaches.
        _ => None,
    }
}

/// The `path:` term of a pure-AND query, if it can drive a seed.
fn best_path_pattern(e: &Expr) -> Option<&Pattern> {
    match e {
        Expr::And(v) => v.iter().find_map(best_path_pattern),
        Expr::Term(Matcher::Path(p)) => Some(p),
        _ => None,
    }
}

/// Candidates for `path:needle` without scanning the table.
///
/// A path substring that does not cross a separator must lie inside a single
/// path component. Every component except the last is a directory name, and the
/// last is the file name — and both are in the name index already. So:
///
/// ```text
/// dirs whose name contains needle  ──▶ their whole subtree   (ancestor case)
/// nodes whose name contains needle ──▶ themselves            (leaf case)
/// ```
///
/// That is a superset of the true answer (needles spanning `a/b` are not
/// covered, and those fall back to a scan), which is exactly what the candidate
/// generator is allowed to be.
///
/// The candidates are a superset twice over: `substring_candidates` returns
/// names that contain the needle *somewhere*, and it stops narrowing once the
/// set is cheap to check. So the name test is repeated here — it is the step
/// that makes the result exact, and `by_construction: true` downstream means
/// nothing else will.
fn seed_from_path(snap: &Snapshot, p: &Pattern) -> Option<Seed> {
    let Pattern::Substring(needle) = p else {
        return None;
    };
    if needle.len() < 2 || needle.contains(&snap.sep) {
        return None;
    }
    let cands = snap.index.substring_candidates(needle)?;

    // A directory hit covers a contiguous subtree, so the answer is a handful of
    // ranges plus a few single nodes. Emitting the merged ranges in order gives a
    // sorted, duplicate-free list without sorting every node id — which is where
    // `path:node_modules` (98k nodes) used to spend most of its millisecond.
    let mut ranges: Vec<(NodeId, NodeId)> = Vec::new();
    let mut singles: Vec<NodeId> = Vec::new();
    for &nid in &cands {
        // One `contains` per *name*, not per node: 1,325k names on a full disk
        // and 3.08M nodes, so this is the cheap place to be strict.
        if !contains_fold(snap.names.get(nid), needle) {
            continue;
        }
        for &node in snap.index.nodes_with_name(nid) {
            if snap.table.is_deleted(node) {
                continue;
            }
            if snap.table.is_dir_node(node) {
                let r = snap.subtree(node);
                ranges.push((r.start, r.end));
            } else {
                singles.push(node);
            }
        }
    }

    ranges.sort_unstable();
    let mut merged: Vec<(NodeId, NodeId)> = Vec::with_capacity(ranges.len());
    for (s, e) in ranges {
        match merged.last_mut() {
            // `s <= pe` merges overlap *and* adjacency. A directory whose name
            // matched but which sits inside another matched directory produces a
            // range the outer one already covers.
            Some((_, pe)) if s <= *pe => *pe = (*pe).max(e),
            _ => merged.push((s, e)),
        }
    }

    let total: usize = merged.iter().map(|&(s, e)| (e - s) as usize).sum();
    let mut out: Vec<NodeId> = Vec::with_capacity(total + singles.len());
    for (s, e) in &merged {
        out.extend(*s..*e);
    }

    // A file whose own name matched but which sits inside a matched directory is
    // already in `out`. Dropping it here is what keeps the list duplicate-free
    // without a dedup pass — a duplicate would be scored twice, and if both
    // copies outrank the floor the result list would show the file twice.
    singles.retain(|&n| {
        merged
            .binary_search_by(|&(s, e)| {
                if n < s {
                    std::cmp::Ordering::Greater
                } else if n >= e {
                    std::cmp::Ordering::Less
                } else {
                    std::cmp::Ordering::Equal
                }
            })
            .is_err()
    });
    if !singles.is_empty() {
        singles.sort_unstable();
        singles.dedup();
        let mut both: Vec<NodeId> = Vec::with_capacity(out.len() + singles.len());
        let mut it = singles.iter().copied().peekable();
        for node in out {
            while let Some(&s) = it.peek() {
                if s < node {
                    both.push(s);
                    it.next();
                } else {
                    break;
                }
            }
            both.push(node);
        }
        both.extend(it);
        out = both;
    }

    Some(Seed {
        nodes: out,
        kind: MatchKind::Substring,
        literal: Vec::new(),
        by_construction: true,
    })
}

/// What the index can hand the evaluator: candidates, the match quality to
/// score them with, and whether membership in `nodes` already proves the
/// expression (so the predicate does not have to run at all).
struct Seed {
    nodes: Vec<NodeId>,
    kind: MatchKind,
    literal: Vec<u8>,
    by_construction: bool,
}

fn seed_candidates(snap: &Snapshot, e: &Expr) -> Option<Seed> {
    if let Some(p) = best_pattern(e) {
        return seed_from_name(snap, p);
    }
    if let Some(p) = best_path_pattern(e) {
        return seed_from_path(snap, p);
    }
    if let Some(sel) = ext_selection(e) {
        return Some(seed_from_ext(snap, &sel));
    }
    None
}

fn seed_from_name(snap: &Snapshot, p: &Pattern) -> Option<Seed> {
    let literal = Pattern::longest_literal(p).to_vec();
    let idx = &snap.index;
    let mut out: Vec<NodeId> = Vec::new();
    let kind = match p {
        Pattern::Exact(k) => {
            if let Some(nid) = idx.exact(&snap.names, k) {
                out.extend_from_slice(idx.nodes_with_name(nid));
            }
            MatchKind::Exact
        }
        Pattern::Prefix(k) => {
            let (s, e) = idx.prefix_range(&snap.names, k);
            idx.collect_nodes_unsorted(idx.name_range(s, e), &mut out);
            MatchKind::Prefix
        }
        Pattern::Substring(k) => {
            if k.len() >= 2 {
                let cands = idx.substring_candidates(k)?;
                idx.collect_nodes_unsorted(&cands, &mut out);
            } else {
                // A single byte is below the shortest indexed n-gram. Scanning
                // the unique names is far cheaper than scanning the nodes, and
                // a one-character query has no selective answer anyway — 2M of
                // 3.1M nodes contain an "a".
                scan_names(snap, k, &mut out);
            }
            MatchKind::Substring
        }
        Pattern::Suffix(k) => {
            if k.len() >= 2 {
                let cands = idx.substring_candidates(k)?;
                idx.collect_nodes_unsorted(&cands, &mut out);
            } else {
                scan_names(snap, k, &mut out);
            }
            MatchKind::Suffix
        }
        Pattern::Glob(_) => {
            let lit = fold_bytes(Pattern::longest_literal(p));
            let cands = idx.substring_candidates(&lit)?;
            idx.collect_nodes_unsorted(&cands, &mut out);
            MatchKind::Glob
        }
    };
    // Name ids are unique, so no node appears twice; only the delta merge needs
    // the result sorted, and `delta` is empty on a fresh snapshot.
    let by_construction = match p {
        Pattern::Exact(_) | Pattern::Prefix(_) => true,
        // Deliberately *not* claimed for a two-byte needle even though the
        // bigram list is exact: claiming it would save the verification pass
        // (~2 ms on the worst two-character query) and would make the whole
        // query path depend on the bigram keys being derived the same way as
        // `fold_bytes` forever. A mismatch would then return wrong results
        // instead of a slower correct answer. `indexed_needles_agree_with_the_scan`
        // checks the equality; that is not the same as not needing to.
        //
        // A one-byte needle goes through the name scan below, which runs the
        // same `contains` the evaluator would, so there it *is* a proof.
        Pattern::Substring(k) => k.len() < 2,
        // A short suffix goes through the name scan, which tests `contains` —
        // weaker than `ends_with`.
        _ => false,
    };
    Some(Seed {
        nodes: sorted_if_needed(snap, out),
        kind,
        literal,
        by_construction,
    })
}

fn scan_names(snap: &Snapshot, needle: &[u8], out: &mut Vec<NodeId>) {
    for &nid in snap.index.all_names() {
        if contains_fold(snap.names.get(nid), needle) {
            out.extend_from_slice(snap.index.nodes_with_name(nid));
        }
    }
}

/// The whole query, when it is a single one-byte name substring.
///
/// This is the one shape with no selective answer. On the 3.1M-node index, 2.0M
/// names contain an "a": there is no ranking of that set a user can predict,
/// verify, or act on, and producing one costs ~43 ms of scoring on top of the
/// ~19 ms name scan. So the answer is what a person can actually use — how many
/// matched, and a first page — and `index_order_page` produces it in one pass.
///
/// `Suffix` is included because a one-byte suffix and a one-byte substring are
/// the same test; `Path` is not, because `path:a` walks parents per candidate
/// and is a different (and much smaller) question.
fn one_byte_name_query(e: &Expr) -> Option<&[u8]> {
    match e {
        Expr::Term(Matcher::Name(Pattern::Substring(k) | Pattern::Suffix(k))) if k.len() == 1 => {
            Some(k)
        }
        _ => None,
    }
}

/// Count the matches and keep the first `limit + offset` in index order.
///
/// One pass, no scoring, no heap, no candidate list: the caller asked a question
/// with two million true answers, and the useful answer is the count plus
/// somewhere to start reading. Index order is DFS pre-order, which for a disk is
/// roughly "by directory" — not meaningful, but stable, and stable is what makes
/// paging coherent.
fn index_order_page(
    snap: &Snapshot,
    q: &Query,
    needle: &[u8],
    limit: usize,
    offset: usize,
    mut stats: SearchStats,
) -> (Vec<Hit>, SearchStats) {
    let want = limit.saturating_add(offset);
    let (mut matches, mut hits) = one_byte_scan(snap, needle, want);

    // Inserted/renamed nodes are handled here exclusively. The baseline scan
    // skips FLAG_UNINDEXED even when its stale CSR still contains the node or
    // a reload has rebuilt the CSR from its current name.
    if !snap.delta.is_empty() {
        let mut ctx = Ctx {
            snap,
            now: q.now,
            buf: Vec::with_capacity(256),
            spans: Vec::with_capacity(32),
        };
        for &node in &snap.delta {
            if snap.table.is_deleted(node) || !ctx.eval(&q.expr, node) {
                continue;
            }
            matches += 1;
            if hits.len() < want {
                hits.push(Hit { node, score: 0 });
            }
        }
    }

    // `candidates` means "the set the engine produced", and here that is every
    // match — this is the one path where the number is the answer rather than a
    // side effect of ranking.
    stats.candidates = matches;
    stats.evaluated = matches;
    stats.unranked = true;

    if offset > 0 {
        let skip = offset.min(hits.len());
        hits.drain(..skip);
    }
    (hits, stats)
}

/// Scan the unique names for one byte and count every matching node.
///
/// A one-byte query matches millions of nodes and the answer is the count plus
/// the first page, so this is one of the few loops whose cost is not a single
/// candidate lookup. Split the immutable name list into ordered chunks and
/// concatenate the per-chunk first pages: the result is byte-for-byte the same
/// as the serial loop, including the first `want` in index order.
fn one_byte_scan(snap: &Snapshot, needle: &[u8], want: usize) -> (usize, Vec<Hit>) {
    let threads = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1)
        .min(8);
    if threads <= 1 || snap.index.all_names().len() < 100_000 {
        return one_byte_scan_with(snap, needle, want, 1);
    }
    one_byte_scan_with(snap, needle, want, threads)
}

fn one_byte_scan_with(
    snap: &Snapshot,
    needle: &[u8],
    want: usize,
    threads: usize,
) -> (usize, Vec<Hit>) {
    let all = snap.index.all_names();
    if threads <= 1 || all.len() < 2 {
        let mut matches = 0usize;
        let mut hits = Vec::with_capacity(want.min(1024));
        for &nid in all {
            if !contains_fold(snap.names.get(nid), needle) {
                continue;
            }
            for &node in snap.index.nodes_with_name(nid) {
                if snap.table.flags[node as usize] & (FLAG_DELETED | FLAG_UNINDEXED) != 0 {
                    continue;
                }
                matches += 1;
                if hits.len() < want {
                    hits.push(Hit { node, score: 0 });
                }
            }
        }
        return (matches, hits);
    }

    let chunk = all.len().div_ceil(threads);
    let parts: Vec<(usize, Vec<NodeId>)> = std::thread::scope(|scope| {
        let mut handles = Vec::new();
        for slice in all.chunks(chunk) {
            handles.push(scope.spawn(move || {
                let mut count = 0usize;
                let mut nodes = Vec::new();
                for &nid in slice {
                    if !contains_fold(snap.names.get(nid), needle) {
                        continue;
                    }
                    for &node in snap.index.nodes_with_name(nid) {
                        if snap.table.flags[node as usize] & (FLAG_DELETED | FLAG_UNINDEXED) != 0 {
                            continue;
                        }
                        count += 1;
                        if nodes.len() < want {
                            nodes.push(node);
                        }
                    }
                }
                (count, nodes)
            }));
        }
        handles
            .into_iter()
            .map(|h| h.join().expect("one-byte scan worker"))
            .collect()
    });

    let mut matches = 0usize;
    let mut hits = Vec::with_capacity(want.min(1024));
    for (count, nodes) in parts {
        matches += count;
        for node in nodes {
            if hits.len() >= want {
                break;
            }
            hits.push(Hit { node, score: 0 });
        }
    }
    (matches, hits)
}

/// Order the candidate list, but only when something is going to binary-search
/// it. The delta merge is the only such caller, and a live index is the only
/// place `delta` is non-empty.
fn sorted_if_needed(snap: &Snapshot, mut nodes: Vec<NodeId>) -> Vec<NodeId> {
    if snap.delta.is_empty() {
        return nodes;
    }
    nodes.sort_unstable();
    nodes.dedup();
    nodes
}

/// Ranking: match quality dominates, then "looks like what a human meant" —
/// short names, shallow paths, recently touched files.
///
/// Everything here is part of the key that decides whether a candidate enters
/// the top N. The depth bonus used to be added afterwards, to the survivors
/// only, which made `--limit 1` and `--limit 10` disagree about the best match.
///
/// `name_len` is passed in rather than read here: the caller already has the name
/// in hand for the match-kind check, and a second `names.get` would be a second
/// dependent load into the name arena for every candidate.
fn score(t: &FileTable, i: usize, name_len: usize, depth: i32, kind: MatchKind, now: i64) -> i32 {
    let name_len = name_len.min(32) as i32;
    let mut s = kind.base_score() + (32 - name_len) * 3 + (10 - depth) * 6;

    if is_hidden(t.attrs_of(i as NodeId)) {
        s -= 40;
    }

    let mtime = t.mtime_at(i as NodeId);
    if mtime != TIME_UNKNOWN {
        let age = now - mtime;
        s += if age < 3_600 {
            40
        } else if age < 86_400 {
            30
        } else if age < 7 * 86_400 {
            20
        } else if age < 30 * 86_400 {
            10
        } else {
            0
        };
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::IndexBuilder;

    #[test]
    fn the_parallel_one_byte_scan_is_the_same_as_the_serial_one() {
        let mut b = IndexBuilder::new(16, 1, b'/');
        b.upsert(1, 1, "/", 0, 0, 0, ATTR_DIRECTORY);
        for i in 0..2_000u32 {
            let stem = match i % 4 {
                0 => "alpha",
                1 => "beta",
                2 => "gamma",
                _ => "xyz",
            };
            b.upsert(i as u64 + 2, 1, &format!("{stem}{i}.txt"), 0, 0, 0, 0);
        }
        let mut snap = b.finish();
        for dirty in [false, true] {
            if dirty {
                let mut m = crate::live::Mutator::new(&mut snap);
                m.rename(2, 1, "xyz-renamed");
                m.rename(3, 1, "alpha-renamed");
                m.upsert(10_000, 1, "alpha0.txt", 0, 0, 0, 0);
                m.finish();
            }
            let expected = (0..snap.table.len())
                .filter(|&node| {
                    snap.table.flags[node] & (FLAG_DELETED | FLAG_UNINDEXED) == 0
                        && contains_fold(snap.names.get(snap.table.name[node]), b"a")
                })
                .count();
            for want in [1usize, 17, 3_000] {
                let (serial_count, serial_hits) = one_byte_scan_with(&snap, b"a", want, 1);
                assert_eq!(serial_count, expected);
                for threads in [2usize, 4, 8] {
                    let (count, hits) = one_byte_scan_with(&snap, b"a", want, threads);
                    assert_eq!(count, serial_count, "want {want}, threads {threads}");
                    let serial: Vec<NodeId> = serial_hits.iter().map(|h| h.node).collect();
                    let got: Vec<NodeId> = hits.iter().map(|h| h.node).collect();
                    assert_eq!(got, serial, "want {want}, threads {threads}");
                }
            }
        }
    }
}
