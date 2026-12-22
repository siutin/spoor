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
//! stage 6 and `cairn timeline` both collapse coherent file moves into
//! directory moves through `collapse_dir_moves`.

use std::collections::BTreeMap;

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
/// aggregation rule behind compare's stage 6 (spec 004) and `cairn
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
