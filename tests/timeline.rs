//! Spec 012 acceptance tests — `cairn timeline`.
//!
//! Events-sourced windowed history: window per scan, dir-move collapse via
//! the shared pairing aggregation, --path/--since/--until bounds, --net
//! folding, meta exclusion, 50-line display cap, JSON completeness.

mod common;

use std::path::Path;

use common::*;

/// Run a sqlite3 statement against the ledger (injecting synthetic events
/// is the only way to get intra-window redundancy without the watcher).
fn sql(root: &Path, stmt: &str) {
    let out = std::process::Command::new("sqlite3")
        .arg(root.join(".cairn/ledger.sqlite"))
        .arg(stmt)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "sqlite3: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn timeline(root: &Path, args: &[&str]) -> (i32, String, String) {
    let mut a = vec!["timeline"];
    a.extend_from_slice(args);
    cairn(root, &a)
}

/// Acceptance 1: build/scan, mutate (5-file dir move, edit, create,
/// delete, mtime touch), scan; mutate again, scan — three windows in
/// order with correct counts; the dir move collapses to one
/// `(dir, 5 entries)` line; the mtime touch shows only with
/// --include-meta.
#[test]
fn windows_counts_collapse_and_meta() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().to_path_buf();
    std::fs::create_dir(root.join("docs")).unwrap();
    for i in 1..=5 {
        std::fs::write(root.join(format!("docs/f{i}.txt")), format!("doc {i}\n")).unwrap();
    }
    std::fs::write(root.join("main.txt"), b"main v1\n").unwrap();
    std::fs::write(root.join("del.txt"), b"bye\n").unwrap();
    std::fs::write(root.join("keep.txt"), b"keep\n").unwrap();
    let (code, _o, e) = cairn(&root, &["init", "."]);
    assert_eq!(code, 0, "{e}");

    std::fs::rename(root.join("docs"), root.join("archive")).unwrap();
    std::fs::write(root.join("main.txt"), b"main v2\n").unwrap();
    std::fs::write(root.join("new.txt"), b"new\n").unwrap();
    std::fs::remove_file(root.join("del.txt")).unwrap();
    std::fs::write(root.join("keep.txt"), b"keep\n").unwrap(); // mtime only
    std::thread::sleep(std::time::Duration::from_millis(2));
    let (code, _o, e) = cairn(&root, &["scan"]);
    assert_eq!(code, 0, "{e}");

    std::fs::write(root.join("second.txt"), b"second\n").unwrap();
    let (code, _o, e) = cairn(&root, &["scan"]);
    assert_eq!(code, 0, "{e}");

    let (code, out, e) = timeline(&root, &[]);
    assert_eq!(code, 0, "{e}");
    // Three windows, in order.
    let i1 = out.find("scan 1 · baseline ·").expect(&out);
    let i2 = out.find("scan 2 ·").expect(&out);
    let i3 = out.find("scan 3 ·").expect(&out);
    assert!(i1 < i2 && i2 < i3, "{out}");
    // Scan 2 counts: dir+5 file moves, 1 create, 1 modify, 1 delete.
    let s2 = &out[i2..i3];
    assert!(s2.contains("+1 created, 6 moved, 1 modified, 1 deleted"), "{s2}");
    // The 5-file dir move collapses to one line.
    assert!(s2.contains("docs → archive  (dir, 5 entries)"), "{s2}");
    // mtime touch excluded by default.
    assert!(!s2.contains("keep.txt"), "{s2}");
    assert!(out[i3..].contains("+1 created"), "{out}");

    let (code, out, e) = timeline(&root, &["--include-meta"]);
    assert_eq!(code, 0, "{e}");
    let s2 = &out[out.find("scan 2 ·").unwrap()..out.find("scan 3 ·").unwrap()];
    // keep.txt's mtime touch plus the root dir's own meta event.
    assert!(s2.contains("meta changes"), "{s2}");
    assert!(s2.contains("META   keep.txt"), "{s2}");

    // --no-collapse lists all six moves individually.
    let (code, out, e) = timeline(&root, &["--no-collapse"]);
    assert_eq!(code, 0, "{e}");
    let s2 = &out[out.find("scan 2 ·").unwrap()..out.find("scan 3 ·").unwrap()];
    assert!(!s2.contains("(dir, 5 entries)"), "{s2}");
    assert_eq!(s2.matches("MOVE").count(), 6, "{s2}");
}

/// Acceptance 2: --path narrows listing and counts.
#[test]
fn path_filter_narrows_windows() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().to_path_buf();
    std::fs::create_dir_all(root.join("in")).unwrap();
    std::fs::write(root.join("in/a.txt"), b"a\n").unwrap();
    std::fs::write(root.join("in/b.txt"), b"b\n").unwrap();
    std::fs::write(root.join("out.txt"), b"out\n").unwrap();
    let (code, _o, e) = cairn(&root, &["init", "."]);
    assert_eq!(code, 0, "{e}");

    std::fs::write(root.join("in/c.txt"), b"c\n").unwrap();
    std::fs::write(root.join("out2.txt"), b"out2\n").unwrap();
    let (code, _o, e) = cairn(&root, &["scan"]);
    assert_eq!(code, 0, "{e}");

    let (code, out, e) = timeline(&root, &["--path", "in"]);
    assert_eq!(code, 0, "{e}");
    let s2 = &out[out.find("scan 2 ·").unwrap()..];
    assert!(s2.contains("+1 created"), "{s2}");
    assert!(s2.contains("in/c.txt"), "{s2}");
    assert!(!s2.contains("out2.txt"), "{s2}");

    // old_path side: move out of `in` still matches.
    std::fs::rename(root.join("in/b.txt"), root.join("elsewhere.txt")).unwrap();
    let (code, _o, e) = cairn(&root, &["scan"]);
    assert_eq!(code, 0, "{e}");
    let (code, out, e) = timeline(&root, &["--path", "in"]);
    assert_eq!(code, 0, "{e}");
    let s3 = &out[out.find("scan 3 ·").unwrap()..];
    assert!(s3.contains("1 moved"), "{s3}");
    assert!(!s3.contains("second"), "{s3}");
}

/// Acceptance 3: --net folds create+delete, A→B→C chains, and
/// modify-after-create inside one window.
#[test]
fn net_folds_redundant_sequences() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().to_path_buf();
    std::fs::write(root.join("seed.txt"), b"seed\n").unwrap();
    let (code, _o, e) = cairn(&root, &["init", "."]);
    assert_eq!(code, 0, "{e}");
    let (code, _o, e) = cairn(&root, &["scan"]); // clean scan 2
    assert_eq!(code, 0, "{e}");

    // Synthetic scan-2 events: create+delete of tmp, a→b→c chain,
    // create then modify of nf.
    sql(
        &root,
        "INSERT INTO events(scan_id,ts,kind,path,old_path,hash,detail,source) VALUES
         (2,1.0,'create','tmp',NULL,NULL,'{}','scan'),
         (2,1.1,'move','b','a',NULL,'{}','scan'),
         (2,1.2,'move','c','b',NULL,'{}','scan'),
         (2,1.3,'create','nf',NULL,NULL,'{}','scan'),
         (2,1.4,'modify','nf',NULL,NULL,'{}','scan'),
         (2,1.5,'delete','tmp',NULL,NULL,'{}','scan')",
    );

    // Raw record is the truth: all six events listed.
    let (code, out, e) = timeline(&root, &[]);
    assert_eq!(code, 0, "{e}");
    let s2 = &out[out.find("scan 2 ·").unwrap()..];
    assert!(s2.contains("+2 created, 2 moved, 1 modified, 1 deleted"), "{s2}");
    assert!(s2.contains("a → b"), "{s2}");
    assert!(s2.contains("b → c"), "{s2}");

    // --net: chain folds to a→c, create+delete cancel, modify folds.
    let (code, out, e) = timeline(&root, &["--net"]);
    assert_eq!(code, 0, "{e}");
    let s2 = &out[out.find("scan 2 ·").unwrap()..];
    assert!(s2.contains("+1 created, 1 moved"), "{s2}");
    assert!(s2.contains("MOVE   a → c"), "{s2}");
    assert!(!s2.contains("tmp"), "{s2}");
    assert!(!s2.contains("→ b"), "{s2}");
}

/// Acceptance 4: a clean scan yields no window by default, one
/// `no changes` line with --show-empty.
#[test]
fn clean_scan_hidden_unless_show_empty() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().to_path_buf();
    std::fs::write(root.join("a.txt"), b"a\n").unwrap();
    let (code, _o, e) = cairn(&root, &["init", "."]);
    assert_eq!(code, 0, "{e}");
    let (code, _o, e) = cairn(&root, &["scan"]); // clean scan 2
    assert_eq!(code, 0, "{e}");

    let (code, out, e) = timeline(&root, &[]);
    assert_eq!(code, 0, "{e}");
    assert!(!out.contains("scan 2"), "{out}");

    let (code, out, e) = timeline(&root, &["--show-empty"]);
    assert_eq!(code, 0, "{e}");
    assert!(out.contains("scan 2 ·"), "{out}");
    assert!(out.contains("no changes"), "{out}");
}

/// Acceptance 5: JSON parses, counts match human output, and JSON stays
/// complete beyond the 50-line human cap. --since/--until bound windows.
#[test]
fn json_complete_beyond_display_cap() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().to_path_buf();
    std::fs::write(root.join("seed.txt"), b"seed\n").unwrap();
    let (code, _o, e) = cairn(&root, &["init", "."]);
    assert_eq!(code, 0, "{e}");
    for i in 0..60 {
        std::fs::write(root.join(format!("n{i:03}.txt")), format!("n{i}\n")).unwrap();
    }
    let (code, _o, e) = cairn(&root, &["scan"]);
    assert_eq!(code, 0, "{e}");

    // Human: 50 event lines then the overflow note.
    let (code, out, e) = timeline(&root, &[]);
    assert_eq!(code, 0, "{e}");
    let s2 = &out[out.find("scan 2 ·").unwrap()..];
    assert!(s2.contains("+60 created"), "{s2}");
    assert!(s2.contains("… and 10 more"), "{s2}");
    assert_eq!(s2.matches("CREATE").count(), 50, "{s2}");

    let (code, out, e) = timeline(&root, &["--all"]);
    assert_eq!(code, 0, "{e}");
    assert_eq!(out.matches("CREATE").count(), 60, "{out}");

    // JSON: parses, every event present, counts agree with human.
    let (code, out, e) = timeline(&root, &["--json"]);
    assert_eq!(code, 0, "{e}");
    let w: Vec<serde_json::Value> = serde_json::from_str(&out).unwrap();
    assert_eq!(w.len(), 2, "{out}");
    assert_eq!(w[0]["scan_id"], 1);
    assert_eq!(w[1]["scan_id"], 2);
    assert_eq!(w[1]["counts"]["created"], 60);
    assert_eq!(w[1]["events"].as_array().unwrap().len(), 60, "{out}");
    assert_eq!(w[1]["events"][0]["kind"], "create");
    assert_eq!(w[1]["events"][0]["source"], "scan");

    // --since/--until by scan id bound the window list.
    let (code, out, e) = timeline(&root, &["--json", "--since", "2"]);
    assert_eq!(code, 0, "{e}");
    let w: Vec<serde_json::Value> = serde_json::from_str(&out).unwrap();
    assert_eq!(w.len(), 1);
    assert_eq!(w[0]["scan_id"], 2);
    let (code, out, e) = timeline(&root, &["--json", "--until", "1"]);
    assert_eq!(code, 0, "{e}");
    let w: Vec<serde_json::Value> = serde_json::from_str(&out).unwrap();
    assert_eq!(w.len(), 1);
    assert_eq!(w[0]["scan_id"], 1);
    // ISO date prefix resolves to the nearest scan.
    let (code, out, e) = timeline(&root, &["--json", "--since", "2999-01-01"]);
    assert_eq!(code, 0, "{e}");
    let w: Vec<serde_json::Value> = serde_json::from_str(&out).unwrap();
    assert_eq!(w.len(), 1);
    assert_eq!(w[0]["scan_id"], 2);
    // Bad inputs are usage errors.
    let (code, _o, _e) = timeline(&root, &["--since", "99"]);
    assert_eq!(code, 2);
}

/// Acceptance 6: a ledger with no checkpoints directory works
/// identically — timeline reads the events table only.
#[test]
fn works_without_checkpoints() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().to_path_buf();
    std::fs::write(root.join("a.txt"), b"a\n").unwrap();
    let (code, _o, e) = cairn(&root, &["init", "."]);
    assert_eq!(code, 0, "{e}");
    std::fs::write(root.join("b.txt"), b"b\n").unwrap();
    let (code, _o, e) = cairn(&root, &["scan"]);
    assert_eq!(code, 0, "{e}");
    assert!(root.join(".cairn/checkpoints").is_dir());
    std::fs::remove_dir_all(root.join(".cairn/checkpoints")).unwrap();

    let (code, out, e) = timeline(&root, &[]);
    assert_eq!(code, 0, "{e}");
    assert!(out.contains("scan 1 · baseline"), "{out}");
    assert!(out.contains("scan 2 ·"), "{out}");
    assert!(out.contains("+1 created"), "{out}");
}

// Acceptance 7 is covered by the existing compare golden tests:
// tests/compare.rs golden_table_report / golden_markdown_report /
// json_schema_snapshot must pass unchanged after the shared
// collapse_dir_moves refactor (run as part of `cargo test`).

// ---------- spec 014: display-time corroboration of hash-changed moves ----------

/// Init a tree holding `path` (multi-chunk content), then replace it with
/// `new` content at `new_path`, scan, and rewrite scan 2's recorded
/// delete+create into the pre-013 shape: a single hash_changed move event.
fn uncorroborated_move_fixture(root: &Path, path: &str, old: &[u8], new_path: &str, new: &[u8]) {
    std::fs::write(root.join(path), old).unwrap();
    let (code, _o, e) = cairn(root, &["init", "."]);
    assert_eq!(code, 0, "{e}");
    std::fs::remove_file(root.join(path)).unwrap();
    std::fs::write(root.join(new_path), new).unwrap();
    let (code, _o, e) = cairn(root, &["scan"]);
    assert_eq!(code, 0, "{e}");
    // A pre-013 ledger recorded an inode-only move here; reproduce that
    // history (events are append-only, so timeline must correct at
    // display time).
    sql(
        root,
        "DELETE FROM events WHERE scan_id=2 AND kind IN ('delete','create')",
    );
    sql(
        root,
        &format!(
            "INSERT INTO events(scan_id,ts,kind,path,old_path,hash,detail,source)
             VALUES (2, strftime('%s','now'), 'move', '{new_path}', '{path}', NULL,
                     '{{\"inode\":42,\"path_distance\":1,\"hash_changed\":true}}', 'scan')"
        ),
    );
}

/// Multi-chunk deterministic content (~50 KiB → several CDC chunks).
fn blob(seed: u32, n: usize) -> Vec<u8> {
    (0..n as u32).map(|i| ((i + seed) % 251) as u8).collect()
}

/// Spec 014 test 1: zero-overlap hash_changed move → DELETE+CREATE with
/// the uncorroborated note; counted as deleted/created, not moved.
#[test]
fn uncorroborated_move_renders_as_delete_create() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().to_path_buf();
    uncorroborated_move_fixture(
        &root,
        "page.html",
        &blob(0, 116_651),
        "notes.md",
        &blob(7_968, 7_968),
    );

    let (code, out, e) = timeline(&root, &[]);
    assert_eq!(code, 0, "{e}");
    assert!(!out.contains("MOVE"), "{out}");
    assert!(
        out.contains("DELETE page.html  (move attribution uncorroborated)"),
        "{out}"
    );
    assert!(
        out.contains("CREATE notes.md  (move attribution uncorroborated)"),
        "{out}"
    );
    assert!(out.contains("+1 created, 1 deleted"), "{out}");

    // JSON: delete+create pair carries corroboration + note; counts agree.
    let (code, out, e) = timeline(&root, &["--json"]);
    assert_eq!(code, 0, "{e}");
    let w: Vec<serde_json::Value> = serde_json::from_str(&out).unwrap();
    let w2 = &w[1];
    assert_eq!(w2["counts"]["moved"], 0, "{w2}");
    assert_eq!(w2["counts"]["deleted"], 1, "{w2}");
    assert_eq!(w2["counts"]["created"], 1, "{w2}");
    let evs = w2["events"].as_array().unwrap();
    assert_eq!(evs.len(), 2, "{evs:?}");
    assert_eq!(evs[0]["kind"], "delete");
    assert_eq!(evs[0]["path"], "page.html");
    assert_eq!(evs[1]["kind"], "create");
    assert_eq!(evs[1]["path"], "notes.md");
    for ev in evs {
        assert_eq!(ev["corroboration"]["verdict"], "uncorroborated", "{ev}");
        assert_eq!(ev["note"], "move attribution uncorroborated", "{ev}");
    }
}

/// Spec 014 test 2: hash_changed move with chunk overlap at/above the
/// moved_modified threshold stays a MOVE and shows the recomputed score.
#[test]
fn corroborated_move_stays_move_with_score() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().to_path_buf();
    // Same size, tail 10% rewritten → most chunks shared, similarity ~0.9.
    let b = blob(0, 50_000);
    let mut c = b.clone();
    for (i, byte) in c.iter_mut().enumerate().skip(45_000) {
        *byte = (i % 97) as u8;
    }
    uncorroborated_move_fixture(&root, "a.bin", &b, "b.bin", &c);

    let (code, out, e) = timeline(&root, &[]);
    assert_eq!(code, 0, "{e}");
    assert!(out.contains("MOVE   a.bin → b.bin  (sim "), "{out}");
    assert!(out.contains("1 moved"), "{out}");

    let (code, out, e) = timeline(&root, &["--json"]);
    assert_eq!(code, 0, "{e}");
    let w: Vec<serde_json::Value> = serde_json::from_str(&out).unwrap();
    let evs = w[1]["events"].as_array().unwrap();
    let mv = evs.iter().find(|e| e["kind"] == "move").expect("{evs:?}");
    assert_eq!(mv["corroboration"]["verdict"], "corroborated", "{mv}");
    let s = mv["corroboration"]["similarity"].as_f64().unwrap();
    assert!(s >= 0.5, "{s}");
}

/// Spec 014 test 3: missing checkpoint evidence → raw move plus
/// `(uncorroborated)`; never silently exonerated or convicted.
#[test]
fn missing_checkpoint_flags_unavailable() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().to_path_buf();
    uncorroborated_move_fixture(
        &root,
        "page.html",
        &blob(0, 116_651),
        "notes.md",
        &blob(7_968, 7_968),
    );
    std::fs::remove_dir_all(root.join(".cairn/checkpoints")).unwrap();

    let (code, out, e) = timeline(&root, &[]);
    assert_eq!(code, 0, "{e}");
    assert!(
        out.contains("MOVE   page.html → notes.md  (uncorroborated)"),
        "{out}"
    );
    assert!(out.contains("1 moved"), "{out}");

    let (code, out, e) = timeline(&root, &["--json"]);
    assert_eq!(code, 0, "{e}");
    let w: Vec<serde_json::Value> = serde_json::from_str(&out).unwrap();
    let evs = w[1]["events"].as_array().unwrap();
    let mv = evs.iter().find(|e| e["kind"] == "move").expect("{evs:?}");
    assert_eq!(mv["corroboration"]["verdict"], "unavailable", "{mv}");
}

/// Spec 014 test 4: a hash-unchanged move needs no corroboration — shown
/// with no score, and no checkpoint reads required at all.
#[test]
fn hash_unchanged_move_needs_no_corroboration() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().to_path_buf();
    std::fs::write(root.join("a.txt"), b"same\n").unwrap();
    let (code, _o, e) = cairn(&root, &["init", "."]);
    assert_eq!(code, 0, "{e}");
    std::fs::rename(root.join("a.txt"), root.join("b.txt")).unwrap();
    let (code, _o, e) = cairn(&root, &["scan"]);
    assert_eq!(code, 0, "{e}");
    // Prove no checkpoint reads happen: remove them entirely.
    std::fs::remove_dir_all(root.join(".cairn/checkpoints")).unwrap();

    let (code, out, e) = timeline(&root, &[]);
    assert_eq!(code, 0, "{e}");
    assert!(out.contains("MOVE   a.txt → b.txt"), "{out}");
    assert!(!out.contains("(sim"), "{out}");
    assert!(!out.contains("uncorroborated"), "{out}");
    let (code, out, e) = timeline(&root, &["--json"]);
    assert_eq!(code, 0, "{e}");
    let w: Vec<serde_json::Value> = serde_json::from_str(&out).unwrap();
    let evs = w[1]["events"].as_array().unwrap();
    assert!(
        evs.iter().all(|e| e.get("corroboration").is_none()),
        "{evs:?}"
    );
}

/// Spec 014 test 5: --no-corroborate shows the recorded events raw.
#[test]
fn no_corroborate_shows_raw_events() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().to_path_buf();
    uncorroborated_move_fixture(
        &root,
        "page.html",
        &blob(0, 116_651),
        "notes.md",
        &blob(7_968, 7_968),
    );

    let (code, out, e) = timeline(&root, &["--no-corroborate"]);
    assert_eq!(code, 0, "{e}");
    assert!(out.contains("MOVE   page.html → notes.md"), "{out}");
    assert!(!out.contains("uncorroborated"), "{out}");
    assert!(!out.contains("(sim"), "{out}");
    assert!(out.contains("1 moved"), "{out}");

    let (code, out, e) = timeline(&root, &["--json", "--no-corroborate"]);
    assert_eq!(code, 0, "{e}");
    let w: Vec<serde_json::Value> = serde_json::from_str(&out).unwrap();
    let evs = w[1]["events"].as_array().unwrap();
    assert!(
        evs.iter().all(|e| e.get("corroboration").is_none()),
        "{evs:?}"
    );
    assert_eq!(evs.len(), 1, "{evs:?}");
    assert_eq!(evs[0]["kind"], "move");
}

/// Spec 014a: the before-checkpoint exists but doesn't contain the move's
/// source — positive evidence the move was impossible, not missing
/// evidence. Mirrors production: source created in scan 1, legitimately
/// deleted in scan 2 (so checkpoint 2 lacks it), then a pre-fix scan 3
/// paired a new file against its lingering tombstone via inode reuse.
/// Renders DELETE+CREATE with the impossibility note; the similar-looking
/// missing-checkpoint case still yields `(uncorroborated)` — see
/// `missing_checkpoint_flags_unavailable`.
#[test]
fn impossible_move_renders_as_delete_create_with_note() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().to_path_buf();
    std::fs::write(root.join("page.html"), blob(0, 116_651)).unwrap();
    let (code, _o, e) = cairn(&root, &["init", "."]);
    assert_eq!(code, 0, "{e}");
    // Scan 2: the source is legitimately deleted — checkpoint 2 exists
    // and proves 'page.html' was gone before scan 3's window opened.
    std::fs::remove_file(root.join("page.html")).unwrap();
    let (code, _o, e) = cairn(&root, &["scan"]);
    assert_eq!(code, 0, "{e}");
    // Scan 3: a new file lands on the recycled inode; inject the pre-013
    // move event a recycled-inode pairing would have recorded.
    std::fs::write(root.join("notes.md"), blob(7_968, 7_968)).unwrap();
    let (code, _o, e) = cairn(&root, &["scan"]);
    assert_eq!(code, 0, "{e}");
    sql(
        &root,
        "DELETE FROM events WHERE scan_id=3 AND kind='create'",
    );
    sql(
        &root,
        "INSERT INTO events(scan_id,ts,kind,path,old_path,hash,detail,source)
         VALUES (3, strftime('%s','now'), 'move', 'notes.md', 'page.html', NULL,
                 '{\"inode\":42,\"path_distance\":1,\"hash_changed\":true}', 'scan')",
    );

    let (code, out, e) = timeline(&root, &[]);
    assert_eq!(code, 0, "{e}");
    // Scan 3 window: no MOVE at all — impossible trumps similarity.
    let w3 = out.split("scan 3").nth(1).expect("{out}");
    assert!(!w3.contains("MOVE"), "{w3}");
    assert!(
        w3.contains("DELETE page.html  (move impossible: source absent before window)"),
        "{w3}"
    );
    assert!(
        w3.contains("CREATE notes.md  (move impossible: source absent before window)"),
        "{w3}"
    );

    let (code, out, e) = timeline(&root, &["--json"]);
    assert_eq!(code, 0, "{e}");
    let w: Vec<serde_json::Value> = serde_json::from_str(&out).unwrap();
    let w3 = &w[2];
    assert_eq!(w3["counts"]["moved"], 0, "{w3}");
    assert_eq!(w3["counts"]["deleted"], 1, "{w3}");
    assert_eq!(w3["counts"]["created"], 1, "{w3}");
    let evs = w3["events"].as_array().unwrap();
    assert_eq!(evs.len(), 2, "{evs:?}");
    assert_eq!(evs[0]["kind"], "delete");
    assert_eq!(evs[0]["path"], "page.html");
    assert_eq!(evs[1]["kind"], "create");
    assert_eq!(evs[1]["path"], "notes.md");
    for ev in evs {
        assert_eq!(ev["corroboration"]["verdict"], "impossible", "{ev}");
        assert_eq!(
            ev["note"], "move impossible: source absent before window",
            "{ev}"
        );
    }
}
