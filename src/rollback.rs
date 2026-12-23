//! `spoor rollback <journal-id|latest> [--force]` — replay inverse ops in
//! reverse seq order (spec 005).
//!
//! Before each inverse, the affected path must be unmodified since apply
//! (its current hash must equal the journaled `hash_after`). Divergence:
//! default → refuse the whole rollback; `--force` → quarantine the
//! divergent file (never overwrite it) and skip its inverse.

use std::fs;
use std::path::{Path, PathBuf};

use serde_json::{json, Value};

use crate::error::{Error, Result};
use crate::journal::Journal;

fn lstat(p: &Path) -> Option<fs::Metadata> {
    fs::symlink_metadata(p).ok()
}

/// Legacy journals (pre-rename) recorded `.cairn/...` paths; the state dir
/// has since been renamed `.spoor` (spec 017) — rewrite in place so the
/// inverse still resolves to the migrated location.
fn unlegacy_paths(inv: &mut Value) {
    for k in ["from", "to", "path"] {
        if let Some(s) = inv[k].as_str()
            && let Some(rest) = s.strip_prefix(".cairn/")
        {
            inv[k] = json!(format!(".spoor/{rest}"));
        }
    }
}

/// One journaled `done` op with its recorded inverse.
struct DoneOp {
    seq: u64,
    op: String,
    hash_after: Option<String>,
    link_after: Option<String>,
    inverse: Value,
}

/// The path whose current content a rollback step checks, and the hash it
/// must still carry (for file-ish inverses).
fn check_target(inv: &Value) -> Option<(&str, &str)> {
    match inv["op"].as_str()? {
        // un-move: content currently sits at `from` (the applied dest).
        "MOVE" => Some((inv["from"].as_str()?, "")),
        // un-create: content sits at `path`.
        "REMOVE" => Some((inv["path"].as_str()?, "")),
        _ => None,
    }
}

/// Verify-phase outcome for one inverse op.
enum Check {
    /// Unmodified since apply → inverse may run.
    Clean,
    /// Modified/removed since apply.
    Diverged(String),
    /// Nothing to verify (dirs, meta-only, links-by-target).
    Unchecked,
}

/// Inspect a journaled done-op against the live tree.
fn verify_op(root: &Path, d: &DoneOp, canonical_max_size: u64) -> Check {
    let inv = &d.inverse;
    match inv["op"].as_str().unwrap_or("") {
        "MOVE" | "REMOVE" => {
            let Some((rel, _)) = check_target(inv) else {
                return Check::Unchecked;
            };
            let p = root.join(rel);
            match (&d.hash_after, lstat(&p)) {
                // content op: hash must match
                (Some(want), Some(md)) if md.is_file() => {
                    match crate::hash::hash_file(&p, canonical_max_size).map(|h| h.hash) {
                        Ok(got) if got == crate::hash::retrofit_tag(want) => Check::Clean,
                        Ok(_) => Check::Diverged(format!("{rel} modified since apply")),
                        Err(e) => Check::Diverged(format!("{rel}: hash error {e}")),
                    }
                }
                (Some(_), Some(_)) => Check::Diverged(format!("{rel} changed type since apply")),
                (Some(_), None) => Check::Diverged(format!("{rel} removed since apply")),
                // non-content op (dir move/quarantine): presence suffices
                (None, Some(_)) => Check::Clean,
                (None, None) => Check::Diverged(format!("{rel} removed since apply")),
            }
        }
        "RMDIR" => {
            let rel = inv["path"].as_str().unwrap_or("");
            match lstat(&root.join(rel)) {
                Some(md) if md.is_dir() => Check::Clean,
                Some(_) => Check::Diverged(format!("{rel} is no longer a dir")),
                None => Check::Diverged(format!("{rel} already gone")),
            }
        }
        "MKDIR" => Check::Unchecked,
        "SET_META" => {
            let rel = inv["path"].as_str().unwrap_or("");
            let p = root.join(rel);
            match (&d.hash_after, lstat(&p)) {
                (Some(want), Some(md)) if md.is_file() => {
                    match crate::hash::hash_file(&p, canonical_max_size).map(|h| h.hash) {
                        Ok(got) if got == crate::hash::retrofit_tag(want) => Check::Clean,
                        _ => Check::Diverged(format!("{rel} modified since apply")),
                    }
                }
                (Some(_), _) => Check::Diverged(format!("{rel} changed or removed since apply")),
                (None, Some(_)) => Check::Clean,
                (None, None) => Check::Diverged(format!("{rel} removed since apply")),
            }
        }
        "RELINK" | "REMOVE_LINK" => {
            let rel = inv["path"].as_str().unwrap_or("");
            let p = root.join(rel);
            match &d.link_after {
                Some(want) => {
                    let cur = fs::read_link(&p)
                        .map(|t| t.to_string_lossy().into_owned())
                        .unwrap_or_default();
                    if cur == *want {
                        Check::Clean
                    } else {
                        Check::Diverged(format!("{rel} link target changed since apply"))
                    }
                }
                None => Check::Unchecked,
            }
        }
        _ => Check::Unchecked,
    }
}

/// Execute one inverse op. Divergent handling happens in the caller (this
/// is only invoked for Clean/Unchecked inverses).
fn exec_inverse(root: &Path, inv: &Value) -> Result<String> {
    let op = inv["op"].as_str().unwrap_or("");
    match op {
        "MOVE" => {
            let from = root.join(inv["from"].as_str().unwrap_or(""));
            let to = root.join(inv["to"].as_str().unwrap_or(""));
            if lstat(&to).is_some() {
                return Ok(format!(
                    "skip MOVE {} -> {}: destination occupied",
                    inv["from"].as_str().unwrap_or(""),
                    inv["to"].as_str().unwrap_or("")
                ));
            }
            if let Some(parent) = to.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::rename(&from, &to)?;
            Ok(String::new())
        }
        "REMOVE" => {
            let p = root.join(inv["path"].as_str().unwrap_or(""));
            // Verified unmodified by the check phase — this removes a file
            // we created during apply, per the op's documented inverse.
            fs::remove_file(&p)?;
            Ok(String::new())
        }
        "RMDIR" => {
            let p = root.join(inv["path"].as_str().unwrap_or(""));
            match fs::remove_dir(&p) {
                Ok(()) => Ok(String::new()),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    Ok(format!("skip RMDIR {}: already gone", p.display()))
                }
                Err(e) => Ok(format!("skip RMDIR {}: {e}", p.display())),
            }
        }
        "MKDIR" => {
            let p = root.join(inv["path"].as_str().unwrap_or(""));
            fs::create_dir_all(&p)?;
            if let Some(mode) = inv["mode"].as_u64() {
                use std::os::unix::fs::PermissionsExt;
                let _ = fs::set_permissions(
                    &p,
                    fs::Permissions::from_mode(mode as u32 & 0o7777),
                );
            }
            if let Some(mt) = inv["mtime"].as_f64() {
                let ft = crate::apply::f64_to_filetime(mt);
                let _ = filetime::set_file_times(&p, ft, ft);
            }
            Ok(String::new())
        }
        "SET_META" => {
            let p = root.join(inv["path"].as_str().unwrap_or(""));
            let meta: crate::plan::Meta = serde_json::from_value(inv["after"].clone())?;
            let is_link = fs::symlink_metadata(&p)?.file_type().is_symlink();
            crate::apply::apply_meta(&p, &meta, is_link)?;
            Ok(String::new())
        }
        "RELINK" => {
            let p = root.join(inv["path"].as_str().unwrap_or(""));
            if lstat(&p).is_some() {
                // current link verified == link_after → remove to recreate
                if fs::symlink_metadata(&p)?.file_type().is_symlink() {
                    fs::remove_file(&p)?;
                } else {
                    return Ok(format!(
                        "skip RELINK {}: not a symlink",
                        inv["path"].as_str().unwrap_or("")
                    ));
                }
            }
            std::os::unix::fs::symlink(inv["after"].as_str().unwrap_or(""), &p)?;
            // Restore the pre-apply link meta (a fresh symlink gets "now").
            if !inv["meta"].is_null() {
                let meta: crate::plan::Meta = serde_json::from_value(inv["meta"].clone())?;
                let _ = crate::apply::apply_meta(&p, &meta, true);
            }
            Ok(String::new())
        }
        other => Ok(format!("skip unknown inverse op {other}")),
    }
}

pub fn cmd_rollback(root: &Path, journal_arg: &str, force: bool, json_out: bool) -> Result<i32> {
    let journal_dir = root.join(crate::ledger::SPOOR_DIR).join(crate::journal::JOURNAL_DIR);
    let path = if journal_arg == "latest" {
        crate::journal::find_latest(&journal_dir)?.ok_or_else(|| {
            Error::usage("no apply journal found in .spoor/journal/")
        })?
    } else {
        let p = journal_dir.join(format!("{journal_arg}.jsonl"));
        if p.exists() {
            p
        } else {
            PathBuf::from(journal_arg)
        }
    };
    let lines = crate::journal::read(&path)?;
    let Some(begin) = lines.first() else {
        return Err(Error::usage(format!("{} is not a spoor journal", path.display())));
    };
    if begin.value["rollback_of"].is_string() {
        return Err(Error::usage(
            "rollback of a rollback is not supported (copy the tree first)",
        ));
    }
    let target_root = PathBuf::from(
        begin.value["target_root"]
            .as_str()
            .ok_or_else(|| Error::usage("journal missing target_root"))?,
    );
    let canonical_max_size =
        crate::config::Config::load(&target_root.join(crate::ledger::SPOOR_DIR))
            .unwrap_or_default()
            .canonical_max_size;
    let apply_id = path.file_stem().unwrap().to_string_lossy().into_owned();

    // Collect done ops with inverses, newest first.
    let mut dones: Vec<DoneOp> = Vec::new();
    for l in &lines {
        if l.state != "done" || l.inverse_is_null() {
            continue;
        }
        let mut inverse = l.value["inverse"].clone();
        unlegacy_paths(&mut inverse);
        dones.push(DoneOp {
            seq: l.seq,
            op: l.op.clone(),
            hash_after: l.value["hash_after"].as_str().map(str::to_string),
            link_after: l.value["link_after"].as_str().map(str::to_string),
            inverse,
        });
    }
    dones.sort_by_key(|d| std::cmp::Reverse(d.seq));

    // Verify phase: everything must be unmodified-since-apply.
    let mut divergent: Vec<String> = Vec::new();
    for d in &dones {
        if let Check::Diverged(reason) = verify_op(&target_root, d, canonical_max_size) {
            divergent.push(reason);
        }
    }
    if !divergent.is_empty() && !force {
        divergent.sort();
        divergent.dedup();
        for d in &divergent {
            eprintln!("diverged: {d}");
        }
        return Err(Error::msg(format!(
            "rollback of {apply_id} refused: {} divergent path(s); \
             re-run with --force to quarantine them instead of overwriting",
            divergent.len()
        )));
    }

    let id = crate::journal::new_id("rollback");
    let mut journal = Journal::begin(
        &journal_dir,
        &id,
        json!({
            "rollback_of": apply_id,
            "target_root": target_root.display().to_string(),
            "force": force,
        }),
    )?;
    eprintln!("journal: {}", journal.path.display());

    let batch = crate::quarantine::new_batch();
    let mut done_n = 0u64;
    let mut skipped_n = 0u64;
    let mut quarantined: Vec<crate::quarantine::Record> = Vec::new();
    let mut failed = false;

    // Dir meta stamps run LAST: every other inverse (removes, moves,
    // mkdirs, prunes) bumps parent-dir mtimes, so stamping a dir any
    // earlier undoes it. Deferred = SET_META inverses whose path is a dir
    // in the current (post-apply) tree.
    let (dir_meta, rest): (Vec<&DoneOp>, Vec<&DoneOp>) =
        dones.iter().partition(|d| {
            d.inverse["op"] == "SET_META"
                && fs::symlink_metadata(
                    target_root.join(d.inverse["path"].as_str().unwrap_or("")),
                )
                .map(|m| m.is_dir())
                .unwrap_or(false)
        });
    // MOVE inverses executed in pass 1: dest-path → restored-path, so a
    // deferred dir stamp can follow the dir to its original location.
    let mut renames: std::collections::HashMap<String, String> =
        std::collections::HashMap::new();

    for (phase, d) in rest
        .iter()
        .map(|d| (1u8, *d))
        .chain(dir_meta.iter().map(|d| (2u8, *d)))
    {
        let mut inv = d.inverse.clone();
        if phase == 2 {
            // Deferred dir stamp: if the dir was moved back by a pass-1
            // inverse, follow it; if it's gone entirely (an introduced dir
            // already rmdir'd), the stamp is moot.
            let p = inv["path"].as_str().unwrap_or("").to_string();
            if lstat(&target_root.join(&p)).is_none() {
                match renames.get(&p) {
                    Some(mapped) => inv["path"] = json!(mapped),
                    None => {
                        journal.outcome(
                            d.seq,
                            &d.op,
                            "skipped",
                            json!({"note": "path gone by earlier inverses"}),
                        )?;
                        skipped_n += 1;
                        continue;
                    }
                }
            }
        }
        journal.intent(d.seq, &inv)?;
        // Divergent (force mode): quarantine the file, skip the inverse —
        // its content is preserved but can't be moved back unchanged.
        let check = verify_op(&target_root, d, canonical_max_size);
        if let Check::Diverged(reason) = check {
            // Quarantine the divergent path itself.
            let rel = match inv["op"].as_str().unwrap_or("") {
                "MOVE" => inv["from"].as_str().unwrap_or(""),
                _ => inv["path"].as_str().unwrap_or(""),
            };
            let src = target_root.join(rel);
            let dest = target_root
                .join(".spoor/quarantine")
                .join(&batch)
                .join(rel);
            if lstat(&src).is_some() {
                if let Some(parent) = dest.parent() {
                    let _ = fs::create_dir_all(parent);
                }
                if let Err(e) = fs::rename(&src, &dest) {
                    eprintln!("error: quarantine {rel}: {e}");
                    journal.outcome(d.seq, &d.op, "failed", json!({"error": e.to_string()}))?;
                    failed = true;
                    continue;
                }
                quarantined.push(crate::quarantine::Record {
                    path: rel.to_string(),
                    dest: format!(".spoor/quarantine/{batch}/{rel}"),
                    hash: None,
                });
            }
            eprintln!("note: {reason} — quarantined, inverse skipped");
            journal.outcome(
                d.seq,
                &d.op,
                "skipped",
                json!({"note": format!("diverged; quarantined to {}", dest.display())}),
            )?;
            skipped_n += 1;
            continue;
        }
        match exec_inverse(&target_root, &inv) {
            Ok(note) => {
                if inv["op"] == "MOVE" {
                    renames.insert(
                        inv["from"].as_str().unwrap_or("").to_string(),
                        inv["to"].as_str().unwrap_or("").to_string(),
                    );
                }
                if note.is_empty() {
                    journal.outcome(d.seq, &d.op, "done", json!({"inverse_of": d.seq}))?;
                } else {
                    eprintln!("note: {note}");
                    journal.outcome(d.seq, &d.op, "skipped", json!({"note": note}))?;
                    skipped_n += 1;
                    continue;
                }
                done_n += 1;
            }
            Err(e) => {
                eprintln!("error: inverse of seq {}: {e}", d.seq);
                journal.outcome(d.seq, &d.op, "failed", json!({"error": e.to_string()}))?;
                failed = true;
            }
        }
    }

    let _ = crate::quarantine::write_index(&target_root, &batch, &quarantined);
    journal.end(if failed { "failed" } else { "ok" })?;

    if json_out {
        println!(
            "{}",
            serde_json::to_string(&json!({
                "rollback_of": apply_id,
                "journal": journal.id,
                "done": done_n,
                "skipped": skipped_n,
                "quarantined": quarantined.len(),
            }))?
        );
    } else {
        println!(
            "rollback {apply_id}: {done_n} reverted, {skipped_n} skipped, {} quarantined",
            quarantined.len()
        );
    }
    Ok(if failed { 1 } else { 0 })
}

// small helper glued onto journal::Line
trait LineExt {
    fn inverse_is_null(&self) -> bool;
}
impl LineExt for crate::journal::Line {
    fn inverse_is_null(&self) -> bool {
        self.value["inverse"].is_null()
    }
}
