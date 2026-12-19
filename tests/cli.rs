//! M4 tests: log filters, gc, completions, --json, exit-code conformance.

mod common;

use common::*;

#[test]
fn log_filters() {
    let f = Fixture::build();
    f.init_quiet();
    // --path prefix filters
    let (code, out, err) = cairn(&f.root(), &["log", "--path", "2023"]);
    assert_eq!(code, 0, "{err}");
    assert!(out.contains("2023/taiwan/IMG_2041.jpg"), "{out}");
    assert!(!out.contains("big.bin"), "{out}");

    // --since in the future → nothing
    let (code, out, _e) = cairn(&f.root(), &["log", "--since", "9999999999"]);
    assert_eq!(code, 0);
    assert!(out.contains("0 event"), "{out}");

    // --json is valid json array
    let evs = events_json(&f.root());
    assert!(!evs.is_empty());
    assert!(evs.iter().all(|e| e["kind"].is_string() && e["ts"].is_f64()));
}

#[test]
fn gc_is_opt_in() {
    let f = Fixture::build();
    f.init_quiet();
    std::fs::remove_file(f.path("big.bin")).unwrap();
    f.scan();
    // plain gc: retention is indefinite — removes nothing
    let (code, out, err) = cairn(&f.root(), &["gc"]);
    assert_eq!(code, 0, "{err}");
    assert!(out.contains("nothing to do"), "{out}");
    // positive duration also removes nothing (tombstone is fresh)
    let (_c, out, _e) = cairn(&f.root(), &["gc", "--tombstones-older-than", "30d"]);
    assert!(out.contains("removed 0"), "{out}");
}

#[test]
fn completion_all_shells() {
    let tmp = tempfile::tempdir().unwrap();
    for sh in ["bash", "zsh", "fish", "powershell", "elvish"] {
        let (code, out, err) = cairn(tmp.path(), &["completion", sh]);
        assert_eq!(code, 0, "{sh}: {err}");
        assert!(out.contains("cairn"), "{sh} completion empty");
    }
}

#[test]
fn json_output_modes() {
    let f = Fixture::build();
    let (code, _out, err) = cairn(&f.root(), &["--json", "init", "."]);
    assert_eq!(code, 0, "{err}");
    std::fs::write(f.path("n.json"), "{}").unwrap();
    let (code, out, err) = cairn(&f.root(), &["--json", "scan"]);
    assert_eq!(code, 0, "{err}");
    let j: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert!(j["summary"]["created"].as_u64().unwrap() >= 1);
    let (code, out, err) = cairn(&f.root(), &["--json", "status"]);
    assert_eq!(code, 0, "{err}");
    serde_json::from_str::<serde_json::Value>(&out).unwrap();
}

#[test]
fn exit_codes_conformance() {
    let f = Fixture::build();
    // usage error: verify bogus source → 2
    f.init_quiet();
    let (code, _o, _e) = cairn(&f.root(), &["verify", "/nonexistent-xyz"]);
    assert_eq!(code, 2);
    // init refuses double-init → 2
    let (code, _o, err) = cairn(&f.root(), &["init", "."]);
    assert_eq!(code, 2, "{err}");
    // init --force works and preserves journal/quarantine
    std::fs::write(f.path(".cairn/journal/test.jsonl"), "{}\n").unwrap();
    std::fs::write(f.path(".cairn/quarantine/keep.txt"), "q").unwrap();
    let (code, _o, err) = cairn(&f.root(), &["init", ".", "--force"]);
    assert_eq!(code, 0, "{err}");
    assert!(f.path(".cairn/journal/test.jsonl").exists());
    assert!(f.path(".cairn/quarantine/keep.txt").exists());
}

#[test]
fn init_refuses_existing() {
    let f = Fixture::build();
    f.init_quiet();
    let (code, _o, err) = cairn(&f.root(), &["init", "."]);
    assert_eq!(code, 2);
    assert!(err.contains("--force"), "{err}");
}

#[test]
fn root_walk_up() {
    let f = Fixture::build();
    f.init_quiet();
    // run status from a subdirectory → finds root by walking up
    let sub = f.path("2023/taiwan");
    let (code, out, err) = cairn(&sub, &["status"]);
    assert_eq!(code, 0, "{out} {err}");
    assert!(out.contains("clean"), "{out}");
}

#[test]
fn no_p2_commands_exist() {
    // compare/plan/apply/rollback/watch must NOT exist in P1 — not even stubs.
    let tmp = tempfile::tempdir().unwrap();
    for cmd in ["compare", "plan", "apply", "rollback", "watch"] {
        let (code, _o, _e) = cairn(tmp.path(), &[cmd]);
        assert_eq!(code, 2, "{cmd} should not exist");
    }
    let (_c, out, _e) = cairn(tmp.path(), &["--help"]);
    for cmd in ["compare", "plan", "apply", "rollback", "watch"] {
        assert!(!out.contains(cmd), "{cmd} must not appear in help");
    }
}
