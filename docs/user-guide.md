# cairn User Guide

cairn is a Linux CLI that tracks a directory tree by **content hash, not path**. Files survive reorganizations, renames, and archive round-trips as themselves: `cairn` can tell you that `photos/2023/IMG_001.jpg` and `archive/taiwan/img001.jpg` are the *same file*, even if the rename happened offline, on another machine, or inside a zip someone emailed you.

Three things it does:

1. **Ledger** — remembers where everything has been (`.cairn/` inside your tree)
2. **Compare** — diffs any two trees, snapshots, or archives into moved/modified/gone/introduced
3. **Reconcile** — converges a messy directory toward an organized snapshot, safely: dry-run first, quarantine instead of delete, full rollback

## Install

```sh
cd cairn
cargo install --path .
cairn completion bash | sudo tee /etc/bash_completion.d/cairn  # optional
```

Requires Linux. No runtime dependencies — single static binary.

## Quickstart

```sh
cd ~/my-messy-photos
cairn init                  # creates .cairn/, first scan (hashes everything)
mv 2023/taiwan archive/     # reorganize, offline or live, doesn't matter
cairn scan                  # ledger records: MOVED, not delete+create
cairn log                   # see what happened, with move attribution
```

## Core concepts

**Hash is identity. Path is a time-varying attribute.** Every scan fully rehashes every file (BLAKE3). There is no mtime shortcut — a scan you can trust, at the cost of reading all content. On modern NVMe, BLAKE3 hashes multiple GB/s and scanning is parallel; for most trees this is seconds, not minutes.

**Zips hash by contents, not bytes.** A zip's identity is its members' decompressed content, not its byte stream (`cz1:` digests) — so a zip re-packed with a different tool, order, or compression level still compares as the same file. Zips over 512 MiB (`canonical_max_size`), empty zips, encrypted or unsupported members, corrupt archives, and bomb-guard trips hash as raw bytes (`b3:`) instead. **Upgrade note:** the first scan after upgrading reports every zip as one `MODIFY` (`b3:` → `cz1:`); it's a one-time re-tagging, not content churn. Archives stamped before the upgrade keep verifying — pre-tag hashes read back as `b3:`.

**Moves are detected even offline.** Renamed while cairn wasn't running? The next scan matches hashes and records a move, not a delete+create. Moved *and* edited? Content-defined chunking (FastCDC) finds partial overlap and reports it as moved-modified with a similarity score.

**Directories are tracked too.** When ≥80% of a directory's files move coherently, cairn reports `MOVED dir a → b (47 files)` instead of 47 separate lines.

**Nothing is ever silently deleted.** The worst fate of any file is quarantine — moved aside into `.cairn/quarantine/` with its original path preserved. There is no flag, no policy, no error path that destroys your content.

## Workflows

### 1. Audit a snapshot someone sent you

```sh
cairn stamp mine.cairn.tar.zst          # your organized reference
# ... receive their-archive.zip ...
cairn compare mine.cairn.tar.zst their-archive.zip
```

Reports seven buckets: `UNCHANGED`, `MOVED`, `MOVED_MODIFIED` (with similarity score), `MODIFIED`, `GONE`, `INTRODUCED`, `AMBIGUOUS` (duplicate content cairn won't guess about). Formats: `--format table|json|markdown`; exit code 1 when different, so it works in scripts.

Any source can be a live directory, a snapshot archive (`.tar.zst`/`.tar`/`.tar.gz`/`.zip`), a bare `manifest.json`, or `ledger:<path>`. Foreign archives without manifests are hashed on ingestion — no cooperation needed from the sender.

### 2. Converge a messy tree toward an organized state

```sh
cairn plan messy-tree/ --to organized.cairn.tar.zst -o plan.json
# review the plan: MOVE / COPY / RESTORE / QUARANTINE / PRUNE_EMPTY_DIR ...
cairn apply plan.json          # interactive: confirm each op (y/n/a/q)
cairn apply plan.json --yes    # or non-interactive
cairn rollback latest          # full undo, if you regret it
```

Safety properties:

- Plans are **revalidated at apply time** — if the tree drifted since you planned, affected ops are skipped, never blindly executed
- Every mutation is journaled write-ahead (`.cairn/journal/`) before it happens; crash mid-apply is resumable
- Conflicts (you edited a file that the snapshot also has) default to `keep-both`: your version survives as `name.conflict-<hash>`
- Rollback verifies files are unmodified since apply; a file you edited after the apply is quarantined rather than overwritten, even with `--force`

Conflict policies: `keep-both` (default), `quarantine`, `ours`, `theirs` — set per-plan with `--conflict-policy` or permanently in `.cairn/config.toml`.

### 3. Continuous tracking with the watcher

```sh
cairn watch --daemon     # background inotify recorder
cairn watch --status
cairn watch --stop
```

The watcher records exact move pairs as they happen, so `cairn log` attribution is precise. It's purely advisory — scanning never depends on it, and moves that happen while it's off are still detected by hash reconciliation at the next scan.

### 4. Verify integrity

```sh
cairn verify backup.cairn.tar.zst    # rehash contents against embedded manifest
```

Per-entry `OK/HASH_MISMATCH/MISSING/EXTRA`; exit 1 on any failure.

## Command reference

| Command | What it does |
|---------|-------------|
| `init [path]` | Create `.cairn/`, initial scan. `--force` re-inits preserving journal/quarantine |
| `scan` | Full rehash + ledger update. `--exit-code` for scripting, `--rebuild` to rebuild corrupt ledger (loses event history) |
| `status` | Read-only diff of live tree vs ledger |
| `log` | Event history. `--since`, `--path` filters |
| `stamp <out>` | Export snapshot. `--manifest-only` for compare-only exchange, `--format`, `--label` |
| `manifest` | Emit manifest.json to stdout or `-o file` |
| `verify <source>` | Integrity check against manifest |
| `compare <a> <b>` | Diff any two sources. `--format`, `--similarity-threshold` |
| `plan <dir> --to <src>` | Generate reconciliation plan (read-only) |
| `apply <plan>` | Execute plan, journaled. Interactive unless `--yes` |
| `rollback <id\|latest>` | Inverse-replay an apply journal |
| `watch` | inotify move recorder. `--daemon/--stop/--status` |
| `gc` | Tombstone cleanup (retention is infinite by default; always opt-in) |
| `completion <shell>` | Shell completions |

Global flags: `--json`, `--quiet`, `--jobs <n>`, `--root <path>`.

## What cairn is not

- **Not a backup tool** — snapshots are checkpoints for diff/reconcile, no retention rotation
- **Not a sync tool** — no network protocol; snapshots are dead files you transport however you like
- **Not filesystem-specific** — works on any Linux filesystem; no ZFS/btrfs dependency

## FAQ

**Duplicate files everywhere — will moves get confused?**
Sometimes, and cairn will tell you instead of guessing: unresolvable groups are reported `AMBIGUOUS` with all candidates listed, and reconcile treats them conservatively (copy, never move).

**How much space does `.cairn` take?**
Roughly: per file, a row of metadata plus chunk hashes (~2% for small files, much less for large). Event history grows with churn; tombstones are kept forever by default (`cairn gc` if you disagree).

**Scan is slow on my 2M-file tree.**
Full hashing is a deliberate design choice (correctness over speed). Hashing is parallel (`--jobs`); the cost is disk-bound. If this is a real workload problem, that's feedback for a future incremental mode — file an issue.

**Does it follow symlinks?**
No — symlinks are recorded as symlinks (target verbatim, dangling allowed), never traversed.

## Further reading

`docs/specs/` — the nine-part specification the implementation was built from, including exact diff algorithms, the SQLite schema, and the conflict policy matrix.
