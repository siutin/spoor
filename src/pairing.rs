//! Shared speculative pairing for move attribution (specs 002/004).
//!
//! Scan-time reconcile and the compare engine MUST use the same
//! disambiguation order and the same ambiguity rules (spec 011 F5): within
//! a candidate group, prefer (dev,inode) equality — real evidence, live
//! trees only — then minimal path distance; only UNIQUE mutual-best pairs
//! commit; a remainder that can't be paired that way is ambiguous and is
//! never guessed (locked decision #2).
//!
//! Also hosts the shared dir-move aggregation (specs 004/012): compare's
//! stage 6 and `spoor timeline` both collapse coherent file moves into
//! directory moves through `collapse_dir_moves`.

use std::collections::{BTreeMap, HashMap};

use crate::hash::Chunk;
use crate::scan::{Entry, EntryType};

/// Path distance — count of components the two paths don't share.
/// `a/b/c` vs `a/x/y`: common prefix `a` → (3-1)+(3-1) = 4.
/// Used only as a *relative* ordering inside one group.
pub fn path_distance(a: &str, b: &str) -> usize {
    let ac: Vec<&str> = a.split('/').collect();
    let bc: Vec<&str> = b.split('/').collect();
    let mut common = 0;
    while common < ac.len() && common < bc.len() && ac[common] == bc[common] {
        common += 1;
    }
    (ac.len() - common) + (bc.len() - common)
}

/// Content-group key: files/hardlinks by content hash, symlinks by link
/// target (a moved link is the same "definition" elsewhere; `\0` sentinel
/// keeps targets out of the hash space). Dirs return None — they only
/// match by path (and dir aggregation).
pub fn group_key(e: &Entry) -> Option<String> {
    match e.etype {
        EntryType::File | EntryType::Hardlink => e.hash.clone(),
        EntryType::Symlink => e.link_target.as_ref().map(|t| format!("\0{t}")),
        EntryType::Dir => None,
    }
}

/// Pair cost: prefer (dev,inode) equality — real evidence, available only
/// when both sides are genuinely live trees — then minimal path distance.
/// `false < true` orders inode matches first.
pub fn pair_cost(b: &Entry, t: &Entry, allow_inode_match: bool) -> (bool, usize) {
    let inode_miss = !(allow_inode_match
        && b.dev.is_some()
        && b.dev == t.dev
        && b.inode.is_some()
        && b.inode == t.inode);
    (inode_miss, path_distance(&b.path, &t.path))
}

/// Chunk-overlap corroboration for a hash-changed candidate pair, at
/// compare's stage-4 (MOVED_MODIFIED) standard: both sides must carry
/// content with non-empty chunk maps and a plausible size ratio, then
/// weighted overlap ≥ `threshold`. Returns the score when corroborated;
/// `None` when below threshold or unscorable (missing/empty chunks —
/// e.g. files too small to chunk or single-chunk files that don't share
/// their one chunk score zero anyway).
///
/// Scan's inode-continuity pass uses this to gate hash-changed inode
/// matches (spec 013): inode evidence corroborates, never convicts alone.
pub(crate) fn corroborated_similarity(b: &Entry, t: &Entry, threshold: f64) -> Option<f64> {
    let (Some(b_size), Some(t_size)) = (b.size, t.size) else {
        return None;
    };
    if !size_compatible(b_size, t_size) {
        return None;
    }
    overlap_score(b, t).filter(|s| *s >= threshold)
}

/// Raw chunk-overlap score when both sides are scorable: content-bearing
/// entries with sizes and non-empty chunk maps. `None` when unscorable.
/// Applies no size or threshold gate — callers wanting the moved_modified
/// verdict use `corroborated_similarity`; `spoor timeline` uses this to
/// report the recomputed score of a recorded move (spec 014).
pub(crate) fn overlap_score(b: &Entry, t: &Entry) -> Option<f64> {
    // Cross-tag content is never equal and never similar (spec 016):
    // a b3: chunk map and a cz1: chunk map describe different streams.
    if !crate::hash::same_algo(b.hash.as_deref(), t.hash.as_deref()) {
        return None;
    }
    let (Some(b_chunks), Some(b_size)) = (&b.chunks, b.size) else {
        return None;
    };
    let (Some(t_chunks), Some(t_size)) = (&t.chunks, t.size) else {
        return None;
    };
    if !b.etype.carries_content()
        || !t.etype.carries_content()
        || b_chunks.is_empty()
        || t_chunks.is_empty()
    {
        return None;
    }
    Some(similarity(
        &chunk_hist(b_chunks),
        b_size,
        &chunk_hist(t_chunks),
        t_size,
    ))
}

/// Small-file escape hatch for `size_compatible`: within this absolute
/// delta, any size ratio is allowed.
const SIZE_DELTA_SMALL: u64 = 64 * 1024;

/// Candidate filter: size ratio within [1/1.5, 1.5] or absolute delta ≤ 64 KiB.
pub(crate) fn size_compatible(a: u64, b: u64) -> bool {
    if a == 0 || b == 0 {
        return a == b;
    }
    let (lo, hi) = if a < b { (a, b) } else { (b, a) };
    hi * 2 <= lo * 3 || hi - lo <= SIZE_DELTA_SMALL
}

pub(crate) fn chunk_hist(chunks: &[Chunk]) -> HashMap<&str, (u64, u64)> {
    // hash → (count, len)
    let mut m: HashMap<&str, (u64, u64)> = HashMap::new();
    for c in chunks {
        let e = m.entry(c.hash.as_str()).or_insert((0, c.len));
        e.0 += 1;
    }
    m
}

/// shared_bytes / max(bytes_A, bytes_B) — weighted multiset overlap.
pub(crate) fn similarity(
    a: &HashMap<&str, (u64, u64)>,
    bytes_a: u64,
    b: &HashMap<&str, (u64, u64)>,
    bytes_b: u64,
) -> f64 {
    let mut shared = 0u64;
    for (h, (ca, len)) in a {
        if let Some((cb, _)) = b.get(h) {
            shared += (*ca).min(*cb) * len;
        }
    }
    let denom = bytes_a.max(bytes_b);
    if denom == 0 {
        return 0.0;
    }
    shared as f64 / denom as f64
}

/// Indices of all minimal elements (sorted); len>1 = tie.
fn argmins<I: Iterator<Item = (bool, usize)>>(costs: I) -> Vec<usize> {
    let mut best: Option<(bool, usize)> = None;
    let mut idx = Vec::new();
    for (i, c) in costs.enumerate() {
        match best {
            None => {
                best = Some(c);
                idx.push(i);
            }
            Some(b) if c < b => {
                best = Some(c);
                idx.clear();
                idx.push(i);
            }
            Some(b) if c == b => idx.push(i),
            _ => {}
        }
    }
    idx
}

/// Unique mutual-best pairing within one candidate group (spec 004
/// disambiguation): iteratively commits (b, t) when b's unique lowest-cost
/// target is t AND t's unique lowest-cost baseline is b; stops when no
/// such pair exists. Committed pairs are removed from `b_rem`/`t_rem`, so
/// the remainders are the ambiguous/unpairable leftovers.
pub fn mutual_best<'a>(
    b_rem: &mut Vec<&'a Entry>,
    t_rem: &mut Vec<&'a Entry>,
    cost: impl Fn(&'a Entry, &'a Entry) -> (bool, usize),
) -> Vec<(&'a Entry, &'a Entry)> {
    let mut committed = Vec::new();
    loop {
        // b's unique argmin targets, per current remainders.
        let b_best: Vec<Vec<usize>> = b_rem
            .iter()
            .map(|b| argmins(t_rem.iter().map(|t| cost(b, t))))
            .collect();
        let t_best: Vec<Vec<usize>> = t_rem
            .iter()
            .map(|t| argmins(b_rem.iter().map(|b| cost(b, t))))
            .collect();
        let mut pairs: Vec<(usize, usize)> = Vec::new();
        for (bi, bests) in b_best.iter().enumerate() {
            if bests.len() == 1 {
                let ti = bests[0];
                if t_best[ti].len() == 1 && t_best[ti][0] == bi {
                    pairs.push((bi, ti));
                }
            }
        }
        if pairs.is_empty() {
            break;
        }
        pairs.sort_unstable();
        for (bi, ti) in pairs.iter().rev() {
            let be = b_rem.remove(*bi);
            let te = t_rem.remove(*ti);
            committed.push((be, te));
        }
    }
    committed
}

/// A collapsed directory move: the `members` of `moves` that relocated
/// `from_dir`'s contents path-preservingly into `to_dir`.
pub struct DirMoveGroup {
    pub from_dir: String,
    pub to_dir: String,
    /// Indices into the caller's `moves` slice.
    pub members: Vec<usize>,
}

/// Collapse coherent file moves into directory moves — the shared
/// aggregation rule behind compare's stage 6 (spec 004) and `spoor
/// timeline` (spec 012).
///
/// `dirs` are candidate source dirs, evaluated in the order given
/// (callers pass outermost first); `desc_count(d)` is D's count of
/// movable descendants (compare: all content-bearing baseline entries;
/// timeline: recorded move members). For each D, still-unconsumed moves
/// whose `from` lies under D and whose `to` preserves the D-relative tail
/// (`to == E + "/" + rel`) tally toward target dir E; the largest E-group
/// collapses into `D → E` when `collapse_if(coherent, desc_count(D))`
/// holds. Collapsed members are consumed, so inner dirs evaluate only
/// the stragglers.
pub fn collapse_dir_moves(
    dirs: &[String],
    desc_count: impl Fn(&str) -> u64,
    moves: &[(String, String)],
    collapse_if: impl Fn(u64, u64) -> bool,
) -> Vec<DirMoveGroup> {
    let mut consumed = vec![false; moves.len()];
    let mut out = Vec::new();
    for d in dirs {
        let n_desc = desc_count(d);
        if n_desc == 0 {
            continue;
        }
        // Root dir "" prefixes every path; others need `D/`.
        let prefix = if d.is_empty() {
            String::new()
        } else {
            format!("{d}/")
        };
        // Candidate target dirs E ← coherent members.
        let mut by_e: BTreeMap<String, Vec<usize>> = BTreeMap::new();
        for (i, (from, to)) in moves.iter().enumerate() {
            if consumed[i] {
                continue;
            }
            let Some(rel) = from.strip_prefix(&prefix) else {
                continue;
            };
            // Coherent for target dir E iff `to == E + "/" + rel`.
            if let Some(e_dir) = to.strip_suffix(&format!("/{rel}")) {
                by_e.entry(e_dir.to_string()).or_default().push(i);
            }
        }
        // Best E: max coherent count, lexicographic tiebreak.
        let Some((e_dir, members)) = by_e
            .into_iter()
            .max_by(|a, b| a.1.len().cmp(&b.1.len()).then(b.0.cmp(&a.0)))
        else {
            continue;
        };
        if !collapse_if(members.len() as u64, n_desc) {
            continue;
        }
        for i in &members {
            consumed[*i] = true;
        }
        out.push(DirMoveGroup {
            from_dir: d.clone(),
            to_dir: e_dir,
            members,
        });
    }
    out
}
