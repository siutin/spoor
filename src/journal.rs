//! Write-ahead journal (spec 005): one JSON object per line under
//! `.spoor/journal/<id>.jsonl`.
//!
//! Discipline: for every op, the `intent` line is written AND fsynced
//! before the mutation runs; the `done`/`skipped`/`failed` line is written
//! and fsynced after. A crash between them leaves an unambiguous
//! recoverable state; a re-run resumes (done ops are not re-executed).

use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};

use serde_json::{json, Value};

use crate::error::Result;

pub const JOURNAL_DIR: &str = "journal";

fn now_ts() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as f64 + d.subsec_nanos() as f64 * 1e-9)
        .unwrap_or(0.0)
}

/// A fresh journal id — unique per apply/rollback run (not a security
/// token, just an unguessable-enough file stem).
pub fn new_id(tag: &str) -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let seed = format!("{nanos}-{}-{tag}", std::process::id());
    let h = crate::hash::hash_bytes(seed.as_bytes());
    format!("{tag}-{}", &h[..16])
}

pub struct Journal {
    file: File,
    pub path: PathBuf,
    pub id: String,
}

impl Journal {
    /// Begin a journal: create the file and write the fsynced BEGIN line.
    /// `extra` folds into the BEGIN object (e.g. plan_hash, rollback_of).
    pub fn begin(dir: &Path, id: &str, extra: Value) -> Result<Journal> {
        fs::create_dir_all(dir)?;
        let path = dir.join(format!("{id}.jsonl"));
        let file = OpenOptions::new().create_new(true).append(true).open(&path)?;
        let mut begin = json!({"seq": 0, "op": "BEGIN", "ts": now_ts()});
        if let (Some(obj), Some(extra)) = (begin.as_object_mut(), extra.as_object()) {
            for (k, v) in extra {
                obj.insert(k.clone(), v.clone());
            }
        }
        let mut j = Journal {
            file,
            path,
            id: id.to_string(),
        };
        j.write_line(&begin)?;
        Ok(j)
    }

    /// Re-open an existing journal for appending (resume).
    pub fn resume(path: &Path) -> Result<Journal> {
        let file = OpenOptions::new().append(true).open(path)?;
        let id = path
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default();
        Ok(Journal {
            file,
            path: path.to_path_buf(),
            id,
        })
    }

    /// Write the fsynced `intent` line for `seq`. MUST precede the mutation.
    pub fn intent(&mut self, seq: u64, op: &Value) -> Result<()> {
        let mut line = op.clone();
        if let Some(o) = line.as_object_mut() {
            o.insert("seq".into(), json!(seq));
            o.insert("state".into(), json!("intent"));
            o.insert("ts".into(), json!(now_ts()));
        }
        self.write_line(&line)
    }

    /// Write the fsynced outcome line (`done` carries rollback inputs:
    /// `hash_after` and the serialized `inverse` op).
    pub fn outcome(&mut self, seq: u64, op_name: &str, state: &str, extra: Value) -> Result<()> {
        let mut line = json!({
            "seq": seq,
            "op": op_name,
            "state": state,
            "ts": now_ts(),
        });
        if let (Some(o), Some(x)) = (line.as_object_mut(), extra.as_object()) {
            for (k, v) in x.clone() {
                o.insert(k, v);
            }
        }
        self.write_line(&line)
    }

    /// Terminal line: {"op":"END","state":"ok"|"aborted"|"failed"}.
    pub fn end(&mut self, state: &str) -> Result<()> {
        self.write_line(&json!({
            "seq": u64::MAX,
            "op": "END",
            "state": state,
            "ts": now_ts(),
        }))
    }

    /// Append + fsync — the write-ahead guarantee.
    fn write_line(&mut self, v: &Value) -> Result<()> {
        let mut buf = serde_json::to_vec(v)?;
        buf.push(b'\n');
        self.file.write_all(&buf)?;
        self.file.sync_data()?;
        Ok(())
    }
}

/// One parsed journal line.
pub struct Line {
    pub seq: u64,
    pub op: String,
    pub state: String,
    pub value: Value,
}

/// Parse a journal file back into lines (order preserved).
pub fn read(path: &Path) -> Result<Vec<Line>> {
    let f = File::open(path)?;
    let mut out = Vec::new();
    for line in BufReader::new(f).lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        let v: Value = serde_json::from_str(&line)?;
        out.push(Line {
            seq: v["seq"].as_u64().unwrap_or(0),
            op: v["op"].as_str().unwrap_or("").to_string(),
            state: v["state"].as_str().unwrap_or("").to_string(),
            value: v,
        });
    }
    Ok(out)
}

/// Find a resumable apply journal for `plan_hash` under `dir`: a journal
/// whose BEGIN names the hash and that never wrote an END line.
pub fn find_resumable(dir: &Path, plan_hash: &str) -> Result<Option<PathBuf>> {
    let mut candidates = Vec::new();
    if dir.is_dir() {
        for e in fs::read_dir(dir)? {
            let p = e?.path();
            if p.extension().and_then(|s| s.to_str()) == Some("jsonl") {
                candidates.push(p);
            }
        }
    }
    candidates.sort();
    for p in candidates {
        let lines = read(&p)?;
        let Some(begin) = lines.first() else { continue };
        if begin.value["rollback_of"].is_string() {
            continue; // rollback journals are not apply resumes
        }
        let matches_plan = begin.value["plan_hash"].as_str() == Some(plan_hash);
        // Resumable unless the apply ran to a clean END ("ok"); aborted and
        // failed journals pick up where they left off.
        let completed = lines
            .iter()
            .any(|l| l.op == "END" && l.state == "ok");
        if matches_plan && !completed {
            return Ok(Some(p));
        }
    }
    Ok(None)
}

/// Find the newest non-rollback journal under `dir` (for `rollback latest`).
pub fn find_latest(dir: &Path) -> Result<Option<PathBuf>> {
    let mut best: Option<(std::time::SystemTime, PathBuf)> = None;
    if dir.is_dir() {
        for e in fs::read_dir(dir)? {
            let e = e?;
            let p = e.path();
            if p.extension().and_then(|s| s.to_str()) != Some("jsonl") {
                continue;
            }
            let lines = read(&p).unwrap_or_default();
            let Some(begin) = lines.first() else { continue };
            if begin.value["rollback_of"].is_string() {
                continue;
            }
            let mt = e.metadata().and_then(|m| m.modified()).unwrap_or(std::time::UNIX_EPOCH);
            if best.as_ref().is_none_or(|(t, _)| mt > *t) {
                best = Some((mt, p));
            }
        }
    }
    Ok(best.map(|(_, p)| p))
}
