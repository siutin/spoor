//! M2–M4 tests: bucket golden coverage, determinism, CDC insertion
//! resistance, dir aggregation, report formats, exit codes, self-compare.

mod common;

use common::*;
use std::path::{Path, PathBuf};

// ---------- helpers ----------

/// Deterministic pseudo-random content (no rand dep).
fn blob(seed: u64, len: usize) -> Vec<u8> {
    let mut v = Vec::with_capacity(len);
    let mut x = seed.wrapping_mul(0x9E3779B97F4A7C15) | 1;
    while v.len() < len {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        v.extend_from_slice(&x.to_le_bytes());
    }
    v.truncate(len);
    v
}

fn write(p: &Path, data: &[u8]) {
    if let Some(parent) = p.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(p, data).unwrap();
}

/// Flatten every mtime under `dir` to a fixed epoch — compare reports mtime
/// diffs faithfully, so fixtures must control them for deterministic output.
fn stamp_mtimes(dir: &Path) {
    for p in walk_files(dir) {
        let st = std::process::Command::new("touch")
            .args(["-d", "@1600000000"])
            .arg(&p)
            .output()
            .unwrap();
        assert!(st.status.success());
    }
}

/// compare two dirs by relative name from `cwd`; returns (code, out, err).
fn cmp(cwd: &Path, a: &str, b: &str, extra: &[&str]) -> (i32, String, String) {
    let mut args = vec!["compare", a, b];
    args.extend_from_slice(extra);
    spoor(cwd, &args)
}

fn cmp_json(cwd: &Path, a: &str, b: &str) -> (i32, serde_json::Value) {
    let (code, out, err) = cmp(cwd, a, b, &["--format", "json"]);
    assert!(code == 0 || code == 1, "compare failed: {err}");
    (code, serde_json::from_str(&out).unwrap())
}

fn entries<'v>(r: &'v serde_json::Value, bucket: &str) -> Vec<&'v serde_json::Value> {
    r["entries"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["bucket"] == bucket)
        .collect()
}

/// Strip the volatile generated_at timestamp so reports diff byte-for-byte.
fn normalize(json_out: &str) -> String {
    let v: serde_json::Value = serde_json::from_str(json_out).unwrap();
    let ts = v["generated_at"].as_str().unwrap();
    json_out.replace(&format!("\"generated_at\": \"{ts}\""), "\"generated_at\": \"<ts>\"")
}

fn golden_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/compare/golden")
}

/// Compare `actual` against a checked-in golden file; `CAIRN_UPDATE_GOLDEN=1`
/// regenerates.
fn assert_golden(name: &str, actual: &str) {
    let path = golden_dir().join(name);
    if std::env::var_os("CAIRN_UPDATE_GOLDEN").is_some() {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, actual).unwrap();
        return;
    }
    let expected = std::fs::read_to_string(&path)
        .unwrap_or_else(|_| panic!("missing golden {path:?}; rerun with CAIRN_UPDATE_GOLDEN=1"));
    assert_eq!(actual, expected, "golden mismatch for {name}");
}

/// A fixture pair exercising every bucket. Layout is identical on both
/// sides except where noted.
fn build_all_buckets(root: &Path) {
    let a = root.join("a");
    let b = root.join("b");

    // UNCHANGED
    write(&a.join("same.txt"), b"same\n");
    write(&b.join("same.txt"), b"same\n");
    // MODIFIED (content)
    write(&a.join("edit.txt"), b"old\n");
    write(&b.join("edit.txt"), b"new\n");
    // MODIFIED meta_only (mode differs; content identical)
    write(&a.join("meta.txt"), b"meta\n");
    write(&b.join("meta.txt"), b"meta\n");
    // MOVED — same-dir rename (path distance 1)
    write(&a.join("mv/old.txt"), b"moveme\n");
    write(&b.join("mv/new.txt"), b"moveme\n");
    // GONE vs INTRODUCED — tiny files, different content → no fuzzy pair
    write(&a.join("gone.txt"), b"gone\n");
    write(&b.join("new.txt"), b"intro\n");
    // AMBIGUOUS — one baseline copy, two equidistant target copies
    write(&a.join("dup.txt"), b"dupdata\n");
    write(&b.join("dup-a.txt"), b"dupdata\n");
    write(&b.join("dup-b.txt"), b"dupdata\n");
    // MOVED_MODIFIED — renamed + insertion at file start
    let orig = blob(42, 50_000);
    let mut edited = blob(7, 300);
    edited.extend_from_slice(&orig);
    write(&a.join("mm/old.bin"), &orig);
    write(&b.join("mm/new.bin"), &edited);
    // dir MOVED aggregate — 5 files move coherently photos → archive
    for i in 0..5 {
        write(&a.join(format!("photos/f{i}.dat")), &blob(100 + i, 400));
        write(&b.join(format!("archive/f{i}.dat")), &blob(100 + i, 400));
    }
    // empty dir gone / introduced
    std::fs::create_dir_all(a.join("edir")).unwrap();
    std::fs::create_dir_all(b.join("ndir")).unwrap();
    // canonical modes so umask can't inject meta diffs
    use std::os::unix::fs::PermissionsExt;
    for dir in [&a, &b] {
        for e in walk_files(dir) {
            let md = std::fs::metadata(&e).unwrap();
            let want = if md.is_dir() { 0o755 } else { 0o644 };
            std::fs::set_permissions(&e, std::fs::Permissions::from_mode(want)).unwrap();
        }
    }
    // and in b, meta.txt specifically differs
    std::fs::set_permissions(b.join("meta.txt"), std::fs::Permissions::from_mode(0o600)).unwrap();
    stamp_mtimes(&a);
    stamp_mtimes(&b);
}

fn walk_files(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for e in std::fs::read_dir(dir).unwrap() {
        let p = e.unwrap().path();
        if p.is_dir() {
            out.push(p.clone());
            out.extend(walk_files(&p));
        } else {
            out.push(p);
        }
    }
    out.sort();
    out
}

// ---------- M2: buckets, ambiguity, determinism ----------

#[test]
fn identical_trees_exit_0() {
    let tmp = tempfile::tempdir().unwrap();
    let a = tmp.path().join("a");
    write(&a.join("x.txt"), b"x\n");
    write(&a.join("sub/y.txt"), b"y\n");
    std::fs::create_dir_all(a.join("empty")).unwrap();
    let b = tmp.path().join("b");
    write(&b.join("x.txt"), b"x\n");
    write(&b.join("sub/y.txt"), b"y\n");
    std::fs::create_dir_all(b.join("empty")).unwrap();
    stamp_mtimes(&a);
    stamp_mtimes(&b);
    let (code, r) = cmp_json(tmp.path(), "a", "b");
    assert_eq!(code, 0, "{r}");
    assert_eq!(r["summary"]["unchanged"].as_u64().unwrap(), 4, "{r}");
    for e in r["entries"].as_array().unwrap() {
        assert_eq!(e["bucket"], "unchanged", "{e}");
    }
}

#[test]
fn all_buckets_fixture_counts() {
    let tmp = tempfile::tempdir().unwrap();
    build_all_buckets(tmp.path());
    let (code, r) = cmp_json(tmp.path(), "a", "b");
    assert_eq!(code, 1, "{r}");
    let s = &r["summary"];
    // unchanged: same.txt + mv/ + mm/ + photos dir? no — photos moves.
    // dirs mv, mm are unchanged by path; same.txt unchanged.
    assert!(s["unchanged"].as_u64().unwrap() >= 3, "{s}");
    assert_eq!(s["modified"].as_u64().unwrap(), 2, "{s}"); // edit.txt + meta.txt
    assert_eq!(s["gone"].as_u64().unwrap(), 2, "{s}"); // gone.txt + edir
    assert_eq!(s["introduced"].as_u64().unwrap(), 2, "{s}"); // new.txt + ndir
    assert_eq!(s["ambiguous"].as_u64().unwrap(), 1, "{s}");
    assert_eq!(s["moved_modified"].as_u64().unwrap(), 1, "{s}");
    // mv rename stays individual; photos collapse is one dir record.
    let mv = entries(&r, "moved");
    assert!(mv.iter().any(|e| e["dir_aggregate"] == true), "{mv:?}");
    assert!(mv.iter().any(|e| e["from"] == "mv/old.txt"), "{mv:?}");
}

#[test]
fn duplicate_content_tie_is_ambiguous() {
    let tmp = tempfile::tempdir().unwrap();
    write(&tmp.path().join("a/dup.txt"), b"dup\n");
    write(&tmp.path().join("b/d1.txt"), b"dup\n");
    write(&tmp.path().join("b/d2.txt"), b"dup\n");
    let (code, r) = cmp_json(tmp.path(), "a", "b");
    assert_eq!(code, 1, "{r}");
    let amb = entries(&r, "ambiguous");
    assert_eq!(amb.len(), 1, "{r}");
    assert_eq!(amb[0]["candidates_from"], serde_json::json!(["dup.txt"]));
    assert_eq!(
        amb[0]["candidates_to"],
        serde_json::json!(["d1.txt", "d2.txt"])
    );
    // nothing may be guessed as MOVED
    assert_eq!(r["summary"]["moved"], 0, "{r}");
}

#[test]
fn same_dir_rename_beats_cross_tree_move() {
    let tmp = tempfile::tempdir().unwrap();
    write(&tmp.path().join("a/dir/x.txt"), b"content\n");
    // two candidates: same-dir rename (dist 1) and far-away path (dist ≥3)
    write(&tmp.path().join("b/dir/y.txt"), b"content\n");
    write(&tmp.path().join("b/other/deep/z.txt"), b"content\n");
    let (code, r) = cmp_json(tmp.path(), "a", "b");
    assert_eq!(code, 1, "{r}");
    // The distance-1 candidate wins deterministically; the loser is INTRODUCED.
    let mv = entries(&r, "moved");
    assert_eq!(mv.len(), 1, "{r}");
    assert_eq!(mv[0]["from"], "dir/x.txt");
    assert_eq!(mv[0]["to"], "dir/y.txt");
    // parent dirs of the loser are INTRODUCED too; the file is the real check
    let intro = entries(&r, "introduced");
    assert!(
        intro
            .iter()
            .any(|e| e["path"] == "other/deep/z.txt" && e["type"] == "file"),
        "{r}"
    );
}

#[test]
fn report_is_deterministic() {
    let tmp = tempfile::tempdir().unwrap();
    build_all_buckets(tmp.path());
    let (_c1, out1, _e1) = cmp(tmp.path(), "a", "b", &["--format", "json"]);
    let (_c2, out2, _e2) = cmp(tmp.path(), "a", "b", &["--format", "json"]);
    assert_eq!(normalize(&out1), normalize(&out2), "non-deterministic report");
    // table and markdown carry no timestamp at all
    let (_c, t1, _) = cmp(tmp.path(), "a", "b", &[]);
    let (_c, t2, _) = cmp(tmp.path(), "a", "b", &[]);
    assert_eq!(t1, t2);
    let (_c, m1, _) = cmp(tmp.path(), "a", "b", &["--format", "markdown"]);
    let (_c, m2, _) = cmp(tmp.path(), "a", "b", &["--format", "markdown"]);
    assert_eq!(m1, m2);
}

// ---------- M3: similarity + aggregation ----------

#[test]
fn insertion_at_start_still_fuzzy_matches() {
    // CDC's defining property: a leading insertion shifts offsets but not
    // content-defined chunk boundaries, so similarity stays high.
    let tmp = tempfile::tempdir().unwrap();
    let orig = blob(42, 50_000);
    let mut edited = blob(7, 313); // odd-size prefix, not chunk-aligned
    edited.extend_from_slice(&orig);
    write(&tmp.path().join("a/orig.bin"), &orig);
    write(&tmp.path().join("b/renamed.bin"), &edited);
    let (code, r) = cmp_json(tmp.path(), "a", "b");
    assert_eq!(code, 1, "{r}");
    let mm = entries(&r, "moved_modified");
    assert_eq!(mm.len(), 1, "{r}");
    assert_eq!(mm[0]["from"], "orig.bin");
    assert_eq!(mm[0]["to"], "renamed.bin");
    let score = mm[0]["similarity"].as_f64().unwrap();
    assert!(score >= 0.5, "score {score}");
    assert!(mm[0]["hash_from"].is_string() && mm[0]["hash_to"].is_string());
}

#[test]
fn below_threshold_edit_is_gone_plus_introduced() {
    let tmp = tempfile::tempdir().unwrap();
    write(&tmp.path().join("a/f.bin"), &blob(1, 50_000));
    // totally different content at a new path → similarity ~0
    write(&tmp.path().join("b/f2.bin"), &blob(999, 50_000));
    let (code, r) = cmp_json(tmp.path(), "a", "b");
    assert_eq!(code, 1, "{r}");
    assert_eq!(r["summary"]["moved_modified"], 0, "{r}");
    let gone = entries(&r, "gone");
    let intro = entries(&r, "introduced");
    assert_eq!(gone[0]["path"], "f.bin");
    assert_eq!(intro[0]["path"], "f2.bin");
}

#[test]
fn similarity_threshold_flag_is_respected() {
    let tmp = tempfile::tempdir().unwrap();
    let orig = blob(42, 50_000);
    let mut edited = blob(7, 313);
    edited.extend_from_slice(&orig); // insertion-at-start, score ~0.98
    write(&tmp.path().join("a/f.bin"), &orig);
    write(&tmp.path().join("b/f.bin2"), &edited);
    // default threshold matches; 0.9999 rejects (scores are always < 1
    // when hashes differ)
    let (_c, r) = cmp_json(tmp.path(), "a", "b");
    assert_eq!(entries(&r, "moved_modified").len(), 1, "{r}");
    let (_c, r) = {
        let (code, out, err) = cmp(
            tmp.path(),
            "a",
            "b",
            &["--format", "json", "--similarity-threshold", "0.9999"],
        );
        assert!(code == 1, "{err}");
        (code, serde_json::from_str::<serde_json::Value>(&out).unwrap())
    };
    assert_eq!(entries(&r, "moved_modified").len(), 0, "{r}");
}

#[test]
fn tier_boundary_collapse_is_documented() {
    // Spec 004: an edit pushing a file across the 1 MiB tier boundary
    // re-chunks at different granularity and similarity collapses — the
    // pair is reported GONE + INTRODUCED (accepted behavior).
    let tmp = tempfile::tempdir().unwrap();
    let a_len = 1_048_000; // just under 1 MiB (tier S)
    let content = blob(5, a_len);
    let mut big = content.clone();
    big.extend_from_slice(&blob(6, 65_536)); // pushes over 1 MiB (tier L)
    write(&tmp.path().join("a/f.bin"), &content);
    write(&tmp.path().join("b/f2.bin"), &big);
    let (_c, r) = cmp_json(tmp.path(), "a", "b");
    assert_eq!(r["summary"]["moved_modified"], 0, "{r}");
    assert_eq!(entries(&r, "gone")[0]["path"], "f.bin");
    assert_eq!(entries(&r, "introduced")[0]["path"], "f2.bin");
}

#[test]
fn dir_move_collapses_with_straggler() {
    let tmp = tempfile::tempdir().unwrap();
    // photos/ has 10 files (incl. a subdir); 9 move coherently to archive/,
    // 1 straggler lands elsewhere.
    for i in 0..8 {
        write(&tmp.path().join(format!("a/photos/f{i}.dat")), &blob(i, 300));
        write(&tmp.path().join(format!("b/archive/f{i}.dat")), &blob(i, 300));
    }
    write(&tmp.path().join("a/photos/sub/s1.dat"), &blob(50, 300));
    write(&tmp.path().join("b/archive/sub/s1.dat"), &blob(50, 300));
    write(&tmp.path().join("a/photos/stray.dat"), &blob(60, 300));
    write(&tmp.path().join("b/elsewhere/stray.dat"), &blob(60, 300));
    let (code, r) = cmp_json(tmp.path(), "a", "b");
    assert_eq!(code, 1, "{r}");
    let aggs: Vec<_> = entries(&r, "moved")
        .into_iter()
        .filter(|e| e["dir_aggregate"] == true)
        .collect();
    assert_eq!(aggs.len(), 1, "{r}");
    assert_eq!(aggs[0]["from"], "photos");
    assert_eq!(aggs[0]["to"], "archive");
    assert_eq!(aggs[0]["files"], 9, "{r}");
    // straggler stays an individual record
    let mv = entries(&r, "moved");
    let stray: Vec<_> = mv
        .iter()
        .filter(|e| e["from"] == "photos/stray.dat")
        .collect();
    assert_eq!(stray.len(), 1, "{r}");
    assert_eq!(stray[0]["to"], "elsewhere/stray.dat");
    assert!(stray[0].get("dir_aggregate").is_none(), "{r}");
}

#[test]
fn empty_dir_only_diffs() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(tmp.path().join("a/old_empty")).unwrap();
    write(&tmp.path().join("a/x.txt"), b"x\n");
    std::fs::create_dir_all(tmp.path().join("b/new_empty")).unwrap();
    write(&tmp.path().join("b/x.txt"), b"x\n");
    let (code, r) = cmp_json(tmp.path(), "a", "b");
    assert_eq!(code, 1, "{r}");
    let gone = entries(&r, "gone");
    assert_eq!(gone.len(), 1);
    assert_eq!(gone[0]["path"], "old_empty");
    assert_eq!(gone[0]["type"], "dir");
    let intro = entries(&r, "introduced");
    assert_eq!(intro.len(), 1);
    assert_eq!(intro[0]["path"], "new_empty");
}

// ---------- M4: report formats, schema, exit codes ----------

#[test]
fn golden_table_report() {
    let tmp = tempfile::tempdir().unwrap();
    build_all_buckets(tmp.path());
    let (_c, out, _e) = cmp(tmp.path(), "a", "b", &[]);
    assert_golden("all-buckets.table", &out);
}

#[test]
fn golden_json_report() {
    let tmp = tempfile::tempdir().unwrap();
    build_all_buckets(tmp.path());
    let (_c, out, _e) = cmp(tmp.path(), "a", "b", &["--format", "json"]);
    assert_golden("all-buckets.json", &normalize(&out));
}

#[test]
fn golden_markdown_report() {
    let tmp = tempfile::tempdir().unwrap();
    build_all_buckets(tmp.path());
    let (_c, out, _e) = cmp(tmp.path(), "a", "b", &["--format", "markdown"]);
    assert_golden("all-buckets.md", &out);
}

#[test]
fn json_schema_snapshot() {
    let tmp = tempfile::tempdir().unwrap();
    build_all_buckets(tmp.path());
    let (_c, r) = cmp_json(tmp.path(), "a", "b");
    // top-level keys, exactly per spec 004
    let mut keys: Vec<_> = r.as_object().unwrap().keys().cloned().collect();
    keys.sort();
    assert_eq!(
        keys,
        ["baseline", "entries", "generated_at", "summary", "target"]
    );
    let mut skeys: Vec<_> = r["summary"].as_object().unwrap().keys().cloned().collect();
    skeys.sort();
    assert_eq!(
        skeys,
        [
            "ambiguous",
            "gone",
            "introduced",
            "meta_differences",
            "modified",
            "moved",
            "moved_modified",
            "unchanged"
        ]
    );
    const VOCAB: &[&str] = &[
        "unchanged",
        "modified",
        "moved",
        "moved_modified",
        "gone",
        "introduced",
        "ambiguous",
    ];
    for e in r["entries"].as_array().unwrap() {
        let b = e["bucket"].as_str().unwrap();
        assert!(VOCAB.contains(&b), "unknown bucket {b}");
        assert!(e["type"].is_string(), "{e}");
        match b {
            "moved" | "moved_modified" => {
                assert!(e["from"].is_string() && e["to"].is_string(), "{e}");
            }
            "ambiguous" => {
                assert!(e["candidates_from"].is_array(), "{e}");
                assert!(e["candidates_to"].is_array(), "{e}");
            }
            _ => assert!(e["path"].is_string(), "{e}"),
        }
        if b == "moved_modified" {
            assert!(e["similarity"].is_f64(), "{e}");
            assert!(e["hash_from"].is_string() && e["hash_to"].is_string(), "{e}");
        }
    }
}

#[test]
fn exit_codes() {
    let tmp = tempfile::tempdir().unwrap();
    write(&tmp.path().join("a/x"), b"1");
    write(&tmp.path().join("b/x"), b"1");
    stamp_mtimes(&tmp.path().join("a"));
    stamp_mtimes(&tmp.path().join("b"));
    let (code, _o, _e) = cmp(tmp.path(), "a", "b", &[]);
    assert_eq!(code, 0);
    write(&tmp.path().join("b/y"), b"2");
    let (code, _o, _e) = cmp(tmp.path(), "a", "b", &[]);
    assert_eq!(code, 1);
    // same-file self compare → 0
    let (code, _o, _e) = cmp(tmp.path(), "a", "a", &[]);
    assert_eq!(code, 0);
}

#[test]
fn meta_only_modification_flagged() {
    let tmp = tempfile::tempdir().unwrap();
    use std::os::unix::fs::PermissionsExt;
    write(&tmp.path().join("a/f.txt"), b"same\n");
    write(&tmp.path().join("b/f.txt"), b"same\n");
    std::fs::set_permissions(
        tmp.path().join("a/f.txt"),
        std::fs::Permissions::from_mode(0o644),
    )
    .unwrap();
    std::fs::set_permissions(
        tmp.path().join("b/f.txt"),
        std::fs::Permissions::from_mode(0o600),
    )
    .unwrap();
    let (code, r) = cmp_json(tmp.path(), "a", "b");
    assert_eq!(code, 1, "{r}");
    let m = entries(&r, "modified");
    assert_eq!(m.len(), 1, "{r}");
    assert_eq!(m[0]["meta_only"], true);
    assert!(
        m[0]["meta_fields"]
            .as_array()
            .unwrap()
            .iter()
            .any(|f| f == "mode"),
        "{r}"
    );
}

// ---------- acceptance: 1000-file self-compare ----------

#[test]
fn self_compare_1000_files_all_unchanged() {
    let tmp = tempfile::tempdir().unwrap();
    let tree = tmp.path().join("tree");
    for i in 0..1200u32 {
        write(
            &tree.join(format!("d{:02}/f{:04}.dat", i % 24, i)),
            &blob(i as u64, 128 + (i as usize % 3000)),
        );
    }
    let t0 = std::time::Instant::now();
    let (code, r) = cmp_json(tmp.path(), "tree", "tree");
    let elapsed = t0.elapsed();
    assert_eq!(code, 0, "{r}");
    let s = &r["summary"];
    assert_eq!(s["unchanged"].as_u64().unwrap(), 1200 + 24, "{s}");
    assert_eq!(s["modified"], 0);
    assert_eq!(s["moved"], 0);
    assert_eq!(s["gone"], 0);
    assert_eq!(s["introduced"], 0);
    eprintln!("1200-file self-compare took {elapsed:?}");
}

// ---------- F3: --content-only ----------

/// a/b differ on: mtime only, mode only, real content. Flat layout so no
/// dir entries add noise.
fn build_meta_noise(root: &Path) {
    let (a, b) = (root.join("a"), root.join("b"));
    write(&a.join("mtime.txt"), b"same\n");
    write(&b.join("mtime.txt"), b"same\n");
    write(&a.join("mode.txt"), b"same\n");
    write(&b.join("mode.txt"), b"same\n");
    write(&a.join("content.txt"), b"old\n");
    write(&b.join("content.txt"), b"new\n");
    use std::os::unix::fs::PermissionsExt;
    for d in [&a, &b] {
        for p in walk_files(d) {
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o644)).unwrap();
        }
    }
    stamp_mtimes(&a);
    stamp_mtimes(&b);
    std::fs::set_permissions(
        b.join("mode.txt"),
        std::fs::Permissions::from_mode(0o600),
    )
    .unwrap();
    let st = std::process::Command::new("touch")
        .args(["-d", "@1500000000"])
        .arg(b.join("mtime.txt"))
        .output()
        .unwrap();
    assert!(st.status.success());
}

#[test]
fn content_only_reclassifies_meta_only_entries() {
    let tmp = tempfile::tempdir().unwrap();
    build_meta_noise(tmp.path());

    // Default: mtime + mode + content all report MODIFIED.
    let (code, r) = cmp_json(tmp.path(), "a", "b");
    assert_eq!(code, 1, "{r}");
    assert_eq!(r["summary"]["modified"], 3, "{r}");
    assert_eq!(r["summary"]["meta_differences"], 2, "{r}");

    // --content-only: only the content diff reports; meta diffs are
    // UNCHANGED but counted and still carry their field detail.
    let (code, out, err) = cmp(
        tmp.path(),
        "a",
        "b",
        &["--format", "json", "--content-only"],
    );
    assert_eq!(code, 1, "{err}");
    let r: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(r["summary"]["modified"], 1, "{r}");
    assert_eq!(r["summary"]["meta_differences"], 2, "{r}");
    let m = entries(&r, "modified");
    assert_eq!(m.len(), 1, "{r}");
    assert_eq!(m[0]["path"], "content.txt", "{r}");
    let u = entries(&r, "unchanged");
    for (p, f) in [("mtime.txt", "mtime"), ("mode.txt", "mode")] {
        let e = u.iter().find(|e| e["path"] == p).unwrap_or_else(|| {
            panic!("{p} not reclassified to unchanged: {r}")
        });
        assert_eq!(e["meta_only"], true, "{e}");
        assert!(
            e["meta_fields"].as_array().unwrap().iter().any(|x| x == f),
            "{e}"
        );
    }
}

#[test]
fn content_only_identical_when_only_meta_differs() {
    let tmp = tempfile::tempdir().unwrap();
    let (a, b) = (tmp.path().join("a"), tmp.path().join("b"));
    write(&a.join("f.txt"), b"same\n");
    write(&b.join("f.txt"), b"same\n");
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(a.join("f.txt"), std::fs::Permissions::from_mode(0o644)).unwrap();
    std::fs::set_permissions(b.join("f.txt"), std::fs::Permissions::from_mode(0o600)).unwrap();
    stamp_mtimes(&a);
    stamp_mtimes(&b);
    // Meta-only diff exits 1 by default...
    let (code, _r) = cmp_json(tmp.path(), "a", "b");
    assert_eq!(code, 1);
    // ...but exits 0 under --content-only, with the table noting the mode.
    let (code, out, err) = cmp(tmp.path(), "a", "b", &["--content-only"]);
    assert_eq!(code, 0, "{err}");
    assert!(out.contains("content-only"), "{out}");
}
