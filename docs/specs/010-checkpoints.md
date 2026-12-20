# 010 — Scan Checkpoints (Point-in-Time History)

Status: approved direction, v0.1 — closes the design gap identified in field trial: no lightweight local history. `stamp` is a heavy portable content archive; checkpoints are the opposite extreme — lightweight, local, automatic, content-free.

## Core idea

Every scan already fully hashes the tree — the complete point-in-time state exists in memory at scan time and is currently discarded. **Every scan automatically writes a compressed hash-only manifest** into `.cairn/checkpoints/`. Marginal cost is near zero; the payoff is arbitrary point-in-time comparison entirely offline:

```
cairn compare checkpoint:2026-12-13 checkpoint:2026-12-20
```

Owner decisions locked:

1. **Automatic** — every scan writes a checkpoint. No manual command needed (the failure mode being fixed is precisely "forgot to checkpoint"). No opt-out flag in v1.
2. **Retention: infinite by default** (consistent with tombstone policy). `cairn gc --checkpoints-older-than <dur>` is the explicit opt-in cleanup.
3. **Content-free** — checkpoints enable diff/compare only. RESTORE from a checkpoint is impossible by construction; content recovery remains `stamp`'s job. Reconcile toward a checkpoint is legal but RESTOREs will be `blocked: no-content-source` unless the content still exists in-tree or in quarantine.

## Storage format

```
.cairn/checkpoints/<scan-id>_<utc-timestamp>.manifest.json.zst
```

- Payload: exactly the existing manifest format (spec 003), serialized per the same determinism rules, compressed with zstd (level 3). A 1,268-file tree compresses to tens of KB.
- **It is a bare manifest** — the compare engine's manifest adapter (P2) ingests it with zero new parsing code. Chunks ARE included (they're already computed during scan; cost is a few percent and preserves move+edit detection).
- `tool.checkpoint` extension key: `{ "scan_id": N, "trigger": "scan|init|..." }` — unknown-key tolerance makes this forward compatible.

Filename uses scan id + UTC timestamp (`00042_20261220T030000Z`) so lexical sort = chronological order and ids are unambiguous.

## Source addressing — `checkpoint:` scheme

New source form accepted everywhere a source is valid (compare/plan/verify — verify is meaningless, errors cleanly):

| Form | Resolution |
|------|-----------|
| `checkpoint:<n>` | scan id exactly |
| `checkpoint:latest` | newest checkpoint in this root's `.cairn` |
| `checkpoint:latest~<k>` | k-th before latest (`latest~1` = previous) |
| `checkpoint:<iso-date-or-prefix>` e.g. `2026-12-13`, `2026-12-13T08` | the checkpoint **nearest to** that time (ties: earlier one). Unambiguous because checkpoint timestamps are sparse |

Resolution is against the `.cairn` of the context root (`--root` or cwd walk-up). A checkpoint never contains content — if the desired side of `plan` is a checkpoint, blocked-restore behavior per spec 005 applies unchanged.

## Scan integration

- Checkpoints written **after** the ledger transaction commits, so a crashed scan never leaves a checkpoint without its scan row.
- Write failure (disk full) is a **warning, not scan failure** — checkpoints are valuable but the ledger is authoritative.
- `cairn scan --rebuild` does not delete checkpoints (they're history, not derived state).
- Status command unchanged (read-only, writes nothing).

## New CLI surface

```
cairn checkpoints [--json]            # list: scan id, ts, entry count, size on disk
cairn gc --checkpoints-older-than <dur>
```

(`gc` gains the checkpoint flag alongside the existing tombstone flag; each is independent opt-in.)

## Implementation notes for the worker

- Reuse `manifest.rs` serialization wholesale; the writer is a thin layer: scan → TreeState → manifest bytes → zstd → atomic rename into place (write tmp + rename, never partial files).
- The `checkpoint:` source adapter decompresses into memory (no disk cache needed — files are small) and feeds the existing manifest adapter.
- No changes to ledger schema. No changes to compare engine. No changes to reconcile beyond what already exists for manifest sources.

## Tests

- Scan twice → two checkpoints exist, listed in order; diffing them matches what the events log recorded.
- `checkpoint:latest`, `latest~1`, scan-id, and ISO-prefix addressing each resolve correctly; ambiguous prefix errors cleanly.
- Compare checkpoint-vs-checkpoint on a fixture with a moved+edited file → `MOVED_MODIFIED` detected (proves chunks were stored).
- Checkpoint write failure injected (read-only dir) → scan still succeeds with warning.
- Plan with `--to checkpoint:latest~1` → RESTOREs blocked exactly as bare-manifest sources behave today.
- gc removes only checkpoints older than the duration; infinite default verified (no flag = nothing removed).

## Out of scope

- Content storage / deduplicated content-addressed store (a future phase if ever; would make checkpoints restorable — significant new architecture, not now)
- Checkpoint compression tuning, encryption
- Cross-machine checkpoint sync (that's what `stamp` is for)
