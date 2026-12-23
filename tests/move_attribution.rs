//! F5: scan reconcile and compare share ONE pairing implementation
//! (crate::pairing — same content-key grouping, same mutual-best
//! disambiguation, same ambiguity rules). Remaining divergence is only
//! documented evidence asymmetry (spec 002/004): watch witnesses and
//! (dev,inode) continuity are scan-only, chunk-similarity is compare-only.

mod common;

use common::*;

/// Init a ledgered tree, stamp a baseline archive for compare, apply fs
/// changes, then scan. Returns the stamp path.
fn init_stamp(root: &std::path::Path) -> std::path::PathBuf {
    let (code, _o, e) = spoor(root, &["init", "."]);
    assert_eq!(code, 0, "{e}");
    let stamp = root.parent().unwrap().join("base.spoor.tar.zst");
    let (code, _o, e) = spoor(root, &["stamp", stamp.to_str().unwrap()]);
    assert_eq!(code, 0, "{e}");
    stamp
}

/// Vault-replay shape: N duplicate-content files partially renamed. Scan
/// must attribute the uniquely-nearest pair exactly like compare — before
/// F5, scan demanded strict 1:1 groups and reported create+delete here.
#[test]
fn distance_resolvable_duplicate_pairs_the_same_way() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("v");
    for d in ["d1", "d2"] {
        std::fs::create_dir_all(root.join(d)).unwrap();
        std::fs::write(root.join(format!("{d}/f.txt")), b"dup-content\n").unwrap();
    }
    let stamp = init_stamp(&root);

    // The same content lands at a same-dir path while both copies exist —
    // fresh inode, so inode continuity cannot pick the winner; only the
    // shared disambiguation order can. (Written first so the FS can't
    // recycle a just-deleted inode into an ambiguous match.)
    std::fs::write(root.join("d1/g.txt"), b"dup-content\n").unwrap();
    std::fs::remove_file(root.join("d1/f.txt")).unwrap();
    std::fs::remove_file(root.join("d2/f.txt")).unwrap();
    let (code, _o, e) = spoor(&root, &["scan"]);
    assert_eq!(code, 0, "{e}");

    // Scan attributes d1/f.txt → d1/g.txt (uniquely nearest in the group);
    // d2/f.txt is a plain delete.
    let moves = events_of_kind(&root, "move");
    assert_eq!(moves.len(), 1, "{moves:?}");
    assert_eq!(moves[0]["old_path"], "d1/f.txt");
    assert_eq!(moves[0]["path"], "d1/g.txt");

    // Compare of the same two states reports the identical MOVED pair.
    let (code, o, e) = spoor(
        &root,
        &["compare", stamp.to_str().unwrap(), ".", "--format", "json"],
    );
    assert_eq!(code, 1, "{e}");
    let r: serde_json::Value = serde_json::from_str(&o).unwrap();
    let mv: Vec<_> = r["entries"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["bucket"] == "moved")
        .collect();
    assert_eq!(mv.len(), 1, "{r}");
    assert_eq!(mv[0]["from"], "d1/f.txt");
    assert_eq!(mv[0]["to"], "d1/g.txt");
}

/// Genuine tie: one deleted file, two equidistant fresh copies. Compare
/// reports AMBIGUOUS; scan must report create+delete — never a guessed
/// move (locked decision #2, now literally the same code).
#[test]
fn tied_duplicate_is_ambiguous_in_both() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("v");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("a.txt"), b"dup-content\n").unwrap();
    let stamp = init_stamp(&root);

    // Fresh inodes written before the delete (no recycling), so inode
    // continuity can't discriminate and the hash group ties on distance.
    for d in ["b1", "b2"] {
        std::fs::create_dir_all(root.join(d)).unwrap();
        std::fs::write(root.join(format!("{d}/x.txt")), b"dup-content\n").unwrap();
    }
    std::fs::remove_file(root.join("a.txt")).unwrap();
    let (code, _o, e) = spoor(&root, &["scan"]);
    assert_eq!(code, 0, "{e}");

    // Scan: no fabricated move — plain delete + creates.
    let moves = events_of_kind(&root, "move");
    assert_eq!(moves.len(), 0, "scan must not guess: {moves:?}");
    let deletes = events_of_kind(&root, "delete");
    assert!(deletes.iter().any(|e| e["path"] == "a.txt"), "{deletes:?}");
    let creates = events_of_kind(&root, "create");
    for p in ["b1/x.txt", "b2/x.txt"] {
        assert!(creates.iter().any(|e| e["path"] == p), "{creates:?}");
    }

    // Compare: AMBIGUOUS record, zero MOVED.
    let (code, o, e) = spoor(
        &root,
        &["compare", stamp.to_str().unwrap(), ".", "--format", "json"],
    );
    assert_eq!(code, 1, "{e}");
    let r: serde_json::Value = serde_json::from_str(&o).unwrap();
    assert_eq!(r["summary"]["moved"], 0, "{r}");
    assert_eq!(r["summary"]["ambiguous"], 1, "{r}");
    let amb = r["entries"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["bucket"] == "ambiguous")
        .unwrap();
    assert_eq!(amb["candidates_from"], serde_json::json!(["a.txt"]));
    assert_eq!(
        amb["candidates_to"],
        serde_json::json!(["b1/x.txt", "b2/x.txt"])
    );
}

/// Spec 013: a recycled inode must not convict on its own. Real ext4 inode
/// reuse can't be forced deterministically, so the test edits the ledger
/// directly — point the disappeared file's recorded (dev,inode) at the new
/// file's, exactly what rsync delete+create reuse looks like to the next
/// scan. Content is unrelated, so the pairing must be rejected: honest
/// delete + create, no move.
#[test]
fn recycled_inode_without_overlap_is_delete_create() {
    use std::os::unix::fs::MetadataExt;

    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("v");
    std::fs::create_dir_all(&root).unwrap();
    // example-vault shape: a large html, multi-chunk.
    let html: Vec<u8> = (0..116_651u32).map(|i| (i % 253) as u8).collect();
    std::fs::write(root.join("page.html"), &html).unwrap();
    let (code, _o, e) = spoor(&root, &["init", "."]);
    assert_eq!(code, 0, "{e}");

    // rsync-style delete + unrelated create.
    std::fs::remove_file(root.join("page.html")).unwrap();
    let md: Vec<u8> = (0..7_968u32).map(|i| (i * 7 % 251) as u8).collect();
    std::fs::write(root.join("notes.md"), &md).unwrap();

    // Simulate the inode reuse: record the deleted path with notes.md's
    // real (dev,inode).
    let m = std::fs::metadata(root.join("notes.md")).unwrap();
    let st = std::process::Command::new("sqlite3")
        .arg(root.join(".spoor/ledger.sqlite"))
        .arg(format!(
            "UPDATE entries SET dev={}, inode={} WHERE path='page.html'",
            m.dev(),
            m.ino()
        ))
        .output()
        .unwrap();
    assert!(
        st.status.success(),
        "sqlite3: {}",
        String::from_utf8_lossy(&st.stderr)
    );

    let (code, _o, e) = spoor(&root, &["scan"]);
    assert_eq!(code, 0, "{e}");
    let moves = events_of_kind(&root, "move");
    assert_eq!(
        moves.len(),
        0,
        "inode reuse must not fabricate a move: {moves:?}"
    );
    let deletes = events_of_kind(&root, "delete");
    assert!(
        deletes.iter().any(|e| e["path"] == "page.html"),
        "{deletes:?}"
    );
    let creates = events_of_kind(&root, "create");
    assert!(
        creates.iter().any(|e| e["path"] == "notes.md"),
        "{creates:?}"
    );
}
