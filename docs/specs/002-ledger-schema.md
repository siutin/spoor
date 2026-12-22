# 002 — Ledger Schema (SQLite)

Location: `<root>/.cairn/ledger.sqlite`. WAL mode, `user_version` for migrations. All times UTC epoch seconds (mtime additionally keeps nanoseconds). Paths are relative to root, `/`-separated, UTF-8; root itself is the empty string `''`.

## `meta`

```sql
CREATE TABLE meta (
  key   TEXT PRIMARY KEY,
  value TEXT NOT NULL
);
-- keys: schema_version, root_created_at, hash_algo ('blake3'), cairn_version
```

## `entries` — current state (one row per path)

```sql
CREATE TABLE entries (
  id           INTEGER PRIMARY KEY,
  path         TEXT NOT NULL UNIQUE,        -- relative, '/'-separated; dirs end without '/'
  type         TEXT NOT NULL CHECK (type IN ('file','dir','symlink','hardlink')),
  hash         TEXT,                        -- blake3 hex of content; NULL for dir/symlink
  size         INTEGER,                     -- bytes; NULL for dir
  mode         INTEGER NOT NULL,            -- unix permission bits
  uid          INTEGER NOT NULL,
  gid          INTEGER NOT NULL,
  mtime        REAL NOT NULL,               -- epoch seconds w/ nanosecond fraction
  inode        INTEGER,                     -- hint only, never authoritative
  dev          INTEGER,                     -- device id; with inode disambiguates hardlinks
  nlink        INTEGER,                     -- hardlink count at scan time
  link_target  TEXT,                        -- symlink target verbatim (may be relative/absolute/dangling)
  xattrs       TEXT,                        -- JSON object {name: base64-value}; NULL if none
  chunks       TEXT,                        -- JSON array of chunk hashes (files only, see below); NULL for small files
  first_seen   INTEGER NOT NULL REFERENCES scans(id),
  last_seen    INTEGER NOT NULL REFERENCES scans(id),
  present      INTEGER NOT NULL DEFAULT 1   -- 0 = recorded as deleted (tombstone for move detection)
);
CREATE INDEX idx_entries_hash   ON entries(hash)   WHERE present = 1;
CREATE INDEX idx_entries_inode  ON entries(dev, inode) WHERE present = 1;
CREATE INDEX idx_entries_parent ON entries(path);
```

Notes:

- **Hardlinks**: each path gets its own row with `type='hardlink'` when another row shares `(dev,inode)`; content hashed once per inode per scan. The row still carries the hash so compare logic is uniform.
- **Tombstones** (`present=0`) are kept for exactly one purpose: attributing moves across scans. Retention is **indefinite by default** (owner decision — ledger space is cheap, history is valuable); `cairn gc --tombstones-older-than <dur>` is available as an explicit opt-in cleanup.
- **`chunks`**: tiered FastCDC chunk hashes for all files (tier table in spec 003/004). JSON array of `{ "hash": "<blake3 of chunk>", "len": <bytes> }` in order. Basis of move+edit similarity (spec 004).

## `scans`

```sql
CREATE TABLE scans (
  id          INTEGER PRIMARY KEY,
  started_at  REAL NOT NULL,
  finished_at REAL,
  trigger     TEXT NOT NULL,    -- 'scan' | 'init' | 'watch-reconcile' | 'verify'
  files       INTEGER,
  dirs        INTEGER,
  bytes       INTEGER,
  status      TEXT NOT NULL     -- 'running' | 'ok' | 'interrupted'
);
```

## `events` — attributed changes, newest last

```sql
CREATE TABLE events (
  id         INTEGER PRIMARY KEY,
  scan_id    INTEGER REFERENCES scans(id),   -- NULL when attributed by watcher
  ts         REAL NOT NULL,
  kind       TEXT NOT NULL CHECK (kind IN
    ('create','delete','move','modify','meta','link')),
  path       TEXT NOT NULL,                  -- subject path (post-move path for 'move')
  old_path   TEXT,                           -- pre-move path for 'move'
  hash       TEXT,                           -- content hash at event time where applicable
  detail     TEXT,                           -- JSON: e.g. {"size_before":..,"size_after":..} or watcher cookie pairing
  source     TEXT NOT NULL                   -- 'scan' | 'watch'
);
CREATE INDEX idx_events_path ON events(path);
CREATE INDEX idx_events_ts   ON events(ts);
```

Attribution rule: `source='scan'` events are inferred by hash reconciliation (spec 004 move logic); `source='watch'` events come from paired inotify `IN_MOVED_FROM/TO` cookies and are exact. When both exist for the same paths, watcher attribution wins and scan inference is suppressed.

Scan inference uses the *same* pairing implementation as compare (shared `pairing` module: content-key grouping, mutual-best disambiguation on inode-continuity then path distance, tie → no move). Two evidence asymmetries remain, both legitimate:

- **(dev,inode) continuity** is scan-only: both sides of a scan reconcile are live tree states with real inodes, so a file rewritten in place or moved with a fresh copy can still be attributed where path distance would tie. Manifests/archives strip dev/inode (spec 003), so compare between archived states cannot see this evidence — a group that scan attributes as moved may report `AMBIGUOUS` in compare. This is the expected direction of disagreement.
- **Watch attribution** is scan-only by definition.

In the other direction the rules are identical: duplicate-content groups resolve to the same `MOVED`/`AMBIGUOUS` classification in both engines.

## Journal (not in SQLite)

Apply/rollback history lives as append-only JSONL files in `.cairn/journal/<uuid>.jsonl` — deliberately outside SQLite so a plan can be replayed/inspected with plain text tools and copied away with the tree. Format in spec 005.

## Quarantine

`.cairn/quarantine/<journal-uuid>/<original-relative-path>` — content preserving the original directory structure, plus `quarantine.json` index (original path, reason, journal id, ts). Never auto-cleaned; explicit `cairn quarantine prune` only.

## Migration policy

`PRAGMA user_version` increments; migrations are additive SQL scripts embedded in the binary, applied transactionally on first open. Ledger is never silently recreated — a corrupt ledger is a hard error (exit 3) with a pointer to rebuild-from-scan recovery (`cairn scan --rebuild`, which loses event history but not current state).
