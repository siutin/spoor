//! `spoor timeline` — chronological windowed history view (spec 012).
//!
//! Events-sourced, not checkpoint-diffed: window boundaries are scans and
//! each window lists the events that scan recorded. Scan-time attribution
//! is strictly better evidence than post-hoc manifest diffs (inode
//! continuity, watch witnesses), so the recorded `events` table is the
//! data source — this works on any ledger, checkpoints or not.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};

use serde_json::{json, Value};

use crate::config::Config;
use crate::error::{Error, Result};
use crate::ledger::{SPOOR_DIR, EventRow, Ledger, ScanRow};
use crate::manifest::ParsedManifest;

/// CLI options for `cmd_timeline` (global `--json` bundled).
pub struct TimelineOpts {
    pub path: Option<String>,
    pub since: Option<String>,
    pub until: Option<String>,
    pub net: bool,
    pub include_meta: bool,
    pub no_collapse: bool,
    pub all: bool,
    pub show_empty: bool,
    pub no_corroborate: bool,
    /// spec 019: show this lane's windows instead of main's.
    pub branch: Option<String>,
    /// spec 019: nest the merged lane's own windows under each merge window.
    pub expand_merges: bool,
    /// spec 019: include abandoned lanes (also unlocks `--branch` on one).
    pub include_abandoned: bool,
    pub json: bool,
}

/// Human output prints at most this many event lines per window
/// (`--all` expands fully; JSON is always complete).
const EVENT_LINE_CAP: usize = 50;
/// Move events sharing one (old parent dir → new parent dir) pair collapse
/// into a single `MOVE dirA → dirB  (dir, N entries)` line at this size —
/// the shared aggregation rule (spec 004 compare output uses the same
/// `crate::pairing::collapse_dir_moves` mechanics, spec 012).
const COLLAPSE_MIN: u64 = 3;

/// `spoor timeline [--path ..] [--since ..] [--until ..] [--net]
/// [--include-meta] [--no-collapse] [--all] [--show-empty] [--json]`
///
/// Always exit 0 — a read-only view.
pub fn cmd_timeline(root: &Path, opts: &TimelineOpts) -> Result<i32> {
    let cfg = Config::load(&root.join(SPOOR_DIR))?;
    let ledger = Ledger::open(root)?;
    let scans = ledger.query_scans()?;

    // Lane selection (spec 019). Default view is `main` alone — a user who
    // never touches branches sees the pre-feature timeline byte-for-byte.
    // `--include-abandoned` folds abandoned lanes' scans back into the
    // default view; `--branch` swaps the whole view to one named lane.
    let abandoned: HashSet<String> = ledger
        .list_branches()?
        .into_iter()
        .filter(|r| r.state == "abandoned")
        .map(|r| r.name)
        .collect();
    match opts.branch.as_deref() {
        None | Some(crate::ledger::MAIN_BRANCH) => {}
        Some(name) => match ledger.branch_row(name)? {
            None => return Err(Error::usage(format!("no lane '{name}'"))),
            Some(r) if r.state == "abandoned" && !opts.include_abandoned => {
                return Err(Error::usage(format!(
                    "lane '{name}' is abandoned (add --include-abandoned to view it)"
                )));
            }
            Some(_) => {}
        },
    }
    let view: Vec<ScanRow> = scans
        .iter()
        .filter(|s| match &opts.branch {
            Some(b) => s.branch == *b,
            None => {
                s.branch == crate::ledger::MAIN_BRANCH
                    || (opts.include_abandoned && abandoned.contains(&s.branch))
            }
        })
        .cloned()
        .collect();
    let lo = resolve_bound(&view, opts.since.as_deref(), "--since")?;
    let hi = resolve_bound(&view, opts.until.as_deref(), "--until")?;
    if let (Some(lo), Some(hi)) = (lo, hi)
        && lo > hi
    {
        return Err(Error::usage("--since resolves after --until"));
    }

    // Event stream for the whole history, already path-filtered; meta
    // noise is excluded unless asked for. Events with no scan_id are
    // unconsumed watch pairs — not yet history.
    let events = ledger.query_events(None, opts.path.as_deref())?;
    let mut by_scan: BTreeMap<i64, Vec<EventRow>> = BTreeMap::new();
    for e in events {
        if e.kind == "meta" && !opts.include_meta {
            continue;
        }
        if let Some(sid) = e.scan_id {
            by_scan.entry(sid).or_default().push(e);
        }
    }

    // Windows: in-range scans in order. The ledger's first scan is the
    // init baseline — its all-create event list is condensed to one line.
    // (Scan 1 is always a main scan, so lane views never get a baseline.)
    let baseline_id = view.first().map(|s| s.id).filter(|id| *id == 1);
    // Spec-014 corroboration state, built lazily — a run with no
    // hash-changed scan moves never touches the checkpoint files.
    let mut ckpt_index: Option<BTreeMap<i64, PathBuf>> = None;
    let mut ckpt_cache: HashMap<i64, Option<ParsedManifest>> = HashMap::new();
    // Entries-table fallback for spec-015 mtime resolution — loaded once,
    // on the first event whose checkpoint can't supply an mtime.
    let mut entries_state: Option<crate::ledger::PrevState> = None;
    let mut ctx = Ctx {
        root,
        ledger: &ledger,
        threshold: cfg.similarity_threshold,
        by_scan: &mut by_scan,
        ckpt_index: &mut ckpt_index,
        ckpt_cache: &mut ckpt_cache,
        entries_state: &mut entries_state,
        all_scans: &scans,
    };
    let mut windows: Vec<Window> = Vec::new();
    for s in &view {
        if lo.is_some_and(|lo| s.id < lo) || hi.is_some_and(|hi| s.id > hi) {
            continue;
        }
        let w = build_window(&mut ctx, s, Some(s.id) == baseline_id, opts)?;
        if !w.baseline && w.display.is_empty() && !opts.show_empty {
            continue;
        }
        // --expand-merges: the merge window is the summary; the lane's own
        // windows nest beneath it as a sub-section.
        let mut expanded = Vec::new();
        if opts.expand_merges && w.merge.is_some() {
            let tip = s.merge_tip_scan.unwrap_or(i64::MAX);
            for ls in scans
                .iter()
                .filter(|x| Some(x.branch.as_str()) == w.merge_name() && x.id <= tip)
            {
                let sub = build_window(&mut ctx, ls, false, opts)?;
                if sub.display.is_empty() && !opts.show_empty {
                    continue;
                }
                expanded.push(sub);
            }
        }
        windows.push(Window { expanded, ..w });
    }

    if opts.json {
        print_json(&windows)?;
    } else {
        print_human(&windows, opts);
    }
    Ok(0)
}

/// Shared per-scan window construction — the corroboration caches and the
/// whole-ledger scan list live across both top-level windows and
/// --expand-merges sub-windows.
struct Ctx<'a> {
    root: &'a Path,
    ledger: &'a Ledger,
    threshold: f64,
    by_scan: &'a mut BTreeMap<i64, Vec<EventRow>>,
    ckpt_index: &'a mut Option<BTreeMap<i64, PathBuf>>,
    ckpt_cache: &'a mut HashMap<i64, Option<ParsedManifest>>,
    entries_state: &'a mut Option<crate::ledger::PrevState>,
    /// Every scan, all lanes — "the checkpoint before this scan" is
    /// global: a scan always diffs the ledger's whole prior state.
    all_scans: &'a [ScanRow],
}

fn build_window(
    ctx: &mut Ctx,
    s: &ScanRow,
    baseline: bool,
    opts: &TimelineOpts,
) -> Result<Window> {
    let mut events = ctx.by_scan.remove(&s.id).unwrap_or_default();
    if opts.net {
        events = net_events(events);
    }
    // Corroborate hash-changed move attributions against the
    // before/after checkpoints (spec 014) — read-only; the recorded
    // events themselves are never touched.
    let prev_scan = ctx
        .all_scans
        .iter()
        .rev()
        .find(|x| x.id < s.id)
        .map(|x| x.id);
    let mut display = if opts.no_corroborate || baseline {
        events.iter().map(DisplayEv::raw).collect()
    } else {
        let mut display = Vec::with_capacity(events.len());
        for e in &events {
            if !needs_corroboration(e) {
                display.push(DisplayEv::raw(e));
                continue;
            }
            // Build the checkpoint index on first actual need — doing
            // it unconditionally would poison ckpt_index with an
            // empty map for windows that have nothing to corroborate.
            let index = match ctx.ckpt_index {
                Some(i) => i,
                None => ctx.ckpt_index.insert(checkpoint_index(ctx.root)?),
            };
            let verdict = match prev_scan {
                Some(pid) => corroborate_move(
                    index,
                    ctx.ckpt_cache,
                    pid,
                    s.id,
                    e.old_path.as_deref().unwrap_or(""),
                    &e.path,
                    ctx.threshold,
                ),
                None => Corr::Unavailable,
            };
            display.extend(corroborated_events(e, verdict));
        }
        display
    };
    // Resolve each line's displayed timestamp: the file's own mtime
    // (spec 015). After-state kinds (create/modify/move/meta/link)
    // read the scan-k checkpoint — the state that scan recorded —
    // then the live entries table; deletes read the before-window
    // checkpoint, then the tombstone record. Missing evidence falls
    // back to the event's own ts; never a display error.
    for d in &mut display {
        let delete = d.kind == "delete";
        let ckpt_scan = if delete { prev_scan } else { Some(s.id) };
        if let Some(cs) = ckpt_scan {
            let index = match ctx.ckpt_index {
                Some(i) => i,
                None => ctx.ckpt_index.insert(checkpoint_index(ctx.root)?),
            };
            d.mtime = ckpt_mtime(index, ctx.ckpt_cache, cs, &d.path);
        }
        if d.mtime.is_none() {
            let st = match ctx.entries_state {
                Some(st) => st,
                None => ctx
                    .entries_state
                    .insert(ctx.ledger.load_entries()?),
            };
            d.mtime = if delete {
                st.tombstones.get(&d.path)
            } else {
                st.present.get(&d.path)
            }
            .map(|e| e.mtime);
        }
    }
    // Chronological within the window: (displayed ts, id) ascending —
    // a corroboration delete+create pair shares one (ts, id), and the
    // stable sort keeps delete first (spec 015).
    display.sort_by(|a, b| {
        a.shown_ts()
            .partial_cmp(&b.shown_ts())
            .unwrap_or(std::cmp::Ordering::Equal)
            .then(a.id.cmp(&b.id))
    });
    let merge = s
        .merged_branch
        .as_ref()
        .map(|b| (b.clone(), s.merge_base_scan, s.merge_tip_scan));
    Ok(Window {
        scan_id: s.id,
        ts: s.ts,
        entries: s.entries,
        branch: s.branch.clone(),
        message: s.message.clone(),
        baseline,
        merge,
        expanded: Vec::new(),
        display,
    })
}

struct Window {
    scan_id: i64,
    ts: f64,
    entries: i64,
    /// The lane this scan recorded onto (spec 019).
    branch: String,
    /// The owner's annotation (spec 020); absent when unset.
    message: Option<String>,
    baseline: bool,
    /// Some((merged lane, its first scan, its last scan)) on merge scans.
    merge: Option<(String, Option<i64>, Option<i64>)>,
    /// --expand-merges sub-windows.
    expanded: Vec<Window>,
    display: Vec<DisplayEv>,
}

impl Window {
    fn merge_name(&self) -> Option<&str> {
        self.merge.as_ref().map(|(b, _, _)| b.as_str())
    }
}

/// One rendered event (spec 014). Usually a verbatim copy of the recorded
/// row; an uncorroborated move is emitted as its honest delete+create
/// pair, so `kind`/`old_path` may differ from what the ledger holds.
struct DisplayEv {
    /// Event identity — the (displayed ts, id) chronological sort key
    /// (spec 015) and the JSON ts.
    id: i64,
    /// Event record time — JSON "ts" and the display fallback when no
    /// file mtime is recoverable.
    ts: f64,
    /// The file's own mtime (spec 015) resolved at display time: after-
    /// state entry for create/modify/move/meta/link, tombstone for
    /// delete; None means "fall back to ts" (JSON mtime: null).
    mtime: Option<f64>,
    kind: String,
    path: String,
    old_path: Option<String>,
    hash: Option<String>,
    source: String,
    /// Parenthesized suffix on the human line ("sim 0.78",
    /// "uncorroborated", "move attribution uncorroborated").
    suffix: Option<String>,
    /// JSON "note" field, where spec 014 requires it.
    note: Option<String>,
    /// JSON "corroboration" object — present exactly when the
    /// corroboration pass ran on the source move event.
    corroboration: Option<Value>,
}

impl DisplayEv {
    fn raw(e: &EventRow) -> Self {
        DisplayEv {
            id: e.id,
            ts: e.ts,
            mtime: None,
            kind: e.kind.clone(),
            path: e.path.clone(),
            old_path: e.old_path.clone(),
            hash: e.hash.clone(),
            source: e.source.clone(),
            suffix: None,
            note: None,
            corroboration: None,
        }
    }

    /// What the line prefix and (ts, id) sort key use: the resolved file
    /// mtime, else the event's own record time (spec 015 fallback).
    fn shown_ts(&self) -> f64 {
        self.mtime.unwrap_or(self.ts)
    }
}

/// Display-time verdict for a hash-changed move (spec 014).
enum Corr {
    /// Chunk overlap meets the moved_modified threshold — a real move+edit.
    Corroborated(f64),
    /// Below threshold (incl. zero overlap) — an inode-reuse false
    /// positive; renders as DELETE + CREATE. Carries the recomputed score
    /// when it was computable.
    Uncorroborated(Option<f64>),
    /// The before-checkpoint exists but doesn't contain the source path —
    /// the source was already gone before the window opened, so the move
    /// was impossible (spec 014a: positive evidence, e.g. a lingering
    /// tombstone paired via inode reuse). Renders as DELETE + CREATE.
    Impossible,
    /// Checkpoint evidence missing — render the raw move, flagged.
    Unavailable,
}

/// A `move` event that must be corroborated at display time: detail has
/// `hash_changed: true` and no watch evidence — a watch move is direct
/// observation, not inference (spec 014 verdict matrix).
fn needs_corroboration(e: &EventRow) -> bool {
    if e.kind != "move" || e.source == "watch" {
        return false;
    }
    let Some(d) = &e.detail else {
        return false;
    };
    let Ok(d) = serde_json::from_str::<Value>(d) else {
        return false;
    };
    if d["attribution"].as_str() == Some("watch") {
        return false;
    }
    d["hash_changed"].as_bool() == Some(true)
}

/// scan_id → checkpoint path (newest file wins on a duplicated id).
fn checkpoint_index(root: &Path) -> Result<BTreeMap<i64, PathBuf>> {
    Ok(crate::checkpoint::list(root)?
        .into_iter()
        .map(|f| (f.scan_id, f.path))
        .collect())
}

/// Path → mtime inside a scan's checkpoint manifest — the timestamp the
/// spec-015 display layer prefers (scan-k checkpoint = state after scan
/// k; the before-window checkpoint for deletes). None when the scan has
/// no readable checkpoint or the path isn't in it.
fn ckpt_mtime(
    index: &BTreeMap<i64, PathBuf>,
    cache: &mut HashMap<i64, Option<ParsedManifest>>,
    scan_id: i64,
    path: &str,
) -> Option<f64> {
    if !load_checkpoint(index, cache, scan_id) {
        return None;
    }
    cache[&scan_id]
        .as_ref()
        .unwrap()
        .entries
        .iter()
        .find(|e| e.path == path)
        .map(|e| e.mtime)
}

/// Load (and cache) a scan's checkpoint manifest. False when the file is
/// absent or unreadable — missing evidence, not an error (spec 014).
fn load_checkpoint(
    index: &BTreeMap<i64, PathBuf>,
    cache: &mut HashMap<i64, Option<ParsedManifest>>,
    scan_id: i64,
) -> bool {
    cache
        .entry(scan_id)
        .or_insert_with(|| {
            index
                .get(&scan_id)
                .and_then(|p| crate::checkpoint::read_manifest(p).ok())
        })
        .is_some()
}

/// Recompute a recorded hash-changed move's chunk overlap: the `from`
/// path's chunks in the checkpoint before the move's scan vs the `to`
/// path's chunks in that scan's checkpoint, at compare's moved_modified
/// standard (spec 014 — pure reads, nothing is written). Impossibility
/// (spec 014a) is checked before similarity: an existing before-checkpoint
/// that lacks the source path proves the move could not have happened in
/// this window; `(uncorroborated)` is only for a missing before-checkpoint.
fn corroborate_move(
    index: &BTreeMap<i64, PathBuf>,
    cache: &mut HashMap<i64, Option<ParsedManifest>>,
    prev_scan: i64,
    cur_scan: i64,
    from: &str,
    to: &str,
    threshold: f64,
) -> Corr {
    if !load_checkpoint(index, cache, prev_scan) {
        return Corr::Unavailable;
    }
    let find = |m: &ParsedManifest, p: &str| {
        m.entries
            .iter()
            .find(|e| e.path == p)
            .and_then(|e| e.to_entry())
    };
    let before = cache[&prev_scan].as_ref().unwrap();
    let Some(b) = find(before, from) else {
        return Corr::Impossible;
    };
    if !load_checkpoint(index, cache, cur_scan) {
        return Corr::Unavailable;
    }
    let after = cache[&cur_scan].as_ref().unwrap();
    let Some(t) = find(after, to) else {
        return Corr::Unavailable;
    };
    match crate::pairing::corroborated_similarity(&b, &t, threshold) {
        Some(s) => Corr::Corroborated(s),
        None => Corr::Uncorroborated(crate::pairing::overlap_score(&b, &t)),
    }
}

/// The honest rendering for a move that didn't happen: DELETE of the old
/// path + CREATE of the new, each carrying `note` (specs 014/014a).
fn delete_create_pair(e: &EventRow, corr: Value, note: &str) -> Vec<DisplayEv> {
    vec![
        DisplayEv {
            id: e.id,
            ts: e.ts,
            mtime: None,
            kind: "delete".into(),
            path: e.old_path.clone().unwrap_or_default(),
            old_path: None,
            hash: None,
            source: e.source.clone(),
            suffix: Some(note.to_string()),
            note: Some(note.to_string()),
            corroboration: Some(corr.clone()),
        },
        DisplayEv {
            id: e.id,
            ts: e.ts,
            mtime: None,
            kind: "create".into(),
            path: e.path.clone(),
            old_path: None,
            hash: e.hash.clone(),
            source: e.source.clone(),
            suffix: Some(note.to_string()),
            note: Some(note.to_string()),
            corroboration: Some(corr),
        },
    ]
}

/// Map a corroboration verdict to rendered events (specs 014/014a):
/// corroborated stays a MOVE with the score; unavailable stays a MOVE
/// flagged `(uncorroborated)`; uncorroborated and impossible become
/// DELETE + CREATE, each tagged with the case's note.
fn corroborated_events(e: &EventRow, verdict: Corr) -> Vec<DisplayEv> {
    match verdict {
        Corr::Corroborated(s) => {
            let mut d = DisplayEv::raw(e);
            d.suffix = Some(format!("sim {s:.2}"));
            d.corroboration = Some(json!({"similarity": s, "verdict": "corroborated"}));
            vec![d]
        }
        Corr::Unavailable => {
            let mut d = DisplayEv::raw(e);
            d.suffix = Some("uncorroborated".into());
            d.corroboration = Some(json!({"similarity": null, "verdict": "unavailable"}));
            vec![d]
        }
        Corr::Uncorroborated(s) => delete_create_pair(
            e,
            json!({"similarity": s, "verdict": "uncorroborated"}),
            "move attribution uncorroborated",
        ),
        Corr::Impossible => delete_create_pair(
            e,
            json!({"similarity": null, "verdict": "impossible"}),
            "move impossible: source absent before window",
        ),
    }
}

/// `--since`/`--until`/`note` argument → scan id: bare digits are the id
/// itself (must exist); anything else is a date/datetime prefix resolved
/// to the nearest scan, earlier wins on ties (the checkpoint rule).
/// `spoor note` reuses it (spec 020: `<scan>` is "the ordinary scan id").
pub(crate) fn resolve_bound(
    scans: &[ScanRow],
    arg: Option<&str>,
    flag: &str,
) -> Result<Option<i64>> {
    let Some(a) = arg else { return Ok(None) };
    if !a.is_empty() && a.bytes().all(|b| b.is_ascii_digit()) {
        let want: i64 = a.parse().unwrap();
        if !scans.iter().any(|s| s.id == want) {
            return Err(Error::usage(format!("{flag}: no scan {want}")));
        }
        return Ok(Some(want));
    }
    let target = crate::checkpoint::parse_iso_prefix(a)?.and_utc().timestamp() as f64;
    scans
        .iter()
        .min_by(|x, y| {
            let dx = (x.ts - target).abs();
            let dy = (y.ts - target).abs();
            dx.partial_cmp(&dy)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then(x.ts.partial_cmp(&y.ts).unwrap_or(std::cmp::Ordering::Equal))
        })
        .map(|s| s.id)
        .ok_or_else(|| Error::usage(format!("{flag}: no scans in the ledger")))
        .map(Some)
}

/// `--net`: collapse redundant per-path sequences within one window.
/// create→delete cancels; a move chain A→B→C shows as A→C; a modify (or
/// meta/link) after create folds into the create; a move ending at a
/// just-created path shows as a create of the destination; deleting a
/// moved-into path becomes a delete of the move's origin.
fn net_events(events: Vec<EventRow>) -> Vec<EventRow> {
    // Display slots; a slot is dropped when folded away.
    let mut slots: Vec<Option<EventRow>> = Vec::new();
    // path → (slot idx, original source path) for in-flight moves.
    let mut move_origin: HashMap<String, (usize, String)> = HashMap::new();
    // path → slot idx of a still-standing create.
    let mut created: HashMap<String, usize> = HashMap::new();
    for e in events {
        match e.kind.as_str() {
            "create" => {
                created.insert(e.path.clone(), slots.len());
                slots.push(Some(e));
            }
            "delete" => {
                if let Some(idx) = created.remove(&e.path) {
                    // Created and deleted inside one window — both vanish.
                    slots[idx] = None;
                    continue;
                }
                if let Some((idx, orig)) = move_origin.remove(&e.path) {
                    // A→B move then delete B: the net effect is "A gone".
                    slots[idx] = None;
                    slots.push(Some(EventRow {
                        old_path: None,
                        path: orig,
                        ..e
                    }));
                    continue;
                }
                slots.push(Some(e));
            }
            "move" => {
                let Some(from) = e.old_path.clone() else {
                    slots.push(Some(e));
                    continue;
                };
                if let Some(idx) = created.remove(&from) {
                    // Move of a just-created path: net is create at the
                    // destination.
                    created.insert(e.path.clone(), idx);
                    slots[idx] = Some(EventRow {
                        old_path: None,
                        path: e.path.clone(),
                        kind: "create".to_string(),
                        ..e
                    });
                    continue;
                }
                match move_origin.remove(&from) {
                    Some((idx, orig)) => {
                        // Chain link: rewrite the earlier line to span
                        // orig → new.
                        if let Some(Some(prev)) = slots.get_mut(idx) {
                            prev.path = e.path.clone();
                            prev.hash = e.hash.clone();
                        }
                        move_origin.insert(e.path.clone(), (idx, orig));
                    }
                    None => {
                        move_origin.insert(e.path.clone(), (slots.len(), from));
                        slots.push(Some(e));
                    }
                }
            }
            // modify/meta/link after create fold into the create.
            _ => {
                if created.contains_key(&e.path) {
                    continue;
                }
                slots.push(Some(e));
            }
        }
    }
    slots.into_iter().flatten().collect()
}

/// Display lines for one window: per-event lines in (shown ts, id)
/// order, each prefixed with its `MM-DD HH:MM` (local) file-mtime stamp
/// (spec 015), with ≥COLLAPSE_MIN-member dir-move groups folded into
/// `MOVE dirA → dirB  (dir, N entries)` (unless --no-collapse). The
/// grouping is compare's own rule via `collapse_dir_moves`: candidate
/// dirs are every ancestor of a moved `from`, outermost first, so a
/// coherent subtree relocation reports as its renamed dir pair.
fn event_lines(events: &[DisplayEv], no_collapse: bool) -> Vec<String> {
    let mut collapsed_members: HashSet<usize> = HashSet::new();
    let mut group_at: BTreeMap<usize, (String, String, u64, f64)> = BTreeMap::new();
    if !no_collapse {
        let mut dirs: Vec<String> = Vec::new();
        let mut moves: Vec<(String, String)> = Vec::new();
        let mut move_idx: Vec<usize> = Vec::new();
        for (i, e) in events.iter().enumerate() {
            if e.kind != "move" {
                continue;
            }
            if let Some(from) = &e.old_path {
                // Every strict ancestor dir of `from`; "" covers root
                // files (their moves can collapse into dir pairs too).
                let mut rest = from.as_str();
                while let Some((p, _)) = rest.rsplit_once('/') {
                    dirs.push(p.to_string());
                    rest = p;
                }
                dirs.push(String::new());
                moves.push((from.clone(), e.path.clone()));
                move_idx.push(i);
            }
        }
        dirs.sort_by(|a, b| {
            a.matches('/').count().cmp(&b.matches('/').count()).then(a.cmp(b))
        });
        dirs.dedup();
        let members_under = |d: &str| -> u64 {
            let prefix = if d.is_empty() {
                String::new()
            } else {
                format!("{d}/")
            };
            moves
                .iter()
                .filter(|(f, _)| f.starts_with(&prefix))
                .count() as u64
        };
        for g in crate::pairing::collapse_dir_moves(&dirs, members_under, &moves, |c, _| {
            c >= COLLAPSE_MIN
        }) {
            let first = g.members.iter().map(|i| move_idx[*i]).min().unwrap_or(0);
            // The collapse line takes its earliest member's displayed
            // timestamp (spec 015).
            let ts = g
                .members
                .iter()
                .map(|i| events[move_idx[*i]].shown_ts())
                .fold(f64::INFINITY, f64::min);
            group_at.insert(first, (g.from_dir, g.to_dir, g.members.len() as u64, ts));
            for i in g.members {
                collapsed_members.insert(move_idx[i]);
            }
        }
    }

    let mut lines = Vec::new();
    for (i, e) in events.iter().enumerate() {
        if collapsed_members.contains(&i) {
            if let Some((from_dir, to_dir, n, ts)) = group_at.remove(&i) {
                lines.push(format!(
                    "{}  MOVE   {from_dir} → {to_dir}  (dir, {n} entries)",
                    md_hm(ts)
                ));
            }
            continue;
        }
        let kind = e.kind.to_uppercase();
        let mut line = match e.old_path.as_deref() {
            Some(old) => format!("{}  {kind:<7}{old} → {}", md_hm(e.shown_ts()), e.path),
            None => format!("{}  {kind:<7}{}", md_hm(e.shown_ts()), e.path),
        };
        if let Some(sfx) = &e.suffix {
            line.push_str(&format!("  ({sfx})"));
        }
        lines.push(line);
    }
    lines
}

fn counts(events: &[DisplayEv]) -> BTreeMap<&'static str, usize> {
    let mut c = BTreeMap::new();
    for e in events {
        let key = match e.kind.as_str() {
            "create" => "created",
            "delete" => "deleted",
            "move" => "moved",
            "modify" => "modified",
            "meta" => "meta",
            "link" => "relinked",
            _ => "retyped",
        };
        *c.entry(key).or_insert(0usize) += 1;
    }
    c
}

fn summary_text(c: &BTreeMap<&'static str, usize>) -> String {
    if c.is_empty() {
        return "no changes".to_string();
    }
    let mut parts = Vec::new();
    for (k, label) in [
        ("created", "created"),
        ("moved", "moved"),
        ("modified", "modified"),
        ("meta", "meta changes"),
        ("relinked", "relinked"),
        ("retyped", "retyped"),
        ("deleted", "deleted"),
    ] {
        if let Some(n) = c.get(k) {
            let plus = if k == "created" { "+" } else { "" };
            parts.push(format!("{plus}{n} {label}"));
        }
    }
    parts.join(", ")
}

/// `MM-DD HH:MM` in local time — the per-event line prefix (spec 015).
/// The window header carries the date context.
fn md_hm(ts: f64) -> String {
    let secs = ts as i64;
    let nanos = ((ts - secs as f64) * 1e9) as u32;
    chrono::DateTime::from_timestamp(secs, nanos)
        .map(|d| {
            d.with_timezone(&chrono::Local)
                .format("%m-%d %H:%M")
                .to_string()
        })
        .unwrap_or_else(|| format!("{ts}"))
}

fn iso(ts: f64) -> String {
    let secs = ts as i64;
    let nanos = ((ts - secs as f64) * 1e9) as u32;
    chrono::DateTime::from_timestamp(secs, nanos)
        .map(|d| d.format("%Y-%m-%dT%H:%M:%SZ").to_string())
        .unwrap_or_else(|| format!("{ts}"))
}

/// The one-line message form for headers and lane lines (spec 020):
/// first line only, ~60 chars max with an ellipsis.
pub(crate) fn message_headline(m: &str) -> String {
    let first = m.lines().next().unwrap_or("");
    if first.chars().count() > 60 {
        format!("{}…", first.chars().take(59).collect::<String>())
    } else {
        first.to_string()
    }
}

/// One window's header plus its event lines — the shared unit for
/// top-level printing and --expand-merges sub-sections (spec 019).
/// `in_expansion` suppresses the lane tag (the sub-section header names it).
fn window_lines(w: &Window, opts: &TimelineOpts, in_expansion: bool) -> Vec<String> {
    // The merge-lineage string, when this window is one — built once for
    // both the header bit and the message-dedupe check below.
    let lineage = w.merge.as_ref().map(|(merged, base, tip)| {
        let range = match (base, tip) {
            (Some(b), Some(t)) => format!("scans {b}–{t}"),
            _ => "no scans".to_string(),
        };
        format!("merge of '{merged}' ({range})")
    });
    // The message appends ` — <headline>` to the header — except when it
    // IS the auto-generated merge lineage, which the header already
    // carries verbatim (spec 020; the text would print twice).
    let note = w
        .message
        .as_deref()
        .filter(|m| Some(*m) != lineage.as_deref())
        .map(|m| format!(" — {}", message_headline(m)))
        .unwrap_or_default();
    if w.baseline {
        return vec![format!(
            "scan {} · baseline · {} · {} entries{note}",
            w.scan_id,
            iso(w.ts),
            w.entries
        )];
    }
    let c = counts(&w.display);
    let mut header = format!("scan {} · {}", w.scan_id, iso(w.ts));
    // Merge windows headline their lineage: the scan is main's record of
    // the lane folding in (spec 019).
    if let Some(l) = &lineage {
        header.push_str(&format!(" · {l}"));
    }
    // Windows shown off their lane's home view carry the lane tag — e.g.
    // an abandoned lane's scans folded into the default timeline by
    // --include-abandoned.
    if !in_expansion
        && w.branch != crate::ledger::MAIN_BRANCH
        && opts.branch.as_deref() != Some(w.branch.as_str())
    {
        header.push_str(&format!(" · lane '{}'", w.branch));
    }
    header.push_str(&format!(" · {}{note}", summary_text(&c)));
    let mut lines = vec![header];
    if w.display.is_empty() {
        return lines;
    }
    let mut ev = event_lines(&w.display, opts.no_collapse);
    let more = ev.len().saturating_sub(EVENT_LINE_CAP);
    if !opts.all && more > 0 {
        ev.truncate(EVENT_LINE_CAP);
    }
    lines.extend(ev);
    if more > 0 && !opts.all {
        lines.push(format!("  … and {more} more"));
    }
    lines
}

fn print_human(windows: &[Window], opts: &TimelineOpts) {
    let mut first = true;
    for w in windows {
        if !first {
            println!();
        }
        first = false;
        for l in window_lines(w, opts, false) {
            println!("{l}");
        }
        // --expand-merges sub-section: the merged lane's own windows,
        // indented (spec 019).
        if !w.expanded.is_empty() {
            println!("  lane '{}' detail:", w.merge_name().unwrap_or(""));
            for sub in &w.expanded {
                for l in window_lines(sub, opts, true) {
                    println!("    {l}");
                }
            }
        }
    }
}

fn print_json(windows: &[Window]) -> Result<()> {
    let arr: Vec<Value> = windows.iter().map(window_json).collect();
    println!("{}", serde_json::to_string(&arr)?);
    Ok(())
}

fn window_json(w: &Window) -> Value {
    let c = counts(&w.display);
    let mut counts_obj = serde_json::Map::new();
    for k in [
        "created", "deleted", "moved", "modified", "meta", "relinked", "retyped",
    ] {
        counts_obj.insert(k.to_string(), json!(c.get(k).copied().unwrap_or(0)));
    }
    let mut o = json!({
        "scan_id": w.scan_id,
        "ts": iso(w.ts),
        "counts": counts_obj,
        "events": w.display.iter().map(|e| {
            let mut o = json!({
                "ts": e.ts,
                "mtime": e.mtime,
                "kind": e.kind,
                "path": e.path,
                "old_path": e.old_path,
                "hash": e.hash,
                "source": e.source,
            });
            if let Some(n) = &e.note {
                o["note"] = json!(n);
            }
            if let Some(c) = &e.corroboration {
                o["corroboration"] = c.clone();
            }
            o
        }).collect::<Vec<_>>(),
    });
    // Lane/merge keys exist only where spec-019 data exists — a ledger
    // with no branch use serializes exactly as before.
    if w.branch != crate::ledger::MAIN_BRANCH {
        o["branch"] = json!(w.branch);
    }
    if let Some((merged, base, tip)) = &w.merge {
        o["merge"] = json!({
            "branch": merged,
            "base_scan": base,
            "tip_scan": tip,
        });
    }
    // Spec 020: full message, key absent (not null) when unset.
    if let Some(m) = &w.message {
        o["message"] = json!(m);
    }
    if !w.expanded.is_empty() {
        o["expanded"] = json!(w.expanded.iter().map(window_json).collect::<Vec<_>>());
    }
    o
}
