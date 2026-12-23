//! BLAKE3 content hashing + tiered FastCDC chunking (specs 003/004).

use std::fs::File;
use std::io::{self, BufReader, Read};
use std::path::Path;

use serde::{Deserialize, Serialize};

/// FastCDC parameter tier. `max_file_size == None` marks the catch-all top tier.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Tier {
    pub max_file_size: Option<u64>,
    pub min: u32,
    pub avg: u32,
    pub max: u32,
}

impl Tier {
    /// Tier S: files < 1 MiB.
    pub const S: Tier = Tier {
        max_file_size: Some(1_048_575),
        min: 512,
        avg: 2_048,
        max: 8_192,
    };
    /// Tier L: files >= 1 MiB.
    pub const L: Tier = Tier {
        max_file_size: None,
        min: 16_384,
        avg: 65_536,
        max: 262_144,
    };
}

/// The spec tier table (spec 003 `cdc.tiers` / spec 004).
pub fn tiers() -> [Tier; 2] {
    [Tier::S, Tier::L]
}

/// Tier selection is a pure function of file size.
pub fn tier_for(size: u64) -> Tier {
    if size <= Tier::S.max_file_size.unwrap() {
        Tier::S
    } else {
        Tier::L
    }
}

/// Content-hash algorithm tags (spec 016): `b3:` = BLAKE3 over the file's
/// raw bytes; `cz1:` = BLAKE3 over the file's canonical stream (today:
/// zip member records). Hashes persisted without a tag predate tagging —
/// they are `b3` digests.
pub const TAG_RAW: &str = "b3";
pub const TAG_CANON: &str = "cz1";

/// The algo tag of a hash string; untagged ⇒ raw (`b3`).
pub fn algo_tag(hash: &str) -> &str {
    match hash.split_once(':') {
        Some((tag, _)) if !tag.is_empty() => tag,
        _ => TAG_RAW,
    }
}

/// The hex digest after the `tag:` prefix (the whole string if untagged).
pub fn digest_hex(hash: &str) -> &str {
    match hash.split_once(':') {
        Some((_, hex)) => hex,
        None => hash,
    }
}

/// Upgrade a persisted hash to the tagged form: untagged ⇒ `b3:`.
pub fn retrofit_tag(hash: &str) -> String {
    if hash.contains(':') {
        hash.to_string()
    } else {
        format!("{TAG_RAW}:{hash}")
    }
}

/// Two hashes are comparable content identity only under the same algo
/// tag — cross-tag is never equal and never similar (spec 016).
pub fn same_algo(a: Option<&str>, b: Option<&str>) -> bool {
    match (a, b) {
        (Some(a), Some(b)) => algo_tag(a) == algo_tag(b),
        _ => false,
    }
}

/// One chunk of a file: BLAKE3 hex of the chunk bytes + its length.
/// Chunk hashes are blake3 of the hashed stream's chunks — untagged,
/// whatever the entry's own algo (cross-tag comparisons are gated out
/// before chunks are ever consulted, spec 016).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Chunk {
    pub hash: String,
    pub len: u64,
}

/// Result of hashing one file's content.
pub struct FileDigest {
    /// Algo-tagged BLAKE3 of the hashed stream (`b3:`/`cz1:`).
    pub hash: String,
    /// Bytes actually hashed — the canonical stream length for `cz1`
    /// digests (spec 016).
    pub size: u64,
    /// FastCDC chunk hashes of the hashed stream, in order.
    /// Empty stream -> empty vec.
    pub chunks: Vec<Chunk>,
}

/// Hash one file's content identity: zip archives within the canonical
/// cap get the canonical member-content digest (`cz1:`); everything else —
/// and anything that can't be canonicalized — is raw bytes (`b3:`).
/// `canonical_max_size = 0` disables canonical hashing entirely (spec 016).
pub fn hash_file(path: &Path, canonical_max_size: u64) -> io::Result<FileDigest> {
    let mut file = File::open(path)?;
    let size = file.metadata()?.len();
    if size <= canonical_max_size && crate::canon::looks_like_zip(&mut file)? {
        if let Some(d) = crate::canon::digest(file, size)? {
            return Ok(d);
        }
        // Canonicalization refused (guards, encryption, corruption) → raw.
        return raw_file_digest(File::open(path)?, size);
    }
    raw_file_digest(file, size)
}

/// Raw-byte file digest, tagged `b3:`.
fn raw_file_digest(file: File, size: u64) -> io::Result<FileDigest> {
    let mut d = stream_digest(file, tier_for(size))?;
    d.hash = format!("{TAG_RAW}:{}", d.hash);
    Ok(d)
}

/// Content-identity hash of a byte stream — archive member content at
/// verify time (spec 016): a zip-magic stream within the canonical cap
/// gets the same `cz1:` digest `hash_file` would record for it on disk;
/// anything else is `b3:` over the raw bytes. `len` is the stream's
/// declared byte count.
pub fn hash_member_stream<R: Read>(
    mut reader: R,
    len: u64,
    canonical_max_size: u64,
) -> io::Result<String> {
    let mut head = [0u8; 4];
    let mut n = 0usize;
    while n < 4 {
        match reader.read(&mut head[n..])? {
            0 => break,
            k => n += k,
        }
    }
    if n == 4 && head == crate::canon::ZIP_MAGIC && len <= canonical_max_size {
        let mut bytes = head.to_vec();
        reader.read_to_end(&mut bytes)?;
        if let Some(d) = crate::canon::digest(io::Cursor::new(&bytes), bytes.len() as u64)? {
            return Ok(d.hash);
        }
        return Ok(format!("{TAG_RAW}:{}", hash_bytes(&bytes)));
    }
    let mut hasher = blake3::Hasher::new();
    let mut chained = io::Cursor::new(head[..n].to_vec()).chain(reader);
    io::copy(&mut chained, &mut hasher)?;
    Ok(format!("{TAG_RAW}:{}", hasher.finalize().to_hex()))
}

/// Stream `reader` through tiered FastCDC once, producing the whole-stream
/// BLAKE3 and the ordered chunk map in a single pass. The digest's `hash`
/// is untagged hex — callers apply the algo tag for the stream they fed.
pub(crate) fn stream_digest<R: Read>(reader: R, tier: Tier) -> io::Result<FileDigest> {
    let reader = BufReader::with_capacity(tier.max.max(64 * 1024) as usize, reader);
    let cdc = fastcdc::v2020::StreamCDC::new(reader, tier.min, tier.avg, tier.max);
    let mut hasher = blake3::Hasher::new();
    let mut chunks = Vec::new();
    let mut total = 0u64;
    for chunk in cdc {
        let c = chunk.map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        hasher.update(&c.data);
        chunks.push(Chunk {
            hash: blake3::hash(&c.data).to_hex().to_string(),
            len: c.data.len() as u64,
        });
        total += c.data.len() as u64;
    }
    // A stream that changed under us mid-read yields a total that may
    // disagree with an earlier stat; the recorded size is the bytes
    // actually hashed.
    Ok(FileDigest {
        hash: hasher.finalize().to_hex().to_string(),
        size: total,
        chunks,
    })
}

/// BLAKE3 hex digest of a byte slice (manifest, symlinks-in-zip, etc.).
pub fn hash_bytes(data: &[u8]) -> String {
    blake3::hash(data).to_hex().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tier_boundaries() {
        assert_eq!(tier_for(0), Tier::S);
        assert_eq!(tier_for(1_048_575), Tier::S);
        assert_eq!(tier_for(1_048_576), Tier::L);
    }

    #[test]
    fn small_file_chunks() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("f.bin");
        let data = vec![b'x'; 50_000];
        std::fs::write(&p, &data).unwrap();
        let d = hash_file(&p, u64::MAX).unwrap();
        assert_eq!(d.hash, format!("b3:{}", hash_bytes(&data)));
        assert_eq!(d.size, 50_000);
        // ~25 chunks at 2 KiB average for a 50 KiB file.
        assert!(d.chunks.len() > 5);
        let sum: u64 = d.chunks.iter().map(|c| c.len).sum();
        assert_eq!(sum, 50_000);
    }

    #[test]
    fn empty_file() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("e");
        std::fs::write(&p, b"").unwrap();
        let d = hash_file(&p, u64::MAX).unwrap();
        assert_eq!(d.hash, format!("b3:{}", hash_bytes(b"")));
        assert!(d.chunks.is_empty());
    }

    #[test]
    fn deterministic() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("f");
        std::fs::write(&p, b"content").unwrap();
        assert_eq!(
            hash_file(&p, u64::MAX).unwrap().hash,
            hash_file(&p, u64::MAX).unwrap().hash
        );
    }
}
