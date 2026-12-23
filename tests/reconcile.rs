//! P3 integration tests: plan → apply → rollback (specs 005/008).
//!
//! Acceptance gates: convergence (compare vs desired shows only accounted
//! `.conflict-*` survivors), bit-for-bit rollback, zero content loss on the
//! adversarial fixture, and the 200-seed property test.

mod common;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;

use common::{spoor, spoor_at, spoor_stdin};
use serde_json::{json, Value};
use tempfile::TempDir;

// ---------- helpers ----------

fn write(p: &Path, data: &[u8]) {
    if let Some(parent) = p.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(p, data).unwrap();
}

/// Every path under `dir` (including dirs and symlinks, excluding `.spoor`),
/// sorted for determinism.
fn walk_all(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        // Tolerate unreadable dirs (adversarial fixture chmods one to 000).
        let Ok(rd) = std::fs::read_dir(&d) else { continue };
        for e in rd {
            let p = e.unwrap().path();
            if p.file_name().unwrap() == ".spoor" && p.parent().unwrap() == dir {
                continue;
            }
            if p.is_dir() && !p.is_symlink() {
                stack.push(p.clone());
            }
            out.push(p);
        }
    }
    out.sort();
    out
}

/// Flatten every mtime to a whole-second epoch (f64-exact) — single call.
fn norm_mtimes(dir: &Path, epoch: i64) {
    let mut paths = walk_all(dir);
    paths.push(dir.to_path_buf());
    let st = Command::new("touch")
        .arg("-h")
        .args(["-d", &format!("@{epoch}")])
        .args(&paths)
        .output()
        .unwrap();
    assert!(st.status.success());
}

fn cp_a(src: &Path, dst: &Path) {
    let st = Command::new("cp")
        .arg("-a")
        .arg(src)
        .arg(dst)
        .output()
        .unwrap();
    assert!(st.status.success(), "cp -a failed");
}

/// Build a desired tree, init+stamp it, return (dir, archive path).
fn stamped_desired(build: impl Fn(&Path)) -> (TempDir, PathBuf) {
    let t = TempDir::new().unwrap();
    build(t.path());
    norm_mtimes(t.path(), 1_600_000_000);
    let (code, _o, e) = spoor(t.path(), &["init", "."]);
    assert_eq!(code, 0, "init: {e}");
    let arch = t.path().join("desired.spoor.tar.zst");
    let (code, _o, e) = spoor(t.path(), &["stamp", arch.to_str().unwrap()]);
    assert_eq!(code, 0, "stamp: {e}");
    (t, arch)
}

fn plan_to(cwd: &Path, target: &Path, desired: &Path, plan_out: &Path) -> (i32, String, String) {
    spoor(
        cwd,
        &[
            "plan",
            target.to_str().unwrap(),
            "--to",
            desired.to_str().unwrap(),
            "-o",
            plan_out.to_str().unwrap(),
        ],
    )
}

fn read_plan(p: &Path) -> Value {
    serde_json::from_str(&std::fs::read_to_string(p).unwrap()).unwrap()
}

fn ops(plan: &Value) -> &Vec<Value> {
    plan["ops"].as_array().unwrap()
}

fn op_names(plan: &Value) -> Vec<String> {
    ops(plan)
        .iter()
        .map(|o| o["op"].as_str().unwrap().to_string())
        .collect()
}

fn ops_named<'p>(plan: &'p Value, name: &str) -> Vec<&'p Value> {
    ops(plan)
        .iter()
        .filter(|o| o["op"] == name)
        .collect()
}

/// `spoor compare <a> <b> --format json` — both plain dirs or archives.
fn compare_json(cwd: &Path, a: &Path, b: &Path) -> (i32, Value) {
    let (code, out, err) = spoor(
        cwd,
        &[
            "compare",
            a.to_str().unwrap(),
            b.to_str().unwrap(),
            "--format",
            "json",
        ],
    );
    assert!(code == 0 || code == 1, "compare failed: {err}");
    (code, serde_json::from_str(&out).unwrap())
}

/// Non-unchanged entries of a compare report.
fn diffs(report: &Value) -> Vec<&Value> {
    report["entries"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["bucket"] != "unchanged")
        .collect()
}

/// Content multiset of everything under `dir` INCLUDING `.spoor` (quarantine
/// survivors count). Files → bytes; symlinks → b"link:"+target.
fn content_bag(dir: &Path) -> BTreeMap<Vec<u8>, usize> {
    let mut bag = BTreeMap::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&d) else {
            // Unreadable dir — record a sentinel so its existence still
            // counts (contents are unknowable on both sides).
            *bag.entry(b"unreadable-dir".to_vec()).or_insert(0) += 1;
            continue;
        };
        for e in rd {
            let p = e.unwrap().path();
            let md = std::fs::symlink_metadata(&p).unwrap();
            if md.file_type().is_symlink() {
                let t = std::fs::read_link(&p).unwrap();
                let mut k = b"link:".to_vec();
                k.extend(t.as_os_str().as_encoded_bytes());
                *bag.entry(k).or_insert(0) += 1;
            } else if md.is_dir() {
                stack.push(p);
            } else if md.is_file() {
                *bag.entry(std::fs::read(&p).unwrap()).or_insert(0) += 1;
            }
        }
    }
    bag
}

/// bag(before) ⊆ bag(after) — the "no content ever lost" check.
fn assert_no_content_loss(before: &BTreeMap<Vec<u8>, usize>, after: &BTreeMap<Vec<u8>, usize>) {
    for (k, n) in before {
        let have = after.get(k).copied().unwrap_or(0);
        assert!(
            have >= *n,
            "content lost: {} bytes present {n}x before, {have}x after",
            k.len()
        );
    }
}

fn journals(target: &Path) -> Vec<PathBuf> {
    let dir = target.join(".spoor/journal");
    let mut v: Vec<PathBuf> = std::fs::read_dir(&dir)
        .map(|rd| {
            rd.filter_map(|e| e.ok())
                .map(|e| e.path())
                .filter(|p| p.extension().is_some_and(|x| x == "jsonl"))
                .collect()
        })
        .unwrap_or_default();
    v.sort();
    v
}

fn journal_lines(p: &Path) -> Vec<Value> {
    std::fs::read_to_string(p)
        .unwrap()
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

// ---------- M1: plan generation ----------

/// The workhorse fixture: desired has a kept file, an edited file, a moved
/// file, a new file in a new dir, an empty dir; target has local edits,
/// the pre-move file, extra junk, an empty dir to prune.
struct Pair {
    _tmp: TempDir,
    target: PathBuf,
    desired_arch: PathBuf,
    _desired: TempDir,
}

fn conflict_pair(policy: &str) -> Pair {
    let tmp = TempDir::new().unwrap();
    let target = tmp.path().join("target");
    // Desired: keep.txt same; mod.txt desired-version; moved.txt (was
    // old.txt); sub/new.txt introduced.
    let (desired, arch) = stamped_desired(|d| {
        write(&d.join("keep.txt"), b"keep\n");
        write(&d.join("mod.txt"), b"desired version\n");
        write(&d.join("moved.txt"), b"move me\n");
        write(&d.join("sub/new.txt"), b"new file\n");
    });
    // Target: keep.txt same; mod.txt local edit; old.txt = moved content;
    // extra.txt junk; emptydir/ empty.
    write(&target.join("keep.txt"), b"keep\n");
    write(&target.join("mod.txt"), b"local version\n");
    write(&target.join("old.txt"), b"move me\n");
    write(&target.join("extra.txt"), b"junk\n");
    std::fs::create_dir_all(target.join("emptydir")).unwrap();
    norm_mtimes(&target, 1_600_000_000);
    let plan_path = tmp.path().join("plan.json");
    let mut args = vec![];
    if !policy.is_empty() {
        args.push("--conflict-policy");
        args.push(policy);
    }
    let mut argv: Vec<&str> = vec![
        "plan",
        "target",
        "--to",
        arch.to_str().unwrap(),
        "-o",
        "plan.json",
    ];
    argv.extend(args);
    let (code, _o, e) = spoor(tmp.path(), &argv);
    assert!(code == 0 || code == 1, "plan failed: {e}");
    assert!(plan_path.exists());
    Pair { _tmp: tmp, target, desired_arch: arch, _desired: desired }
}

#[test]
fn plan_emits_all_op_kinds() {
    let pair = conflict_pair("");
    let plan = read_plan(&pair._tmp.path().join("plan.json"));
    let names = op_names(&plan);
    assert!(names.contains(&"QUARANTINE".into()), "{names:?}");
    assert!(names.contains(&"MKDIR".into()), "{names:?}"); // sub/
    assert!(names.contains(&"MOVE".into()), "{names:?}"); // old.txt -> moved.txt
    assert!(names.contains(&"RESTORE".into()), "{names:?}"); // new.txt + mod.txt
    assert!(names.contains(&"CONFLICT".into()), "{names:?}"); // mod.txt
    assert!(names.contains(&"PRUNE_EMPTY_DIR".into()), "{names:?}");

    // Fixed execution order: QUARANTINE < MKDIR < MOVE < COPY < RESTORE <
    // RELINK/SET_META < PRUNE_EMPTY_DIR < dir-meta SET_META. CONFLICT is a
    // marker riding inside its resolution's group → excluded.
    let desired_root = pair._desired.path();
    let rank = |o: &Value| -> Option<i32> {
        Some(match o["op"].as_str().unwrap() {
            "QUARANTINE" => 0,
            "MKDIR" => 1,
            "MOVE" => 2,
            "COPY" => 3,
            "RESTORE" => 4,
            "RELINK" => 5,
            // A SET_META on a desired-side dir is a post-prune dir stamp.
            "SET_META" if desired_root.join(o["path"].as_str().unwrap()).is_dir() => 7,
            "SET_META" => 5,
            "PRUNE_EMPTY_DIR" => 6,
            "CONFLICT" => return None,
            other => panic!("unexpected op {other}"),
        })
    };
    let ranks: Vec<i32> = ops(&plan).iter().filter_map(rank).collect();
    let mut sorted = ranks.clone();
    sorted.sort();
    assert_eq!(ranks, sorted, "op order violates spec: {names:?}");

    // Old file quarantined (GONE), conflict marked on mod.txt.
    let quars = ops_named(&plan, "QUARANTINE");
    assert!(quars.iter().any(|o| o["path"] == "extra.txt"), "{quars:?}");
    let confs = ops_named(&plan, "CONFLICT");
    assert!(confs.iter().any(|o| o["path"] == "mod.txt"), "{confs:?}");
    // keep-both: local moved to mod.txt.conflict-<hash8> before restore.
    let mv = ops_named(&plan, "MOVE");
    assert!(
        mv.iter()
            .any(|o| o["from"] == "mod.txt" && o["to"].as_str().unwrap().starts_with("mod.txt.conflict-")),
        "{mv:?}"
    );
}

#[test]
fn plan_deterministic() {
    let tmp = TempDir::new().unwrap();
    let target = tmp.path().join("target");
    let (_d, arch) = stamped_desired(|d| {
        write(&d.join("a.txt"), b"aaaa\n");
        write(&d.join("d/e.txt"), b"ee\n");
    });
    write(&target.join("a.txt"), b"aaaa\n");
    write(&target.join("x.txt"), b"extra\n");
    norm_mtimes(&target, 1_600_000_000);

    let mut runs = Vec::new();
    for name in ["p1.json", "p2.json"] {
        let (c, _o, e) = plan_to(tmp.path(), &target, &arch, &tmp.path().join(name));
        assert!(c == 0 || c == 1, "{e}");
        let mut v = read_plan(&tmp.path().join(name));
        v["created_at"] = json!(null); // the only allowed difference
        runs.push(v);
    }
    assert_eq!(runs[0], runs[1], "plan is not deterministic");
}

#[test]
fn plan_dedup_prefers_copy_over_restore() {
    let tmp = TempDir::new().unwrap();
    let target = tmp.path().join("target");
    // Desired wants sub/copy.txt with content the target already has at
    // orig.txt — COPY must be emitted, no RESTORE for that content.
    let (_d, arch) = stamped_desired(|d| {
        write(&d.join("orig.txt"), b"shared\n");
        write(&d.join("sub/copy.txt"), b"shared\n");
    });
    write(&target.join("orig.txt"), b"shared\n");
    norm_mtimes(&target, 1_600_000_000);
    let plan_path = tmp.path().join("plan.json");
    let (c, _o, e) = plan_to(tmp.path(), &target, &arch, &plan_path);
    assert_eq!(c, 1, "{e}");
    let plan = read_plan(&plan_path);
    let copies = ops_named(&plan, "COPY");
    assert!(
        copies
            .iter()
            .any(|o| o["from"] == "orig.txt" && o["to"] == "sub/copy.txt"),
        "{copies:?}"
    );
    assert!(
        !ops_named(&plan, "RESTORE")
            .iter()
            .any(|o| o["to"] == "sub/copy.txt"),
        "in-tree dup should be COPY, not RESTORE"
    );
}

#[test]
fn plan_blocked_restore_for_manifest_only_source() {
    let tmp = TempDir::new().unwrap();
    let target = tmp.path().join("target");
    let d = TempDir::new().unwrap();
    write(&d.path().join("present.txt"), b"data\n");
    write(&d.path().join("gone-from-target.txt"), b"missing\n");
    let (code, _o, e) = spoor(d.path(), &["init", "."]);
    assert_eq!(code, 0, "{e}");
    let mf = d.path().join("desired.manifest.json");
    let (code, _o, e) = spoor(
        d.path(),
        &["stamp", mf.to_str().unwrap(), "--manifest-only"],
    );
    assert_eq!(code, 0, "{e}");

    write(&target.join("present.txt"), b"data\n");
    norm_mtimes(d.path(), 1_600_000_000);
    // re-stamp after mtime normalization so manifest meta matches
    let (code, _o, e) = spoor(d.path(), &["scan"]);
    assert_eq!(code, 0, "{e}");
    let (code, _o, e) = spoor(
        d.path(),
        &["stamp", mf.to_str().unwrap(), "--manifest-only"],
    );
    assert_eq!(code, 0, "{e}");
    norm_mtimes(&target, 1_600_000_000);

    let plan_path = tmp.path().join("plan.json");
    let (c, _o, e) = plan_to(tmp.path(), &target, &mf, &plan_path);
    assert_eq!(c, 1, "{e}");
    let plan = read_plan(&plan_path);
    let restores = ops_named(&plan, "RESTORE");
    let blocked: Vec<_> = restores.iter().filter(|o| o["blocked"] == true).collect();
    assert!(!blocked.is_empty(), "expected a blocked RESTORE: {restores:?}");
    assert!(
        blocked.iter().all(|o| o["source"].as_str().unwrap().contains("blocked")),
        "{blocked:?}"
    );
}

#[test]
fn plan_empty_when_converged() {
    let tmp = TempDir::new().unwrap();
    let target = tmp.path().join("target");
    let (_d, arch) = stamped_desired(|d| {
        write(&d.join("a.txt"), b"same\n");
        write(&d.join("d/b.txt"), b"two\n");
    });
    write(&target.join("a.txt"), b"same\n");
    write(&target.join("d/b.txt"), b"two\n");
    norm_mtimes(&target, 1_600_000_000);
    let (c, out, e) = plan_to(tmp.path(), &target, &arch, &tmp.path().join("p.json"));
    assert_eq!(c, 0, "converged plan must exit 0: {e} {out}");
    assert!(out.contains("no ops"), "{out}");
}

// ---------- M2: journal + apply core ----------

#[test]
fn apply_converges_except_accounted_conflicts() {
    let pair = conflict_pair("");
    let plan_path = pair._tmp.path().join("plan.json");
    let (code, out, err) = spoor(
        pair._tmp.path(),
        &["apply", plan_path.to_str().unwrap(), "--yes"],
    );
    assert_eq!(code, 0, "apply: {out} {err}");
    let (code, report) = compare_json(pair._tmp.path(), &pair.target, &pair.desired_arch);
    let ds = diffs(&report);
    for d in &ds {
        let p = d["path"].as_str().unwrap_or("");
        // In compare(baseline=target, target=desired) a file only the tree
        // has is `gone` — that's what accounted .conflict-* survivors are.
        assert!(
            d["bucket"] == "gone" && p.contains(".conflict-"),
            "unaccounted diff after apply: {d}"
        );
    }
    assert_eq!(ds.len(), 1, "expect exactly the mod.txt conflict: {ds:?}");
    assert!(code == 1);
    // Conflict file carries the local version; mod.txt has desired content.
    let conflict = std::fs::read_dir(&pair.target)
        .unwrap()
        .filter_map(|e| e.ok())
        .find(|e| e.file_name().to_string_lossy().starts_with("mod.txt.conflict-"))
        .unwrap();
    assert_eq!(
        std::fs::read(conflict.path()).unwrap(),
        b"local version\n"
    );
    assert_eq!(
        std::fs::read(pair.target.join("mod.txt")).unwrap(),
        b"desired version\n"
    );
}

#[test]
fn apply_journal_write_ahead_and_layout() {
    let pair = conflict_pair("");
    let plan_path = pair._tmp.path().join("plan.json");
    let (code, _o, _e) = spoor(
        pair._tmp.path(),
        &["apply", plan_path.to_str().unwrap(), "--yes"],
    );
    assert_eq!(code, 0);
    let js = journals(&pair.target);
    assert_eq!(js.len(), 1);
    let lines = journal_lines(&js[0]);
    assert_eq!(lines[0]["op"], "BEGIN");
    assert_eq!(lines.last().unwrap()["op"], "END");
    assert_eq!(lines.last().unwrap()["state"], "ok");
    // Every intent has a matching terminal outcome for the same seq.
    let intents: Vec<u64> = lines
        .iter()
        .filter(|l| l["state"] == "intent")
        .map(|l| l["seq"].as_u64().unwrap())
        .collect();
    for s in &intents {
        assert!(
            lines.iter().any(|l| l["seq"] == *s
                && (l["state"] == "done" || l["state"] == "skipped" || l["state"] == "failed")),
            "seq {s} has intent but no outcome"
        );
    }
    // Quarantine landed under .spoor/quarantine/batch-*/ with the index.
    let qdir = pair.target.join(".spoor/quarantine");
    let batches: Vec<_> = std::fs::read_dir(&qdir)
        .unwrap()
        .filter_map(|e| e.ok())
        .collect();
    assert_eq!(batches.len(), 1);
    let idx = batches[0].path().join("quarantine.json");
    assert!(idx.exists(), "quarantine index missing");
    let idx: Value = serde_json::from_str(&std::fs::read_to_string(idx).unwrap()).unwrap();
    let members = idx["members"].as_array().unwrap();
    assert!(members.iter().any(|m| m["path"] == "extra.txt"), "{members:?}");
    assert!(batches[0].path().join("extra.txt").exists());
}

#[test]
fn apply_resume_after_crash() {
    let pair = conflict_pair("");
    let plan_path = pair._tmp.path().join("plan.json");
    // Answer 'y' for the first two ops then EOF → aborts mid-run.
    let (code, _o, _e) = spoor_stdin(
        pair._tmp.path(),
        &["apply", plan_path.to_str().unwrap()],
        "y\ny\n",
    );
    assert_eq!(code, 1, "aborted apply must exit 1");
    let js = journals(&pair.target);
    assert_eq!(js.len(), 1);
    // Fabricate the crash: keep only up through seq 2's outcome — the
    // "skipped: aborted" lines + END are what the crash would have lost.
    let keep: Vec<String> = {
        let text = std::fs::read_to_string(&js[0]).unwrap();
        let mut out = Vec::new();
        let mut done2_seen = false;
        for l in text.lines() {
            out.push(l.to_string());
            let v: Value = serde_json::from_str(l).unwrap();
            if v["seq"] == 2 && (v["state"] == "done" || v["state"] == "skipped") {
                done2_seen = true;
                break;
            }
        }
        assert!(done2_seen, "expected seq-2 outcome in journal");
        out
    };
    std::fs::write(&js[0], keep.join("\n") + "\n").unwrap();

    let (code, out, err) = spoor(
        pair._tmp.path(),
        &["apply", plan_path.to_str().unwrap(), "--yes"],
    );
    assert_eq!(code, 0, "resumed apply: {out} {err}");
    assert!(err.contains("resuming"), "{err}");
    let lines = journal_lines(&js[0]);
    assert_eq!(lines.last().unwrap()["state"], "ok");
    let (code, report) = compare_json(pair._tmp.path(), &pair.target, &pair.desired_arch);
    assert_eq!(code, 1);
    for d in diffs(&report) {
        let p = d["path"].as_str().unwrap_or("");
        assert!(p.contains(".conflict-"), "unaccounted diff: {d}");
    }
}

#[test]
fn apply_skips_drifted_op_with_warning() {
    let tmp = TempDir::new().unwrap();
    let target = tmp.path().join("target");
    let (_d, arch) = stamped_desired(|d| {
        write(&d.join("moved.txt"), b"move me\n");
    });
    write(&target.join("old.txt"), b"move me\n");
    norm_mtimes(&target, 1_600_000_000);
    let plan_path = tmp.path().join("plan.json");
    let (c, _o, e) = plan_to(tmp.path(), &target, &arch, &plan_path);
    assert_eq!(c, 1, "{e}");
    // Drift: edit the file the MOVE op depends on, post-plan.
    write(&target.join("old.txt"), b"drifted!\n");
    let (code, out, err) = spoor(
        tmp.path(),
        &["apply", "plan.json", "--yes"],
    );
    assert_eq!(code, 0, "drift should warn+skip, not fail: {out} {err}");
    assert!(err.contains("warning"), "{err}");
    // The drifted file was never touched.
    assert_eq!(
        std::fs::read(target.join("old.txt")).unwrap(),
        b"drifted!\n"
    );
}

#[test]
fn apply_refuses_blocked_without_flag() {
    let tmp = TempDir::new().unwrap();
    let target = tmp.path().join("target");
    let d = TempDir::new().unwrap();
    write(&d.path().join("missing.txt"), b"m\n");
    let (code, _o, e) = spoor(d.path(), &["init", "."]);
    assert_eq!(code, 0, "{e}");
    let mf = d.path().join("desired.manifest.json");
    let (code, _o, e) = spoor(d.path(), &["stamp", mf.to_str().unwrap(), "--manifest-only"]);
    assert_eq!(code, 0, "{e}");
    std::fs::create_dir_all(&target).unwrap();
    norm_mtimes(&target, 1_600_000_000);
    let plan_path = tmp.path().join("p.json");
    let (c, _o, e) = plan_to(tmp.path(), &target, &mf, &plan_path);
    assert_eq!(c, 1, "{e}");

    let (code, _o, e) = spoor(tmp.path(), &["apply", "p.json", "--yes"]);
    assert_eq!(code, 2, "blocked ops without --skip-blocked must refuse: {e}");
    let (code, _o, e) = spoor(
        tmp.path(),
        &["apply", "p.json", "--yes", "--skip-blocked"],
    );
    assert_eq!(code, 0, "--skip-blocked should proceed: {e}");
    assert!(!target.join("missing.txt").exists());
}

// ---------- M3: policies + interactive ----------

fn conflict_setup(policy: &str) -> Pair {
    conflict_pair(policy)
}

#[test]
fn policy_keep_both() {
    let pair = conflict_setup("keep-both");
    let (code, _o, e) = spoor(
        pair._tmp.path(),
        &["apply", "plan.json", "--yes"],
    );
    assert_eq!(code, 0, "{e}");
    assert_eq!(std::fs::read(pair.target.join("mod.txt")).unwrap(), b"desired version\n");
    let conf = std::fs::read_dir(&pair.target)
        .unwrap()
        .filter_map(|e| e.ok())
        .find(|e| e.file_name().to_string_lossy().starts_with("mod.txt.conflict-"))
        .expect("conflict file missing");
    // Naming: mod.txt.conflict-<8 hex>
    let name = conf.file_name().to_string_lossy().into_owned();
    let suffix = name.strip_prefix("mod.txt.conflict-").unwrap();
    assert_eq!(suffix.len(), 8);
    assert!(suffix.chars().all(|c| c.is_ascii_hexdigit()));
    assert_eq!(std::fs::read(conf.path()).unwrap(), b"local version\n");
}

#[test]
fn policy_quarantine() {
    let pair = conflict_setup("quarantine");
    let (code, _o, e) = spoor(
        pair._tmp.path(),
        &["apply", "plan.json", "--yes"],
    );
    assert_eq!(code, 0, "{e}");
    assert_eq!(std::fs::read(pair.target.join("mod.txt")).unwrap(), b"desired version\n");
    assert!(!std::fs::read_dir(&pair.target)
        .unwrap()
        .filter_map(|e| e.ok())
        .any(|e| e.file_name().to_string_lossy().starts_with("mod.txt.conflict-")));
    // Local edit is preserved in quarantine.
    let q = pair.target.join(".spoor/quarantine");
    let mut found = false;
    for b in std::fs::read_dir(&q).unwrap().filter_map(|e| e.ok()) {
        let p = b.path().join("mod.txt");
        if p.exists() && std::fs::read(&p).unwrap() == b"local version\n" {
            found = true;
        }
    }
    assert!(found, "local edit not found in quarantine");
}

#[test]
fn policy_ours() {
    let pair = conflict_setup("ours");
    let (code, _o, e) = spoor(
        pair._tmp.path(),
        &["apply", "plan.json", "--yes"],
    );
    assert_eq!(code, 0, "{e}");
    // Local content wins — no restore at the conflicted path.
    assert_eq!(std::fs::read(pair.target.join("mod.txt")).unwrap(), b"local version\n");
    // Non-conflict convergence still happened.
    assert_eq!(std::fs::read(pair.target.join("moved.txt")).unwrap(), b"move me\n");
    assert_eq!(std::fs::read(pair.target.join("sub/new.txt")).unwrap(), b"new file\n");
}

#[test]
fn policy_theirs_still_quarantines() {
    let pair = conflict_setup("theirs");
    let (code, _o, e) = spoor(
        pair._tmp.path(),
        &["apply", "plan.json", "--yes"],
    );
    assert_eq!(code, 0, "{e}");
    assert_eq!(std::fs::read(pair.target.join("mod.txt")).unwrap(), b"desired version\n");
    let q = pair.target.join(".spoor/quarantine");
    let mut found = false;
    for b in std::fs::read_dir(&q).unwrap().filter_map(|e| e.ok()) {
        if b.path().join("mod.txt").exists() {
            found = true;
        }
    }
    assert!(found, "theirs must quarantine the local edit, not destroy it");
}

#[test]
fn interactive_prompts() {
    let pair = conflict_pair("");
    // decline first, accept second, all-for-third
    let (code, _o, e) = spoor_stdin(
        pair._tmp.path(),
        &["apply", "plan.json"],
        "n\ny\na\n",
    );
    assert_eq!(code, 0, "{e}");
    let js = journals(&pair.target);
    let lines = journal_lines(&js[0]);
    let seq1 = lines.iter().find(|l| l["seq"] == 1 && l["state"] == "skipped").unwrap();
    assert_eq!(seq1["note"], "declined", "{lines:?}");
}

#[test]
fn interactive_quit_aborts_remaining() {
    let pair = conflict_pair("");
    let (code, _o, e) = spoor_stdin(
        pair._tmp.path(),
        &["apply", "plan.json"],
        "y\nq\n",
    );
    assert_eq!(code, 1, "{e}");
    let lines = journal_lines(&journals(&pair.target)[0]);
    assert_eq!(lines.last().unwrap()["state"], "aborted");
}

// ---------- M4: rollback ----------

#[test]
fn rollback_bit_for_bit() {
    let pair = conflict_pair("");
    let snap = pair._tmp.path().join("snap");
    cp_a(&pair.target, &snap);
    let (code, _o, e) = spoor(
        pair._tmp.path(),
        &["apply", "plan.json", "--yes"],
    );
    assert_eq!(code, 0, "{e}");
    let (code, out, err) = spoor_at(&pair.target, &["rollback", "latest"]);
    assert_eq!(code, 0, "rollback: {out} {err}");
    let (code, report) = compare_json(pair._tmp.path(), &pair.target, &snap);
    let ds = diffs(&report);
    assert!(ds.is_empty(), "post-rollback tree differs from snapshot: {ds:?}");
    assert_eq!(code, 0);
}

#[test]
fn rollback_refuses_on_divergence() {
    let pair = conflict_pair("");
    let (code, _o, e) = spoor(
        pair._tmp.path(),
        &["apply", "plan.json", "--yes"],
    );
    assert_eq!(code, 0, "{e}");
    // Diverge: edit a file the apply created/moved.
    write(&pair.target.join("moved.txt"), b"post-apply edit\n");
    let (code, _o, err) = spoor_at(&pair.target, &["rollback", "latest"]);
    assert_ne!(code, 0, "divergent rollback must refuse");
    assert!(err.contains("diverged"), "{err}");
    // File untouched.
    assert_eq!(
        std::fs::read(pair.target.join("moved.txt")).unwrap(),
        b"post-apply edit\n"
    );
}

#[test]
fn rollback_force_quarantines_divergent() {
    let pair = conflict_pair("");
    let (code, _o, e) = spoor(
        pair._tmp.path(),
        &["apply", "plan.json", "--yes"],
    );
    assert_eq!(code, 0, "{e}");
    write(&pair.target.join("moved.txt"), b"post-apply edit\n");
    let (code, out, err) = spoor_at(&pair.target, &["rollback", "latest", "--force"]);
    assert_eq!(code, 0, "force rollback: {out} {err}");
    // Divergent edit preserved in quarantine; original content restored at
    // its pre-apply path (old.txt).
    let q = pair.target.join(".spoor/quarantine");
    let mut found = false;
    for b in std::fs::read_dir(&q).unwrap().filter_map(|e| e.ok()) {
        let p = b.path().join("moved.txt");
        if p.exists() && std::fs::read(&p).unwrap() == b"post-apply edit\n" {
            found = true;
        }
    }
    assert!(found, "divergent file must be quarantined, not lost");
    // moved.txt is gone (quarantined); the pre-apply `old.txt` content was
    // destroyed by the post-apply edit itself — the inverse move is skipped
    // rather than fabricating content.
    assert!(!pair.target.join("moved.txt").exists());
    assert!(!pair.target.join("old.txt").exists());
}

// ---------- adversarial fixture: no crash, no silent deletion ----------

#[test]
fn adversarial_zero_loss() {
    let tmp = TempDir::new().unwrap();
    let target = tmp.path().join("target");
    // Desired side is mostly different so almost everything conflicts/quarantines.
    let (_d, arch) = stamped_desired(|d| {
        write(&d.join("keep.txt"), b"keep\n");
        write(&d.join("newdir/new.txt"), b"fresh\n");
    });
    // zero-byte, uniform-content x3, dangling symlink, unicode/whitespace,
    // unreadable dir (chmod 000), hardlink pair.
    write(&target.join("zero.bin"), b"");
    write(&target.join("same1.txt"), b"same\n");
    write(&target.join("same2.txt"), b"same\n");
    write(&target.join("d/same3.txt"), b"same\n");
    std::os::unix::fs::symlink("missing/target", target.join("dangling")).unwrap();
    write(&target.join("uni 日 本.txt"), b"uni\n");
    write(&target.join("with space/inner file.txt"), b"sp\n");
    write(&target.join("locked/x.txt"), b"locked\n");
    std::fs::hard_link(target.join("same1.txt"), target.join("same1-hard.txt")).unwrap();
    write(&target.join("keep.txt"), b"keep\n");
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(
        target.join("locked"),
        std::fs::Permissions::from_mode(0o000),
    )
    .unwrap();
    norm_mtimes(&target, 1_600_000_000);
    let before = content_bag(&target);

    let plan_path = tmp.path().join("plan.json");
    let (c, _o, e) = plan_to(tmp.path(), &target, &arch, &plan_path);
    assert!(c == 0 || c == 1, "plan crashed: {e}");
    let (code, out, err) = spoor(tmp.path(), &["apply", "plan.json", "--yes"]);
    // May fail on the unreadable dir — but must not crash or lose content.
    assert!(code == 0 || code == 1, "apply crashed: {out} {err}");
    let after = content_bag(&target);
    assert_no_content_loss(&before, &after);
    // The locked dir itself survived — in place or in quarantine.
    let locked_ok = target.join("locked").exists()
        || std::fs::read_dir(target.join(".spoor/quarantine"))
            .map(|rd| {
                rd.filter_map(|e| e.ok())
                    .any(|b| b.path().join("locked").exists())
            })
            .unwrap_or(false);
    assert!(locked_ok, "locked dir vanished entirely");
    if target.join("locked").exists() {
        std::fs::set_permissions(
            target.join("locked"),
            std::fs::Permissions::from_mode(0o755),
        )
        .unwrap();
    }
    // If it was quarantined, restore read perms there too for cleanup.
    if let Ok(rd) = std::fs::read_dir(target.join(".spoor/quarantine")) {
        for b in rd.filter_map(|e| e.ok()) {
            let _ = std::fs::set_permissions(
                b.path().join("locked"),
                std::fs::Permissions::from_mode(0o755),
            );
        }
    }
}

// ---------- M5: seeded property test (acceptance gate) ----------

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
    fn pick<'a, T>(&mut self, v: &'a [T]) -> &'a T {
        &v[self.below(v.len() as u64) as usize]
    }
}

fn rand_bytes(rng: &mut Rng, n: usize) -> Vec<u8> {
    (0..n).map(|_| (rng.next() % 251) as u8).collect()
}

fn gen_tree(rng: &mut Rng, dir: &Path) {
    let dirs = ["", "a", "b", "a/sub"];
    let n_files = 10 + rng.below(15) as usize;
    let mut files: Vec<PathBuf> = Vec::new();
    let mut contents: Vec<Vec<u8>> = Vec::new();
    for i in 0..n_files {
        let parent = rng.pick(&dirs);
        let name = if i % 9 == 4 {
            format!("uni 日本 {i}.txt")
        } else if i % 9 == 7 {
            format!("sp ace {i}.txt")
        } else {
            format!("f{i}.dat")
        };
        let rel = if parent.is_empty() {
            PathBuf::from(&name)
        } else {
            PathBuf::from(parent).join(&name)
        };
        // ~15% duplicate content → ambiguity candidates; ~5% zero-byte.
        let data = if !contents.is_empty() && rng.below(100) < 15 {
            rng.pick(&contents).clone()
        } else if rng.below(100) < 5 {
            Vec::new()
        } else {
            let n = (rng.below(400) + 1) as usize;
            rand_bytes(rng, n)
        };
        write(&dir.join(&rel), &data);
        files.push(rel);
        contents.push(data);
    }
    // A couple of symlinks (one possibly dangling) + a hardlink + empty dir.
    if files.len() >= 3 {
        let t = rng.pick(&files).clone();
        let _ = std::os::unix::fs::symlink(&t, dir.join("linkA"));
        let _ = std::os::unix::fs::symlink("nonexistent-xyz", dir.join("linkDangling"));
        let src = rng.pick(&files).clone();
        let _ = std::fs::hard_link(dir.join(&src), dir.join("hardln"));
    }
    let _ = std::fs::create_dir_all(dir.join("a/emptyd"));
}

/// Apply `k` random mutations; returns touched relative paths (for info).
fn mutate(rng: &mut Rng, dir: &Path, k: usize) {
    let entries = || -> Vec<PathBuf> {
        walk_all(dir)
            .into_iter()
            .filter(|p| {
                let md = std::fs::symlink_metadata(p).unwrap();
                md.is_file() && !md.file_type().is_symlink()
            })
            .map(|p| p.strip_prefix(dir).unwrap().to_path_buf())
            .collect()
    };
    for i in 0..k {
        let files = entries();
        if files.is_empty() {
            break;
        }
        match rng.below(8) {
            0 => {
                // move/rename
                let f = rng.pick(&files).clone();
                let to = PathBuf::from(format!("moved-{i}-{}", rng.below(1000)));
                let _ = std::fs::rename(dir.join(&f), dir.join(&to));
            }
            1 => {
                // edit content
                let f = rng.pick(&files);
                let n = (rng.below(300) + 1) as usize;
                write(&dir.join(f), &rand_bytes(rng, n));
            }
            2 => {
                // delete
                let f = rng.pick(&files);
                let _ = std::fs::remove_file(dir.join(f));
            }
            3 => {
                // duplicate
                let f = rng.pick(&files);
                let to = PathBuf::from(format!("dup-{i}-{}.dat", rng.below(1000)));
                if let Ok(c) = std::fs::read(dir.join(f)) {
                    write(&dir.join(&to), &c);
                }
            }
            4 => {
                // new file
                let n = (rng.below(300) + 1) as usize;
                let name = format!("new-{i}-{}.dat", rng.below(1000));
                write(&dir.join(name), &rand_bytes(rng, n));
            }
            5 => {
                // chmod
                let f = rng.pick(&files);
                use std::os::unix::fs::PermissionsExt;
                let mode = 0o600 + (rng.below(2) as u32) * 0o77;
                let _ = std::fs::set_permissions(
                    dir.join(f),
                    std::fs::Permissions::from_mode(mode),
                );
            }
            6 => {
                // new dir (possibly empty)
                let _ = std::fs::create_dir_all(dir.join(format!("nd{i}")));
            }
            _ => {
                // symlink to a random file
                let f = rng.pick(&files).clone();
                let _ = std::os::unix::fs::symlink(&f, dir.join(format!("sl{i}")));
            }
        }
    }
}

/// One seed of the acceptance property:
///   T0 → (drift mutations) = target; T0 → (desired mutations) = T1 stamped;
///   plan/apply target→T1; assert convergence; assert no content loss;
///   rollback; assert bit-for-bit vs pre-apply snapshot.
fn property_seed(seed: u64) -> Result<(), String> {
    let mut rng = Rng(seed.wrapping_mul(0x9E3779B97F4A7C15) | 1);
    let tmp = TempDir::new().unwrap();
    let t0 = tmp.path().join("t0");
    std::fs::create_dir_all(&t0).unwrap();
    gen_tree(&mut rng, &t0);

    // Desired side: copy T0, apply its own mutations, stamp.
    let desired = tmp.path().join("desired");
    cp_a(&t0, &desired);
    let k = 2 + rng.below(5) as usize;
    mutate(&mut rng, &desired, k);
    norm_mtimes(&desired, 1_600_000_000);
    let (code, _o, e) = spoor(&desired, &["init", "."]);
    assert_eq!(code, 0, "init: {e}");
    let arch = desired.join("t1.spoor.tar.zst");
    let (code, _o, e) = spoor(&desired, &["stamp", arch.to_str().unwrap()]);
    assert_eq!(code, 0, "stamp: {e}");

    // Target side: copy T0, apply different drift mutations.
    let target = tmp.path().join("target");
    cp_a(&t0, &target);
    let k = 2 + rng.below(6) as usize;
    mutate(&mut rng, &target, k);
    norm_mtimes(&target, 1_600_000_000);
    let pre_bag = content_bag(&target);
    let snap = tmp.path().join("snapshot");
    cp_a(&target, &snap);

    // plan → apply
    let plan_path = tmp.path().join("plan.json");
    let (c, _o, e) = plan_to(tmp.path(), &target, &arch, &plan_path);
    if !(c == 0 || c == 1) {
        return Err(format!("plan failed: {e}"));
    }
    let (code, out, err) = spoor(
        tmp.path(),
        &["apply", "plan.json", "--yes"],
    );
    if code != 0 {
        return Err(format!("apply exit {code}: {out} {err}"));
    }

    // Convergence: every remaining diff vs T1 is an accounted .conflict-*
    // survivor — either plainly gone, or ambiguous between desired paths
    // (the survivor's hash happens to equal desired content).
    let (_c, report) = compare_json(tmp.path(), &target, &arch);
    for d in diffs(&report) {
        let is_conflict = |s: &str| s.contains(".conflict-");
        let accounted = match d["bucket"].as_str().unwrap_or("") {
            "gone" => d["path"].as_str().is_some_and(is_conflict),
            "ambiguous" => d["candidates_from"].as_array().is_some_and(|c| {
                !c.is_empty() && c.iter().all(|p| p.as_str().is_some_and(is_conflict))
            }),
            _ => false,
        };
        if !accounted {
            let kept = tmp.keep();
            return Err(format!(
                "unaccounted diff after apply: {d} (fixture kept at {})",
                kept.display()
            ));
        }
    }

    // Zero content loss: every pre-apply content survived somewhere. RELINK
    // is the sanctioned op for a changed symlink target — the old target is
    // journaled, so count relink replacements as accounted (not lost).
    let plan = read_plan(&plan_path);
    let mut relink_lost: BTreeMap<Vec<u8>, usize> = BTreeMap::new();
    for o in ops(&plan) {
        if o["op"] == "RELINK"
            && let Some(b) = o["before"].as_str()
        {
            let mut k = b"link:".to_vec();
            k.extend(b.as_bytes());
            *relink_lost.entry(k).or_insert(0) += 1;
        }
    }
    let post_bag = content_bag(&target);
    for (k, n) in &pre_bag {
        let have = post_bag.get(k).copied().unwrap_or(0)
            + relink_lost.get(k).copied().unwrap_or(0);
        if have < *n {
            return Err(format!(
                "content lost: kind={} key={:?} had {n}, now {have}",
                if k.starts_with(b"link:") { "symlink" } else { "file" },
                String::from_utf8_lossy(k),
            ));
        }
    }

    // Rollback round-trip → identical to pre-apply snapshot.
    let (code, out, err) = spoor_at(&target, &["rollback", "latest"]);
    if code != 0 {
        return Err(format!("rollback exit {code}: {out} {err}"));
    }
    let (_c, report) = compare_json(tmp.path(), &target, &snap);
    let ds = diffs(&report);
    if !ds.is_empty() {
        return Err(format!("post-rollback diffs vs snapshot: {ds:?}"));
    }
    Ok(())
}

#[test]
fn property_reconcile_roundtrip_200_seeds() {
    let mut failures = Vec::new();
    for seed in 1..=200u64 {
        if let Err(e) = property_seed(seed) {
            failures.push(format!("seed {seed}: {e}"));
            if failures.len() >= 5 {
                break;
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}
