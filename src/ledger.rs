//! SQLite ledger: open/migrate; entries/scans/events CRUD (spec 002).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use rusqlite::{params, Connection, OptionalExtension};

use crate::error::{Error, Result};
use crate::reconcile_scan::{Change, ChangeKind};
use crate::scan::{Entry, EntryType, TreeState};

pub const SPOOR_DIR: &str = ".spoor";
/// Pre-rename state directory; migrated to `.spoor` on first use (spec 017).
pub const LEGACY_DIR: &str = ".cairn";
pub const LEDGER_FILE: &str = "ledger.sqlite";
const SCHEMA_VERSION: i64 = 3;
/// The lane that always exists (spec 019).
pub const MAIN_BRANCH: &str = "main";

const SCHEMA_V3: &str = r#"
CREATE TABLE meta (
  key   TEXT PRIMARY KEY,
  value TEXT NOT NULL
);

CREATE TABLE entries (
  id           INTEGER PRIMARY KEY,
  path         TEXT NOT NULL UNIQUE,
  type         TEXT NOT NULL CHECK (type IN ('file','dir','symlink','hardlink')),
  hash         TEXT,
  size         INTEGER,
  mode         INTEGER NOT NULL,
  uid          INTEGER NOT NULL,
  gid          INTEGER NOT NULL,
  mtime        REAL NOT NULL,
  inode        INTEGER,
  dev          INTEGER,
  nlink        INTEGER,
  link_target  TEXT,
  xattrs       TEXT,
  chunks       TEXT,
  first_seen   INTEGER NOT NULL REFERENCES scans(id),
  last_seen    INTEGER NOT NULL REFERENCES scans(id),
  present      INTEGER NOT NULL DEFAULT 1
);
CREATE INDEX idx_entries_hash   ON entries(hash)   WHERE present = 1;
CREATE INDEX idx_entries_inode  ON entries(dev, inode) WHERE present = 1;
CREATE INDEX idx_entries_parent ON entries(path);

-- Column notes live OUTSIDE the CREATE body — text between CREATE TABLE
-- and its closing paren is stored verbatim in sqlite_master, where `--`
-- comments break future ALTER TABLE ... DROP COLUMN rewrites.
-- scans.branch (spec 019): the lane the scan recorded onto; merge scans
--   carry merged_branch/merge_base_scan/merge_tip_scan lineage.
-- scans.message (spec 020): the owner's annotation — subjective
--   narrative, not observational data; NULL when unset.
CREATE TABLE scans (
  id          INTEGER PRIMARY KEY,
  started_at  REAL NOT NULL,
  finished_at REAL,
  trigger     TEXT NOT NULL,
  files       INTEGER,
  dirs        INTEGER,
  bytes       INTEGER,
  status      TEXT NOT NULL,
  branch          TEXT NOT NULL DEFAULT 'main',
  merged_branch   TEXT,
  merge_base_scan INTEGER,
  merge_tip_scan  INTEGER,
  message         TEXT
);
CREATE INDEX idx_scans_branch ON scans(branch);

-- spec 019: non-main lanes (main is implicit — it always exists and can
-- never be merged, abandoned, or purged).
CREATE TABLE branches (
  name       TEXT PRIMARY KEY,
  state      TEXT NOT NULL CHECK (state IN ('open','merged','abandoned')),
  base_scan  INTEGER,
  created_at REAL NOT NULL
);

CREATE TABLE events (
  id         INTEGER PRIMARY KEY,
  scan_id    INTEGER REFERENCES scans(id),
  ts         REAL NOT NULL,
  kind       TEXT NOT NULL CHECK (kind IN
    ('create','delete','move','modify','meta','link')),
  path       TEXT NOT NULL,
  old_path   TEXT,
  hash       TEXT,
  detail     TEXT,
  source     TEXT NOT NULL
);
CREATE INDEX idx_events_path ON events(path);
CREATE INDEX idx_events_ts   ON events(ts);
"#;

pub struct Ledger {
    conn: Connection,
    #[allow(dead_code)]
    root: PathBuf,
}

/// Previous ledger state for reconciliation.
pub struct PrevState {
    /// present = 1 rows, keyed by path.
    pub present: BTreeMap<String, Entry>,
    /// present = 0 tombstones, keyed by path (move attribution sources).
    pub tombstones: BTreeMap<String, Entry>,
}

/// A completed row from the `scans` table — one timeline window boundary.
#[derive(Clone)]
pub struct ScanRow {
    pub id: i64,
    /// Finish time (fall back to start) as epoch seconds.
    pub ts: f64,
    /// files + dirs recorded by the scan.
    pub entries: i64,
    /// The lane this scan recorded onto (spec 019; 'main' by default).
    pub branch: String,
    /// Merge lineage on a main-lane merge scan (spec 019): the merged
    /// lane's name and its first/last scan ids.
    pub merged_branch: Option<String>,
    pub merge_base_scan: Option<i64>,
    pub merge_tip_scan: Option<i64>,
    /// The owner's annotation (spec 020); NULL when unset.
    pub message: Option<String>,
}

/// A row from the `branches` table — one non-main lane (spec 019).
pub struct BranchRow {
    pub name: String,
    /// open | merged | abandoned.
    pub state: String,
    /// The scan id the lane forked at (latest scan at `branch start`).
    pub base_scan: Option<i64>,
}

/// A row from the `events` table.
pub struct EventRow {
    pub id: i64,
    pub scan_id: Option<i64>,
    pub ts: f64,
    pub kind: String,
    pub path: String,
    pub old_path: Option<String>,
    pub hash: Option<String>,
    pub detail: Option<String>,
    pub source: String,
}

pub(crate) fn now_f64() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as f64 + d.subsec_nanos() as f64 * 1e-9)
        .unwrap_or(0.0)
}

fn ledger_path(root: &Path) -> PathBuf {
    root.join(SPOOR_DIR).join(LEDGER_FILE)
}

/// Rename a legacy `.cairn/` state dir to `.spoor/` in place (spec 017):
/// atomic (same filesystem — it's always a child of root), one stderr note.
/// Both dirs present is a hard conflict — never silently pick one.
pub fn migrate_state_dir(root: &Path) -> Result<()> {
    let legacy = root.join(LEGACY_DIR);
    if !legacy.exists() {
        return Ok(());
    }
    let new = root.join(SPOOR_DIR);
    if new.exists() {
        return Err(Error::usage(format!(
            "state directory conflict: both {} and {} exist — \
             move or remove one before continuing",
            legacy.display(),
            new.display()
        )));
    }
    std::fs::rename(&legacy, &new)?;
    eprintln!(
        "note: migrated state directory {} -> {}",
        legacy.display(),
        new.display()
    );
    Ok(())
}

fn configure(conn: &Connection) -> Result<()> {
    conn.pragma_update(None, "busy_timeout", 5000)?;
    conn.pragma_update(None, "journal_mode", "WAL")?;
    conn.pragma_update(None, "foreign_keys", true)?;
    Ok(())
}

fn migrate(conn: &Connection) -> Result<()> {
    let mut version: i64 = conn.pragma_query_value(None, "user_version", |r| r.get(0))?;
    if version > SCHEMA_VERSION {
        return Err(Error::Ledger(format!(
            "ledger schema version {version} is newer than this spoor supports \
             ({SCHEMA_VERSION}); upgrade spoor"
        )));
    }
    if version == 0 {
        conn.execute_batch("BEGIN;")?;
        let res = (|| -> Result<()> {
            conn.execute_batch(SCHEMA_V3)?;
            conn.pragma_update(None, "user_version", SCHEMA_VERSION)?;
            conn.execute(
                "INSERT OR IGNORE INTO meta(key,value) VALUES
                 ('schema_version','3'),
                 ('hash_algo','blake3'),
                 ('cairn_version', ?1),
                 ('root_created_at', ?2)",
                params![env!("CARGO_PKG_VERSION"), now_f64().to_string()],
            )?;
            Ok(())
        })();
        match res {
            Ok(()) => {
                conn.execute_batch("COMMIT;")?;
                version = SCHEMA_VERSION;
            }
            Err(e) => {
                let _ = conn.execute_batch("ROLLBACK;");
                return Err(e);
            }
        }
    }
    // v1 → v2 (spec 019): scans gain the lane + merge-lineage columns and
    // the branches table appears. Additive and in-place; every pre-feature
    // scan lands on 'main' via the column default.
    if version == 1 {
        conn.execute_batch("BEGIN;")?;
        let res = (|| -> Result<()> {
            conn.execute_batch(
                "ALTER TABLE scans ADD COLUMN branch TEXT NOT NULL DEFAULT 'main';
                 ALTER TABLE scans ADD COLUMN merged_branch TEXT;
                 ALTER TABLE scans ADD COLUMN merge_base_scan INTEGER;
                 ALTER TABLE scans ADD COLUMN merge_tip_scan INTEGER;
                 CREATE INDEX idx_scans_branch ON scans(branch);
                 CREATE TABLE branches (
                   name       TEXT PRIMARY KEY,
                   state      TEXT NOT NULL CHECK (state IN ('open','merged','abandoned')),
                   base_scan  INTEGER,
                   created_at REAL NOT NULL
                 );
                 UPDATE meta SET value='2' WHERE key='schema_version';",
            )?;
            conn.pragma_update(None, "user_version", 2)?;
            Ok(())
        })();
        match res {
            Ok(()) => {
                conn.execute_batch("COMMIT;")?;
                version = 2;
            }
            Err(e) => {
                let _ = conn.execute_batch("ROLLBACK;");
                return Err(e);
            }
        }
    }
    // v2 → v3 (spec 020): scans gain `message`. Additive and in-place;
    // pre-existing scans keep NULL.
    if version == 2 {
        conn.execute_batch("BEGIN;")?;
        let res = (|| -> Result<()> {
            conn.execute_batch(
                "ALTER TABLE scans ADD COLUMN message TEXT;
                 UPDATE meta SET value='3' WHERE key='schema_version';",
            )?;
            conn.pragma_update(None, "user_version", SCHEMA_VERSION)?;
            Ok(())
        })();
        match res {
            Ok(()) => conn.execute_batch("COMMIT;")?,
            Err(e) => {
                let _ = conn.execute_batch("ROLLBACK;");
                return Err(e);
            }
        }
    }
    // Sanity: a valid ledger must answer the meta table.
    let sv: Option<String> = conn
        .query_row(
            "SELECT value FROM meta WHERE key='schema_version'",
            [],
            |r| r.get(0),
        )
        .optional()?;
    if sv.as_deref() != Some("3") {
        return Err(Error::Ledger(
            "ledger is corrupt or not a spoor ledger (meta.schema_version missing); \
             recover with `spoor scan --rebuild` (loses event history)"
                .to_string(),
        ));
    }
    Ok(())
}

impl Ledger {
    /// Open an existing ledger. Missing file is a usage error; a file that
    /// exists but is not a spoor ledger is a hard (exit 3) corruption error.
    pub fn open(root: &Path) -> Result<Ledger> {
        migrate_state_dir(root)?;
        let path = ledger_path(root);
        if !path.exists() {
            return Err(Error::usage(format!(
                "not a spoor root: {} has no .spoor/ledger.sqlite (run `spoor init`)",
                root.display()
            )));
        }
        let conn = Connection::open(&path)?;
        configure(&conn)?;
        migrate(&conn)?;
        Ok(Ledger {
            conn,
            root: root.to_path_buf(),
        })
    }

    /// Create a fresh ledger inside an existing `.spoor/` directory.
    /// Refuses to silently recreate over an existing healthy ledger.
    pub fn create(root: &Path) -> Result<Ledger> {
        let path = ledger_path(root);
        if path.exists() {
            let conn = Connection::open(&path)?;
            configure(&conn)?;
            migrate(&conn)?; // validates; errors on corrupt
            return Ok(Ledger {
                conn,
                root: root.to_path_buf(),
            });
        }
        let conn = Connection::open(&path)?;
        configure(&conn)?;
        migrate(&conn)?;
        Ok(Ledger {
            conn,
            root: root.to_path_buf(),
        })
    }

    /// Insert a `scans` row with status 'running' on `branch`; returns its id.
    pub fn begin_scan(&self, trigger: &str, branch: &str) -> Result<i64> {
        self.conn.execute(
            "INSERT INTO scans(started_at, trigger, status, branch)
             VALUES (?1, ?2, 'running', ?3)",
            params![now_f64(), trigger, branch],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    pub fn finish_scan(&self, id: i64, files: i64, dirs: i64, bytes: i64, status: &str) -> Result<()> {
        self.conn.execute(
            "UPDATE scans SET finished_at=?1, files=?2, dirs=?3, bytes=?4, status=?5 WHERE id=?6",
            params![now_f64(), files, dirs, bytes, status, id],
        )?;
        Ok(())
    }

    // ---------- lanes (spec 019) ----------

    fn meta(&self, key: &str) -> Result<Option<String>> {
        Ok(self
            .conn
            .query_row("SELECT value FROM meta WHERE key=?1", params![key], |r| {
                r.get(0)
            })
            .optional()?)
    }

    fn set_meta(&self, key: &str, value: &str) -> Result<()> {
        self.conn.execute(
            "INSERT INTO meta(key,value) VALUES(?1,?2)
             ON CONFLICT(key) DO UPDATE SET value=excluded.value",
            params![key, value],
        )?;
        Ok(())
    }

    /// The lane new scans record onto — workflow state in `meta`, not
    /// config. Absent key = 'main' (pre-feature ledgers, fresh inits).
    pub fn current_branch(&self) -> Result<String> {
        Ok(self
            .meta("current_branch")?
            .unwrap_or_else(|| MAIN_BRANCH.to_string()))
    }

    pub fn set_current_branch(&self, name: &str) -> Result<()> {
        self.set_meta("current_branch", name)
    }

    /// A non-main lane's row; `main` has no row (it is implicit).
    pub fn branch_row(&self, name: &str) -> Result<Option<BranchRow>> {
        Ok(self
            .conn
            .query_row(
                "SELECT name, state, base_scan FROM branches WHERE name=?1",
                params![name],
                |r| {
                    Ok(BranchRow {
                        name: r.get(0)?,
                        state: r.get(1)?,
                        base_scan: r.get(2)?,
                    })
                },
            )
            .optional()?)
    }

    /// All lanes except `main`, oldest first.
    pub fn list_branches(&self) -> Result<Vec<BranchRow>> {
        let mut st = self.conn.prepare(
            "SELECT name, state, base_scan FROM branches
             ORDER BY created_at, name",
        )?;
        let rows = st.query_map([], |r| {
            Ok(BranchRow {
                name: r.get(0)?,
                state: r.get(1)?,
                base_scan: r.get(2)?,
            })
        })?;
        Ok(rows.collect::<std::result::Result<_, _>>()?)
    }

    pub fn create_branch(&self, name: &str, base_scan: Option<i64>) -> Result<()> {
        self.conn.execute(
            "INSERT INTO branches(name, state, base_scan, created_at)
             VALUES (?1, 'open', ?2, ?3)",
            params![name, base_scan, now_f64()],
        )?;
        Ok(())
    }

    pub fn set_branch_state(&self, name: &str, state: &str) -> Result<()> {
        self.conn.execute(
            "UPDATE branches SET state=?2 WHERE name=?1",
            params![name, state],
        )?;
        Ok(())
    }

    /// Scan ids recorded on a lane, oldest first.
    pub fn lane_scans(&self, branch: &str) -> Result<Vec<i64>> {
        let mut st = self
            .conn
            .prepare("SELECT id FROM scans WHERE branch=?1 AND status='ok' ORDER BY id")?;
        let rows = st.query_map(params![branch], |r| r.get(0))?;
        Ok(rows.collect::<std::result::Result<_, _>>()?)
    }

    /// Latest completed scan id — the "current position" a new lane forks at.
    pub fn latest_scan_id(&self) -> Result<Option<i64>> {
        Ok(self
            .conn
            .query_row(
                "SELECT MAX(id) FROM scans WHERE status='ok'",
                [],
                |r| r.get(0),
            )
            .optional()?
            .flatten())
    }

    /// Stamp merge lineage onto a main-lane merge scan (spec 019):
    /// `base`/`tip` are the merged lane's first/last scan ids.
    pub fn annotate_merge(
        &self,
        scan_id: i64,
        merged_branch: &str,
        base: i64,
        tip: i64,
    ) -> Result<()> {
        self.conn.execute(
            "UPDATE scans SET merged_branch=?2, merge_base_scan=?3, merge_tip_scan=?4
             WHERE id=?1",
            params![scan_id, merged_branch, base, tip],
        )?;
        Ok(())
    }

    /// Actually delete a lane: its events, its scan rows, its branch row.
    /// Returns the number of scan rows deleted. The only destructive op
    /// (spec 019); callers restrict it to abandoned lanes + --yes.
    ///
    /// `entries.first_seen/last_seen` may dangle to the deleted scan ids —
    /// the FK is dropped for this transaction (it must be toggled outside
    /// one). The only consumer, tombstone gc, tolerates missing scan rows.
    pub fn purge_branch(&self, name: &str) -> Result<u64> {
        self.conn.pragma_update(None, "foreign_keys", false)?;
        let res = (|| -> Result<u64> {
            let tx = self.conn.unchecked_transaction()?;
            tx.execute(
                "DELETE FROM events WHERE scan_id IN
                 (SELECT id FROM scans WHERE branch=?1)",
                params![name],
            )?;
            let n = tx.execute("DELETE FROM scans WHERE branch=?1", params![name])?;
            tx.execute("DELETE FROM branches WHERE name=?1", params![name])?;
            tx.commit()?;
            Ok(n as u64)
        })();
        self.conn.pragma_update(None, "foreign_keys", true)?;
        res
    }

    /// Load the full current state (present rows + tombstones).
    pub fn load_entries(&self) -> Result<PrevState> {
        let mut st = self.conn.prepare(
            "SELECT path,type,hash,size,mode,uid,gid,mtime,inode,dev,nlink,link_target,xattrs,chunks,present
             FROM entries ORDER BY path",
        )?;
        let rows = st.query_map([], row_to_entry)?;
        let mut present = BTreeMap::new();
        let mut tombstones = BTreeMap::new();
        for r in rows {
            let (e, is_present) = r?;
            if is_present {
                present.insert(e.path.clone(), e);
            } else {
                tombstones.insert(e.path.clone(), e);
            }
        }
        Ok(PrevState { present, tombstones })
    }

    /// Load only the present state as a `TreeState` (manifest/stamp use).
    pub fn load_tree(&self) -> Result<TreeState> {
        let prev = self.load_entries()?;
        Ok(TreeState {
            entries: prev.present,
        })
    }

    /// Insert a watcher-witnessed move event (`scan_id` NULL — set when a
    /// scan consumes it; `source='watch'`, spec 002).
    pub fn insert_watch_move(
        &self,
        ts: f64,
        from: &str,
        to: &str,
        detail: &serde_json::Value,
    ) -> Result<()> {
        self.conn.execute(
            "INSERT INTO events(scan_id,ts,kind,path,old_path,hash,detail,source)
             VALUES (NULL,?1,'move',?2,?3,NULL,?4,'watch')",
            params![ts, to, from, serde_json::to_string(detail)?],
        )?;
        Ok(())
    }

    /// Watch `move` events not yet consumed by a scan, oldest first, as
    /// `(id, old_path, path)` triples.
    pub fn pending_watch_moves(&self) -> Result<Vec<(i64, String, String)>> {
        let mut st = self.conn.prepare(
            "SELECT id, old_path, path FROM events
             WHERE source='watch' AND kind='move' AND scan_id IS NULL
             ORDER BY id",
        )?;
        let rows = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
        Ok(rows.collect::<std::result::Result<_, _>>()?)
    }

    /// Reconcile a fresh scan against the ledger, apply all entry updates and
    /// append the attributed events — in one transaction.
    /// `similarity_threshold` is the config's moved_modified threshold, used
    /// to corroborate hash-changed inode pairings (spec 013).
    /// `event_base` (spec 019 merge): when set, the *recorded events*
    /// describe `event_base` → `new` — the merge window's main-tip →
    /// tree-now aggregate. Entry updates always reconcile the real ledger
    /// state (only it can drive the move/tombstone machinery); no replay.
    /// Returns the changes reported to the user (the event view).
    pub fn apply_scan(
        &self,
        new: &TreeState,
        scan_id: i64,
        source: &str,
        similarity_threshold: f64,
        event_base: Option<&TreeState>,
    ) -> Result<Vec<Change>> {
        let prev = self.load_entries()?;
        let watch = self.pending_watch_moves()?;
        let forced = crate::reconcile_scan::compose_watch_pairs(&watch, new);
        let changes =
            crate::reconcile_scan::reconcile_watch(&prev, new, &forced, similarity_threshold);
        // The event view: an ordinary scan emits `changes`; a merge scan
        // emits the base→tree aggregate, freshly diffed (no replay of the
        // lane's event rows). Watch pairings belong to the real diff only.
        let event_changes = event_base.map(|base| {
            let mut present = base.entries.clone();
            // Checkpoint manifests don't carry the root "" entry — take
            // the scan's own so the merge window neither invents a CREATE
            // for it nor reports its mtime churn.
            if let Some(root) = new.entries.get("") {
                present.insert(String::new(), root.clone());
            }
            let base_prev = PrevState {
                present,
                tombstones: BTreeMap::new(),
            };
            crate::reconcile_scan::reconcile_watch(&base_prev, new, &[], similarity_threshold)
        });
        let ts = now_f64();
        let tx = self.conn.unchecked_transaction()?;

        // Moves first, via a temp path namespace so chains/cycles
        // (a->b, b->c) cannot collide on the UNIQUE(path) constraint.
        let mut moved_sources: Vec<(String, String)> = Vec::new(); // (from, temp)
        for c in &changes {
            if c.kind == ChangeKind::Move {
                let from = c.old_path.as_ref().unwrap();
                let tmp = format!("\x00spoor-move-{from}");
                tx.execute(
                    "DELETE FROM entries WHERE path=?1 AND present=0",
                    params![&c.path],
                )?;
                tx.execute(
                    "UPDATE entries SET path=?1 WHERE path=?2",
                    params![tmp, from],
                )?;
                moved_sources.push((c.path.clone(), tmp));
            }
        }
        for c in &changes {
            if c.kind == ChangeKind::Move {
                let (_, tmp) = moved_sources
                    .iter()
                    .find(|(dst, _)| *dst == c.path)
                    .unwrap();
                update_entry_row(&tx, tmp, &c.entry, scan_id, true)?;
                tx.execute(
                    "UPDATE entries SET path=?1 WHERE path=?2",
                    params![c.path, tmp],
                )?;
            }
        }

        for c in &changes {
            match c.kind {
                ChangeKind::Move => {} // applied above
                ChangeKind::Create | ChangeKind::TypeChange => {
                    // Revive a tombstone row at this path in place, else insert.
                    update_entry_row(&tx, &c.path, &c.entry, scan_id, true)?;
                }
                ChangeKind::Modify | ChangeKind::Meta | ChangeKind::Link => {
                    update_entry_row(&tx, &c.path, &c.entry, scan_id, true)?;
                }
                ChangeKind::Delete => {
                    tx.execute(
                        "UPDATE entries SET present=0 WHERE path=?1",
                        params![c.path],
                    )?;
                }
            }
        }
        // Every surviving present row was observed this scan.
        tx.execute(
            "UPDATE entries SET last_seen=?1 WHERE present=1",
            params![scan_id],
        )?;

        // Watch-attributed moves: the event rows already exist — mark them
        // consumed by this scan; the event view must not re-emit them.
        let mut watch_pairs: std::collections::HashSet<(String, String)> =
            std::collections::HashSet::new();
        for c in &changes {
            if c.watch_ids.is_empty() {
                continue;
            }
            if let Some(o) = &c.old_path {
                watch_pairs.insert((o.clone(), c.path.clone()));
            }
            for id in &c.watch_ids {
                tx.execute(
                    "UPDATE events SET scan_id=?1 WHERE id=?2",
                    params![scan_id, id],
                )?;
            }
        }
        let emit = event_changes.as_ref().unwrap_or(&changes);
        for c in emit {
            if !c.watch_ids.is_empty() {
                continue; // already-consumed watch rows, not re-emitted
            }
            // A merge's base→tree view may recompute a move the watcher
            // already attributed — the witness rows win; don't double it.
            if event_changes.is_some()
                && c.kind == ChangeKind::Move
                && c.old_path
                    .as_ref()
                    .is_some_and(|o| watch_pairs.contains(&(o.clone(), c.path.clone())))
            {
                continue;
            }
            for ev in c.events() {
                tx.execute(
                    "INSERT INTO events(scan_id,ts,kind,path,old_path,hash,detail,source)
                     VALUES (?1,?2,?3,?4,?5,?6,?7,?8)",
                    params![
                        scan_id,
                        ts,
                        ev.0,
                        ev.1,
                        ev.2,
                        ev.3,
                        serde_json::to_string(&ev.4)?,
                        source
                    ],
                )?;
            }
        }
        tx.commit()?;
        Ok(event_changes.unwrap_or(changes))
    }

    /// Completed scans, oldest first (timeline window boundaries).
    /// Interrupted scans commit no events and carry no window.
    pub fn query_scans(&self) -> Result<Vec<ScanRow>> {
        let mut st = self.conn.prepare(
            "SELECT id, COALESCE(finished_at, started_at) AS ts,
                    COALESCE(files,0)+COALESCE(dirs,0) AS n,
                    branch, merged_branch, merge_base_scan, merge_tip_scan,
                    message
             FROM scans WHERE status='ok' ORDER BY id",
        )?;
        let rows = st.query_map([], |r| {
            Ok(ScanRow {
                id: r.get(0)?,
                ts: r.get(1)?,
                entries: r.get(2)?,
                branch: r.get(3)?,
                merged_branch: r.get(4)?,
                merge_base_scan: r.get(5)?,
                merge_tip_scan: r.get(6)?,
                message: r.get(7)?,
            })
        })?;
        Ok(rows.collect::<std::result::Result<_, _>>()?)
    }

    /// One scan row by id (`spoor note` needs existence + current text).
    pub fn scan_row(&self, id: i64) -> Result<Option<ScanRow>> {
        Ok(self
            .conn
            .query_row(
                "SELECT id, COALESCE(finished_at, started_at) AS ts,
                        COALESCE(files,0)+COALESCE(dirs,0) AS n,
                        branch, merged_branch, merge_base_scan, merge_tip_scan,
                        message
                 FROM scans WHERE id=?1 AND status='ok'",
                params![id],
                |r| {
                    Ok(ScanRow {
                        id: r.get(0)?,
                        ts: r.get(1)?,
                        entries: r.get(2)?,
                        branch: r.get(3)?,
                        merged_branch: r.get(4)?,
                        merge_base_scan: r.get(5)?,
                        merge_tip_scan: r.get(6)?,
                        message: r.get(7)?,
                    })
                },
            )
            .optional()?)
    }

    /// Write or clear a scan's message (spec 020). The message is the
    /// owner's annotation layer — stored verbatim, editable; an empty
    /// string clears to NULL.
    pub fn set_message(&self, scan_id: i64, message: Option<&str>) -> Result<()> {
        let message = message.filter(|m| !m.is_empty());
        self.conn.execute(
            "UPDATE scans SET message=?1 WHERE id=?2",
            params![message, scan_id],
        )?;
        Ok(())
    }

    /// Event history, oldest first, optionally filtered.
    pub fn query_events(
        &self,
        since: Option<f64>,
        path_prefix: Option<&str>,
    ) -> Result<Vec<EventRow>> {
        let mut st = self.conn.prepare(
            "SELECT id,scan_id,ts,kind,path,old_path,hash,detail,source
             FROM events WHERE (?1 IS NULL OR ts >= ?1) ORDER BY id",
        )?;
        let rows = st.query_map(params![since], |r| {
            Ok(EventRow {
                id: r.get(0)?,
                scan_id: r.get(1)?,
                ts: r.get(2)?,
                kind: r.get(3)?,
                path: r.get(4)?,
                old_path: r.get(5)?,
                hash: r
                    .get::<_, Option<String>>(6)?
                    .map(|h| crate::hash::retrofit_tag(&h)),
                detail: r.get(7)?,
                source: r.get(8)?,
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            let e = r?;
            if let Some(p) = path_prefix {
                let p = p.trim_end_matches('/');
                let hit = e.path == p
                    || e.path.starts_with(&format!("{p}/"))
                    || e.old_path.as_deref().is_some_and(|o| {
                        o == p || o.starts_with(&format!("{p}/"))
                    });
                if !hit {
                    continue;
                }
            }
            out.push(e);
        }
        Ok(out)
    }

    /// Delete tombstoned entries whose tombstone predates `cutoff` (epoch secs).
    /// A row's tombstone time is the latest 'delete' event at its path
    /// (moves rename the row, so only deletes produce tombstones); fallback is
    /// the finish time of the entry's last_seen scan.
    pub fn gc_tombstones(&self, cutoff: f64) -> Result<u64> {
        let tx = self.conn.unchecked_transaction()?;
        let mut st = tx
            .prepare("SELECT path, last_seen FROM entries WHERE present=0")?;
        let rows: Vec<(String, i64)> = st
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<std::result::Result<_, _>>()?;
        drop(st);
        let mut removed = 0u64;
        for (path, last_seen) in rows {
            let tomb_ts: Option<f64> = tx
                .query_row(
                    "SELECT MAX(ts) FROM events WHERE kind='delete' AND path=?1",
                    params![path],
                    |r| r.get(0),
                )
                .optional()?
                .flatten()
                .or_else(|| {
                    tx.query_row(
                        "SELECT COALESCE(finished_at, started_at) FROM scans WHERE id=?1",
                        params![last_seen],
                        |r| r.get(0),
                    )
                    .optional()
                    .ok()
                    .flatten()
                });
            if tomb_ts.is_some_and(|t| t < cutoff) {
                tx.execute("DELETE FROM entries WHERE path=?1 AND present=0", params![path])?;
                removed += 1;
            }
        }
        tx.commit()?;
        Ok(removed)
    }
}

fn row_to_entry(r: &rusqlite::Row) -> rusqlite::Result<(Entry, bool)> {
    let xattrs_json: Option<String> = r.get(12)?;
    let chunks_json: Option<String> = r.get(13)?;
    let present: i64 = r.get(14)?;
    Ok((
        Entry {
            path: r.get(0)?,
            etype: EntryType::parse(&r.get::<_, String>(1)?).unwrap_or(EntryType::File),
            // Untagged hashes predate the algo tags — raw b3 (spec 016).
            hash: r
                .get::<_, Option<String>>(2)?
                .map(|h| crate::hash::retrofit_tag(&h)),
            size: r.get::<_, Option<i64>>(3)?.map(|v| v as u64),
            mode: r.get::<_, i64>(4)? as u32,
            uid: r.get::<_, i64>(5)? as u32,
            gid: r.get::<_, i64>(6)? as u32,
            mtime: r.get(7)?,
            inode: r.get::<_, Option<i64>>(8)?.map(|v| v as u64),
            dev: r.get::<_, Option<i64>>(9)?.map(|v| v as u64),
            nlink: r.get::<_, Option<i64>>(10)?.map(|v| v as u64),
            link_target: r.get(11)?,
            xattrs: xattrs_json
                .and_then(|s| serde_json::from_str(&s).ok()),
            chunks: chunks_json
                .and_then(|s| serde_json::from_str(&s).ok()),
        },
        present != 0,
    ))
}

/// INSERT or REPLACE-style upsert by path: updates all content fields,
/// `present`, and `last_seen`; `first_seen` is set on insert and left alone
/// on update.
fn update_entry_row(
    tx: &rusqlite::Transaction,
    path: &str,
    e: &Entry,
    scan_id: i64,
    present: bool,
) -> Result<()> {
    let xattrs = e.xattrs.as_ref().map(serde_json::to_string).transpose()?;
    let chunks = e.chunks.as_ref().map(serde_json::to_string).transpose()?;
    tx.execute(
        "INSERT INTO entries
         (path,type,hash,size,mode,uid,gid,mtime,inode,dev,nlink,link_target,xattrs,chunks,first_seen,last_seen,present)
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?15,?16)
         ON CONFLICT(path) DO UPDATE SET
           type=excluded.type, hash=excluded.hash, size=excluded.size,
           mode=excluded.mode, uid=excluded.uid, gid=excluded.gid,
           mtime=excluded.mtime, inode=excluded.inode, dev=excluded.dev,
           nlink=excluded.nlink, link_target=excluded.link_target,
           xattrs=excluded.xattrs, chunks=excluded.chunks,
           last_seen=excluded.last_seen, present=excluded.present",
        params![
            path,
            e.etype.as_str(),
            e.hash,
            e.size.map(|v| v as i64),
            e.mode as i64,
            e.uid as i64,
            e.gid as i64,
            e.mtime,
            e.inode.map(|v| v as i64),
            e.dev.map(|v| v as i64),
            e.nlink.map(|v| v as i64),
            e.link_target,
            xattrs,
            chunks,
            scan_id,
            present as i64,
        ],
    )?;
    Ok(())
}

// ---------- `log` and `gc` command bodies ----------

/// `spoor log [--since <ts>] [--path <prefix>] [--json]`
pub fn cmd_log(
    root: &Path,
    since: Option<&str>,
    path_prefix: Option<&str>,
    json: bool,
) -> Result<i32> {
    let ledger = Ledger::open(root)?;
    let since_ts = match since {
        Some(s) => Some(parse_since(s)?),
        None => None,
    };
    let events = ledger.query_events(since_ts, path_prefix)?;
    if json {
        let arr: Vec<serde_json::Value> = events
            .iter()
            .map(|e| {
                serde_json::json!({
                    "id": e.id,
                    "scan_id": e.scan_id,
                    "ts": e.ts,
                    "kind": e.kind,
                    "path": e.path,
                    "old_path": e.old_path,
                    "hash": e.hash,
                    "detail": e.detail,
                    "source": e.source,
                })
            })
            .collect();
        println!("{}", serde_json::to_string(&arr)?);
    } else {
        for e in &events {
            let when = chrono::DateTime::from_timestamp(e.ts as i64, 0)
                .map(|d| d.format("%Y-%m-%d %H:%M:%S").to_string())
                .unwrap_or_else(|| format!("{}", e.ts));
            let mut line = format!("{when}  {:<7} {}", e.kind, e.path);
            if let Some(old) = &e.old_path {
                line.push_str(&format!(" (from {old})"));
            }
            if let Some(sid) = e.scan_id {
                line.push_str(&format!("  [scan {sid}]"));
            }
            if e.source != "scan" {
                line.push_str(&format!("  [{}]", e.source));
            }
            println!("{line}");
        }
        println!("{} event(s)", events.len());
    }
    Ok(0)
}

fn parse_since(s: &str) -> Result<f64> {
    if let Ok(v) = s.parse::<f64>() {
        return Ok(v);
    }
    if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(s) {
        return Ok(dt.timestamp() as f64 + dt.timestamp_subsec_nanos() as f64 * 1e-9);
    }
    Err(Error::usage(format!(
        "--since: expected epoch seconds or RFC3339 timestamp, got {s:?}"
    )))
}

/// `spoor gc [--tombstones-older-than <dur>] [--checkpoints-older-than <dur>]`
///
/// Each flag is an independent opt-in (spec 010); neither ⇒ nothing to do.
pub fn cmd_gc(
    root: &Path,
    tombstones_older_than: Option<&str>,
    checkpoints_older_than: Option<&str>,
    json: bool,
) -> Result<i32> {
    if tombstones_older_than.is_none() && checkpoints_older_than.is_none() {
        // Retention is indefinite; gc is always opt-in.
        println!(
            "nothing to do (retention is indefinite; pass --tombstones-older-than \
             and/or --checkpoints-older-than <dur>)"
        );
        return Ok(0);
    }
    let mut tomb_removed: Option<u64> = None;
    let mut ckpt_removed: Option<u64> = None;
    if let Some(dur) = tombstones_older_than {
        let cutoff = now_f64() - parse_duration(dur)?;
        let removed = Ledger::open(root)?.gc_tombstones(cutoff)?;
        tomb_removed = Some(removed);
        if !json {
            println!(
                "removed {removed} tombstoned entr{} older than {dur}",
                if removed == 1 { "y" } else { "ies" }
            );
        }
    }
    if let Some(dur) = checkpoints_older_than {
        let cutoff = now_f64() - parse_duration(dur)?;
        let removed = crate::checkpoint::gc(root, cutoff)?;
        ckpt_removed = Some(removed);
        if !json {
            println!("removed {removed} checkpoint(s) older than {dur}");
        }
    }
    if json {
        println!(
            "{}",
            serde_json::to_string(&serde_json::json!({
                "tombstones_removed": tomb_removed,
                "checkpoints_removed": ckpt_removed,
            }))?
        );
    }
    Ok(0)
}

/// Parse durations like `30d`, `12h`, `90m`, `45s`, `2w`, compounds like `1d12h`.
fn parse_duration(s: &str) -> Result<f64> {
    let mut total = 0f64;
    let mut num = String::new();
    let mut any = false;
    for c in s.trim().chars() {
        if c.is_ascii_digit() || c == '.' {
            num.push(c);
            continue;
        }
        let mult = match c {
            's' => 1.0,
            'm' => 60.0,
            'h' => 3600.0,
            'd' => 86400.0,
            'w' => 604800.0,
            _ => {
                return Err(Error::usage(format!(
                    "bad duration {s:?} (units: s,m,h,d,w — e.g. 30d, 12h, 1d12h)"
                )))
            }
        };
        let v: f64 = num.parse().map_err(|_| {
            Error::usage(format!("bad duration {s:?} (units: s,m,h,d,w — e.g. 30d)"))
        })?;
        total += v * mult;
        num.clear();
        any = true;
    }
    if !any || !num.is_empty() {
        return Err(Error::usage(format!(
            "bad duration {s:?} (units: s,m,h,d,w — e.g. 30d, 12h, 1d12h)"
        )));
    }
    Ok(total)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn duration_parse() {
        assert_eq!(parse_duration("30d").unwrap(), 30.0 * 86400.0);
        assert_eq!(parse_duration("12h").unwrap(), 43200.0);
        assert_eq!(parse_duration("1d12h").unwrap(), 86400.0 + 43200.0);
        assert_eq!(parse_duration("90m").unwrap(), 5400.0);
        assert!(parse_duration("10x").is_err());
        assert!(parse_duration("d").is_err());
        assert!(parse_duration("10").is_err());
    }

    #[test]
    fn b64() {
        assert_eq!(crate::scan::b64_encode(b"hello"), "aGVsbG8=");
        assert_eq!(crate::scan::b64_encode(b"he"), "aGU=");
        assert_eq!(crate::scan::b64_encode(b"h"), "aA==");
        assert_eq!(crate::scan::b64_encode(b""), "");
    }
}
