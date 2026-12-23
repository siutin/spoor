//! `spoor plan` — translate a compare report into an ordered, inspectable
//! operation list (spec 005). Read-only: writes only the plan file.
//!
//! Execution order is fixed by spec: QUARANTINE → MKDIR → MOVE → COPY →
//! RESTORE → RELINK/SET_META → PRUNE_EMPTY_DIR. One deliberate wrinkle: a
//! PRUNE whose path is re-claimed by a non-dir desired entry runs between
//! MOVE and COPY (moves must first vacate the dir; the dir must be gone
//! before the new entry can be created there); all other prunes keep spec
//! position.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::compare::{Bucket, CmpEntry};
use crate::error::{Error, Result};
use crate::scan::{Entry, EntryType, TreeState};

pub const FORMAT: &str = "spoor-plan";
/// Format label written before the cairn→spoor rename (spec 017); accepted
/// on read so pre-rename plan files still apply.
pub const LEGACY_FORMAT: &str = "cairn-plan";
pub const VERSION: u32 = 1;

/// Metadata a path should carry after apply (spec 005's SET_META payload is
/// mode/xattrs; mtime is included — compare reports it as a meta field, so
/// convergence requires stamping it).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Meta {
    pub mode: u32,
    pub mtime: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub xattrs: Option<BTreeMap<String, String>>,
}

impl Meta {
    fn of(e: &Entry) -> Meta {
        Meta {
            mode: e.mode,
            mtime: e.mtime,
            xattrs: e.xattrs.clone(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "op")]
pub enum Op {
    /// Relocate existing content (from → to).
    #[serde(rename = "MOVE")]
    Move {
        from: String,
        to: String,
        /// Baseline content hash for apply-time precondition revalidation
        /// (absent for dirs, whose integrity is structural).
        #[serde(skip_serializing_if = "Option::is_none")]
        hash: Option<String>,
    },
    /// Dedup reuse: `to` gets the content already at `from` (same tree).
    /// `link` asks for a hard link instead of a byte copy.
    #[serde(rename = "COPY")]
    Copy {
        from: String,
        to: String,
        hash: String,
        #[serde(default)]
        link: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        meta: Option<Meta>,
    },
    /// Pull content from the desired source into `to`.
    /// `source`: "tree:<rel>" (desired live/extracted tree),
    /// "member:<name>" (archive member), "link:<rel>" (hardlink to a
    /// desired path), or "blocked" (no content source).
    #[serde(rename = "RESTORE")]
    Restore {
        to: String,
        source: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        hash: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        meta: Option<Meta>,
        #[serde(default)]
        blocked: bool,
    },
    /// Move an unwanted path aside into .spoor/quarantine/.
    #[serde(rename = "QUARANTINE")]
    Quarantine {
        path: String,
        quarantine_dest: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        hash: Option<String>,
    },
    /// Marker: a path where local and desired content disagree, resolved per
    /// `policy`. The concrete ops (if any) follow in sequence.
    #[serde(rename = "CONFLICT")]
    Conflict {
        path: String,
        policy: String,
        note: String,
    },
    #[serde(rename = "MKDIR")]
    Mkdir { path: String, mode: u32 },
    #[serde(rename = "PRUNE_EMPTY_DIR")]
    PruneEmptyDir { path: String, mode: u32 },
    #[serde(rename = "SET_META")]
    SetMeta { path: String, before: Meta, after: Meta },
    /// Create or retarget a symlink (`before` null = creation).
    #[serde(rename = "RELINK")]
    Relink {
        path: String,
        before: Option<String>,
        after: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        meta: Option<Meta>,
    },
}

impl Op {
    /// The path this op primarily concerns (sort/report key).
    pub fn key_path(&self) -> &str {
        match self {
            Op::Move { to, .. } => to,
            Op::Copy { to, .. } => to,
            Op::Restore { to, .. } => to,
            Op::Quarantine { path, .. } => path,
            Op::Conflict { path, .. } => path,
            Op::Mkdir { path, .. } => path,
            Op::PruneEmptyDir { path, .. } => path,
            Op::SetMeta { path, .. } => path,
            Op::Relink { path, .. } => path,
        }
    }

    pub fn name(&self) -> &'static str {
        match self {
            Op::Move { .. } => "MOVE",
            Op::Copy { .. } => "COPY",
            Op::Restore { .. } => "RESTORE",
            Op::Quarantine { .. } => "QUARANTINE",
            Op::Conflict { .. } => "CONFLICT",
            Op::Mkdir { .. } => "MKDIR",
            Op::PruneEmptyDir { .. } => "PRUNE_EMPTY_DIR",
            Op::SetMeta { .. } => "SET_META",
            Op::Relink { .. } => "RELINK",
        }
    }

    /// One-line human description for interactive mode / summaries.
    pub fn describe(&self) -> String {
        match self {
            Op::Move { from, to, .. } => format!("MOVE {from} -> {to}"),
            Op::Copy { from, to, link, .. } => {
                format!("COPY {from} -> {to}{}", if *link { " (link)" } else { "" })
            }
            Op::Restore { to, source, blocked, .. } => {
                if *blocked {
                    format!("RESTORE {to} [blocked: no content source]")
                } else {
                    format!("RESTORE {to} <- {source}")
                }
            }
            Op::Quarantine { path, quarantine_dest, .. } => {
                format!("QUARANTINE {path} -> {quarantine_dest}")
            }
            Op::Conflict { path, note, .. } => format!("CONFLICT {path} ({note})"),
            Op::Mkdir { path, mode } => format!("MKDIR {path} mode={mode:04o}"),
            Op::PruneEmptyDir { path, .. } => format!("PRUNE_EMPTY_DIR {path}"),
            Op::SetMeta { path, .. } => format!("SET_META {path}"),
            Op::Relink { path, before, after, .. } => match before {
                Some(b) => format!("RELINK {path} {b} -> {after}"),
                None => format!("RELINK {path} -> {after}"),
            },
        }
    }
}

/// One op plus its sequence number — the plan file's `ops` element.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlanOp {
    pub seq: u64,
    #[serde(flatten)]
    pub op: Op,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlanFile {
    pub format: String,
    pub version: u32,
    pub created_at: String,
    pub target_root: String,
    pub desired_source: String,
    /// Resolved desired-source kind: "tree" | "archive:<ext>" | "manifest" |
    /// "checkpoint" | "ingest". Apply uses it to rebuild the content accessor.
    pub desired_kind: String,
    /// Absolute path of the desired source (dir or archive file).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub desired_path: Option<String>,
    /// For "ingest": the extracted content dir in the ingest cache.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ingest_content: Option<String>,
    pub conflict_policy: String,
    pub ops: Vec<PlanOp>,
    pub summary: BTreeMap<String, u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConflictPolicy {
    KeepBoth,
    Quarantine,
    Ours,
    Theirs,
}

impl ConflictPolicy {
    pub fn parse(s: &str) -> Result<Self> {
        match s {
            "keep-both" => Ok(Self::KeepBoth),
            "quarantine" => Ok(Self::Quarantine),
            "ours" => Ok(Self::Ours),
            "theirs" => Ok(Self::Theirs),
            _ => Err(Error::usage(format!(
                "unknown conflict policy {s:?} \
                 (keep-both|quarantine|ours|theirs)"
            ))),
        }
    }
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::KeepBoth => "keep-both",
            Self::Quarantine => "quarantine",
            Self::Ours => "ours",
            Self::Theirs => "theirs",
        }
    }
}

/// How the desired side can supply file content.
#[derive(Debug, Clone)]
pub enum ContentSource {
    /// Desired is a live tree (dir / ledger source) or an extracted ingest
    /// cache: files are readable at `<desired.path|ingest_content>/<rel>`.
    Tree,
    /// Desired is a spoor-stamped archive: file members are extractable.
    Archive,
    /// Manifest-only desired: no content.
    Unavailable,
}

/// A resolved desired source: its tree state plus content access.
pub struct DesiredSource {
    pub descriptor: String,
    pub kind: String,
    pub path: Option<PathBuf>,
    pub ingest_content: Option<PathBuf>,
    pub state: TreeState,
    pub content: ContentSource,
    pub synthetic: bool,
}

/// Resolve `<desired-source>` for planning — like `source::adapt`, but keeps
/// enough detail to locate file content for RESTORE ops.
pub fn adapt_desired(
    root: &Path,
    source: &str,
    jobs: usize,
    allow_multipart: bool,
) -> Result<DesiredSource> {
    match crate::source::resolve(root, source, allow_multipart)? {
        crate::source::SourceRef::Ledger(dir) | crate::source::SourceRef::Dir(dir) => {
            let a = crate::source::adapt(root, source, jobs, allow_multipart)?;
            let dir = dir.canonicalize()?;
            Ok(DesiredSource {
                descriptor: source.to_string(),
                kind: "tree".into(),
                path: Some(dir.clone()),
                ingest_content: None,
                state: a.state,
                content: ContentSource::Tree,
                synthetic: a.synthetic,
            })
        }
        crate::source::SourceRef::Manifest(path) => {
            let text = std::fs::read_to_string(&path)?;
            let m = crate::manifest::parse(&text)?;
            Ok(DesiredSource {
                descriptor: source.to_string(),
                kind: "manifest".into(),
                path: Some(path.canonicalize()?),
                ingest_content: None,
                state: crate::manifest::to_tree_state(&m),
                content: ContentSource::Unavailable,
                synthetic: m.synthetic == Some(true),
            })
        }
        crate::source::SourceRef::Checkpoint(path) => {
            let m = crate::checkpoint::read_manifest(&path)?;
            Ok(DesiredSource {
                descriptor: source.to_string(),
                kind: "checkpoint".into(),
                path: Some(path.canonicalize()?),
                ingest_content: None,
                state: crate::manifest::to_tree_state(&m),
                content: ContentSource::Unavailable,
                synthetic: m.synthetic == Some(true),
            })
        }
        crate::source::SourceRef::Archive(path, kind) => {
            let path = path.canonicalize()?;
            if let Some(m) = crate::ingest::embedded_manifest(&path, kind)? {
                return Ok(DesiredSource {
                    descriptor: source.to_string(),
                    kind: format!("archive:{kind:?}"),
                    path: Some(path.clone()),
                    ingest_content: None,
                    state: crate::manifest::to_tree_state(&m),
                    content: ContentSource::Archive,
                    synthetic: m.synthetic == Some(true),
                });
            }
            // Foreign archive: ingest (cached), content in the cache dir.
            let m = crate::ingest::ingest(&path, kind)?;
            let content = crate::ingest::content_dir(&path)?;
            Ok(DesiredSource {
                descriptor: source.to_string(),
                kind: "ingest".into(),
                path: Some(path),
                ingest_content: Some(content.clone()),
                state: crate::manifest::to_tree_state(&m),
                content: ContentSource::Tree,
                synthetic: true,
            })
        }
        crate::source::SourceRef::ArchiveGroup(parts) => {
            // Split exports are always foreign: ingest the union; content
            // lands in the group cache dir.
            let m = crate::ingest::ingest_group(&parts)?;
            let content = crate::ingest::group_content_dir(&parts)?;
            Ok(DesiredSource {
                descriptor: source.to_string(),
                kind: "ingest".into(),
                path: None,
                ingest_content: Some(content),
                state: crate::manifest::to_tree_state(&m),
                content: ContentSource::Tree,
                synthetic: true,
            })
        }
    }
}

// ---------- translation ----------

struct Builder<'a> {
    baseline: &'a TreeState,
    desired: &'a TreeState,
    policy: ConflictPolicy,
    batch: String,
    /// Execution-order groups, each a list of (sort-key, op-cluster).
    quarantine: Vec<(String, Vec<Op>)>,
    blocking_prune: Vec<(String, Vec<Op>)>,
    mkdir: Vec<(String, Vec<Op>)>,
    mov: Vec<(String, Vec<Op>)>,
    copy: Vec<(String, Vec<Op>)>,
    restore: Vec<(String, Vec<Op>)>,
    meta: Vec<(String, Vec<Op>)>,
    prune: Vec<(String, Vec<Op>)>,
    /// Directory meta stamps — emitted AFTER prunes because every child
    /// mutation bumps the parent's mtime at exec time.
    dir_meta: Vec<(String, Vec<Op>)>,
    /// Desired-dir paths that need a `dir_meta` op (dedup set).
    dir_meta_paths: BTreeSet<String>,
    desired_content: DesiredContent,
    n_blocked: u64,
}

impl<'a> Builder<'a> {
    /// Every descendant of `d` in the baseline that is not itself `d`.
    fn baseline_descendants(&self, d: &str) -> Vec<&Entry> {
        let prefix = format!("{d}/");
        self.baseline
            .entries
            .values()
            .filter(|e| e.path.starts_with(&prefix))
            .collect()
    }

    /// The path a `keep-both` local version moves to: `path.conflict-<hash8>`;
    /// a numeric suffix de-collides deterministically if the name is taken.
    fn conflict_dest(&self, path: &str, local_hash: &str) -> String {
        // `conflict-<8 hex>` naming predates the algo tags — strip the tag.
        let h8: String = crate::hash::digest_hex(local_hash)
            .chars()
            .take(8)
            .collect();
        let base = format!("{path}.conflict-{h8}");
        if !self.desired.entries.contains_key(&base)
            && !self.baseline.entries.contains_key(&base)
        {
            return base;
        }
        for n in 2.. {
            let cand = format!("{base}-{n}");
            if !self.desired.entries.contains_key(&cand)
                && !self.baseline.entries.contains_key(&cand)
            {
                return cand;
            }
        }
        unreachable!()
    }

    fn quarantine_dest(&self, rel: &str) -> String {
        format!(".spoor/quarantine/{}/{}", self.batch, rel)
    }

    /// The quarantine + marker ops a `theirs`/`quarantine` conflict emits for
    /// the local content at `path`, in group order.
    fn conflict_eviction(&mut self, path: &str, note: String) {
        let be = &self.baseline.entries[path];
        self.quarantine.push((
            path.to_string(),
            vec![
                Op::Conflict {
                    path: path.to_string(),
                    policy: self.policy.as_str().to_string(),
                    note,
                },
                Op::Quarantine {
                    path: path.to_string(),
                    quarantine_dest: self.quarantine_dest(path),
                    hash: be.hash.clone(),
                },
            ],
        ));
    }

    fn restore_op(&self, to: &str, de: &Entry) -> Op {
        match self.restore_source(to, de) {
            Ok(source) => Op::Restore {
                to: to.to_string(),
                source,
                hash: de.hash.clone(),
                meta: Some(Meta::of(de)),
                blocked: false,
            },
            Err(source) => Op::Restore {
                to: to.to_string(),
                source,
                hash: de.hash.clone(),
                meta: Some(Meta::of(de)),
                blocked: true,
            },
        }
    }

    /// Where desired file content at `to` can come from. Prefers in-tree
    /// duplicates (emitted as COPY elsewhere); this only picks external
    /// sources for RESTORE.
    fn restore_source(&self, to: &str, de: &Entry) -> std::result::Result<String, String> {
        let _ = to;
        match &self.desired_content {
            DesiredContent::Tree => Ok(format!("tree:{}", de.path)),
            DesiredContent::Archive => {
                // Hardlink entries carry no content member in the archive —
                // link to the canonical desired File sharing the hash.
                if de.etype == EntryType::Hardlink {
                    return canonical_link(&self.desired.entries, de)
                        .map(|c| format!("link:{c}"))
                        .ok_or_else(|| "blocked:no-content-source".to_string());
                }
                Ok(format!("member:{}", de.path))
            }
            DesiredContent::Unavailable => Err("blocked:no-content-source".to_string()),
        }
    }
}

/// Bytewise-first desired `File` entry sharing `de`'s hash — the canonical
/// inode member for a desired hardlink path. Entries sharing the inode also
/// share recorded meta (mode/uid/gid), so require those too when they
/// disambiguate among same-hash candidates.
fn canonical_link<'e>(entries: &'e BTreeMap<String, Entry>, de: &Entry) -> Option<&'e str> {
    let files = |strict: bool| {
        entries.values().filter(move |d| {
            d.etype == EntryType::File
                && d.hash == de.hash
                && (!strict || (d.mode == de.mode && d.uid == de.uid && d.gid == de.gid))
        })
    };
    files(true)
        .map(|d| d.path.as_str())
        .min()
        .or_else(|| files(false).map(|d| d.path.as_str()).min())
}

/// The desired side's content supply during translation (mirrors
/// `ContentSource` but borrows — no path cloning per lookup).
enum DesiredContent {
    Tree,
    Archive,
    Unavailable,
}

/// Paths that will carry a given content hash once apply finishes —
/// eligible COPY sources for in-tree dedup. Preferred: UNCHANGED baseline
/// paths (they never move). MOVED destinations work too — COPY runs after
/// MOVE in the fixed order, so the content is in place by then.
fn stable_dup_sources(
    baseline: &TreeState,
    report: &[CmpEntry],
    policy: ConflictPolicy,
    gone: &BTreeSet<&str>,
) -> BTreeMap<String, String> {
    // Baseline paths vacated by moves or quarantines are not stable sources.
    let mut vacated: BTreeSet<&str> = BTreeSet::new();
    let mut moved_dests: Vec<(&str, &str)> = Vec::new(); // (hash, to)
    for e in report {
        match e.bucket {
            Bucket::Moved | Bucket::MovedModified => {
                if let Some(f) = &e.from {
                    vacated.insert(f.as_str());
                }
            }
            _ => {}
        }
        if e.bucket == Bucket::Moved && !e.dir_aggregate && e.etype.carries_content()
            && let (Some(f), Some(t)) = (&e.from, &e.to)
            && let Some(h) = &baseline.entries[f.as_str()].hash
        {
            moved_dests.push((h.as_str(), t.as_str()));
        }
    }
    // Conflict paths lose their local content under every policy but `ours`.
    if policy != ConflictPolicy::Ours {
        for e in report {
            if e.bucket == Bucket::Modified && !e.meta_only && e.etype.carries_content()
                && let Some(p) = &e.path
            {
                vacated.insert(p.as_str());
            }
            if e.bucket == Bucket::MovedModified {
                // `from` vacates under keep-both/quarantine/theirs.
                if let Some(f) = &e.from {
                    vacated.insert(f.as_str());
                }
            }
        }
    }
    let mut map: BTreeMap<String, String> = BTreeMap::new();
    for (p, e) in &baseline.entries {
        if !e.etype.carries_content() || p.is_empty() {
            continue;
        }
        let Some(h) = &e.hash else { continue };
        if vacated.contains(p.as_str()) || gone.contains(p.as_str()) {
            continue;
        }
        map.entry(h.clone()).or_insert_with(|| p.clone());
    }
    for (h, to) in moved_dests {
        map.entry(h.to_string()).or_insert_with(|| to.to_string());
    }
    map
}

/// Placeholder batch name stamped into quarantine dests during generation;
/// replaced by `batch-<hash8>` of the finalized op list so that identical
/// inputs produce byte-identical plans (spec: deterministic except ts).
const BATCH_PLACEHOLDER: &str = "PENDINGBATCH";

/// Translate `compare(baseline=target, target=desired)` into ordered ops.
/// The quarantine batch name is derived deterministically from the ops.
pub fn generate(
    baseline: &TreeState,
    desired: &DesiredSource,
    report: &[CmpEntry],
    policy: ConflictPolicy,
) -> Vec<Op> {
    let content = match &desired.content {
        ContentSource::Tree => DesiredContent::Tree,
        ContentSource::Archive => DesiredContent::Archive,
        ContentSource::Unavailable => DesiredContent::Unavailable,
    };
    let mut b = Builder {
        baseline,
        desired: &desired.state,
        policy,
        batch: BATCH_PLACEHOLDER.to_string(),
        quarantine: Vec::new(),
        blocking_prune: Vec::new(),
        mkdir: Vec::new(),
        mov: Vec::new(),
        copy: Vec::new(),
        restore: Vec::new(),
        meta: Vec::new(),
        prune: Vec::new(),
        dir_meta: Vec::new(),
        dir_meta_paths: BTreeSet::new(),
        n_blocked: 0,
        desired_content: content,
    };

    // Baseline paths that become GONE records (needed before op emission to
    // compute stable COPY sources).
    let mut gone_paths: BTreeSet<&str> = BTreeSet::new();
    for e in report {
        if e.bucket == Bucket::Gone
            && let Some(p) = &e.path
        {
            gone_paths.insert(p.as_str());
        }
    }
    let dup_sources = stable_dup_sources(baseline, report, policy, &gone_paths);

    // Set of baseline paths that already-quarantined ancestor dirs cover —
    // skip their individual quarantines (they ride along inside).
    let mut covered: BTreeSet<String> = BTreeSet::new();

    for e in report {
        match e.bucket {
            Bucket::Unchanged => {}
            Bucket::Modified => translate_modified(&mut b, e),
            Bucket::Moved | Bucket::MovedModified
                if e.from == e.to
                    && b.baseline.entries[e.from.as_ref().unwrap()].etype
                        != b.desired.entries[e.to.as_ref().unwrap()].etype =>
            {
                // Same path, different entry type (e.g. file ↔ hardlink):
                // a type change, not a relocation — resolve as a conflict.
                translate_type_conflict(&mut b, e.from.as_ref().unwrap());
            }
            Bucket::Moved => translate_moved(&mut b, e),
            Bucket::MovedModified => translate_moved_modified(&mut b, e),
            Bucket::Gone => translate_gone(&mut b, e, report, &mut covered),
            Bucket::Introduced => translate_introduced(&mut b, e, &dup_sources),
            Bucket::Ambiguous => translate_ambiguous(&mut b, e, &covered),
        }
    }

    // Stage 6 meta pass: for every desired path whose content arrives via
    // MOVE or dir-aggregate, emit SET_META when baseline-supplied meta
    // differs from desired meta.
    for e in report {
        if e.bucket != Bucket::Moved {
            continue;
        }
        let (Some(f), Some(t)) = (&e.from, &e.to) else { continue };
        let (be, de) = (&baseline.entries[f], &desired.state.entries[t]);
        if Meta::of(be) != Meta::of(de) {
            if de.etype == EntryType::Dir {
                b.dir_meta_paths.insert(t.clone());
            } else {
                b.meta.push((
                    t.clone(),
                    vec![Op::SetMeta {
                        path: t.clone(),
                        before: Meta::of(be),
                        after: Meta::of(de),
                    }],
                ));
            }
        }
        // Aggregated dir members: compare each consumed pair's meta.
        if e.dir_aggregate {
            aggregate_meta(&mut b, f, t);
        }
    }
    // MKDIR'd dirs: fresh dirs need desired meta (mtime/mode) — they have no
    // baseline entry; `before` placeholder = desired, apply journals the true
    // before. Dir stamps go to the post-prune `dir_meta` group.
    for e in report {
        if e.bucket == Bucket::Introduced && e.etype == EntryType::Dir {
            b.dir_meta_paths.insert(e.path.clone().unwrap());
        }
    }

    // Parent dirs of every mutating op get their mtime bumped by the fs at
    // exec time (child create/remove). If the parent is a desired dir it
    // needs a final meta stamp — emitted in `dir_meta`, after prunes.
    let mut touched = b.dir_meta_paths.clone();
    for g in [
        &b.quarantine,
        &b.blocking_prune,
        &b.mkdir,
        &b.mov,
        &b.copy,
        &b.restore,
        &b.meta,
        &b.prune,
    ] {
        for (_, cluster) in g {
            for op in cluster {
                let mut paths = vec![op.key_path()];
                if let Op::Move { from, .. } = op {
                    paths.push(from); // both endpoints' parents bump
                }
                for p in paths {
                    if let Some((par, _)) = p.rsplit_once('/') {
                        touched.insert(par.to_string());
                    }
                }
            }
        }
    }
    for p in touched {
        let Some(de) = b.desired.entries.get(&p) else {
            continue;
        };
        if de.etype != EntryType::Dir {
            continue;
        }
        let before = b
            .baseline
            .entries
            .get(&p)
            .map(Meta::of)
            .unwrap_or_else(|| Meta::of(de));
        b.dir_meta.push((
            p.clone(),
            vec![Op::SetMeta {
                path: p,
                before,
                after: Meta::of(de),
            }],
        ));
    }

    let mut ops = assemble(b);

    // Derive the quarantine batch name from the finalized ops so identical
    // inputs yield identical plans; then stamp it into every dest/source
    // string that still carries the placeholder.
    let canon = serde_json::to_string(&ops).unwrap_or_default();
    let bh = blake3::hash(canon.as_bytes()).to_hex();
    let batch = format!("batch-{}", &bh[..8]);
    for op in &mut ops {
        match op {
            Op::Quarantine { quarantine_dest, .. } => {
                *quarantine_dest = quarantine_dest.replacen(BATCH_PLACEHOLDER, &batch, 1);
            }
            Op::Copy { from, .. } | Op::Move { from, .. } => {
                *from = from.replacen(BATCH_PLACEHOLDER, &batch, 1);
            }
            Op::Restore { source, .. } => {
                *source = source.replacen(BATCH_PLACEHOLDER, &batch, 1);
            }
            _ => {}
        }
    }
    ops
}

/// Emit SET_META for every consumed member of a `D -> E` aggregate whose
/// baseline meta differs from desired meta.
fn aggregate_meta(b: &mut Builder, d: &str, e_dir: &str) {
    let d_prefix = format!("{d}/");
    let e_prefix = format!("{e_dir}/");
    for (rel_path, be) in &b.baseline.entries {
        let Some(rel) = rel_path.strip_prefix(&d_prefix) else {
            continue;
        };
        let to = format!("{e_prefix}{rel}");
        let Some(de) = b.desired.entries.get(&to) else {
            continue; // straggler — handled as its own record
        };
        if be.etype == de.etype && Meta::of(be) != Meta::of(de) {
            if de.etype == EntryType::Dir {
                b.dir_meta_paths.insert(to);
            } else {
                b.meta.push((
                    to.clone(),
                    vec![Op::SetMeta {
                        path: to,
                        before: Meta::of(be),
                        after: Meta::of(de),
                    }],
                ));
            }
        }
    }
}

fn translate_modified(b: &mut Builder, e: &CmpEntry) {
    let p = e.path.as_ref().unwrap();
    let be = &b.baseline.entries[p];
    let de = &b.desired.entries[p];
    if e.meta_only {
        if be.etype == EntryType::Dir {
            b.dir_meta_paths.insert(p.clone());
        } else {
            b.meta.push((
                p.clone(),
                vec![Op::SetMeta {
                    path: p.clone(),
                    before: Meta::of(be),
                    after: Meta::of(de),
                }],
            ));
        }
        return;
    }
    match be.etype {
        EntryType::Symlink if de.etype == EntryType::Symlink => {
            // Link-target change = link difference → RELINK (spec 005 table).
            b.meta.push((
                p.clone(),
                vec![Op::Relink {
                    path: p.clone(),
                    before: be.link_target.clone(),
                    after: de.link_target.clone().unwrap_or_default(),
                    meta: Some(Meta::of(de)),
                }],
            ));
        }
        EntryType::Dir => {}
        _ => translate_type_conflict(b, p),
    }
}

/// Same-path conflict (`from == to` type changes, or a MODIFIED record
/// whose desired side isn't a baseline symlink): the path is occupied, so
/// evict it per policy and create the desired entry — which may be any
/// entry kind, not just content.
fn translate_type_conflict(b: &mut Builder, p: &str) {
    let p = p.to_string();
    let be = &b.baseline.entries[&p];
    let de = &b.desired.entries[&p];
    match b.policy {
        ConflictPolicy::Ours => {
            b.quarantine.push((
                p.clone(),
                vec![Op::Conflict {
                    path: p.clone(),
                    policy: "ours".into(),
                    note: "kept local version".into(),
                }],
            ));
        }
        ConflictPolicy::KeepBoth => {
            let dest = b.conflict_dest(&p, be.hash.as_deref().unwrap_or("local"));
            let mut cluster = vec![
                Op::Conflict {
                    path: p.clone(),
                    policy: "keep-both".into(),
                    note: format!("local kept at {dest}"),
                },
                Op::Move {
                    from: p.clone(),
                    to: dest,
                    hash: be.hash.clone(),
                },
            ];
            // A desired DIR must be created in the same cluster — the MKDIR
            // group runs BEFORE moves, so a standalone MKDIR at an occupied
            // path would fail its precondition.
            if de.etype == EntryType::Dir {
                cluster.push(Op::Mkdir {
                    path: p.clone(),
                    mode: de.mode,
                });
                b.dir_meta_paths.insert(p.clone());
                b.mov.push((p.clone(), cluster));
            } else {
                b.mov.push((p.clone(), cluster));
                emit_desired_at(b, &p, de);
            }
        }
        ConflictPolicy::Quarantine | ConflictPolicy::Theirs => {
            b.conflict_eviction(&p, format!("{} wins", b.policy.as_str()));
            if de.etype == EntryType::Dir {
                b.mkdir.push((
                    p.clone(),
                    vec![Op::Mkdir {
                        path: p.clone(),
                        mode: de.mode,
                    }],
                ));
                b.dir_meta_paths.insert(p.clone());
            } else {
                emit_desired_at(b, &p, de);
            }
        }
    }
}

/// Emit the op that creates desired entry `de` at path `to` (post-eviction).
fn emit_desired_at(b: &mut Builder, to: &str, de: &Entry) {
    match de.etype {
        EntryType::Symlink => {
            b.meta.push((
                to.to_string(),
                vec![Op::Relink {
                    path: to.to_string(),
                    before: None,
                    after: de.link_target.clone().unwrap_or_default(),
                    meta: Some(Meta::of(de)),
                }],
            ));
        }
        EntryType::Dir => {
            b.mkdir.push((
                to.to_string(),
                vec![Op::Mkdir {
                    path: to.to_string(),
                    mode: de.mode,
                }],
            ));
            b.dir_meta_paths.insert(to.to_string());
        }
        _ => emit_restore(b, to, de),
    }
}

fn translate_moved(b: &mut Builder, e: &CmpEntry) {
    let (from, to) = (e.from.clone().unwrap(), e.to.clone().unwrap());
    let be = &b.baseline.entries[&from];
    b.mov.push((
        from.clone(),
        vec![Op::Move {
            from: from.clone(),
            to: to.clone(),
            hash: if be.etype.carries_content() {
                be.hash.clone()
            } else {
                None
            },
        }],
    ));
}

fn translate_moved_modified(b: &mut Builder, e: &CmpEntry) {
    let (from, to) = (e.from.clone().unwrap(), e.to.clone().unwrap());
    let be = &b.baseline.entries[&from];
    let de = &b.desired.entries[&to];
    match b.policy {
        ConflictPolicy::Ours => {
            b.quarantine.push((
                from.clone(),
                vec![Op::Conflict {
                    path: from.clone(),
                    policy: "ours".into(),
                    note: "kept local version".into(),
                }],
            ));
        }
        ConflictPolicy::KeepBoth => {
            let dest = b.conflict_dest(&to, be.hash.as_deref().unwrap_or("local"));
            b.mov.push((
                from.clone(),
                vec![
                    Op::Conflict {
                        path: to.clone(),
                        policy: "keep-both".into(),
                        note: format!("local kept at {dest}"),
                    },
                    Op::Move {
                        from: from.clone(),
                        to: dest,
                        hash: be.hash.clone(),
                    },
                ],
            ));
            emit_desired_at(b, &to, de);
        }
        ConflictPolicy::Quarantine | ConflictPolicy::Theirs => {
            b.conflict_eviction(&from, format!("{} wins", b.policy.as_str()));
            emit_desired_at(b, &to, de);
        }
    }
}

fn translate_gone(
    b: &mut Builder,
    e: &CmpEntry,
    report: &[CmpEntry],
    covered: &mut BTreeSet<String>,
) {
    let p = e.path.as_ref().unwrap().clone();
    if covered.contains(&p) {
        return; // rides inside an ancestor's quarantine
    }
    let be = &b.baseline.entries[&p];
    if be.etype == EntryType::Dir {
        // A dir with no file/symlink descendants is empty in effect — spec
        // table: empty dirs absent from desired get PRUNE_EMPTY_DIR, not
        // quarantine. Deepest-first ordering prunes children before parents.
        if b
            .baseline_descendants(&p)
            .iter()
            .all(|de| de.etype == EntryType::Dir)
        {
            let ops = vec![Op::PruneEmptyDir {
                path: p.clone(),
                mode: be.mode,
            }];
            if b.desired.entries.contains_key(&p)
                && b.desired.entries[&p].etype != EntryType::Dir
            {
                b.blocking_prune.push((p.clone(), ops));
            } else {
                b.prune.push((p.clone(), ops));
            }
            return;
        }
        // Wholesale quarantine when no descendant file is claimed by desired
        // (all gone or empty); otherwise quarantine members individually and
        // prune the husk at the end.
        let moved_out = b
            .baseline_descendants(&p)
            .iter()
            .any(|de| {
                report.iter().any(|r| {
                    (r.bucket == Bucket::Moved || r.bucket == Bucket::MovedModified)
                        && r.from.as_deref() == Some(de.path.as_str())
                })
            });
        if !moved_out {
            b.quarantine.push((
                p.clone(),
                vec![Op::Quarantine {
                    path: p.clone(),
                    quarantine_dest: b.quarantine_dest(&p),
                    hash: None,
                }],
            ));
            for de in b.baseline_descendants(&p) {
                covered.insert(de.path.clone());
            }
            return;
        }
        // Descendants moved out → prune after everything (or early if a
        // desired non-dir re-claims this path).
        let ops = vec![Op::PruneEmptyDir {
            path: p.clone(),
            mode: be.mode,
        }];
        if b.desired.entries.contains_key(&p)
            && b.desired.entries[&p].etype != EntryType::Dir
        {
            b.blocking_prune.push((p.clone(), ops));
        } else {
            b.prune.push((p.clone(), ops));
        }
        return;
    }
    b.quarantine.push((
        p.clone(),
        vec![Op::Quarantine {
            path: p.clone(),
            quarantine_dest: b.quarantine_dest(&p),
            hash: be.hash.clone(),
        }],
    ));
}

fn translate_introduced(
    b: &mut Builder,
    e: &CmpEntry,
    dup_sources: &BTreeMap<String, String>,
) {
    let p = e.path.as_ref().unwrap().clone();
    let de = &b.desired.entries[&p];
    match de.etype {
        EntryType::Dir => {
            b.mkdir.push((
                p.clone(),
                vec![Op::Mkdir {
                    path: p.clone(),
                    mode: de.mode,
                }],
            ));
        }
        EntryType::Symlink => {
            b.meta.push((
                p.clone(),
                vec![Op::Relink {
                    path: p.clone(),
                    before: None,
                    after: de.link_target.clone().unwrap_or_default(),
                    meta: Some(Meta::of(de)),
                }],
            ));
        }
        EntryType::Hardlink => {
            // Link to the bytewise-first desired File sharing the hash —
            // scan types hardlink paths after their canonical file, so that
            // file is always the canonical inode member.
            let canon = canonical_link(&b.desired.entries, de);
            match canon {
                Some(c) => {
                    b.restore.push((
                        p.clone(),
                        vec![Op::Restore {
                            to: p.clone(),
                            source: format!("link:{c}"),
                            hash: de.hash.clone(),
                            meta: Some(Meta::of(de)),
                            blocked: false,
                        }],
                    ));
                }
                None => emit_restore(b, &p, de),
            }
        }
        EntryType::File => {
            // In-tree duplicate wins over any external source (spec 005
            // content-source priority 1).
            if let Some(h) = &de.hash
                && let Some(from) = dup_sources.get(h)
            {
                b.copy.push((
                    p.clone(),
                    vec![Op::Copy {
                        from: from.clone(),
                        to: p.clone(),
                        hash: h.clone(),
                        link: false,
                        meta: Some(Meta::of(de)),
                    }],
                ));
                return;
            }
            emit_restore(b, &p, de);
        }
    }
}

fn emit_restore(b: &mut Builder, to: &str, de: &Entry) {
    let op = b.restore_op(to, de);
    if let Op::Restore { blocked: true, .. } = op {
        b.n_blocked += 1;
    }
    b.restore.push((to.to_string(), vec![op]));
}

fn translate_ambiguous(b: &mut Builder, e: &CmpEntry, covered: &BTreeSet<String>) {
    // Never guess a pairing: quarantine the baseline candidates (they are
    // absent from desired) and COPY/RELINK content into each desired path.
    // The quarantined first candidate is the COPY source — quarantine runs
    // earlier in the fixed order, so the content is reachable there. A
    // from-path already inside a wholesale-quarantined dir still lands at
    // its computed dest (the dir move preserves relative layout).
    let srcs = e.candidates_from.clone();
    let mut marked = false;
    for f in &srcs {
        if covered.contains(f) {
            continue;
        }
        let be = &b.baseline.entries[f];
        let cluster = if !marked {
            marked = true;
            vec![
                Op::Conflict {
                    path: f.clone(),
                    policy: "ambiguous".into(),
                    note: "unresolved move candidates; copying, never guessing".into(),
                },
                Op::Quarantine {
                    path: f.clone(),
                    quarantine_dest: b.quarantine_dest(f),
                    hash: be.hash.clone(),
                },
            ]
        } else {
            vec![Op::Quarantine {
                path: f.clone(),
                quarantine_dest: b.quarantine_dest(f),
                hash: be.hash.clone(),
            }]
        };
        b.quarantine.push((f.clone(), cluster));
    }
    let first_q = b.quarantine_dest(&srcs[0]);
    for t in &e.candidates_to {
        let de = &b.desired.entries[t];
        match de.etype {
            EntryType::Symlink => {
                b.meta.push((
                    t.clone(),
                    vec![Op::Relink {
                        path: t.clone(),
                        before: None,
                        after: e.link_target.clone().unwrap_or_default(),
                        meta: Some(Meta::of(de)),
                    }],
                ));
            }
            EntryType::File => {
                let key = group_hash(e, de);
                b.copy.push((
                    t.clone(),
                    vec![Op::Copy {
                        from: first_q.clone(),
                        to: t.clone(),
                        hash: key.unwrap_or_default(),
                        link: false,
                        meta: Some(Meta::of(de)),
                    }],
                ));
            }
            // A hardlink desire must create a link, not a plain file — the
            // quarantined bytes are the wrong type for this path.
            _ => emit_desired_at(b, t, de),
        }
    }
}

fn group_hash(e: &CmpEntry, de: &Entry) -> Option<String> {
    de.hash.clone().or_else(|| e.hash.clone())
}

fn assemble(mut b: Builder) -> Vec<Op> {
    for g in [
        &mut b.quarantine,
        &mut b.blocking_prune,
        &mut b.mkdir,
        &mut b.mov,
        &mut b.copy,
        &mut b.restore,
        &mut b.meta,
        &mut b.prune,
        &mut b.dir_meta,
    ] {
        g.sort_by(|a, b| a.0.cmp(&b.0));
    }
    // MKDIR shallowest-first; PRUNE deepest-first.
    b.mkdir
        .sort_by(|a, b| a.0.matches('/').count().cmp(&b.0.matches('/').count()).then(a.0.cmp(&b.0)));
    b.prune
        .sort_by(|a, b| b.0.matches('/').count().cmp(&a.0.matches('/').count()).then(a.0.cmp(&b.0)));
    // Blocking prunes also deepest-first (nested re-claimed dirs).
    b.blocking_prune
        .sort_by(|a, b| b.0.matches('/').count().cmp(&a.0.matches('/').count()).then(a.0.cmp(&b.0)));
    // Hardlink restores depend on their canonical file being in place —
    // sort them after every plain restore regardless of path order.
    b.restore.sort_by_key(|(k, ops)| {
        let is_link = ops.iter().any(|o| {
            matches!(o, Op::Restore { source, .. } if source.starts_with("link:"))
        });
        (is_link, k.clone())
    });

    let mut ops = Vec::new();
    // Blocking prunes sit between MOVE and COPY: moves must first vacate
    // the dir's members, and the dir must be gone before a non-dir op can
    // re-claim its path.
    for g in [
        b.quarantine,
        b.mkdir,
        b.mov,
        b.blocking_prune,
        b.copy,
        b.restore,
        b.meta,
        b.prune,
        // Dir meta stamps last: child mutations bump dir mtimes during
        // exec, so a dir stamp earlier in the order would be undone.
        b.dir_meta,
    ] {
        for (_, cluster) in g {
            ops.extend(cluster);
        }
    }
    // All MOVE ops execute before any COPY, so a copy source that names a
    // moved path must be rewritten to the move's destination (conflict
    // name or quarantine slot) — the bytes are still there. link: restore
    // canons are desired-side paths and are NOT rewritten: a baseline file
    // moved aside there is exactly what makes room for the desired file
    // the link must target.
    let moved: BTreeMap<String, String> = ops
        .iter()
        .filter_map(|o| {
            if let Op::Move { from, to, .. } = o {
                Some((from.clone(), to.clone()))
            } else {
                None
            }
        })
        .collect();
    for o in &mut ops {
        if let Op::Copy { from, .. } = o {
            *from = resolve_moved(&moved, from);
        }
    }
    ops
}

fn resolve_moved(moved: &BTreeMap<String, String>, p: &str) -> String {
    let mut cur = p.to_string();
    for _ in 0..64 {
        if let Some(next) = moved.get(&cur) {
            cur = next.clone();
            continue;
        }
        // A file inside a moved dir follows the dir's move.
        let mut best = "";
        let mut dest = "";
        for (f, t) in moved {
            if cur.starts_with(&format!("{f}/")) && f.len() > best.len() {
                best = f;
                dest = t;
            }
        }
        if best.is_empty() {
            return cur;
        }
        cur = format!("{dest}/{}", &cur[best.len() + 1..]);
    }
    cur
}

pub fn summarize(ops: &[Op]) -> BTreeMap<String, u64> {
    let mut s: BTreeMap<String, u64> = BTreeMap::new();
    for op in ops {
        let key = match op {
            Op::Move { .. } => "move",
            Op::Copy { .. } => "copy",
            Op::Restore { blocked: true, .. } => "blocked",
            Op::Restore { .. } => "restore",
            Op::Quarantine { .. } => "quarantine",
            Op::Conflict { .. } => "conflict",
            Op::Mkdir { .. } => "mkdir",
            Op::PruneEmptyDir { .. } => "prune_empty_dir",
            Op::SetMeta { .. } => "set_meta",
            Op::Relink { .. } => "relink",
        };
        *s.entry(key.to_string()).or_default() += 1;
    }
    s
}

/// BLAKE3 hash of the canonical ops serialization — the journal's plan id.
pub fn plan_hash(ops: &[PlanOp]) -> Result<String> {
    let text = serde_json::to_string(ops)?;
    Ok(crate::hash::hash_bytes(text.as_bytes()))
}

pub fn parse_plan(text: &str) -> Result<PlanFile> {
    let p: PlanFile = serde_json::from_str(text)
        .map_err(|e| Error::usage(format!("invalid plan file: {e}")))?;
    if p.format != FORMAT && p.format != LEGACY_FORMAT {
        return Err(Error::usage(format!(
            "unknown plan format {:?} (expected {FORMAT:?})",
            p.format
        )));
    }
    if p.version != VERSION {
        return Err(Error::usage(format!(
            "unsupported plan version {} (this spoor reads v{VERSION})",
            p.version
        )));
    }
    Ok(p)
}

pub fn write_plan(p: &PlanFile, out: &Path) -> Result<()> {
    let text = serde_json::to_string_pretty(p)?;
    std::fs::write(out, format!("{text}\n"))?;
    Ok(())
}

// ---------- `plan` command ----------

pub struct PlanCmdOpts {
    pub conflict_policy: Option<String>,
    pub no_multipart: bool,
    pub jobs: usize,
    pub json: bool,
}

/// `spoor plan <target-dir> --to <desired-source> [-o plan.json]`
/// Read-only w.r.t. the target tree; writes the plan file and prints a
/// summary. Exit 1 when the plan is non-empty (spec 001 exit table).
pub fn cmd_plan(
    _root: &Path,
    target: &Path,
    desired_src: &str,
    output: Option<&Path>,
    opts: &PlanCmdOpts,
) -> Result<i32> {
    let target = target.canonicalize().map_err(|e| {
        Error::usage(format!("target dir {}: {e}", target.display()))
    })?;
    if !target.is_dir() {
        return Err(Error::usage(format!(
            "plan target {} is not a directory",
            target.display()
        )));
    }

    // Baseline = the target dir adapted as a source (ledger if present);
    // the desired arg resolves like compare's sources (relative to --root).
    let baseline = crate::source::adapt(
        &target,
        target.to_str().unwrap_or("."),
        opts.jobs,
        !opts.no_multipart,
    )?;
    let desired = adapt_desired(_root, desired_src, opts.jobs, !opts.no_multipart)?;
    if desired.synthetic {
        eprintln!(
            "note: {} ingested via synthetic manifest (foreign archive)",
            desired.descriptor
        );
    }

    let cfg = crate::config::Config::load(&target.join(crate::ledger::SPOOR_DIR))?;
    let policy = match &opts.conflict_policy {
        Some(p) => ConflictPolicy::parse(p)?,
        None => ConflictPolicy::parse(&cfg.reconcile.conflict_policy)?,
    };

    let copts = crate::compare::CompareOpts {
        similarity_threshold: cfg.similarity_threshold,
        allow_inode_match: baseline.live_inodes && matches!(desired.kind.as_str(), "tree"),
    };
    let report = crate::compare::compare(&baseline.state, &desired.state, &copts);

    let ops = generate(&baseline.state, &desired, &report.entries, policy);
    let summary = summarize(&ops);
    let plan_ops: Vec<PlanOp> = ops
        .into_iter()
        .enumerate()
        .map(|(i, op)| PlanOp {
            seq: (i + 1) as u64,
            op,
        })
        .collect();

    let plan = PlanFile {
        format: FORMAT.to_string(),
        version: VERSION,
        created_at: chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
        target_root: target.display().to_string(),
        desired_source: desired_src.to_string(),
        desired_kind: desired.kind.clone(),
        desired_path: desired.path.as_ref().map(|p| p.display().to_string()),
        ingest_content: desired.ingest_content.as_ref().map(|p| p.display().to_string()),
        conflict_policy: policy.as_str().to_string(),
        ops: plan_ops,
        summary,
    };

    let out_path = match output {
        Some(p) => p.to_path_buf(),
        None => {
            let ts = chrono::Utc::now().format("%Y%m%d-%H%M%S");
            std::env::current_dir()?.join(format!("spoor-plan-{ts}.json"))
        }
    };
    write_plan(&plan, &out_path)?;

    if opts.json {
        println!("{}", serde_json::to_string_pretty(&plan)?);
    } else {
        let total = plan.ops.len();
        if total == 0 {
            println!("plan: target already matches desired state (no ops)");
        } else {
            println!(
                "plan: {} ops for {} -> desired {}",
                total,
                target.display(),
                desired.descriptor
            );
            for (k, v) in &plan.summary {
                println!("  {k:<16} {v}");
            }
            if plan.summary.get("blocked").copied().unwrap_or(0) > 0 {
                println!("  (blocked ops need --skip-blocked at apply time)");
            }
        }
        println!("wrote {}", out_path.display());
    }
    Ok(if plan.ops.is_empty() { 0 } else { 1 })
}
