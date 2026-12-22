//! `cairn timeline` — chronological windowed history view (spec 012).
//!
//! Events-sourced, not checkpoint-diffed: window boundaries are scans and
//! each window lists the events that scan recorded. Scan-time attribution
//! is strictly better evidence than post-hoc manifest diffs (inode
//! continuity, watch witnesses), so the recorded `events` table is the
//! data source — this works on any ledger, checkpoints or not.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;

use serde_json::{json, Value};

use crate::error::{Error, Result};
use crate::ledger::{EventRow, Ledger, ScanRow};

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

/// `cairn timeline [--path ..] [--since ..] [--until ..] [--net]
/// [--include-meta] [--no-collapse] [--all] [--show-empty] [--json]`
///
/// Always exit 0 — a read-only view.
pub fn cmd_timeline(root: &Path, opts: &TimelineOpts) -> Result<i32> {
    let ledger = Ledger::open(root)?;
    let scans = ledger.query_scans()?;
    let lo = resolve_bound(&scans, opts.since.as_deref(), "--since")?;
    let hi = resolve_bound(&scans, opts.until.as_deref(), "--until")?;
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
    let baseline_id = scans.first().map(|s| s.id);
    let mut windows: Vec<Window> = Vec::new();
    for s in &scans {
        if lo.is_some_and(|lo| s.id < lo) || hi.is_some_and(|hi| s.id > hi) {
            continue;
        }
        let mut events = by_scan.remove(&s.id).unwrap_or_default();
        if opts.net {
            events = net_events(events);
        }
        let baseline = Some(s.id) == baseline_id;
        if !baseline && events.is_empty() && !opts.show_empty {
            continue;
        }
        windows.push(Window {
            scan_id: s.id,
            ts: s.ts,
            entries: s.entries,
            baseline,
            events,
        });
    }

    if opts.json {
        print_json(&windows)?;
    } else {
        print_human(&windows, opts);
    }
    Ok(0)
}

struct Window {
    scan_id: i64,
    ts: f64,
    entries: i64,
    baseline: bool,
    events: Vec<EventRow>,
}

/// `--since`/`--until`: a scan id, or an ISO prefix resolved to the scan
/// nearest that instant (earlier wins on ties — the checkpoint rule).
fn resolve_bound(scans: &[ScanRow], arg: Option<&str>, flag: &str) -> Result<Option<i64>> {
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

/// Display lines for one window: per-event lines in recorded order, with
/// ≥COLLAPSE_MIN-member dir-move groups folded into
/// `MOVE dirA → dirB  (dir, N entries)` (unless --no-collapse). The
/// grouping is compare's own rule via `collapse_dir_moves`: candidate
/// dirs are every ancestor of a moved `from`, outermost first, so a
/// coherent subtree relocation reports as its renamed dir pair.
fn event_lines(events: &[EventRow], no_collapse: bool) -> Vec<String> {
    let mut collapsed_members: HashSet<usize> = HashSet::new();
    let mut group_at: BTreeMap<usize, (String, String, u64)> = BTreeMap::new();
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
            group_at.insert(first, (g.from_dir, g.to_dir, g.members.len() as u64));
            for i in g.members {
                collapsed_members.insert(move_idx[i]);
            }
        }
    }

    let mut lines = Vec::new();
    for (i, e) in events.iter().enumerate() {
        if collapsed_members.contains(&i) {
            if let Some((from_dir, to_dir, n)) = group_at.remove(&i) {
                lines.push(format!("  MOVE   {from_dir} → {to_dir}  (dir, {n} entries)"));
            }
            continue;
        }
        let kind = e.kind.to_uppercase();
        match e.old_path.as_deref() {
            Some(old) => lines.push(format!("  {kind:<7}{old} → {}", e.path)),
            None => lines.push(format!("  {kind:<7}{}", e.path)),
        }
    }
    lines
}

fn counts(events: &[EventRow]) -> BTreeMap<&'static str, usize> {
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

fn iso(ts: f64) -> String {
    let secs = ts as i64;
    let nanos = ((ts - secs as f64) * 1e9) as u32;
    chrono::DateTime::from_timestamp(secs, nanos)
        .map(|d| d.format("%Y-%m-%dT%H:%M:%SZ").to_string())
        .unwrap_or_else(|| format!("{ts}"))
}

fn print_human(windows: &[Window], opts: &TimelineOpts) {
    let mut first = true;
    for w in windows {
        if !first {
            println!();
        }
        first = false;
        if w.baseline {
            println!(
                "scan {} · baseline · {} · {} entries",
                w.scan_id,
                iso(w.ts),
                w.entries
            );
            continue;
        }
        let c = counts(&w.events);
        println!("scan {} · {} · {}", w.scan_id, iso(w.ts), summary_text(&c));
        if w.events.is_empty() {
            continue;
        }
        let mut lines = event_lines(&w.events, opts.no_collapse);
        let more = lines.len().saturating_sub(EVENT_LINE_CAP);
        if !opts.all && more > 0 {
            lines.truncate(EVENT_LINE_CAP);
        }
        for l in &lines {
            println!("{l}");
        }
        if more > 0 && !opts.all {
            println!("  … and {more} more");
        }
    }
}

fn print_json(windows: &[Window]) -> Result<()> {
    let arr: Vec<Value> = windows
        .iter()
        .map(|w| {
            let c = counts(&w.events);
            let mut counts_obj = serde_json::Map::new();
            for k in [
                "created", "deleted", "moved", "modified", "meta", "relinked", "retyped",
            ] {
                counts_obj.insert(k.to_string(), json!(c.get(k).copied().unwrap_or(0)));
            }
            json!({
                "scan_id": w.scan_id,
                "ts": iso(w.ts),
                "counts": counts_obj,
                "events": w.events.iter().map(|e| json!({
                    "kind": e.kind,
                    "path": e.path,
                    "old_path": e.old_path,
                    "hash": e.hash,
                    "source": e.source,
                })).collect::<Vec<_>>(),
            })
        })
        .collect();
    println!("{}", serde_json::to_string(&arr)?);
    Ok(())
}
