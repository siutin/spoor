//! M2 tests: manifest determinism + stamp.

mod common;

use common::*;

fn manifest(root: &std::path::Path) -> serde_json::Value {
    let (code, out, err) = cairn(root, &["manifest"]);
    assert_eq!(code, 0, "{err}");
    serde_json::from_str(&out).unwrap()
}

#[test]
fn manifest_schema_and_sorting() {
    let f = Fixture::build();
    f.init_quiet();
    let m = manifest(&f.root());
    assert_eq!(m["format"], "cairn-manifest");
    assert_eq!(m["version"], 1);
    assert_eq!(m["hash_algo"], "blake3");
    assert_eq!(m["cdc"]["algo"], "fastcdc");
    // tier table per spec 003
    let tiers = m["cdc"]["tiers"].as_array().unwrap();
    assert_eq!(tiers.len(), 2);
    assert_eq!(tiers[0]["min"], 512);
    assert_eq!(tiers[0]["avg"], 2048);
    assert_eq!(tiers[0]["max"], 8192);
    assert_eq!(tiers[0]["max_file_size"], 1048575);
    assert!(tiers[1]["max_file_size"].is_null());
    assert_eq!(tiers[1]["min"], 16384);
    assert_eq!(tiers[1]["avg"], 65536);
    assert_eq!(tiers[1]["max"], 262144);
    // entries sorted bytewise
    let paths: Vec<&str> = m["entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["path"].as_str().unwrap())
        .collect();
    let mut sorted = paths.clone();
    sorted.sort();
    assert_eq!(paths, sorted);
    // chunks present on files (default)
    let img = m["entries"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["path"] == "2023/taiwan/IMG_2041.jpg")
        .unwrap();
    assert!(img["chunks"].is_array());
    let big = m["entries"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["path"] == "big.bin")
        .unwrap();
    let chunks = big["chunks"].as_array().unwrap();
    assert!(chunks.len() > 5, "50KiB should yield many tier-S chunks");
    let total: u64 = chunks.iter().map(|c| c["len"].as_u64().unwrap()).sum();
    assert_eq!(total, 50000);
}

#[test]
fn manifest_deterministic_except_created_at() {
    let f = Fixture::build();
    f.init_quiet();
    let mut a = manifest(&f.root());
    let mut b = manifest(&f.root());
    // created_at is the only allowed non-deterministic field
    a["created_at"] = serde_json::Value::Null;
    b["created_at"] = serde_json::Value::Null;
    assert_eq!(a, b, "same state → identical manifest modulo created_at");
    // second scan also identical (no churn)
    f.scan();
    let c = manifest(&f.root());
    assert_eq!(a["entries"], c["entries"]);
}

#[test]
fn manifest_only_stamp_is_bare_json() {
    let f = Fixture::build();
    f.init_quiet();
    let out = f.path("snap.manifest.json");
    let (code, _o, err) = cairn(
        &f.root(),
        &[
            "stamp",
            out.to_str().unwrap(),
            "--manifest-only",
        ],
    );
    assert_eq!(code, 0, "{err}");
    let text = std::fs::read_to_string(&out).unwrap();
    let m: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert_eq!(m["format"], "cairn-manifest");
}

#[test]
fn double_stamp_identical_except_created_at() {
    let f = Fixture::build();
    f.init_quiet();
    for name in ["s1.tar.zst", "s2.tar.zst"] {
        let (code, _o, err) = cairn(
            &f.root(),
            &["stamp", f.path(name).to_str().unwrap()],
        );
        assert_eq!(code, 0, "{err}");
    }
    // decompress and compare member-by-member; only manifest.json may differ,
    // and only in created_at.
    let extract = |n: &str| -> Vec<(String, Vec<u8>)> {
        let out = std::process::Command::new("zstd")
            .args(["-dc", f.path(n).to_str().unwrap()])
            .output()
            .unwrap();
        let mut ar = tar::Archive::new(&out.stdout[..]);
        let mut v = Vec::new();
        for e in ar.entries().unwrap() {
            let mut e = e.unwrap();
            let name = String::from_utf8_lossy(&e.path_bytes()).into_owned();
            let mut buf = Vec::new();
            std::io::Read::read_to_end(&mut e, &mut buf).unwrap();
            v.push((name, buf));
        }
        v
    };
    let a = extract("s1.tar.zst");
    let b = extract("s2.tar.zst");
    assert_eq!(a.len(), b.len());
    for ((na, ca), (nb, cb)) in a.iter().zip(b.iter()) {
        assert_eq!(na, nb);
        if na == "manifest.json" {
            continue; // created_at differs
        }
        assert_eq!(ca, cb, "member {na} differs");
    }
    // even manifest differs only in created_at
    let ma: serde_json::Value =
        serde_json::from_slice(&a.iter().find(|(n, _)| n == "manifest.json").unwrap().1).unwrap();
    let mb: serde_json::Value =
        serde_json::from_slice(&b.iter().find(|(n, _)| n == "manifest.json").unwrap().1).unwrap();
    let mut ma2 = ma.clone();
    let mut mb2 = mb.clone();
    ma2["created_at"] = serde_json::Value::Null;
    mb2["created_at"] = serde_json::Value::Null;
    assert_eq!(ma2, mb2);
}

#[test]
fn stamp_first_member_is_manifest() {
    let f = Fixture::build();
    f.init_quiet();
    let (code, _o, err) = cairn(&f.root(), &["stamp", f.path("s.tar.zst").to_str().unwrap()]);
    assert_eq!(code, 0, "{err}");
    let out = std::process::Command::new("zstd")
        .args(["-dc", f.path("s.tar.zst").to_str().unwrap()])
        .output()
        .unwrap();
    let mut ar = tar::Archive::new(&out.stdout[..]);
    let mut entries = ar.entries().unwrap();
    let first = entries.next().unwrap().unwrap();
    assert_eq!(
        String::from_utf8_lossy(&first.path_bytes()),
        "manifest.json"
    );
}

#[test]
fn stamp_zip_roundtrip_members() {
    let f = Fixture::build();
    f.init_quiet();
    let (code, _o, err) = cairn(
        &f.root(),
        &["stamp", f.path("s.zip").to_str().unwrap(), "--format", "zip"],
    );
    assert_eq!(code, 0, "{err}");
    let mut zf = zip::ZipArchive::new(std::fs::File::open(f.path("s.zip")).unwrap()).unwrap();
    let mut names: Vec<String> = Vec::new();
    for i in 0..zf.len() {
        names.push(zf.by_index(i).unwrap().name().unwrap().to_string());
    }
    assert_eq!(names[0], "manifest.json");
    assert!(names.iter().any(|n| n == "big.bin"));
    assert!(names.iter().any(|n| n == "dangling.jpg"));
}
