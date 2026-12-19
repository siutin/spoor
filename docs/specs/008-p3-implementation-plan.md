# 008 — Phase 3 Implementation Plan

Scope: P3 only — the reconciler: `plan`, `apply`, `rollback`, quarantine mechanics. This is the phase where cairn starts **mutating user files** — the safety bar is correspondingly higher than P1/P2. No watcher (P4).

Spec 005 is authoritative for semantics; this plan is the build order. Read it first.

## New modules

```
src/
  plan.rs        # compare-report → ordered op list; plan file serde; revalidation logic
  apply.rs       # interactive/non-interactive executor, write-ahead journal, resume
  rollback.rs    # inverse replay, unmodified-since-apply verification
  quarantine.rs  # quarantine layout, quarantine.json index
  journal.rs     # JSONL write-ahead log: intent/done fsync discipline
```

Reuse: `compare.rs` (plan generation is compare + translation), `source.rs` adapters (desired-state sources), `hash.rs` for precondition revalidation.

## Milestones

### M1 — Plan generation (read-only)
`cairn plan target/ --to <source> -o plan.json`: bucket→op translation per spec 005 table, fixed execution order (QUARANTINE → MKDIR → MOVE → COPY → RESTORE → RELINK/SET_META → PRUNE_EMPTY_DIR), content-source resolution (in-tree duplicate → archive → blocked), conflict-policy annotation. Human summary output.

**Tests**: golden plans for fixture scenarios — each bucket type, dedup-reuse detection (COPY preferred over RESTORE when in-tree duplicate exists), blocked restores from manifest-only sources, empty-dir pruning. Determinism: same inputs → identical plan except created_at.

### M2 — Journal + apply core
`journal.rs` write-ahead discipline (intent-fsync-mutate-done), `apply --yes` non-interactive execution of all nine op types, per-op precondition revalidation against the live tree, skip-with-warning on drift, resume after interruption. Quarantine writes with index.

**Tests**: apply a plan on a mutated fixture tree → tree converges to desired manifest (verify with compare, zero diff except accounted conflicts); kill simulation (journal truncated after intent, before done) → resume completes correctly; drifted tree (extra edit after planning) → affected op skipped not executed; quarantine contents land in `.cairn/quarantine/<uuid>/` with correct structure; no file is ever overwritten — adversarial fixture must show zero content loss.

### M3 — Conflict policies + interactive mode
All four policies from the spec matrix; `keep-both` naming `path.conflict-<hash8>`; interactive y/n/a/q prompt; `--skip-blocked`.

**Tests**: one per policy; conflict file naming; interactive input simulation via assert_cmd piped stdin.

### M4 — Rollback
Inverse replay in reverse order, unmodified-since-apply verification, `--force` quarantine-instead-of-overwrite, rollback writes its own journal.

**Tests**: the acceptance property — apply then rollback → bit-for-bit identical tree (full rehash compare, zero buckets); diverged file → rollback refuses without `--force`, quarantines with it.

### M5 — Property test (the acceptance gate)
Random tree generator + random mutation generator (seeded, deterministic): T0 → mutate → plan/apply toward T1 snapshot → resulting tree matches T1 manifest exactly except accounted `.conflict-*` files; plus rollback round-trip. Minimum 200 seeds in the test suite.

## Acceptance gate for P3 (spec 005, restated)

1. Property test above green.
2. Rollback bit-for-bit test green.
3. Adversarial fixture (zero-byte files, uniform-content files, dangling symlinks, unreadable dirs, unicode/whitespace paths): no crash, no silent deletion, every survivor accounted.
4. `cargo clippy --all-targets -- -D warnings` clean.

## Hard rules for the implementer

- **No content is ever overwritten or deleted.** Not in any policy, not in any error path, not in test cleanup outside tempdirs. If you find a code path where it seems necessary, stop and report.
- Journal fsync ordering is not optional — intent before mutation, always.
- No new dependencies without noting them as deviations in your report.
- Out of scope: watch daemon, performance tuning, any change to compare engine behavior beyond bug fixes (report those separately).
