//! Scan checkpoints (spec 010).
//!
//! Every committed scan writes a compressed hash-only manifest to
//! `.cairn/checkpoints/<scan-id>_<utc-ts>.manifest.json.zst` — a bare
//! manifest (chunks included) that the existing manifest source adapter
//! ingests unchanged. Checkpoints are history, not derived state:
//! `--rebuild` keeps them, write failure warns but never fails the scan,
//! and gc only removes them on explicit request.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use crate::error::Result;
use crate::ledger::CAIRN_DIR;
use crate::scan::TreeState;

const SUFFIX: &str = ".manifest.json.zst";
const ZSTD_LEVEL: i32 = 3;

/// `<root>/.cairn/checkpoints/`
pub fn dir(root: &Path) -> PathBuf {
    root.join(CAIRN_DIR).join("checkpoints")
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
