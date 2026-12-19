//! BLAKE3 content hashing + tiered FastCDC chunking (specs 003/004).

use std::fs::File;
use std::io::{self, BufReader};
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

/// One chunk of a file: BLAKE3 hex of the chunk bytes + its length.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Chunk {
    pub hash: String,
    pub len: u64,
}

/// Result of hashing one file's content.
pub struct FileDigest {
    /// BLAKE3 hex of the whole file.
    pub hash: String,
    pub size: u64,
    /// FastCDC chunk hashes in order. Empty file -> empty vec.
    pub chunks: Vec<Chunk>,
}

/// Stream a file through tiered FastCDC once, producing the whole-file BLAKE3
/// and the ordered BLAKE3 chunk map in a single pass.
pub fn hash_file(path: &Path) -> io::Result<FileDigest> {
    let file = File::open(path)?;
    let size = file.metadata()?.len();
    let tier = tier_for(size);
    let reader = BufReader::with_capacity(tier.max.max(64 * 1024) as usize, file);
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
    // A file changed on disk mid-read yields a total that disagrees with the
    // stat size; the recorded size is the bytes actually hashed.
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
        let d = hash_file(&p).unwrap();
        assert_eq!(d.hash, hash_bytes(&data));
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
        let d = hash_file(&p).unwrap();
        assert_eq!(d.hash, hash_bytes(b""));
        assert!(d.chunks.is_empty());
    }

    #[test]
    fn deterministic() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("f");
        std::fs::write(&p, b"content").unwrap();
        assert_eq!(hash_file(&p).unwrap().hash, hash_file(&p).unwrap().hash);
    }
}
