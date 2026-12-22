//! Shared speculative pairing for move attribution (specs 002/004).
//!
//! Scan-time reconcile and the compare engine MUST use the same
//! disambiguation order and the same ambiguity rules (spec 011 F5): within
//! a candidate group, prefer (dev,inode) equality — real evidence, live
//! trees only — then minimal path distance; only UNIQUE mutual-best pairs
//! commit; a remainder that can't be paired that way is ambiguous and is
//! never guessed (locked decision #2).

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
