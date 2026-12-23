//! Quarantine layout (spec 005): `.spoor/quarantine/<batch>/<orig rel path>`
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

/// Absolute destination inside the target's `.spoor/quarantine/` for a
/// plan-level `.spoor/quarantine/<batch>/<rel>` dest string. Legacy
/// plans/journals recorded `.cairn/quarantine/...` — rewrite on read so an
/// old plan can't recreate the retired directory name (spec 017).
pub fn dest_path(root: &Path, quarantine_dest: &str) -> PathBuf {
    match quarantine_dest.strip_prefix(".cairn/") {
        Some(rest) => root.join(crate::ledger::SPOOR_DIR).join(rest),
        None => root.join(quarantine_dest),
    }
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
    let dir = root.join(".spoor").join(QUAR_DIR).join(batch);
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
        "format": "spoor-quarantine",
        "batch": batch,
        "members": items,
    }))?;
    fs::write(dir.join("quarantine.json"), format!("{text}\n"))?;
    Ok(())
}
