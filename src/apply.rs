//! `spoor apply` — execute a plan under the write-ahead journal.
//!
//! Safety contract (spec 005 hard rules):
//! - `intent` is journaled and fsynced BEFORE every mutation.
//! - No path is ever overwritten: every op that creates `to`/`path` checks
//!   the destination is absent first; quarantine evacuates what the desired
//!   state does not claim.
//! - Preconditions are revalidated against the live tree per op; drift
//!   causes skip-with-warning, never blind execution.
//! - On op failure the remaining ops of the failed path's subtree are
//!   skipped; others continue. Exit 1 if anything failed.

use std::collections::BTreeSet;
use std::fs;
use std::io::Read;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use serde_json::{json, Value};

use crate::error::{Error, Result};
use crate::journal::Journal;
use crate::plan::{Op, PlanFile, PlanOp};
use crate::source::ArchiveKind;

pub struct ApplyOpts {
    pub yes: bool,
    pub skip_blocked: bool,
    pub json: bool,
}

/// Where RESTORE content comes from, rebuilt from the plan's desired-side
/// description.
enum Accessor {
    /// Copy from a filesystem base dir (live tree or ingest cache content).
    Tree(PathBuf),
    /// Extract a member from a stamped archive.
    Archive(PathBuf, ArchiveKind),
    Unavailable,
}

impl Accessor {
    fn from_plan(p: &PlanFile) -> Result<Accessor> {
        let path = |s: &Option<String>| -> Result<PathBuf> {
            s.as_ref()
                .map(PathBuf::from)
                .ok_or_else(|| Error::usage("plan file missing desired_path"))
        };
        if p.desired_kind == "tree" {
            Ok(Accessor::Tree(path(&p.desired_path)?))
        } else if p.desired_kind == "ingest" {
            Ok(Accessor::Tree(path(&p.ingest_content)?))
        } else if p.desired_kind == "manifest" || p.desired_kind == "checkpoint" {
            Ok(Accessor::Unavailable)
        } else if let Some(kind) = p.desired_kind.strip_prefix("archive:") {
            let kind = match kind {
                "TarZst" => ArchiveKind::TarZst,
                "Tar" => ArchiveKind::Tar,
                "TarGz" => ArchiveKind::TarGz,
                "Zip" => ArchiveKind::Zip,
                other => return Err(Error::usage(format!("unknown archive kind {other:?}"))),
            };
            Ok(Accessor::Archive(path(&p.desired_path)?, kind))
        } else {
            Err(Error::usage(format!(
                "unknown desired kind {:?} in plan",
                p.desired_kind
            )))
        }
    }
}

fn lstat(p: &Path) -> Option<fs::Metadata> {
    fs::symlink_metadata(p).ok()
}

fn hash_path(p: &Path, canonical_max_size: u64) -> Result<String> {
    Ok(crate::hash::hash_file(p, canonical_max_size)?.hash)
}

/// Plans may carry hashes written before the algo tags existed — treat
/// untagged wants as raw `b3:` (spec 016).
fn want_tagged(want: &Option<String>) -> Option<String> {
    want.as_ref().map(|h| crate::hash::retrofit_tag(h))
}

/// f64 epoch seconds → FileTime without losing the nanosecond part.
pub fn f64_to_filetime(mtime: f64) -> filetime::FileTime {
    let sec = mtime.floor() as i64;
    let nsec = ((mtime - sec as f64) * 1e9).round() as u32;
    filetime::FileTime::from_unix_time(sec, nsec)
}

/// Apply a `Meta` to an existing path: mode, mtime, xattrs (set listed
/// names; remove names present but unlisted).
pub fn apply_meta(abs: &Path, meta: &crate::plan::Meta, is_symlink: bool) -> Result<()> {
    if !is_symlink {
        fs::set_permissions(abs, fs::Permissions::from_mode(meta.mode & 0o7777))?;
    }
    let ft = f64_to_filetime(meta.mtime);
    if is_symlink {
        let _ = filetime::set_symlink_file_times(abs, ft, ft);
    } else {
        filetime::set_file_times(abs, ft, ft)?;
    }
    if !is_symlink {
        // Reconcile xattrs: desired set wins; extras are removed.
        let mut existing = BTreeSet::new();
        if let Ok(names) = xattr::list(abs) {
            for n in names {
                if let Some(s) = n.to_str() {
                    existing.insert(s.to_string());
                }
            }
        }
        if let Some(want) = &meta.xattrs {
            for (name, b64) in want {
                let val = b64_decode(b64)?;
                xattr::set(abs, name, &val)?;
            }
            for name in existing {
                if !want.contains_key(&name) {
                    let _ = xattr::remove(abs, &name);
                }
            }
        } else {
            for name in existing {
                let _ = xattr::remove(abs, &name);
            }
        }
    }
    Ok(())
}

/// Inverse of `scan::b64_encode` (kept local — scan's helper is pub for
/// manifest serialization).
fn b64_decode(s: &str) -> Result<Vec<u8>> {
    fn val(c: u8) -> Result<u32> {
        match c {
            b'A'..=b'Z' => Ok((c - b'A') as u32),
            b'a'..=b'z' => Ok((c - b'a' + 26) as u32),
            b'0'..=b'9' => Ok((c - b'0' + 52) as u32),
            b'+' => Ok(62),
            b'/' => Ok(63),
            _ => Err(Error::usage("bad base64 in xattr")),
        }
    }
    let bytes: Vec<u8> = s.bytes().filter(|b| *b != b'=').collect();
    let mut out = Vec::with_capacity(bytes.len() * 3 / 4);
    for chunk in bytes.chunks(4) {
        let mut n: u32 = 0;
        for (i, c) in chunk.iter().enumerate() {
            n |= val(*c)? << (18 - 6 * i);
        }
        out.push((n >> 16) as u8);
        if chunk.len() > 2 {
            out.push((n >> 8) as u8);
        }
        if chunk.len() > 3 {
            out.push(n as u8);
        }
    }
    Ok(out)
}

/// Read the current Meta of an existing path (for SET_META's inverse).
fn read_meta(abs: &Path) -> Result<crate::plan::Meta> {
    let md = fs::symlink_metadata(abs)?;
    use std::os::unix::fs::MetadataExt;
    let mtime = md.mtime() as f64 + md.mtime_nsec() as f64 * 1e-9;
    let mut xattrs = std::collections::BTreeMap::new();
    if !md.file_type().is_symlink()
        && let Ok(names) = xattr::list(abs)
    {
        for n in names {
            if let Some(s) = n.to_str()
                && let Ok(Some(v)) = xattr::get(abs, &n)
            {
                xattrs.insert(s.to_string(), crate::scan::b64_encode(&v));
            }
        }
    }
    Ok(crate::plan::Meta {
        mode: md.mode() & 0o7777,
        mtime,
        xattrs: if xattrs.is_empty() {
            None
        } else {
            Some(xattrs)
        },
    })
}

/// Extract one named member of a stamped archive into `dest`.
fn extract_member(archive: &Path, kind: ArchiveKind, member: &str, dest: &Path) -> Result<()> {
    match kind {
        ArchiveKind::Zip => {
            let file = fs::File::open(archive)?;
            let mut za = zip::ZipArchive::new(file)?;
            let mut f = za.by_name(member)?;
            let mut w = fs::File::create(dest)?;
            std::io::copy(&mut f, &mut w)?;
            Ok(())
        }
        _ => {
            let file = fs::File::open(archive)?;
            let reader: Box<dyn Read> = match kind {
                ArchiveKind::TarZst => Box::new(zstd::stream::Decoder::new(file)?),
                ArchiveKind::TarGz => Box::new(flate2::read::GzDecoder::new(file)),
                ArchiveKind::Tar => Box::new(file),
                ArchiveKind::Zip => unreachable!(),
            };
            let mut ar = tar::Archive::new(reader);
            for entry in ar.entries()? {
                let mut e = entry?;
                let name = String::from_utf8_lossy(&e.path_bytes()).into_owned();
                let name = name.trim_start_matches("./").trim_end_matches('/').to_string();
                if name == member && e.header().entry_type() == tar::EntryType::Regular {
                    let mut w = fs::File::create(dest)?;
                    std::io::copy(&mut e, &mut w)?;
                    return Ok(());
                }
            }
            Err(Error::msg(format!(
                "member {member:?} not found in {}",
                archive.display()
            )))
        }
    }
}

/// Post-write check: the content that just landed at `abs` must carry the
/// expected hash. On mismatch the artifact we just created is removed
/// (removing our own freshly-created file is not user-data destruction)
/// and the op fails.
fn verify_written(
    abs: &Path,
    want: &Option<String>,
    canonical_max_size: u64,
) -> Result<Option<String>> {
    let got = hash_path(abs, canonical_max_size)?;
    if let Some(w) = want_tagged(want)
        && w != got
    {
        let _ = fs::remove_file(abs);
        return Err(Error::msg(format!(
            "{}: restored content hash mismatch (got {got}, want {w})",
            abs.display()
        )));
    }
    Ok(Some(got))
}

/// Execute one op against `root`; on success returns the done-line extras
/// (hash_after + inverse op for rollback).
fn exec_op(root: &Path, acc: &Accessor, op: &Op, canonical_max_size: u64) -> Result<Value> {
    match op {
        Op::Move { from, to, .. } => {
            let (f, t) = (root.join(from), root.join(to));
            fs::rename(&f, &t)?;
            // lstat: a moved symlink must not hash its target.
            let is_file = t
                .symlink_metadata()
                .map(|m| m.is_file())
                .unwrap_or(false);
            let hash_after = if is_file {
                Some(hash_path(&t, canonical_max_size)?)
            } else {
                None
            };
            Ok(json!({
                "hash_after": hash_after,
                "inverse": {"op": "MOVE", "from": to, "to": from},
            }))
        }
        Op::Copy { from, to, link, meta, .. } => {
            let (f, t) = (root.join(from), root.join(to));
            if *link {
                fs::hard_link(&f, &t)?;
            } else {
                fs::copy(&f, &t)?;
            }
            if let Some(m) = meta {
                apply_meta(&t, m, false)?;
            }
            let Op::Copy { hash, .. } = op else { unreachable!() };
            let hash_after = verify_written(&t, &Some(hash.clone()), canonical_max_size)?;
            Ok(json!({
                "hash_after": hash_after,
                "inverse": {"op": "REMOVE", "path": to},
            }))
        }
        Op::Restore { to, source, hash, meta, .. } => {
            let t = root.join(to);
            if let Some(s) = source.strip_prefix("tree:") {
                let base = match acc {
                    Accessor::Tree(b) => b,
                    _ => return Err(Error::msg("plan source mismatch: tree source unavailable")),
                };
                fs::copy(base.join(s), &t)?;
            } else if let Some(m) = source.strip_prefix("member:") {
                match acc {
                    Accessor::Archive(a, kind) => extract_member(a, *kind, m, &t)?,
                    _ => return Err(Error::msg("plan source mismatch: archive unavailable")),
                }
            } else if let Some(canon) = source.strip_prefix("link:") {
                fs::hard_link(root.join(canon), &t)?;
            } else {
                return Err(Error::msg(format!("unknown restore source {source:?}")));
            }
            if let Some(m) = meta {
                apply_meta(&t, m, false)?;
            }
            let hash_after = verify_written(&t, hash, canonical_max_size)?;
            Ok(json!({
                "hash_after": hash_after,
                "inverse": {"op": "REMOVE", "path": to},
            }))
        }
        Op::Quarantine { path, quarantine_dest, .. } => {
            let src = root.join(path);
            let dest = crate::quarantine::dest_path(root, quarantine_dest);
            if let Some(parent) = dest.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::rename(&src, &dest)?;
            // lstat: a quarantined symlink must not hash its target.
            let is_file = dest
                .symlink_metadata()
                .map(|m| m.is_file())
                .unwrap_or(false);
            let hash_after = if is_file {
                Some(hash_path(&dest, canonical_max_size)?)
            } else {
                None
            };
            Ok(json!({
                "hash_after": hash_after,
                "inverse": {"op": "MOVE", "from": quarantine_dest, "to": path},
            }))
        }
        Op::Conflict { .. } => {
            // Marker op — no mutation; resolution ops follow in sequence.
            Ok(json!({"inverse": null}))
        }
        Op::Mkdir { path, mode } => {
            let p = root.join(path);
            fs::create_dir_all(&p)?;
            fs::set_permissions(&p, fs::Permissions::from_mode(mode & 0o7777))?;
            Ok(json!({"inverse": {"op": "RMDIR", "path": path}}))
        }
        Op::PruneEmptyDir { path, mode } => {
            let p = root.join(path);
            // Capture the dir's mtime too — rollback must recreate it
            // bit-for-bit, and MKDIR's inverse payload carries mode alone.
            let mtime = fs::symlink_metadata(&p).ok().map(|md| {
                use std::os::unix::fs::MetadataExt;
                md.mtime() as f64 + md.mtime_nsec() as f64 * 1e-9
            });
            fs::remove_dir(&p)?;
            Ok(json!({"inverse": {"op": "MKDIR", "path": path, "mode": mode, "mtime": mtime}}))
        }
        Op::SetMeta { path, before: planned_before, after, .. } => {
            let p = root.join(path);
            let md = fs::symlink_metadata(&p)?;
            // Dirs: sibling ops bumped the live mtime already, so the live
            // `before` is polluted — the plan's before is the true pre-apply
            // meta. Files: live read is the truthful before (drift included).
            let before = if md.is_dir() {
                planned_before.clone()
            } else {
                read_meta(&p)?
            };
            let is_link = md.file_type().is_symlink();
            apply_meta(&p, after, is_link)?;
            let hash_after = if md.is_file() {
                Some(hash_path(&p, canonical_max_size)?)
            } else {
                None
            };
            Ok(json!({
                "hash_after": hash_after,
                "inverse": {"op": "SET_META", "path": path, "after": before},
            }))
        }
        Op::Relink { path, before, after, meta } => {
            let p = root.join(path);
            if before.is_some() {
                // precondition already verified it's a symlink → safe unlink.
                // Capture its meta first — a fresh symlink gets "now" mtime
                // and rollback must restore the pre-apply one.
                let old_meta = read_meta(&p)?;
                fs::remove_file(&p)?;
                std::os::unix::fs::symlink(after, &p)?;
                if let Some(m) = meta {
                    apply_meta(&p, m, true)?;
                }
                let inverse = json!({
                    "op": "RELINK", "path": path,
                    "before": after, "after": before, "meta": old_meta,
                });
                return Ok(json!({
                    "link_after": after,
                    "inverse": inverse,
                }));
            }
            std::os::unix::fs::symlink(after, &p)?;
            if let Some(m) = meta {
                apply_meta(&p, m, true)?;
            }
            let inverse = json!({"op": "REMOVE", "path": path});
            Ok(json!({
                "link_after": after,
                "inverse": inverse,
            }))
        }
    }
}

/// Revalidate an op's preconditions against the live tree. Returns
/// Err(reason) → the op is skipped with a warning (never executed blind).
fn precheck(root: &Path, op: &Op, canonical_max_size: u64) -> std::result::Result<(), String> {
    let absent = |rel: &str| -> std::result::Result<(), String> {
        if lstat(&root.join(rel)).is_some() {
            Err(format!("destination {rel} already exists (drift since planning)"))
        } else {
            Ok(())
        }
    };
    let present_file = |rel: &str, want: &Option<String>| -> std::result::Result<(), String> {
        let p = root.join(rel);
        let Some(md) = lstat(&p) else {
            return Err(format!("{rel} no longer exists (drift since planning)"));
        };
        if !md.is_file() {
            return Err(format!("{rel} is no longer a regular file"));
        }
        if let Some(h) = want {
            let got = crate::hash::hash_file(&p, canonical_max_size)
                .map(|d| d.hash)
                .map_err(|e| format!("hash {rel}: {e}"))?;
            if got != crate::hash::retrofit_tag(h) {
                return Err(format!("{rel} content changed since planning"));
            }
        }
        Ok(())
    };
    match op {
        Op::Move { from, to, hash } => {
            let f = root.join(from);
            let Some(md) = lstat(&f) else {
                return Err(format!("{from} no longer exists (drift since planning)"));
            };
            if hash.is_some() {
                present_file(from, hash)?;
            } else if md.file_type().is_symlink() {
                // link existence is the whole precondition
            } else if !md.is_dir() {
                return Err(format!("{from} changed type since planning"));
            }
            absent(to)
        }
        Op::Copy { from, to, hash, .. } => {
            present_file(from, &Some(hash.clone()))?;
            absent(to)
        }
        Op::Restore { to, source, blocked, .. } => {
            if *blocked {
                return Err("blocked: no content source".into());
            }
            if let Some(c) = source.strip_prefix("link:")
                && lstat(&root.join(c)).is_none()
            {
                return Err(format!("link source {c} does not exist yet"));
            }
            absent(to)
        }
        Op::Quarantine { path, quarantine_dest, hash } => {
            match lstat(&root.join(path)) {
                None => Err(format!("{path} no longer exists")),
                Some(md) if md.is_file() => {
                    present_file(path, hash)?;
                    absent(quarantine_dest)
                }
                Some(_) => absent(quarantine_dest),
            }
        }
        Op::Conflict { .. } => Ok(()),
        Op::Mkdir { path, .. } => absent(path),
        Op::PruneEmptyDir { path, .. } => {
            match lstat(&root.join(path)) {
                None => Err(format!("{path} already gone")),
                Some(md) if !md.is_dir() => Err(format!("{path} is no longer a dir")),
                Some(_) => {
                    // Re-checked empty at execution time (spec 005).
                    let mut rd = fs::read_dir(root.join(path))
                        .map_err(|e| format!("read {path}: {e}"))?;
                    if rd.next().is_some() {
                        Err(format!("{path} is not empty (drift since planning)"))
                    } else {
                        Ok(())
                    }
                }
            }
        }
        Op::SetMeta { path, .. } => match lstat(&root.join(path)) {
            None => Err(format!("{path} no longer exists")),
            Some(_) => Ok(()),
        },
        Op::Relink { path, before, .. } => match before {
            None => absent(path),
            Some(b) => {
                let p = root.join(path);
                match lstat(&p) {
                    None => Err(format!("{path} no longer exists")),
                    Some(md) if !md.file_type().is_symlink() => {
                        Err(format!("{path} is no longer a symlink — not touching it"))
                    }
                    Some(_) => {
                        let cur = fs::read_link(&p)
                            .map(|t| t.to_string_lossy().into_owned())
                            .unwrap_or_default();
                        if cur != *b {
                            Err(format!("{path} link target changed since planning"))
                        } else {
                            Ok(())
                        }
                    }
                }
            }
        },
    }
}

pub fn cmd_apply(plan_path: &Path, opts: &ApplyOpts) -> Result<i32> {
    let text = fs::read_to_string(plan_path)?;
    let plan = crate::plan::parse_plan(&text)?;
    let root = PathBuf::from(&plan.target_root);
    if !root.is_dir() {
        return Err(Error::usage(format!(
            "plan target {} is not a directory",
            root.display()
        )));
    }
    let n_blocked = plan
        .ops
        .iter()
        .filter(|o| matches!(&o.op, Op::Restore { blocked: true, .. }))
        .count();
    if n_blocked > 0 && !opts.skip_blocked {
        return Err(Error::usage(format!(
            "plan has {n_blocked} blocked ops (no content source); \
             re-run with --skip-blocked to apply the rest"
        )));
    }
    let acc = Accessor::from_plan(&plan)?;
    crate::ledger::migrate_state_dir(&root)?;
    let canonical_max_size = crate::config::Config::load(&root.join(crate::ledger::SPOOR_DIR))
        .unwrap_or_default()
        .canonical_max_size;
    let journal_dir = root.join(crate::ledger::SPOOR_DIR).join(crate::journal::JOURNAL_DIR);
    let phash = crate::plan::plan_hash(&plan.ops)?;

    // Resume detection: an unfinished journal for this plan → reuse it and
    // skip the seqs it already closed.
    let mut done: BTreeSet<u64> = BTreeSet::new();
    let mut journal = match crate::journal::find_resumable(&journal_dir, &phash)? {
        Some(path) => {
            for line in crate::journal::read(&path)? {
                if line.state == "done" || line.state == "skipped" {
                    done.insert(line.seq);
                }
            }
            eprintln!("resuming journal {}", path.display());
            Journal::resume(&path)?
        }
        None => {
            let id = crate::journal::new_id("apply");
            Journal::begin(
                &journal_dir,
                &id,
                json!({
                    "plan_hash": phash,
                    "plan": plan_path.display().to_string(),
                    "target_root": plan.target_root,
                }),
            )?
        }
    };
    eprintln!("journal: {}", journal.path.display());

    let mut failed: Vec<String> = Vec::new(); // failed prefixes
    let mut warnings: Vec<String> = Vec::new();
    let mut records: Vec<crate::quarantine::Record> = Vec::new();
    let mut counts = std::collections::BTreeMap::<String, u64>::new();
    let mut all_yes = opts.yes;
    let mut aborted = false;
    let total = plan.ops.len();

    for PlanOp { seq, op } in &plan.ops {
        if done.contains(seq) {
            *counts.entry("resumed-done".into()).or_default() += 1;
            continue;
        }
        if aborted {
            journal.outcome(*seq, op.name(), "skipped", json!({"note": "aborted"}))?;
            *counts.entry("skipped".into()).or_default() += 1;
            continue;
        }
        // Failed-subtree skipping: ops under a failed path prefix.
        if failed.iter().any(|p| {
            let kp = op.key_path();
            kp == p || kp.starts_with(&format!("{p}/"))
        }) {
            journal.outcome(*seq, op.name(), "skipped", json!({"note": "under failed subtree"}))?;
            *counts.entry("skipped".into()).or_default() += 1;
            continue;
        }
        if !all_yes {
            eprint!("op {seq}/{total}: {} — apply? [y/n/a/q] ", op.describe());
            use std::io::Write;
            std::io::stderr().flush()?;
            let mut line = String::new();
            let _ = std::io::stdin().read_line(&mut line)?;
            match line.trim() {
                "y" | "yes" => {}
                "a" | "all" => all_yes = true,
                "n" | "no" => {
                    journal.outcome(*seq, op.name(), "skipped", json!({"note": "declined"}))?;
                    *counts.entry("skipped".into()).or_default() += 1;
                    continue;
                }
                _ => {
                    aborted = true;
                    journal.outcome(*seq, op.name(), "skipped", json!({"note": "aborted"}))?;
                    *counts.entry("skipped".into()).or_default() += 1;
                    continue;
                }
            }
        }
        // WRITE-AHEAD: intent fsynced before any mutation.
        journal.intent(*seq, &serde_json::to_value(op)?)?;
        if let Err(reason) = precheck(&root, op, canonical_max_size) {
            let w = format!("op {seq} {}: skipped — {reason}", op.name());
            warnings.push(w.clone());
            eprintln!("warning: {w}");
            journal.outcome(*seq, op.name(), "skipped", json!({"reason": reason}))?;
            *counts.entry("skipped".into()).or_default() += 1;
            continue;
        }
        match exec_op(&root, &acc, op, canonical_max_size) {
            Ok(extra) => {
                if let Op::Quarantine { path, quarantine_dest, hash } = op {
                    records.push(crate::quarantine::Record {
                        path: path.clone(),
                        dest: quarantine_dest.clone(),
                        hash: hash.clone(),
                    });
                }
                journal.outcome(*seq, op.name(), "done", extra)?;
                *counts.entry("done".into()).or_default() += 1;
                if !opts.json && opts.yes {
                    println!("{seq:>4} {}", op.describe());
                }
            }
            Err(e) => {
                let w = format!("op {seq} {}: FAILED — {e}", op.describe());
                warnings.push(w.clone());
                eprintln!("error: {w}");
                journal.outcome(*seq, op.name(), "failed", json!({"error": e.to_string()}))?;
                failed.push(op.key_path().to_string());
                *counts.entry("failed".into()).or_default() += 1;
            }
        }
    }

    // Quarantine index (best-effort — the journal is the durable record).
    if let Some(first) = records.first()
        && let Some(batch) = first.dest.split('/').nth(2)
    {
        let _ = crate::quarantine::write_index(&root, batch, &records);
    }

    let failed_n = counts.get("failed").copied().unwrap_or(0);
    let end_state = if aborted {
        "aborted"
    } else if failed_n > 0 {
        "failed"
    } else {
        "ok"
    };
    journal.end(end_state)?;

    let skipped_n = counts.get("skipped").copied().unwrap_or(0);
    let done_n = counts.get("done").copied().unwrap_or(0) + counts.get("resumed-done").copied().unwrap_or(0);
    if opts.json {
        println!(
            "{}",
            serde_json::to_string(&json!({
                "journal": journal.id,
                "done": done_n,
                "skipped": skipped_n,
                "failed": failed_n,
                "quarantined": records.len(),
                "warnings": warnings,
            }))?
        );
    } else {
        println!(
            "apply: {done_n} done, {skipped_n} skipped, {failed_n} failed (journal {})",
            journal.id
        );
        if !records.is_empty() {
            println!("quarantined: {} paths under .spoor/quarantine/", records.len());
        }
        if root.join(crate::ledger::SPOOR_DIR).join("ledger.sqlite").exists() {
            eprintln!("note: run `spoor scan` to record these changes in the ledger");
        }
    }
    Ok(if aborted || failed_n > 0 { 1 } else { 0 })
}
