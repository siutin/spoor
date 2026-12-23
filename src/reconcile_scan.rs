//! Scan-vs-ledger diff → event attribution.
//!
//! P1 scope: exact matching only — same-path compare, then move attribution
//! by (dev, inode) pairing and 1:1 hash pairing. Similarity / AMBIGUOUS
//! buckets are P2 (spec 004) and deliberately absent here.

use std::collections::{BTreeMap, HashSet};

use serde_json::{json, Value};

use crate::ledger::PrevState;
use crate::scan::{Entry, EntryType, TreeState};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChangeKind {
    Create,
    Delete,
    Move,
    Modify,
    Meta,
    Link,
    TypeChange,
}

/// One attributed change between the previous ledger state and a fresh scan.
/// For `Delete`, `entry` is the last-known (old) entry; otherwise `entry` is
/// the new-state entry.
#[derive(Debug, Clone)]
pub struct Change {
    pub kind: ChangeKind,
    /// Subject path (post-move path for Move).
    pub path: String,
    pub old_path: Option<String>,
    pub entry: Entry,
    /// Hash of the previous state where applicable (delete/modify/typechange).
    pub prev_hash: Option<String>,
    pub detail: Value,
    /// Watch-event ids this change was attributed from (spec 002: watcher
    /// attribution wins — the move's event rows already exist, so apply_scan
    /// marks them consumed and inserts no scan-side move event).
    pub watch_ids: Vec<i64>,
}

/// (kind, path, old_path, hash, detail) tuples as inserted into `events`.
pub type EventParts<'a> = (
    &'static str,
    &'a str,
    Option<&'a str>,
    Option<&'a str>,
    &'a Value,
);

impl Change {
    pub fn events(&self) -> Vec<EventParts<'_>> {
        match self.kind {
            ChangeKind::TypeChange => vec![
                ("delete", &self.path, None, self.prev_hash.as_deref(), &self.detail),
                ("create", &self.path, None, self.entry.hash.as_deref(), &self.detail),
            ],
            ChangeKind::Move => vec![(
                "move",
                &self.path,
                self.old_path.as_deref(),
                self.entry.hash.as_deref(),
                &self.detail,
            )],
            ChangeKind::Create => vec![(
                "create",
                &self.path,
                None,
                self.entry.hash.as_deref(),
                &self.detail,
            )],
            ChangeKind::Delete => vec![(
                "delete",
                &self.path,
                None,
                self.prev_hash.as_deref(),
                &self.detail,
            )],
            ChangeKind::Modify => vec![(
                "modify",
                &self.path,
                None,
                self.entry.hash.as_deref(),
                &self.detail,
            )],
            ChangeKind::Meta => vec![(
                "meta",
                &self.path,
                None,
                self.entry.hash.as_deref(),
                &self.detail,
            )],
            ChangeKind::Link => vec![("link", &self.path, None, None, &self.detail)],
        }
    }

    pub fn describe(&self) -> String {
        match self.kind {
            ChangeKind::Create => format!("create   {}", self.path),
            ChangeKind::Delete => format!("delete   {}", self.path),
            ChangeKind::Move => {
                format!("move     {} -> {}", self.old_path.as_deref().unwrap_or("?"), self.path)
            }
            ChangeKind::Modify => format!("modify   {}", self.path),
            ChangeKind::Meta => {
                let fields = self.detail["fields"]
                    .as_array()
                    .map(|a| {
                        a.iter()
                            .filter_map(|v| v.as_str())
                            .collect::<Vec<_>>()
                            .join(",")
                    })
                    .unwrap_or_default();
                format!("meta     {} ({fields})", self.path)
            }
            ChangeKind::Link => {
                format!("relink   {} -> {}", self.path, self.detail["target_after"].as_str().unwrap_or("?"))
            }
            ChangeKind::TypeChange => {
                format!("retype   {} ({} -> {})", self.path,
                    self.detail["type_before"].as_str().unwrap_or("?"),
                    self.detail["type_after"].as_str().unwrap_or("?"))
            }
        }
    }

    pub fn to_json(&self, scan_id: Option<i64>) -> Value {
        json!({
            "scan_id": scan_id,
            "kind": match self.kind {
                ChangeKind::Create => "create",
                ChangeKind::Delete => "delete",
                ChangeKind::Move => "move",
                ChangeKind::Modify => "modify",
                ChangeKind::Meta => "meta",
                ChangeKind::Link => "link",
                ChangeKind::TypeChange => "retype",
            },
            "path": self.path,
            "old_path": self.old_path,
            "hash": self.entry.hash,
            "detail": self.detail,
        })
    }
}

/// Counts by kind for the churn summary line.
#[derive(Debug, Default)]
pub struct Summary {
    pub creates: usize,
    pub deletes: usize,
    pub moves: usize,
    pub modifies: usize,
    pub metas: usize,
    pub links: usize,
    pub typechanges: usize,
}

impl Summary {
    pub fn is_empty(&self) -> bool {
        self.creates + self.deletes + self.moves + self.modifies + self.metas + self.links
            + self.typechanges
            == 0
    }

    pub fn describe(&self) -> String {
        if self.is_empty() {
            return "no changes".to_string();
        }
        let mut parts = Vec::new();
        let mut add = |n: usize, one: &str, many: &str| {
            if n > 0 {
                parts.push(format!("{n} {}", if n == 1 { one } else { many }));
            }
        };
        add(self.creates, "created", "created");
        add(self.moves, "moved", "moved");
        add(self.modifies, "modified", "modified");
        add(self.metas, "meta change", "meta changes");
        add(self.links, "relinked", "relinked");
        add(self.typechanges, "retyped", "retyped");
        add(self.deletes, "deleted", "deleted");
        parts.join(", ")
    }

    pub fn to_json(&self) -> Value {
        json!({
            "created": self.creates,
            "deleted": self.deletes,
            "moved": self.moves,
            "modified": self.modifies,
            "meta": self.metas,
            "relinked": self.links,
            "retyped": self.typechanges,
        })
    }
}

pub fn summarize(changes: &[Change]) -> Summary {
    let mut s = Summary::default();
    for c in changes {
        match c.kind {
            ChangeKind::Create => s.creates += 1,
            ChangeKind::Delete => s.deletes += 1,
            ChangeKind::Move => s.moves += 1,
            ChangeKind::Modify => s.modifies += 1,
            ChangeKind::Meta => s.metas += 1,
            ChangeKind::Link => s.links += 1,
            ChangeKind::TypeChange => s.typechanges += 1,
        }
    }
    s
}

/// Metadata-only differences between a previous entry and a fresh scan.
/// Returns the list of changed field names, or None if identical.
fn meta_diff(old: &Entry, new: &Entry) -> Option<Vec<&'static str>> {
    let mut fields = Vec::new();
    if old.mode != new.mode {
        fields.push("mode");
    }
    if old.uid != new.uid {
        fields.push("uid");
    }
    if old.gid != new.gid {
        fields.push("gid");
    }
    if old.mtime != new.mtime {
        fields.push("mtime");
    }
    if old.nlink != new.nlink {
        fields.push("nlink");
    }
    if old.xattrs != new.xattrs {
        fields.push("xattrs");
    }
    if fields.is_empty() {
        None
    } else {
        Some(fields)
    }
}

/// Path-component edit distance used to prefer nearer move candidates.
/// Counts differing components (same-directory rename = 1).
/// Shared with the P2 compare engine's disambiguation order.
fn path_distance(a: &str, b: &str) -> usize {
    crate::pairing::path_distance(a, b)
}

/// A watcher-witnessed move the next scan should treat as already
/// attributed (spec 002: watcher attribution wins). `event_ids` are the
/// `events` rows that record the (possibly chained) move(s).
#[derive(Debug, Clone)]
pub struct WatchMove {
    pub from: String,
    pub to: String,
    pub event_ids: Vec<i64>,
}

/// Compose unconsumed watch `move` events (`id, old_path, path`, id-ordered)
/// into scan-time forced pairings. Chains are resolved only through
/// intermediate paths absent from `new` — a chain endpoint that still
/// exists in the fresh scan ends the chain there; a pair whose terminal is
/// absent is dropped (nothing to pair it with).
pub fn compose_watch_pairs(events: &[(i64, String, String)], new: &TreeState) -> Vec<WatchMove> {
    // Latest move from each source path (a recreated path can legitimately
    // appear as a `from` in two unconsumed events).
    let mut by_from: BTreeMap<&str, (i64, &str)> = BTreeMap::new();
    for (id, from, to) in events {
        if by_from.get(from.as_str()).is_none_or(|(p, _)| *p < *id) {
            by_from.insert(from.as_str(), (*id, to.as_str()));
        }
    }
    // A `from` that is itself the `to` of another witnessed move is a chain
    // intermediate — folded into the longer chain, not a separate pair —
    // unless it still exists in the scan (surviving intermediates end their
    // chains and are pairable in their own right).
    let tos: HashSet<&str> = by_from.values().map(|(_, t)| *t).collect();
    let mut out = Vec::new();
    for from in by_from.keys() {
        if tos.contains(from) && !new.entries.contains_key(*from) {
            continue;
        }
        let mut ids = Vec::new();
        let mut cur = *from;
        let mut terminal = None;
        for _ in 0..64 {
            let Some((id, to)) = by_from.get(cur) else { break };
            ids.push(*id);
            if new.entries.contains_key(*to) {
                terminal = Some(*to);
                break;
            }
            cur = *to;
        }
        if let Some(to) = terminal {
            out.push(WatchMove {
                from: from.to_string(),
                to: to.to_string(),
                event_ids: ids,
            });
        }
    }
    out
}

/// Verdict for an inode-matched candidate pair (spec 013).
#[derive(Debug)]
enum InodeVerdict {
    /// The entry's identifying content is unchanged (same hash for
    /// content-bearing types, same target for symlinks, n/a for dirs) —
    /// a pure rename, where inode evidence legitimately disambiguates
    /// identical-content copies.
    Unchanged,
    /// Hash changed but chunk overlap meets compare's MOVED_MODIFIED
    /// standard — a move+edit. Carries the similarity score for the event
    /// detail.
    Corroborated(f64),
}

/// Inode-continuity gate (spec 013): (dev,inode) equality may corroborate
/// a move but never convicts alone — ext4 recycles recently freed inodes
/// (rsync delete+create, editors writing via rename), so a changed pair
/// commits only when content overlap also reaches `similarity_threshold`
/// (the same threshold compare uses for moved_modified). `None` rejects
/// the pairing; the paths fall through to delete+create, the honest
/// attribution. Changed symlinks can't be chunk-scored, so a retarget is
/// rejected the same way.
fn inode_verdict(src: &Entry, dst: &Entry, similarity_threshold: f64) -> Option<InodeVerdict> {
    match src.etype {
        EntryType::File | EntryType::Hardlink if src.hash != dst.hash => {
            crate::pairing::corroborated_similarity(src, dst, similarity_threshold)
                .map(InodeVerdict::Corroborated)
        }
        EntryType::Symlink if src.link_target != dst.link_target => None,
        _ => Some(InodeVerdict::Unchanged),
    }
}

/// Compute the attributed change list between previous ledger state and a
/// fresh `TreeState`, with watcher-witnessed move pairings applied first:
/// a watch event is exact, so its (from → to) pairing is taken before any
/// inference and its `Change` is flagged with the watch event ids.
/// Pure — no I/O.
pub fn reconcile_watch(
    prev: &PrevState,
    new: &TreeState,
    forced: &[WatchMove],
    similarity_threshold: f64,
) -> Vec<Change> {
    let mut changes: Vec<Change> = Vec::new();

    // --- pass 1: same-path comparison ---
    let mut appeared: Vec<&String> = Vec::new();
    for (p, ne) in &new.entries {
        match prev.present.get(p) {
            None => appeared.push(p),
            Some(oe) => {
                if oe.etype != ne.etype {
                    changes.push(Change {
                        kind: ChangeKind::TypeChange,
                        path: p.clone(),
                        old_path: None,
                        entry: ne.clone(),
                        prev_hash: oe.hash.clone(),
            watch_ids: Vec::new(),
                        detail: json!({
                            "type_before": oe.etype.as_str(),
                            "type_after": ne.etype.as_str(),
                        }),
                    });
                    continue;
                }
                match ne.etype {
                    EntryType::File | EntryType::Hardlink => {
                        if oe.hash != ne.hash {
                            changes.push(Change {
                                kind: ChangeKind::Modify,
                                path: p.clone(),
                                old_path: None,
                                entry: ne.clone(),
                                prev_hash: oe.hash.clone(),
            watch_ids: Vec::new(),
                                detail: json!({
                                    "size_before": oe.size,
                                    "size_after": ne.size,
                                    "hash_before": oe.hash,
                                    "hash_after": ne.hash,
                                }),
                            });
                        } else if let Some(fields) = meta_diff(oe, ne) {
                            changes.push(Change {
                                kind: ChangeKind::Meta,
                                path: p.clone(),
                                old_path: None,
                                entry: ne.clone(),
                                prev_hash: None,
            watch_ids: Vec::new(),
                                detail: json!({"fields": fields}),
                            });
                        }
                    }
                    EntryType::Symlink => {
                        if oe.link_target != ne.link_target {
                            changes.push(Change {
                                kind: ChangeKind::Link,
                                path: p.clone(),
                                old_path: None,
                                entry: ne.clone(),
                                prev_hash: None,
            watch_ids: Vec::new(),
                                detail: json!({
                                    "target_before": oe.link_target,
                                    "target_after": ne.link_target,
                                }),
                            });
                        } else if let Some(fields) = meta_diff(oe, ne) {
                            changes.push(Change {
                                kind: ChangeKind::Meta,
                                path: p.clone(),
                                old_path: None,
                                entry: ne.clone(),
                                prev_hash: None,
            watch_ids: Vec::new(),
                                detail: json!({"fields": fields}),
                            });
                        }
                    }
                    EntryType::Dir => {
                        if let Some(fields) = meta_diff(oe, ne) {
                            changes.push(Change {
                                kind: ChangeKind::Meta,
                                path: p.clone(),
                                old_path: None,
                                entry: ne.clone(),
                                prev_hash: None,
            watch_ids: Vec::new(),
                                detail: json!({"fields": fields}),
                            });
                        }
                    }
                }
            }
        }
    }
    let appeared_set: HashSet<&str> = appeared.iter().map(|s| s.as_str()).collect();

    // --- pass 2: move attribution ---
    // Sources: entries deleted since last scan + older tombstones.
    let mut sources: Vec<&Entry> = Vec::new();
    let mut deleted_paths: Vec<&String> = Vec::new();
    for (p, e) in &prev.present {
        if !new.entries.contains_key(p) {
            deleted_paths.push(p);
            sources.push(e);
        }
    }
    // Sources [..present_sources) are fresh deletions; the rest are older
    // tombstones. Tombstones stay eligible for watch-forced pairs and the
    // content-key pass (an exact-hash resurrection is a legitimate move)
    // but NOT for inode continuity: a tombstone's deletion was already
    // attributed in its own window, so pairing a live file against it via
    // a recycled inode fabricates a cross-window move (spec 014a — the
    // production failure where a scan-3 tombstone caught a scan-4 file).
    let present_sources = sources.len();
    // tombstone sources: skip any whose path also appears live now — those are
    // handled as same-path revives, not moves.
    for e in prev.tombstones.values() {
        if !appeared_set.contains(e.path.as_str()) {
            sources.push(e);
        }
    }

    let mut used_src: HashSet<usize> = HashSet::new();
    let mut used_dst: HashSet<String> = HashSet::new();
    // (src idx, dst, watch ids, corroborating similarity — spec 013)
    let mut moves: Vec<(usize, &Entry, Vec<i64>, Option<f64>)> = Vec::new();

    // Watcher-witnessed pairs first: exact by construction, so they take
    // precedence over every inference below (spec 002 attribution rule).
    // Unlike inode continuity, a watch move is live-observed evidence, not
    // post-hoc inference — no content corroboration is required (spec 013).
    for wm in forced {
        if used_dst.contains(&wm.to) || !appeared_set.contains(wm.to.as_str()) {
            continue;
        }
        let Some(si) = sources.iter().position(|s| s.path == wm.from) else {
            continue;
        };
        if used_src.contains(&si) {
            continue;
        }
        used_src.insert(si);
        used_dst.insert(wm.to.clone());
        moves.push((si, &new.entries[wm.to.as_str()], wm.event_ids.clone(), None));
    }

    // Inode-continuity pass — scan-only evidence: (dev,inode) survives in
    // the ledger but not in manifests or archives, so compare can never
    // see it (specs 002/004 document when outputs may legitimately
    // differ). Inode equality corroborates, never convicts alone
    // (spec 013): a hash-changed pair commits only when chunk overlap also
    // meets compare's moved_modified threshold. Groups share the same
    // mutual-best disambiguation as compare (crate::pairing).
    {
        let mut src_by_inode: BTreeMap<(u64, u64), Vec<usize>> = BTreeMap::new();
        for (i, s) in sources.iter().enumerate() {
            if used_src.contains(&i) || i >= present_sources {
                continue;
            }
            if let (Some(dev), Some(ino)) = (s.dev, s.inode) {
                src_by_inode.entry((dev, ino)).or_default().push(i);
            }
        }
        let mut dst_by_inode: BTreeMap<(u64, u64), Vec<&String>> = BTreeMap::new();
        for na_path in &appeared {
            if used_dst.contains(na_path.as_str()) {
                continue;
            }
            let na = &new.entries[*na_path];
            if let (Some(dev), Some(ino)) = (na.dev, na.inode) {
                dst_by_inode.entry((dev, ino)).or_default().push(*na_path);
            }
        }
        for (key, dsts) in &dst_by_inode {
            let Some(cands) = src_by_inode.get(key) else { continue };
            // Type must be compatible: dir<->dir, symlink<->symlink,
            // content<->content (file/hardlink subtype is position-dependent
            // and may legitimately change).
            let compat = |s: &Entry| {
                let d = &new.entries[dsts[0].as_str()];
                s.etype.carries_content() == d.etype.carries_content()
                    && (s.etype.carries_content() || s.etype == d.etype)
            };
            let mut bs: Vec<&Entry> = cands
                .iter()
                .copied()
                .filter(|i| !used_src.contains(i) && compat(sources[*i]))
                .map(|i| sources[i])
                .collect();
            let mut ts: Vec<&Entry> = dsts
                .iter()
                .filter(|p| !used_dst.contains(p.as_str()))
                .map(|p| &new.entries[p.as_str()])
                .collect();
            bs.sort_by(|a, b| a.path.cmp(&b.path));
            ts.sort_by(|a, b| a.path.cmp(&b.path));
            for (be, te) in crate::pairing::mutual_best(&mut bs, &mut ts, |b, t| {
                crate::pairing::pair_cost(b, t, true)
            }) {
                // A rejected verdict leaves both sides free: they fall
                // through to delete+create rather than a fabricated move.
                let Some(verdict) = inode_verdict(be, te, similarity_threshold) else {
                    continue;
                };
                let Some(si) = sources.iter().position(|s| std::ptr::eq(*s, be)) else {
                    continue;
                };
                used_src.insert(si);
                used_dst.insert(te.path.clone());
                let similarity = match verdict {
                    InodeVerdict::Corroborated(s) => Some(s),
                    InodeVerdict::Unchanged => None,
                };
                moves.push((si, te, Vec::new(), similarity));
            }
        }
    }

    // Content-key pass — identical to the compare engine's stage 3
    // (crate::pairing): files/hardlinks group by content hash, symlinks by
    // link target; unique mutual-best pairs commit; remainders are
    // ambiguous and fall through to create+delete, never guessed.
    {
        let mut src_groups: BTreeMap<String, Vec<usize>> = BTreeMap::new();
        for (i, s) in sources.iter().enumerate() {
            if used_src.contains(&i) {
                continue;
            }
            if let Some(k) = crate::pairing::group_key(s) {
                src_groups.entry(k).or_default().push(i);
            }
        }
        let mut dst_groups: BTreeMap<String, Vec<&String>> = BTreeMap::new();
        for na_path in &appeared {
            if used_dst.contains(na_path.as_str()) {
                continue;
            }
            if let Some(k) = crate::pairing::group_key(&new.entries[*na_path]) {
                dst_groups.entry(k).or_default().push(*na_path);
            }
        }
        for (key, dsts) in &dst_groups {
            let Some(cands) = src_groups.get(key) else { continue };
            let mut bs: Vec<&Entry> = cands
                .iter()
                .copied()
                .filter(|i| !used_src.contains(i))
                .map(|i| sources[i])
                .collect();
            let mut ts: Vec<&Entry> = dsts
                .iter()
                .filter(|p| !used_dst.contains(p.as_str()))
                .map(|p| &new.entries[p.as_str()])
                .collect();
            bs.sort_by(|a, b| a.path.cmp(&b.path));
            ts.sort_by(|a, b| a.path.cmp(&b.path));
            for (be, te) in crate::pairing::mutual_best(&mut bs, &mut ts, |b, t| {
                crate::pairing::pair_cost(b, t, true)
            }) {
                let Some(si) = sources.iter().position(|s| std::ptr::eq(*s, be)) else {
                    continue;
                };
                used_src.insert(si);
                used_dst.insert(te.path.clone());
                moves.push((si, te, Vec::new(), None));
            }
        }
    }

    // Emit moves (deterministic order: by old path, then new path).
    moves.sort_by(|a, b| {
        (sources[a.0].path.as_str(), a.1.path.as_str())
            .cmp(&(sources[b.0].path.as_str(), b.1.path.as_str()))
    });
    for (si, dst, watch_ids, similarity) in moves {
        let src = sources[si];
        let mut detail = json!({
            "inode": src.inode,
            "path_distance": path_distance(&src.path, &dst.path),
        });
        if !watch_ids.is_empty() {
            detail["attribution"] = json!("watch");
        }
        if src.hash != dst.hash && src.etype.carries_content() {
            detail["hash_changed"] = json!(true);
        }
        if let Some(s) = similarity {
            // Inode-corroborated move+edit (spec 013): record the score
            // that justified the pairing.
            detail["similarity"] = json!(s);
        }
        changes.push(Change {
            kind: ChangeKind::Move,
            path: dst.path.clone(),
            old_path: Some(src.path.clone()),
            entry: dst.clone(),
            prev_hash: src.hash.clone(),
            watch_ids,
            detail,
        });
        // A renamed file whose content also changed records both the move
        // and the modification.
        if src.etype.carries_content() && src.hash != dst.hash {
            changes.push(Change {
                kind: ChangeKind::Modify,
                path: dst.path.clone(),
                old_path: None,
                entry: dst.clone(),
                prev_hash: src.hash.clone(),
            watch_ids: Vec::new(),
                detail: json!({
                    "size_before": src.size,
                    "size_after": dst.size,
                    "hash_before": src.hash,
                    "hash_after": dst.hash,
                    "via": "move",
                }),
            });
        }
    }

    // Remaining deletions (prev-present sources not consumed) → delete events.
    for p in deleted_paths {
        let still_used = sources
            .iter()
            .enumerate()
            .any(|(i, s)| used_src.contains(&i) && s.path == *p);
        if still_used {
            continue;
        }
        let oe = &prev.present[p];
        changes.push(Change {
            kind: ChangeKind::Delete,
            path: p.clone(),
            old_path: None,
            entry: oe.clone(),
            prev_hash: oe.hash.clone(),
            watch_ids: Vec::new(),
            detail: json!({}),
        });
    }

    // Remaining appeared → create events.
    for p in appeared {
        if used_dst.contains(p.as_str()) {
            continue;
        }
        changes.push(Change {
            kind: ChangeKind::Create,
            path: p.clone(),
            old_path: None,
            entry: new.entries[p].clone(),
            prev_hash: None,
            watch_ids: Vec::new(),
            detail: json!({}),
        });
    }

    changes
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file_entry(path: &str, hash: &str, ino: u64) -> Entry {
        Entry {
            path: path.to_string(),
            etype: EntryType::File,
            hash: Some(hash.to_string()),
            size: Some(10),
            mode: 0o644,
            uid: 0,
            gid: 0,
            mtime: 1.0,
            inode: Some(ino),
            dev: Some(1),
            nlink: Some(1),
            link_target: None,
            xattrs: None,
            chunks: None,
        }
    }

    fn prev(entries: Vec<Entry>) -> PrevState {
        PrevState {
            present: entries.into_iter().map(|e| (e.path.clone(), e)).collect(),
            tombstones: BTreeMap::new(),
        }
    }

    fn new_state(entries: Vec<Entry>) -> TreeState {
        TreeState {
            entries: entries.into_iter().map(|e| (e.path.clone(), e)).collect(),
        }
    }

    #[test]
    fn rename_is_move_not_create_delete() {
        let p = prev(vec![file_entry("a.txt", "h1", 42)]);
        let n = new_state(vec![file_entry("b.txt", "h1", 42)]);
        let changes = reconcile_watch(&p, &n, &[], 0.5);
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0].kind, ChangeKind::Move);
        assert_eq!(changes[0].old_path.as_deref(), Some("a.txt"));
        assert_eq!(changes[0].path, "b.txt");
    }

    #[test]
    fn rename_hash_only_still_moves() {
        // Different inode recorded (hint lost) but same content, 1:1 group.
        let p = prev(vec![file_entry("a.txt", "h1", 42)]);
        let n = new_state(vec![file_entry("b.txt", "h1", 99)]);
        let changes = reconcile_watch(&p, &n, &[], 0.5);
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0].kind, ChangeKind::Move);
    }

    #[test]
    fn duplicate_content_is_not_guessed() {
        // One delete, two appears with same hash → ambiguous → create+delete.
        let p = prev(vec![file_entry("a.txt", "h1", 42)]);
        let n = new_state(vec![
            file_entry("b.txt", "h1", 7),
            file_entry("c.txt", "h1", 8),
        ]);
        let changes = reconcile_watch(&p, &n, &[], 0.5);
        let kinds: Vec<_> = changes.iter().map(|c| c.kind).collect();
        assert!(kinds.contains(&ChangeKind::Delete));
        assert_eq!(
            kinds.iter().filter(|k| **k == ChangeKind::Create).count(),
            2
        );
    }

    #[test]
    fn edit_is_modify() {
        let mut ne = file_entry("a.txt", "h2", 42);
        ne.size = Some(20);
        let p = prev(vec![file_entry("a.txt", "h1", 42)]);
        let n = new_state(vec![ne]);
        let changes = reconcile_watch(&p, &n, &[], 0.5);
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0].kind, ChangeKind::Modify);
    }

    #[test]
    fn chmod_is_meta() {
        let mut ne = file_entry("a.txt", "h1", 42);
        ne.mode = 0o755;
        let p = prev(vec![file_entry("a.txt", "h1", 42)]);
        let n = new_state(vec![ne]);
        let changes = reconcile_watch(&p, &n, &[], 0.5);
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0].kind, ChangeKind::Meta);
    }

    #[test]
    fn tombstone_is_move_source() {
        // 'a' was tombstoned earlier; now its content reappears at 'b'.
        let p = PrevState {
            present: BTreeMap::new(),
            tombstones: [("a.txt".to_string(), file_entry("a.txt", "h1", 42))]
                .into_iter()
                .collect(),
        };
        let n = new_state(vec![file_entry("b.txt", "h1", 42)]);
        let changes = reconcile_watch(&p, &n, &[], 0.5);
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0].kind, ChangeKind::Move);
        assert_eq!(changes[0].old_path.as_deref(), Some("a.txt"));
    }

    #[test]
    fn forced_watch_pair_beats_inference_and_carries_ids() {
        // Ledger has a.txt (hash h1); scan sees b.txt + c.txt both h1 —
        // ambiguous for inference, but the watcher witnessed a->b exactly.
        let p = prev(vec![file_entry("a.txt", "h1", 42)]);
        let n = new_state(vec![
            file_entry("b.txt", "h1", 7),
            file_entry("c.txt", "h1", 8),
        ]);
        let wm = WatchMove {
            from: "a.txt".into(),
            to: "b.txt".into(),
            event_ids: vec![5],
        };
        let changes = reconcile_watch(&p, &n, &[wm], 0.5);
        let mv = changes
            .iter()
            .find(|c| c.kind == ChangeKind::Move)
            .expect("forced move");
        assert_eq!(mv.path, "b.txt");
        assert_eq!(mv.old_path.as_deref(), Some("a.txt"));
        assert_eq!(mv.watch_ids, vec![5]);
        // c.txt stays a plain create — the ambiguity was never guessed.
        assert!(changes
            .iter()
            .any(|c| c.kind == ChangeKind::Create && c.path == "c.txt"));
    }

    #[test]
    fn compose_chains_through_absent_intermediates() {
        // a->b then b->c witnessed; b is gone, c is present.
        let n = new_state(vec![file_entry("c.txt", "h1", 9)]);
        let events = vec![
            (1, "a.txt".to_string(), "b.txt".to_string()),
            (2, "b.txt".to_string(), "c.txt".to_string()),
        ];
        let pairs = compose_watch_pairs(&events, &n);
        assert_eq!(pairs.len(), 1);
        assert_eq!(pairs[0].from, "a.txt");
        assert_eq!(pairs[0].to, "c.txt");
        assert_eq!(pairs[0].event_ids, vec![1, 2]);
    }

    #[test]
    fn compose_stops_at_surviving_intermediate() {
        // a->b witnessed, but b is still in the scan — no composition past it.
        let n = new_state(vec![
            file_entry("b.txt", "h1", 7),
            file_entry("c.txt", "h1", 9),
        ]);
        let events = vec![
            (1, "a.txt".to_string(), "b.txt".to_string()),
            (2, "b.txt".to_string(), "c.txt".to_string()),
        ];
        let pairs = compose_watch_pairs(&events, &n);
        assert_eq!(pairs.len(), 2);
        let ab = pairs.iter().find(|p| p.from == "a.txt").unwrap();
        assert_eq!(ab.to, "b.txt");
        assert_eq!(ab.event_ids, vec![1]);
    }

    fn chunked_entry(path: &str, hash: &str, ino: u64, size: u64, chunks: &[(&str, u64)]) -> Entry {
        let mut e = file_entry(path, hash, ino);
        e.size = Some(size);
        e.chunks = Some(
            chunks
                .iter()
                .map(|(h, l)| crate::hash::Chunk {
                    hash: h.to_string(),
                    len: *l,
                })
                .collect(),
        );
        e
    }

    // Spec 013: inode corroborates, never convicts alone — the example-vault
    // failure shape (rsync delete+create recycling an ext4 inode).
    #[test]
    fn inode_verdict_rejects_uncorroborated_reuse() {
        let src = chunked_entry(
            "a.html",
            "h1",
            42,
            1200,
            &[("c1", 400), ("c2", 400), ("c3", 400)],
        );
        // Zero overlap — no shared chunks at all.
        let dst = chunked_entry(
            "b.md",
            "h2",
            42,
            1200,
            &[("c7", 400), ("c8", 400), ("c9", 400)],
        );
        assert!(inode_verdict(&src, &dst, 0.5).is_none());
        // Unscorable — no chunk data on the new side.
        let dst_nochunks = file_entry("b.md", "h2", 42);
        assert!(inode_verdict(&src, &dst_nochunks, 0.5).is_none());
        // Overlap alone isn't enough: 0.6 ≥ 0.5 but the size ratio (120k
        // of 200k) fails compare's size_compat candidate filter.
        let big = chunked_entry(
            "a.bin",
            "h1",
            42,
            200000,
            &[
                ("c1", 40000),
                ("c2", 40000),
                ("c3", 40000),
                ("c4", 40000),
                ("c5", 40000),
            ],
        );
        let grown = chunked_entry(
            "b.bin",
            "h2",
            42,
            120000,
            &[("c1", 40000), ("c2", 40000), ("c3", 40000)],
        );
        assert!(inode_verdict(&big, &grown, 0.5).is_none());
    }

    #[test]
    fn inode_verdict_accepts_rename_and_corroborated_edit() {
        let src = chunked_entry(
            "a.txt",
            "h1",
            42,
            1200,
            &[("c1", 400), ("c2", 400), ("c3", 400)],
        );
        let renamed = chunked_entry(
            "b.txt",
            "h1",
            42,
            1200,
            &[("c1", 400), ("c2", 400), ("c3", 400)],
        );
        assert!(matches!(
            inode_verdict(&src, &renamed, 0.5),
            Some(InodeVerdict::Unchanged)
        ));
        // 800/1200 shared → 2/3 ≥ 0.5.
        let edited = chunked_entry(
            "b.txt",
            "h2",
            42,
            1200,
            &[("c1", 400), ("c2", 400), ("c9", 400)],
        );
        match inode_verdict(&src, &edited, 0.5) {
            Some(InodeVerdict::Corroborated(s)) => assert!((s - 2.0 / 3.0).abs() < 1e-9),
            v => panic!("expected corroborated, got {v:?}"),
        }
    }

    #[test]
    fn inode_verdict_rejects_retargeted_symlink() {
        let mut src = file_entry("a", "h", 42);
        src.etype = EntryType::Symlink;
        src.hash = None;
        src.link_target = Some("x".into());
        let mut dst = src.clone();
        dst.path = "b".into();
        dst.link_target = Some("y".into());
        assert!(inode_verdict(&src, &dst, 0.5).is_none());
        dst.link_target = Some("x".into());
        assert!(matches!(
            inode_verdict(&src, &dst, 0.5),
            Some(InodeVerdict::Unchanged)
        ));
    }

    #[test]
    fn reused_inode_unrelated_content_is_delete_create_not_move() {
        // Same (dev,inode), different hash, disjoint chunks → the inode
        // match is recycled, not continuity.
        let p = prev(vec![chunked_entry(
            "page.html",
            "h1",
            42,
            116651,
            &[("c1", 40000), ("c2", 40000), ("c3", 36651)],
        )]);
        let n = new_state(vec![chunked_entry(
            "notes.md",
            "h2",
            42,
            7968,
            &[("c7", 4000), ("c8", 3968)],
        )]);
        let changes = reconcile_watch(&p, &n, &[], 0.5);
        let kinds: Vec<_> = changes.iter().map(|c| c.kind).collect();
        assert!(!kinds.contains(&ChangeKind::Move), "{changes:?}");
        assert!(changes
            .iter()
            .any(|c| c.kind == ChangeKind::Delete && c.path == "page.html"));
        assert!(changes
            .iter()
            .any(|c| c.kind == ChangeKind::Create && c.path == "notes.md"));
    }

    #[test]
    fn inode_move_edit_records_similarity() {
        let p = prev(vec![chunked_entry(
            "a.txt",
            "h1",
            42,
            1200,
            &[("c1", 400), ("c2", 400), ("c3", 400)],
        )]);
        let n = new_state(vec![chunked_entry(
            "b.txt",
            "h2",
            42,
            1200,
            &[("c1", 400), ("c2", 400), ("c9", 400)],
        )]);
        let changes = reconcile_watch(&p, &n, &[], 0.5);
        let mv = changes
            .iter()
            .find(|c| c.kind == ChangeKind::Move)
            .expect("corroborated move");
        assert_eq!(mv.old_path.as_deref(), Some("a.txt"));
        assert_eq!(mv.path, "b.txt");
        assert_eq!(mv.detail["hash_changed"], json!(true));
        let s = mv.detail["similarity"].as_f64().expect("similarity");
        assert!((s - 2.0 / 3.0).abs() < 1e-9);
        // Move+edit still records the modification too.
        assert!(changes.iter().any(|c| c.kind == ChangeKind::Modify));
    }

    #[test]
    fn inode_disambiguates_identical_copies() {
        // Hash unchanged: inode evidence picks which of several
        // identical-content copies is the move (the legitimate use spec 013
        // preserves). b.txt shares a.txt's inode; c.txt is a fresh copy.
        let p = prev(vec![file_entry("a.txt", "h1", 42)]);
        let n = new_state(vec![
            file_entry("b.txt", "h1", 42),
            file_entry("c.txt", "h1", 7),
        ]);
        let changes = reconcile_watch(&p, &n, &[], 0.5);
        let mv = changes
            .iter()
            .find(|c| c.kind == ChangeKind::Move)
            .expect("inode-paired move");
        assert_eq!(mv.old_path.as_deref(), Some("a.txt"));
        assert_eq!(mv.path, "b.txt");
        assert!(mv.detail.get("similarity").is_none());
        assert!(changes
            .iter()
            .any(|c| c.kind == ChangeKind::Create && c.path == "c.txt"));
    }

    // Spec 014a: tombstones are not inode-continuity sources — the
    // tombstone's deletion was already attributed in its own window, and
    // inode reuse would fabricate a cross-window move. Here the tombstone
    // even shares (dev,inode) AND passes the similarity gate (2/3 ≥ 0.5);
    // the only pass that could pair it is inode continuity, so the new
    // file must stay a plain create.
    #[test]
    fn tombstone_is_not_an_inode_move_source() {
        let p = PrevState {
            present: BTreeMap::new(),
            tombstones: [(
                "old.txt".to_string(),
                chunked_entry(
                    "old.txt",
                    "h1",
                    42,
                    1200,
                    &[("c1", 400), ("c2", 400), ("c3", 400)],
                ),
            )]
            .into_iter()
            .collect(),
        };
        let n = new_state(vec![chunked_entry(
            "new.txt",
            "h2",
            42,
            1200,
            &[("c1", 400), ("c2", 400), ("c9", 400)],
        )]);
        let changes = reconcile_watch(&p, &n, &[], 0.5);
        assert!(
            !changes.iter().any(|c| c.kind == ChangeKind::Move),
            "{changes:?}"
        );
        assert!(
            changes
                .iter()
                .any(|c| c.kind == ChangeKind::Create && c.path == "new.txt")
        );
    }
}
