# 005 — Reconciler: Plan, Apply, Rollback

## Concept

`cairn plan target/ --to desired.cairn.tar.zst` produces a **plan**: an ordered, inspectable list of operations that converges a drifted/messy target tree toward the desired state. `cairn apply` executes it under a write-ahead journal. The reconciler never deletes user content: the worst fate of any file is quarantine.

## Plan generation

Internally: compare(target-as-baseline, desired-as-target), then translate buckets into ops:

| Compare finding | Op(s) emitted |
|-----------------|---------------|
| `UNCHANGED` | none |
| `MOVED` (file/dir) | `MOVE` |
| `MODIFIED` at desired path, target has wrong content | `CONFLICT` evaluation (below) → typically `QUARANTINE` local + `RESTORE` desired |
| `GONE` in desired (= extra junk in target) | `QUARANTINE` |
| `INTRODUCED` in desired (= missing from target) | `RESTORE` |
| `MOVED_MODIFIED` | `CONFLICT` — both versions preserved per policy |
| `AMBIGUOUS` | treated as copy: `RESTORE` from duplicate content if available, never `MOVE` |
| empty dirs in target not in desired | `PRUNE_EMPTY_DIR` (only if actually empty at apply time) |
| dirs needed in desired | `MKDIR` |
| mode/xattr/link differences | `SET_META` / `RELINK` |

## Operation set

| Op | Payload | Inverse (for rollback) |
|----|---------|------------------------|
| `MOVE` | from, to | MOVE(to, from) |
| `COPY` | from, to (dedup reuse: content already in tree by hash) | remove `to` (if unmodified) |
| `RESTORE` | hash, to, source (archive member path or in-tree duplicate) | remove `to` (if unmodified) |
| `QUARANTINE` | path, quarantine_dest | MOVE(quarantine_dest, path) |
| `CONFLICT` | path, resolution policy detail | depends on resolution, recorded at apply time |
| `MKDIR` | path, mode | rmdir (only if empty) |
| `PRUNE_EMPTY_DIR` | path | MKDIR(path) |
| `SET_META` | path, mode/xattrs before+after | SET_META with swapped values |
| `RELINK` | path, link_target before+after | RELINK swapped |

## Execution order (fixed)

1. `QUARANTINE` — get unmapped/conflicting content out of the way first (nothing is overwritten later)
2. `MKDIR` — create needed directory skeleton
3. `MOVE` — relocate what already exists (cheapest, content-preserving)
4. `PRUNE_EMPTY_DIR` *(blocking subset)* — prunes whose paths are needed by later non-dir ops must happen here: moves must first vacate their members, and the path must be free before a file/link op can claim it
5. `COPY` — dedup reuse from in-tree duplicates; sources resolved **through the move map** (incl. dir prefixes), since earlier MOVEs may have relocated the duplicate
6. `RESTORE` — pull remaining content from the snapshot archive; `link:` restores sort last within this group (their targets must exist first)
7. `PRUNE_EMPTY_DIR` *(remaining)* — re-checked empty at execution time
8. `SET_META` for directories — final group, after all prunes: file operations inside a dir bump its mtime, so dir metadata stamped earlier would be silently undone. File `SET_META`/`RELINK` happen in group 5–6 position.

Moves before restores minimizes archive reads; quarantine first guarantees no overwrite ever happens.

Additional locked refinements from P3 implementation:

- `CONFLICT` is a **marker op** in the plan — it carries the resolution decision but expands into concrete quarantine/restore/copy ops at generation time, keeping the executor simple and the journal concrete.
- Rollback mirrors the same grouping in reverse: dir metadata inverses replay after everything else.

## Content sources for RESTORE/COPY, in priority order

1. **In-tree duplicate** — another path in the target already carries the needed hash (dedup win: zero archive I/O)
2. **Snapshot archive** — random access into `.tar.zst` via seekable zstd frames; zip is natively random-access
3. **Unavailable** (manifest-only desired source) — plan entry `RESTORE` marked `blocked: no-content-source`; apply refuses unless `--skip-blocked`, in which case the file is listed as unresolvable in the summary

## Conflict policy matrix

A conflict = the path where the plan wants desired content already holds *different* content (a local edit, or both-moved-and-edited). Policy set per-plan (`--conflict-policy`); the default is **configurable** in `.cairn/config.toml` (`reconcile.conflict_policy`, factory default `keep-both`):

| Policy | Behavior | Use when |
|--------|----------|----------|
| `keep-both` (default) | Desired content restored to `path`; local version moved to `path.conflict-<hash8>` alongside | Always safe default — nothing leaves the tree |
| `quarantine` | Local version quarantined, desired restored clean | Tidier tree, local edits preserved in `.cairn/quarantine/` |
| `ours` | Local content wins; desired not restored; logged in summary | Target tree is authoritative, you only want moves/pruning |
| `theirs` | Desired wins; local version **quarantined** (never destroyed) | Desired snapshot is authoritative |

Note `theirs` still quarantines — there is no policy that destroys content. This is a hard invariant.

## Plan file (`plan.json`)

```json
{
  "format": "cairn-plan", "version": 1,
  "created_at": "...", "target_root": "...", "desired_source": "...",
  "conflict_policy": "keep-both",
  "ops": [ { "seq": 1, "op": "MOVE", "from": "...", "to": "..." } ],
  "summary": { "move": 12, "restore": 3, "quarantine": 2, "conflict": 1,
               "prune_empty_dir": 4, "blocked": 0 }
}
```

Plans are **revalidated at apply time**: before executing each op its preconditions are re-checked against the live tree (hash of the file to move still matches, quarantine source still present, prune target still empty). A tree that drifted since planning causes affected ops to be skipped with a warning, never blindly executed.

## Journal (write-ahead, `.cairn/journal/<uuid>.jsonl`)

One JSON object per line:

```
{"seq":0,"op":"BEGIN","plan_hash":"...","ts":...}
{"seq":1,"op":"MOVE","from":"a","to":"b","state":"intent","ts":...}
{"seq":1,"op":"MOVE","state":"done","hash_after":"...","ts":...}
{"seq":2,"op":"END","state":"ok","ts":...}
```

- `intent` line is written and **fsynced before** the mutation; `done` after. Crash between the two leaves a recoverable, unambiguous state.
- `state` ∈ `intent|done|skipped|failed`.
- Journal records everything rollback needs: inverse op inputs and post-op hashes.

## Apply semantics

- Default interactive: each op printed, `y/n/a(ll)/q`. `--yes` for non-interactive.
- On op failure: remaining ops of the same path-prefix subtree skipped, others continue; exit 1; summary states what completed. Re-running `apply` on the same journal resumes (completed `done` ops are not re-executed).
- Whole operation is best-effort atomic per-file but **not** transactional across the tree — the journal, not atomicity, is the safety mechanism.

## Rollback

`cairn rollback <journal-id|latest>`: inverse ops in reverse seq order.

- Before each inverse op: verify the file to be moved back/removed is **unmodified since apply** (hash matches `hash_after`). If modified: default refuse entire rollback with explanation; `--force` quarantines the divergent file instead of overwriting it — user content still never destroyed.
- Rollback itself writes a journal (rollback-of-X) so it is inspectable; rollback of a rollback is not supported (copy the tree first if experimenting).

## Acceptance criteria (Phase 3)

1. Property test: generate random tree T0, apply random mutations (moves, edits, deletes, duplicates), reconcile toward snapshot of desired T1 → resulting tree matches T1 manifest exactly except `.conflict-*` files, which are all accounted for in the report.
2. Rollback test: apply then immediately rollback → tree bit-for-bit identical to pre-apply state (verified by full rehash compare, zero diff buckets).
3. Adversarial: zero-byte files, files with identical content everywhere, dangling symlinks, permission-less dirs, paths with unicode/whitespace — no crash, no silent deletion, every unrecognized survivor in quarantine or place.
