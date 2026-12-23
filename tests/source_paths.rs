//! F1: relative source paths resolve against the invocation cwd — never
//! against the ledger root discovered by walking up (spec 011).

mod common;

use std::path::{Path, PathBuf};

use common::*;

/// Write a one-member zip (Stored) at `path`.
fn write_zip(path: &Path, member: &str, content: &[u8]) {
    let f = std::fs::File::create(path).unwrap();
    let mut zw = zip::ZipWriter::new(f);
    zw.start_file(member, zip::write::SimpleFileOptions::default())
        .unwrap();
    use std::io::Write;
    zw.write_all(content).unwrap();
    zw.finish().unwrap();
}

/// Layout for the regression shape: a ledgered `vault/` root, a `vault/sub`
/// cwd, and archives under `vault/data/` — relative sources that only exist
/// relative to the cwd, not the ledger root. `tag` keeps fixture content
/// unique per test (the ingest cache keys on archive bytes; identical
/// fixtures across parallel tests would collide).
fn setup(tag: &str) -> (tempfile::TempDir, PathBuf, PathBuf) {
    let tmp = tempfile::tempdir().unwrap();
    let vault = tmp.path().join("vault");
    std::fs::create_dir_all(vault.join("sub")).unwrap();
    std::fs::create_dir_all(vault.join("data")).unwrap();
    let (code, _o, e) = spoor(&vault, &["init", "."]);
    assert_eq!(code, 0, "init failed: {e}");
    write_zip(
        &vault.join("data/a.zip"),
        "a.txt",
        format!("alpha-{tag}\n").as_bytes(),
    );
    write_zip(
        &vault.join("data/b.zip"),
        "b.txt",
        format!("beta-{tag}\n").as_bytes(),
    );
    write_zip(
        &vault.join("sub/local.zip"),
        "l.txt",
        format!("local-{tag}\n").as_bytes(),
    );
    (tmp, vault.clone(), vault.join("sub"))
}

#[test]
fn relative_sources_resolve_against_cwd_not_ledger_root() {
    let (_tmp, _vault, sub) = setup("rel");
    // `../data/a.zip` exists relative to cwd (vault/sub) but resolves to a
    // non-existent path when joined to the ledger root — the F1 bug.
    for src in [
        "../data/a.zip",
        "..//data/../data/a.zip",
        "./local.zip",
        "local.zip",
    ] {
        let (code, _o, e) = spoor(&sub, &["compare", src, src]);
        assert_eq!(code, 0, "self-compare {src} failed: {e}");
    }
}

#[test]
fn mixed_absolute_and_relative() {
    let (_tmp, vault, sub) = setup("mix");
    let abs = vault.join("data/b.zip");
    let (code, o, e) = spoor(
        &sub,
        &["compare", "../data/a.zip", abs.to_str().unwrap()],
    );
    assert_eq!(code, 1, "{e}\n{o}");
    let (code, o, e) = spoor(
        &sub,
        &[
            "compare",
            "../data/a.zip",
            abs.to_str().unwrap(),
            "--format",
            "json",
        ],
    );
    assert_eq!(code, 1, "{e}\n{o}");
    let r: serde_json::Value = serde_json::from_str(&o).unwrap();
    assert_eq!(r["summary"]["introduced"], 1, "{r}");
    assert_eq!(r["summary"]["gone"], 1, "{r}");
}

#[test]
fn tilde_expands_to_home() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    write_zip(&home.join("z.zip"), "z.txt", b"zed-tilde\n");
    let cwd = tmp.path().join("cwd");
    std::fs::create_dir_all(&cwd).unwrap();
    let (code, _o, e) = spoor_with_env(
        &cwd,
        &["compare", "~/z.zip", "~/z.zip"],
        &[("HOME", home.to_str().unwrap())],
    );
    assert_eq!(code, 0, "~ expansion failed: {e}");
}

#[test]
fn relative_outside_ledgered_tree_still_works() {
    // No .spoor anywhere — the historical fallback path must keep working.
    let tmp = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(tmp.path().join("a")).unwrap();
    std::fs::create_dir_all(tmp.path().join("b")).unwrap();
    std::fs::write(tmp.path().join("a/x.txt"), b"1").unwrap();
    std::fs::write(tmp.path().join("b/x.txt"), b"1").unwrap();
    stamp(&tmp.path().join("a"));
    stamp(&tmp.path().join("b"));
    let (code, _o, e) = spoor(tmp.path(), &["compare", "a", "b"]);
    assert_eq!(code, 0, "{e}");
}

fn stamp(dir: &Path) {
    for p in std::fs::read_dir(dir).unwrap() {
        let p = p.unwrap().path();
        if p.is_dir() {
            stamp(&p);
        }
        let st = std::process::Command::new("touch")
            .args(["-d", "@1600000000"])
            .arg(&p)
            .output()
            .unwrap();
        assert!(st.status.success());
    }
}

#[test]
fn genuinely_missing_source_still_errors() {
    let (_tmp, _vault, sub) = setup("missing");
    let (code, _o, e) = spoor(&sub, &["compare", "../data/nope.zip", "."]);
    assert_eq!(code, 2, "{e}");
    assert!(e.contains("source not found"), "{e}");
}
