//! Quarantine layout (spec 005): `.cairn/quarantine/<batch>/<orig rel path>`
//! plus a per-batch `quarantine.json` index. Quarantine is the worst fate
//! any file can suffer — nothing is ever deleted.

use std::fs;
use std::path::{Path, PathBuf};

use serde_json::{json, Value};

use crate::error::Result;

pub const QUAR_DIR: &str = "quarantine";

/// Batch name for one apply run — same scheme as journal ids.
pub fn new_batch() -> String {
    crate::journal::new_id("batch")
}

/// Absolute destination inside the target's `.cairn/quarantine/` for a
/// plan-level `.cairn/quarantine/<batch>/<rel>` dest string.
pub fn dest_path(root: &Path, quarantine_dest: &str) -> PathBuf {
    root.join(quarantine_dest)
}

/// A recorded quarantine member.
pub struct Record {
    pub path: String,
    pub dest: String,
    pub hash: Option<String>,
}

/// Write the batch index `…/<batch>/quarantine.json` (path strings are the
/// plan's relative dest form).
pub fn write_index(root: &Path, batch: &str, records: &[Record]) -> Result<()> {
    if records.is_empty() {
        return Ok(());
    }
    let dir = root.join(".cairn").join(QUAR_DIR).join(batch);
    fs::create_dir_all(&dir)?;
    let items: Vec<Value> = records
        .iter()
        .map(|r| {
            json!({
                "path": r.path,
                "quarantined_to": r.dest,
                "hash": r.hash,
                "ts": std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_secs_f64())
                    .unwrap_or(0.0),
            })
        })
        .collect();
    let text = serde_json::to_string_pretty(&json!({
        "format": "cairn-quarantine",
        "batch": batch,
        "members": items,
    }))?;
    fs::write(dir.join("quarantine.json"), format!("{text}\n"))?;
    Ok(())
}
