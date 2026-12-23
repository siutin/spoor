//! Shared fixture helpers for integration tests.

#![allow(dead_code)]

use std::path::{Path, PathBuf};
use std::process::Command;

use tempfile::TempDir;

/// Run the spoor binary with args; returns (exit_code, stdout, stderr).
pub fn spoor(dir: &Path, args: &[&str]) -> (i32, String, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_spoor"))
        .args(args)
        .current_dir(dir)
        .output()
        .expect("spawn spoor");
    (
        out.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

/// Run the spoor binary with piped stdin (interactive-mode tests).
pub fn spoor_stdin(dir: &Path, args: &[&str], input: &str) -> (i32, String, String) {
    use std::io::Write;
    let mut child = Command::new(env!("CARGO_BIN_EXE_spoor"))
        .args(args)
        .current_dir(dir)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("spawn spoor");
    child
        .stdin
        .as_mut()
        .unwrap()
        .write_all(input.as_bytes())
        .unwrap();
    let out = child.wait_with_output().expect("wait spoor");
    (
        out.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

/// Run spoor with extra environment variables on the child (e.g. HOME).
pub fn spoor_with_env(dir: &Path, args: &[&str], envs: &[(&str, &str)]) -> (i32, String, String) {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_spoor"));
    cmd.args(args).current_dir(dir);
    for (k, v) in envs {
        cmd.env(k, v);
    }
    let out = cmd.output().expect("spawn spoor");
    (
        out.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

/// Run spoor with --root pointing elsewhere (cwd-independent).
pub fn spoor_at(root: &Path, args: &[&str]) -> (i32, String, String) {
    let mut full = vec!["--root"];
    full.push(root.to_str().unwrap());
    full.extend_from_slice(args);
    spoor(root, &full)
}

/// The P1 acceptance fixture: files, a large file, symlinks, a dangling
/// link, hardlink, empty dir, unicode/whitespace names, xattrs.
pub struct Fixture {
    pub tmp: TempDir,
}

impl Fixture {
    pub fn root(&self) -> PathBuf {
        self.tmp.path().to_path_buf()
    }

    pub fn build() -> Fixture {
        let tmp = tempfile::tempdir().unwrap();
        let r = tmp.path();
        std::fs::create_dir_all(r.join("2023/taiwan")).unwrap();
        std::fs::write(r.join("2023/taiwan/IMG_2041.jpg"), b"fake-jpeg\n").unwrap();
        // ~50 KiB so tier-S CDC produces multiple chunks
        let big: Vec<u8> = (0..50_000u32).map(|i| (i % 251) as u8).collect();
        std::fs::write(r.join("big.bin"), &big).unwrap();
        std::fs::hard_link(r.join("2023/taiwan/IMG_2041.jpg"), r.join("copy-of-img.jpg")).unwrap();
        std::os::unix::fs::symlink("2023/taiwan/IMG_2041.jpg", r.join("latest.jpg")).unwrap();
        std::os::unix::fs::symlink("gone/target.txt", r.join("dangling.jpg")).unwrap();
        std::fs::create_dir(r.join("emptydir")).unwrap();
        std::fs::create_dir_all(r.join("dir with spaces")).unwrap();
        std::fs::write(r.join("dir with spaces/unicode-日本語.txt"), "hi\n").unwrap();
        xattr::set(
            r.join("2023/taiwan/IMG_2041.jpg"),
            "user.checksum",
            b"abc123",
        )
        .unwrap();
        Fixture { tmp }
    }

    pub fn init(&self) -> (i32, String, String) {
        spoor(&self.root(), &["init", "."])
    }

    pub fn init_quiet(&self) {
        let (code, _o, e) = self.init();
        assert_eq!(code, 0, "init failed: {e}");
    }

    pub fn scan(&self) -> (i32, String, String) {
        spoor(&self.root(), &["scan"])
    }

    pub fn status(&self) -> (i32, String, String) {
        spoor(&self.root(), &["status"])
    }

    pub fn path(&self, rel: &str) -> PathBuf {
        self.root().join(rel)
    }
}

/// Read the ledger's events table via `spoor log --json`.
pub fn events_json(root: &Path) -> Vec<serde_json::Value> {
    let (code, out, err) = spoor(root, &["log", "--json"]);
    assert_eq!(code, 0, "log failed: {err}");
    serde_json::from_str(&out).unwrap()
}

pub fn events_of_kind(root: &Path, kind: &str) -> Vec<serde_json::Value> {
    events_json(root)
        .into_iter()
        .filter(|e| e["kind"] == kind)
        .collect()
}
