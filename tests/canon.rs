//! Spec 016: canonical zip hashing — a zip's `cz1:` identity comes from its
//! members' decompressed contents, not its packed bytes.

mod common;

use std::io::Write as _;
use std::path::Path;

use common::*;

/// Run a sqlite3 statement against the ledger (simulating pre-tag rows).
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

/// Write a zip with the given (name, content) members and one compression
/// method for all of them.
fn write_zip(path: &Path, members: &[(&str, &[u8])], method: zip::CompressionMethod) {
    let f = std::fs::File::create(path).unwrap();
    let mut zw = zip::ZipWriter::new(f);
    let opts = zip::write::SimpleFileOptions::default().compression_method(method);
    for (name, content) in members {
        zw.start_file(*name, opts).unwrap();
        zw.write_all(content).unwrap();
    }
    zw.finish().unwrap();
}

/// `cairn manifest` for the ledger's current tree, parsed.
fn manifest_entries(root: &Path) -> serde_json::Value {
    let (code, out, err) = cairn(root, &["manifest"]);
    assert_eq!(code, 0, "manifest failed: {err}");
    serde_json::from_str(&out).unwrap()
}

fn entry_hash(root: &Path, rel: &str) -> String {
    manifest_entries(root)["entries"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["path"] == rel)
        .unwrap_or_else(|| panic!("no manifest entry for {rel}"))["hash"]
        .as_str()
        .unwrap()
        .to_string()
}

/// ~60 KiB of compressible-but-not-degenerate content (keeps the bomb
/// guard's 100:1 declared-ratio trip far away).
fn blob() -> Vec<u8> {
    (0..60_000u32).map(|i| (i * 7 % 251) as u8).collect()
}

/// A repacked zip — different member order and compression — must keep the
/// same `cz1:` identity (spec 016: bytes differ, contents don't).
#[test]
fn repacked_zip_keeps_canonical_identity() {
    let f = Fixture::build();
    f.init_quiet();
    let b = blob();
    write_zip(
        &f.path("a.zip"),
        &[("one.txt", b"hello world"), ("sub/two.bin", &b)],
        zip::CompressionMethod::Stored,
    );
    write_zip(
        &f.path("b.zip"),
        &[("sub/two.bin", &b), ("one.txt", b"hello world")],
        zip::CompressionMethod::Deflated,
    );
    assert_ne!(
        std::fs::read(f.path("a.zip")).unwrap(),
        std::fs::read(f.path("b.zip")).unwrap(),
        "test premise: packed bytes must differ"
    );
    let (code, _o, err) = f.scan();
    assert_eq!(code, 0, "scan failed: {err}");

    let ha = entry_hash(&f.root(), "a.zip");
    assert!(ha.starts_with("cz1:"), "expected canonical tag, got {ha}");
    assert_eq!(ha, entry_hash(&f.root(), "b.zip"));
    // A cz1: value never equals the b3: of the same packed bytes.
    let raw = blake3::hash(&std::fs::read(f.path("a.zip")).unwrap())
        .to_hex()
        .to_string();
    assert_ne!(ha, format!("b3:{raw}"));

    // Rewrite a.zip in place with yet another packing — same contents.
    // The next scan must see UNCHANGED, not a fabricated MODIFY.
    write_zip(
        &f.path("a.zip"),
        &[("sub/two.bin", &b), ("one.txt", b"hello world")],
        zip::CompressionMethod::Deflated,
    );
    let (code, _o, err) = f.scan();
    assert_eq!(code, 0, "scan failed: {err}");
    assert!(
        events_of_kind(&f.root(), "modify").is_empty(),
        "repacked zip must not fabricate a MODIFY"
    );
}

/// A member edit changes the canonical hash but keeps chunk similarity
/// high enough for moved_modified detection (spec 016 acceptance 2).
#[test]
fn edited_member_still_move_detectable() {
    let tmp = tempfile::tempdir().unwrap();
    let a = tmp.path().join("a");
    let b = tmp.path().join("b");
    std::fs::create_dir_all(&a).unwrap();
    std::fs::create_dir_all(&b).unwrap();
    let mut blob = blob();
    write_zip(
        &a.join("old.zip"),
        &[("one.txt", b"hello"), ("two.bin", &blob)],
        zip::CompressionMethod::Stored,
    );
    for (i, byte) in blob.iter_mut().enumerate().take(300) {
        *byte = (i % 251) as u8;
    }
    write_zip(
        &b.join("new.zip"),
        &[("one.txt", b"hello"), ("two.bin", &blob)],
        zip::CompressionMethod::Deflated,
    );
    let (_code, out, err) = cairn(tmp.path(), &["compare", "a", "b", "--format", "json"]);
    assert!(!out.is_empty(), "{err}");
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    let mv = v["entries"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["bucket"] == "moved_modified")
        .expect("expected a moved_modified pairing");
    assert_eq!(mv["from"], "old.zip");
    assert_eq!(mv["to"], "new.zip");
    assert!(mv["similarity"].as_f64().unwrap() > 0.5, "{mv}");
}

/// End-to-end: `compare` sees content identity — the repacked zip is
/// UNCHANGED, not MODIFIED.
#[test]
fn compare_repacked_zip_is_unchanged() {
    let tmp = tempfile::tempdir().unwrap();
    let a = tmp.path().join("a");
    let b = tmp.path().join("b");
    std::fs::create_dir_all(&a).unwrap();
    std::fs::create_dir_all(&b).unwrap();
    let blob = blob();
    write_zip(
        &a.join("pack.zip"),
        &[("one.txt", b"hello"), ("two.bin", &blob)],
        zip::CompressionMethod::Stored,
    );
    write_zip(
        &b.join("pack.zip"),
        &[("two.bin", &blob), ("one.txt", b"hello")],
        zip::CompressionMethod::Deflated,
    );
    // Same content identity — pin the mtime too so only the hash is tested.
    let mt = filetime::FileTime::from_unix_time(1_600_000_000, 0);
    filetime::set_file_times(a.join("pack.zip"), mt, mt).unwrap();
    filetime::set_file_times(b.join("pack.zip"), mt, mt).unwrap();
    let (_code, out, err) = cairn(tmp.path(), &["compare", "a", "b", "--format", "json"]);
    assert!(!out.is_empty(), "{err}");
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    let pack = v["entries"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["path"] == "pack.zip")
        .expect("pack.zip in compare output");
    assert_eq!(pack["bucket"], "unchanged", "{pack}");
}

/// Depth 1 only: a member that is itself a zip contributes its stored
/// bytes — and the outer archive still canonicalizes.
#[test]
fn nested_zip_stays_canonical_at_depth_one() {
    let f = Fixture::build();
    f.init_quiet();
    let inner = f.path("inner-src.zip");
    write_zip(&inner, &[("n.txt", b"nested")], zip::CompressionMethod::Stored);
    let inner_bytes = std::fs::read(&inner).unwrap();
    std::fs::remove_file(&inner).unwrap();

    write_zip(
        &f.path("outer-a.zip"),
        &[("inner.zip", &inner_bytes), ("x.txt", b"x")],
        zip::CompressionMethod::Stored,
    );
    // Re-pack: the same inner zip as bytes, deflate everything else.
    write_zip(
        &f.path("outer-b.zip"),
        &[("x.txt", b"x"), ("inner.zip", &inner_bytes)],
        zip::CompressionMethod::Deflated,
    );
    let (code, _o, err) = f.scan();
    assert_eq!(code, 0, "scan failed: {err}");
    let ha = entry_hash(&f.root(), "outer-a.zip");
    assert!(ha.starts_with("cz1:"), "{ha}");
    assert_eq!(ha, entry_hash(&f.root(), "outer-b.zip"));
}

/// An empty zip — a valid central directory with no members — never gets
/// wrapped; it hashes as raw bytes.
#[test]
fn empty_zip_is_raw() {
    let f = Fixture::build();
    f.init_quiet();
    write_zip(&f.path("empty.zip"), &[], zip::CompressionMethod::Stored);
    let (code, _o, err) = f.scan();
    assert_eq!(code, 0, "scan failed: {err}");
    let h = entry_hash(&f.root(), "empty.zip");
    let raw = blake3::hash(&std::fs::read(f.path("empty.zip")).unwrap())
        .to_hex()
        .to_string();
    assert_eq!(h, format!("b3:{raw}"));
}

/// Zip magic without a real archive behind it → raw fallback, not an error.
#[test]
fn zip_magic_non_zip_is_raw() {
    let f = Fixture::build();
    f.init_quiet();
    let mut bytes = b"PK\x03\x04".to_vec();
    bytes.extend_from_slice(b"not really a zip at all");
    std::fs::write(f.path("fake.zip"), &bytes).unwrap();
    let (code, _o, err) = f.scan();
    assert_eq!(code, 0, "scan failed: {err}");
    let h = entry_hash(&f.root(), "fake.zip");
    assert_eq!(h, format!("b3:{}", blake3::hash(&bytes).to_hex()));
}

/// A parseable archive whose member content is corrupt — checksum fails
/// mid-member — falls back to raw bytes (spec 016 acceptance 5).
#[test]
fn corrupt_member_falls_back_to_raw() {
    let f = Fixture::build();
    f.init_quiet();
    write_zip(
        &f.path("bad.zip"),
        &[("one.txt", b"hello world"), ("two.bin", &blob())],
        zip::CompressionMethod::Stored,
    );
    let mut bytes = std::fs::read(f.path("bad.zip")).unwrap();
    // Find the second member's local header and flip a byte inside its
    // stored data (header layout: sig 4, fields to 30, name, extra, data).
    let second = bytes
        .windows(4)
        .enumerate()
        .filter(|(_, w)| *w == b"PK\x03\x04")
        .map(|(i, _)| i)
        .nth(1)
        .expect("two local headers");
    let name_len = u16::from_le_bytes([bytes[second + 26], bytes[second + 27]]) as usize;
    let extra_len = u16::from_le_bytes([bytes[second + 28], bytes[second + 29]]) as usize;
    let data_at = second + 30 + name_len + extra_len;
    bytes[data_at + 100] ^= 0xff;
    std::fs::write(f.path("bad.zip"), &bytes).unwrap();
    let (code, _o, err) = f.scan();
    assert_eq!(code, 0, "scan failed: {err}");
    let h = entry_hash(&f.root(), "bad.zip");
    assert!(h.starts_with("b3:"), "corrupt member must fall back, got {h}");
}

/// An encrypted member can't be canonicalized → raw fallback (spec 016).
#[test]
fn encrypted_zip_falls_back_to_raw() {
    let f = Fixture::build();
    f.init_quiet();
    let file = std::fs::File::create(f.path("secret.zip")).unwrap();
    let mut zw = zip::ZipWriter::new(file);
    let opts = zip::write::SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Deflated)
        .with_aes_encryption(zip::AesMode::Aes256, "hunter2");
    zw.start_file("s.txt", opts).unwrap();
    zw.write_all(b"classified").unwrap();
    zw.finish().unwrap();
    let (code, _o, err) = f.scan();
    assert_eq!(code, 0, "scan failed: {err}");
    let h = entry_hash(&f.root(), "secret.zip");
    assert!(h.starts_with("b3:"), "encrypted must fall back, got {h}");
}

/// Bomb-guard trip → raw: a tiny file claiming a huge member declares a
/// decompressed:compressed ratio far past 100:1.
#[test]
fn zip_bomb_guard_falls_back_to_raw() {
    let f = Fixture::build();
    f.init_quiet();
    // 4 MiB of zeros deflate ~1500:1 — declared size >> 100 * file size.
    let zeros = vec![0u8; 4 * 1024 * 1024];
    write_zip(
        &f.path("dense.zip"),
        &[("zeros.bin", &zeros)],
        zip::CompressionMethod::Deflated,
    );
    let packed = std::fs::read(f.path("dense.zip")).unwrap();
    assert!(
        packed.len() as u64 * 100 < zeros.len() as u64,
        "test premise: ratio must exceed the guard"
    );
    let (code, _o, err) = f.scan();
    assert_eq!(code, 0, "scan failed: {err}");
    let h = entry_hash(&f.root(), "dense.zip");
    let raw = blake3::hash(&packed).to_hex().to_string();
    assert_eq!(h, format!("b3:{raw}"));
}

/// `canonical_max_size = 0` disables canonical hashing — zips hash raw.
#[test]
fn canonical_max_size_zero_disables() {
    let f = Fixture::build();
    f.init_quiet();
    write_zip(
        &f.path("p.zip"),
        &[("one.txt", b"hello")],
        zip::CompressionMethod::Stored,
    );
    std::fs::write(
        f.path(".cairn/config.toml"),
        "canonical_max_size = 0\n",
    )
    .unwrap();
    let (code, _o, err) = f.scan();
    assert_eq!(code, 0, "scan failed: {err}");
    let h = entry_hash(&f.root(), "p.zip");
    let raw = blake3::hash(&std::fs::read(f.path("p.zip")).unwrap())
        .to_hex()
        .to_string();
    assert_eq!(h, format!("b3:{raw}"));
}

/// Upgrade wave: a pre-tag `b3` row for the same zip flips to `cz1` with
/// exactly one MODIFY, then stays stable (spec 016 compat story).
#[test]
fn upgrade_wave_is_one_scan_only() {
    let f = Fixture::build();
    f.init_quiet();
    write_zip(
        &f.path("p.zip"),
        &[("one.txt", b"hello"), ("two.bin", &blob())],
        zip::CompressionMethod::Stored,
    );
    let (code, _o, err) = f.scan();
    assert_eq!(code, 0, "scan failed: {err}");
    // Simulate the pre-upgrade ledger: raw-hex hash for the zip entry.
    let raw = blake3::hash(&std::fs::read(f.path("p.zip")).unwrap())
        .to_hex()
        .to_string();
    sql(&f.root(), &format!("UPDATE entries SET hash='{raw}' WHERE path='p.zip'"));
    // First post-upgrade scan: the tag flip surfaces as one MODIFY.
    let (code, _o, err) = f.scan();
    assert_eq!(code, 0, "scan failed: {err}");
    let mods = events_of_kind(&f.root(), "modify");
    assert_eq!(mods.len(), 1, "expected exactly one upgrade MODIFY: {mods:?}");
    assert_eq!(mods[0]["path"], "p.zip");
    // Next scan: the cz1: identity is stable — no further events.
    let (code, _o, err) = f.scan();
    assert_eq!(code, 0, "scan failed: {err}");
    assert_eq!(events_of_kind(&f.root(), "modify").len(), 1);
}

/// Stamped archives keep verifying: the zip member inside a tar gets its
/// canonical digest via the member-stream path.
#[test]
fn stamped_archive_with_zip_verifies() {
    let f = Fixture::build();
    f.init_quiet();
    write_zip(
        &f.path("inner.zip"),
        &[("one.txt", b"hello"), ("two.bin", &blob())],
        zip::CompressionMethod::Deflated,
    );
    let (code, _o, err) = f.scan();
    assert_eq!(code, 0, "scan failed: {err}");

    let snap = f.path("snap.tar.zst");
    let (code, _o, err) = cairn(&f.root(), &["stamp", snap.to_str().unwrap()]);
    assert_eq!(code, 0, "stamp failed: {err}");
    let (code, out, err) = cairn(&f.root(), &["verify", snap.to_str().unwrap()]);
    assert_eq!(code, 0, "verify failed: {out} {err}");

    let snapz = f.path("snap.zip");
    let (code, _o, err) = cairn(&f.root(), &["stamp", snapz.to_str().unwrap(), "--format", "zip"]);
    assert_eq!(code, 0, "stamp zip failed: {err}");
    let (code, out, err) = cairn(&f.root(), &["verify", snapz.to_str().unwrap()]);
    assert_eq!(code, 0, "verify zip failed: {out} {err}");
}
