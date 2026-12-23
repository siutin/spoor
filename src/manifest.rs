//! `manifest.json` model, serialization and determinism rules (spec 003).

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};
use crate::hash::Tier;
use crate::scan::{Entry, EntryType, TreeState};

pub const FORMAT: &str = "spoor-manifest";
/// Format label written before the cairn→spoor rename (spec 017). Reading
/// accepts it forever — the label is informational, the format is the same.
pub const LEGACY_FORMAT: &str = "cairn-manifest";
pub const VERSION: u32 = 1;

#[derive(Serialize)]
struct Tool {
    name: &'static str,
    version: &'static str,
    /// spec 010 extension key on scan checkpoints; absent elsewhere.
    /// Unknown-key tolerance makes this forward compatible.
    #[serde(skip_serializing_if = "Option::is_none")]
    checkpoint: Option<ToolCheckpoint>,
}

#[derive(Serialize)]
struct ToolCheckpoint {
    scan_id: i64,
    trigger: String,
}

#[derive(Serialize)]
struct Cdc {
    algo: &'static str,
    tiers: [Tier; 2],
}

#[derive(Serialize)]
struct RootMeta {
    label: String,
    note: Option<String>,
}

/// One manifest entry, serialized with the fixed key order of spec 003.
#[derive(Serialize)]
struct ManifestEntrySer {
    path: String,
    #[serde(rename = "type")]
    etype: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    hash: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    size: Option<u64>,
    mode: u32,
    uid: u32,
    gid: u32,
    mtime: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    link_target: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    xattrs: Option<BTreeMap<String, String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    chunks: Option<Vec<crate::hash::Chunk>>,
}

#[derive(Serialize)]
struct ManifestSer {
    format: &'static str,
    version: u32,
    tool: Tool,
    created_at: String,
    hash_algo: &'static str,
    cdc: Cdc,
    root: RootMeta,
    #[serde(skip_serializing_if = "Option::is_none")]
    synthetic: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    source_archive: Option<String>,
    entries: Vec<ManifestEntrySer>,
}

/// Build the deterministic manifest JSON (pretty-printed, entries sorted
/// bytewise — `TreeState` is already `BTreeMap`-ordered).
///
/// The only non-deterministic field is `created_at`. The root entry ("")
/// is not emitted: root metadata lives in `root` (label/note).
pub fn manifest_json(
    state: &TreeState,
    label: &str,
    no_chunks: bool,
    created_at: chrono::DateTime<chrono::Utc>,
    synthetic_source: Option<&str>,
) -> Result<String> {
    manifest_json_inner(state, label, no_chunks, created_at, synthetic_source, None)
}

/// Manifest for a scan checkpoint (spec 010): chunks included, plus the
/// `tool.checkpoint` extension key recording provenance.
pub fn checkpoint_manifest_json(
    state: &TreeState,
    label: &str,
    scan_id: i64,
    trigger: &str,
    created_at: chrono::DateTime<chrono::Utc>,
) -> Result<String> {
    manifest_json_inner(
        state,
        label,
        false,
        created_at,
        None,
        Some(ToolCheckpoint {
            scan_id,
            trigger: trigger.to_string(),
        }),
    )
}

fn manifest_json_inner(
    state: &TreeState,
    label: &str,
    no_chunks: bool,
    created_at: chrono::DateTime<chrono::Utc>,
    synthetic_source: Option<&str>,
    checkpoint: Option<ToolCheckpoint>,
) -> Result<String> {
    let entries = state
        .entries
        .values()
        .filter(|e| !e.path.is_empty())
        .map(|e| ManifestEntrySer {
            path: e.path.clone(),
            etype: e.etype.as_str(),
            hash: e.hash.clone(),
            // size is content-bearing: files + hardlinks only.
            size: if e.etype.carries_content() { e.size } else { None },
            mode: e.mode,
            uid: e.uid,
            gid: e.gid,
            mtime: e.mtime,
            link_target: e.link_target.clone(),
            xattrs: e.xattrs.clone(),
            chunks: if no_chunks { None } else { e.chunks.clone() },
        })
        .collect();
    let m = ManifestSer {
        format: FORMAT,
        version: VERSION,
        tool: Tool {
            name: "spoor",
            version: env!("CARGO_PKG_VERSION"),
            checkpoint,
        },
        created_at: created_at.to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
        hash_algo: "blake3",
        cdc: Cdc {
            algo: "fastcdc",
            tiers: crate::hash::tiers(),
        },
        root: RootMeta {
            label: label.to_string(),
            note: None,
        },
        synthetic: synthetic_source.map(|_| true),
        source_archive: synthetic_source.map(str::to_string),
        entries,
    };
    Ok(serde_json::to_string_pretty(&m)?)
}

// ---------- parse side (verify) ----------

// Fields not consumed by P1 verify are kept for format completeness and the
// P2 compare seam (unknown top-level keys are ignored by serde regardless).
#[derive(Debug, Deserialize)]
#[allow(dead_code)]
pub struct ParsedManifest {
    pub format: String,
    pub version: u32,
    #[serde(default)]
    pub created_at: Option<String>,
    #[serde(default)]
    pub hash_algo: Option<String>,
    #[serde(default)]
    pub root: Option<ParsedRoot>,
    #[serde(default)]
    pub synthetic: Option<bool>,
    #[serde(default)]
    pub source_archive: Option<String>,
    pub entries: Vec<ParsedEntry>,
}

#[derive(Debug, Deserialize)]
#[allow(dead_code)]
pub struct ParsedRoot {
    #[serde(default)]
    pub label: Option<String>,
    #[serde(default)]
    pub note: Option<String>,
}

#[derive(Debug, Deserialize)]
#[allow(dead_code)]
pub struct ParsedEntry {
    pub path: String,
    #[serde(rename = "type")]
    pub etype: String,
    #[serde(default)]
    pub hash: Option<String>,
    #[serde(default)]
    pub size: Option<u64>,
    #[serde(default)]
    pub mode: u32,
    #[serde(default)]
    pub uid: u32,
    #[serde(default)]
    pub gid: u32,
    #[serde(default)]
    pub mtime: f64,
    #[serde(default)]
    pub link_target: Option<String>,
    #[serde(default)]
    pub xattrs: Option<BTreeMap<String, String>>,
    #[serde(default)]
    pub chunks: Option<Vec<crate::hash::Chunk>>,
}

impl ParsedEntry {
    /// As a `TreeState` entry (no inode/dev/nlink — they don't survive archives).
    #[allow(dead_code)]
    pub fn to_entry(&self) -> Option<Entry> {
        let etype = EntryType::parse(&self.etype)?;
        Some(Entry {
            path: self.path.clone(),
            etype,
            hash: self.hash.clone(),
            size: self.size,
            mode: self.mode,
            uid: self.uid,
            gid: self.gid,
            mtime: self.mtime,
            inode: None,
            dev: None,
            nlink: None,
            link_target: self.link_target.clone(),
            xattrs: self.xattrs.clone(),
            chunks: self.chunks.clone(),
        })
    }
}

/// Parse a manifest. Unknown top-level keys are ignored (forward compat);
/// unknown `format`/`version` is a hard error (spec 003). Untagged entry
/// hashes — written by pre-tagging builds — normalize to `b3:` (spec 016).
pub fn parse(text: &str) -> Result<ParsedManifest> {
    let mut m: ParsedManifest = serde_json::from_str(text)
        .map_err(|e| Error::usage(format!("invalid manifest.json: {e}")))?;
    for e in &mut m.entries {
        if let Some(h) = &mut e.hash {
            *h = crate::hash::retrofit_tag(h);
        }
    }
    if m.format != FORMAT && m.format != LEGACY_FORMAT {
        return Err(Error::usage(format!(
            "unknown manifest format {:?} (expected {FORMAT:?})",
            m.format
        )));
    }
    if m.version != VERSION {
        return Err(Error::usage(format!(
            "unsupported manifest version {} (this spoor reads v{VERSION})",
            m.version
        )));
    }
    if let Some(algo) = &m.hash_algo
        && algo != "blake3" {
            return Err(Error::usage(format!(
                "unsupported manifest hash_algo {algo:?}"
            )));
        }
    Ok(m)
}

/// TreeState view of a parsed manifest (P2 compare consumes this seam).
#[allow(dead_code)]
pub fn to_tree_state(m: &ParsedManifest) -> TreeState {
    let mut state = TreeState::default();
    for e in &m.entries {
        if let Some(ent) = e.to_entry() {
            state.entries.insert(ent.path.clone(), ent);
        }
    }
    state
}

/// Default root label: the canonical directory name, or "root".
pub fn default_label(root: &std::path::Path) -> String {
    root.canonicalize()
        .ok()
        .and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
        .unwrap_or_else(|| "root".to_string())
}

/// `spoor manifest [-o file] [--no-chunks] [--label <l>]`
pub fn cmd_manifest(
    root: &std::path::Path,
    output: Option<&std::path::Path>,
    no_chunks: bool,
    label: Option<&str>,
) -> Result<i32> {
    let ledger = crate::ledger::Ledger::open(root)?;
    let state = ledger.load_tree()?;
    let label = label
        .map(str::to_string)
        .unwrap_or_else(|| default_label(root));
    let text = manifest_json(&state, &label, no_chunks, chrono::Utc::now(), None)?;
    match output {
        Some(path) => {
            std::fs::write(path, format!("{text}\n"))?;
            eprintln!("wrote {}", path.display());
        }
        None => println!("{text}"),
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scan::{Entry, EntryType};

    fn dir(path: &str) -> Entry {
        Entry {
            path: path.into(),
            etype: EntryType::Dir,
            hash: None,
            size: None,
            mode: 0o755,
            uid: 0,
            gid: 0,
            mtime: 1.0,
            inode: Some(1),
            dev: Some(1),
            nlink: Some(2),
            link_target: None,
            xattrs: None,
            chunks: None,
        }
    }

    #[test]
    fn deterministic_output() {
        let mut state = TreeState::default();
        state.entries.insert("b".into(), dir("b"));
        state.entries.insert("a".into(), dir("a"));
        let ts = chrono::DateTime::from_timestamp(1_700_000_000, 0).unwrap();
        let j1 = manifest_json(&state, "lbl", false, ts, None).unwrap();
        let j2 = manifest_json(&state, "lbl", false, ts, None).unwrap();
        assert_eq!(j1, j2);
        // entries sorted bytewise
        let ia = j1.find("\"a\"").unwrap();
        let ib = j1.find("\"b\"").unwrap();
        assert!(ia < ib);
        // round-trip parse
        let m = parse(&j1).unwrap();
        assert_eq!(m.entries.len(), 2);
        assert_eq!(m.entries[0].path, "a");
    }

    #[test]
    fn rejects_bad_format() {
        assert!(parse("{\"format\":\"other\",\"version\":1,\"entries\":[]}").is_err());
        assert!(parse("{\"format\":\"spoor-manifest\",\"version\":99,\"entries\":[]}").is_err());
        // unknown keys ignored
        assert!(parse("{\"format\":\"spoor-manifest\",\"version\":1,\"future\":true,\"entries\":[]}").is_ok());
    }

    #[test]
    fn accepts_legacy_format_label() {
        // Pre-rename stamps say "cairn-manifest" — reading must not care.
        assert!(parse("{\"format\":\"cairn-manifest\",\"version\":1,\"entries\":[]}").is_ok());
        // ... but the legacy label doesn't smuggle in a wrong version.
        assert!(parse("{\"format\":\"cairn-manifest\",\"version\":99,\"entries\":[]}").is_err());
    }
}
