//! F4: Drive-style split exports — `stem-seq-001.zip` plus contiguous
//! siblings resolve as ONE logical archive (spec 011).

mod common;

use std::path::Path;

use common::*;

fn write_zip(path: &Path, members: &[(&str, &[u8])]) {
    use std::io::Write;
    let f = std::fs::File::create(path).unwrap();
    let mut zw = zip::ZipWriter::new(f);
    let opts = zip::write::SimpleFileOptions::default();
    for (name, content) in members {
        if name.ends_with('/') {
            zw.add_directory(*name, opts).unwrap();
        } else {
            zw.start_file(*name, opts).unwrap();
            zw.write_all(content).unwrap();
        }
    }
    zw.finish().unwrap();
}

/// Two-part group `exp-1-*.zip` + a live dir holding the union, plus a
/// second group `other-9-*.zip` with different members. `tag` keeps the
/// bytes unique per test — the ingest cache keys on archive content, and
/// identical fixtures across parallel tests share cache dirs.
fn build(tmp: &tempfile::TempDir, tag: &str) {
    let a = format!("alpha-{tag}\n");
    let b = format!("beta-{tag}\n");
    let d = format!("deep-{tag}\n");
    write_zip(
        &tmp.path().join("exp-1-001.zip"),
        &[("a.txt", a.as_bytes()), ("c/", b"")],
    );
    write_zip(
        &tmp.path().join("exp-1-002.zip"),
        &[("b.txt", b.as_bytes()), ("c/deep.txt", d.as_bytes())],
    );
    write_zip(
        &tmp.path().join("other-9-001.zip"),
        &[("x.txt", format!("ex-{tag}\n").as_bytes())],
    );
    write_zip(
        &tmp.path().join("other-9-002.zip"),
        &[("y.txt", format!("why-{tag}\n").as_bytes())],
    );
    let tree = tmp.path().join("tree");
    std::fs::create_dir_all(tree.join("c")).unwrap();
    std::fs::write(tree.join("a.txt"), &a).unwrap();
    std::fs::write(tree.join("b.txt"), &b).unwrap();
    std::fs::write(tree.join("c/deep.txt"), &d).unwrap();
}

#[test]
fn split_group_unifies_members() {
    let tmp = tempfile::tempdir().unwrap();
    build(&tmp, "uni");
    let (code, _o, e) = spoor(
        tmp.path(),
        &["compare", "exp-1-001.zip", "tree", "--content-only"],
    );
    assert_eq!(code, 0, "{e}");
    assert!(e.contains("resolved as 2-part group"), "{e}");
    assert!(e.contains("exp-1-001.zip"), "{e}");
    assert!(e.contains("exp-1-002.zip"), "{e}");
}

#[test]
fn split_group_diff_reports_union() {
    let tmp = tempfile::tempdir().unwrap();
    build(&tmp, "diff");
    let (code, o, e) = spoor(
        tmp.path(),
        &[
            "compare",
            "exp-1-001.zip",
            "other-9-001.zip",
            "--format",
            "json",
            "--content-only",
        ],
    );
    assert_eq!(code, 1, "{e}");
    let r: serde_json::Value = serde_json::from_str(&o).unwrap();
    let gone: Vec<_> = r["entries"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["bucket"] == "gone")
        .collect();
    let intro: Vec<_> = r["entries"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["bucket"] == "introduced")
        .collect();
    assert_eq!(gone.len(), 4, "{r}"); // a.txt, b.txt, c/, c/deep.txt
    assert_eq!(intro.len(), 2, "{r}"); // x.txt, y.txt
}

#[test]
fn overlap_is_hard_error_naming_member() {
    let tmp = tempfile::tempdir().unwrap();
    build(&tmp, "ovl");
    // Duplicate a.txt into part 2 — members must be disjoint.
    write_zip(
        &tmp.path().join("exp-1-002.zip"),
        &[("b.txt", b"b\n"), ("c/deep.txt", b"d\n"), ("a.txt", b"a\n")],
    );
    let (code, _o, e) = spoor(tmp.path(), &["compare", "exp-1-001.zip", "tree"]);
    assert_ne!(code, 0);
    assert!(e.contains("a.txt"), "duplicated member named: {e}");
    assert!(e.contains("both"), "both parts named: {e}");
}

#[test]
fn gap_is_hard_error_naming_missing_part() {
    let tmp = tempfile::tempdir().unwrap();
    build(&tmp, "gap");
    std::fs::rename(
        tmp.path().join("exp-1-002.zip"),
        tmp.path().join("exp-1-003.zip"),
    )
    .unwrap();
    let (code, _o, e) = spoor(tmp.path(), &["compare", "exp-1-001.zip", "tree"]);
    assert_eq!(code, 2, "{e}");
    assert!(e.contains("exp-1-002.zip"), "missing part named: {e}");
}

#[test]
fn no_multipart_treats_file_literally() {
    let tmp = tempfile::tempdir().unwrap();
    build(&tmp, "nomp");
    let (code, o, e) = spoor(
        tmp.path(),
        &[
            "compare",
            "exp-1-001.zip",
            "tree",
            "--format",
            "json",
            "--no-multipart",
            "--content-only",
        ],
    );
    assert_eq!(code, 1, "{e}");
    // No group notice, and part-2 members read as INTRODUCED.
    assert!(!e.contains("resolved as"), "{e}");
    let r: serde_json::Value = serde_json::from_str(&o).unwrap();
    let intro: Vec<_> = r["entries"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["bucket"] == "introduced")
        .collect();
    assert!(
        intro.iter().any(|e| e["path"] == "b.txt"),
        "part-2 member seen as introduced: {r}"
    );
}

#[test]
fn lone_001_is_a_plain_zip() {
    let tmp = tempfile::tempdir().unwrap();
    write_zip(&tmp.path().join("solo-7-001.zip"), &[("s.txt", b"solo\n")]);
    let (code, _o, e) = spoor(
        tmp.path(),
        &["compare", "solo-7-001.zip", "solo-7-001.zip"],
    );
    assert_eq!(code, 0, "{e}");
    assert!(!e.contains("resolved as"), "{e}");
}
