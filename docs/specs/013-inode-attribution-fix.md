# Spec 013: inode-continuity move attribution must require content corroboration

## Bug

Scan's inode-continuity pairing pass attributes a move whenever a disappeared
path and a new path share an inode — even when the content is completely
different (`hash_changed: true`, zero chunk overlap). Observed in production
(example-vault scan 4): a 116651-byte html paired to a 7968-byte md with unrelated
content, purely because rsync's delete-then-create recycled the inode
(ext4 reallocates recently freed inodes). Inode reuse is common whenever the
tree is rewritten by external tools (rsync, sync clients, editors writing
via rename), so this is not a corner case.

## Required behavior

Inode evidence may corroborate, never convict alone. The inode-continuity
pairing pass may pair a disappeared path with a new path only when:

1. **hash unchanged** — pure rename. Legitimate use: disambiguating which of
   several identical-content copies moved when exact-hash pairing is ambiguous.
2. **hash changed but content similarity ≥ the same threshold compare uses for
   moved_modified** — move+edit, corroborated by chunk overlap. The similarity
   score must be computed and recorded in the event detail.

When hash changed and similarity is below threshold (including zero overlap or
files too small/single-chunk to score), the inode match must be **ignored**:
the paths fall through to delete + create, which is the honest attribution.

Event detail for inode-attributed moves gains `"similarity": <float>` when
hash_changed is true; existing detail keys unchanged otherwise.

## Out of scope / invariants

- No schema changes. Watch-daemon attribution unchanged (live-observed renames
  are direct evidence, not inference — but note in code comments the
  distinction).
- Compare engine behavior unchanged (it has no inode evidence at all).
- Exact-hash pairing unchanged.

## Tests

1. Unit-test the pairing decision directly with synthetic inputs:
   inode match + hash changed + zero overlap ⇒ no pairing (delete+create).
2. inode match + hash changed + high overlap ⇒ move with similarity in detail.
3. inode match + hash unchanged with duplicate hash candidates ⇒ pairing
   resolves to the inode-consistent copy (existing legitimate use, guard
   against regression).
4. Integration: tree scan where a file is deleted and an unrelated-content
   file created in its place ⇒ reported as delete+create, no move event.
5. All existing tests pass unchanged except any that encode the buggy
   behavior — such tests must be called out in the report, not silently
   edited.
