//! Foreign archive ingestion (spec 003).
//!
//! An archive without an embedded `manifest.json` is extracted into a
//! content cache at `$XDG_CACHE_HOME/spoor/ingest/<archive-hash>/` (default
//! `~/.cache/spoor/ingest/<archive-hash>/`), scanned exactly like a live
//! tree, and a synthetic manifest is written there marked
//! `"synthetic": true` with `"source_archive"`. Subsequent adapts hit the
//! cached manifest — no re-extraction, no re-hashing.
//!
//! This is the only place `compare` may write to disk.

use std::collections::HashMap;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};

use crate::error::{Error, Result};
use crate::manifest::{self, ParsedManifest};
use crate::source::ArchiveKind;

/// The embedded manifest of an archive, if it has one.
/// Reads only the `manifest.json` member; returns Ok(None) when absent.
pub fn embedded_manifest(path: &Path, kind: ArchiveKind) -> Result<Option<ParsedManifest>> {
    match kind {
        ArchiveKind::Zip => embedded_manifest_zip(path),
        _ => embedded_manifest_tar(path, kind),
    }
}

fn embedded_manifest_tar(path: &Path, kind: ArchiveKind) -> Result<Option<ParsedManifest>> {
    let mut ar = tar::Archive::new(tar_reader(path, kind)?);
    for entry in ar.entries()? {
        let mut e = entry?;
        let name = member_name(&e.path_bytes());
        if name == "manifest.json" {
            let mut text = String::new();
            e.read_to_string(&mut text)?;
            return Ok(Some(manifest::parse(&text)?));
        }
    }
    Ok(None)
}

fn embedded_manifest_zip(path: &Path) -> Result<Option<ParsedManifest>> {
    let file = fs::File::open(path)?;
    let mut za = zip::ZipArchive::new(file)?;
    for i in 0..za.len() {
        let mut f = za.by_index(i)?;
        if member_name(f.name()?.as_bytes()) == "manifest.json" {
            let mut text = String::new();
            f.read_to_string(&mut text)?;
            return Ok(Some(manifest::parse(&text)?));
        }
    }
    Ok(None)
}

/// Normalize an archive member name to our relative-path form: strip a
/// leading "./" and trailing "/". Returns "" for unusable names.
fn member_name(raw: &[u8]) -> String {
    String::from_utf8_lossy(raw)
        .trim_start_matches("./")
        .trim_end_matches('/')
        .to_string()
}

/// A member path is safe to extract iff every component is `Normal`
/// (rejects `..`, absolute prefixes, and root components).
fn safe_rel(name: &str) -> Option<PathBuf> {
    if name.is_empty() {
        return None;
    }
    let p = Path::new(name);
    if p.components()
        .all(|c| matches!(c, std::path::Component::Normal(_)))
    {
        Some(p.to_path_buf())
    } else {
        None
    }
}

fn tar_reader(path: &Path, kind: ArchiveKind) -> Result<Box<dyn Read>> {
    let file = fs::File::open(path)?;
    Ok(match kind {
        ArchiveKind::TarZst => Box::new(zstd::stream::Decoder::new(file)?),
        ArchiveKind::TarGz => Box::new(flate2::read::GzDecoder::new(file)),
        ArchiveKind::Tar => Box::new(file),
        ArchiveKind::Zip => unreachable!("zip has its own reader"),
    })
}

/// Ingest a foreign archive: extract → scan → synthetic manifest, cached by
/// the archive's BLAKE3 content hash. Returns the manifest (cached or fresh).
pub fn ingest(path: &Path, kind: ArchiveKind) -> Result<ParsedManifest> {
    let key = archive_key(path)?;
    let cache = ingest_cache_dir().join(&key);
    let cached = cache.join("manifest.json");
    let complete = cache.join("complete");
    if complete.exists() && cached.exists() {
        let text = fs::read_to_string(&cached)?;
        return manifest::parse(&text);
    }

    // Fresh ingest: wipe any partial cache, extract, scan, manifest.
    if cache.exists() {
        fs::remove_dir_all(&cache)?;
    }
    let content = cache.join("content");
    fs::create_dir_all(&content)?;
    match kind {
        ArchiveKind::Zip => extract_zip(path, &content, None)?,
        _ => extract_tar(path, kind, &content)?,
    }
    let cfg = crate::config::Config::default();
    let out = crate::scan::scan_tree(&content, &cfg, 0)?;
    for w in &out.warnings {
        eprintln!("warning: ingest: {w}");
    }
    let source_name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string());
    let text = manifest::manifest_json(
        &out.state,
        &source_name,
        false,
        chrono::Utc::now(),
        Some(&source_name),
    )?;
    fs::write(&cached, format!("{text}\n"))?;
    fs::write(&complete, b"")?;
    manifest::parse(&text)
}

/// The extracted-content dir of an ingested archive (after `ingest` ran).
/// Used by the reconciler to read desired files directly.
pub fn content_dir(path: &Path) -> Result<PathBuf> {
    Ok(ingest_cache_dir().join(archive_key(path)?).join("content"))
}

/// Ingest a multi-part group (spec 011 F4): parts extract into one content
/// dir and are scanned as a single logical archive. Member paths must be
/// disjoint across parts — an overlap means the user mixed files from
/// different exports, and that's a hard error naming the member.
pub fn ingest_group(paths: &[PathBuf]) -> Result<ParsedManifest> {
    let key = group_key(paths)?;
    let cache = ingest_cache_dir().join(&key);
    let cached = cache.join("manifest.json");
    let complete = cache.join("complete");
    if complete.exists() && cached.exists() {
        let text = fs::read_to_string(&cached)?;
        return manifest::parse(&text);
    }
    if cache.exists() {
        fs::remove_dir_all(&cache)?;
    }
    let content = cache.join("content");
    fs::create_dir_all(&content)?;
    let mut seen: HashMap<String, PathBuf> = HashMap::new();
    for part in paths {
        extract_zip(part, &content, Some(&mut seen))?;
    }
    let cfg = crate::config::Config::default();
    let out = crate::scan::scan_tree(&content, &cfg, 0)?;
    for w in &out.warnings {
        eprintln!("warning: ingest: {w}");
    }
    let source_name = match paths.first().and_then(|p| p.file_name()) {
        Some(n) => format!("{} (+{} parts)", n.to_string_lossy(), paths.len() - 1),
        None => String::new(),
    };
    let text = manifest::manifest_json(
        &out.state,
        &source_name,
        false,
        chrono::Utc::now(),
        Some(&source_name),
    )?;
    fs::write(&cached, format!("{text}\n"))?;
    fs::write(&complete, b"")?;
    manifest::parse(&text)
}

/// The extracted-content dir of an ingested group (after `ingest_group`
/// ran). Used by the reconciler to read desired files directly.
pub fn group_content_dir(paths: &[PathBuf]) -> Result<PathBuf> {
    Ok(ingest_cache_dir().join(group_key(paths)?).join("content"))
}

/// Group cache key: BLAKE3 over the part files' bytes in part order —
/// any reorder, missing, or altered part changes the key.
fn group_key(paths: &[PathBuf]) -> Result<String> {
    let mut h = blake3::Hasher::new();
    for p in paths {
        let mut f = fs::File::open(p)?;
        std::io::copy(&mut f, &mut HashWriter(&mut h))?;
    }
    Ok(h.finalize().to_hex().to_string())
}

/// BLAKE3 hex of the archive file itself — the cache key.
fn archive_key(path: &Path) -> Result<String> {
    let mut h = blake3::Hasher::new();
    let mut f = fs::File::open(path)?;
    std::io::copy(&mut f, &mut HashWriter(&mut h))?;
    Ok(h.finalize().to_hex().to_string())
}

fn ingest_cache_dir() -> PathBuf {
    let base = std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cache")))
        .unwrap_or_else(std::env::temp_dir);
    base.join("spoor").join("ingest")
}

struct HashWriter<'a>(&'a mut blake3::Hasher);
impl std::io::Write for HashWriter<'_> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.update(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

// ---------- extraction ----------

/// Appended to member-level extraction failures (spec 011 F2): the common
/// real-world cause is a cloud drive rewriting the archive mid-read.
const SYNC_HINT: &str = "if this file is in a cloud-synced folder, \
    it may have been read mid-rewrite — retry shortly";

/// Corrupt-member error (spec 011 F2): names the member plus the expected
/// CRC when the format records one, then the cloud-sync hint. Fail-hard is
/// preserved — this is still `Err`, just diagnosable.
fn corrupt_member(
    archive: &Path,
    member: &str,
    crc: Option<u32>,
    e: impl std::fmt::Display,
) -> Error {
    let mut m = format!("extract member {member} from {}: {e}", archive.display());
    if let Some(c) = crc {
        m.push_str(&format!("; expected crc32 {c:#010x}"));
    }
    m.push_str("; ");
    m.push_str(SYNC_HINT);
    Error::msg(m)
}

/// Restore a member's mode and mtime so the extracted tree scans the same
/// metadata the archive recorded (keeps `compare` meta fields honest).
/// Directory meta must go through this only in a post-pass — creating
/// members inside a dir later would re-bump its mtime.
fn apply_tar_meta(e: &tar::Entry<'_, impl Read>, out: &Path) {
    use std::os::unix::fs::PermissionsExt;
    if let Ok(mode) = e.header().mode() {
        let _ = fs::set_permissions(out, fs::Permissions::from_mode(mode & 0o7777));
    }
    if let Ok(mtime) = e.header().mtime() {
        let ft = filetime::FileTime::from_unix_time(mtime as i64, 0);
        let is_link = matches!(
            e.header().entry_type(),
            tar::EntryType::Symlink | tar::EntryType::Link
        );
        if is_link {
            let _ = filetime::set_symlink_file_times(out, ft, ft);
        } else {
            let _ = filetime::set_file_times(out, ft, ft);
        }
    }
}

fn extract_tar(path: &Path, kind: ArchiveKind, dest: &Path) -> Result<()> {
    let mut ar = tar::Archive::new(tar_reader(path, kind)?);
    // Hard links are materialized after all regular members exist.
    let mut links: Vec<(String, String)> = Vec::new();
    // (mode, mtime_secs) per dir, applied once all members are extracted.
    let mut dir_meta: Vec<(PathBuf, u32, u64)> = Vec::new();
    for entry in ar
        .entries()
        .map_err(|e| corrupt_member(path, "<header>", None, e))?
    {
        let mut e = entry.map_err(|e| corrupt_member(path, "<header>", None, e))?;
        let name = member_name(&e.path_bytes());
        let Some(rel) = safe_rel(&name) else { continue };
        let out = dest.join(&rel);
        match e.header().entry_type() {
            tar::EntryType::Directory => {
                fs::create_dir_all(&out)?;
                dir_meta.push((
                    out.clone(),
                    e.header().mode().unwrap_or(0o755),
                    e.header().mtime().unwrap_or(0),
                ));
            }
            tar::EntryType::Regular => {
                if let Some(parent) = out.parent() {
                    fs::create_dir_all(parent)?;
                }
                let mut w = fs::File::create(&out)?;
                std::io::copy(&mut e, &mut w)
                    .map_err(|e| corrupt_member(path, &name, None, e))?;
            }
            tar::EntryType::Symlink => {
                if let Some(parent) = out.parent() {
                    fs::create_dir_all(parent)?;
                }
                let target = e
                    .link_name()?
                    .map(|p| p.to_string_lossy().into_owned())
                    .unwrap_or_default();
                let _ = fs::remove_file(&out);
                std::os::unix::fs::symlink(&target, &out)?;
            }
            tar::EntryType::Link => {
                let target = e
                    .link_name()?
                    .map(|p| member_name(p.as_os_str().as_encoded_bytes()))
                    .unwrap_or_default();
                links.push((name, target));
            }
            _ => {} // fifos/devices/etc: not ledger entry types; skip.
        }
        if e.header().entry_type() != tar::EntryType::Directory
            && out.symlink_metadata().is_ok()
        {
            apply_tar_meta(&e, &out);
        }
    }
    for (name, target) in links {
        let Some(rel) = safe_rel(&name) else { continue };
        let Some(trel) = safe_rel(&target) else { continue };
        let to = dest.join(&trel);
        if to.is_file() {
            let out = dest.join(&rel);
            if let Some(parent) = out.parent() {
                fs::create_dir_all(parent)?;
            }
            let _ = fs::remove_file(&out);
            fs::hard_link(&to, &out)?;
        }
    }
    // Post-pass: dir mtimes/modes now that no member can re-bump them.
    {
        use std::os::unix::fs::PermissionsExt;
        for (dir, mode, mtime) in dir_meta {
            let _ = fs::set_permissions(&dir, fs::Permissions::from_mode(mode & 0o7777));
            let ft = filetime::FileTime::from_unix_time(mtime as i64, 0);
            let _ = filetime::set_file_times(&dir, ft, ft);
        }
    }
    Ok(())
}

/// Convert a zip DOS timestamp to unix seconds. Per the zip format the fields
/// are LOCAL wall-clock time (2 s granularity), so resolve them in the host
/// timezone like unzip does.
fn zip_unix_time(dt: zip::DateTime) -> Option<i64> {
    use chrono::TimeZone;
    let d = chrono::NaiveDate::from_ymd_opt(dt.year().into(), dt.month().into(), dt.day().into())?;
    let ndt = d.and_hms_opt(dt.hour().into(), dt.minute().into(), dt.second().into())?;
    match chrono::Local.from_local_datetime(&ndt) {
        chrono::LocalResult::Single(t) | chrono::LocalResult::Ambiguous(t, _) => {
            Some(t.timestamp())
        }
        chrono::LocalResult::None => None,
    }
}

fn extract_zip(
    path: &Path,
    dest: &Path,
    dup: Option<&mut HashMap<String, PathBuf>>,
) -> Result<()> {
    let file = fs::File::open(path)?;
    let mut za = zip::ZipArchive::new(file)?;
    // Dir meta applied in a post-pass (see extract_tar).
    let mut dir_meta: Vec<(PathBuf, u32, i64)> = Vec::new();
    let mut dup = dup;
    for i in 0..za.len() {
        let mut f = za
            .by_index(i)
            .map_err(|e| corrupt_member(path, &format!("member #{i}"), None, e))?;
        let name = member_name(f.name_raw());
        let Some(rel) = safe_rel(&name) else { continue };
        // Multi-part groups must have disjoint member paths (spec 011 F4):
        // a repeated member means the user grabbed files from different
        // exports — hard error naming the duplicated member.
        if let Some(dup) = dup.as_deref_mut() {
            if let Some(first) = dup.get(&name) {
                return Err(Error::msg(format!(
                    "multi-part archive group: member {name} appears in both {} and {}",
                    first.display(),
                    path.display()
                )));
            }
            dup.insert(name.clone(), path.to_path_buf());
        }
        let out = dest.join(&rel);
        let is_dir = f.is_dir() || f.name_raw().last() == Some(&b'/');
        if is_dir {
            fs::create_dir_all(&out)?;
            dir_meta.push((
                out,
                f.unix_mode().unwrap_or(0o755),
                f.last_modified().and_then(zip_unix_time).unwrap_or(0),
            ));
            continue;
        }
        if let Some(parent) = out.parent() {
            fs::create_dir_all(parent)?;
        }
        // zip unix mode S_IFLNK: member content is the verbatim target.
        if f.unix_mode().is_some_and(|m| m & 0o170000 == 0o120000) {
            let mut target = String::new();
            f.read_to_string(&mut target)
                .map_err(|e| corrupt_member(path, &name, Some(f.crc32()), e))?;
            let _ = fs::remove_file(&out);
            std::os::unix::fs::symlink(&target, &out)?;
        } else {
            let mut w = fs::File::create(&out)?;
            std::io::copy(&mut f, &mut w)
                .map_err(|e| corrupt_member(path, &name, Some(f.crc32()), e))?;
        }
        // Restore mode + mtime (zip stores 2s-granularity DOS timestamps).
        if let Some(mode) = f.unix_mode() {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&out, fs::Permissions::from_mode(mode & 0o7777));
        }
        if let Some(secs) = f.last_modified().and_then(zip_unix_time) {
            let ft = filetime::FileTime::from_unix_time(secs, 0);
            let _ = filetime::set_file_times(&out, ft, ft);
        }
    }
    // Post-pass: dir mtimes/modes now that no member can re-bump them.
    {
        use std::os::unix::fs::PermissionsExt;
        for (dir, mode, secs) in dir_meta {
            let _ = fs::set_permissions(&dir, fs::Permissions::from_mode(mode & 0o7777));
            let ft = filetime::FileTime::from_unix_time(secs, 0);
            let _ = filetime::set_file_times(&dir, ft, ft);
        }
    }
    Ok(())
}
