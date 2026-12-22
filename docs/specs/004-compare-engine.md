# 004 — Compare Engine

## Inputs

Two **tree states** (baseline, target), each normalized through a source adapter (spec 001) into the same in-memory shape: a set of entries `(path, type, hash, size, mode, mtime, chunks?, link_target?)`. Everything after adaptation is source-agnostic — comparing two live trees, two archives, or one of each is the same code path.

## Output buckets

| Bucket | Meaning |
|--------|---------|
| `UNCHANGED` | Same path, same hash (or same dir/symlink definition) |
| `MODIFIED` | Same path, different hash (or metadata-only change, flagged) |
| `MOVED` | Hash-matched at a different path, content identical |
| `MOVED_MODIFIED` | No exact match, but similarity ≥ threshold at a different path — moved **and** edited |
| `GONE` | In baseline, absent from target by both path and hash/similarity |
| `INTRODUCED` | In target, absent from baseline |
| `AMBIGUOUS` | Duplicate-content groups where pairing cannot be resolved deterministically |

## Algorithm

```
1. MATCH_EXACT:   pair entries with same (path, hash)        → UNCHANGED
2. MATCH_PATH:    same path, different hash                  → MODIFIED
                  (metadata-only diff → MODIFIED with flag meta_only=true)
3. MATCH_HASH:    remaining entries: group by hash.
                  For hash groups present on both sides, pair baseline↔target
                  by disambiguation order (below)             → MOVED
4. MATCH_SIMILAR: remaining Gone candidates × Introduced candidates:
                  filter to pairs with size ratio within [1/1.5, 1.5],
                  compute chunk-overlap similarity; pairs ≥ threshold
                  greedily assigned best-first               → MOVED_MODIFIED
5. Remainders:    baseline-only → GONE; target-only → INTRODUCED
6. AGGREGATE:     collapse coherent file moves into dir moves (below)
```

Steps are ordered so cheap exact signals resolve before fuzzy ones, and no entry is ever assigned twice.

## Disambiguation order (step 3, locked decision #2)

Within one hash group, pair candidates by:

1. **inode+dev equality** — only when both sides are live trees on the same machine (inodes don't survive archives; fields absent there)
2. **path distance** — minimize `edit_distance_components(old_path, new_path)`; same-directory renames (distance 1) always win over cross-tree moves
3. **mtime closeness** — smallest absolute difference
4. **lexicographic order** — final deterministic tiebreak on `(old_path, new_path)` tuple

If after steps 1–2 the best pairing still has multiple equally-good candidates (a genuine tie broken only by mtime/lexicographic in a group of ≥2 copies on either side), the whole group is reported as `AMBIGUOUS` instead of `MOVED` — with all candidate paths listed. Copies vs moves are indistinguishable by hash; cairn never guesses. Downstream, the reconciler treats `AMBIGUOUS` as copy-like (safe direction: duplicates rather than relocates).

### Shared with scan reconcile

Steps 1–2 and the tie→AMBIGUOUS rule are implemented once in the shared `pairing` module used by both compare and scan-time reconcile — grouping (file hash; `link_target` sentinel for symlinks), cost = (inode-miss, path-distance), iterative unique-mutual-minimum commits. The engines may legitimately differ only where evidence differs:

- compare's step 1 requires *both* sides to carry dev+inode; archives and manifests strip them (spec 003), so a group scan could attribute by inode continuity may go `AMBIGUOUS` here
- compare's step 4 (`MOVED_MODIFIED` via chunk similarity, below) is compare-only — scan reconcile never emits similarity moves
- scan-only evidence flows the other way: watch-paired renames are exact attributions compare never sees (spec 002)

## Similarity scoring (step 4, locked decision #1)

Both sides must have chunk maps. Chunking is **tiered FastCDC** — parameters scale with file size so small files still yield multiple chunks and remain fuzzy-matchable:

| Tier | File size | min | avg | max | Typical outcome |
|------|-----------|-----|-----|-----|-----------------|
| S | < 1 MiB | 512 B | 2 KiB | 8 KiB | 50 KiB file → ~25 chunks |
| L | ≥ 1 MiB | 16 KiB | 64 KiB | 256 KiB | 1 GB file → ~16k chunks |

Tier selection is a pure function of file size, so identical content chunks identically everywhere; no per-entry parameter records needed. Known edge case: an edit that pushes a file across the 1 MiB tier boundary causes re-chunking at different granularity and similarity collapses toward zero — accepted, since large-size-change moves are inherently ambiguous with rewrite-and-replace.

Because chunk maps now cover all sizes, the similar-match filter window widens: candidate pairs require size ratio within [1/1.5, 1.5] **or** absolute size delta ≤ 64 KiB (small-file edits change proportionally more).

```
similarity(A, B) = shared_bytes / max(bytes_A, bytes_B)
  where shared_bytes = Σ over chunk hashes present in both of min(countA, countB) × chunk_len
```

Weighted Jaccard variant chosen over plain Jaccard so a large file with small edits scores high even though most chunks differ slightly in position — CDC makes chunk boundaries insertion-resistant, so position is irrelevant and only multiset overlap counts.

- Default threshold **0.5** (`--similarity-threshold`); a `MOVED_MODIFIED` report line always includes the score.
- Greedy assignment: compute all candidate pairs above threshold, sort by score desc, assign skipping already-paired entries. Deterministic because sort keys are `(score desc, old_path, new_path)`.

## Directory aggregation (step 6, locked decision #3)

Directories have no content identity; their moves are inferred:

For each source dir `D` with ≥1 descendant file: if **all** file moves out of `D` land in a single target dir `E` **preserving relative sub-paths**, and ≥ 80% of `D`'s descendant files move coherently to `E`, then:

- the individual file moves collapse into one `MOVED` record for `D → E` with `files: N` in the report
- the aggregated dir move **subsumes the directories' own `GONE`/`INTRODUCED` records** — reporting both the move and the dir-level absence/presence would be double-counting (locked in P2 implementation)
- non-coherent stragglers (the other ≤20%) remain individual `MOVED`/`MOVED_MODIFIED` lines
- empty dirs: a dir that exists on both sides is `UNCHANGED`/`GONE`/`INTRODUCED` by path alone — there is nothing more to say about an empty dir

Report consumers see `MOVED dir photos/2023 → archive/2023 (47 files)` instead of 47 lines.

## Report schema (`--format json`)

```json
{
  "baseline": "<source descriptor>",
  "target": "<source descriptor>",
  "generated_at": "...",
  "summary": { "unchanged": 0, "modified": 0, "moved": 0, "moved_modified": 0,
               "gone": 0, "introduced": 0, "ambiguous": 0,
               "meta_differences": 0 },
  "entries": [
    { "bucket": "moved", "type": "file", "from": "a/b.txt", "to": "c/b.txt",
      "hash": "...", "dir_aggregate": false },
    { "bucket": "moved_modified", "from": "x.jpg", "to": "y.jpg",
      "similarity": 0.83, "hash_from": "...", "hash_to": "..." },
    { "bucket": "ambiguous", "hash": "...", "candidates_from": ["..."],
      "candidates_to": ["..."] }
  ]
}
```

`table` format groups by bucket with counts first; `markdown` is the same content as a report document (for attaching to issues/email).

`summary.meta_differences` counts entries whose only differences are metadata (`meta_only` records — mode/uid/gid/mtime/xattrs). `--content-only` reclassifies those MODIFIED records as UNCHANGED (hash, type, and symlink-target changes still report); the count survives in `meta_differences`, and the table/markdown header notes the mode.

## Performance notes

- Exact stages are hash-index lookups: O(n).
- Similarity stage is potentially O(g×i); bounded by the size-ratio filter and by skipping pairs where either side is already matched. For trees >100k files a blocking index on `(size class)` caps comparisons; documented constant, tune later with real workloads.
- Full hashing is the dominant cost (locked decision #4); compare of two live trees hashes both. Archive sources reuse embedded manifest hashes — no rehashing unless `verify` is explicitly requested.
