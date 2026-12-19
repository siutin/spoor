# 000 — Overview, Invariants, Scope

Status: draft v0.1 (awaiting owner review)

## Problem

Managing a large directory hierarchy across continuous reorganizations — and exchanging snapshots with collaborators — breaks down with standard tools. Sync/backup utilities either track raw fs events (losing moves across offline edits or archive round-trips), preserve state only locally (unable to ingest third-party `.zip`/`.tar`/disk images), or compute path-based diffs without correlating renames.

`cairn` is a single-binary Linux CLI that treats **content identity (hash) as the anchor**, versioned archive snapshots as portable checkpoints, and declarative reconciliation as the convergence step.

## Core invariant

> **Hash is identity. Path is a time-varying attribute.**

Everything — the ledger, diff buckets, move attribution, the reconciler — is derived from this invariant. Directories are the deliberate exception: they have no content, so they are first-class entries with *path-only* identity, and their moves are inferred by descendant aggregation (see 004).

## Locked design decisions

| # | Decision | Choice |
|---|----------|--------|
| 1 | Move+edit detection | Yes — similarity detection via content-defined chunking (FastCDC), see 004 |
| 2 | Duplicate-content disambiguation | Deterministic priority: inode hint → path distance → mtime → lexicographic; unresolved → `AMBIGUOUS`, never guessed |
| 3 | Directories | First-class ledger entries (path-only identity); dir moves inferred by descendant aggregation |
| 4 | Hashing | Paranoid mode: every scan fully rehashes all file content. No mtime trust shortcut |
| 5 | Ledger location | Inside the watched root at `.cairn/` |
| 6 | Symlinks, hardlinks, xattrs | Tracked, first-class in schema and manifest |
| 7 | Implementation language | Rust (single static binary; `blake3` SIMD, `rusqlite`, `notify`, `zstd`) |

## Capabilities

1. **Ledger** — canonical SQLite record of every file/dir/symlink under a root: path, BLAKE3 hash, size, mode, ownership, mtime, inode/dev hints, xattrs, link target. Updated by full scans; optionally refined by a watcher daemon (Phase 4).
2. **Snapshots** — export any point-in-time state as `.tar.zst` (or `.zip`) with embedded `manifest.json`. Third-party/untagged archives are ingested by synthesizing a manifest on read.
3. **Compare** — given any baseline and target (live tree, snapshot, or bare manifest), emit a structured report: `UNCHANGED`, `MOVED`, `MOVED_MODIFIED`, `MODIFIED`, `GONE`, `INTRODUCED`, `AMBIGUOUS`.
4. **Reconcile** — converge a drifted tree toward a desired manifest: plan first (always dry-run unless `--yes`), quarantine instead of delete, preserve conflicts side-by-side, journal every mutation for rollback.

## Non-goals / guardrails

- **No silent deletion** of unrecognized files, ever. Worst case is quarantine.
- No filesystem-specific lock-in (no ZFS/btrfs-only workflows); portable across Linux filesystems.
- No cloud metadata, no network protocol — snapshots are dead files you can email.
- Not a backup tool: snapshots are checkpoints for diff/reconcile, not rotating archives with retention policies.

## Phasing

| Phase | Deliverable | Acceptance |
|-------|-------------|------------|
| P1 | Scanner, BLAKE3+FastCDC hashing, SQLite ledger, `init`/`scan`/`status`/`log`, `stamp`/`verify`/`manifest` | Round-trip: scan → stamp → verify passes on fixture tree incl. symlinks/hardlinks/xattrs |
| P2 | Compare engine + archive ingestion + report formats (table/JSON/Markdown) | Golden-file tests: fixture pairs covering every bucket incl. move+edit and duplicate-content cases |
| P3 | Reconciler: plan generator, conflict policies, journaled apply, rollback, quarantine | Property test: random tree mutations → reconcile → tree converges to desired manifest; rollback restores original tree bit-for-bit |
| P4 | Watcher daemon (inotify) feeding exact move pairs into ledger between scans | Move attribution exact even with watcher downtime (fell back to hash reconciliation) |

## Repository layout (planned)

```
cairn/
  Cargo.toml
  src/            # Rust crate
  docs/specs/     # this specification set
  tests/fixtures/ # golden trees + archives for compare/reconcile tests
```
