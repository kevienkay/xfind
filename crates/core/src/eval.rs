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
}

pub fn search(snap: &Snapshot, q: &Query, limit: usize) -> (Vec<Hit>, SearchStats) {
    let limit = limit.max(1);
    let mut stats = SearchStats::default();

    let (seed, kind, literal, proven) = match seed_candidates(snap, &q.expr) {
        Some(seed) => {
            stats.candidates = seed.nodes.len();
            (
                Some(seed.nodes),
                seed.kind,
                seed.literal,
                // A bare `path:foo` is answered by "every node under a directory
                // whose name contains foo", and a bare `ext:`/`type:` by "every
                // node whose extension is one of these". Both constructions
                // *prove* the matcher, so the per-candidate work — rebuilding a
                // path, or re-deriving an extension — can be skipped entirely.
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
    let mut heap: BinaryHeap<Reverse<(i32, NodeId)>> = BinaryHeap::with_capacity(limit + 1);

    // `trusted` is passed per node rather than captured: it is only sound for
    // nodes the seed actually produced. A node added since the index was built
    // has no postings, so its presence in `delta` proves nothing about whether it
    // matches — skipping the predicate for those would return false positives
    // (a file created outside `Documents/` answering `path:Documents`).
    let mut consider = |node: NodeId, ctx: &mut Ctx, trusted: bool| {
        if ctx.snap.table.is_deleted(node) {
            return;
        }
        if !(trusted || ctx.eval(&q.expr, node)) {
            return;
        }
        stats.evaluated += 1;
        // A substring query whose needle equals the whole name is really an
        // exact hit — rank it that way. Without this, a directory named exactly
        // "Chrome" sorts below "chrome_setup.exe".
        let eff = if !literal.is_empty() {
            let name = ctx.snap.names.get(ctx.snap.table.name[node as usize]);
            if eq_fold(name, &literal) {
                MatchKind::Exact
            } else if starts_with_fold(name, &literal) {
                MatchKind::Prefix
            } else {
                kind
            }
        } else {
            kind
        };
        let s = score(ctx.snap, node, eff, ctx.now);
        heap.push(Reverse((s, node)));
        if heap.len() > limit {
            heap.pop();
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
            // itself. Turn the column predicates into a bitset first and only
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
        .map(|Reverse((score, node))| Hit { node, score })
        .collect();

    // Depth needs a parent-chain walk, so it is applied only to the handful of
    // survivors instead of every candidate. Same ranking, ~5x less work on
    // broad queries.
    for h in &mut hits {
        let depth = snap.depth_of(h.node).min(10) as i32;
        h.score += (10 - depth) * 6;
    }
    hits.sort_unstable_by(|a, b| b.score.cmp(&a.score).then(a.node.cmp(&b.node)));
    (hits, stats)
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

    /// Set one bit per node that passes, without touching anything else.
    fn mask(self, t: &FileTable, now: i64, words: &mut [u64]) {
        macro_rules! keep {
            ($i:expr, $cond:expr) => {
                if $cond {
                    words[$i >> 6] |= 1u64 << ($i & 63);
                }
            };
        }
        match self {
            ColPred::Size(op, want) => {
                for (i, &s) in t.size.iter().enumerate() {
                    // Unknown size can never satisfy a comparison; treating it
                    // as 0 would make `size:<1KB` claim every Windows record.
                    keep!(i, s != SIZE_UNKNOWN && op.test_u64(s, want));
                }
            }
            ColPred::Modified(spec) => {
                for (i, &ts) in t.mtime.iter().enumerate() {
                    keep!(i, spec.test(ts, now));
                }
            }
            ColPred::Created(spec) => {
                for (i, &ts) in t.ctime.iter().enumerate() {
                    keep!(i, spec.test(ts, now));
                }
            }
            ColPred::Dir => {
                for (i, &a) in t.attrs.iter().enumerate() {
                    keep!(i, is_dir(a));
                }
            }
            ColPred::File => {
                for (i, &a) in t.attrs.iter().enumerate() {
                    keep!(i, !is_dir(a));
                }
            }
            ColPred::Hidden => {
                for (i, &a) in t.attrs.iter().enumerate() {
                    keep!(i, is_hidden(a));
                }
            }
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
    if preds.is_empty() {
        return None;
    }

    let t = &snap.table;
    let n = t.len();
    let words = n.div_ceil(64);
    let mut acc = vec![0u64; words];
    let mut mask = vec![0u64; words];

    for (k, p) in preds.iter().enumerate() {
        mask.iter_mut().for_each(|w| *w = 0);
        p.mask(t, now, &mut mask);
        if k == 0 {
            acc.copy_from_slice(&mask);
        } else {
            for (a, m) in acc.iter_mut().zip(mask.iter()) {
                *a &= *m;
            }
        }
    }

    let mut out: Vec<NodeId> = Vec::new();
    for (w, &word) in acc.iter().enumerate() {
        let mut bits = word;
        while bits != 0 {
            let b = bits.trailing_zeros() as usize;
            let node = (w * 64 + b) as NodeId;
            if !t.is_deleted(node) {
                out.push(node);
            }
            bits &= bits - 1;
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
    idx.collect_nodes(&ids, &mut out);
    Seed {
        nodes: out,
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
            Matcher::Name(p) => p.matches(snap.names.get(t.name[i])),
            Matcher::Path(p) => {
                snap.path_into_scratch(node, &mut self.spans, &mut self.buf);
                p.matches(&self.buf)
            }
            Matcher::Ext(p) => p.matches(snap.ext_of(node)),
            Matcher::Size(op, want) => {
                let size = t.size[i];
                size != SIZE_UNKNOWN && op.test_u64(size, *want)
            }
            Matcher::Time(field, spec) => {
                let ts = match field {
                    TimeField::Modified => t.mtime[i],
                    TimeField::Created => t.ctime[i],
                };
                spec.test(ts, self.now)
            }
            Matcher::Type(want) => FileType::from_ext_bytes(snap.ext_of(node)) == *want,
            Matcher::Kind(Kind::Dir) => t.is_dir_node(node),
            Matcher::Kind(Kind::File) => !t.is_dir_node(node),
            Matcher::Kind(Kind::Hidden) => is_hidden(t.attrs[i]),
            Matcher::Unsupported(_) => false,
        }
    }
}

// ------------------------------------------------------------ seed / rank ---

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
fn seed_from_path(snap: &Snapshot, p: &Pattern) -> Option<Seed> {
    let Pattern::Substring(needle) = p else {
        return None;
    };
    if needle.len() < 3 || needle.contains(&snap.sep) {
        return None;
    }
    let cands = snap.index.substring_candidates(needle)?;
    let mut out: Vec<NodeId> = Vec::new();
    for &nid in &cands {
        for &node in snap.index.nodes_with_name(nid) {
            if snap.table.is_deleted(node) {
                continue;
            }
            out.push(node);
            if snap.table.is_dir_node(node) {
                let range = snap.subtree(node);
                out.extend(range.start + 1..range.end);
            }
        }
    }
    out.sort_unstable();
    out.dedup();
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
            idx.collect_nodes(idx.name_range(s, e), &mut out);
            MatchKind::Prefix
        }
        Pattern::Substring(k) => {
            if k.len() >= 3 {
                let cands = idx.substring_candidates(k)?;
                idx.collect_nodes(&cands, &mut out);
            } else {
                // Too short for a trigram. Scanning the 130k *unique names* is
                // far cheaper than scanning 500k nodes.
                scan_names(snap, k, &mut out);
            }
            MatchKind::Substring
        }
        Pattern::Suffix(k) => {
            if k.len() >= 3 {
                let cands = idx.substring_candidates(k)?;
                idx.collect_nodes(&cands, &mut out);
            } else {
                scan_names(snap, k, &mut out);
            }
            MatchKind::Suffix
        }
        Pattern::Glob(_) => {
            let lit = fold_bytes(Pattern::longest_literal(p));
            let cands = idx.substring_candidates(&lit)?;
            idx.collect_nodes(&cands, &mut out);
            MatchKind::Glob
        }
    };
    // Sorted and deduplicated so the delta merge can binary-search it, and so a
    // name shared by several nodes is evaluated once per node.
    out.sort_unstable();
    out.dedup();
    Some(Seed {
        nodes: out,
        kind,
        literal,
        by_construction: false,
    })
}

fn scan_names(snap: &Snapshot, needle: &[u8], out: &mut Vec<NodeId>) {
    let mut ids: Vec<NameId> = Vec::new();
    for &nid in snap.index.all_names() {
        if contains_fold(snap.names.get(nid), needle) {
            ids.push(nid);
        }
    }
    snap.index.collect_nodes(&ids, out);
}

/// Ranking: match quality dominates, then "looks like what a human meant" —
/// short names, shallow paths, recently touched files.
fn score(snap: &Snapshot, node: NodeId, kind: MatchKind, now: i64) -> i32 {
    let t = &snap.table;
    let i = node as usize;
    let name_len = snap.names.get(t.name[i]).len().min(32) as i32;
    let mut s = kind.base_score() + (32 - name_len) * 3;

    if is_hidden(t.attrs[i]) {
        s -= 40;
    }

    let mtime = t.mtime[i];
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
