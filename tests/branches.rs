//! Spec 019 acceptance tests — `spoor branch` narrative lanes.
//!
//! Lanes fork the scan history, not the tree: every scan lands on one
//! lane, `main` is the coarse storyline, and a merge is an ordinary scan
//! recorded on main with the lane's lineage stamped on. Abandoned lanes
//! hide but keep their rows; purge is the one destructive op.

mod common;

use std::path::Path;

use common::*;

/// Run a sqlite3 statement against the ledger (lane/row assertions and
/// pre-feature-ledger simulation need to reach under the CLI surface).
fn sql(root: &Path, stmt: &str) {
    let out = std::process::Command::new("sqlite3")
        .arg(root.join(".spoor/ledger.sqlite"))
        .arg(stmt)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "sqlite3: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// A sqlite3 query's stdout.
fn sqlq(root: &Path, stmt: &str) -> String {
    let out = std::process::Command::new("sqlite3")
        .arg(root.join(".spoor/ledger.sqlite"))
        .arg(stmt)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "sqlite3: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn branch(root: &Path, args: &[&str]) -> (i32, String, String) {
    let mut a = vec!["branch"];
    a.extend_from_slice(args);
    spoor(root, &a)
}

fn timeline(root: &Path, args: &[&str]) -> (i32, String, String) {
    let mut a = vec!["timeline"];
    a.extend_from_slice(args);
    spoor(root, &a)
}

/// Acceptance 1 — golden path: start a lane, scan three times, merge.
/// Main's timeline shows one merge window carrying the aggregate counts
/// and lineage; --branch shows the three originals; --expand-merges nests
/// them under the merge window.
#[test]
fn golden_path_merge_window_and_views() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().to_path_buf();
    std::fs::write(root.join("a.txt"), b"a\n").unwrap();
    let (code, _o, e) = spoor(&root, &["init", "."]);
    assert_eq!(code, 0, "{e}");

    let (code, out, e) = branch(&root, &["start", "reorg"]);
    assert_eq!(code, 0, "{e}");
    assert!(out.contains("reorg"), "{out}");

    // Three lane scans: a move+create, a create, a modify.
    std::fs::create_dir(root.join("sub")).unwrap();
    std::fs::rename(root.join("a.txt"), root.join("sub/a.txt")).unwrap();
    std::fs::write(root.join("b.txt"), b"b\n").unwrap();
    let (code, out, e) = spoor(&root, &["scan"]);
    assert_eq!(code, 0, "{e}");
    assert!(out.contains("on branch 'reorg'"), "{out}");

    std::fs::write(root.join("c.txt"), b"c\n").unwrap();
    let (code, _o, e) = spoor(&root, &["scan"]);
    assert_eq!(code, 0, "{e}");

    std::fs::write(root.join("b.txt"), b"b v2\n").unwrap();
    let (code, _o, e) = spoor(&root, &["scan"]);
    assert_eq!(code, 0, "{e}");

    // Status reports lane context while on it.
    let (code, out, e) = spoor(&root, &["status"]);
    assert_eq!(code, 0, "{e}");
    assert!(
        out.contains("on branch 'reorg' — 3 scans since branching from scan 1"),
        "{out}"
    );

    let (code, out, e) = branch(&root, &["merge", "reorg"]);
    assert_eq!(code, 0, "{e}");
    assert!(
        out.contains("merged lane 'reorg' into main — scan 5 covers scans 2–4"),
        "{out}"
    );

    // Merge returns the current lane to main.
    let (code, out, e) = spoor(&root, &["status"]);
    assert_eq!(code, 0, "{e}");
    assert!(!out.contains("on branch"), "{out}");

    // Main timeline: baseline + exactly one merge window with the lane's
    // aggregate counts — main-tip → tree-now, no replay (spec 019).
    let (code, out, e) = timeline(&root, &[]);
    assert_eq!(code, 0, "{e}");
    assert!(out.contains("scan 1 · baseline"), "{out}");
    assert!(
        out.contains("scan 5 ·") && out.contains("merge of 'reorg' (scans 2–4)"),
        "{out}"
    );
    // Aggregate: main-tip(state@1) → tree-now — b.txt's create+modify on
    // the lane folds into one create here; the diff is state-to-state,
    // not the lane's per-scan events replayed.
    assert!(out.contains("+3 created, 1 moved"), "{out}");
    // Lane scans don't appear in the main view.
    assert!(!out.contains("scan 2 ·"), "{out}");
    assert!(!out.contains("scan 3 ·"), "{out}");
    assert!(!out.contains("scan 4 ·"), "{out}");

    // --branch shows the lane's own windows.
    let (code, out, e) = timeline(&root, &["--branch", "reorg"]);
    assert_eq!(code, 0, "{e}");
    assert!(out.contains("scan 2 ·"), "{out}");
    assert!(out.contains("scan 3 ·"), "{out}");
    assert!(out.contains("scan 4 ·"), "{out}");
    assert!(out.contains("MOVE   a.txt → sub/a.txt"), "{out}");
    assert!(!out.contains("merge of"), "{out}");

    // --expand-merges nests the lane windows under the merge window.
    let (code, out, e) = timeline(&root, &["--expand-merges"]);
    assert_eq!(code, 0, "{e}");
    let merge_at = out.find("merge of 'reorg' (scans 2–4)").expect(&out);
    let detail_at = out.find("lane 'reorg' detail:").expect(&out);
    assert!(merge_at < detail_at, "{out}");
    let tail = &out[detail_at..];
    assert!(tail.contains("    scan 2 ·"), "{out}");
    assert!(tail.contains("    scan 3 ·"), "{out}");
    assert!(tail.contains("    scan 4 ·"), "{out}");
    assert!(tail.contains("    12-"), "indented event lines: {out}");

    // spoor branch lists lanes with state; '*' marks the current one.
    let (code, out, e) = branch(&root, &[]);
    assert_eq!(code, 0, "{e}");
    assert!(out.contains("* main"), "{out}");
    assert!(out.contains("reorg") && out.contains("(merged)"), "{out}");

    // The merge scan row carries the lineage.
    let row = sqlq(
        &root,
        "SELECT branch, merged_branch, merge_base_scan, merge_tip_scan FROM scans WHERE id=5",
    );
    assert_eq!(row.trim(), "main|reorg|2|4", "{row}");
}

/// Acceptance 2 — zero friction: a user who never touches branches sees
/// byte-identical behavior. Normalized for wall-clock timestamps, the
/// timeline must be exactly the pre-feature shape.
#[test]
fn no_branch_output_is_unchanged() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().to_path_buf();
    std::fs::write(root.join("a.txt"), b"a\n").unwrap();
    let (code, _o, e) = spoor(&root, &["init", "."]);
    assert_eq!(code, 0, "{e}");
    let (code, out, _e) = spoor(&root, &["init", "."]);
    assert_ne!(code, 0);
    assert!(!out.contains("branch"), "{out}");

    std::fs::write(root.join("b.txt"), b"b\n").unwrap();
    let (code, out, e) = spoor(&root, &["scan"]);
    assert_eq!(code, 0, "{e}");
    // Scan summary: no lane mention on main.
    assert!(!out.contains("branch"), "{out}");
    assert_eq!(out.matches("scan 2:").count(), 1, "{out}");

    std::fs::write(root.join("c.txt"), b"c\n").unwrap();
    let (code, _o, e) = spoor(&root, &["scan"]);
    assert_eq!(code, 0, "{e}");

    // Status: no lane line on main.
    let (code, out, e) = spoor(&root, &["status"]);
    assert_eq!(code, 0, "{e}");
    assert!(!out.contains("branch"), "{out}");

    let (code, out, e) = timeline(&root, &[]);
    assert_eq!(code, 0, "{e}");
    // Normalize wall-clock stamps, then compare byte-for-byte with the
    // pre-feature rendering.
    let normalized = normalize_timestamps(&out);
    let expected = concat!(
        "scan 1 · baseline · TS · 2 entries\n",
        "\n",
        "scan 2 · TS · +1 created\n",
        "MT  CREATE b.txt\n",
        "\n",
        "scan 3 · TS · +1 created\n",
        "MT  CREATE c.txt\n",
    );
    assert_eq!(normalized, expected, "timeline drifted:\n{out}");

    // JSON is byte-identical too: no branch/merge keys anywhere.
    let (code, out, e) = timeline(&root, &["--json"]);
    assert_eq!(code, 0, "{e}");
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    for w in v.as_array().unwrap() {
        assert!(w.get("branch").is_none(), "{w}");
        assert!(w.get("merge").is_none(), "{w}");
        assert!(w.get("expanded").is_none(), "{w}");
    }
    // Every scan row sits on main.
    let branches = sqlq(&root, "SELECT DISTINCT branch FROM scans");
    assert_eq!(branches.trim(), "main", "{branches}");
    // No workflow state was written for a never-branching user.
    let meta = sqlq(&root, "SELECT value FROM meta WHERE key='current_branch'");
    assert!(meta.trim().is_empty(), "{meta}");
}

/// Acceptance 3 — abandon hides a lane from timeline and `spoor branch`;
/// --include-abandoned revives it; purge deletes its rows for real.
#[test]
fn abandon_hides_include_abandoned_revives_purge_deletes() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().to_path_buf();
    std::fs::write(root.join("a.txt"), b"a\n").unwrap();
    let (code, _o, e) = spoor(&root, &["init", "."]);
    assert_eq!(code, 0, "{e}");

    let (code, _o, e) = branch(&root, &["start", "wip"]);
    assert_eq!(code, 0, "{e}");
    std::fs::write(root.join("wip.txt"), b"wip\n").unwrap();
    let (code, _o, e) = spoor(&root, &["scan"]);
    assert_eq!(code, 0, "{e}");

    // Declined prompt leaves the lane alone.
    let (code, out, _e) = spoor_stdin(&root, &["branch", "abandon", "wip"], "n\n");
    assert_eq!(code, 0, "{out}");
    assert!(out.contains("aborted"), "{out}");
    let (_c, out, _e) = branch(&root, &[]);
    assert!(out.contains("wip"), "{out}");

    // Abandon switches current back to main and hides the lane.
    let (code, _o, e) = branch(&root, &["abandon", "wip", "--yes"]);
    assert_eq!(code, 0, "{e}");
    let (_c, out, _e) = branch(&root, &[]);
    assert!(!out.contains("wip"), "{out}");
    assert!(out.contains("* main"), "{out}");
    let (_c, out, _e) = branch(&root, &["--include-abandoned"]);
    assert!(out.contains("wip") && out.contains("(abandoned)"), "{out}");

    // Timeline: gone by default, back with --include-abandoned.
    let (code, out, e) = timeline(&root, &[]);
    assert_eq!(code, 0, "{e}");
    assert!(!out.contains("wip.txt"), "{out}");
    let (code, out, e) = timeline(&root, &["--include-abandoned"]);
    assert_eq!(code, 0, "{e}");
    assert!(out.contains("wip.txt"), "{out}");
    assert!(out.contains("lane 'wip'"), "{out}");
    // --branch on an abandoned lane requires the flag.
    let (code, _o, e) = timeline(&root, &["--branch", "wip"]);
    assert_ne!(code, 0);
    assert!(e.contains("abandoned"), "{e}");
    let (code, out, e) = timeline(&root, &["--branch", "wip", "--include-abandoned"]);
    assert_eq!(code, 0, "{e}");
    assert!(out.contains("wip.txt"), "{out}");

    // An abandoned name still blocks `start` — purge first.
    let (code, _o, e) = branch(&root, &["start", "wip"]);
    assert_ne!(code, 0);
    assert!(e.contains("already exists"), "{e}");

    // Purge refuses without --yes, then deletes the rows.
    let (code, _o, e) = branch(&root, &["purge", "wip"]);
    assert_ne!(code, 0);
    assert!(e.contains("--yes"), "{e}");
    let (code, _o, e) = branch(&root, &["purge", "wip", "--yes"]);
    assert_eq!(code, 0, "{e}");
    let rows = sqlq(&root, "SELECT COUNT(*) FROM scans WHERE branch='wip'");
    assert_eq!(rows.trim(), "0", "{rows}");
    let rows = sqlq(&root, "SELECT COUNT(*) FROM branches WHERE name='wip'");
    assert_eq!(rows.trim(), "0", "{rows}");
    // Its events went too — nothing refers to a dead scan id.
    let rows = sqlq(
        &root,
        "SELECT COUNT(*) FROM events WHERE scan_id NOT IN (SELECT id FROM scans)",
    );
    assert_eq!(rows.trim(), "0", "{rows}");
    // The name is free again.
    let (code, _o, e) = branch(&root, &["start", "wip"]);
    assert_eq!(code, 0, "{e}");
    // The ledger still works end to end.
    let (code, _o, _e) = spoor(&root, &["status"]);
    assert_eq!(code, 0, "{_e}");
}

/// Acceptance 4 — the refusal matrix.
#[test]
fn refusals() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().to_path_buf();
    std::fs::write(root.join("a.txt"), b"a\n").unwrap();
    let (code, _o, e) = spoor(&root, &["init", "."]);
    assert_eq!(code, 0, "{e}");

    // Merge a zero-scan lane → suggest abandon.
    let (code, _o, e) = branch(&root, &["start", "empty"]);
    assert_eq!(code, 0, "{e}");
    let (code, _o, e) = branch(&root, &["merge", "empty"]);
    assert_ne!(code, 0);
    assert!(e.contains("no scans") && e.contains("abandon"), "{e}");

    // Duplicate name.
    let (code, _o, e) = branch(&root, &["start", "empty"]);
    assert_ne!(code, 0);
    assert!(e.contains("already exists"), "{e}");

    // Switch to a lane that doesn't exist.
    let (code, _o, e) = branch(&root, &["switch", "nope"]);
    assert_ne!(code, 0);
    assert!(e.contains("no lane 'nope'"), "{e}");

    // main can't be abandoned, merged, or purged.
    for sub in ["abandon", "merge", "purge"] {
        let (code, _o, e) = branch(&root, &[sub, "main"]);
        assert_ne!(code, 0, "{sub} main unexpectedly succeeded");
        assert!(e.contains("main"), "{e}");
    }
    // `start main` — the name is taken forever.
    let (code, _o, _e) = branch(&root, &["start", "main"]);
    assert_ne!(code, 0, "{_e}");

    // A real lane: scan, merge, then double-merge refuses.
    let (code, _o, e) = branch(&root, &["start", "work"]);
    assert_eq!(code, 0, "{e}");
    std::fs::write(root.join("w.txt"), b"w\n").unwrap();
    let (code, _o, e) = spoor(&root, &["scan"]);
    assert_eq!(code, 0, "{e}");
    let (code, _o, e) = branch(&root, &["merge", "work"]);
    assert_eq!(code, 0, "{e}");
    let (code, _o, e) = branch(&root, &["merge", "work"]);
    assert_ne!(code, 0);
    assert!(e.contains("already merged"), "{e}");
    // Merged lanes can't take new scans or be abandoned.
    let (code, _o, e) = branch(&root, &["switch", "work"]);
    assert_ne!(code, 0);
    assert!(e.contains("merged"), "{e}");
    let (code, _o, e) = branch(&root, &["abandon", "work", "--yes"]);
    assert_ne!(code, 0);
    assert!(e.contains("merged"), "{e}");
    // And can't be purged (only abandoned lanes can).
    let (code, _o, _e) = branch(&root, &["purge", "work", "--yes"]);
    assert_ne!(code, 0, "{_e}");

    // Merge an abandoned lane refuses.
    let (code, _o, e) = branch(&root, &["abandon", "empty", "--yes"]);
    assert_eq!(code, 0, "{e}");
    let (code, _o, e) = branch(&root, &["merge", "empty"]);
    assert_ne!(code, 0);
    assert!(e.contains("abandoned"), "{e}");
    // Double-abandon refuses too.
    let (code, _o, e) = branch(&root, &["abandon", "empty", "--yes"]);
    assert_ne!(code, 0);
    assert!(e.contains("abandoned"), "{e}");
}

/// Acceptance 5 — interleaved lanes: lanes are labels, not forks. Work on
/// a lane while main also advances; the merge window still reports the
/// honest state-to-state diff and nothing is double-counted or lost.
#[test]
fn interleaved_lanes_stay_honest() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().to_path_buf();
    std::fs::write(root.join("a.txt"), b"a\n").unwrap();
    let (code, _o, e) = spoor(&root, &["init", "."]);
    assert_eq!(code, 0, "{e}");

    // scan on main (scan 2), branch (base 2), scan on lane (3),
    // switch main + scan (4), switch back, merge (5).
    std::fs::write(root.join("m1.txt"), b"m1\n").unwrap();
    let (code, _o, e) = spoor(&root, &["scan"]);
    assert_eq!(code, 0, "{e}");

    let (code, _o, e) = branch(&root, &["start", "reorg"]);
    assert_eq!(code, 0, "{e}");
    std::fs::write(root.join("b.txt"), b"b\n").unwrap();
    let (code, _o, e) = spoor(&root, &["scan"]);
    assert_eq!(code, 0, "{e}");

    let (code, _o, e) = branch(&root, &["switch", "main"]);
    assert_eq!(code, 0, "{e}");
    std::fs::write(root.join("m2.txt"), b"m2\n").unwrap();
    let (code, out, e) = spoor(&root, &["scan"]);
    assert_eq!(code, 0, "{e}");
    assert!(!out.contains("on branch"), "{out}");

    // Merge works from any lane — here, straight from main.
    std::fs::write(root.join("tail.txt"), b"tail\n").unwrap();
    let (code, out, e) = branch(&root, &["merge", "reorg"]);
    assert_eq!(code, 0, "{e}");
    assert!(out.contains("covers scans 3–3"), "{out}");

    let (code, out, e) = timeline(&root, &[]);
    assert_eq!(code, 0, "{e}");
    // All four main scans are present; lane scan 3 is not in this view.
    for id in [1, 2, 4, 5] {
        assert!(out.contains(&format!("scan {id} ·")), "{out}");
    }
    assert!(!out.contains("scan 3 ·"), "{out}");
    // The merge window diffs main-tip (scan 4) → tree-now: only the
    // still-unrecorded tail file — the lane's b.txt was already told by
    // scan 3 and main's m2.txt by scan 4. Nothing double-counted.
    let merge_at = out.find("merge of 'reorg'").expect(&out);
    let merge_win = &out[merge_at..];
    assert!(merge_win.contains("tail.txt"), "{merge_win}");
    assert!(!merge_win.contains("m2.txt"), "{merge_win}");
    assert!(!merge_win.contains("b.txt"), "{merge_win}");
    // The lane window still tells its own story.
    let (code, out, e) = timeline(&root, &["--branch", "reorg"]);
    assert_eq!(code, 0, "{e}");
    assert!(out.contains("b.txt"), "{out}");
}

/// Merge when the tree is unchanged since main tip: the merge scan is an
/// empty window — recorded (the lineage matters) but hidden without
/// --show-empty, per the timeline's own rules.
#[test]
fn merge_window_can_be_empty() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().to_path_buf();
    std::fs::write(root.join("a.txt"), b"a\n").unwrap();
    let (code, _o, e) = spoor(&root, &["init", "."]);
    assert_eq!(code, 0, "{e}");
    let (code, _o, e) = branch(&root, &["start", "blip"]);
    assert_eq!(code, 0, "{e}");
    // A lane scan that nets out to nothing by merge time.
    std::fs::write(root.join("gone.txt"), b"gone\n").unwrap();
    let (code, _o, e) = spoor(&root, &["scan"]);
    assert_eq!(code, 0, "{e}");
    std::fs::remove_file(root.join("gone.txt")).unwrap();
    let (code, _o, e) = branch(&root, &["merge", "blip"]);
    assert_eq!(code, 0, "{e}");

    let (code, out, e) = timeline(&root, &[]);
    assert_eq!(code, 0, "{e}");
    assert!(!out.contains("merge of"), "{out}");
    let (code, out, e) = timeline(&root, &["--show-empty"]);
    assert_eq!(code, 0, "{e}");
    assert!(out.contains("merge of 'blip' (scans 2–2)"), "{out}");
    assert!(out.contains("no changes"), "{out}");
}

/// Acceptance 6 — migration: a pre-feature ledger opens cleanly; all its
/// scans land on main; the current lane is main.
#[test]
fn pre_feature_ledger_migrates() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().to_path_buf();
    std::fs::write(root.join("a.txt"), b"a\n").unwrap();
    let (code, _o, e) = spoor(&root, &["init", "."]);
    assert_eq!(code, 0, "{e}");
    std::fs::write(root.join("b.txt"), b"b\n").unwrap();
    let (code, _o, e) = spoor(&root, &["scan"]);
    assert_eq!(code, 0, "{e}");

    // Downgrade the ledger to schema v1 — the shape pre-019 spoor wrote:
    // no lanes, no merge columns, no branches table, no message column.
    sql(
        &root,
        "DROP INDEX idx_scans_branch;
         ALTER TABLE scans DROP COLUMN branch;
         ALTER TABLE scans DROP COLUMN merged_branch;
         ALTER TABLE scans DROP COLUMN merge_base_scan;
         ALTER TABLE scans DROP COLUMN merge_tip_scan;
         ALTER TABLE scans DROP COLUMN message;
         DROP TABLE branches;
         UPDATE meta SET value='1' WHERE key='schema_version';
         PRAGMA user_version=1;",
    );

    // The next command migrates in place: scans intact, all on main.
    let (code, out, e) = timeline(&root, &[]);
    assert_eq!(code, 0, "{e}");
    assert!(out.contains("scan 1 · baseline"), "{out}");
    assert!(out.contains("scan 2 ·"), "{out}");
    assert!(!out.contains("merge of"), "{out}");
    assert!(!out.contains("lane '"), "{out}");

    let branches = sqlq(&root, "SELECT DISTINCT branch FROM scans");
    assert_eq!(branches.trim(), "main", "{branches}");

    // Current lane defaults to main; new scans keep landing there.
    let (code, out, e) = spoor(&root, &["status"]);
    assert_eq!(code, 0, "{e}");
    assert!(!out.contains("on branch"), "{out}");
    let (code, out, e) = branch(&root, &[]);
    assert_eq!(code, 0, "{e}");
    assert!(out.contains("* main — 2 scans"), "{out}");

    std::fs::write(root.join("c.txt"), b"c\n").unwrap();
    let (code, _o, e) = spoor(&root, &["scan"]);
    assert_eq!(code, 0, "{e}");
    let branches = sqlq(&root, "SELECT DISTINCT branch FROM scans");
    assert_eq!(branches.trim(), "main", "{branches}");

    // The v1 ledger landed on the current schema in one open.
    let sv = sqlq(&root, "SELECT value FROM meta WHERE key='schema_version'");
    assert_eq!(sv.trim(), "3", "{sv}");
}

/// Branch scans get checkpoints and stay addressable by global scan id —
/// lanes affect display grouping, not addressing (spec 019).
#[test]
fn lane_scans_keep_global_addressing() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().to_path_buf();
    std::fs::write(root.join("a.txt"), b"a\n").unwrap();
    let (code, _o, e) = spoor(&root, &["init", "."]);
    assert_eq!(code, 0, "{e}");
    let (code, _o, e) = branch(&root, &["start", "x"]);
    assert_eq!(code, 0, "{e}");
    std::fs::write(root.join("x.txt"), b"x\n").unwrap();
    let (code, _o, e) = spoor(&root, &["scan"]);
    assert_eq!(code, 0, "{e}");

    // The lane scan has a checkpoint like any other scan…
    let (code, out, e) = spoor(&root, &["checkpoints"]);
    assert_eq!(code, 0, "{e}");
    assert!(out.lines().any(|l| l.trim_start().starts_with("2 ")), "{out}");
    // …and resolves as a compare baseline. The tree is untouched since
    // scan 2, so checkpoint:2 vs the live dir is identical (rc 0).
    let (code, out, _e) = spoor(&root, &["compare", "checkpoint:2", "."]);
    assert_eq!(code, 0, "{out}");
    // The lane view's --since/--until resolve inside the lane.
    let (code, out, e) = timeline(&root, &["--branch", "x", "--since", "2"]);
    assert_eq!(code, 0, "{e}");
    assert!(out.contains("scan 2 ·"), "{out}");
}

/// Strip wall-clock stamps so timeline output can be asserted literally:
/// `YYYY-MM-DDTHH:MM:SSZ` → TS and `MM-DD HH:MM` → MT.
fn normalize_timestamps(s: &str) -> String {
    let mut out: Vec<u8> = Vec::with_capacity(s.len());
    let b = s.as_bytes();
    let dig = |c: u8| c.is_ascii_digit();
    let mut i = 0;
    while i < b.len() {
        // YYYY-MM-DDTHH:MM:SSZ = 20 bytes
        if i + 20 <= b.len()
            && dig(b[i])
            && dig(b[i + 1])
            && dig(b[i + 2])
            && dig(b[i + 3])
            && b[i + 4] == b'-'
            && b[i + 7] == b'-'
            && b[i + 10] == b'T'
            && b[i + 13] == b':'
            && b[i + 16] == b':'
            && b[i + 19] == b'Z'
        {
            out.extend_from_slice(b"TS");
            i += 20;
            continue;
        }
        // MM-DD HH:MM = 11 bytes
        if i + 11 <= b.len()
            && dig(b[i])
            && dig(b[i + 1])
            && b[i + 2] == b'-'
            && dig(b[i + 3])
            && dig(b[i + 4])
            && b[i + 5] == b' '
            && dig(b[i + 6])
            && dig(b[i + 7])
            && b[i + 8] == b':'
            && dig(b[i + 9])
            && dig(b[i + 10])
        {
            out.extend_from_slice(b"MT");
            i += 11;
            continue;
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8(out).unwrap()
}
