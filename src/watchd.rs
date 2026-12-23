//! `spoor watch` daemon lifecycle: pidfile discipline, `--daemon` spawn,
//! `--stop`, `--status` (spec 009).

use std::fs;
use std::io::Write;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crate::error::{Error, Result};

pub const PID_FILE: &str = "watch.pid";
pub const LOG_FILE: &str = "watch.log";

fn pid_path(root: &Path) -> PathBuf {
    root.join(".spoor").join(PID_FILE)
}

fn log_path(root: &Path) -> PathBuf {
    root.join(".spoor").join(LOG_FILE)
}

/// True when `pid` is alive and looks like a `spoor watch` process.
fn watcher_alive(pid: u32) -> bool {
    let rc = unsafe { libc::kill(pid as i32, 0) };
    if rc != 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH) {
        return false;
    }
    match fs::read(format!("/proc/{pid}/cmdline")) {
        Ok(c) => {
            let s = String::from_utf8_lossy(&c);
            s.contains("watch") && (s.contains("spoor") || s.contains("cairn"))
        }
        Err(_) => rc == 0, // can't inspect — fall back to liveness
    }
}

/// Read the pidfile: `Some(pid)` if it parses.
fn read_pid(root: &Path) -> Option<u32> {
    fs::read_to_string(pid_path(root))
        .ok()
        .and_then(|s| s.trim().parse().ok())
}

/// Claim `.spoor/watch.pid` for this process. Refuses when a live watcher
/// holds it; reclaims a stale pidfile with a warning (spec 009).
pub fn claim_pidfile(root: &Path) -> Result<()> {
    let path = pid_path(root);
    for _ in 0..8 {
        match fs::OpenOptions::new().create_new(true).write(true).open(&path) {
            Ok(mut f) => {
                writeln!(f, "{}", std::process::id())?;
                return Ok(());
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                if let Some(pid) = read_pid(root) {
                    if watcher_alive(pid) {
                        return Err(Error::usage(format!(
                            "spoor watch is already running (pid {pid})"
                        )));
                    }
                    eprintln!(
                        "spoor watch: reclaiming stale pidfile (pid {pid} is dead)"
                    );
                }
                fs::remove_file(&path)?;
            }
            Err(e) => return Err(e.into()),
        }
    }
    Err(Error::usage("could not claim .spoor/watch.pid"))
}

/// Removes the pidfile on clean watcher exit.
pub struct PidGuard(PathBuf);

impl PidGuard {
    pub fn new(root: &Path) -> PidGuard {
        PidGuard(pid_path(root))
    }
}

impl Drop for PidGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

/// `spoor watch --daemon`: detach a child running the foreground loop,
/// stdio redirected to `.spoor/watch.log`.
pub fn daemonize(root: &Path, debounce_ms: u64) -> Result<i32> {
    if let Some(pid) = read_pid(root) {
        if watcher_alive(pid) {
            return Err(Error::usage(format!(
                "spoor watch is already running (pid {pid})"
            )));
        }
        eprintln!("spoor watch: removing stale pidfile (pid {pid} is dead)");
        let _ = fs::remove_file(pid_path(root));
    }
    let log = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(log_path(root))?;
    let log_err = log.try_clone()?;
    let exe = std::env::current_exe()?;
    let mut cmd = Command::new(exe);
    cmd.arg("--root")
        .arg(root)
        .arg("watch")
        .arg("--daemon-child")
        .arg("--debounce-ms")
        .arg(debounce_ms.to_string())
        .stdin(Stdio::null())
        .stdout(Stdio::from(log))
        .stderr(Stdio::from(log_err));
    // Detach into a new session so the daemon survives its parent's
    // terminal; the child writes the pidfile itself once running.
    unsafe {
        cmd.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    let child = cmd.spawn()?;
    println!("watch daemon started (pid {})", child.id());
    Ok(0)
}

/// `spoor watch --stop`: SIGTERM the daemon; the watcher flushes pending
/// pairings and removes its pidfile on exit.
pub fn stop(root: &Path, quiet: bool) -> Result<i32> {
    let Some(pid) = read_pid(root) else {
        if !quiet {
            println!("no watcher running");
        }
        return Ok(0);
    };
    if !watcher_alive(pid) {
        let _ = fs::remove_file(pid_path(root));
        if !quiet {
            println!("no watcher running (stale pidfile removed)");
        }
        return Ok(0);
    }
    unsafe { libc::kill(pid as i32, libc::SIGTERM) };
    for _ in 0..100 {
        if !watcher_alive(pid) {
            if !quiet {
                println!("watcher stopped (pid {pid})");
            }
            return Ok(0);
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    Err(Error::Io(std::io::Error::other(format!(
        "watcher pid {pid} did not stop within 5s"
    ))))
}

/// `spoor watch --status`.
pub fn status(root: &Path, json: bool) -> Result<i32> {
    let pid = read_pid(root);
    let running = pid.is_some_and(watcher_alive);
    if json {
        println!(
            "{}",
            serde_json::to_string(&serde_json::json!({
                "running": running,
                "pid": if running { pid } else { None },
            }))?
        );
    } else {
        match (running, pid) {
            (true, Some(p)) => println!("watch: running (pid {p})"),
            _ => println!("watch: not running"),
        }
    }
    Ok(if running { 0 } else { 1 })
}
