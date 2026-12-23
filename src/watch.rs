//! `spoor watch` — the inotify recorder (spec 009).
//!
//! The watcher *refines attribution, never replaces scanning*. Its only
//! products are exact `move` events written to `events` (`source='watch'`,
//! `scan_id` NULL until a scan consumes them) and a dirty-paths hints
//! journal at `.spoor/watch-hints.jsonl`. It never hashes content and
//! never writes `entries` — scan remains the sole authority on tree state.

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::io::Write;
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use inotify::{EventMask, Inotify, WatchMask};
use serde_json::json;

use crate::config::Config;
use crate::error::Result;
use crate::ledger::{now_f64, Ledger};

use crate::watchd;

pub const HINTS_FILE: &str = "watch-hints.jsonl";

static SHUTDOWN: AtomicBool = AtomicBool::new(false);

unsafe extern "C" fn handle_signal(_sig: i32) {
    SHUTDOWN.store(true, Ordering::SeqCst);
}

fn install_signal_handlers() {
    unsafe {
        libc::signal(libc::SIGTERM, handle_signal as *const () as usize);
        libc::signal(libc::SIGINT, handle_signal as *const () as usize);
    }
}

/// `spoor watch` dispatch (foreground | --daemon | --stop | --status).
pub fn cmd_watch(
    root: &Path,
    daemon: bool,
    stop: bool,
    status: bool,
    debounce_ms: u64,
    json: bool,
    quiet: bool,
) -> Result<i32> {
    if stop {
        return watchd::stop(root, quiet);
    }
    if status {
        return watchd::status(root, json);
    }
    if daemon {
        return watchd::daemonize(root, debounce_ms);
    }
    run(root, Duration::from_millis(debounce_ms))
}

const WATCH_MASK: WatchMask = WatchMask::CREATE
    .union(WatchMask::DELETE)
    .union(WatchMask::MOVED_FROM)
    .union(WatchMask::MOVED_TO)
    .union(WatchMask::CLOSE_WRITE)
    .union(WatchMask::MODIFY)
    .union(WatchMask::ATTRIB)
    .union(WatchMask::DELETE_SELF)
    .union(WatchMask::MOVE_SELF)
    .union(WatchMask::ONLYDIR);

/// A pending IN_MOVED_FROM awaiting its IN_MOVED_TO cookie pair.
struct PendingFrom {
    at: Instant,
    ts: f64,
    path: String,
    is_dir: bool,
}

/// Append-only `.spoor/watch-hints.jsonl` writer.
struct HintJournal {
    file: fs::File,
    unreliable: bool,
    /// (kind, path) pairs already written this run — keeps modify/attrib
    /// storms from flooding the journal.
    emitted: HashSet<(String, String)>,
}

impl HintJournal {
    fn open(state_dir: &Path) -> Result<HintJournal> {
        let file = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(state_dir.join(HINTS_FILE))?;
        Ok(HintJournal {
            file,
            unreliable: false,
            emitted: HashSet::new(),
        })
    }

    fn write(&mut self, mut v: serde_json::Value) {
        if self.unreliable && v.get("reliable").is_none() {
            v["reliable"] = json!(false);
        }
        if let Ok(line) = serde_json::to_string(&v) {
            let _ = self.file.write_all(line.as_bytes());
            let _ = self.file.write_all(b"\n");
            let _ = self.file.flush();
        }
    }

    /// A per-(kind,path)-deduplicated hint.
    fn hint(&mut self, kind: &str, path: &str, extra: serde_json::Value) {
        if !self.emitted.insert((kind.to_string(), path.to_string())) {
            return;
        }
        let mut v = json!({"kind": kind, "path": path, "ts": now_f64()});
        if let Some(obj) = extra.as_object() {
            for (k, x) in obj {
                v[k] = x.clone();
            }
        }
        self.write(v);
    }
}

struct Watcher {
    inotify: Inotify,
    /// wd -> relative dir path ("" = tree root).
    wd_to_path: BTreeMap<i32, String>,
    pending: BTreeMap<u32, PendingFrom>,
    hints: HintJournal,
    ledger: Ledger,
    root: PathBuf,
    matcher: ignore::gitignore::Gitignore,
}

impl Watcher {
    fn ignored(&self, rel: &str, is_dir: bool) -> bool {
        rel == ".spoor"
            || rel.starts_with(".spoor/")
            || rel == ".cairn"
            || rel.starts_with(".cairn/")
            || self.matcher.matched(rel, is_dir).is_ignore()
    }

    /// Register a dir + all its (non-ignored) subdirs.
    fn register_subtree(&mut self, abs: &Path, rel: &str) -> Result<()> {
        let wd = self
            .inotify
            .watches()
            .add(abs, WATCH_MASK)?
            .get_watch_descriptor_id();
        self.wd_to_path.insert(wd, rel.to_string());
        let Ok(rd) = fs::read_dir(abs) else { return Ok(()) };
        for dent in rd.flatten() {
            let Ok(ft) = dent.file_type() else { continue };
            if !ft.is_dir() {
                continue; // symlinks to dirs are not followed (scan parity)
            }
            let name = dent.file_name();
            let Some(name) = name.to_str() else { continue };
            let child_rel = if rel.is_empty() {
                name.to_string()
            } else {
                format!("{rel}/{name}")
            };
            if self.ignored(&child_rel, true) {
                continue;
            }
            self.register_subtree(&dent.path(), &child_rel)?;
        }
        Ok(())
    }

    /// A moved dir keeps its existing watches — only the recorded paths
    /// must be re-resolved (spec 009).
    fn remap_dir_paths(&mut self, from: &str, to: &str) {
        for p in self.wd_to_path.values_mut() {
            if *p == from {
                *p = to.to_string();
            } else if let Some(rest) = p.strip_prefix(&format!("{from}/")) {
                *p = format!("{to}/{rest}");
            }
        }
    }

    fn handle_overflow(&mut self) {
        self.hints.unreliable = true;
        self.hints.write(json!({
            "kind": "overflow",
            "ts": now_f64(),
            "reliable": false,
            "note": "inotify queue overflow: events were lost between this point and the last hint"
        }));
        eprintln!(
            "spoor watch: inotify queue overflow — events were LOST; \
             hints from here on are unreliable. Run `spoor scan` for correct attribution."
        );
    }

    fn paired_move(&mut self, cookie: u32, p: PendingFrom, to: &str) {
        if p.is_dir {
            self.remap_dir_paths(&p.path, to);
        }
        if self.ignored(&p.path, p.is_dir) || self.ignored(to, p.is_dir) {
            return;
        }
        self.hints.write(json!({
            "kind": "move",
            "from": p.path,
            "to": to,
            "ts": p.ts,
        }));
        let ts_ns = (p.ts * 1e9) as i64;
        if let Err(e) = self.ledger.insert_watch_move(
            p.ts,
            &p.path,
            to,
            &json!({"cookie": cookie, "is_dir": p.is_dir, "ts_ns": ts_ns}),
        ) {
            eprintln!("spoor watch: could not record move {to}: {e}");
        }
    }

    fn expire_pending(&mut self, deadline: Instant) {
        let expired: Vec<u32> = self
            .pending
            .iter()
            .filter(|(_, p)| p.at < deadline)
            .map(|(c, _)| *c)
            .collect();
        for c in expired {
            if let Some(p) = self.pending.remove(&c) {
                // Unpaired FROM = delete-hint (moved out of the tree).
                self.hints
                    .hint("delete", &p.path, json!({"unpaired_move_from": true}));
            }
        }
    }

    fn event_path(&self, wd: i32, name: Option<&std::ffi::OsStr>) -> Option<String> {
        let parent = self.wd_to_path.get(&wd)?;
        Some(match name {
            Some(n) => {
                let s = String::from_utf8_lossy(n.as_bytes());
                if parent.is_empty() {
                    s.into_owned()
                } else {
                    format!("{parent}/{s}")
                }
            }
            None => parent.clone(),
        })
    }

    fn process(&mut self, ev: &inotify::EventOwned, debounce: Duration) {
        let wd = ev.wd.get_watch_descriptor_id();
        let mask = ev.mask;

        if mask.contains(EventMask::Q_OVERFLOW) {
            self.handle_overflow();
            return;
        }
        if mask.contains(EventMask::IGNORED) {
            self.wd_to_path.remove(&wd);
            return;
        }
        let is_dir = mask.contains(EventMask::ISDIR);
        let Some(rel) = self.event_path(wd, ev.name.as_deref()) else {
            return;
        };

        if mask.contains(EventMask::MOVED_FROM) {
            self.pending.insert(
                ev.cookie,
                PendingFrom {
                    at: Instant::now() + debounce,
                    ts: now_f64(),
                    path: rel,
                    is_dir,
                },
            );
            return;
        }
        if mask.contains(EventMask::MOVED_TO) {
            match self.pending.remove(&ev.cookie) {
                Some(p) => self.paired_move(ev.cookie, p, &rel),
                // Unpaired TO = create-hint (moved in from outside).
                None => self
                    .hints
                    .hint("create", &rel, json!({"unpaired_move_to": true})),
            }
            return;
        }
        if mask.contains(EventMask::DELETE_SELF) {
            // Watch is auto-removed; IGNORED follows. If the root went,
            // there is nothing left to watch.
            self.wd_to_path.remove(&wd);
            if rel.is_empty() {
                self.hints.write(json!({
                    "kind": "root_deleted", "ts": now_f64()
                }));
                eprintln!("spoor watch: tree root was deleted — stopping");
                SHUTDOWN.store(true, Ordering::SeqCst);
            }
            return;
        }
        if self.ignored(&rel, is_dir) {
            return;
        }
        if mask.contains(EventMask::CREATE) {
            self.hints.hint("create", &rel, json!({"is_dir": is_dir}));
            if is_dir {
                let abs = self.root.join(&rel);
                if let Err(e) = self.register_subtree(&abs, &rel) {
                    eprintln!("spoor watch: could not watch new dir {rel}: {e}");
                }
            }
        } else if mask.contains(EventMask::DELETE) {
            self.hints.hint("delete", &rel, json!({"is_dir": is_dir}));
        } else if mask.intersects(EventMask::CLOSE_WRITE | EventMask::MODIFY) {
            self.hints.hint("modify", &rel, json!({}));
        } else if mask.contains(EventMask::ATTRIB) {
            self.hints.hint("attrib", &rel, json!({}));
        } else if mask.contains(EventMask::MOVE_SELF) && rel.is_empty() {
            // Root moved without our watching its parent: recorded paths
            // stay valid (they are relative) but flag it for the user.
            self.hints.write(json!({
                "kind": "root_moved", "ts": now_f64()
            }));
        }
    }
}

/// Foreground watch loop: register all dirs, record until SIGTERM/SIGINT.
/// Used directly and as the daemon child's entry point.
pub fn run(root: &Path, debounce: Duration) -> Result<i32> {
    watchd::claim_pidfile(root)?;
    let _guard = watchd::PidGuard::new(root);

    let state_dir = root.join(".spoor");
    let cfg = Config::load(&state_dir)?;
    let ledger = Ledger::open(root)?;

    let mut globs = cfg.ignore.clone();
    globs.extend(cfg.watcher.excludes.iter().cloned());
    let matcher = crate::ignore::build_matcher(root, &globs)?;

    let mut hints = HintJournal::open(&state_dir)?;
    hints.write(json!({
        "kind": "start",
        "ts": now_f64(),
        "pid": std::process::id(),
    }));

    let inotify = Inotify::init()?;
    let mut w = Watcher {
        inotify,
        wd_to_path: BTreeMap::new(),
        pending: BTreeMap::new(),
        hints,
        ledger,
        root: root.to_path_buf(),
        matcher,
    };
    w.register_subtree(root, "")?;
    install_signal_handlers();

    if std::env::var_os("CAIRN_WATCH_FAKE_OVERFLOW").is_some() {
        // Test hook: simulate an IN_Q_OVERFLOW at startup.
        w.handle_overflow();
    }

    let fd = w.inotify.as_raw_fd();
    let mut buf = vec![0u8; 64 * 1024];
    let mut warned_dirs = false;
    loop {
        if SHUTDOWN.load(Ordering::SeqCst) {
            break;
        }
        let mut pfd = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        let rc = unsafe { libc::poll(&mut pfd, 1, 20) };
        if rc < 0 {
            let e = std::io::Error::last_os_error();
            if e.raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            return Err(e.into());
        }
        if rc > 0 && pfd.revents & libc::POLLIN != 0 {
            match w.inotify.read_events(&mut buf) {
                Ok(events) => {
                    let owned: Vec<inotify::EventOwned> =
                        events.map(|e| e.to_owned()).collect();
                    for ev in &owned {
                        w.process(ev, debounce);
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e.into()),
            }
        }
        w.expire_pending(Instant::now());
        if !warned_dirs {
            eprintln!("spoor watch: watching {} directories", w.wd_to_path.len());
            warned_dirs = true;
        }
    }

    // Shutdown: flush whatever pairing remains (spec 009) then stop.
    for (_, p) in std::mem::take(&mut w.pending) {
        w.hints
            .hint("delete", &p.path, json!({"unpaired_move_from": true}));
    }
    w.hints.write(json!({
        "kind": "stop",
        "ts": now_f64(),
    }));
    Ok(0)
}
