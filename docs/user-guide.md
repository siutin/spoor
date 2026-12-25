# spoor User Guide

spoor is a Linux CLI that tracks a directory tree by **content hash, not path**. Files survive reorganizations, renames, and archive round-trips as themselves: `spoor` can tell you that `photos/2023/IMG_001.jpg` and `archive/img001.jpg` are the *same file*, even if the rename happened offline, on another machine, or inside a zip someone emailed you.

Three things it does:

1. **Ledger** — remembers where everything has been (`.spoor/` inside your tree)
2. **Compare** — diffs any two trees, snapshots, or archives into moved/modified/gone/introduced
3. **Reconcile** — converges a messy directory toward an organized snapshot, safely: dry-run first, quarantine instead of delete, full rollback

## Install

```sh
cd spoor
cargo install --path .
spoor completion bash | sudo tee /etc/bash_completion.d/spoor  # optional
```

Requires Linux. No runtime dependencies — single static binary.

## Quickstart

```sh
cd ~/my-messy-photos
spoor init                  # creates .spoor/, first scan (hashes everything)
mv 2023 archive/            # reorganize, offline or live, doesn't matter
spoor scan                  # ledger records: MOVED, not delete+create
spoor timeline              # see what happened, window by window
```

## Core concepts

**Hash is identity. Path is a time-varying attribute.** Every scan fully rehashes every file (BLAKE3). There is no mtime shortcut — a scan you can trust, at the cost of reading all content. On modern NVMe, BLAKE3 hashes multiple GB/s and scanning is parallel; for most trees this is seconds, not minutes.

**Zips hash by contents, not bytes.** A zip's identity is its members' decompressed content, not its byte stream — the ledger records it as a `cz1:` digest — so a zip re-packed with a different tool, order, or compression level still compares as the same file. Zips over 512 MiB (`canonical_max_size`), empty zips, encrypted or unsupported members, corrupt archives, and bomb-guard trips hash as raw bytes (`b3:`) instead. **Upgrade note:** the first scan after upgrading reports every zip as one `MODIFY` (`b3:` → `cz1:`); it's a one-time re-tagging, not content churn. Archives stamped before the upgrade keep verifying — pre-tag hashes read back as `b3:`.

**Moves are detected even offline.** Renamed while spoor wasn't running? The next scan matches hashes and records a move, not a delete+create. Moved *and* edited? Content-defined chunking (FastCDC) finds partial overlap and reports it as moved-modified with a similarity score.

**Directories are tracked too.** When ≥80% of a directory's files move coherently, spoor reports `MOVED dir a → b (47 files)` instead of 47 separate lines.

**Nothing is ever silently deleted.** The worst fate of any file is quarantine — moved aside into `.spoor/quarantine/` with its original path preserved. There is no flag, no policy, no error path that destroys your content.

## The `.spoor` state dir

`spoor init` creates `.spoor/` in your tree root: `ledger.sqlite` (the ledger), `config.toml`, `checkpoints/`, `journal/`, `quarantine/`, and the watcher's `watch.pid`/`watch.log`/`watch-hints.jsonl`. It's never scanned as part of the tree, and it's plain files — deleting it just loses history.


`.spoor/config.toml` keys: `hash_algo` (only `blake3`), `similarity_threshold` (move+edit cutoff, default 0.5), `ignore` (gitignore-style globs), `canonical_max_size` (compressed-size cap for canonical zip hashing), `[reconcile] conflict_policy`, `[watcher] excludes`.

**`.git` is always ignored,** just like `.spoor`: any entry named `.git` — directory, file, or symlink, at any depth — is pruned from scans, status, and watcher events, and no `ignore` glob can re-include it. Tracking version-control internals is a non-goal: objects churn constantly and drown real changes in noise. Two consequences worth knowing: a foreign archive that *does* contain `.git` entries compares against your tree as `GONE`/`INTRODUCED` (that is what your tree means), and if a ledger written by an older version still holds `.git` paths, they tombstone out as deletes on the next scan — once, then never again.

## Sources

Most commands that take a "source" accept all of these:

| Form | Meaning |
|------|---------|
| `dir/` | live tree; uses its `.spoor` ledger if present, else a fresh read-only scan |
| `snapshot.tar.zst` / `.tar` / `.tar.gz` / `.zip` | stamped or foreign archive |
| `manifest.json` / `*.manifest.json` | bare manifest — compare-only, no content |
| `ledger:<path>` | explicitly the ledger of `<path>` |
| `checkpoint:<ref>` | a scan checkpoint — compare-only (see below) |

Archives with an embedded `manifest.json` (anything `spoor stamp` wrote) read their entries straight from the manifest. Foreign archives are ingested once into `~/.cache/spoor/ingest/` and hashed — no cooperation needed from the sender, and repeat runs are cached.

**Multi-volume archives.** A Drive-style split export `photos-1-001.zip` plus contiguous `…-002.zip`, `…-003.zip` siblings is resolved as **one logical zip** whose member set is the union of the parts; a numbering gap is a hard error rather than a silent omission. Pass `--no-multipart` to treat the `-001` file literally.

## Workflows

### 1. Audit a snapshot someone sent you

```sh
spoor stamp mine.spoor.tar.zst          # your organized reference
# ... receive their-archive.zip ...
spoor compare mine.spoor.tar.zst their-archive.zip
```

Reports seven buckets: `UNCHANGED`, `MOVED`, `MOVED_MODIFIED` (with similarity score), `MODIFIED`, `GONE`, `INTRODUCED`, `AMBIGUOUS` (duplicate content spoor won't guess about). Formats: `--format table|json|markdown`; exit code 1 when different, so it works in scripts.

`--content-only` restricts the diff to content: entries that differ only in metadata (mode/mtime/uid/gid/xattrs) report `UNCHANGED` and are counted separately as `meta_differences` in the summary. Hash, type, and link-target changes still report.

### 2. Review history: `log` and `timeline`

```sh
spoor log                      # raw event stream, newest last
spoor log --path photos --since 2024-05-01
spoor timeline                 # one window per scan
spoor timeline --since latest~3 --net
```

`log` is the raw append-only event record. `timeline` is the review view: one section per scan (`scan 12 · 2024-05-02T14:03:11Z · +4 created, 1 moved`), each event line prefixed by the **file's own mtime** (`MM-DD HH:MM` local) — for a pure move that's when the content was last written, not when it moved. Coherent directory moves collapse to `MOVE dirA → dirB (dir, N entries)`.

Flags: `--path <prefix>` filters events (and the summary counts); `--since`/`--until` take a scan id or an ISO prefix (nearest scan, earlier wins on ties); `--net` folds redundant per-path sequences (create+delete cancels, A→B→C shows as A→C); `--include-meta` adds mtime-only events; `--no-collapse` lists every member of a dir move; `--all` lifts the 50-line window cap; `--show-empty` prints idle scans.

**Move corroboration.** A scan-attributed `move` whose hash *also* changed is corroborated against checkpoint chunk data when displayed — hash evidence alone can't always tell a move+edit from an inode reuse:

- corroborated → stays `MOVE a → b (sim 0.78)`
- chunk overlap below threshold, or the source provably absent before the window → rendered honestly as a `DELETE` + `CREATE` pair noted `move attribution uncorroborated` / `move impossible: source absent before window`
- checkpoint evidence missing → the move stands, flagged `(uncorroborated)`

`--no-corroborate` shows the raw recorded events. Watch-recorded moves are direct observation and never re-litigated. JSON output carries the same verdicts under a `corroboration` key.

**Scan messages.** A scan can carry the owner's annotation — written at scan time (`spoor scan -m "…"`) or retroactively (`spoor note 12 -m "…"`). `spoor note 12` prints it; `-m ""` clears. Timeline headers append ` — <message>` (first line, ellipsized); `spoor branch` lane lines wear the tip scan's message; merge scans get `merge of '<lane>' (scans A–B)` unless `-m` overrides it. Messages are subjective narrative, not observational data — they're editable and ignored by reconcile/compare.

### 3. Checkpoints and `checkpoint:` addressing

Every scan writes a compressed manifest to `.spoor/checkpoints/<scan-id>_<timestamp>.manifest.json.zst` — a complete picture of the tree at that scan.

```sh
spoor checkpoints              # scan id, timestamp, entry count, size
spoor compare checkpoint:latest tree/
spoor compare checkpoint:4 checkpoint:latest   # drift since scan 4
```

`checkpoint:` refs: `checkpoint:<n>` (scan id exactly), `checkpoint:latest`, `checkpoint:latest~<k>` (k-th before newest), or an ISO prefix like `checkpoint:2024-05-02` (nearest checkpoint to that instant, earlier on ties). Checkpoints carry no file content — they work as compare/plan sources, but `RESTORE` ops that would need content are blocked. `spoor gc --checkpoints-older-than 30d` prunes them (always opt-in).

### 4. Converge a messy tree toward an organized state

```sh
spoor plan messy-tree/ --to organized.spoor.tar.zst -o plan.json
# review the plan: MOVE / COPY / RESTORE / QUARANTINE / PRUNE_EMPTY_DIR ...
spoor apply plan.json          # interactive: confirm each op (y/n/a/q)
spoor apply plan.json --yes    # or non-interactive
spoor rollback latest          # full undo, if you regret it
```

Safety properties:

- Plans are **revalidated at apply time** — if the tree drifted since you planned, affected ops are skipped, never blindly executed
- Every mutation is journaled write-ahead (`.spoor/journal/`) before it happens; crash mid-apply is resumable
- Conflicts (you edited a file that the snapshot also has) default to `keep-both`: your version survives as `name.conflict-<hash>`
- Rollback verifies files are unmodified since apply; a file you edited after the apply is quarantined rather than overwritten, even with `--force`

Conflict policies: `keep-both` (default), `quarantine`, `ours`, `theirs` — set per-plan with `--conflict-policy` or permanently in `.spoor/config.toml`.

### 5. Continuous tracking with the watcher

```sh
spoor watch --daemon     # background inotify recorder
spoor watch --status
spoor watch --stop
```

The watcher records exact move pairs as they happen into `.spoor/watch-hints.jsonl`, so `spoor log`/`timeline` attribution is precise — a watched move needs no corroboration. It's purely advisory: scanning never depends on it, and moves that happen while it's off are still detected by hash reconciliation at the next scan. Pidfile `.spoor/watch.pid`, log `.spoor/watch.log`.

### 6. Verify integrity

```sh
spoor verify backup.spoor.tar.zst    # rehash contents against embedded manifest
```

Per-entry `OK/HASH_MISMATCH/MISSING/EXTRA`; exit 1 on any failure. Works on the live tree too (`spoor verify <dir>`), and on stamps written by older versions.

### 7. Narrative lanes with `branch`

```sh
spoor branch start reorg       # new lane; base = current scan
spoor scan                     # scans land on the lane you're on
spoor branch switch main       # hop between lanes freely
spoor branch merge reorg       # fold the lane's story back into main
spoor branch abandon reorg     # hide a lane without merging (asks, or --yes)
spoor branch purge reorg --yes # delete its scan rows for real (abandoned only)
spoor branch                   # list lanes
```

Lanes are labels on scan history, not content forks — every `spoor scan` lands on whichever lane is current and the scan sequence stays global. `main` is the coarse storyline; `spoor branch merge` is an ordinary scan on main whose window diffs main-tip → tree-now, so it shows the lane's net effect once instead of replaying each event. Only `main` absorbs merges (no branch-of-branch merging); merging a lane with no scans refuses — use `abandon` instead.

`spoor timeline` defaults to the `main` view: lane windows stay out, merged lanes appear as one `merge of 'name' (scans N–M)` window. `--branch <name>` shows a lane's own windows, `--expand-merges` nests them under the merge window, `--include-abandoned` unhides abandoned lanes. A merge where nothing changed since main tip is an empty window — recorded, but hidden unless `--show-empty`.

`abandon` only hides a lane; `purge` is the one destructive op — it deletes the lane's scan and event rows outright. It refuses anything but abandoned lanes and requires `--yes`; a purged scan's checkpoint file is orphaned data, so recover via the remaining ledger/checkpoints, not the deleted window.

Never touched `spoor branch`? Nothing changes: every scan sits on `main`, output is exactly what it was before.

## Command reference

| Command | What it does |
|---------|-------------|
| `init [path]` | Create `.spoor/`, initial scan. `--force` re-inits preserving journal/quarantine |
| `scan` | Full rehash + ledger update. `--exit-code` for scripting, `--rebuild` to rebuild corrupt ledger (loses event history), `-m` records a message on the scan |
| `note <scan> [-m]` | Read or set a scan's message — the annotation layer; `-m ""` clears. `<scan>` resolves like `--since`/`--until` |
| `status` | Read-only diff of live tree vs ledger |
| `log` | Event history. `--since`, `--path` filters |
| `timeline` | Windowed history per scan: `--path`, `--since`/`--until`, `--net`, `--include-meta`, `--no-collapse`, `--all`, `--show-empty`, `--no-corroborate`, `--branch`, `--expand-merges`, `--include-abandoned` |
| `checkpoints` | List scan checkpoints (`--json` for machines) |
| `stamp <out>` | Export snapshot. `--manifest-only` for compare-only exchange, `--format tar.zst\|zip`, `--label`, `--no-chunks` |
| `manifest` | Emit manifest.json to stdout or `-o file` |
| `verify <source>` | Integrity check against manifest |
| `compare <a> <b>` | Diff any two sources. `--format`, `--similarity-threshold`, `--content-only`, `--no-multipart` |
| `plan <dir> --to <src>` | Generate reconciliation plan (read-only; default `./spoor-plan-<ts>.json`). `--conflict-policy`, `--no-multipart` |
| `apply <plan>` | Execute plan, journaled. Interactive unless `--yes`; `--skip-blocked` skips content-less RESTOREs |
| `rollback <id\|latest>` | Inverse-replay an apply journal. `--force` quarantines divergent files |
| `branch` | Narrative lanes: `start`, `switch`, `merge` (`-m` overrides the auto merge message), `abandon`, `purge` (bare = list) |
| `watch` | inotify move recorder. `--daemon/--stop/--status` |
| `gc` | Tombstone + checkpoint cleanup (retention is infinite by default; always opt-in) |
| `completion <shell>` | Shell completions |

Global flags: `--json`, `--quiet`, `--jobs <n>`, `--root <path>`.

## What spoor is not

- **Not a backup tool** — snapshots are checkpoints for diff/reconcile, no retention rotation
- **Not a sync tool** — no network protocol; snapshots are dead files you transport however you like
- **Not filesystem-specific** — works on any Linux filesystem; no ZFS/btrfs dependency

## FAQ

**Duplicate files everywhere — will moves get confused?**
Sometimes, and spoor will tell you instead of guessing: unresolvable groups are reported `AMBIGUOUS` with all candidates listed, and reconcile treats them conservatively (copy, never move).

**How much space does `.spoor` take?**
Roughly: per file, a row of metadata plus chunk hashes (~2% for small files, much less for large), plus a compressed-manifest checkpoint per scan. Event history grows with churn; tombstones are kept forever by default (`spoor gc` if you disagree).

**Scan is slow on my 2M-file tree.**
Full hashing is a deliberate design choice (correctness over speed). Hashing is parallel (`--jobs`); the cost is disk-bound. If this is a real workload problem, that's feedback for a future incremental mode — file an issue.

**Does it follow symlinks?**
No — symlinks are recorded as symlinks (target verbatim, dangling allowed), never traversed.

## Further reading

`docs/specs/` — the design specifications the implementation was built from, including exact diff algorithms, the SQLite schema, and the conflict policy matrix.
