//! M1 tests: scanner + ledger + event attribution.

mod common;

use common::*;

#[test]
fn init_then_rescan_is_clean() {
    let f = Fixture::build();
    f.init_quiet();
    // scan again with no change → zero new events
    let (code, out, err) = f.scan();
    assert_eq!(code, 0, "{err}");
    assert!(out.contains("no changes"), "expected no churn: {out}");
    let (code, out, _e) = f.status();
    assert_eq!(code, 0, "status should be clean: {out}");
    assert!(out.contains("clean"), "{out}");
}

#[test]
fn rename_is_one_move_event() {
    let f = Fixture::build();
    f.init_quiet();
    std::fs::rename(
        f.path("2023/taiwan/IMG_2041.jpg"),
        f.path("2023/taiwan/IMG_9999.jpg"),
    )
    .unwrap();
    let (code, _out, err) = f.scan();
    assert_eq!(code, 0, "{err}");
    let moves = events_of_kind(&f.root(), "move")
        .into_iter()
        .filter(|e| e["old_path"] == "2023/taiwan/IMG_2041.jpg")
        .count();
    assert_eq!(moves, 1);
    // no create/delete events for the renamed file
    let creates = events_of_kind(&f.root(), "create")
        .into_iter()
        .filter(|e| e["path"] == "2023/taiwan/IMG_9999.jpg")
        .count();
    assert_eq!(creates, 0, "rename must not produce a create event");
    let deletes = events_of_kind(&f.root(), "delete")
        .into_iter()
        .filter(|e| e["path"] == "2023/taiwan/IMG_2041.jpg")
        .count();
    assert_eq!(deletes, 0, "rename must not produce a delete event");
}

#[test]
fn edit_is_modify_chmod_is_meta() {
    let f = Fixture::build();
    f.init_quiet();
    std::fs::write(f.path("big.bin"), b"different-content").unwrap();
    let mut perms = std::fs::metadata(f.path("dir with spaces/unicode-日本語.txt"))
        .unwrap()
        .permissions();
    use std::os::unix::fs::PermissionsExt;
    perms.set_mode(0o600);
    std::fs::set_permissions(f.path("dir with spaces/unicode-日本語.txt"), perms).unwrap();
    f.scan();
    let modify = events_of_kind(&f.root(), "modify");
    assert!(modify.iter().any(|e| e["path"] == "big.bin"), "{modify:?}");
    let meta = events_of_kind(&f.root(), "meta");
    assert!(
        meta.iter()
            .any(|e| e["path"] == "dir with spaces/unicode-日本語.txt"),
        "{meta:?}"
    );
}

#[test]
fn delete_then_gc() {
    let f = Fixture::build();
    f.init_quiet();
    std::fs::remove_file(f.path("big.bin")).unwrap();
    f.scan();
    let deletes = events_of_kind(&f.root(), "delete");
    assert!(deletes.iter().any(|e| e["path"] == "big.bin"));
    // tombstone exists; gc with 0s removes it
    let (code, out, err) = spoor(&f.root(), &["gc", "--tombstones-older-than", "0s"]);
    assert_eq!(code, 0, "{err}");
    assert!(out.contains("removed 1"), "{out}");
    // second gc is a no-op
    let (_c, out, _e) = spoor(&f.root(), &["gc", "--tombstones-older-than", "0s"]);
    assert!(out.contains("removed 0"), "{out}");
}

#[test]
fn symlinks_hardlinks_xattrs_recorded() {
    let f = Fixture::build();
    f.init_quiet();
    let (code, out, err) = spoor(&f.root(), &["manifest", "--no-chunks"]);
    assert_eq!(code, 0, "{err}");
    let m: serde_json::Value = serde_json::from_str(&out).unwrap();
    let entries = m["entries"].as_array().unwrap();
    let by_path = |p: &str| entries.iter().find(|e| e["path"] == p).unwrap().clone();

    let hl = by_path("copy-of-img.jpg");
    assert_eq!(hl["type"], "hardlink");
    assert_eq!(hl["hash"], by_path("2023/taiwan/IMG_2041.jpg")["hash"]);

    let link = by_path("latest.jpg");
    assert_eq!(link["type"], "symlink");
    assert_eq!(link["link_target"], "2023/taiwan/IMG_2041.jpg");

    let dang = by_path("dangling.jpg");
    assert_eq!(dang["type"], "symlink");
    assert_eq!(dang["link_target"], "gone/target.txt");

    let img = by_path("2023/taiwan/IMG_2041.jpg");
    // base64("abc123") = "YWJjMTIz"
    assert_eq!(img["xattrs"]["user.checksum"], "YWJjMTIz");

    // hardlink of the xattr file: xattrs are inode-level, both members share
    let hl2 = by_path("copy-of-img.jpg");
    assert_eq!(hl2["xattrs"]["user.checksum"], "YWJjMTIz");
}

#[test]
fn relink_is_link_event() {
    let f = Fixture::build();
    f.init_quiet();
    std::fs::remove_file(f.path("latest.jpg")).unwrap();
    std::os::unix::fs::symlink("big.bin", f.path("latest.jpg")).unwrap();
    f.scan();
    let links = events_of_kind(&f.root(), "link");
    assert!(links.iter().any(|e| e["path"] == "latest.jpg"), "{links:?}");
}

#[test]
fn unicode_and_whitespace_paths() {
    let f = Fixture::build();
    std::fs::write(f.path("trail space .txt"), "x").unwrap();
    std::fs::write(f.path("naïve ☃.txt"), "y").unwrap();
    f.init_quiet();
    let (code, out, _e) = spoor(&f.root(), &["manifest", "--no-chunks"]);
    assert_eq!(code, 0);
    assert!(out.contains("trail space .txt"));
    assert!(out.contains("naïve ☃.txt"));
}

#[test]
fn unreadable_dir_warns_not_crashes() {
    let f = Fixture::build();
    std::fs::create_dir(f.path("secret")).unwrap();
    std::fs::write(f.path("secret/hidden.txt"), "x").unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(
        f.path("secret"),
        std::fs::Permissions::from_mode(0o000),
    )
    .unwrap();
    let (code, out, err) = f.init();
    // restore perms for cleanup
    std::fs::set_permissions(
        f.path("secret"),
        std::fs::Permissions::from_mode(0o755),
    )
    .unwrap();
    // When running as root the dir may still be readable — either way init
    // must not crash; an actually-unreadable dir must produce a warning.
    assert_eq!(code, 0, "init must not crash on unreadable dir: {err}");
    let can_read = std::fs::read_dir(f.path("secret")).is_ok();
    if !can_read {
        let combined = format!("{out}{err}");
        assert!(
            combined.contains("warning"),
            "expected a warning for unreadable dir: {combined}"
        );
    }
}

#[test]
fn status_is_read_only() {
    let f = Fixture::build();
    f.init_quiet();
    std::fs::write(f.path("newfile.txt"), "n").unwrap();
    let (code, out, _e) = f.status();
    assert_eq!(code, 1, "status must exit 1 when diffs exist: {out}");
    assert!(out.contains("create") && out.contains("newfile.txt"), "{out}");
    // status did not write: scan now should report the create again
    let (_c, _o, _e) = f.scan();
    let creates = events_of_kind(&f.root(), "create")
        .into_iter()
        .filter(|e| e["path"] == "newfile.txt")
        .count();
    assert_eq!(creates, 1);
}

#[test]
fn scan_exit_code_flag() {
    let f = Fixture::build();
    f.init_quiet();
    let (code, _o, _e) = spoor(&f.root(), &["scan", "--exit-code"]);
    assert_eq!(code, 0, "no changes → 0");
    std::fs::write(f.path("x.txt"), "x").unwrap();
    let (code, _o, _e) = spoor(&f.root(), &["scan", "--exit-code"]);
    assert_eq!(code, 1, "changes → 1 with --exit-code");
}

#[test]
fn no_spoor_root_errors() {
    let tmp = tempfile::tempdir().unwrap();
    let (code, _o, err) = spoor(tmp.path(), &["scan"]);
    assert_eq!(code, 2, "scan without ledger → usage error: {err}");
    assert!(err.contains("init"), "{err}");
}
