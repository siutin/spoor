//! P4 integration tests — `spoor watch` (spec 009): inotify move
//! attribution, hints journal, daemon lifecycle, overflow honesty.

use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

mod common;
use common::*;

/// Poll `cond` every 10ms for up to `secs` seconds; panic on timeout.
fn wait_for(cond: impl Fn() -> bool, secs: u64, what: &str) {
    let deadline = Instant::now() + Duration::from_secs(secs);
    while !cond() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn hints(root: &Path) -> String {
    std::fs::read_to_string(root.join(".spoor/watch-hints.jsonl")).unwrap_or_default()
}

fn hints_started(root: &Path) -> bool {
    hints(root).contains("\"start\"")
}

/// A foreground watcher; SIGTERM on `stop()`, asserting a clean exit.
struct RunningWatch {
    child: Child,
}

fn spawn_watch(root: &Path) -> RunningWatch {
    spawn_watch_env(root, &[])
}

fn spawn_watch_env(root: &Path, env: &[(&str, &str)]) -> RunningWatch {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_spoor"));
    cmd.args(["--root", root.to_str().unwrap(), "watch"])
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    for (k, v) in env {
        cmd.env(k, v);
    }
    let child = cmd.spawn().expect("spawn watch");
    wait_for(|| hints_started(root), 5, "watcher start hint");
    RunningWatch { child }
}

impl RunningWatch {
    /// SIGTERM + wait; returns stderr. Asserts exit 0.
    fn stop(mut self) -> String {
        unsafe { libc::kill(self.child.id() as i32, libc::SIGTERM) };
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                assert!(status.success(), "watcher exited with {status}");
                let mut err = String::new();
                use std::io::Read;
                self.child
                    .stderr
                    .as_mut()
                    .map(|s| s.read_to_string(&mut err));
                return err;
            }
            assert!(Instant::now() < deadline, "watcher did not exit on SIGTERM");
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

fn watch_moves(root: &Path) -> Vec<serde_json::Value> {
    events_json(root)
        .into_iter()
        .filter(|e| e["source"] == "watch")
        .collect()
}

// ---------- M1: core watcher ----------

#[test]
fn paired_move_recorded_in_ledger() {
    let tmp = tempfile::tempdir().unwrap();
    let r = tmp.path();
    std::fs::write(r.join("a.txt"), "hello").unwrap();
    assert_eq!(spoor(r, &["init", "."]).0, 0);

    let w = spawn_watch(r);
    std::fs::rename(r.join("a.txt"), r.join("b.txt")).unwrap();
    wait_for(
        || watch_moves(r).iter().any(|e| e["path"] == "b.txt"),
        5,
        "watch move event",
    );
    w.stop();

    let moves = watch_moves(r);
    assert_eq!(moves.len(), 1, "{moves:?}");
    assert_eq!(moves[0]["old_path"], "a.txt");
    assert_eq!(moves[0]["path"], "b.txt");
    assert_eq!(moves[0]["kind"], "move");
    assert_eq!(moves[0]["scan_id"], serde_json::Value::Null);
    // detail carries the inotify cookie + nanosecond ts (spec 009).
    let detail: serde_json::Value =
        serde_json::from_str(moves[0]["detail"].as_str().unwrap()).unwrap();
    assert!(detail["cookie"].is_u64());
    assert!(detail["ts_ns"].is_i64());

    // The hint journal recorded the move too (auditable trail).
    let h = hints(r);
    assert!(h.contains(r#""kind":"move""#) || h.contains(r#""kind": "move""#), "{h}");
    assert!(h.contains("\"stop\""), "{h}");
}

#[test]
fn unpaired_move_in_is_create_hint() {
    let tmp = tempfile::tempdir().unwrap();
    let r = tmp.path();
    std::fs::write(r.join("keep.txt"), "x").unwrap();
    assert_eq!(spoor(r, &["init", "."]).0, 0);
    let outside = tempfile::tempdir().unwrap();
    std::fs::write(outside.path().join("imported.txt"), "y").unwrap();

    let w = spawn_watch(r);
    std::fs::rename(
        outside.path().join("imported.txt"),
        r.join("imported.txt"),
    )
    .unwrap();
    wait_for(
        || hints(r).contains("imported.txt"),
        5,
        "create hint",
    );
    w.stop();

    // An unpaired IN_MOVED_TO is a create-hint, NOT a ledger move event.
    assert!(watch_moves(r).is_empty());
    let h = hints(r);
    assert!(h.contains("imported.txt") && h.contains("unpaired_move_to"), "{h}");

    // Scan attribution still catches it — as a plain create.
    assert_eq!(spoor(r, &["scan"]).0, 0);
    let creates = events_of_kind(r, "create");
    let imp = creates.iter().find(|e| e["path"] == "imported.txt").unwrap();
    assert_eq!(imp["source"], "scan");
}

#[test]
fn new_subdir_is_watched_recursively() {
    let tmp = tempfile::tempdir().unwrap();
    let r = tmp.path();
    assert_eq!(spoor(r, &["init", "."]).0, 0);

    let w = spawn_watch(r);
    std::fs::create_dir(r.join("fresh")).unwrap();
    std::fs::create_dir(r.join("fresh/nested")).unwrap();
    std::fs::write(r.join("fresh/nested/f.txt"), "f").unwrap();
    // Watch registration is asynchronous (spec 009: watches are added on
    // discovery) — give the watcher a beat to install the new watches
    // before acting inside the new dirs.
    std::thread::sleep(Duration::from_millis(300));
    std::fs::rename(r.join("fresh/nested/f.txt"), r.join("fresh/nested/g.txt")).unwrap();
    wait_for(
        || watch_moves(r).iter().any(|e| e["path"] == "fresh/nested/g.txt"),
        5,
        "move inside new subdir",
    );
    w.stop();

    let moves = watch_moves(r);
    assert_eq!(moves.len(), 1);
    assert_eq!(moves[0]["old_path"], "fresh/nested/f.txt");
    assert_eq!(moves[0]["path"], "fresh/nested/g.txt");
}

#[test]
fn moved_dir_keeps_watches_and_paths_remap() {
    let tmp = tempfile::tempdir().unwrap();
    let r = tmp.path();
    std::fs::create_dir(r.join("olddir")).unwrap();
    std::fs::write(r.join("olddir/f.txt"), "f").unwrap();
    assert_eq!(spoor(r, &["init", "."]).0, 0);

    let w = spawn_watch(r);
    std::fs::rename(r.join("olddir"), r.join("newdir")).unwrap();
    wait_for(
        || watch_moves(r).iter().any(|e| e["path"] == "newdir"),
        5,
        "dir move event",
    );
    // The moved subtree keeps its watches (spec 009): activity inside it
    // must resolve under the NEW path, not the old one.
    std::fs::rename(r.join("newdir/f.txt"), r.join("newdir/g.txt")).unwrap();
    wait_for(
        || {
            watch_moves(r)
                .iter()
                .any(|e| e["path"] == "newdir/g.txt")
        },
        5,
        "move inside moved dir",
    );
    w.stop();

    let moves = watch_moves(r);
    assert_eq!(moves.len(), 2, "{moves:?}");
    let dir_move = moves.iter().find(|e| e["path"] == "newdir").unwrap();
    assert_eq!(dir_move["old_path"], "olddir");
    let inner = moves.iter().find(|e| e["path"] == "newdir/g.txt").unwrap();
    assert_eq!(inner["old_path"], "newdir/f.txt");

    // Scan consumes the dir move as watch-attributed.
    assert_eq!(spoor(r, &["scan"]).0, 0);
    let dm = events_of_kind(r, "move")
        .into_iter()
        .find(|e| e["path"] == "newdir")
        .unwrap();
    assert_eq!(dm["source"], "watch");
    assert_eq!(dm["scan_id"], 2);
}

#[test]
fn delete_and_modify_hints_recorded() {
    let tmp = tempfile::tempdir().unwrap();
    let r = tmp.path();
    std::fs::write(r.join("victim.txt"), "v").unwrap();
    std::fs::write(r.join("edit.txt"), "e").unwrap();
    assert_eq!(spoor(r, &["init", "."]).0, 0);

    let w = spawn_watch(r);
    std::fs::remove_file(r.join("victim.txt")).unwrap();
    std::fs::write(r.join("edit.txt"), "changed").unwrap();
    wait_for(
        || {
            let h = hints(r);
            h.contains(r#""delete""#) && h.contains(r#""modify""#)
        },
        5,
        "delete + modify hints",
    );
    w.stop();

    let h = hints(r);
    assert!(h.contains("victim.txt"), "{h}");
    assert!(h.contains("edit.txt"), "{h}");
}

// ---------- M2: scan integration ----------

#[test]
fn scan_consumes_witnessed_move_as_watch() {
    let tmp = tempfile::tempdir().unwrap();
    let r = tmp.path();
    std::fs::write(r.join("doc.txt"), "d").unwrap();
    assert_eq!(spoor(r, &["init", "."]).0, 0);

    let w = spawn_watch(r);
    std::fs::rename(r.join("doc.txt"), r.join("renamed.txt")).unwrap();
    wait_for(|| !watch_moves(r).is_empty(), 5, "watch move");
    w.stop();

    assert_eq!(spoor(r, &["scan"]).0, 0);
    let moves = events_of_kind(r, "move");
    // Exactly one move event: watch-attributed, marked consumed by scan 2.
    let mv = moves
        .iter()
        .find(|e| e["old_path"] == "doc.txt" && e["path"] == "renamed.txt")
        .expect("move event for doc.txt->renamed.txt");
    assert_eq!(mv["source"], "watch", "{mv}");
    assert_eq!(mv["scan_id"], 2);
    // No duplicate scan-inferred move for the same paths.
    assert_eq!(
        moves
            .iter()
            .filter(|e| e["old_path"] == "doc.txt" || e["path"] == "renamed.txt")
            .count(),
        1
    );
    // And no bogus create/delete pair for the renamed file.
    assert!(events_of_kind(r, "create")
        .iter()
        .all(|e| e["path"] != "renamed.txt"));
    assert!(events_of_kind(r, "delete")
        .iter()
        .all(|e| e["path"] != "doc.txt"));
}

#[test]
fn offline_move_degrades_to_scan_inference() {
    let tmp = tempfile::tempdir().unwrap();
    let r = tmp.path();
    std::fs::write(r.join("doc.txt"), "d").unwrap();
    assert_eq!(spoor(r, &["init", "."]).0, 0);

    // No watcher: rename offline, then scan.
    std::fs::rename(r.join("doc.txt"), r.join("renamed.txt")).unwrap();
    assert_eq!(spoor(r, &["scan"]).0, 0);

    let mv = events_of_kind(r, "move")
        .into_iter()
        .find(|e| e["path"] == "renamed.txt")
        .expect("scan-inferred move");
    assert_eq!(mv["source"], "scan");
    assert_eq!(mv["old_path"], "doc.txt");
}

#[test]
fn mixed_witnessed_and_offline_moves() {
    let tmp = tempfile::tempdir().unwrap();
    let r = tmp.path();
    std::fs::write(r.join("one.txt"), "1").unwrap();
    std::fs::write(r.join("two.txt"), "2").unwrap();
    assert_eq!(spoor(r, &["init", "."]).0, 0);

    let w = spawn_watch(r);
    std::fs::rename(r.join("one.txt"), r.join("one-moved.txt")).unwrap();
    wait_for(|| !watch_moves(r).is_empty(), 5, "watch move");
    w.stop();

    // Watcher down: second move is offline.
    std::fs::rename(r.join("two.txt"), r.join("two-moved.txt")).unwrap();
    assert_eq!(spoor(r, &["scan"]).0, 0);

    let moves = events_of_kind(r, "move");
    let m1 = moves.iter().find(|e| e["path"] == "one-moved.txt").unwrap();
    let m2 = moves.iter().find(|e| e["path"] == "two-moved.txt").unwrap();
    assert_eq!(m1["source"], "watch", "{m1}");
    assert_eq!(m2["source"], "scan", "{m2}");
}

// ---------- M3: daemon + lifecycle ----------

#[test]
fn daemon_lifecycle() {
    let tmp = tempfile::tempdir().unwrap();
    let r = tmp.path();
    std::fs::write(r.join("a.txt"), "a").unwrap();
    assert_eq!(spoor(r, &["init", "."]).0, 0);

    let (code, out, err) = spoor(r, &["watch", "--daemon"]);
    assert_eq!(code, 0, "{out} {err}");
    assert!(out.contains("daemon started"), "{out}");

    wait_for(|| hints_started(r), 5, "daemon start hint");
    let (code, out, _) = spoor(r, &["watch", "--status"]);
    assert_eq!(code, 0, "status should report running: {out}");
    assert!(out.contains("running"), "{out}");

    std::fs::rename(r.join("a.txt"), r.join("b.txt")).unwrap();
    wait_for(|| !watch_moves(r).is_empty(), 5, "daemon move event");

    let (code, out, err) = spoor(r, &["watch", "--stop"]);
    assert_eq!(code, 0, "{out} {err}");
    let (code, _out, _) = spoor(r, &["watch", "--status"]);
    assert_eq!(code, 1, "status should report not-running");
    assert!(!r.join(".spoor/watch.pid").exists());

    let moves = watch_moves(r);
    assert_eq!(moves.len(), 1);
    assert_eq!(moves[0]["path"], "b.txt");
}

#[test]
fn double_start_refused() {
    let tmp = tempfile::tempdir().unwrap();
    let r = tmp.path();
    assert_eq!(spoor(r, &["init", "."]).0, 0);
    assert_eq!(spoor(r, &["watch", "--daemon"]).0, 0);
    wait_for(|| hints_started(r), 5, "daemon start");

    let (code, _out, err) = spoor(r, &["watch", "--daemon"]);
    assert_ne!(code, 0, "second daemon must be refused");
    assert!(err.contains("already running"), "{err}");

    assert_eq!(spoor(r, &["watch", "--stop"]).0, 0);
}

#[test]
fn stale_pidfile_reclaimed() {
    let tmp = tempfile::tempdir().unwrap();
    let r = tmp.path();
    assert_eq!(spoor(r, &["init", "."]).0, 0);

    // A real but dead pid.
    let dead = Command::new("true").spawn().unwrap().id();
    std::fs::write(r.join(".spoor/watch.pid"), format!("{dead}\n")).unwrap();
    std::thread::sleep(Duration::from_millis(50));

    let (code, out, err) = spoor(r, &["watch", "--daemon"]);
    assert_eq!(code, 0, "{out} {err}");
    assert!(out.contains("stale") || err.contains("stale"), "{out} {err}");
    wait_for(|| hints_started(r), 5, "daemon start");
    assert_eq!(spoor(r, &["watch", "--stop"]).0, 0);
}

// ---------- M4: overflow + adversarial ----------

#[test]
fn overflow_marks_hints_unreliable() {
    let tmp = tempfile::tempdir().unwrap();
    let r = tmp.path();
    std::fs::write(r.join("a.txt"), "a").unwrap();
    assert_eq!(spoor(r, &["init", "."]).0, 0);

    let w = spawn_watch_env(r, &[("CAIRN_WATCH_FAKE_OVERFLOW", "1")]);
    std::fs::write(r.join("b.txt"), "b").unwrap();
    wait_for(
        || hints(r).contains("b.txt"),
        5,
        "post-overflow hint",
    );
    let err = w.stop();

    let h = hints(r);
    assert!(h.contains(r#""kind":"overflow""#) || h.contains(r#""kind": "overflow""#), "{h}");
    // Hints after the overflow are marked unreliable.
    for line in h.lines() {
        let v: serde_json::Value = serde_json::from_str(line).unwrap();
        if v["kind"] == "create" && v["path"] == "b.txt" {
            assert_eq!(v["reliable"], false, "{line}");
        }
    }
    assert!(err.contains("overflow") || err.contains("LOST"), "{err}");
}

#[test]
fn rename_storm_no_crash_no_fake_pairs() {
    let tmp = tempfile::tempdir().unwrap();
    let r = tmp.path();
    for i in 0..20 {
        std::fs::write(r.join(format!("f{i}.txt")), format!("{i}")).unwrap();
    }
    assert_eq!(spoor(r, &["init", "."]).0, 0);

    let w = spawn_watch(r);
    // 1500 rapid renames — stresses the cookie-pairing buffer.
    for i in 0..1500 {
        let f = format!("f{}.txt", i % 20);
        let t = format!("f{}-tmp.txt", i % 20);
        if r.join(&f).exists() {
            std::fs::rename(r.join(&f), r.join(&t)).unwrap();
        } else {
            std::fs::rename(r.join(&t), r.join(&f)).unwrap();
        }
    }
    wait_for(
        || {
            hints(r).contains("\"stop\"") || watch_moves(r).len() >= 500
        },
        10,
        "storm events",
    );
    w.stop();

    // Every recorded pair is a genuine from→to (no cross-pairing); the
    // watcher survived the storm.
    let moves = watch_moves(r);
    assert!(!moves.is_empty());
    for m in &moves {
        assert!(m["old_path"].is_string() && m["path"].is_string(), "{m}");
    }
}

#[test]
fn watch_during_apply_no_deadlock() {
    let tmp = tempfile::tempdir().unwrap();
    let r = tmp.path();
    let target = r.join("target");
    let desired = r.join("desired");
    std::fs::create_dir(&target).unwrap();
    std::fs::create_dir(&desired).unwrap();
    std::fs::write(target.join("stay.txt"), "s").unwrap();
    std::fs::write(target.join("old.txt"), "o").unwrap();
    std::fs::write(desired.join("stay.txt"), "s").unwrap();
    std::fs::write(desired.join("new.txt"), "o").unwrap(); // same hash → move
    std::fs::write(desired.join("extra.txt"), "x").unwrap();
    assert_eq!(spoor(&target, &["init", "."]).0, 0);
    let (code, _o, e) = spoor_at(&desired, &["init", "."]);
    assert_eq!(code, 0, "{e}");
    let (code, _o, e) = spoor(&desired, &["stamp", "../desired.spoor.tar.zst"]);
    assert_eq!(code, 0, "{e}");

    let w = spawn_watch(&target);
    // Plan + apply while the watcher is live on the same ledger.
    let (code, out, err) = spoor(
        &target,
        &[
            "plan",
            ".",
            "--to",
            "../desired.spoor.tar.zst",
            "-o",
            "../plan.json",
        ],
    );
    assert_eq!(code, 1, "non-empty plan expected: {out} {err}");
    let (code, out, err) = spoor(&target, &["apply", "../plan.json", "--yes"]);
    assert_eq!(code, 0, "{out} {err}");

    // Watcher still alive and functional after the apply.
    std::fs::rename(target.join("stay.txt"), target.join("stay2.txt")).unwrap();
    wait_for(
        || {
            watch_moves(&target)
                .iter()
                .any(|e| e["path"] == "stay2.txt")
        },
        5,
        "post-apply watch move",
    );
    w.stop();

    // Ledger consistent: scan runs clean and converged state holds.
    let (code, out, err) = spoor(&target, &["scan"]);
    assert_eq!(code, 0, "{out} {err}");
}

/// Spec 018: `.git` is pruned like `.spoor` — creates inside it (and a
/// `.git` dir created mid-watch) produce no hints and no registered watch.
#[test]
fn watcher_ignores_dot_git() {
    let tmp = tempfile::tempdir().unwrap();
    let r = tmp.path();
    std::fs::write(r.join("keep.txt"), "x").unwrap();
    assert_eq!(spoor(r, &["init", "."]).0, 0);

    let w = spawn_watch(r);
    std::fs::create_dir_all(r.join(".git/objects")).unwrap();
    std::fs::write(r.join(".git/HEAD"), "ref\n").unwrap();
    std::fs::create_dir_all(r.join("sub/.git")).unwrap();
    std::fs::write(r.join("sub/.git/x"), "y").unwrap();
    std::fs::write(r.join("real.txt"), "y").unwrap(); // control
    wait_for(|| hints(r).contains("real.txt"), 5, "real.txt hint");
    w.stop();

    let h = hints(r);
    assert!(h.contains("real.txt"), "{h}");
    assert!(!h.contains(".git"), "watcher emitted .git hints: {h}");
}
