//! Source auto-detection and adapters (specs 001/003).
//!
//! Every `<source>` form resolves to a `SourceRef`; `adapt` normalizes it to
//! a `TreeState` plus flags the compare engine needs. Producing the state
//! may read files and (for foreign archives) populate the ingest cache —
//! nothing else is written.

use std::path::{Path, PathBuf};

use crate::error::{Error, Result};
use crate::scan::{self, TreeState};

/// A resolved source argument (detection per spec 001's order).
#[derive(Debug)]
pub enum SourceRef {
    /// `ledger:<path>` — explicitly the `.spoor` ledger of `path`.
    Ledger(PathBuf),
    /// An existing directory (live tree).
    Dir(PathBuf),
    /// A bare manifest file — compare-only, no content access.
    Manifest(PathBuf),
    /// A scan checkpoint — a zstd-compressed bare manifest under
    /// `.spoor/checkpoints/`; compare-only like a bare manifest (spec 010).
    Checkpoint(PathBuf),
    /// An archive file (spoor-stamped or foreign).
    Archive(PathBuf, ArchiveKind),
    /// A Drive-style split export — `stem-seq-001.zip` plus contiguous
    /// `-002.zip`… siblings — treated as ONE logical zip archive whose
    /// member set is the disjoint union of the parts' (spec 011 F4).
    ArchiveGroup(Vec<PathBuf>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArchiveKind {
    TarZst,
    Tar,
    TarGz,
    Zip,
}

/// `~` / `~/path` expands to `$HOME` when set; anything else (including a
/// bare `~` with no HOME) is left literal so it errors like a bad path.
fn expand_user(source: &str) -> PathBuf {
    let home = || std::env::var_os("HOME").map(PathBuf::from);
    if source == "~" {
        return home().unwrap_or_else(|| PathBuf::from(source));
    }
    if let Some(rest) = source.strip_prefix("~/")
        && let Some(home) = home()
    {
        return home.join(rest);
    }
    PathBuf::from(source)
}

/// Detection order: `ledger:`/`checkpoint:` scheme → existing dir → manifest
/// file → archive extension → error.
///
/// User-typed paths resolve against the invocation cwd (the process start
/// directory — `~` expands first); only `checkpoint:` resolution keys off
/// the ledger `root`, per spec 010.
///
/// `allow_multipart` enables Drive split-export grouping on zip sources
/// (`--no-multipart` disables it).
pub fn resolve(root: &Path, source: &str, allow_multipart: bool) -> Result<SourceRef> {
    let cwd = std::env::current_dir()?;
    if let Some(p) = source.strip_prefix("ledger:") {
        let p = expand_user(p);
        return Ok(SourceRef::Ledger(if p.is_absolute() {
            p
        } else {
            cwd.join(p)
        }));
    }
    if let Some(arg) = source.strip_prefix("checkpoint:") {
        return Ok(SourceRef::Checkpoint(crate::checkpoint::resolve(root, arg)?));
    }
    let p = expand_user(source);
    let path = if p.is_absolute() { p } else { cwd.join(p) };
    if path.is_dir() {
        return Ok(SourceRef::Dir(path));
    }
    if !path.exists() {
        return Err(Error::usage(format!("source not found: {source}")));
    }
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    if name.ends_with(".manifest.json") || name == "manifest.json" {
        return Ok(SourceRef::Manifest(path));
    }
    let kind = if name.ends_with(".tar.zst") || name.ends_with(".tar.zstd") {
        ArchiveKind::TarZst
    } else if name.ends_with(".tar.gz") || name.ends_with(".tgz") {
        ArchiveKind::TarGz
    } else if name.ends_with(".tar") {
        ArchiveKind::Tar
    } else if name.ends_with(".zip") {
        ArchiveKind::Zip
    } else {
        return Err(Error::usage(format!(
            "unrecognized source {source:?} (dir, .tar.zst/.tar/.tar.gz/.zip, \
             .manifest.json, ledger:<path>, or checkpoint:<ref>)"
        )));
    };
    if kind == ArchiveKind::Zip
        && allow_multipart
        && let Some(parts) = multipart_group(&path)?
    {
        eprintln!(
            "note: {source} resolved as {}-part group ({})",
            parts.len(),
            parts
                .iter()
                .map(|p| p
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default())
                .collect::<Vec<_>>()
                .join(", ")
        );
        return Ok(SourceRef::ArchiveGroup(parts));
    }
    Ok(SourceRef::Archive(path, kind))
}

/// Detect a Drive-style split export (spec 011 F4): `stem-seq-001.zip` plus
/// contiguous `-002.zip`… siblings in the same directory.
///
/// Returns `None` when the name doesn't match `stem-seq-001.zip` or `-001`
/// stands alone (then it's just a zip). A numbering gap is a hard error
/// naming the missing part — silently dropping members would produce false
/// GONE diffs.
fn multipart_group(path: &Path) -> Result<Option<Vec<PathBuf>>> {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return Ok(None);
    };
    let Some(prefix) = name.strip_suffix("-001.zip") else {
        return Ok(None);
    };
    // prefix = "<stem>-<seq>": stem non-empty, seq all digits.
    let Some(dash) = prefix.rfind('-') else {
        return Ok(None);
    };
    let (stem, seq) = (&prefix[..dash], &prefix[dash + 1..]);
    if stem.is_empty() || seq.is_empty() || !seq.bytes().all(|b| b.is_ascii_digit()) {
        return Ok(None);
    }
    let dir = path.parent().unwrap_or_else(|| Path::new("."));
    let part_prefix = format!("{prefix}-");
    let mut parts: Vec<(u64, PathBuf)> = Vec::new();
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let fname = entry.file_name();
        let Some(rest) = fname.to_str().and_then(|n| n.strip_prefix(&part_prefix)) else {
            continue;
        };
        let Some(digits) = rest.strip_suffix(".zip") else {
            continue;
        };
        if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let Ok(idx) = digits.parse::<u64>() else {
            continue;
        };
        parts.push((idx, entry.path()));
    }
    parts.sort_by_key(|(idx, _)| *idx);
    parts.dedup_by_key(|(idx, _)| *idx);
    if parts.len() == 1 {
        return Ok(None);
    }
    // `-001` is present by construction; require contiguous numbering.
    for (expected, (idx, _)) in parts.iter().enumerate() {
        let expected = (expected + 1) as u64;
        if *idx != expected {
            return Err(Error::usage(format!(
                "multi-part archive group {name}: missing part {prefix}-{expected:03}.zip"
            )));
        }
    }
    Ok(Some(parts.into_iter().map(|(_, p)| p).collect()))
}

/// A source normalized to a `TreeState` for the compare engine.
pub struct AdaptedSource {
    /// What the user typed (echoed into the report).
    pub descriptor: String,
    pub state: TreeState,
    /// (dev, inode) are trustworthy for move pairing — only genuinely live
    /// trees (dir / ledger sources) set this; extracted-cache and manifest
    /// sources do not (spec 004, disambiguation step 1).
    pub live_inodes: bool,
    /// State was synthesized by foreign-archive ingestion (spec 003).
    pub synthetic: bool,
}

/// Adapt a `<source>` argument into a `TreeState`.
///
/// - dir with `.spoor/ledger.sqlite` → ledger state (spec: use the ledger if
///   present); dir without → fresh in-memory scan (side-effect-free).
/// - `ledger:path` → ledger state.
/// - archive with embedded `manifest.json` → manifest state.
/// - archive without → foreign ingestion via the ingest cache.
/// - bare manifest file → manifest state (compare-only).
pub fn adapt(
    root: &Path,
    source: &str,
    jobs: usize,
    allow_multipart: bool,
) -> Result<AdaptedSource> {
    match resolve(root, source, allow_multipart)? {
        // `ledger:` explicitly, or a dir with a ledger → the ledger's state.
        SourceRef::Ledger(dir) => Ok(AdaptedSource {
            descriptor: source.to_string(),
            state: crate::ledger::Ledger::open(&dir)?.load_tree()?,
            live_inodes: true,
            synthetic: false,
        }),
        SourceRef::Dir(dir) if has_ledger(&dir) => Ok(AdaptedSource {
            descriptor: source.to_string(),
            state: crate::ledger::Ledger::open(&dir)?.load_tree()?,
            live_inodes: true,
            synthetic: false,
        }),
        SourceRef::Dir(dir) => {
            let cfg = crate::config::Config::default();
            let out = scan::scan_tree(&dir, &cfg, jobs)?;
            for w in &out.warnings {
                eprintln!("warning: {w}");
            }
            Ok(AdaptedSource {
                descriptor: source.to_string(),
                state: out.state,
                live_inodes: true,
                synthetic: false,
            })
        }
        SourceRef::Manifest(path) => {
            let text = std::fs::read_to_string(&path)?;
            let m = crate::manifest::parse(&text)?;
            let mut a = manifest_source(m, source);
            a.descriptor = source.to_string();
            Ok(a)
        }
        SourceRef::Checkpoint(path) => {
            let m = crate::checkpoint::read_manifest(&path)?;
            let mut a = manifest_source(m, source);
            a.descriptor = source.to_string();
            Ok(a)
        }
        SourceRef::Archive(path, kind) => {
            // Embedded manifest wins; otherwise foreign ingestion (spec 003).
            if let Some(m) = crate::ingest::embedded_manifest(&path, kind)? {
                let mut a = manifest_source(m, source);
                a.descriptor = source.to_string();
                return Ok(a);
            }
            let m = crate::ingest::ingest(&path, kind)?;
            let mut a = manifest_source(m, source);
            a.descriptor = source.to_string();
            Ok(a)
        }
        SourceRef::ArchiveGroup(parts) => {
            // Split exports are always foreign — a part holds only a
            // fragment, so no part can carry a manifest for the whole group.
            let m = crate::ingest::ingest_group(&parts)?;
            let mut a = manifest_source(m, source);
            a.descriptor = source.to_string();
            Ok(a)
        }
    }
}

fn manifest_source(m: crate::manifest::ParsedManifest, descriptor: &str) -> AdaptedSource {
    let mut state = crate::manifest::to_tree_state(&m);
    strip_transient_ids(&mut state);
    AdaptedSource {
        descriptor: descriptor.to_string(),
        state,
        live_inodes: false,
        synthetic: m.synthetic == Some(true),
    }
}

/// Drop fields that do not survive serialization/foreign filesystems, so the
/// compare engine can never key on meaningless values.
fn strip_transient_ids(state: &mut TreeState) {
    for e in state.entries.values_mut() {
        e.inode = None;
        e.dev = None;
        e.nlink = None;
    }
}

/// True when `dir` holds a ledger under `.spoor/` or an unmigrated `.cairn/`
/// (Ledger::open performs the migration).
fn has_ledger(dir: &Path) -> bool {
    [crate::ledger::SPOOR_DIR, crate::ledger::LEGACY_DIR]
        .iter()
        .any(|d| dir.join(d).join("ledger.sqlite").exists())
}
