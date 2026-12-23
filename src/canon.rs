//! Canonical zip content identity (spec 016).
//!
//! A zip's content identity is the ordered sequence of its members'
//! logical contents — decompressed bytes — laid out as one deterministic
//! stream and hashed by the same tiered-FastCDC pipeline as regular
//! files, so re-packing identical contents (different tool, member order,
//! compression level, or metadata) yields the same `cz1:` digest.
//! Members are sorted by raw entry name (ties: central-directory index),
//! each framed `u64le(name_len) | name | u64le(size) | content`.
//! Depth 1 only: a member that is itself a zip contributes its stored
//! bytes, never its own canonical stream.
//!
//! Anything that can't be canonicalized — not a zip, an empty zip,
//! encryption, an unsupported compression method, a corrupt or
//! size-lying member, or a zip-bomb guard trip — falls back to the raw
//! `b3:` digest. Canonicalization therefore NEVER makes a file
//! unhashable: it either succeeds or defers.

use std::io::{self, Read, Seek};
use std::sync::mpsc;

use crate::hash::{self, FileDigest};

/// Local-file-header magic — the only sniff a path gets before the cap.
pub const ZIP_MAGIC: [u8; 4] = *b"PK\x03\x04";

/// Zip-bomb guards (spec 016): total decompressed size, declared or
/// actual, and the declared decompressed:compressed ratio.
const MAX_DECOMPRESSED: u64 = 1 << 30; // 1 GiB
const MAX_RATIO: u64 = 100;

/// Producer→consumer record buffer for the canonical stream.
const STREAM_BUF: usize = 64 * 1024;

/// True when `r` begins with the local-file-header magic (short reads
/// included — a <4-byte file is simply not a zip). Position-preserving:
/// the reader is left where it was found.
pub fn looks_like_zip<R: Read + Seek>(r: &mut R) -> io::Result<bool> {
    let pos = r.stream_position()?;
    let mut magic = [0u8; 4];
    let mut n = 0usize;
    while n < 4 {
        match r.read(&mut magic[n..])? {
            0 => break,
            k => n += k,
        }
    }
    r.seek(io::SeekFrom::Start(pos))?;
    Ok(n == 4 && magic == ZIP_MAGIC)
}

/// One central-directory member, in canonical order.
struct Member {
    index: usize,
    /// Raw entry-name bytes — the sort key (spec 016), never decoded.
    name: Vec<u8>,
    /// Declared uncompressed size, recorded in the stream frame.
    size: u64,
}

/// Canonical digest for a readable+seekable zip, or `None` to signal the
/// caller's raw-byte fallback. `compressed_len` feeds the ratio guard.
/// IO errors on the underlying reader propagate; a `None` return is a
/// *decision*, never an error.
pub fn digest<R: Read + Seek + Send>(
    archive: R,
    compressed_len: u64,
) -> io::Result<Option<FileDigest>> {
    let mut za = match zip::ZipArchive::new(archive) {
        Ok(z) => z,
        Err(_) => return Ok(None),
    };
    let mut members = Vec::with_capacity(za.len());
    let mut declared = 0u64;
    for i in 0..za.len() {
        let Ok(f) = za.by_index(i) else {
            return Ok(None); // unreadable member metadata → raw
        };
        if f.encrypted() || unsupported(f.compression()) {
            return Ok(None);
        }
        declared = declared.saturating_add(f.size());
        members.push(Member {
            index: i,
            name: f.name_raw().to_vec(),
            size: f.size(),
        });
    }
    // Empty archives never get wrapped (spec 016: a zip whose central
    // directory carries no members is raw bytes).
    if members.is_empty()
        || declared > MAX_DECOMPRESSED
        || declared > MAX_RATIO.saturating_mul(compressed_len)
    {
        return Ok(None);
    }
    members.sort_by(|a, b| a.name.cmp(&b.name).then(a.index.cmp(&b.index)));
    // Canonical stream length — also the recorded FileDigest.size.
    let canonical_len = members
        .iter()
        .fold(0u64, |s, m| {
            s.saturating_add(16 + m.name.len() as u64 + m.size)
        });
    let tier = hash::tier_for(canonical_len);

    // Producer thread serializes member records into a channel; the
    // consumer hashes them through the ordinary CDC pipeline. If the
    // consumer leaves early, the producer's next send fails and it exits
    // — no cancellation plumbing needed.
    let (tx, rx) = mpsc::sync_channel::<Vec<u8>>(8);
    let (digested, joined) = std::thread::scope(|s| {
        let producer = s.spawn(move || produce(&mut za, &members, tx));
        let d = hash::stream_digest(
            ChanReader {
                rx,
                buf: io::Cursor::new(Vec::new()),
                done: false,
            },
            tier,
        );
        (d, producer.join())
    });
    match (digested, joined) {
        (Ok(mut d), Ok(Ok(()))) => {
            d.hash = format!("{}:{}", hash::TAG_CANON, d.hash);
            Ok(Some(d))
        }
        _ => Ok(None), // corrupt member, lying sizes, bomb trip → raw
    }
}

/// Compression methods this build can't decompress — canonicalization
/// refuses before any bytes are read (spec 016).
#[allow(deprecated)]
fn unsupported(m: zip::CompressionMethod) -> bool {
    matches!(m, zip::CompressionMethod::Unsupported(_))
}

/// Serialize member records — `u64le(name_len) | name | u64le(size) |
/// content` — in canonical order onto `tx`. Any failure (decompression
/// error, a member lying about its size, the bomb guard) is returned so
/// the caller falls back to raw.
fn produce<R: Read + Seek>(
    za: &mut zip::ZipArchive<R>,
    members: &[Member],
    tx: mpsc::SyncSender<Vec<u8>>,
) -> io::Result<()> {
    let send = |bytes: &[u8]| -> io::Result<()> {
        tx.send(bytes.to_vec())
            .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "hash consumer gone"))
    };
    let mut total = 0u64;
    for m in members {
        let mut rec = Vec::with_capacity(16 + m.name.len());
        rec.extend_from_slice(&(m.name.len() as u64).to_le_bytes());
        rec.extend_from_slice(&m.name);
        rec.extend_from_slice(&m.size.to_le_bytes());
        send(&rec)?;
        let mut f = za.by_index(m.index)?;
        let mut got = 0u64;
        let mut buf = vec![0u8; STREAM_BUF];
        loop {
            let n = f.read(&mut buf)?;
            if n == 0 {
                break;
            }
            got += n as u64;
            total = total.saturating_add(n as u64);
            if total > MAX_DECOMPRESSED {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "zip decompressed-size guard tripped",
                ));
            }
            send(&buf[..n])?;
        }
        if got != m.size {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "zip member decompressed size disagrees with its header",
            ));
        }
    }
    Ok(())
}

/// `Read` adapter presenting produced records as one byte stream for the
/// CDC pipeline. EOF is the producer finishing; errors surface as stream
/// errors — both end hashing deterministically.
struct ChanReader {
    rx: mpsc::Receiver<Vec<u8>>,
    buf: io::Cursor<Vec<u8>>,
    done: bool,
}

impl Read for ChanReader {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        loop {
            let n = self.buf.read(out)?;
            if n > 0 {
                return Ok(n);
            }
            if self.done {
                return Ok(0);
            }
            match self.rx.recv() {
                Err(_) => {
                    self.done = true;
                    return Ok(0);
                }
                Ok(v) => self.buf = io::Cursor::new(v),
            }
        }
    }
}
