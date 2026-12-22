//! The six-stage compare pipeline (spec 004). Pure data-in/data-out: all I/O
//! lives in the source adapters; this module only sees two `TreeState`s.
//!
//! Stages:
//!   1. MATCH_EXACT   same (path, hash/def)            → UNCHANGED
//!   2. MATCH_PATH    same path, different def          → MODIFIED (meta_only flag)
//!   3. MATCH_HASH    remaining, grouped by content key → MOVED / AMBIGUOUS
//!   4. MATCH_SIMILAR chunk-overlap ≥ threshold         → MOVED_MODIFIED
//!   5. Remainders                                     → GONE / INTRODUCED
//!   6. AGGREGATE    coherent file moves collapse into dir moves

use std::collections::{BTreeMap, HashMap, HashSet};

use crate::hash::Chunk;
use crate::reconcile_scan::path_distance;
use crate::scan::{Entry, EntryType, TreeState};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Bucket {
    Unchanged,
    Modified,
    Moved,
    MovedModified,
    Gone,
    Introduced,
    Ambiguous,
}

impl Bucket {
    pub fn as_str(&self) -> &'static str {
        match self {
            Bucket::Unchanged => "unchanged",
            Bucket::Modified => "modified",
            Bucket::Moved => "moved",
            Bucket::MovedModified => "moved_modified",
            Bucket::Gone => "gone",
            Bucket::Introduced => "introduced",
            Bucket::Ambiguous => "ambiguous",
        }
    }
}

/// One report line. Which fields are set depends on the bucket (see
/// report.rs for the exact JSON shape per bucket).
#[derive(Debug, Clone)]
pub struct CmpEntry {
    pub bucket: Bucket,
    pub etype: EntryType,
    /// Same-path records (unchanged/modified) and one-sided records
    /// (gone/introduced).
    pub path: Option<String>,
    /// Two-sided records (moved/moved_modified, dir aggregates).
    pub from: Option<String>,
    pub to: Option<String>,
    pub hash: Option<String>,
    pub hash_from: Option<String>,
    pub hash_to: Option<String>,
    pub similarity: Option<f64>,
    pub meta_only: bool,
    pub meta_fields: Vec<&'static str>,
    /// A collapsed directory move (stage 6).
    pub dir_aggregate: bool,
    pub files: Option<u64>,
    /// AMBIGUOUS candidate lists.
    pub candidates_from: Vec<String>,
    pub candidates_to: Vec<String>,
    /// Group target for an ambiguous symlink record (the `hash` role is taken
    /// by content hashes; symlink groups key on their target instead).
    pub link_target: Option<String>,
}

impl CmpEntry {
    fn one(bucket: Bucket, e: &Entry) -> CmpEntry {
        CmpEntry {
            bucket,
            etype: e.etype,
            path: Some(e.path.clone()),
            from: None,
            to: None,
            hash: e.hash.clone(),
            hash_from: None,
            hash_to: None,
            similarity: None,
            meta_only: false,
            meta_fields: Vec::new(),
            dir_aggregate: false,
            files: None,
            candidates_from: Vec::new(),
            candidates_to: Vec::new(),
            link_target: None,
        }
    }
}

pub struct CompareOpts {
    /// MOVED_MODIFIED threshold (spec default 0.5).
    pub similarity_threshold: f64,
    /// (dev,inode) disambiguation allowed — both sources genuine live trees.
    pub allow_inode_match: bool,
}

pub struct CompareReport {
    pub entries: Vec<CmpEntry>,
}

impl CompareReport {
    /// True when every record is UNCHANGED (or there are no records).
    pub fn identical(&self) -> bool {
        self.entries.iter().all(|e| e.bucket == Bucket::Unchanged)
    }

    pub fn count(&self, b: Bucket) -> usize {
        self.entries.iter().filter(|e| e.bucket == b).count()
    }

    /// Entries whose only differences are metadata (mode/uid/gid/mtime/
    /// xattrs). Reported separately so `--content-only` can filter them
    /// without destroying the information (spec 011 F3).
    pub fn meta_differences(&self) -> usize {
        self.entries.iter().filter(|e| e.meta_only).count()
    }

    /// `--content-only` (spec 011 F3): meta_only MODIFIED records reclassify
    /// to UNCHANGED; meta_only/meta_fields stay on the record so the report
    /// still says which metadata differed.
    pub fn apply_content_only(&mut self) {
        for e in &mut self.entries {
            if e.bucket == Bucket::Modified && e.meta_only {
                e.bucket = Bucket::Unchanged;
            }
        }
    }
}

const SIZE_DELTA_SMALL: u64 = 64 * 1024;

/// Compare two adapted tree states. `baseline` is "from", `target` is "to".
pub fn compare(baseline: &TreeState, target: &TreeState, opts: &CompareOpts) -> CompareReport {
    // The root "" entry is bookkeeping, not content — drop it from both.
    let b_map: BTreeMap<&str, &Entry> = baseline
        .entries
        .iter()
        .filter(|(p, _)| !p.is_empty())
        .map(|(p, e)| (p.as_str(), e))
        .collect();
    let t_map: BTreeMap<&str, &Entry> = target
        .entries
        .iter()
        .filter(|(p, _)| !p.is_empty())
        .map(|(p, e)| (p.as_str(), e))
        .collect();

    let mut entries: Vec<CmpEntry> = Vec::new();
    let mut free_b: HashSet<&str> = HashSet::new();
    let mut free_t: HashSet<&str> = HashSet::new();

    // --- stages 1+2: same-path resolution ---
    for (p, be) in &b_map {
        match t_map.get(p) {
            None => {
                free_b.insert(*p);
            }
            Some(te) => {
                if be.etype != te.etype {
                    // Type change at one path: the old entry is gone, a new
                    // one introduced; both stay eligible for move matching.
                    free_b.insert(*p);
                    free_t.insert(*p);
                    continue;
                }
                entries.push(same_path_record(be, te));
            }
        }
    }
    for p in t_map.keys() {
        if !b_map.contains_key(p) {
            free_t.insert(*p);
        }
    }

    // --- stage 3: exact content-key pairing → MOVED / AMBIGUOUS ---
    pair_exact(&b_map, &t_map, &mut free_b, &mut free_t, opts, &mut entries);

    // --- stage 4: chunk-overlap similarity → MOVED_MODIFIED ---
    pair_similar(&b_map, &t_map, &mut free_b, &mut free_t, opts, &mut entries);

    // --- stage 5: remainders ---
    for p in &free_b {
        entries.push(CmpEntry::one(Bucket::Gone, b_map[p]));
    }
    for p in &free_t {
        entries.push(CmpEntry::one(Bucket::Introduced, t_map[p]));
    }

    // --- stage 6: directory aggregation ---
    aggregate_dirs(baseline, &mut entries);

    // Deterministic record order: bucket order, then from/path, then to.
    entries.sort_by(|a, b| {
        (a.bucket, a.from.as_deref().or(a.path.as_deref()).unwrap_or(""),
         a.to.as_deref().unwrap_or(""))
            .cmp(&(
                b.bucket,
                b.from.as_deref().or(b.path.as_deref()).unwrap_or(""),
                b.to.as_deref().unwrap_or(""),
            ))
    });
    CompareReport { entries }
}

/// Stages 1/2 for a pair of entries at the same path with the same type.
fn same_path_record(be: &Entry, te: &Entry) -> CmpEntry {
    let mut r = CmpEntry::one(Bucket::Unchanged, be);
    let fields = meta_fields(be, te);
    match be.etype {
        EntryType::File | EntryType::Hardlink => {
            if be.hash != te.hash {
                r.bucket = Bucket::Modified;
                r.hash_from = be.hash.clone();
                r.hash_to = te.hash.clone();
            } else if !fields.is_empty() {
                r.bucket = Bucket::Modified;
                r.meta_only = true;
                r.meta_fields = fields;
                r.hash_from = be.hash.clone();
                r.hash_to = te.hash.clone();
            }
        }
        EntryType::Symlink => {
            if be.link_target != te.link_target {
                r.bucket = Bucket::Modified;
            } else if !fields.is_empty() {
                r.bucket = Bucket::Modified;
                r.meta_only = true;
                r.meta_fields = fields;
            }
        }
        EntryType::Dir => {
            if !fields.is_empty() {
                r.bucket = Bucket::Modified;
                r.meta_only = true;
                r.meta_fields = fields;
            }
        }
    }
    r
}

/// Metadata fields meaningful across source kinds (inode/dev/nlink do not
/// survive archives, so they are deliberately absent here).
fn meta_fields(a: &Entry, b: &Entry) -> Vec<&'static str> {
    let mut f = Vec::new();
    if a.mode != b.mode {
        f.push("mode");
    }
    if a.uid != b.uid {
        f.push("uid");
    }
    if a.gid != b.gid {
        f.push("gid");
    }
    if a.mtime != b.mtime {
        f.push("mtime");
    }
    if a.xattrs != b.xattrs {
        f.push("xattrs");
    }
    f
}

/// Content-group key for stage 3: files/hardlinks by content hash, symlinks
/// by link target (a moved link is the same "definition" elsewhere).
/// Dirs return None — they only match by path (and stage-6 aggregation).
fn group_key(e: &Entry) -> Option<String> {
    match e.etype {
        EntryType::File | EntryType::Hardlink => e.hash.clone(),
        EntryType::Symlink => e.link_target.as_ref().map(|t| format!("\0{t}")),
        EntryType::Dir => None,
    }
}

/// Stage 3: pair remaining same-key entries by the locked disambiguation
/// order (inode+dev → path distance → mtime → lexicographic). Any pairing
/// that could only be resolved by the mtime/lexicographic tiebreaks is a
/// genuine tie → the unpaired remainder of the group is AMBIGUOUS, never
/// guessed (locked decision #2).
fn pair_exact(
    b_map: &BTreeMap<&str, &Entry>,
    t_map: &BTreeMap<&str, &Entry>,
    free_b: &mut HashSet<&str>,
    free_t: &mut HashSet<&str>,
    opts: &CompareOpts,
    out: &mut Vec<CmpEntry>,
) {
    let mut b_groups: BTreeMap<String, Vec<&str>> = BTreeMap::new();
    let mut t_groups: BTreeMap<String, Vec<&str>> = BTreeMap::new();
    for p in free_b.iter() {
        if let Some(k) = group_key(b_map[p]) {
            b_groups.entry(k).or_default().push(p);
        }
    }
    for p in free_t.iter() {
        if let Some(k) = group_key(t_map[p]) {
            t_groups.entry(k).or_default().push(p);
        }
    }

    for (key, bs) in &b_groups {
        let Some(ts) = t_groups.get(key) else { continue };
        // symlinks use the target sentinel as key; surface the real target,
        // not the sentinel, in ambiguous reports.
        let key_display = if key.starts_with('\0') {
            key.trim_start_matches('\0').to_string()
        } else {
            key.clone()
        };
        let mut b_rem: Vec<&Entry> = bs.iter().map(|p| b_map[*p]).collect();
        let mut t_rem: Vec<&Entry> = ts.iter().map(|p| t_map[*p]).collect();
        b_rem.sort_by(|a, b| a.path.cmp(&b.path));
        t_rem.sort_by(|a, b| a.path.cmp(&b.path));

        // Iteratively commit unique mutual-best pairs: (b,t) commits when
        // b's unique lowest-cost target is t AND t's unique lowest-cost
        // baseline is b. Cost = (inode-mismatch, path distance).
        loop {
            let mut b_best: Vec<Vec<usize>> = Vec::with_capacity(b_rem.len());
            for b in &b_rem {
                b_best.push(argmins(t_rem.iter().map(|t| cost(b, t, opts))));
            }
            let mut t_best: Vec<Vec<usize>> = Vec::with_capacity(t_rem.len());
            for t in &t_rem {
                t_best.push(argmins(b_rem.iter().map(|b| cost(b, t, opts))));
            }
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
                free_b.remove(be.path.as_str());
                free_t.remove(te.path.as_str());
                let mut r = CmpEntry::one(Bucket::Moved, be);
                r.path = None;
                r.from = Some(be.path.clone());
                r.to = Some(te.path.clone());
                r.etype = be.etype;
                out.push(r);
            }
        }

        // Unpairable remainder with candidates on both sides → AMBIGUOUS.
        if !b_rem.is_empty() && !t_rem.is_empty() {
            for e in &b_rem {
                free_b.remove(e.path.as_str());
            }
            for e in &t_rem {
                free_t.remove(e.path.as_str());
            }
            let is_link = b_rem[0].etype == EntryType::Symlink;
            out.push(CmpEntry {
                bucket: Bucket::Ambiguous,
                etype: b_rem[0].etype,
                path: None,
                from: None,
                to: None,
                hash: if is_link { None } else { Some(key_display.clone()) },
                hash_from: None,
                hash_to: None,
                similarity: None,
                meta_only: false,
                meta_fields: Vec::new(),
                dir_aggregate: false,
                files: None,
                candidates_from: b_rem.iter().map(|e| e.path.clone()).collect(),
                candidates_to: t_rem.iter().map(|e| e.path.clone()).collect(),
                link_target: if is_link { Some(key_display.clone()) } else { None },
            });
        }
        // One-sided remainders stay free → stage 5 GONE/INTRODUCED.
    }
}

/// Pair cost for stage 3: prefer inode+dev equality (live trees only), then
/// minimal path-component distance. `(false < true)` puts inode matches first.
fn cost(b: &Entry, t: &Entry, opts: &CompareOpts) -> (bool, usize) {
    let inode_miss = !(opts.allow_inode_match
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

/// Stage 4: chunk-multiset overlap (weighted Jaccard) between remaining
/// gone-candidates and introduced-candidates. Requires chunk maps on both
/// sides; missing chunks → exact-only matching (spec 003).
fn pair_similar(
    b_map: &BTreeMap<&str, &Entry>,
    t_map: &BTreeMap<&str, &Entry>,
    free_b: &mut HashSet<&str>,
    free_t: &mut HashSet<&str>,
    opts: &CompareOpts,
    out: &mut Vec<CmpEntry>,
) {
    let mut scored: Vec<(f64, String, String)> = Vec::new();
    for bp in free_b.iter() {
        let be = b_map[*bp];
        let (Some(b_chunks), Some(b_size)) = (&be.chunks, be.size) else {
            continue;
        };
        if !be.etype.carries_content() || b_chunks.is_empty() {
            continue;
        }
        let b_hist = chunk_hist(b_chunks);
        for tp in free_t.iter() {
            let te = t_map[*tp];
            let (Some(t_chunks), Some(t_size)) = (&te.chunks, te.size) else {
                continue;
            };
            if !te.etype.carries_content() || t_chunks.is_empty() {
                continue;
            }
            if !size_compatible(b_size, t_size) {
                continue;
            }
            let t_hist = chunk_hist(t_chunks);
            let s = similarity(&b_hist, b_size, &t_hist, t_size);
            if s >= opts.similarity_threshold {
                scored.push((s, be.path.clone(), te.path.clone()));
            }
        }
    }
    // Greedy best-first; deterministic sort (score desc, from, to).
    scored.sort_by(|a, b| {
        b.0.partial_cmp(&a.0)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then(a.1.cmp(&b.1))
            .then(a.2.cmp(&b.2))
    });
    for (s, bp, tp) in scored {
        if !free_b.contains(bp.as_str()) || !free_t.contains(tp.as_str()) {
            continue;
        }
        free_b.remove(bp.as_str());
        free_t.remove(tp.as_str());
        let be = b_map[bp.as_str()];
        let te = t_map[tp.as_str()];
        let mut r = CmpEntry::one(Bucket::MovedModified, be);
        r.path = None;
        r.from = Some(bp);
        r.to = Some(tp);
        r.similarity = Some(s);
        r.hash_from = be.hash.clone();
        r.hash_to = te.hash.clone();
        r.hash = None;
        out.push(r);
    }
}

fn chunk_hist(chunks: &[Chunk]) -> HashMap<&str, (u64, u64)> {
    // hash → (count, len)
    let mut m: HashMap<&str, (u64, u64)> = HashMap::new();
    for c in chunks {
        let e = m.entry(c.hash.as_str()).or_insert((0, c.len));
        e.0 += 1;
    }
    m
}

/// shared_bytes / max(bytes_A, bytes_B) — weighted multiset overlap.
fn similarity(a: &HashMap<&str, (u64, u64)>, bytes_a: u64, b: &HashMap<&str, (u64, u64)>, bytes_b: u64) -> f64 {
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

/// Candidate filter: size ratio within [1/1.5, 1.5] or absolute delta ≤ 64 KiB.
fn size_compatible(a: u64, b: u64) -> bool {
    if a == 0 || b == 0 {
        return a == b;
    }
    let (lo, hi) = if a < b { (a, b) } else { (b, a) };
    hi * 2 <= lo * 3 || hi - lo <= SIZE_DELTA_SMALL
}

/// Stage 6: collapse coherent file moves into one dir record.
///
/// For each baseline dir D (≥1 descendant file), find the target dir E
/// capturing the most relative-path-preserving moves out of D. If coherent
/// moves reach ≥80% of D's descendant files, they collapse into a single
/// `MOVED D → E` dir record; stragglers stay individual.
fn aggregate_dirs(baseline: &TreeState, entries: &mut Vec<CmpEntry>) {
    // Baseline dirs, outermost first (fewest components, then path order).
    let mut dirs: Vec<&str> = baseline
        .entries
        .values()
        .filter(|e| e.etype == EntryType::Dir && !e.path.is_empty())
        .map(|e| e.path.as_str())
        .collect();
    dirs.sort_by(|a, b| {
        a.matches('/').count().cmp(&b.matches('/').count()).then(a.cmp(b))
    });

    // Descendant file counts per dir.
    let desc_files = |d: &str| -> u64 {
        let prefix = format!("{d}/");
        baseline
            .entries
            .values()
            .filter(|e| e.etype.carries_content() && e.path.starts_with(&prefix))
            .count() as u64
    };

    let is_file_move = |e: &&CmpEntry| {
        (e.bucket == Bucket::Moved || e.bucket == Bucket::MovedModified)
            && e.etype.carries_content()
            && !e.dir_aggregate
    };

    for d in dirs {
        let n_desc = desc_files(d);
        if n_desc == 0 {
            continue;
        }
        let prefix = format!("{d}/");
        // Candidate target dirs E ← coherent move count.
        let mut by_e: BTreeMap<String, usize> = BTreeMap::new();
        for e in entries.iter().filter(|e| is_file_move(e)) {
            let (Some(from), Some(to)) = (&e.from, &e.to) else {
                continue;
            };
            let Some(rel) = from.strip_prefix(&prefix) else {
                continue;
            };
            // Coherent for target dir E iff `to == E + "/" + rel`.
            if let Some(e_dir) = to.strip_suffix(&format!("/{rel}")) {
                *by_e.entry(e_dir.to_string()).or_default() += 1;
            }
        }
        // Best E: max coherent count, lexicographic tiebreak.
        let Some((e_dir, coherent)) = by_e
            .into_iter()
            .max_by(|a, b| a.1.cmp(&b.1).then(b.0.cmp(&a.0)))
        else {
            continue;
        };
        // ≥ 80% coherence (integer form of coherent >= 0.8 * n_desc).
        if (coherent as u64) * 5 < n_desc * 4 {
            continue;
        }
        // Consume the coherent file records plus the now-redundant
        // GONE(D)/INTRODUCED(E) dir records — the aggregate MOVED D→E is
        // that dir pair's whole disposition. Stragglers stay individual.
        let e_prefix = format!("{e_dir}/");
        let mut consumed = 0u64;
        entries.retain(|r| {
            let is_coherent = is_file_move(&r)
                && r.from.as_deref().is_some_and(|f| {
                    f.strip_prefix(&prefix).is_some_and(|rel| {
                        r.to.as_deref() == Some(&format!("{e_prefix}{rel}"))
                    })
                });
            if is_coherent {
                consumed += 1;
                return false;
            }
            !(r.etype == EntryType::Dir
                && ((r.bucket == Bucket::Gone && r.path.as_deref() == Some(d))
                    || (r.bucket == Bucket::Introduced
                        && r.path.as_deref() == Some(e_dir.as_str()))))
        });
        entries.push(CmpEntry {
            bucket: Bucket::Moved,
            etype: EntryType::Dir,
            path: None,
            from: Some(d.to_string()),
            to: Some(e_dir.clone()),
            hash: None,
            hash_from: None,
            hash_to: None,
            similarity: None,
            meta_only: false,
            meta_fields: Vec::new(),
            dir_aggregate: true,
            files: Some(consumed),
            candidates_from: Vec::new(),
            candidates_to: Vec::new(),
            link_target: None,
        });
    }
}

// ---------- `compare` command ----------

/// Options for `cmd_compare` (CLI + global flags bundled).
pub struct CompareCmdOpts {
    pub format: Option<crate::report::ReportFormat>,
    pub threshold: Option<f64>,
    pub content_only: bool,
    pub no_multipart: bool,
    pub jobs: usize,
    pub json: bool,
}

/// `cairn compare <baseline> <target> [--format ...] [--similarity-threshold ...]`
///
/// Exit 0 when the trees are identical, 1 on any difference (spec 001).
/// Side-effect-free outside the ingest cache (foreign archives only).
pub fn cmd_compare(
    root: &std::path::Path,
    baseline_src: &str,
    target_src: &str,
    opts: &CompareCmdOpts,
) -> crate::error::Result<i32> {
    let baseline = crate::source::adapt(root, baseline_src, opts.jobs, !opts.no_multipart)?;
    let target = crate::source::adapt(root, target_src, opts.jobs, !opts.no_multipart)?;
    for side in [&baseline, &target] {
        if side.synthetic {
            eprintln!(
                "note: {} ingested via synthetic manifest (foreign archive)",
                side.descriptor
            );
        }
    }

    let threshold = opts.threshold.unwrap_or_else(|| {
        // config default (when root has a .cairn) then spec default 0.5.
        let cfg_dir = root.join(crate::ledger::CAIRN_DIR);
        if cfg_dir.is_dir() {
            crate::config::Config::load(&cfg_dir)
                .map(|c| c.similarity_threshold)
                .unwrap_or(0.5)
        } else {
            0.5
        }
    });
    let copts = CompareOpts {
        similarity_threshold: threshold,
        allow_inode_match: baseline.live_inodes && target.live_inodes,
    };
    let mut report = compare(&baseline.state, &target.state, &copts);
    if opts.content_only {
        report.apply_content_only();
    }

    let format = match opts.format {
        Some(f) => f,
        None if opts.json => crate::report::ReportFormat::Json,
        None => crate::report::ReportFormat::Table,
    };
    match format {
        crate::report::ReportFormat::Json => {
            let ts = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
            println!(
                "{}",
                crate::report::render_json(&report, baseline_src, target_src, &ts)?
            );
        }
        crate::report::ReportFormat::Table => {
            print!(
                "{}",
                crate::report::render_table(
                    &report,
                    baseline_src,
                    target_src,
                    opts.content_only
                )
            );
        }
        crate::report::ReportFormat::Markdown => {
            print!(
                "{}",
                crate::report::render_markdown(
                    &report,
                    baseline_src,
                    target_src,
                    opts.content_only
                )
            );
        }
    }
    Ok(if report.identical() { 0 } else { 1 })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scan::TreeState;

    fn file(path: &str, hash: &str, size: u64, ino: u64) -> Entry {
        Entry {
            path: path.into(),
            etype: EntryType::File,
            hash: Some(hash.into()),
            size: Some(size),
            mode: 0o644,
            uid: 0,
            gid: 0,
            mtime: 1.0,
            inode: Some(ino),
            dev: Some(1),
            nlink: Some(1),
            link_target: None,
            xattrs: None,
            chunks: None,
        }
    }

    fn dir(path: &str) -> Entry {
        Entry {
            path: path.into(),
            etype: EntryType::Dir,
            hash: None,
            size: None,
            mode: 0o755,
            uid: 0,
            gid: 0,
            mtime: 1.0,
            inode: None,
            dev: None,
            nlink: None,
            link_target: None,
            xattrs: None,
            chunks: None,
        }
    }

    fn link(path: &str, target: &str) -> Entry {
        Entry {
            path: path.into(),
            etype: EntryType::Symlink,
            hash: None,
            size: None,
            mode: 0o777,
            uid: 0,
            gid: 0,
            mtime: 1.0,
            inode: None,
            dev: None,
            nlink: None,
            link_target: Some(target.into()),
            xattrs: None,
            chunks: None,
        }
    }

    fn chunked(path: &str, hash: &str, size: u64, chunks: &[(&str, u64)]) -> Entry {
        let mut e = file(path, hash, size, 0);
        e.chunks = Some(
            chunks
                .iter()
                .map(|(h, l)| Chunk {
                    hash: h.to_string(),
                    len: *l,
                })
                .collect(),
        );
        e
    }

    fn state(entries: Vec<Entry>) -> TreeState {
        TreeState {
            entries: entries.into_iter().map(|e| (e.path.clone(), e)).collect(),
        }
    }

    fn mkpairs(ids: &[&'static str]) -> Vec<(&'static str, u64)> {
        ids.iter().map(|h| (*h, 1000u64)).collect()
    }

    fn opts() -> CompareOpts {
        CompareOpts {
            similarity_threshold: 0.5,
            allow_inode_match: false,
        }
    }

    fn run(b: &TreeState, t: &TreeState) -> CompareReport {
        compare(b, t, &opts())
    }

    #[test]
    fn unchanged_and_modified() {
        let b = state(vec![file("a.txt", "h1", 10, 1)]);
        let t = state(vec![file("a.txt", "h1", 10, 2)]);
        let r = run(&b, &t);
        assert!(r.identical());
        assert_eq!(r.count(Bucket::Unchanged), 1);

        let t2 = state(vec![file("a.txt", "h2", 10, 2)]);
        let r2 = run(&b, &t2);
        assert_eq!(r2.count(Bucket::Modified), 1);
        assert!(!r2.entries[0].meta_only);
    }

    #[test]
    fn meta_only_flag() {
        let b = state(vec![file("a.txt", "h1", 10, 1)]);
        let mut te = file("a.txt", "h1", 10, 2);
        te.mode = 0o600;
        let t = state(vec![te]);
        let r = run(&b, &t);
        assert_eq!(r.count(Bucket::Modified), 1);
        assert!(r.entries[0].meta_only);
        assert_eq!(r.entries[0].meta_fields, vec!["mode"]);
    }

    #[test]
    fn rename_is_moved() {
        let b = state(vec![file("a.txt", "h1", 10, 1)]);
        let t = state(vec![file("b.txt", "h1", 10, 2)]);
        let r = run(&b, &t);
        assert_eq!(r.count(Bucket::Moved), 1);
        assert_eq!(r.entries[0].from.as_deref(), Some("a.txt"));
        assert_eq!(r.entries[0].to.as_deref(), Some("b.txt"));
    }

    #[test]
    fn same_dir_rename_beats_cross_tree() {
        // One baseline file; two same-hash targets — the same-directory
        // rename wins the pairing; the far copy is introduced.
        let b = state(vec![file("dir/f.txt", "h1", 10, 1)]);
        let t = state(vec![
            file("dir/g.txt", "h1", 10, 2),
            file("far/g2.txt", "h1", 10, 3),
        ]);
        let r = run(&b, &t);
        let m = r
            .entries
            .iter()
            .find(|e| e.bucket == Bucket::Moved)
            .expect("a moved record");
        assert_eq!(m.to.as_deref(), Some("dir/g.txt"));
        assert_eq!(
            r.entries
                .iter()
                .filter(|e| e.bucket == Bucket::Introduced)
                .count(),
            1
        );
    }

    #[test]
    fn duplicate_content_is_ambiguous() {
        let b = state(vec![file("a.txt", "h1", 10, 1)]);
        let t = state(vec![
            file("b.txt", "h1", 10, 2),
            file("c.txt", "h1", 10, 3),
        ]);
        let r = run(&b, &t);
        assert_eq!(r.count(Bucket::Moved), 0);
        assert_eq!(r.count(Bucket::Ambiguous), 1);
        let a = &r.entries[0];
        assert_eq!(a.candidates_from, vec!["a.txt"]);
        assert_eq!(a.candidates_to, vec!["b.txt", "c.txt"]);
    }

    #[test]
    fn contested_target_is_ambiguous() {
        // Both baseline entries' best is t1 (dist 1); which one earns it is
        // a genuine tie → no guessing.
        let b = state(vec![
            file("d/a.txt", "h1", 10, 1),
            file("d/b.txt", "h1", 10, 2),
        ]);
        let t = state(vec![
            file("d/c.txt", "h1", 10, 3),
            file("far/e.txt", "h1", 10, 4),
        ]);
        let r = run(&b, &t);
        assert_eq!(r.count(Bucket::Moved), 0);
        assert_eq!(r.count(Bucket::Ambiguous), 1);
        let a = &r.entries[0];
        assert_eq!(a.candidates_from, vec!["d/a.txt", "d/b.txt"]);
        assert_eq!(a.candidates_to, vec!["d/c.txt", "far/e.txt"]);
    }

    #[test]
    fn inode_match_pairs_exactly() {
        // Same inode on both sides (same machine live trees): pairs even
        // when a closer-path alternative exists.
        let o = CompareOpts {
            similarity_threshold: 0.5,
            allow_inode_match: true,
        };
        let b = state(vec![file("x/f.txt", "h1", 10, 42), file("x/g.txt", "h1", 10, 7)]);
        let t = state(vec![file("x/h.txt", "h1", 10, 42), file("y/h.txt", "h1", 10, 7)]);
        let r = compare(&b, &t, &o);
        let moves: Vec<_> = r
            .entries
            .iter()
            .filter(|e| e.bucket == Bucket::Moved)
            .collect();
        // inode pins f→x/h (42) and g→y/h (7); path distance agrees for both.
        assert_eq!(moves.len(), 2);
        assert!(
            moves
                .iter()
                .any(|m| m.from.as_deref() == Some("x/f.txt")
                    && m.to.as_deref() == Some("x/h.txt"))
        );
    }

    #[test]
    fn symlink_move_pairs_by_target() {
        let b = state(vec![link("old-link", "a/b.txt")]);
        let t = state(vec![link("new-link", "a/b.txt")]);
        let r = run(&b, &t);
        assert_eq!(r.count(Bucket::Moved), 1);
        assert_eq!(r.entries[0].etype, EntryType::Symlink);
    }

    #[test]
    fn gone_and_introduced() {
        let b = state(vec![file("old.txt", "h1", 10, 1)]);
        let t = state(vec![file("new.txt", "h2", 10, 2)]);
        let r = run(&b, &t);
        assert_eq!(r.count(Bucket::Gone), 1);
        assert_eq!(r.count(Bucket::Introduced), 1);
    }

    #[test]
    fn similarity_move_modified() {
        let b = state(vec![chunked(
            "doc.pdf",
            "hA",
            3000,
            &mkpairs(&["c1", "c2", "c3"]),
        )]);
        let t = state(vec![chunked(
            "renamed.pdf",
            "hB",
            3000,
            &mkpairs(&["c1", "c2", "c4"]),
        )]);
        let r = run(&b, &t);
        assert_eq!(r.count(Bucket::MovedModified), 1);
        let m = &r.entries[0];
        // shared = 2000, denom = 3000 → 0.667
        assert!((m.similarity.unwrap() - 2.0 / 3.0).abs() < 1e-9);
    }

    #[test]
    fn similarity_below_threshold_falls_through() {
        let b = state(vec![chunked("a", "hA", 4000, &mkpairs(&["c1", "c2", "c3", "c4"]))]);
        let t = state(vec![chunked("b", "hB", 4000, &mkpairs(&["c9", "c8", "c7", "c6"]))]);
        let r = run(&b, &t);
        assert_eq!(r.count(Bucket::MovedModified), 0);
        assert_eq!(r.count(Bucket::Gone), 1);
        assert_eq!(r.count(Bucket::Introduced), 1);
    }

    #[test]
    fn size_filter_blocks_dissimilar_sizes() {
        // 100KB vs 300KB: ratio 3.0 > 1.5 and delta > 64KiB → not a candidate
        // even though every baseline chunk appears in the target.
        let mut be = chunked("small", "hA", 100_000, &[]);
        be.chunks = Some(
            (0..50)
                .map(|i| Chunk {
                    hash: format!("k{i}"),
                    len: 2000,
                })
                .collect(),
        );
        let mut te = chunked("big", "hB", 300_000, &[]);
        te.chunks = Some(
            (0..50)
                .map(|i| Chunk {
                    hash: format!("k{i}"),
                    len: 2000,
                })
                .chain((50..150).map(|i| Chunk {
                    hash: format!("z{i}"),
                    len: 2000,
                }))
                .collect(),
        );
        let b = state(vec![be]);
        let t = state(vec![te]);
        let r = run(&b, &t);
        assert_eq!(r.count(Bucket::MovedModified), 0);
    }

    #[test]
    fn dir_aggregation_collapses_coherent_moves() {
        // 47 coherent + 1 straggler out of photos/2023: 47/48 ≥ 80% → the
        // coherent set collapses into `photos/2023 → archive`, the straggler
        // stays an individual MOVED line.
        let mut b = vec![dir("photos"), dir("photos/2023")];
        for i in 0..47 {
            let h = format!("h{i:02}");
            b.push(file(&format!("photos/2023/f{i:02}.jpg"), &h, 10, i as u64));
        }
        b.push(file("photos/2023/straggler.jpg", "hy", 10, 999));
        let mut t = vec![dir("archive")];
        for i in 0..47 {
            let h = format!("h{i:02}");
            t.push(file(
                &format!("archive/f{i:02}.jpg"),
                &h,
                10,
                (1000 + i) as u64,
            ));
        }
        t.push(file("elsewhere/straggler.jpg", "hy", 10, 9999));
        let r = run(&state(b), &state(t));
        let aggs: Vec<_> = r
            .entries
            .iter()
            .filter(|e| e.dir_aggregate)
            .collect();
        assert_eq!(aggs.len(), 1, "{:?}", r.entries);
        assert_eq!(aggs[0].from.as_deref(), Some("photos/2023"));
        assert_eq!(aggs[0].to.as_deref(), Some("archive"));
        assert_eq!(aggs[0].files, Some(47));
        let strays: Vec<_> = r
            .entries
            .iter()
            .filter(|e| e.bucket == Bucket::Moved && !e.dir_aggregate)
            .collect();
        assert_eq!(strays.len(), 1);
        assert_eq!(strays[0].to.as_deref(), Some("elsewhere/straggler.jpg"));
    }

    #[test]
    fn dir_aggregation_eighty_percent_boundary() {
        // Exactly 8/10 coherent = 80% → aggregate; 2 stragglers stay individual.
        let mut b = vec![dir("d")];
        for i in 0..10 {
            let h = format!("h{i}");
            b.push(file(&format!("d/f{i}"), &h, 10, i as u64));
        }
        let mut t = vec![dir("e")];
        for i in 0..8 {
            let h = format!("h{i}");
            t.push(file(&format!("e/f{i}"), &h, 10, (100 + i) as u64));
        }
        t.push(file("g/f8", "h8", 10, 200));
        t.push(file("h/f9", "h9", 10, 201));
        let r = run(&state(b), &state(t));
        let aggs: Vec<_> = r.entries.iter().filter(|e| e.dir_aggregate).collect();
        assert_eq!(aggs.len(), 1);
        assert_eq!(aggs[0].from.as_deref(), Some("d"));
        assert_eq!(aggs[0].to.as_deref(), Some("e"));
        assert_eq!(aggs[0].files, Some(8));
        let strays: Vec<_> = r
            .entries
            .iter()
            .filter(|e| e.bucket == Bucket::Moved && !e.dir_aggregate)
            .collect();
        assert_eq!(strays.len(), 2);
    }

    #[test]
    fn dir_aggregation_below_threshold_stays_individual() {
        // 7/10 coherent < 80% → no collapse; all ten moves stay individual.
        let mut b = vec![dir("d")];
        for i in 0..10 {
            let h = format!("h{i}");
            b.push(file(&format!("d/f{i}"), &h, 10, i as u64));
        }
        let mut t = vec![dir("e")];
        for i in 0..7 {
            let h = format!("h{i}");
            t.push(file(&format!("e/f{i}"), &h, 10, (100 + i) as u64));
        }
        for i in 7..10 {
            let h = format!("h{i}");
            t.push(file(&format!("g/f{i}"), &h, 10, (200 + i) as u64));
        }
        let r = run(&state(b), &state(t));
        assert!(r.entries.iter().all(|e| !e.dir_aggregate));
        assert_eq!(r.count(Bucket::Moved), 10);
    }

    #[test]
    fn dir_aggregation_full_coherence() {
        // photos/2023/f* → archive/2023/f* is coherent under BOTH `photos`
        // (E=archive) and `photos/2023` (E=archive/2023); the outermost dir
        // wins and consumes the records.
        let mut b = vec![dir("photos"), dir("photos/2023")];
        for i in 0..5 {
            let h = format!("h{i}");
            b.push(file(&format!("photos/2023/f{i}"), &h, 10, i as u64));
        }
        let mut t = vec![dir("archive"), dir("archive/2023")];
        for i in 0..5 {
            let h = format!("h{i}");
            t.push(file(&format!("archive/2023/f{i}"), &h, 10, (50 + i) as u64));
        }
        let r = run(&state(b), &state(t));
        let aggs: Vec<_> = r.entries.iter().filter(|e| e.dir_aggregate).collect();
        assert_eq!(aggs.len(), 1);
        assert_eq!(aggs[0].from.as_deref(), Some("photos"));
        assert_eq!(aggs[0].to.as_deref(), Some("archive"));
        assert_eq!(aggs[0].files, Some(5));
    }

    #[test]
    fn type_change_is_gone_plus_introduced() {
        let b = state(vec![file("x", "h1", 10, 1)]);
        let t = state(vec![dir("x")]);
        let r = run(&b, &t);
        assert_eq!(r.count(Bucket::Gone), 1);
        assert_eq!(r.count(Bucket::Introduced), 1);
    }

    #[test]
    fn deterministic() {
        let b = state(vec![
            file("a", "h1", 10, 1),
            file("gone", "h9", 5, 2),
        ]);
        let t = state(vec![
            file("b", "h1", 10, 3),
            file("new", "h8", 5, 4),
        ]);
        let r1 = run(&b, &t);
        let r2 = run(&b, &t);
        let dump = |r: &CompareReport| {
            r.entries
                .iter()
                .map(|e| {
                    format!(
                        "{}/{}/{:?}/{:?}",
                        e.bucket.as_str(),
                        e.path.as_deref().unwrap_or("-"),
                        e.from,
                        e.to
                    )
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(dump(&r1), dump(&r2));
    }
}
