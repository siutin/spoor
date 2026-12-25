//! Spec 020 acceptance tests — scan messages, the annotation layer.
//!
//! A message is the owner's narrative about a scan: written at scan time
//! (`scan -m`) or retroactively (`note`), editable, and carried on the
//! scans row. Display surfaces it in the timeline header, scan output,
//! the branch-list lane line, and JSON (`message` key, absent when
//! unset — zero-friction like spec 019).

mod common;

use std::path::Path;

use common::*;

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

fn note(root: &Path, args: &[&str]) -> (i32, String, String) {
    let mut a = vec!["note"];
    a.extend_from_slice(args);
    spoor(root, &a)
}

fn fixture(root: &Path) {
    std::fs::write(root.join("a.txt"), b"a\n").unwrap();
    let (code, _o, e) = spoor(root, &["init", "."]);
    assert_eq!(code, 0, "{e}");
}

/// Acceptance 1 — `scan -m` round-trips: scan summary, `note`, timeline
/// header, and JSON all carry it.
#[test]
fn scan_message_round_trips() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().to_path_buf();
    fixture(&root);

    std::fs::write(root.join("b.txt"), b"b\n").unwrap();
    let (code, out, e) = spoor(&root, &["scan", "-m", "归档 UI 第一步"]);
    assert_eq!(code, 0, "{e}");
    assert!(out.contains("note: 归档 UI 第一步"), "{out}");

    let (code, out, e) = note(&root, &["2"]);
    assert_eq!(code, 0, "{e}");
    assert_eq!(out.trim(), "归档 UI 第一步", "{out}");

    let (code, out, e) = timeline(&root, &[]);
    assert_eq!(code, 0, "{e}");
    assert!(
        out.contains("scan 2 ·") && out.contains("— 归档 UI 第一步"),
        "{out}"
    );

    let (code, out, e) = timeline(&root, &["--json"]);
    assert_eq!(code, 0, "{e}");
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    let arr = v.as_array().unwrap();
    assert!(arr[0].get("message").is_none(), "{}", arr[0]);
    assert_eq!(
        arr[1]["message"].as_str().unwrap(),
        "归档 UI 第一步",
        "{out}"
    );
    // The scan row holds it verbatim.
    let m = sqlq(&root, "SELECT message FROM scans WHERE id=2");
    assert_eq!(m.trim(), "归档 UI 第一步", "{m}");

    // scan --json carries the key only when set.
    std::fs::write(root.join("c.txt"), b"c\n").unwrap();
    let (code, out, e) = spoor(&root, &["scan", "--json"]);
    assert_eq!(code, 0, "{e}");
    assert!(serde_json::from_str::<serde_json::Value>(&out)
        .unwrap()
        .get("message")
        .is_none());
}

/// Acceptance 2 — `note` set / replace / clear / print on an old scan.
#[test]
fn note_set_replace_clear_print() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().to_path_buf();
    fixture(&root);
    std::fs::write(root.join("b.txt"), b"b\n").unwrap();
    let (code, _o, e) = spoor(&root, &["scan"]);
    assert_eq!(code, 0, "{e}");

    // Unset → prints nothing, clean exit.
    let (code, out, e) = note(&root, &["2"]);
    assert_eq!(code, 0, "{e}");
    assert_eq!(out, "");

    // Set on an old scan.
    let (code, out, e) = note(&root, &["2", "-m", "retroactive"]);
    assert_eq!(code, 0, "{e}");
    assert_eq!(out.trim(), "retroactive", "{out}");
    let (code, out, _e) = note(&root, &["2"]);
    assert_eq!(code, 0, "{_e}");
    assert_eq!(out.trim(), "retroactive");

    // Replace.
    let (code, _o, e) = note(&root, &["2", "-m", "better wording"]);
    assert_eq!(code, 0, "{e}");
    let (code, out, _e) = note(&root, &["2"]);
    assert_eq!(code, 0, "{_e}");
    assert_eq!(out.trim(), "better wording");

    // Clear with "".
    let (code, _o, e) = note(&root, &["2", "-m", ""]);
    assert_eq!(code, 0, "{e}");
    let (code, out, _e) = note(&root, &["2"]);
    assert_eq!(code, 0, "{_e}");
    assert_eq!(out, "");
    let m = sqlq(&root, "SELECT message FROM scans WHERE id=2");
    assert!(m.trim().is_empty(), "{m}");
    // And the timeline header drops it.
    let (_c, out, _e) = timeline(&root, &[]);
    assert!(!out.contains("better wording"), "{out}");

    // The date-prefix form resolves too (same rule as --since/--until).
    let (_c, out, _e) = note(&root, &["2", "-m", "again"]);
    assert!(out.trim() == "again");
    let (code, out, e) = note(&root, &["2099-01-01"]);
    assert_eq!(code, 0, "{e}");
    assert_eq!(out.trim(), "again", "{out}");
}

/// Acceptance 3 — merge scans auto-get the lineage message; `-m` on the
/// merge wins, and the lineage columns stay the machine truth either way.
#[test]
fn merge_auto_message_and_override() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().to_path_buf();
    fixture(&root);

    // Auto-message: `merge of '<lane>' (scans A–B)`.
    let (code, _o, e) = branch(&root, &["start", "reorg"]);
    assert_eq!(code, 0, "{e}");
    std::fs::write(root.join("b.txt"), b"b\n").unwrap();
    let (code, _o, e) = spoor(&root, &["scan"]);
    assert_eq!(code, 0, "{e}");
    let (code, _o, e) = branch(&root, &["merge", "reorg"]);
    assert_eq!(code, 0, "{e}");
    let (code, out, e) = note(&root, &["3"]);
    assert_eq!(code, 0, "{e}");
    assert_eq!(out.trim(), "merge of 'reorg' (scans 2–2)", "{out}");
    // The timeline header carries the lineage once — the message doesn't
    // print twice.
    let (code, out, e) = timeline(&root, &[]);
    assert_eq!(code, 0, "{e}");
    assert_eq!(
        out.matches("merge of 'reorg' (scans 2–2)").count(),
        1,
        "{out}"
    );

    // Override: -m wins; the merge columns stay the machine truth.
    let (code, _o, e) = branch(&root, &["start", "rework"]);
    assert_eq!(code, 0, "{e}");
    std::fs::write(root.join("c.txt"), b"c\n").unwrap();
    let (code, _o, e) = spoor(&root, &["scan"]);
    assert_eq!(code, 0, "{e}");
    let (code, _o, e) = branch(&root, &["merge", "rework", "-m", "custom fold-in"]);
    assert_eq!(code, 0, "{e}");
    let (code, out, e) = note(&root, &["5"]);
    assert_eq!(code, 0, "{e}");
    assert_eq!(out.trim(), "custom fold-in", "{out}");
    let (code, out, e) = timeline(&root, &[]);
    assert_eq!(code, 0, "{e}");
    // Lineage renders AND the custom message appends.
    assert!(
        out.contains("merge of 'rework' (scans 4–4)") && out.contains("— custom fold-in"),
        "{out}"
    );
    // Lineage columns unaffected by the override.
    let row = sqlq(
        &root,
        "SELECT merged_branch, merge_base_scan, merge_tip_scan FROM scans WHERE id=5",
    );
    assert_eq!(row.trim(), "rework|4|4", "{row}");
}

/// Acceptance 4 — multiline: first line in the header, full text in
/// `note` and JSON; over-long first lines ellipsize in the header.
#[test]
fn multiline_first_line_headline_full_elsewhere() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().to_path_buf();
    fixture(&root);
    let long_first =
        "the first line of this note is deliberately longer than sixty characters";
    let msg = format!("{long_first}\nsecond line\nthird line");

    std::fs::write(root.join("b.txt"), b"b\n").unwrap();
    let (code, _o, e) = spoor(&root, &["scan", "-m", &msg]);
    assert_eq!(code, 0, "{e}");

    // Header: first line only, ellipsized at ~60 chars.
    let (code, out, e) = timeline(&root, &[]);
    assert_eq!(code, 0, "{e}");
    let hdr = out.lines().find(|l| l.contains("scan 2 ·")).expect(&out);
    assert!(hdr.contains('…'), "{hdr}");
    assert!(!hdr.contains("sixty characters"), "{hdr}");
    assert!(!out.contains("second line"), "{out}");

    // note and JSON carry the full message verbatim.
    let (code, out, e) = note(&root, &["2"]);
    assert_eq!(code, 0, "{e}");
    assert_eq!(out.trim_end(), msg, "{out}");
    let (code, out, e) = timeline(&root, &["--json"]);
    assert_eq!(code, 0, "{e}");
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(v.as_array().unwrap()[1]["message"].as_str().unwrap(), msg);
}

/// Acceptance 5 — v2 → v3 migration: a pre-feature ledger opens, all
/// messages NULL, and the zero-friction output is unchanged.
#[test]
fn v2_ledger_migrates_with_null_messages() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().to_path_buf();
    fixture(&root);
    std::fs::write(root.join("b.txt"), b"b\n").unwrap();
    let (code, _o, e) = spoor(&root, &["scan"]);
    assert_eq!(code, 0, "{e}");

    // Downgrade to the v2 shape: no message column, schema_version 2.
    sql(
        &root,
        "ALTER TABLE scans DROP COLUMN message;
         UPDATE meta SET value='2' WHERE key='schema_version';
         PRAGMA user_version=2;",
    );

    // Next command migrates: scans intact, every message NULL.
    let (code, out, e) = timeline(&root, &[]);
    assert_eq!(code, 0, "{e}");
    assert!(out.contains("scan 1 · baseline"), "{out}");
    assert!(out.contains("scan 2 ·"), "{out}");
    assert!(!out.contains('—'), "no note text in headers: {out}");
    let m = sqlq(&root, "SELECT COUNT(*) FROM scans WHERE message IS NOT NULL");
    assert_eq!(m.trim(), "0", "{m}");
    let sv = sqlq(&root, "SELECT value FROM meta WHERE key='schema_version'");
    assert_eq!(sv.trim(), "3", "{sv}");

    // Zero-friction: plain scans produce no `note:` line and no JSON key.
    std::fs::write(root.join("c.txt"), b"c\n").unwrap();
    let (code, out, e) = spoor(&root, &["scan"]);
    assert_eq!(code, 0, "{e}");
    assert!(!out.contains("note:"), "{out}");
    let (code, out, e) = spoor(&root, &["scan", "--json"]);
    assert_eq!(code, 0, "{e}");
    assert!(serde_json::from_str::<serde_json::Value>(&out)
        .unwrap()
        .get("message")
        .is_none());
}

/// Acceptance 6 — `note` errors: bad scan id, missing ledger, sane exit
/// codes.
#[test]
fn note_errors() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().to_path_buf();
    fixture(&root);

    // Nonexistent scan id — usage error, exit 2.
    let (code, _o, e) = note(&root, &["99"]);
    assert_eq!(code, 2, "rc={code} err={e}");
    assert!(e.contains("no scan 99"), "{e}");
    let (code, _o, e) = note(&root, &["99", "-m", "x"]);
    assert_eq!(code, 2, "rc={code} err={e}");
    assert!(e.contains("no scan 99"), "{e}");

    // Garbage argument is a usage error too.
    let (code, _o, e) = note(&root, &["frobnicate"]);
    assert_eq!(code, 2, "rc={code} err={e}");

    // No spoor root → the standard not-a-root error, not a panic.
    let bare = tempfile::tempdir().unwrap();
    let (code, _o, e) = note(bare.path(), &["1"]);
    assert_ne!(code, 0, "{e}");
}

/// `spoor scan -m` on a no-op scan still stores the message — the row is
/// written per current behavior and the annotation goes with it.
#[test]
fn message_on_noop_scan() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().to_path_buf();
    fixture(&root);
    let (code, _o, e) = spoor(&root, &["scan", "-m", "nothing moved"]);
    assert_eq!(code, 0, "{e}");
    let (code, out, e) = note(&root, &["2"]);
    assert_eq!(code, 0, "{e}");
    assert_eq!(out.trim(), "nothing moved", "{out}");
    // The empty window is hidden by default; --show-empty shows the note.
    let (code, out, e) = timeline(&root, &["--show-empty"]);
    assert_eq!(code, 0, "{e}");
    assert!(out.contains("— nothing moved"), "{out}");
}

/// Lane-line and merged-message visibility follow the lane (spec 020
/// edge cases): the tip scan's message rides the `spoor branch` lane
/// line; an abandoned lane's messages hide with it.
#[test]
fn branch_list_tip_message_and_lane_visibility() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().to_path_buf();
    fixture(&root);
    let (code, _o, e) = branch(&root, &["start", "wip"]);
    assert_eq!(code, 0, "{e}");
    std::fs::write(root.join("x.txt"), b"x\n").unwrap();
    let (code, _o, e) = spoor(&root, &["scan", "-m", "wip tip"]);
    assert_eq!(code, 0, "{e}");

    // Lane line carries the tip scan's message.
    let (code, out, e) = branch(&root, &[]);
    assert_eq!(code, 0, "{e}");
    assert!(out.contains("wip") && out.contains("— wip tip"), "{out}");

    // Abandon hides its scans and their messages with it.
    let (code, _o, e) = branch(&root, &["abandon", "wip", "--yes"]);
    assert_eq!(code, 0, "{e}");
    let (code, out, e) = timeline(&root, &[]);
    assert_eq!(code, 0, "{e}");
    assert!(!out.contains("wip tip"), "{out}");
    let (code, out, e) = timeline(&root, &["--include-abandoned"]);
    assert_eq!(code, 0, "{e}");
    assert!(out.contains("— wip tip"), "{out}");
    // `note` addresses the row globally — the id still resolves.
    let (code, out, e) = note(&root, &["2"]);
    assert_eq!(code, 0, "{e}");
    assert_eq!(out.trim(), "wip tip", "{out}");
}
