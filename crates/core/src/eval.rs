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
//! A query with no usable name term (e.g. `size:>1GB` alone) falls back to a
//! full table scan. That is correct but not fast; `path:` pruning and bitmap
//! pre-filters are Phase 2 work, noted in docs/PHASE0.md §12.

use std::cmp::Reverse;
use std::collections::BinaryHeap;

use crate::engine::Snapshot;
use crate::model::*;
use crate::query::*;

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
    /// `true` when the query degenerated to a full scan.
    pub full_scan: bool,
}

pub fn search(snap: &Snapshot, q: &Query, limit: usize) -> (Vec<Hit>, SearchStats) {
    let limit = limit.max(1);
    let mut stats = SearchStats::default();

    let (seed, kind, literal) = match seed_candidates(snap, &q.expr) {
        Some((nodes, kind, lit)) => {
            stats.candidates = nodes.len();
            (Some(nodes), kind, lit)
        }
        None => {
            stats.full_scan = true;
            (None, MatchKind::Substring, Vec::new())
        }
    };

    let mut ctx = Ctx {
        snap,
        now: q.now,
        buf: Vec::with_capacity(256),
        spans: Vec::with_capacity(32),
    };
    let mut heap: BinaryHeap<Reverse<(i32, NodeId)>> = BinaryHeap::with_capacity(limit + 1);

    let mut consider = |node: NodeId, ctx: &mut Ctx| {
        if ctx.snap.table.is_deleted(node) {
            return;
        }
        if !ctx.eval(&q.expr, node) {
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
                consider(node, &mut ctx);
            }
            // The index is only a candidate generator. Nodes inserted or renamed
            // since it was built have no postings, so they are evaluated here.
            // `delta` is empty on a freshly built snapshot, which is the common
            // case and costs one branch.
            if !snap.delta.is_empty() {
                for &node in &snap.delta {
                    if nodes.binary_search(&node).is_err() {
                        consider(node, &mut ctx);
                    }
                }
                stats.candidates += snap.delta.len();
            }
        }
        None => {
            for node in 0..snap.table.len() as NodeId {
                consider(node, &mut ctx);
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

fn seed_candidates(snap: &Snapshot, e: &Expr) -> Option<(Vec<NodeId>, MatchKind, Vec<u8>)> {
    let p = best_pattern(e)?;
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
    Some((out, kind, literal))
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
