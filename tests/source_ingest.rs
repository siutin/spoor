//! M1 tests: every source form adapts into the same TreeState; foreign
//! archives ingest via the content cache with a synthetic manifest.

mod common;

use common::*;

/// A small fixture WITHOUT xattrs — archive round-trips cannot carry them.
/// Modes are set to canonical 644/755 so umask (e.g. 0002 vs 0022) cannot
/// produce spurious mode diffs against foreign archives' stored modes.
fn build_plain(root: &std::path::Path) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::create_dir_all(root.join("d/sub")).unwrap();
    std::fs::write(root.join("d/sub/a.txt"), b"alpha\n").unwrap();
    std::fs::write(root.join("b.bin"), vec![7u8; 3000]).unwrap();
    std::fs::create_dir(root.join("empty")).unwrap();
    for (p, mode) in [
        ("d/sub/a.txt", 0o644),
        ("b.bin", 0o644),
        ("d/sub", 0o755),
        ("d", 0o755),
        ("empty", 0o755),
    ] {
        std::fs::set_permissions(root.join(p), std::fs::Permissions::from_mode(mode)).unwrap();
    }
}

/// Flatten every mtime to a whole even second so archive mtime granularity
/// (zip: 2 s) round-trips exactly.
fn even_mtimes(root: &std::path::Path) {
    let st = std::process::Command::new("touch")
        .args(["-d", "@1600000000"])
        .arg(root.join("d"))
        .arg(root.join("d/sub"))
        .arg(root.join("d/sub/a.txt"))
        .arg(root.join("b.bin"))
        .arg(root.join("empty"))
        .output()
        .unwrap();
    assert!(st.status.success());
}

/// Compare JSON report for two sources (asserts exit 0 — identical).
fn compare_ok(root: &std::path::Path, a: &str, b: &str) -> serde_json::Value {
    let (code, out, err) = spoor(
        root,
        &["compare", a, b, "--format", "json"],
    );
    assert_eq!(code, 0, "compare {a} {b}: {out} {err}");
    serde_json::from_str(&out).unwrap()
}

#[test]
fn dir_archive_manifest_roundtrip_same_state() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("tree");
    build_plain(&dir);
    let (code, _o, err) = spoor(&dir, &["init", "."]);
    assert_eq!(code, 0, "{err}");

    // stamp a tar.zst and a manifest-only file
    let arch = tmp.path().join("snap.spoor.tar.zst");
    let mani = tmp.path().join("snap.manifest.json");
    let (code, _o, err) = spoor(&dir, &["stamp", arch.to_str().unwrap()]);
    assert_eq!(code, 0, "{err}");
    let (code, _o, err) = spoor(
        &dir,
        &["manifest", "-o", mani.to_str().unwrap()],
    );
    assert_eq!(code, 0, "{err}");

    // dir vs archive: all entries unchanged (manifest is authoritative —
    // tar member mtime normalization does not leak in).
    let r = compare_ok(tmp.path(), dir.to_str().unwrap(), arch.to_str().unwrap());
    assert_eq!(r["summary"]["unchanged"].as_u64().unwrap(), 5, "{r}");
    // dir vs bare manifest file: same.
    let r = compare_ok(tmp.path(), dir.to_str().unwrap(), mani.to_str().unwrap());
    assert_eq!(r["summary"]["unchanged"].as_u64().unwrap(), 5, "{r}");
    // ledger: explicit source.
    let r = compare_ok(
        tmp.path(),
        &format!("ledger:{}", dir.display()),
        arch.to_str().unwrap(),
    );
    assert_eq!(r["summary"]["unchanged"].as_u64().unwrap(), 5, "{r}");
}

#[test]
fn foreign_zip_ingests_as_synthetic() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("tree");
    build_plain(&dir);
    even_mtimes(&dir);
    // Foreign zip — no manifest.json — built with the zip crate directly.
    let zpath = tmp.path().join("foreign.zip");
    {
        let f = std::fs::File::create(&zpath).unwrap();
        let mut zw = zip::ZipWriter::new(f);
        // Match the fixture's @1600000000 mtimes so the round-tripped meta is
        // identical. Zip stores 2 s-granularity LOCAL times, so derive the
        // naive wall-clock from the host timezone rather than hardcoding UTC.
        let dt = {
            use chrono::{Datelike, TimeZone, Timelike};
            let local = chrono::Local
                .timestamp_opt(1_600_000_000, 0)
                .single()
                .unwrap()
                .naive_local();
            zip::DateTime::from_date_and_time(
                local.year() as u16,
                local.month() as u8,
                local.day() as u8,
                local.hour() as u8,
                local.minute() as u8,
                local.second() as u8,
            )
            .unwrap()
        };
        let opts = zip::write::SimpleFileOptions::default().last_modified_time(dt);
        for (name, content) in [
            ("d/", &b""[..]),
            ("d/sub/", &b""[..]),
            ("d/sub/a.txt", &b"alpha\n"[..]),
            ("b.bin", &vec![7u8; 3000][..]),
            ("empty/", &b""[..]),
        ] {
            if name.ends_with('/') {
                zw.add_directory(name, opts).unwrap();
            } else {
                zw.start_file(name, opts).unwrap();
                use std::io::Write;
                zw.write_all(content).unwrap();
            }
        }
        zw.finish().unwrap();
    }
    let cache = tmp.path().join("cache");
    // Point the ingest cache at our temp dir.
    let run = |extra: &[&str]| {
        let mut args = vec!["compare", zpath.to_str().unwrap(), dir.to_str().unwrap()];
        args.extend_from_slice(extra);
        let out = std::process::Command::new(env!("CARGO_BIN_EXE_spoor"))
            .args(&args)
            .env("XDG_CACHE_HOME", &cache)
            .output()
            .unwrap();
        (
            out.status.code().unwrap_or(-1),
            String::from_utf8_lossy(&out.stdout).into_owned(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    };
    let (code, out, err) = run(&["--format", "json"]);
    assert_eq!(code, 0, "{err}\n{out}");
    assert!(err.contains("synthetic"), "{err}");
    // Cached manifest exists, marked synthetic with the archive name.
    let key_dir = std::fs::read_dir(cache.join("spoor/ingest"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let mtext = std::fs::read_to_string(key_dir.join("manifest.json")).unwrap();
    let m: serde_json::Value = serde_json::from_str(&mtext).unwrap();
    assert_eq!(m["synthetic"], true);
    assert_eq!(m["source_archive"], "foreign.zip");
    assert!(key_dir.join("complete").exists());

    // Second run: manifest.json mtime unchanged → cache hit, no re-extract.
    let mtime1 = std::fs::metadata(key_dir.join("manifest.json"))
        .unwrap()
        .modified()
        .unwrap();
    // Remove extracted content to prove the second run needs only the cache.
    std::fs::remove_dir_all(key_dir.join("content")).unwrap();
    let (code, _o, err) = run(&["--format", "json"]);
    assert_eq!(code, 0, "{err}");
    let mtime2 = std::fs::metadata(key_dir.join("manifest.json"))
        .unwrap()
        .modified()
        .unwrap();
    assert_eq!(mtime1, mtime2, "manifest must not be rewritten on cache hit");
    assert!(!key_dir.join("content").exists(), "no re-extraction on hit");
}

#[test]
fn foreign_targz_ingests() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("tree");
    build_plain(&dir);
    even_mtimes(&dir);
    let tpath = tmp.path().join("foreign.tar.gz");
    let st = std::process::Command::new("tar")
        .args(["-czf", tpath.to_str().unwrap(), "-C"])
        .arg(&dir)
        .args(["b.bin", "d", "empty"])
        .output()
        .unwrap();
    assert!(st.status.success());
    let (code, _o, err) = {
        let out = std::process::Command::new(env!("CARGO_BIN_EXE_spoor"))
            .args([
                "compare",
                tpath.to_str().unwrap(),
                dir.to_str().unwrap(),
                "--format",
                "json",
            ])
            .env("XDG_CACHE_HOME", tmp.path().join("cache"))
            .output()
            .unwrap();
        (
            out.status.code().unwrap_or(-1),
            String::from_utf8_lossy(&out.stdout).into_owned(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    };
    assert_eq!(code, 0, "{err}");
}

#[test]
fn verify_on_foreign_archive_reports_synthetic() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("tree");
    build_plain(&dir);
    let tpath = tmp.path().join("foreign.tar");
    let st = std::process::Command::new("tar")
        .args(["-cf", tpath.to_str().unwrap(), "-C"])
        .arg(&dir)
        .arg(".")
        .output()
        .unwrap();
    assert!(st.status.success());
    let (code, out, _e) = spoor(tmp.path(), &["verify", tpath.to_str().unwrap()]);
    assert_eq!(code, 0, "{out}");
    assert!(out.contains("synthetic"), "{out}");
}

// ---------- F2: corrupt-member diagnostics ----------

/// Build a zip with one Stored member, then flip a payload byte on disk —
/// the central-directory CRC no longer matches the data.
fn make_corrupt_zip(zpath: &std::path::Path, member: &str, payload: &[u8]) {
    {
        let f = std::fs::File::create(zpath).unwrap();
        let mut zw = zip::ZipWriter::new(f);
        let opts = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Stored);
        zw.start_file(member, opts).unwrap();
        use std::io::Write;
        zw.write_all(payload).unwrap();
        zw.finish().unwrap();
    }
    let mut bytes = std::fs::read(zpath).unwrap();
    let pos = bytes
        .windows(payload.len())
        .position(|w| w == payload)
        .expect("member payload present in archive bytes");
    bytes[pos + 4] ^= 0xFF;
    std::fs::write(zpath, &bytes).unwrap();
}

#[test]
fn corrupt_zip_member_names_member_crc_and_hint() {
    let tmp = tempfile::tempdir().unwrap();
    let zpath = tmp.path().join("bad.zip");
    let payload = b"CORRUPT-ME-0123456789abcdef-payload-f2";
    make_corrupt_zip(&zpath, "dir/victim.txt", payload);
    let other = tmp.path().join("other");
    std::fs::create_dir_all(&other).unwrap();
    let (code, _o, e) = spoor(tmp.path(), &["compare", "bad.zip", "other"]);
    assert_eq!(code, 3, "expected fail-hard I/O error: {e}");
    assert!(e.contains("dir/victim.txt"), "member path: {e}");
    assert!(e.contains("crc32"), "expected CRC: {e}");
    assert!(e.contains("cloud-synced"), "hint: {e}");
    assert!(e.contains("mid-rewrite"), "hint: {e}");
}
