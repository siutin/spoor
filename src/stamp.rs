//! `spoor stamp` — snapshot bundle writing (spec 003).
//!
//! Bundle layout: `manifest.json` always first member at archive root, then
//! tree contents under their relative paths. Members are written sorted with
//! normalized metadata (mtime 0, uid/gid 0) so identical trees yield
//! identical archives except `created_at` in the embedded manifest.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{self, Read, Write};
use std::path::Path;

use clap::ValueEnum;

use crate::error::{Error, Result};
use crate::scan::{Entry, EntryType, TreeState};

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum StampFormat {
    /// tar + zstd (default)
    #[value(name = "tar.zst")]
    TarZst,
    /// zip archive
    Zip,
}

pub struct StampOpts {
    /// Explicit format; `None` → infer from the output extension.
    pub format: Option<StampFormat>,
    pub manifest_only: bool,
    pub no_chunks: bool,
    pub label: Option<String>,
}

/// Hash-verifying reader: updates a blake3 hasher as bytes flow into the
/// archive, so stamped content is checked against the ledger manifest.
struct HashingReader<R: Read> {
    inner: R,
    hasher: blake3::Hasher,
}

impl<R: Read> Read for HashingReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buf)?;
        if n > 0 {
            self.hasher.update(&buf[..n]);
        }
        Ok(n)
    }
}

/// Map each hardlink entry to its canonical member path (the bytewise-first
/// path of its (dev,inode) group — the `file`-typed member).
fn hardlink_canonicals(state: &TreeState) -> BTreeMap<String, String> {
    let mut groups: BTreeMap<(u64, u64), Vec<&String>> = BTreeMap::new();
    for (p, e) in &state.entries {
        if e.etype.carries_content() && e.nlink.is_some_and(|n| n > 1)
            && let (Some(d), Some(i)) = (e.dev, e.inode) {
                groups.entry((d, i)).or_default().push(p);
            }
    }
    let mut out = BTreeMap::new();
    for members in groups.values() {
        if members.len() > 1 {
            let canonical = (*members.iter().min().unwrap()).clone();
            for m in members {
                if **m != canonical {
                    out.insert((*m).clone(), canonical.clone());
                }
            }
        }
    }
    out
}

/// `spoor stamp <output> [--format ...] [--manifest-only] [--no-chunks]`
pub fn cmd_stamp(root: &Path, output: &Path, opts: &StampOpts, quiet: bool) -> Result<i32> {
    let ledger = crate::ledger::Ledger::open(root)?;
    let state = ledger.load_tree()?;
    let label = opts
        .label
        .clone()
        .unwrap_or_else(|| crate::manifest::default_label(root));
    let manifest_text =
        crate::manifest::manifest_json(&state, &label, opts.no_chunks, chrono::Utc::now(), None)?;

    if opts.manifest_only {
        std::fs::write(output, format!("{manifest_text}\n"))?;
        if !quiet {
            eprintln!("wrote manifest-only snapshot to {}", output.display());
        }
        return Ok(0);
    }

    let format = match opts.format {
        Some(f) => f,
        None => infer_format(output)?,
    };
    let canonical_max_size =
        crate::config::Config::load(&root.join(crate::ledger::SPOOR_DIR))?.canonical_max_size;
    match format {
        StampFormat::TarZst => {
            stamp_tar_zst(root, &state, &manifest_text, output, quiet, canonical_max_size)?
        }
        StampFormat::Zip => {
            stamp_zip(root, &state, &manifest_text, output, quiet, canonical_max_size)?
        }
    }
    Ok(0)
}

/// Infer the bundle format from the output filename: `.zip` → zip;
/// `.tar.zst` / `.tzst` → tar+zstd. Anything else needs an explicit
/// `--format`.
fn infer_format(output: &Path) -> Result<StampFormat> {
    let name = output
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    if name.ends_with(".zip") {
        Ok(StampFormat::Zip)
    } else if name.ends_with(".tar.zst") || name.ends_with(".tzst") {
        Ok(StampFormat::TarZst)
    } else {
        Err(Error::usage(format!(
            "cannot infer bundle format from {name:?} — pass --format tar.zst|zip"
        )))
    }
}

/// Stale-content error: the ledger says the file has hash H but disk content
/// differs — the snapshot would not self-verify.
fn stale_err(path: &str) -> Error {
    Error::msg(format!(
        "tree changed since last scan: {path} no longer matches the ledger \
         (run `spoor scan` first)"
    ))
}

fn append_file_content<W: Write>(
    ar: &mut tar::Builder<W>,
    header: &mut tar::Header,
    ar_path: &str,
    abs: &Path,
    e: &Entry,
    canonical_max_size: u64,
) -> Result<()> {
    // The member header needs the on-disk byte count — the ledger's
    // `size` is the hashed-stream length, which differs for cz1 entries.
    let stat_len = abs.metadata()?.len();
    header.set_size(stat_len);
    let mut f = File::open(abs)?;
    let zip_magic = crate::canon::looks_like_zip(&mut f)?;
    let mut hr = HashingReader {
        inner: f,
        hasher: blake3::Hasher::new(),
    };
    ar.append_data(header, ar_path, &mut hr)?;
    // Zip members carry canonical identity: their ledger hash isn't the
    // raw byte hash, so re-digest through the shared file hasher.
    let actual = if zip_magic && stat_len <= canonical_max_size {
        crate::hash::hash_file(abs, canonical_max_size)?.hash
    } else {
        format!("b3:{}", hr.hasher.finalize().to_hex())
    };
    if e.hash.as_deref() != Some(actual.as_str()) {
        return Err(stale_err(&e.path));
    }
    Ok(())
}

fn base_header(e: &Entry) -> tar::Header {
    // Normalized metadata: mtime 0, uid/gid 0, empty uname/gname (spec 003).
    let mut h = tar::Header::new_gnu();
    h.set_mode(e.mode);
    h.set_uid(0);
    h.set_gid(0);
    h.set_mtime(0);
    h.set_device_major(0).ok();
    h.set_device_minor(0).ok();
    let _ = h.set_username("");
    let _ = h.set_groupname("");
    h
}

fn stamp_tar_zst(
    root: &Path,
    state: &TreeState,
    manifest_text: &str,
    output: &Path,
    quiet: bool,
    canonical_max_size: u64,
) -> Result<()> {
    let file = File::create(output)?;
    let enc = zstd::stream::Encoder::new(file, 0)?.auto_finish();
    let mut ar = tar::Builder::new(enc);
    let canonicals = hardlink_canonicals(state);

    // manifest.json is always the first member.
    {
        let mut h = tar::Header::new_gnu();
        h.set_mode(0o644);
        h.set_uid(0);
        h.set_gid(0);
        h.set_mtime(0);
        h.set_size(manifest_text.len() as u64);
        h.set_entry_type(tar::EntryType::Regular);
        ar.append_data(&mut h, "manifest.json", manifest_text.as_bytes())?;
    }

    let mut packed = 0usize;
    for e in state.entries.values() {
        if e.path.is_empty() {
            continue; // root entry
        }
        let abs = root.join(&e.path);
        let mut h = base_header(e);
        match e.etype {
            EntryType::Dir => {
                h.set_size(0);
                h.set_entry_type(tar::EntryType::Directory);
                ar.append_data(&mut h, format!("{}/", e.path), io::empty())?;
            }
            EntryType::File => {
                h.set_entry_type(tar::EntryType::Regular);
                if !abs.exists() {
                    return Err(stale_err(&e.path));
                }
                append_file_content(&mut ar, &mut h, &e.path, &abs, e, canonical_max_size)?;
                packed += 1;
            }
            EntryType::Hardlink => {
                if let Some(canon) = canonicals.get(&e.path) {
                    if state.entries.contains_key(canon) && abs.exists() {
                        h.set_size(0);
                        h.set_entry_type(tar::EntryType::Link);
                        ar.append_link(&mut h, &e.path, canon)?;
                    } else {
                        // canonical member vanished — write content directly.
                        h.set_entry_type(tar::EntryType::Regular);
                        append_file_content(
                            &mut ar,
                            &mut h,
                            &e.path,
                            &abs,
                            e,
                            canonical_max_size,
                        )?;
                        packed += 1;
                    }
                } else {
                    h.set_entry_type(tar::EntryType::Regular);
                    append_file_content(&mut ar, &mut h, &e.path, &abs, e, canonical_max_size)?;
                    packed += 1;
                }
            }
            EntryType::Symlink => {
                h.set_size(0);
                h.set_entry_type(tar::EntryType::Symlink);
                let target = e.link_target.as_deref().unwrap_or("");
                ar.append_link(&mut h, &e.path, target)?;
            }
        }
    }
    ar.finish()?;
    if !quiet {
        eprintln!(
            "stamped {} entries ({} file payloads) to {}",
            state.entries.len() - 1,
            packed,
            output.display()
        );
    }
    Ok(())
}

fn stamp_zip(
    root: &Path,
    state: &TreeState,
    manifest_text: &str,
    output: &Path,
    quiet: bool,
    canonical_max_size: u64,
) -> Result<()> {
    use zip::write::SimpleFileOptions;
    let file = File::create(output)?;
    let mut zw = zip::ZipWriter::new(file);
    // Normalized metadata: fixed epoch (1980-01-01), Stored compression for
    // determinism. `external_attributes` carries the full unix st_mode
    // (unix_permissions masks to &0o777).
    let opts = SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Stored)
        .last_modified_time(zip::DateTime::default());
    let mode_attr = |m: u32| opts.external_attributes(m << 16);

    zw.start_file("manifest.json", mode_attr(0o100644))?;
    zw.write_all(manifest_text.as_bytes())?;

    let mut packed = 0usize;
    for e in state.entries.values() {
        if e.path.is_empty() {
            continue;
        }
        let abs = root.join(&e.path);
        match e.etype {
            EntryType::Dir => {
                zw.add_directory(
                    format!("{}/", e.path),
                    mode_attr(0o040000 | e.mode),
                )?;
            }
            EntryType::File | EntryType::Hardlink => {
                // zip cannot express hardlinks; content is duplicated. The
                // manifest preserves type for a P2 restore.
                if !abs.exists() {
                    return Err(stale_err(&e.path));
                }
                zw.start_file(
                    e.path.clone(),
                    mode_attr(0o100000 | e.mode),
                )?;
                let mut f = File::open(&abs)?;
                let stat_len = f.metadata()?.len();
                let zip_magic = crate::canon::looks_like_zip(&mut f)?;
                let mut hr = HashingReader {
                    inner: f,
                    hasher: blake3::Hasher::new(),
                };
                io::copy(&mut hr, &mut zw)?;
                let actual = if zip_magic && stat_len <= canonical_max_size {
                    crate::hash::hash_file(&abs, canonical_max_size)?.hash
                } else {
                    format!("b3:{}", hr.hasher.finalize().to_hex())
                };
                if e.hash.as_deref() != Some(actual.as_str()) {
                    return Err(stale_err(&e.path));
                }
                packed += 1;
            }
            EntryType::Symlink => {
                // unix convention: symlink stored as a file whose content is
                // the target, mode S_IFLNK|0777.
                zw.start_file(e.path.clone(), mode_attr(0o120777))?;
                zw.write_all(e.link_target.as_deref().unwrap_or("").as_bytes())?;
            }
        }
    }
    zw.finish()?;
    if !quiet {
        eprintln!(
            "stamped {} entries ({} file payloads) to {}",
            state.entries.len() - 1,
            packed,
            output.display()
        );
    }
    Ok(())
}
