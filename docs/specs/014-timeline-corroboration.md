# Spec 014: timeline corroborates hash-changed move attributions at display time

## Problem

Pre-spec-013 scans could record inode-only move attributions with zero content
overlap (inode reuse false positives). Ledger history is append-only and must
not be rewritten, but displaying a known-uncorroborated move as fact misleads.
Checkpoints store per-file chunk hashes, so similarity can be recomputed at
display time.

## Required behavior

When `cairn timeline` renders a `move` event whose detail has
`hash_changed: true` (paired with a `modify` event `via: move`), corroborate
it against checkpoint data:

1. Load the source path's chunk list from the checkpoint of the scan **before**
   the move's scan, and the target path's chunk list from the checkpoint of
   the move's scan. (Checkpoint scan_id k = state after scan k; the move in
   scan k transforms state k−1 → k.)
2. Recompute chunk-overlap similarity with the same metric/threshold as
   compare's moved_modified (reuse pairing::corroborated_similarity or its
   shared helper).
3. **Below threshold** (incl. zero overlap): do not display as MOVE. Display
   the event as DELETE (old path) + CREATE (new path) with a trailing note
   `(move attribution uncorroborated)` on both lines, and count them as
   deleted/created in the window summary — not as moved.
4. **At/above threshold**: display as MOVE with the score appended, e.g.
   `MOVE a → b  (sim 0.78)`.
5. If either checkpoint is missing (gc'd, pre-010 ledger, or feature off):
   display the raw move unchanged with `(uncorroborated)` appended — never
   silently treat missing evidence as exoneration or guilt.
6. Moves with hash unchanged (pure renames) need no corroboration — display
   as-is, no score.
7. Watch-witnessed moves (event detail carries watch evidence) are direct
   observation, not inference: display as-is, no corroboration pass.

## Flags / output

- `--no-corroborate`: disable the pass, show raw events (escape hatch).
- JSON: move events gain `corroboration: {"similarity": float, "verdict":
  "corroborated"|"uncorroborated"|"unavailable"}` when the pass ran; the
  uncorroborated case emits the delete+create pair in the events array with
  the same note field, so machine consumers see the corrected view too.
- `cairn log` unchanged: log is the raw record by design.

## Invariants

- No schema changes. No writes to ledger or checkpoints — pure display layer.
- Events table content never modified.
- compare engine behavior unchanged.

## Tests

1. Synthetic ledger+checkpoints: inject a move event with hash_changed and
   two files sharing zero chunks ⇒ timeline shows DELETE+CREATE with note,
   counts moved=0 deleted+1 created+1.
2. Same but files sharing chunks above threshold ⇒ MOVE with (sim ...) shown.
3. Checkpoint missing for the window ⇒ raw MOVE with (uncorroborated).
4. Hash-unchanged move ⇒ displayed without score, no checkpoint reads needed.
5. --no-corroborate shows raw events in all cases.
6. JSON schema fields present; verdict values correct.
7. Existing timeline/compare tests unchanged.

## Amendment 014a: impossible-move verdict

The corroboration verdict matrix is refined. When the before-checkpoint
(scan k−1) **exists but does not contain the move's source path at all**, the
move was impossible within that window — the source was already gone before it
began (observed in production: the source was legitimately deleted in scan 3,
then scan 4's pre-fix binary paired a new file against its lingering tombstone
via inode reuse). This is positive evidence of impossibility, not missing
evidence. Render DELETE+CREATE with the note `(move impossible: source absent
before window)` and count as deleted/created — same rendering consequence as
the below-threshold case, distinct note text.

Precedence: impossible-move check runs **before** similarity scoring; the
missing-checkpoint `(uncorroborated)` branch applies only when the
before-checkpoint itself is absent. When the before-checkpoint exists and
contains the source, similarity scoring proceeds as originally spec'd.

Tests: fixture mirroring the production case — source created in scan k−2,
deleted in scan k−1, move event injected in scan k ⇒ DELETE+CREATE with the
impossibility note; checkpoint-missing case still yields `(uncorroborated)`.
