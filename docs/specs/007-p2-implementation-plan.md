# 007 — Phase 2 Implementation Plan

Scope: P2 only — compare engine, archive/foreign ingestion, report formats. No reconciler (P3), no watcher (P4). P1 code is merged on master (`eb9ba7a`); build on it.

## What already exists to reuse

- `TreeState` scan output — the compare engine consumes this shape; the manifest-ingest adapter must produce the same shape
- `hash.rs` tiered FastCDC chunker, `ledger.rs` schema, `manifest.rs` serde model
- Fixture tree builder in tests

## New/changed modules

```
src/
  source.rs      # source auto-detection + adapters: live tree, archive (embedded manifest),
                 # foreign archive (synthetic manifest), bare manifest — all → TreeState
  ingest.rs      # foreign archive extraction into ~/.cache/cairn/ingest/<archive-hash>/,
                 # synthetic manifest marking per spec 003
  compare.rs     # the six-stage pipeline of spec 004 — pure functions, no I/O below adapters
  report.rs      # table / json / markdown renderers of CompareReport
  cli.rs         # wire `compare` subcommand; extend verify/status source handling
```

## Milestones

### M1 — Source adapters + ingestion
`source.rs` + `ingest.rs`: all four source forms parse into `TreeState`. Synthetic manifests marked per spec 003. Cache reuse across invocations (keyed by archive content hash).

**Tests**: each source form round-trips into identical TreeState for the same fixture; foreign zip without manifest ingests with `synthetic: true`; cache hit on second ingest (assert by mtime/marker, not timing).

### M2 — Compare engine core (stages 1–3, 5)
Exact pipeline: UNCHANGED / MODIFIED / MOVED / GONE / INTRODUCED with deterministic disambiguation (inode → path distance → mtime → lexicographic) and `AMBIGUOUS` detection per spec 004. `meta_only` flag. This stage is pure data-in/data-out — no similarity yet.

**Tests** (golden fixture pairs in `tests/fixtures/compare/`): one fixture pair per bucket; duplicate-content tie → AMBIGUOUS; same-dir rename beats cross-tree move in pairing; determinism — same inputs → byte-identical JSON report across runs.

### M3 — Similarity + directory aggregation (stages 4, 6)
Tiered-CDC chunk-overlap similarity with weighted scoring, greedy best-first assignment, threshold flag; size-ratio filter widened per spec (ratio in [1/1.5,1.5] OR abs delta ≤ 64 KiB). Dir aggregation at ≥80% coherence with relative-structure preservation.

**Tests**: move+edit at similarity above/below threshold; insertion-at-start edit still matches (CDC insertion resistance — the whole point, must have a dedicated test); tier-boundary crossing documented behavior; dir move collapse — 47-file coherent move renders as one dir record, straggler stays individual; empty-dir-only diffs.

### M4 — Reports + CLI wiring
`compare` subcommand with `--format table|json|markdown`, `--similarity-threshold`, exit codes per spec 001. JSON schema exactly per spec 004. Markdown format suitable for pasting into issues.

**Tests**: golden-file output for all three formats; exit code 0/1 correctness; schema snapshot test.

## Acceptance gate for P2 (from spec 000)

Golden-file tests covering every bucket including move+edit and duplicate-content cases, all green; `cargo clippy --all-targets -- -D warnings` clean; compare of a real-ish fixture tree (≥1000 files) against itself is instant-ish and reports all-unchanged.

## Out of scope

- `plan`/`apply`/`rollback` — P3. Compare must remain side-effect-free: it never writes outside the ingest cache.
- Performance work beyond the size-ratio filter; note the O(g×i) bound but don't optimize without measurements.
