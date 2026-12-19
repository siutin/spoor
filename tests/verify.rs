//! M3 tests: verify against stamped archives and live trees.

mod common;

use common::*;

fn stamp(f: &Fixture, name: &str) -> std::path::PathBuf {
    let out = f.path(name);
    let (code, _o, err) = cairn(&f.root(), &["stamp", out.to_str().unwrap()]);
    assert_eq!(code, 0, "stamp failed: {err}");
    out
}

#[test]
fn roundtrip_scan_stamp_verify() {
    // P1 acceptance gate: fixture exercises symlinks, hardlinks, xattrs,
    // dangling links, empty dirs, unicode names.
    let f = Fixture::build();
    f.init_quiet();
    let snap = stamp(&f, "snap.tar.zst");
    let (code, out, err) = cairn(&f.root(), &["verify", snap.to_str().unwrap()]);
    assert_eq!(code, 0, "verify failed: {out} {err}");
    assert!(out.contains("0 mismatched"), "{out}");

    let snap = stamp(&f, "snap.zip");
    let (code, out, err) = cairn(
        &f.root(),
        &["verify", snap.to_str().unwrap()],
    );
    assert_eq!(code, 0, "zip verify failed: {out} {err}");
}

#[test]
fn verify_live_tree() {
    let f = Fixture::build();
    f.init_quiet();
    let (code, out, err) = cairn(&f.root(), &["verify", "."]);
    assert_eq!(code, 0, "{out} {err}");
    assert!(out.contains("ok"), "{out}");
    // tamper → verify fails with exit 1
    std::fs::write(f.path("big.bin"), b"tampered").unwrap();
    let (code, out, _e) = cairn(&f.root(), &["verify", "."]);
    assert_eq!(code, 1, "{out}");
    assert!(out.contains("HASH_MISMATCH") && out.contains("big.bin"), "{out}");
    // extra file → EXTRA
    std::fs::write(f.path("extra.txt"), "x").unwrap();
    let (code, out, _e) = cairn(&f.root(), &["verify", "."]);
    assert_eq!(code, 1, "{out}");
    assert!(out.contains("EXTRA") && out.contains("extra.txt"), "{out}");
    // delete → MISSING
    std::fs::remove_file(f.path("extra.txt")).unwrap();
    std::fs::remove_file(f.path("2023/taiwan/IMG_2041.jpg")).unwrap();
    let (code, out, _e) = cairn(&f.root(), &["verify", "."]);
    assert_eq!(code, 1, "{out}");
    assert!(out.contains("MISSING") && out.contains("IMG_2041"), "{out}");
}

#[test]
fn verify_archive_detects_member_tamper() {
    let f = Fixture::build();
    f.init_quiet();
    let snap = stamp(&f, "snap.tar.zst");
    // Unpack, flip a byte in big.bin, repack (metadata differences don't
    // matter — verify checks member content vs manifest only).
    let work = tempfile::tempdir().unwrap();
    let out = std::process::Command::new("zstd")
        .args(["-dc", snap.to_str().unwrap()])
        .output()
        .unwrap();
    tar::Archive::new(&out.stdout[..]).unpack(work.path()).unwrap();
    let big = work.path().join("big.bin");
    let mut bytes = std::fs::read(&big).unwrap();
    bytes[0] ^= 0xff;
    std::fs::write(&big, &bytes).unwrap();
    let repacked = work.path().join("repacked.tar");
    let st = std::process::Command::new("tar")
        .args(["-cf", repacked.to_str().unwrap(), "-C"])
        .arg(work.path())
        .args(["manifest.json", "2023", "big.bin", "copy-of-img.jpg",
               "dangling.jpg", "dir with spaces", "emptydir", "latest.jpg"])
        .output()
        .unwrap();
    assert!(st.status.success(), "{:?}", st);
    let (code, out, err) = cairn(&f.root(), &["verify", repacked.to_str().unwrap()]);
    assert_eq!(code, 1, "{out} {err}");
    assert!(out.contains("HASH_MISMATCH") && out.contains("big.bin"), "{out}");

    // a manifest-only source has no content to verify
    let mpath = f.path("only.manifest.json");
    let (code, _o, err) = cairn(
        &f.root(),
        &["stamp", mpath.to_str().unwrap(), "--manifest-only"],
    );
    assert_eq!(code, 0, "{err}");
    let (code, _o, err) = cairn(&f.root(), &["verify", mpath.to_str().unwrap()]);
    assert_eq!(code, 2, "manifest-only source → usage error: {err}");
    assert!(err.contains("manifest"), "{err}");
}

#[test]
fn verify_missing_and_extra_in_archive() {
    let f = Fixture::build();
    f.init_quiet();
    let snap = stamp(&f, "snap.tar.zst");
    // Build a new archive with a member removed and an extra member added,
    // by unpacking and repacking with system tar (metadata differs, but
    // verify only checks manifest entries vs member contents).
    let work = tempfile::tempdir().unwrap();
    let out = std::process::Command::new("zstd")
        .args(["-dc", snap.to_str().unwrap()])
        .output()
        .unwrap();
    tar::Archive::new(&out.stdout[..]).unpack(work.path()).unwrap();
    std::fs::remove_file(work.path().join("big.bin")).unwrap();
    std::fs::write(work.path().join("surprise.txt"), b"new").unwrap();
    let repacked = work.path().join("repacked.tar");
    let st = std::process::Command::new("tar")
        .args(["-cf", repacked.to_str().unwrap(), "-C"])
        .arg(work.path())
        .args(["manifest.json", "2023", "copy-of-img.jpg",
               "dangling.jpg", "dir with spaces", "emptydir", "latest.jpg",
               "surprise.txt"])
        .output()
        .unwrap();
    assert!(st.status.success(), "{:?}", st);
    let (code, out, err) = cairn(&f.root(), &["verify", repacked.to_str().unwrap()]);
    assert_eq!(code, 1, "{out} {err}");
    assert!(out.contains("MISSING") && out.contains("big.bin"), "{out}");
    assert!(out.contains("EXTRA") && out.contains("surprise.txt"), "{out}");
}
