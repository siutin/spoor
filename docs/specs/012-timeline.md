# Spec 012: `cairn timeline` — chronological windowed history view

## Purpose

Answer "how did the tree evolve, step by step" — the time-ordered complement to
`compare` (which answers "net difference between two points"). Output is a
git-log-style sequence of scan windows, each with a one-line summary and its
attributed events.

## Core design decision: events-sourced, not checkpoint-diffed

Data source is the ledger `events` table, **not** recomputed diffs between
checkpoint manifests.

Rationale: scan-time attribution is strictly better evidence than any post-hoc
reconstruction — scan pairing uses inode continuity and (under watch) observed
filesystem events, neither of which survives in a checkpoint manifest.
Recomputing would be a second, strictly worse inference of facts we already
recorded. Checkpoints remain the tool for comparing *arbitrary* state pairs;
timeline is for the *recorded* history.

Consequences:
- Works on any ledger, with or without spec-010 checkpoints enabled.
- Window boundaries are scans, not checkpoints. Checkpoint `k` = state after
  scan `k`; window `k` = events of scan `k` = transformation state(k−1) → state(k).
- Rollback/apply effects appear as their own events in the scan that observes
  them; timeline never revises recorded history.

## Command

```
cairn timeline [--path <prefix>] [--since <scan|iso>] [--until <scan|iso>]
               [--net] [--include-meta] [--no-collapse] [--all] [--show-empty]
```

Windowless scans (clean scans, zero events) are skipped by default;
`--show-empty` prints them as a single `· no changes` line.

### Human output format

```
scan 1 · baseline · 2026-12-22T11:35:52Z · 694 entries

scan 2 · 2026-12-22T11:35:55Z · +852 created, 12 moved, 33 modified, 43 deleted
  MOVE   02_knowledge-sandbox/2027/... → 2027/...
  ...

scan 3 · 2026-12-22T11:36:11Z · +145 created, 67 moved, 76 modified, 4 deleted
  MOVE   02_knowledge-sandbox/2027 → 2027  (dir, 55 entries)
  ...
```

- One blank-separated section per window, oldest first.
- Scan 1 (init baseline) is always condensed to a single line — its events are
  all-creates and carry no evolution information.
- Summary counts per window: created/moved/modified/deleted (+meta only with
  `--include-meta`).
- Events within a window are ordered as recorded (events.id order).
- Move events sharing the same (old parent dir → new parent dir) pair are
  collapsed into one `MOVE dirA → dirB  (N entries)` line when the group has
  ≥ 3 members — the same aggregation rule compare output uses. `--no-collapse`
  lists every event individually. Factor the aggregation so compare and
  timeline share one implementation.
- Per window, at most 50 event lines print, then `  … and N more`.
  `--all` expands fully. JSON output is always complete regardless.

### Options

- `--path <prefix>`: only events whose path (or old_path, for moves) is under
  the prefix. Summary counts reflect the filtered set.
- `--since` / `--until`: bound the window range. Accepts a scan id or an ISO
  date/datetime prefix matched against scan timestamps (nearest, earlier-wins
  on ties — same rule as checkpoint resolution).
- `--net`: within each window, collapse redundant per-path sequences before
  display: create→delete of the same path cancels out; a chain of moves
  A→B→C shows as A→C; modify-after-create folds into the create. Default off —
  raw record is the truth; `--net` is explicitly an interpretation.
- `--include-meta`: include `meta` kind events (mtime-only noise) in listing
  and counts. Default excludes them — same philosophy as `--content-only`.
- `--json`: global flag reuse. Schema: array of windows, each
  `{scan_id, ts, counts{...}, events[{kind, path, old_path, hash, source}]}`.

## Implementation notes

- New `src/timeline.rs`; `cli.rs`/`main.rs` wiring mirroring `cmd_log`.
- Events query: `SELECT ... FROM events JOIN scans USING scan ordering` — reuse
  the existing log query path in `ledger.rs` if suitable, else add a sibling.
- Dir-move aggregation: extract from compare/report into a shared helper used
  by both; behavior of existing compare output must not change.
- No schema changes. No changes to scan/compare/reconcile behavior.
- If any of these cannot be met, stop and report rather than improvising.

## Acceptance criteria / tests

1. Fixture: build a tree, scan; apply known mutations (pure move of a 5-file
   dir, one edit, one create, one delete, one mtime touch); scan; repeat with a
   second mutation set; scan.
   - `timeline` shows 3 windows in order with correct counts.
   - The 5-file dir move collapses to one line with `(5 entries)`.
   - mtime-only touch absent by default, present with `--include-meta`.
2. `--path` filtering narrows both listing and counts.
3. `--net`: create+delete within one window cancel; A→B→C move chain shows A→C.
4. Clean scan produces no window by default, one `no changes` line with
   `--show-empty`.
5. JSON output parses and matches human-mode counts; complete even beyond the
   50-line human cap.
6. Ledger with zero checkpoints works identically.
7. Existing compare output golden tests unchanged after aggregation refactor.
```
