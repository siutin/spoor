//! Walker + metadata collection + hashing pipeline.
//!
//! Produces a `TreeState` — the same in-memory shape the P2 compare engine
//! will consume. Scan, manifest-ingest and ledger-read all produce it.

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use serde::Serialize;

use crate::config::{Config, CONFIG_FILE};
use crate::error::{Error, Result};
use crate::hash::{self, Chunk};
use crate::ledger::Ledger;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum EntryType {
    #[serde(rename = "file")]
    File,
    #[serde(rename = "dir")]
    Dir,
    #[serde(rename = "symlink")]
    Symlink,
    #[serde(rename = "hardlink")]
    Hardlink,
}

impl EntryType {
    pub fn as_str(&self) -> &'static str {
        match self {
            EntryType::File => "file",
            EntryType::Dir => "dir",
            EntryType::Symlink => "symlink",
            EntryType::Hardlink => "hardlink",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "file" => Some(EntryType::File),
            "dir" => Some(EntryType::Dir),
            "symlink" => Some(EntryType::Symlink),
            "hardlink" => Some(EntryType::Hardlink),
            _ => None,
        }
    }

    pub fn carries_content(&self) -> bool {
        matches!(self, EntryType::File | EntryType::Hardlink)
    }
}

/// One ledger/manifest entry. Fields mirror the `entries` table (spec 002).
#[derive(Debug, Clone)]
pub struct Entry {
    /// Relative path, '/'-separated, UTF-8; the root itself is "".
    pub path: String,
    pub etype: EntryType,
    /// Algo-tagged BLAKE3 content identity (`b3:`/`cz1:`, spec 016);
    /// None for dir/symlink.
    pub hash: Option<String>,
    /// Hashed-stream bytes (canonical length for `cz1:`); None for dir.
    pub size: Option<u64>,
    /// Unix permission bits (decimal in the manifest).
    pub mode: u32,
    pub uid: u32,
    pub gid: u32,
    /// Epoch seconds with nanosecond fraction.
    pub mtime: f64,
    /// Hint only, never authoritative.
    pub inode: Option<u64>,
    pub dev: Option<u64>,
    pub nlink: Option<u64>,
    /// Verbatim symlink target (relative/absolute/dangling all legal).
    pub link_target: Option<String>,
    /// {name: base64-value}; None if no xattrs.
    pub xattrs: Option<BTreeMap<String, String>>,
    /// Ordered FastCDC chunk hashes; None for non-files.
    pub chunks: Option<Vec<Chunk>>,
}

/// A scanned tree: bytewise-sorted entries keyed by relative path.
#[derive(Debug, Default)]
pub struct TreeState {
    pub entries: BTreeMap<String, Entry>,
}

impl TreeState {
    pub fn count_files(&self) -> usize {
        self.entries
            .values()
            .filter(|e| e.etype.carries_content())
            .count()
    }
    pub fn count_dirs(&self) -> usize {
        self.entries
            .values()
            .filter(|e| e.etype == EntryType::Dir)
            .count()
    }
    pub fn total_bytes(&self) -> u64 {
        self.entries.values().filter_map(|e| e.size).sum()
    }
}

/// Non-fatal problems encountered while walking (unreadable dirs, non-UTF-8
/// paths, vanished files). Surfaced in the scan summary and on stderr.
pub struct ScanOutput {
    pub state: TreeState,
    pub warnings: Vec<String>,
}

/// Full paranoid scan: walk the tree, collect all metadata, then fully
/// rehash every file's content (no mtime shortcut, locked decision #4).
/// Content of each (dev, inode) is hashed once per scan.
pub fn scan_tree(root: &Path, cfg: &Config, jobs: usize) -> Result<ScanOutput> {
    let mut state = TreeState::default();
    let mut warnings = Vec::new();

    // The root itself is the empty-string dir entry (spec 002).
    let root_md = fs::symlink_metadata(root)?;
    state.entries.insert(String::new(), dir_entry("", &root_md));

    let mut meta_by_rel: Vec<(String, fs::Metadata)> = Vec::new();

    let walker = crate::ignore::build_walker(root, &cfg.ignore)?;
    for item in walker {
        let dent = match item {
            Ok(d) => d,
            Err(e) => {
                warnings.push(format!("walk: {e}"));
                continue;
            }
        };
        let abs = dent.path();
        let Ok(rel) = abs.strip_prefix(root) else {
            continue;
        };
        if rel.as_os_str().is_empty() {
            continue; // root already recorded
        }
        let Some(rel_str) = rel_to_string(rel) else {
            warnings.push(format!("skipping non-UTF-8 path {}", abs.display()));
            continue;
        };
        let md = match fs::symlink_metadata(abs) {
            Ok(m) => m,
            Err(e) => {
                warnings.push(format!("stat {}: {e}", rel_str));
                continue;
            }
        };
        let ft = md.file_type();
        if ft.is_symlink() {
            let target = match fs::read_link(abs) {
                Ok(t) => match t.into_os_string().into_string() {
                    Ok(s) => s,
                    Err(os) => {
                        warnings.push(format!(
                            "non-UTF-8 link target at {rel_str}; recorded lossy"
                        ));
                        os.to_string_lossy().into_owned()
                    }
                },
                Err(e) => {
                    warnings.push(format!("readlink {rel_str}: {e}"));
                    continue;
                }
            };
            state.entries.insert(
                rel_str.clone(),
                Entry {
                    path: rel_str.clone(),
                    etype: EntryType::Symlink,
                    hash: None,
                    size: Some(md.len()),
                    mode: md.mode() & 0o7777,
                    uid: md.uid(),
                    gid: md.gid(),
                    mtime: mtime_f64(&md),
                    inode: Some(md.ino()),
                    dev: Some(md.dev()),
                    nlink: Some(md.nlink()),
                    link_target: Some(target),
                    xattrs: read_xattrs(abs, &rel_str, &mut warnings),
                    chunks: None,
                },
            );
        } else if ft.is_dir() {
            let mut e = dir_entry(&rel_str, &md);
            e.xattrs = read_xattrs(abs, &rel_str, &mut warnings);
            state.entries.insert(rel_str, e);
        } else if ft.is_file() {
            meta_by_rel.push((rel_str, md));
        } else {
            // fifos, sockets, devices: not ledger entry types; warn and skip.
            warnings.push(format!("skipping special file {rel_str}"));
        }
    }

    // Group regular files by (dev, inode) so each inode's content is hashed
    // exactly once per scan; all members share the digest.
    let mut groups: BTreeMap<(u64, u64), Vec<String>> = BTreeMap::new();
    for (rel, md) in &meta_by_rel {
        groups
            .entry((md.dev(), md.ino()))
            .or_default()
            .push(rel.clone());
    }

    let unique: Vec<(u64, u64, PathBuf)> = groups
        .iter()
        .map(|((dev, ino), members)| (*dev, *ino, root.join(&members[0])))
        .collect();
    let digests = hash_all(&unique, jobs, cfg.canonical_max_size);
    let mut digest_by_key: BTreeMap<(u64, u64), hash::FileDigest> = BTreeMap::new();
    for (dev, ino, res) in digests {
        match res {
            Ok(d) => {
                digest_by_key.insert((dev, ino), d);
            }
            Err(msg) => warnings.push(format!("hash {ino}: {msg}")),
        }
    }

    for (rel, md) in meta_by_rel {
        let key = (md.dev(), md.ino());
        let members = &groups[&key];
        // Within a shared-inode group the bytewise-first path is the canonical
        // "file"; the rest are recorded as "hardlink" (spec 002 note).
        let canonical = members.iter().min().unwrap();
        let is_hardlink = members.len() > 1 && *canonical != rel;
        let Some(digest) = digest_by_key.get(&key) else {
            continue; // hash failed; warning already recorded
        };
        state.entries.insert(
            rel.clone(),
            Entry {
                path: rel.clone(),
                etype: if is_hardlink {
                    EntryType::Hardlink
                } else {
                    EntryType::File
                },
                hash: Some(digest.hash.clone()),
                size: Some(digest.size),
                mode: md.mode() & 0o7777,
                uid: md.uid(),
                gid: md.gid(),
                mtime: mtime_f64(&md),
                inode: Some(md.ino()),
                dev: Some(md.dev()),
                nlink: Some(md.nlink()),
                link_target: None,
                xattrs: read_xattrs(root.join(&rel).as_path(), &rel, &mut warnings),
                chunks: Some(digest.chunks.clone()),
            },
        );
    }

    Ok(ScanOutput { state, warnings })
}

fn hash_all(
    items: &[(u64, u64, PathBuf)],
    jobs: usize,
    canonical_max_size: u64,
) -> Vec<(u64, u64, std::result::Result<hash::FileDigest, String>)> {
    use rayon::prelude::*;
    let work = || {
        items
            .par_iter()
            .map(|(dev, ino, p)| {
                (
                    *dev,
                    *ino,
                    hash::hash_file(p, canonical_max_size).map_err(|e| e.to_string()),
                )
            })
            .collect()
    };
    if jobs > 0 && jobs != rayon::current_num_threads() {
        match rayon::ThreadPoolBuilder::new()
            .num_threads(jobs)
            .build()
        {
            Ok(pool) => pool.install(work),
            Err(_) => work(),
        }
    } else {
        work()
    }
}

fn dir_entry(path: &str, md: &fs::Metadata) -> Entry {
    Entry {
        path: path.to_string(),
        etype: EntryType::Dir,
        hash: None,
        size: None,
        mode: md.mode() & 0o7777,
        uid: md.uid(),
        gid: md.gid(),
        mtime: mtime_f64(md),
        inode: Some(md.ino()),
        dev: Some(md.dev()),
        nlink: Some(md.nlink()),
        link_target: None,
        xattrs: None,
        chunks: None,
    }
}

fn mtime_f64(md: &fs::Metadata) -> f64 {
    md.mtime() as f64 + md.mtime_nsec() as f64 * 1e-9
}

/// '/'-separated UTF-8 relative path, or None for non-UTF-8.
fn rel_to_string(rel: &Path) -> Option<String> {
    let mut parts = Vec::new();
    for c in rel.components() {
        parts.push(c.as_os_str().to_str()?.to_string());
    }
    Some(parts.join("/"))
}

fn read_xattrs(
    abs: &Path,
    rel: &str,
    warnings: &mut Vec<String>,
) -> Option<BTreeMap<String, String>> {
    let names = match xattr::list(abs) {
        Ok(it) => it,
        Err(e) => {
            warnings.push(format!("list xattrs {rel}: {e}"));
            return None;
        }
    };
    let mut map = BTreeMap::new();
    for name in names {
        let Some(name_str) = name.to_str() else {
            warnings.push(format!("skipping non-UTF-8 xattr name on {rel}"));
            continue;
        };
        match xattr::get(abs, &name) {
            Ok(Some(v)) => {
                map.insert(name_str.to_string(), b64_encode(&v));
            }
            Ok(None) => {}
            Err(e) => warnings.push(format!("get xattr {name_str} on {rel}: {e}")),
        }
    }
    if map.is_empty() {
        None
    } else {
        Some(map)
    }
}

/// Standard base64 (RFC 4648), no padding characters omitted — kept tiny and
/// dependency-free since it is the only place we need b64.
pub fn b64_encode(data: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b = [
            chunk[0],
            *chunk.get(1).unwrap_or(&0),
            *chunk.get(2).unwrap_or(&0),
        ];
        let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        out.push(T[(n >> 18) as usize & 63] as char);
        out.push(T[(n >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 {
            T[(n >> 6) as usize & 63] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            T[n as usize & 63] as char
        } else {
            '='
        });
    }
    out
}

// ---------- `init`, `scan`, `status` command bodies ----------

pub struct ScanOpts {
    pub jobs: usize,
    pub json: bool,
    pub quiet: bool,
    pub exit_code: bool,
    pub rebuild: bool,
    /// `-m` — the owner's annotation recorded with this scan (spec 020).
    pub message: Option<String>,
}

/// What a recorded scan left behind: its row id, lane, counts, applied
/// changes, and non-fatal warnings (including a failed checkpoint write).
pub struct ScanRun {
    pub scan_id: i64,
    /// The lane the scan recorded onto (spec 019).
    pub branch: String,
    /// The message stored on the row (spec 020).
    pub message: Option<String>,
    pub files: i64,
    pub dirs: i64,
    pub bytes: i64,
    pub changes: Vec<crate::reconcile_scan::Change>,
    pub warnings: Vec<String>,
}

/// What kind of scan row to write: its `trigger` tag, the optional
/// event-diff `event_base` (merge windows diff main-tip → tree-now,
/// spec 019), and the owner's `message` annotation (spec 020).
pub struct ScanRequest<'a> {
    pub trigger: &'a str,
    pub event_base: Option<&'a TreeState>,
    pub message: Option<&'a str>,
}

/// The shared scan body: begin → scan_tree → apply_scan → finish →
/// checkpoint. Records onto the ledger's current lane (spec 019) — a
/// `merge` trigger is just an ordinary scan taken after switching to main,
/// with `event_base` carrying the main-tip state the merge window diffs
/// against.
pub fn run_scan(
    root: &Path,
    cfg: &Config,
    ledger: &Ledger,
    jobs: usize,
    quiet: bool,
    req: &ScanRequest<'_>,
) -> Result<ScanRun> {
    let branch = ledger.current_branch()?;
    let scan_id = ledger.begin_scan(req.trigger, &branch)?;
    let out = match scan_tree(root, cfg, jobs) {
        Ok(o) => o,
        Err(e) => {
            let _ = ledger.finish_scan(scan_id, 0, 0, 0, "interrupted");
            return Err(e);
        }
    };
    if !quiet {
        for w in &out.warnings {
            eprintln!("warning: {w}");
        }
    }
    let changes = match ledger.apply_scan(
        &out.state,
        scan_id,
        "scan",
        cfg.similarity_threshold,
        req.event_base,
    ) {
        Ok(c) => c,
        Err(e) => {
            let _ = ledger.finish_scan(scan_id, 0, 0, 0, "interrupted");
            return Err(e);
        }
    };
    ledger.finish_scan(
        scan_id,
        out.state.count_files() as i64,
        out.state.count_dirs() as i64,
        out.state.total_bytes() as i64,
        "ok",
    )?;
    // The message is an annotation on the row, not observational data —
    // written after the scan commits so an interrupted scan keeps none.
    if let Some(m) = req.message {
        ledger.set_message(scan_id, Some(m))?;
    }
    // Checkpoint after the ledger transaction commits (spec 010); failure
    // is a warning, never a scan failure.
    let mut warnings = out.warnings;
    if let Err(e) = crate::checkpoint::write(root, scan_id, req.trigger, &out.state) {
        let w = format!("checkpoint write failed: {e}");
        if !quiet {
            eprintln!("warning: {w}");
        }
        warnings.push(w);
    }
    Ok(ScanRun {
        scan_id,
        branch,
        message: req.message.filter(|m| !m.is_empty()).map(str::to_string),
        files: out.state.count_files() as i64,
        dirs: out.state.count_dirs() as i64,
        bytes: out.state.total_bytes() as i64,
        changes,
        warnings,
    })
}

/// `spoor init [path] [--force]`
pub fn cmd_init(path: &Path, force: bool) -> Result<i32> {
    let root = path.canonicalize().map_err(|e| {
        Error::usage(format!("init path {}: {e}", path.display()))
    })?;
    crate::ledger::migrate_state_dir(&root)?;
    let state_dir = root.join(".spoor");
    if state_dir.exists() {
        if !force {
            return Err(Error::usage(format!(
                "{} already exists (use --force to re-initialize)",
                state_dir.display()
            )));
        }
        eprintln!("re-initializing {}; preserving journal/ and quarantine/", state_dir.display());
        // Remove ledger + config, keep journal/ and quarantine/.
        let _ = fs::remove_file(state_dir.join("ledger.sqlite"));
        let _ = fs::remove_file(state_dir.join("ledger.sqlite-wal"));
        let _ = fs::remove_file(state_dir.join("ledger.sqlite-shm"));
    } else {
        fs::create_dir_all(&state_dir)?;
    }
    fs::create_dir_all(state_dir.join("quarantine"))?;
    fs::create_dir_all(state_dir.join("journal"))?;
    let cfg_path = state_dir.join(CONFIG_FILE);
    if !cfg_path.exists() {
        fs::write(&cfg_path, crate::config::DEFAULT_CONFIG_TOML)?;
    }
    let cfg = Config::load(&state_dir)?;
    let ledger = Ledger::create(&root)?;
    let scan_id = ledger.begin_scan("init", &ledger.current_branch()?)?;
    let out = scan_tree(&root, &cfg, 0)?;
    for w in &out.warnings {
        eprintln!("warning: {w}");
    }
    let changes = ledger.apply_scan(&out.state, scan_id, "scan", cfg.similarity_threshold, None)?;
    ledger.finish_scan(
        scan_id,
        out.state.count_files() as i64,
        out.state.count_dirs() as i64,
        out.state.total_bytes() as i64,
        "ok",
    )?;
    // Checkpoint after the ledger transaction commits (spec 010); failure
    // is a warning, never an init failure.
    if let Err(e) = crate::checkpoint::write(&root, scan_id, "init", &out.state) {
        eprintln!("warning: checkpoint write failed: {e}");
    }
    let c = crate::reconcile_scan::summarize(&changes);
    println!(
        "initialized {} — {} entries recorded ({} files, {} dirs, {} bytes)",
        state_dir.display(),
        out.state.entries.len(),
        out.state.count_files(),
        out.state.count_dirs(),
        out.state.total_bytes()
    );
    if !c.is_empty() {
        println!("events: {}", c.describe());
    }
    Ok(0)
}

/// `spoor scan [--exit-code] [--rebuild] [-m MSG]`
pub fn cmd_scan(root: &Path, opts: &ScanOpts) -> Result<i32> {
    if opts.rebuild {
        rebuild_ledger(root)?;
    }
    let state_dir = root.join(".spoor");
    let cfg = Config::load(&state_dir)?;
    let ledger = Ledger::open(root)?;
    let run = run_scan(
        root,
        &cfg,
        &ledger,
        opts.jobs,
        opts.quiet,
        &ScanRequest {
            trigger: "scan",
            event_base: None,
            message: opts.message.as_deref(),
        },
    )?;
    let summary = crate::reconcile_scan::summarize(&run.changes);
    if opts.json {
        let mut o = serde_json::json!({
            "scan_id": run.scan_id,
            "files": run.files,
            "dirs": run.dirs,
            "bytes": run.bytes,
            "warnings": run.warnings,
            "summary": summary.to_json(),
            "events": run.changes.iter().map(|c| c.to_json(Some(run.scan_id))).collect::<Vec<_>>(),
        });
        // Zero-friction (spec 019): the lane key only exists off main.
        if run.branch != crate::ledger::MAIN_BRANCH {
            o["branch"] = serde_json::json!(run.branch);
        }
        // Spec 020: the message key exists only when set — same rule.
        if let Some(m) = &run.message {
            o["message"] = serde_json::json!(m);
        }
        println!("{}", serde_json::to_string(&o)?);
    } else if !opts.quiet {
        println!(
            "scan {}: {} files, {} dirs, {} bytes",
            run.scan_id, run.files, run.dirs, run.bytes
        );
        println!("churn: {}", summary.describe());
        if run.branch != crate::ledger::MAIN_BRANCH {
            println!("on branch '{}'", run.branch);
        }
        if let Some(m) = &run.message {
            println!("note: {m}");
        }
    }
    if opts.exit_code && !summary.is_empty() {
        return Ok(1);
    }
    Ok(0)
}

/// `spoor note <scan> [-m MSG]` — the annotation layer (spec 020). With
/// `-m` the message is set/replaced verbatim ("" clears to NULL); without
/// it the current message prints verbatim. `<scan>` resolves like
/// timeline's --since/--until (scan id, or a date prefix → nearest scan).
/// Never interactive.
pub fn cmd_note(root: &Path, arg: &str, message: Option<&str>, json: bool) -> Result<i32> {
    let ledger = Ledger::open(root)?;
    let scans = ledger.query_scans()?;
    let id = crate::timeline::resolve_bound(&scans, Some(arg), "note")?
        .expect("resolve_bound always resolves a provided arg");
    let row = ledger
        .scan_row(id)?
        .ok_or_else(|| Error::usage(format!("note: no scan {id}")))?;
    match message {
        Some(m) => {
            let m = if m.is_empty() { None } else { Some(m) };
            ledger.set_message(row.id, m)?;
            if json {
                println!(
                    "{}",
                    serde_json::to_string(&serde_json::json!({
                        "scan_id": row.id,
                        "message": m,
                    }))?
                );
            } else {
                match m {
                    Some(m) => println!("{m}"),
                    None => println!("cleared note on scan {}", row.id),
                }
            }
        }
        None => {
            if json {
                let mut o = serde_json::json!({ "scan_id": row.id });
                if let Some(m) = &row.message {
                    o["message"] = serde_json::json!(m);
                }
                println!("{}", serde_json::to_string(&o)?);
            } else if let Some(m) = &row.message {
                println!("{m}");
            }
        }
    }
    Ok(0)
}

/// `spoor status` — read-only: diff the live tree against the ledger
/// without writing anything (no scan row, no events).
pub fn cmd_status(root: &Path, jobs: usize, json: bool, quiet: bool) -> Result<i32> {
    let state_dir = root.join(".spoor");
    let cfg = Config::load(&state_dir)?;
    let ledger = Ledger::open(root)?;
    let prev = ledger.load_entries()?;
    let out = scan_tree(root, &cfg, jobs)?;
    if !quiet {
        for w in &out.warnings {
            eprintln!("warning: {w}");
        }
    }
    let watch = ledger.pending_watch_moves()?;
    let forced = crate::reconcile_scan::compose_watch_pairs(&watch, &out.state);
    let changes = crate::reconcile_scan::reconcile_watch(
        &prev,
        &out.state,
        &forced,
        cfg.similarity_threshold,
    );
    let summary = crate::reconcile_scan::summarize(&changes);
    // Lane context (spec 019): off main, say where we are and how far the
    // lane has drifted from its fork point.
    let branch = ledger.current_branch()?;
    let lane_ctx = if branch == crate::ledger::MAIN_BRANCH {
        None
    } else {
        let n = ledger.lane_scans(&branch)?.len();
        let base = ledger
            .branch_row(&branch)?
            .and_then(|r| r.base_scan);
        Some((branch.clone(), n, base))
    };
    if json {
        let mut o = serde_json::json!({
            "files": out.state.count_files(),
            "dirs": out.state.count_dirs(),
            "bytes": out.state.total_bytes(),
            "warnings": out.warnings,
            "summary": summary.to_json(),
            "changes": changes.iter().map(|c| c.to_json(None)).collect::<Vec<_>>(),
        });
        if let Some((name, n, base)) = &lane_ctx {
            o["branch"] = serde_json::json!({
                "name": name, "scans": n, "base_scan": base,
            });
        }
        println!("{}", serde_json::to_string(&o)?);
    } else {
        if let Some((name, n, base)) = &lane_ctx {
            match base {
                Some(b) => println!("on branch '{name}' — {n} scans since branching from scan {b}"),
                None => println!("on branch '{name}' — {n} scans since branching"),
            }
        }
        if changes.is_empty() {
            println!("clean — tree matches ledger ({} files, {} dirs)",
                out.state.count_files(), out.state.count_dirs());
        } else {
            println!("{} changes pending:", changes.len());
            for c in &changes {
                println!("  {}", c.describe());
            }
            println!("summary: {}", summary.describe());
        }
    }
    if summary.is_empty() {
        Ok(0)
    } else {
        Ok(1)
    }
}

/// `spoor scan --rebuild`: move a corrupt/unwanted ledger aside and rebuild
/// from a fresh scan. Event history is lost; current state is rebuilt.
fn rebuild_ledger(root: &Path) -> Result<()> {
    let state_dir = root.join(".spoor");
    if !state_dir.is_dir() {
        return Err(Error::usage(format!(
            "not a spoor root: {} has no .spoor/",
            root.display()
        )));
    }
    let ledger_file = state_dir.join("ledger.sqlite");
    if ledger_file.exists() {
        let ts = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let bak = state_dir.join(format!("ledger.sqlite.rebuilt-{ts}"));
        fs::rename(&ledger_file, &bak)?;
        let _ = fs::remove_file(state_dir.join("ledger.sqlite-wal"));
        let _ = fs::remove_file(state_dir.join("ledger.sqlite-shm"));
        eprintln!("old ledger moved to {}", bak.display());
    }
    // Recreate schema before the scan proceeds.
    let _ledger = Ledger::create(root)?;
    Ok(())
}
