//! `spoor verify <source>` — rehash contents and check against a manifest
//! or ledger (specs 001/003).
//!
//! Per-entry verdicts: OK / HASH_MISMATCH / MISSING / EXTRA.
//! Exit 0 when every entry is OK; exit 1 on any failure.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::Read;
use std::path::Path;

use serde_json::{json, Value};

use crate::error::{Error, Result};
use crate::manifest::{self, ParsedManifest};
use crate::scan::EntryType;
use crate::source::{ArchiveKind, SourceRef};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    Ok,
    HashMismatch,
    Missing,
    Extra,
}

impl Verdict {
    fn as_str(&self) -> &'static str {
        match self {
            Verdict::Ok => "OK",
            Verdict::HashMismatch => "HASH_MISMATCH",
            Verdict::Missing => "MISSING",
            Verdict::Extra => "EXTRA",
        }
    }
}

pub struct VerdictRow {
    pub path: String,
    pub verdict: Verdict,
    pub note: String,
}

pub struct VerifyReport {
    pub rows: Vec<VerdictRow>,
    pub ok: usize,
    pub mismatched: usize,
    pub missing: usize,
    pub extra: usize,
}

impl VerifyReport {
    fn from_rows(rows: Vec<VerdictRow>) -> Self {
        let mut r = VerifyReport {
            rows,
            ok: 0,
            mismatched: 0,
            missing: 0,
            extra: 0,
        };
        for row in &r.rows {
            match row.verdict {
                Verdict::Ok => r.ok += 1,
                Verdict::HashMismatch => r.mismatched += 1,
                Verdict::Missing => r.missing += 1,
                Verdict::Extra => r.extra += 1,
            }
        }
        r
    }

    pub fn clean(&self) -> bool {
        self.mismatched == 0 && self.missing == 0 && self.extra == 0
    }

    fn to_json(&self) -> Value {
        json!({
            "summary": {
                "ok": self.ok,
                "hash_mismatch": self.mismatched,
                "missing": self.missing,
                "extra": self.extra,
            },
            "entries": self.rows.iter().map(|r| json!({
                "path": r.path,
                "verdict": r.verdict.as_str(),
                "note": r.note,
            })).collect::<Vec<_>>(),
        })
    }
}

/// `spoor verify <source>`
pub fn cmd_verify(root: &Path, source: &str, jobs: usize, json: bool, quiet: bool) -> Result<i32> {
    match crate::source::resolve(root, source, true)? {
        SourceRef::Archive(path, kind) => {
            // No live-tree context for archive members — the tree's config
            // when one is nearby, else the default cap (spec 016).
            let cap = crate::config::Config::load(&root.join(crate::ledger::SPOOR_DIR))
                .unwrap_or_default()
                .canonical_max_size;
            verify_archive(&path, kind, json, quiet, cap)
        }
        SourceRef::Dir(dir) | SourceRef::Ledger(dir) => verify_live(&dir, jobs, json, quiet),
        SourceRef::Manifest(path) | SourceRef::Checkpoint(path) => Err(Error::usage(format!(
            "{} is a manifest without content — verify needs content to check \
             (compare-only source)",
            path.display()
        ))),
        SourceRef::ArchiveGroup(parts) => {
            // Split exports are always foreign (spec 011 F4): their
            // manifest is synthetic — verify is meaningless (spec 003).
            let msg = format!(
                "{}: multi-part group has no embedded manifest — \
                 verify is meaningless for synthetic manifests",
                parts[0].display()
            );
            if json {
                println!(
                    "{}",
                    serde_json::to_string(&json!({"synthetic": true, "note": msg}))?
                );
            } else if !quiet {
                println!("{msg}");
            }
            Ok(0)
        }
    }
}

fn report_out(report: &VerifyReport, json: bool, quiet: bool, what: &str) -> Result<i32> {
    if json {
        println!("{}", serde_json::to_string(&report.to_json())?);
    } else if !quiet {
        for r in &report.rows {
            if r.verdict == Verdict::Ok {
                continue;
            }
            if r.note.is_empty() {
                println!("{:>13} {}", r.verdict.as_str(), r.path);
            } else {
                println!("{:>13} {} ({})", r.verdict.as_str(), r.path, r.note);
            }
        }
        println!(
            "{}: {} ok, {} mismatched, {} missing, {} extra",
            what, report.ok, report.mismatched, report.missing, report.extra
        );
    }
    Ok(if report.clean() { 0 } else { 1 })
}

// ---------- archive verify ----------

fn verify_archive(
    path: &Path,
    kind: ArchiveKind,
    json: bool,
    quiet: bool,
    canonical_max_size: u64,
) -> Result<i32> {
    // No embedded manifest → foreign archive. Its manifest is synthetic, and
    // verify is meaningless for synthetic manifests (spec 003): report so.
    if crate::ingest::embedded_manifest(path, kind)?.is_none() {
        let msg = format!(
            "{}: no embedded manifest — verify is meaningless for synthetic manifests",
            path.display()
        );
        if json {
            println!("{}", serde_json::to_string(&json!({"synthetic": true, "note": msg}))?);
        } else if !quiet {
            println!("{msg}");
        }
        return Ok(0);
    }
    match kind {
        ArchiveKind::Zip => verify_zip(path, json, quiet, canonical_max_size),
        _ => verify_tar(path, kind, json, quiet, canonical_max_size),
    }
}

fn verify_tar(
    path: &Path,
    kind: ArchiveKind,
    json: bool,
    quiet: bool,
    canonical_max_size: u64,
) -> Result<i32> {
    let file = File::open(path)?;
    let reader: Box<dyn Read> = match kind {
        ArchiveKind::TarZst => Box::new(zstd::stream::Decoder::new(file)?),
        ArchiveKind::TarGz => Box::new(flate2::read::GzDecoder::new(file)),
        ArchiveKind::Tar => Box::new(file),
        ArchiveKind::Zip => unreachable!(),
    };
    let mut ar = tar::Archive::new(reader);
    let mut manifest: Option<ParsedManifest> = None;
    // tar entries are stream-backed: read each member inline during iteration.
    let mut member_types: BTreeMap<String, tar::EntryType> = BTreeMap::new();
    let mut member_hashes: BTreeMap<String, String> = BTreeMap::new();
    let mut member_links: BTreeMap<String, String> = BTreeMap::new();
    // First member named manifest.json is the embedded manifest (we always
    // write it first; a foreign archive may lack one → P2 ingest).
    for (i, entry) in ar.entries()?.enumerate() {
        let mut e = entry?;
        let name = e.path_bytes();
        let name = String::from_utf8_lossy(&name).into_owned();
        let name = name.trim_start_matches("./").trim_end_matches('/').to_string();
        if i == 0 && name == "manifest.json" {
            let mut text = String::new();
            e.read_to_string(&mut text)?;
            manifest = Some(manifest::parse(&text)?);
            continue;
        }
        let hdr_type = e.header().entry_type();
        member_types.insert(name.clone(), hdr_type);
        if hdr_type == tar::EntryType::Regular {
            let len = e.header().size()?;
            let h = crate::hash::hash_member_stream(&mut e, len, canonical_max_size)?;
            member_hashes.insert(name, h);
        } else if hdr_type == tar::EntryType::Symlink || hdr_type == tar::EntryType::Link {
            let target = e
                .link_name()?
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_default();
            member_links.insert(name, target);
        }
    }
    let Some(m) = manifest else {
        return Err(Error::usage(format!(
            "{} has no embedded manifest.json — foreign archive ingestion is \
             not in this build",
            path.display()
        )));
    };
    let expected: BTreeMap<String, &manifest::ParsedEntry> =
        m.entries.iter().map(|e| (e.path.clone(), e)).collect();
    let mut rows: Vec<VerdictRow> = Vec::new();
    for (name, hdr_type) in &member_types {
        match expected.get(name) {
            None => rows.push(VerdictRow {
                path: name.clone(),
                verdict: Verdict::Extra,
                note: format!("{hdr_type:?}"),
            }),
            Some(exp) => {
                let (verdict, note) =
                    check_tar_member(name, *hdr_type, exp, &member_hashes, &member_links);
                rows.push(VerdictRow {
                    path: name.clone(),
                    verdict,
                    note,
                });
            }
        }
    }
    for (p, exp) in &expected {
        if !member_types.contains_key(p) {
            rows.push(VerdictRow {
                path: p.clone(),
                verdict: Verdict::Missing,
                note: exp.etype.clone(),
            });
        }
    }
    rows.sort_by(|a, b| a.path.cmp(&b.path));
    let report = VerifyReport::from_rows(rows);
    report_out(&report, json, quiet, &format!("verify {}", path.display()))
}

fn check_tar_member(
    name: &str,
    hdr_type: tar::EntryType,
    exp: &manifest::ParsedEntry,
    member_hashes: &BTreeMap<String, String>,
    member_links: &BTreeMap<String, String>,
) -> (Verdict, String) {
    match exp.etype.as_str() {
        "file" => {
            if hdr_type != tar::EntryType::Regular {
                return (Verdict::HashMismatch, format!("type {hdr_type:?}"));
            }
            match member_hashes.get(name) {
                Some(h) if exp.hash.as_deref() == Some(h.as_str()) => {
                    (Verdict::Ok, String::new())
                }
                _ => (Verdict::HashMismatch, "content".into()),
            }
        }
        "hardlink" => {
            // Packed either as a Link member (hash = linked member's content)
            // or as a duplicated Regular member.
            if hdr_type == tar::EntryType::Link {
                let target = member_links.get(name).cloned().unwrap_or_default();
                match member_hashes.get(&target) {
                    Some(h) if exp.hash.as_deref() == Some(h.as_str()) => {
                        (Verdict::Ok, String::new())
                    }
                    _ => (
                        Verdict::HashMismatch,
                        format!("link target {target:?}"),
                    ),
                }
            } else if hdr_type == tar::EntryType::Regular {
                match member_hashes.get(name) {
                    Some(h) if exp.hash.as_deref() == Some(h.as_str()) => {
                        (Verdict::Ok, String::new())
                    }
                    _ => (Verdict::HashMismatch, "content".into()),
                }
            } else {
                (Verdict::HashMismatch, format!("type {hdr_type:?}"))
            }
        }
        "dir" => {
            if hdr_type == tar::EntryType::Directory {
                (Verdict::Ok, String::new())
            } else {
                (Verdict::HashMismatch, format!("type {hdr_type:?}"))
            }
        }
        "symlink" => {
            if hdr_type != tar::EntryType::Symlink {
                return (Verdict::HashMismatch, format!("type {hdr_type:?}"));
            }
            let target = member_links.get(name).cloned().unwrap_or_default();
            if exp.link_target.as_deref() == Some(target.as_str()) {
                (Verdict::Ok, String::new())
            } else {
                (Verdict::HashMismatch, format!("target {target:?}"))
            }
        }
        other => (Verdict::HashMismatch, format!("unknown type {other:?}")),
    }
}

fn verify_zip(
    path: &Path,
    json: bool,
    quiet: bool,
    canonical_max_size: u64,
) -> Result<i32> {
    let file = File::open(path)?;
    let mut za = zip::ZipArchive::new(file)?;
    let mut manifest: Option<ParsedManifest> = None;
    // member index 0 = embedded manifest (stamp writes it first)
    let mut seen: BTreeMap<String, Verdict> = BTreeMap::new();
    let mut member_meta: Vec<(String, Option<u32>, bool)> = Vec::new(); // (name, unix_mode, is_dir)
    let mut member_hashes: BTreeMap<String, String> = BTreeMap::new();
    for i in 0..za.len() {
        let mut f = za.by_index(i)?;
        let name = f.name()?.trim_start_matches("./").to_string();
        let is_dir = f.is_dir() || name.ends_with('/');
        let name = name.trim_end_matches('/').to_string();
        if i == 0 && name == "manifest.json" {
            let mut text = String::new();
            f.read_to_string(&mut text)?;
            manifest = Some(manifest::parse(&text)?);
            continue;
        }
        let mode = f.unix_mode();
        member_meta.push((name.clone(), mode, is_dir));
        if !is_dir {
            // A symlink member's content is the target text — raw bytes,
            // never a candidate for canonicalization.
            let h = if mode.is_some_and(|m| m & 0o170000 == 0o120000) {
                let mut hasher = blake3::Hasher::new();
                std::io::copy(&mut f, &mut hasher)?;
                format!("b3:{}", hasher.finalize().to_hex())
            } else {
                let len = f.size();
                crate::hash::hash_member_stream(&mut f, len, canonical_max_size)?
            };
            member_hashes.insert(name, h);
        }
    }
    let Some(m) = manifest else {
        return Err(Error::usage(format!(
            "{} has no embedded manifest.json — foreign archive ingestion is \
             not in this build",
            path.display()
        )));
    };
    let expected: BTreeMap<String, &manifest::ParsedEntry> =
        m.entries.iter().map(|e| (e.path.clone(), e)).collect();
    let mut rows: Vec<VerdictRow> = Vec::new();
    for (name, mode, is_dir) in member_meta {
        match expected.get(&name) {
            None => {
                seen.insert(name.clone(), Verdict::Extra);
                rows.push(VerdictRow {
                    path: name,
                    verdict: Verdict::Extra,
                    note: String::new(),
                });
            }
            Some(exp) => {
                let (verdict, note) = match exp.etype.as_str() {
                    "dir" => {
                        if is_dir {
                            (Verdict::Ok, String::new())
                        } else {
                            (Verdict::HashMismatch, "type: dir expected".into())
                        }
                    }
                    "symlink" => {
                        let is_link = mode.is_some_and(|m| m & 0o170000 == 0o120000);
                        if !is_link {
                            (Verdict::HashMismatch, "type: symlink expected".into())
                        } else {
                            // A zip symlink member's content is the verbatim
                            // target; compare via content hash.
                            let want = format!(
                                "b3:{}",
                                crate::hash::hash_bytes(
                                    exp.link_target.as_deref().unwrap_or("").as_bytes()
                                )
                            );
                            if member_hashes.get(&name).map(String::as_str)
                                == Some(want.as_str())
                            {
                                (Verdict::Ok, String::new())
                            } else {
                                (Verdict::HashMismatch, "target".into())
                            }
                        }
                    }
                    _ => {
                        let h = member_hashes.get(&name).map(String::as_str);
                        if h == exp.hash.as_deref() {
                            (Verdict::Ok, String::new())
                        } else {
                            (Verdict::HashMismatch, "content".into())
                        }
                    }
                };
                seen.insert(name.clone(), verdict);
                rows.push(VerdictRow {
                    path: name,
                    verdict,
                    note,
                });
            }
        }
    }
    for (p, exp) in &expected {
        if !seen.contains_key(p) {
            rows.push(VerdictRow {
                path: p.clone(),
                verdict: Verdict::Missing,
                note: exp.etype.clone(),
            });
        }
    }
    rows.sort_by(|a, b| a.path.cmp(&b.path));
    let report = VerifyReport::from_rows(rows);
    report_out(&report, json, quiet, &format!("verify {}", path.display()))
}

// ---------- live-tree verify ----------

/// Rehash the live tree and check every ledger entry's hash/size/target.
/// Records a `scans` row with trigger 'verify'.
fn verify_live(dir: &Path, jobs: usize, json: bool, quiet: bool) -> Result<i32> {
    let dir = dir.canonicalize()?;
    crate::ledger::migrate_state_dir(&dir)?;
    let state_dir = dir.join(".spoor");
    if !state_dir.join("ledger.sqlite").exists() {
        return Err(Error::usage(format!(
            "{} has no .spoor ledger to verify against (run `spoor init`)",
            dir.display()
        )));
    }
    let cfg = crate::config::Config::load(&state_dir)?;
    let ledger = crate::ledger::Ledger::open(&dir)?;
    let prev = ledger.load_entries()?;
    let scan_id = ledger.begin_scan("verify", &ledger.current_branch()?)?;
    let out = match crate::scan::scan_tree(&dir, &cfg, jobs) {
        Ok(o) => o,
        Err(e) => {
            let _ = ledger.finish_scan(scan_id, 0, 0, 0, "interrupted");
            return Err(e);
        }
    };
    let mut rows: Vec<VerdictRow> = Vec::new();
    for (p, oe) in &prev.present {
        match out.state.entries.get(p) {
            None => rows.push(VerdictRow {
                path: p.clone(),
                verdict: Verdict::Missing,
                note: oe.etype.as_str().to_string(),
            }),
            Some(ne) => {
                let (v, note) = check_live_entry(oe, ne);
                rows.push(VerdictRow {
                    path: p.clone(),
                    verdict: v,
                    note,
                });
            }
        }
    }
    for p in out.state.entries.keys() {
        if !prev.present.contains_key(p) {
            rows.push(VerdictRow {
                path: p.clone(),
                verdict: Verdict::Extra,
                note: out.state.entries[p].etype.as_str().to_string(),
            });
        }
    }
    ledger.finish_scan(
        scan_id,
        out.state.count_files() as i64,
        out.state.count_dirs() as i64,
        out.state.total_bytes() as i64,
        "ok",
    )?;
    rows.sort_by(|a, b| a.path.cmp(&b.path));
    let report = VerifyReport::from_rows(rows);
    report_out(&report, json, quiet, &format!("verify {}", dir.display()))
}

fn check_live_entry(old: &crate::scan::Entry, new: &crate::scan::Entry) -> (Verdict, String) {
    if old.etype != new.etype {
        return (
            Verdict::HashMismatch,
            format!("type: {} -> {}", old.etype.as_str(), new.etype.as_str()),
        );
    }
    match new.etype {
        EntryType::File | EntryType::Hardlink => {
            if old.hash == new.hash {
                (Verdict::Ok, String::new())
            } else {
                (Verdict::HashMismatch, "content".into())
            }
        }
        EntryType::Symlink => {
            if old.link_target == new.link_target {
                (Verdict::Ok, String::new())
            } else {
                (Verdict::HashMismatch, "target".into())
            }
        }
        EntryType::Dir => (Verdict::Ok, String::new()),
    }
}
