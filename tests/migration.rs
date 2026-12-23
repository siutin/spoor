//! Spec 017: `.cairn` → `.spoor` state-dir migration and the rename's
//! user-visible surface (binary name, help text, error strings, stamp
//! labels read back leniently).

mod common;

use std::path::Path;

use common::*;

/// Give `root` a pre-rename state dir: `spoor init` wrote `.spoor`; rename
/// it back to `.cairn` to simulate a tree last touched by `cairn`.
fn make_legacy(root: &Path) {
    std::fs::rename(root.join(".spoor"), root.join(".cairn")).unwrap();
}

#[test]
fn scan_migrates_legacy_state_dir() {
    let f = Fixture::build();
    f.init_quiet();
    make_legacy(&f.root());

    let (code, _o, e) = f.scan();
    assert_eq!(code, 0, "scan failed: {e}");
    assert!(f.path(".spoor").is_dir());
    assert!(!f.path(".cairn").exists());
    assert!(
        e.contains(".cairn") && e.contains(".spoor"),
        "expected a migration note on stderr, got: {e}"
    );

    // Ledger intact: second scan is clean and quiet, log still reads.
    let (code, _o, e) = f.scan();
    assert_eq!(code, 0, "second scan failed: {e}");
    assert!(
        !e.contains("migrated"),
        "second scan re-printed the note: {e}"
    );
    let (code, out, e) = spoor(&f.root(), &["log"]);
    assert_eq!(code, 0, "log failed: {e}");
    assert!(out.contains("scan"), "event history lost: {out}");
    let (code, _o, e) = f.status();
    assert_eq!(code, 0, "status not clean after migration: {e}");
}

#[test]
fn subdirectory_resolves_and_migrates_legacy_root() {
    let f = Fixture::build();
    f.init_quiet();
    make_legacy(&f.root());

    let sub = f.path("dir with spaces");
    let (code, _o, e) = spoor(&sub, &["scan"]);
    assert_eq!(code, 0, "scan from subdir failed: {e}");
    assert!(f.path(".spoor").is_dir());
    assert!(!f.path(".cairn").exists());
    let (code, _o, e) = f.status();
    assert_eq!(code, 0, "status not clean after rescan: {e}");
}

#[test]
fn explicit_root_flag_migrates() {
    let f = Fixture::build();
    f.init_quiet();
    make_legacy(&f.root());

    let elsewhere = tempfile::tempdir().unwrap();
    let (code, _o, e) = spoor(
        elsewhere.path(),
        &["--root", f.root().to_str().unwrap(), "scan"],
    );
    assert_eq!(code, 0, "scan --root failed: {e}");
    assert!(f.path(".spoor").is_dir());
    assert!(!f.path(".cairn").exists());
}

#[test]
fn both_state_dirs_is_a_conflict_error() {
    let f = Fixture::build();
    f.init_quiet();
    // Legacy leftover next to the live `.spoor` — never silently picked.
    std::fs::create_dir(f.path(".cairn")).unwrap();

    let (code, _o, e) = f.scan();
    assert_ne!(code, 0, "conflict did not error");
    assert!(
        e.contains(".cairn") && e.contains(".spoor"),
        "conflict error should name both dirs: {e}"
    );
    assert!(f.path(".cairn").is_dir() && f.path(".spoor").is_dir());
}

#[test]
fn init_on_legacy_root_migrates_then_reports_existing() {
    let f = Fixture::build();
    f.init_quiet();
    make_legacy(&f.root());

    let (code, _o, e) = spoor(&f.root(), &["init", "."]);
    assert_ne!(code, 0, "re-init unexpectedly succeeded");
    assert!(f.path(".spoor").is_dir(), "init did not migrate: {e}");
    assert!(!f.path(".cairn").exists());
    assert!(e.contains("already exists"), "{e}");
}

#[test]
fn ledger_source_migrates_on_compare() {
    // A `ledger:` / dir-with-ledger source pointing at a pre-rename tree
    // resolves through the same migration.
    let f = Fixture::build();
    f.init_quiet();
    let other = Fixture::build();
    other.init_quiet();
    make_legacy(&other.root());

    let src = format!("ledger:{}", other.root().display());
    let (code, _o, e) = spoor(&f.root(), &["compare", &src, &src]);
    assert_eq!(code, 0, "compare on legacy ledger failed: {e}");
    assert!(other.path(".spoor").is_dir());
    assert!(!other.path(".cairn").exists());
}

#[test]
fn help_and_errors_never_say_cairn() {
    let tmp = tempfile::tempdir().unwrap();
    let (code, out, _e) = spoor(tmp.path(), &["--help"]);
    assert_eq!(code, 0);
    assert!(
        !out.to_lowercase().contains("cairn"),
        "--help mentions cairn:\n{out}"
    );
    for sub in ["scan", "init", "compare", "watch", "timeline"] {
        let (_c, out, _e) = spoor(tmp.path(), &[sub, "--help"]);
        assert!(
            !out.to_lowercase().contains("cairn"),
            "{sub} --help mentions cairn"
        );
    }
    // Error paths: no ledger under cwd, bogus source.
    let (_c, _o, e) = spoor(tmp.path(), &["scan"]);
    assert!(!e.to_lowercase().contains("cairn"), "error says cairn: {e}");
    let (_c, _o, e) = spoor(tmp.path(), &["verify", "nope-xyz"]);
    assert!(!e.to_lowercase().contains("cairn"), "error says cairn: {e}");
}

/// A stamp written pre-rename (`format: "cairn-manifest"`, `tool.name:
/// "cairn"`) must still verify — labels are informational on read.
#[test]
fn legacy_labeled_stamp_still_verifies() {
    let f = Fixture::build();
    f.init_quiet();
    let stamp = f.path("stamp.tar.zst");
    let (code, _o, e) = spoor(&f.root(), &["stamp", "stamp.tar.zst"]);
    assert_eq!(code, 0, "stamp failed: {e}");

    // Rewrite the embedded manifest's labels to the pre-rename spellings.
    // "spoor" and "cairn" are the same length, so a byte-level swap inside
    // the decompressed tar keeps member offsets intact.
    let packed = std::fs::read(&stamp).unwrap();
    let tar = zstd::stream::decode_all(&packed[..]).unwrap();
    let relabeled = replace_all(&tar, b"spoor", b"cairn");
    assert_ne!(relabeled, tar, "manifest contained no spoor label");
    let repacked = zstd::stream::encode_all(&relabeled[..], 0).unwrap();
    let legacy = f.path("legacy.cairn.tar.zst");
    std::fs::write(&legacy, repacked).unwrap();

    let (code, out, e) = spoor(&f.root(), &["verify", "legacy.cairn.tar.zst"]);
    assert_eq!(code, 0, "legacy-labeled stamp failed verify: {out}{e}");
}

fn replace_all(hay: &[u8], from: &[u8], to: &[u8]) -> Vec<u8> {
    assert_eq!(from.len(), to.len());
    let mut out = Vec::with_capacity(hay.len());
    let mut i = 0;
    while i < hay.len() {
        if hay[i..].starts_with(from) {
            out.extend_from_slice(to);
            i += from.len();
        } else {
            out.push(hay[i]);
            i += 1;
        }
    }
    out
}
