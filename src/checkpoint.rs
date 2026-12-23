//! Scan checkpoints (spec 010).
//!
//! Every committed scan writes a compressed hash-only manifest to
//! `.spoor/checkpoints/<scan-id>_<utc-ts>.manifest.json.zst` — a bare
//! manifest (chunks included) that the existing manifest source adapter
//! ingests unchanged. Checkpoints are history, not derived state:
//! `--rebuild` keeps them, write failure warns but never fails the scan,
//! and gc only removes them on explicit request.

use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use chrono::NaiveDateTime;

use crate::error::{Error, Result};
use crate::ledger::SPOOR_DIR;
use crate::scan::TreeState;

const SUFFIX: &str = ".manifest.json.zst";
const ZSTD_LEVEL: i32 = 3;

/// `<root>/.spoor/checkpoints/`
pub fn dir(root: &Path) -> PathBuf {
    root.join(SPOOR_DIR).join("checkpoints")
}

/// Filename `<scan-id>_<utc-timestamp>` (zero-padded id so lexical sort is
/// chronological).
fn file_name(scan_id: i64, ts: chrono::DateTime<chrono::Utc>) -> String {
    format!("{:05}_{}{SUFFIX}", scan_id, ts.format("%Y%m%dT%H%M%SZ"))
}

/// Write a checkpoint for a committed scan: manifest JSON → zstd (level 3)
/// → tmp file → atomic rename. Called after the ledger transaction commits
/// so a crashed scan never leaves a checkpoint without its scan row.
pub fn write(root: &Path, scan_id: i64, trigger: &str, state: &TreeState) -> Result<PathBuf> {
    let dir = dir(root);
    fs::create_dir_all(&dir)?;
    let now = chrono::Utc::now();
    let name = file_name(scan_id, now);
    let tmp = dir.join(format!(".{name}.tmp"));
    let dest = dir.join(&name);
    let attempt = || -> Result<()> {
        let text = crate::manifest::checkpoint_manifest_json(
            state,
            &crate::manifest::default_label(root),
            scan_id,
            trigger,
            now,
        )?;
        let f = fs::File::create(&tmp)?;
        let mut enc = zstd::stream::Encoder::new(f, ZSTD_LEVEL)?;
        enc.write_all(text.as_bytes())?;
        enc.write_all(b"\n")?;
        enc.finish()?;
        fs::rename(&tmp, &dest)?;
        Ok(())
    };
    if let Err(e) = attempt() {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    Ok(dest)
}

/// Read back a checkpoint's manifest (decompress in memory; files are
/// small, no disk cache needed).
pub fn read_manifest(path: &Path) -> Result<crate::manifest::ParsedManifest> {
    let f = fs::File::open(path)?;
    let mut text = String::new();
    zstd::stream::Decoder::new(f)?.read_to_string(&mut text)?;
    crate::manifest::parse(&text)
}

/// One checkpoint file under `.spoor/checkpoints/`.
pub struct CheckpointFile {
    pub scan_id: i64,
    /// Checkpoint time from the filename (UTC, second precision).
    pub ts: NaiveDateTime,
    pub path: PathBuf,
    /// Compressed size on disk.
    pub size: u64,
}

/// `NNNNN_YYYYMMDDTHHMMSSZ` from the checkpoint filename.
fn parse_name(name: &str) -> Option<(i64, NaiveDateTime)> {
    let stem = name.strip_suffix(SUFFIX)?;
    let (id, ts) = stem.split_once('_')?;
    let scan_id: i64 = id.parse().ok()?;
    let ts = NaiveDateTime::parse_from_str(ts, "%Y%m%dT%H%M%SZ").ok()?;
    Some((scan_id, ts))
}

/// All checkpoints under `<root>/.spoor/checkpoints/`, oldest first.
/// A missing checkpoints dir means none have been written yet.
pub fn list(root: &Path) -> Result<Vec<CheckpointFile>> {
    let dir = dir(root);
    let mut out = Vec::new();
    let rd = match fs::read_dir(&dir) {
        Ok(r) => r,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(out),
        Err(e) => return Err(e.into()),
    };
    for item in rd {
        let item = item?;
        let name = item.file_name().to_string_lossy().into_owned();
        let Some((scan_id, ts)) = parse_name(&name) else {
            continue;
        };
        let size = item.metadata().map(|m| m.len()).unwrap_or(0);
        out.push(CheckpointFile {
            scan_id,
            ts,
            path: item.path(),
            size,
        });
    }
    out.sort_by_key(|f| (f.ts, f.scan_id));
    Ok(out)
}

/// Resolve a `checkpoint:` argument to a checkpoint file (spec 010):
///
/// - `<n>` (all digits)        → checkpoint of scan id n exactly
/// - `latest` / `latest~<k>`   → newest / k-th before newest
/// - ISO prefix `YYYY-MM[-DD[THH[:MM[:SS]]]]` → nearest to that instant
///   (missing fields take their minimum; ties resolve to the earlier one)
pub fn resolve(root: &Path, arg: &str) -> Result<PathBuf> {
    let files = list(root)?;
    let none = || {
        Error::usage(format!(
            "no checkpoints under {} (run `spoor scan` first)",
            dir(root).display()
        ))
    };
    if let Some(k) = arg.strip_prefix("latest") {
        let k: usize = match k.strip_prefix('~') {
            Some(n) => n.parse().map_err(|_| {
                Error::usage(format!(
                    "checkpoint: bad generation {arg:?} (want latest~<k>)"
                ))
            })?,
            None if k.is_empty() => 0,
            None => {
                return Err(Error::usage(format!(
                    "checkpoint: bad form {arg:?} (want latest, latest~<k>, \
                     a scan id, or an ISO date prefix)"
                )));
            }
        };
        return files
            .iter()
            .rev()
            .nth(k)
            .map(|f| f.path.clone())
            .ok_or_else(|| {
                Error::usage(format!(
                    "checkpoint:{arg} — only {} checkpoint(s) exist",
                    files.len()
                ))
            });
    }
    if !arg.is_empty() && arg.bytes().all(|b| b.is_ascii_digit()) {
        let want: i64 = arg.parse().unwrap();
        // Scan ids are unique; take the newest match in case of a
        // hand-placed duplicate.
        return files
            .iter()
            .rev()
            .find(|f| f.scan_id == want)
            .map(|f| f.path.clone())
            .ok_or_else(|| {
                Error::usage(format!(
                    "checkpoint:{arg} — no checkpoint for scan id {want}"
                ))
            });
    }
    let target = parse_iso_prefix(arg)?;
    files
        .iter()
        .min_by(|a, b| {
            let da = (a.ts - target).num_seconds().abs();
            let db = (b.ts - target).num_seconds().abs();
            da.cmp(&db).then(a.ts.cmp(&b.ts))
        })
        .map(|f| f.path.clone())
        .ok_or_else(none)
}

/// Parse an ISO date/time prefix into an instant. Missing fields take
/// their minimum (`2026-12-13` → `2026-12-13T00:00:00`). Pure digits are
/// scan ids and never reach here; anything unparsable is a usage error.
/// Shared with `spoor timeline --since/--until` (spec 012).
pub(crate) fn parse_iso_prefix(s: &str) -> Result<NaiveDateTime> {
    let bad = || {
        Error::usage(format!(
            "bad ISO prefix {s:?} (want YYYY-MM[-DD[THH[:MM[:SS]]]])"
        ))
    };
    let s = s.strip_suffix('Z').unwrap_or(s);
    let (date, time) = match s.split_once(['T', ' ']) {
        Some((d, t)) => (d, Some(t)),
        None => (s, None),
    };
    let dparts: Vec<&str> = date.split('-').collect();
    if dparts.is_empty() || dparts.len() > 3 {
        return Err(bad());
    }
    let num = |p: &str, w: usize| -> Result<i64> {
        if p.len() != w || !p.bytes().all(|b| b.is_ascii_digit()) {
            return Err(bad());
        }
        p.parse().map_err(|_| bad())
    };
    let year = num(dparts[0], 4)? as i32;
    let month = if dparts.len() > 1 {
        num(dparts[1], 2)? as u32
    } else {
        1
    };
    let day = if dparts.len() > 2 {
        num(dparts[2], 2)? as u32
    } else {
        1
    };
    let (h, m, sec) = match time {
        None => (0, 0, 0),
        Some(t) => {
            let tp: Vec<&str> = t.split(':').collect();
            if tp.is_empty() || tp.len() > 3 {
                return Err(bad());
            }
            (
                num(tp[0], 2)? as u32,
                if tp.len() > 1 {
                    num(tp[1], 2)? as u32
                } else {
                    0
                },
                if tp.len() > 2 {
                    num(tp[2], 2)? as u32
                } else {
                    0
                },
            )
        }
    };
    let d = chrono::NaiveDate::from_ymd_opt(year, month, day).ok_or_else(bad)?;
    let t = chrono::NaiveTime::from_hms_opt(h, m, sec).ok_or_else(bad)?;
    Ok(d.and_time(t))
}

/// Delete checkpoints older than `cutoff` (epoch seconds). Opt-in only —
/// default retention is infinite.
pub fn gc(root: &Path, cutoff: f64) -> Result<u64> {
    let mut removed = 0u64;
    for f in list(root)? {
        if (f.ts.and_utc().timestamp() as f64) < cutoff {
            fs::remove_file(&f.path)?;
            removed += 1;
        }
    }
    Ok(removed)
}

/// `spoor checkpoints [--json]` — scan id, timestamp, entry count, size.
pub fn cmd_checkpoints(root: &Path, json: bool) -> Result<i32> {
    if !root.join(SPOOR_DIR).is_dir() {
        return Err(Error::usage(format!(
            "not a spoor root: {} has no .spoor/ (run `spoor init`)",
            root.display()
        )));
    }
    let files = list(root)?;
    if json {
        let arr: Vec<serde_json::Value> = files
            .iter()
            .map(|f| {
                serde_json::json!({
                    "scan_id": f.scan_id,
                    "ts": f.ts.format("%Y-%m-%dT%H:%M:%SZ").to_string(),
                    "entries": entry_count(f),
                    "bytes": f.size,
                })
            })
            .collect();
        println!("{}", serde_json::to_string(&arr)?);
    } else {
        for f in &files {
            println!(
                "{:>5}  {}  {:>6} entries  {:>8} bytes",
                f.scan_id,
                f.ts.format("%Y-%m-%dT%H:%M:%SZ"),
                entry_count(f),
                f.size,
            );
        }
        println!("{} checkpoint(s)", files.len());
    }
    Ok(0)
}

fn entry_count(f: &CheckpointFile) -> usize {
    read_manifest(&f.path).map(|m| m.entries.len()).unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ndt(s: &str) -> NaiveDateTime {
        NaiveDateTime::parse_from_str(s, "%Y-%m-%dT%H:%M:%S").unwrap()
    }

    #[test]
    fn iso_prefix_parsing() {
        assert_eq!(
            parse_iso_prefix("2026-12-13").unwrap(),
            ndt("2026-12-13T00:00:00")
        );
        assert_eq!(
            parse_iso_prefix("2026-12").unwrap(),
            ndt("2026-12-01T00:00:00")
        );
        assert_eq!(
            parse_iso_prefix("2026-12-13T08").unwrap(),
            ndt("2026-12-13T08:00:00")
        );
        assert_eq!(
            parse_iso_prefix("2026-12-13T08:30:15Z").unwrap(),
            ndt("2026-12-13T08:30:15")
        );
        assert!(parse_iso_prefix("2026-13").is_err());
        assert!(parse_iso_prefix("2026-12-32").is_err());
        assert!(parse_iso_prefix("bogus").is_err());
        assert!(parse_iso_prefix("2026-1").is_err());
        assert!(parse_iso_prefix("").is_err());
    }

    #[test]
    fn filename_roundtrip() {
        let ts = chrono::DateTime::from_timestamp(1_700_000_000, 0).unwrap();
        let name = file_name(42, ts);
        let (id, parsed) = parse_name(&name).unwrap();
        assert_eq!(id, 42);
        assert_eq!(parsed.and_utc().timestamp(), 1_700_000_000);
        assert!(parse_name(".00042_20231114T221320Z.manifest.json.zst.tmp").is_none());
        assert!(parse_name("junk").is_none());
    }
}
