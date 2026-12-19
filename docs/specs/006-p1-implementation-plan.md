# 006 — Phase 1 Implementation Plan

Scope: P1 only — scanner, hashing, SQLite ledger, `init`/`scan`/`status`/`log`/`gc`, `stamp`/`verify`/`manifest`. Compare/reconcile are P2/P3 and must not leak into P1 code beyond interface seams. Watch (P4) untouched.

## Crate structure

Single binary crate (no workspace split yet — premature):

```
src/
  main.rs        # clap wiring only, no logic
  cli.rs         # clap command/flag definitions
  scan.rs        # walker + metadata collection + hashing pipeline
  hash.rs        # blake3 file hash + tiered FastCDC chunker
  ledger.rs      # SQLite open/migrate; entries/scans/events CRUD
  reconcile_scan.rs # scan-vs-ledger diff → event attribution (exact-match only in P1; similarity lands in P2)
  manifest.rs    # manifest model, serialize/deserialize, determinism rules
  stamp.rs       # tar.zst/zip writing, foreign ingest is P2 — NOT in P1
  verify.rs
  config.rs      # .cairn/config.toml
  ignore.rs      # gitignore-style filtering (.cairn always ignored)
  error.rs       # thiserror error types, exit-code mapping
```

Seam discipline: scan output is a `TreeState` struct (the same shape compare will consume in P2) — scan, manifest-ingest, and ledger-read all produce `TreeState`. This is the one abstraction worth building in P1 because three planned consumers already exist.

## Dependencies (pinned, all established crates)

| Crate | Use |
|-------|-----|
| `clap` (derive) | CLI |
| `blake3` | content hashing |
| `fastcdc` (v3, "fastcdc-rs") | content-defined chunking |
| `rusqlite` (bundled) | ledger |
| `tar`, `zstd`, `zip` | snapshot bundles |
| `serde`, `serde_json` | manifest/plan formats |
| `walkdir` or `ignore` | tree walking with gitignore semantics |
| `xattr` | extended attributes |
| `jiff` or `chrono` | timestamps |
| `thiserror`, `anyhow` | errors (thiserror in libs, anyhow at CLI boundary) |
| `rayon` | parallel hashing |
| `tempfile`, `assert_cmd`, `predicates` (dev) | integration tests |

## Milestones

### M1 — Scanner + ledger core
`init`, `scan`, `status` working on real trees: walk → metadata (mode/uid/gid/mtime/inode/dev/nlink/xattrs/link_target) → blake3 + tiered CDC → SQLite write. Events attributed for create/delete/modify/exact-move (hash+inode pairing only — no similarity yet).

**Tests**: fixture tree builder (tempdir): scan twice with no change → zero events; rename file → one `move` event not create+delete; edit file → `modify`; chmod → `meta`; symlink/dangling symlink/hardlink/xattr round-trip; unicode+whitespace paths; unreadable dir → warning not crash.

### M2 — Manifest + stamp
`manifest` (emit to stdout/file), `stamp` tar.zst + zip with embedded manifest, determinism: same tree → byte-identical manifest; archive members sorted, normalized metadata.

**Tests**: golden manifest files in `tests/fixtures/golden/`; double-stamp diff empty; `--manifest-only` mode; entries sorted bytewise.

### M3 — Verify
`verify` against stamped archives and live trees; per-entry OK/HASH_MISMATCH/MISSING/EXTRA; exit codes per spec.

**Tests**: flip one byte in extracted tree → exit 1 with correct entry flagged; delete file → MISSING; add file → EXTRA.

### M4 — `log` + `gc` + polish
Event query filters; gc command; shell completions; `--json` everywhere; exit-code conformance pass against spec 001 table.

## Acceptance gate for P1 (from spec 000)

Round-trip: scan → stamp → verify passes on a fixture tree exercising symlinks, hardlinks, xattrs, dangling links, empty dirs, unicode names. All M1–M4 tests green. `cargo clippy -- -D warnings` clean. No unsafe code.

## Explicitly out of P1 (resist scope creep)

- Similarity/move+edit detection, `AMBIGUOUS` logic → P2 compare engine
- Foreign archive ingestion → P2
- `plan`/`apply`/`rollback` → P3 (no stub commands — absent, not placeholder)
- `watch` → P4
- Performance tuning beyond rayon parallelism — measure first with a 100k-file fixture, tune only if scan is pathologically slow
