//! Integration tests for spec 010 — scan checkpoints.

mod common;

use std::path::{Path, PathBuf};

use common::*;

/// Checkpoint filenames under `.spoor/checkpoints/`, sorted (lexical ==
/// chronological per the `NNNNN_<ts>` name scheme).
fn checkpoint_names(root: &Path) -> Vec<String> {
    let dir = root.join(".spoor/checkpoints");
    let mut names: Vec<String> = std::fs::read_dir(&dir)
        .map(|rd| {
            rd.filter_map(|e| {
                let n = e.unwrap().file_name().to_string_lossy().into_owned();
                n.ends_with(".manifest.json.zst").then_some(n)
            })
            .collect()
        })
        .unwrap_or_default();
    names.sort();
    names
}

/// Write a fake checkpoint file (bare manifest JSON, zstd) with an explicit
/// id+timestamp name — used to control resolution inputs.
fn fake_checkpoint(root: &Path, name: &str, manifest_json: &str) -> PathBuf {
    let path = root.join(".spoor/checkpoints").join(name);
    let bytes = zstd::stream::encode_all(manifest_json.as_bytes(), 3).unwrap();
    std::fs::write(&path, bytes).unwrap();
    path
}

fn manifest_one(path: &str, hash: &str) -> String {
    format!(
        r#"{{"format":"spoor-manifest","version":1,"entries":[
            {{"path":"{path}","type":"file","hash":"{hash}","size":1,"mode":420,"uid":0,"gid":0,"mtime":1.0}}
        ]}}"#
    )
}

#[test]
fn scans_write_checkpoints_and_compare_matches_events() {
    let f = Fixture::build();
    f.init_quiet(); // scan 1 (init) → checkpoint 00001
    std::fs::write(f.path("created.txt"), b"new\n").unwrap();
    let (code, _o, e) = f.scan();
    assert_eq!(code, 0, "scan failed: {e}"); // scan 2 → checkpoint 00002
    std::fs::write(f.path("created2.txt"), b"newer\n").unwrap();
    let (code, _o, e) = f.scan();
    assert_eq!(code, 0, "scan failed: {e}"); // scan 3 → checkpoint 00003

    let names = checkpoint_names(&f.root());
    assert_eq!(names.len(), 3, "expected 3 checkpoints: {names:?}");
    assert!(names[0].starts_with("00001_"), "{names:?}");
    assert!(names[1].starts_with("00002_"), "{names:?}");
    assert!(names[2].starts_with("00003_"), "{names:?}");

    // `spoor checkpoints` lists them in order with entry counts and sizes.
    let (code, out, e) = spoor(&f.root(), &["checkpoints"]);
    assert_eq!(code, 0, "checkpoints failed: {e}");
    assert!(out.contains("3 checkpoint(s)"), "{out}");
    let (code, out, e) = spoor(&f.root(), &["checkpoints", "--json"]);
    assert_eq!(code, 0, "checkpoints --json failed: {e}");
    let listed: Vec<serde_json::Value> = serde_json::from_str(&out).unwrap();
    assert_eq!(listed.len(), 3);
    let ids: Vec<i64> = listed
        .iter()
        .map(|c| c["scan_id"].as_i64().unwrap())
        .collect();
    assert_eq!(ids, vec![1, 2, 3]);
    assert!(listed[0]["entries"].as_u64().unwrap() > 0);
    assert!(listed[0]["bytes"].as_u64().unwrap() > 0);

    // Diff checkpoint 2 → 3: the created file shows as introduced — the same
    // thing the events log recorded for scan 3.
    let creates: Vec<String> = events_json(&f.root())
        .iter()
        .filter(|e| e["kind"] == "create" && e["scan_id"] == 3)
        .map(|e| e["path"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(creates, vec!["created2.txt"]);
    let (code, out, e) = spoor(
        &f.root(),
        &["compare", "checkpoint:2", "checkpoint:3", "--json"],
    );
    assert_eq!(code, 1, "compare failed to run: {e}");
    let report: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(report["summary"]["introduced"], 1);
    let introduced: Vec<&str> = report["entries"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["bucket"] == "introduced")
        .map(|e| e["path"].as_str().unwrap())
        .collect();
    assert_eq!(
        introduced,
        creates.iter().map(String::as_str).collect::<Vec<_>>()
    );
}

#[test]
fn checkpoint_manifest_carries_extension_key() {
    let f = Fixture::build();
    f.init_quiet();
    let (code, _o, e) = f.scan();
    assert_eq!(code, 0, "scan failed: {e}");
    let name = checkpoint_names(&f.root())
        .into_iter()
        .find(|n| n.starts_with("00002_"))
        .expect("scan checkpoint");
    let bytes = std::fs::read(f.path(&format!(".spoor/checkpoints/{name}"))).unwrap();
    let text = String::from_utf8(zstd::stream::decode_all(bytes.as_slice()).unwrap()).unwrap();
    let m: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert_eq!(m["tool"]["checkpoint"]["scan_id"], 2);
    assert_eq!(m["tool"]["checkpoint"]["trigger"], "scan");
    // Chunks are stored (move+edit detection depends on them).
    let big = m["entries"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["path"] == "big.bin")
        .unwrap();
    assert!(big["chunks"].as_array().unwrap().len() > 1);
}

#[test]
fn source_addressing_latest_previous_scanid_and_iso() {
    let f = Fixture::build();
    f.init_quiet();
    std::fs::write(f.path("step.txt"), b"one\n").unwrap();
    f.scan();
    std::fs::write(f.path("step2.txt"), b"two\n").unwrap();
    f.scan();

    // latest == latest == latest~0 → identical.
    let (code, _o, e) = spoor(
        &f.root(),
        &["compare", "checkpoint:latest", "checkpoint:latest"],
    );
    assert_eq!(code, 0, "{e}");
    let (code, _o, e) = spoor(
        &f.root(),
        &["compare", "checkpoint:latest", "checkpoint:latest~0"],
    );
    assert_eq!(code, 0, "{e}");

    // latest~1 is the previous scan: exactly one introduced file.
    let (code, out, e) = spoor(
        &f.root(),
        &[
            "compare",
            "checkpoint:latest~1",
            "checkpoint:latest",
            "--json",
        ],
    );
    assert_eq!(code, 1, "{e}");
    let r: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(r["summary"]["introduced"], 1);

    // Scan-id form: checkpoint:1 (init) → checkpoint:3 = two creates.
    let (code, out, e) = spoor(
        &f.root(),
        &["compare", "checkpoint:1", "checkpoint:3", "--json"],
    );
    assert_eq!(code, 1, "{e}");
    let r: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(r["summary"]["introduced"], 2);

    // ISO-prefix nearest: two fake checkpoints at known times.
    fake_checkpoint(
        &f.root(),
        "00090_20200101T120000Z.manifest.json.zst",
        &manifest_one("a.txt", "hA"),
    );
    fake_checkpoint(
        &f.root(),
        "00091_20200101T180000Z.manifest.json.zst",
        &manifest_one("b.txt", "hB"),
    );
    // 20:00 is nearer 18:00 → resolves to scan 90? no — nearest is 18:00 (id 91).
    let (code, out, e) = spoor(
        &f.root(),
        &[
            "compare",
            "checkpoint:2020-01-01T20",
            "checkpoint:91",
            "--json",
        ],
    );
    assert_eq!(
        code, 0,
        "ISO nearest should pick the 18:00 checkpoint: {e} {out}"
    );
    // 14:00 is exactly between 12:00 and 18:00? No — use 15:00 (equidistant
    // would be 15:00); test the tie rule with a clean tie instead: 13:00 is
    // nearer 12:00. Tie: make them 2h each side → 14:00 with 12:00 and 16:00.
    let (code, out, e) = spoor(
        &f.root(),
        &[
            "compare",
            "checkpoint:2020-01-01T13",
            "checkpoint:90",
            "--json",
        ],
    );
    assert_eq!(
        code, 0,
        "ISO nearest should pick the 12:00 checkpoint: {e} {out}"
    );
}

#[test]
fn iso_prefix_tie_picks_earlier() {
    let f = Fixture::build();
    f.init_quiet();
    fake_checkpoint(
        &f.root(),
        "00090_20200101T120000Z.manifest.json.zst",
        &manifest_one("a.txt", "hA"),
    );
    fake_checkpoint(
        &f.root(),
        "00091_20200101T160000Z.manifest.json.zst",
        &manifest_one("b.txt", "hB"),
    );
    // 14:00 is exactly equidistant → the earlier checkpoint wins.
    let (code, out, e) = spoor(
        &f.root(),
        &[
            "compare",
            "checkpoint:2020-01-01T14",
            "checkpoint:90",
            "--json",
        ],
    );
    assert_eq!(
        code, 0,
        "tie should resolve to the earlier checkpoint: {e} {out}"
    );
}

#[test]
fn bad_checkpoint_refs_error_cleanly() {
    let f = Fixture::build();
    f.init_quiet();
    for src in [
        "checkpoint:99",       // no such scan id
        "checkpoint:latest~9", // out of range
        "checkpoint:2026-13",  // bad month
        "checkpoint:bogus",    // not a form at all
        "checkpoint:latest~x", // bad generation
        "checkpoint:",         // empty
    ] {
        let (code, _o, e) = spoor(&f.root(), &["compare", src, "."]);
        assert_eq!(code, 2, "{src} should be a usage error (got {code}): {e}");
    }
    // verify on a checkpoint errors cleanly (manifest without content).
    let (code, _o, e) = spoor(&f.root(), &["verify", "checkpoint:latest"]);
    assert_eq!(code, 2, "{e}");
}

#[test]
fn moved_modified_detected_via_chunks() {
    let f = Fixture::build();
    f.init_quiet(); // checkpoint 1
    // Move AND edit big.bin (50 KiB, multi-chunk) — most chunks survive.
    let big = f.path("big.bin");
    let mut content = std::fs::read(&big).unwrap();
    content.extend_from_slice(b"appended tail\n");
    std::fs::remove_file(&big).unwrap();
    std::fs::create_dir_all(f.path("sub")).unwrap();
    std::fs::write(f.path("sub/big-moved.bin"), &content).unwrap();
    f.scan(); // checkpoint 2

    let (code, out, e) = spoor(
        &f.root(),
        &["compare", "checkpoint:1", "checkpoint:2", "--json"],
    );
    assert_eq!(code, 1, "{e}");
    let r: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(
        r["summary"]["moved_modified"], 1,
        "expected MOVED_MODIFIED via chunk overlap: {out}"
    );
}

#[test]
fn checkpoint_write_failure_is_warning_not_failure() {
    let f = Fixture::build();
    f.init_quiet();
    let dir = f.path(".spoor/checkpoints");
    std::fs::set_permissions(&dir, std::os::unix::fs::PermissionsExt::from_mode(0o555)).unwrap();
    let (code, _o, e) = f.scan();
    // Restore write permission so tempdir cleanup can't trip on platforms
    // that require it.
    std::fs::set_permissions(&dir, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    assert_eq!(code, 0, "scan must succeed despite checkpoint failure: {e}");
    assert!(
        e.contains("warning: checkpoint write failed"),
        "expected checkpoint warning, got: {e}"
    );
    // The scan row still committed: status is clean.
    let (code, out, _) = f.status();
    assert_eq!(code, 0, "{out}");
}

#[test]
fn plan_to_checkpoint_blocks_restores() {
    let f = Fixture::build();
    f.init_quiet(); // checkpoint 1: has big.bin
    std::fs::remove_file(f.path("big.bin")).unwrap();
    f.scan(); // checkpoint 2: big.bin gone

    // Converging the live tree toward checkpoint:latest~1 must RESTORE
    // big.bin — a checkpoint carries no content → blocked.
    let plan_file = f.path("plan.json");
    let (code, out, e) = spoor(
        &f.root(),
        &[
            "plan",
            ".",
            "--to",
            "checkpoint:latest~1",
            "-o",
            plan_file.to_str().unwrap(),
        ],
    );
    assert_eq!(code, 1, "plan should be non-empty: {e}");
    let plan: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&plan_file).unwrap()).unwrap();
    let blocked: Vec<&serde_json::Value> = plan["ops"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|o| o["op"] == "RESTORE" && o["blocked"] == true)
        .collect();
    assert!(
        blocked.iter().any(|o| o["to"] == "big.bin"),
        "expected a blocked RESTORE for big.bin: {out}"
    );
}

#[test]
fn gc_removes_only_old_checkpoints() {
    let f = Fixture::build();
    f.init_quiet();
    f.scan();
    let recent = checkpoint_names(&f.root());
    assert_eq!(recent.len(), 2);
    // An old checkpoint by name (ts far in the past).
    fake_checkpoint(
        &f.root(),
        "00050_20200101T000000Z.manifest.json.zst",
        &manifest_one("old.txt", "hO"),
    );

    // No flag → nothing removed (infinite default).
    let (code, out, e) = spoor(&f.root(), &["gc"]);
    assert_eq!(code, 0, "{e}");
    assert!(out.contains("nothing to do"), "{out}");
    assert_eq!(checkpoint_names(&f.root()).len(), 3);

    // Tombstone gc does not touch checkpoints (independent flags).
    let (code, _o, e) = spoor(&f.root(), &["gc", "--tombstones-older-than", "0s"]);
    assert_eq!(code, 0, "{e}");
    assert_eq!(checkpoint_names(&f.root()).len(), 3);

    // --checkpoints-older-than removes only the old file.
    let (code, out, e) = spoor(&f.root(), &["gc", "--checkpoints-older-than", "30d"]);
    assert_eq!(code, 0, "{e}");
    assert!(out.contains("removed 1 checkpoint"), "{out}");
    assert_eq!(checkpoint_names(&f.root()), recent);
}

#[test]
fn rebuild_keeps_checkpoints() {
    let f = Fixture::build();
    f.init_quiet();
    f.scan();
    let before = checkpoint_names(&f.root());
    assert_eq!(before.len(), 2);
    let (code, _o, e) = spoor(&f.root(), &["scan", "--rebuild"]);
    assert_eq!(code, 0, "{e}");
    let after = checkpoint_names(&f.root());
    assert!(
        after.len() >= 2,
        "rebuild must not delete checkpoints: {after:?}"
    );
}
