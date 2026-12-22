# 011 — Field-Trial Fixes (P5 hardening batch)

Status: approved by owner 2026-12-22. Five items from real-world usage on multi-GB vault archives. Ordered by priority; implement in this order, commit per item.

## F1 — BUG: relative source paths broken (highest priority)

`cairn compare ./a.zip ./b.zip`, `compare ../x y`, any non-absolute source path reports `source not found` even when the file exists. Reproduced in multiple cwds. Absolute paths work.

Root-cause hypothesis to check first: source resolution canonicalizes against the ledger root (walk-up `.cairn` detection) or process start dir instead of the invocation cwd.

**Tests**: relative forms `./x`, `x`, `../y`, `~/z` (tilde expansion — document whether supported), mixed absolute+relative in the same invocation, and inside/outside a ledgered tree.

## F2 — Corrupt-member diagnostics on ingestion failure

`Invalid checksum` hard error names nothing. Requirements:

- Error must include the member path, expected vs actual CRC/hash when available.
- Append operational hint: `if this file is in a cloud-synced folder, it may have been read mid-rewrite — retry shortly`. (Field incident 2026-12-20: a transient CRC failure on a sync-managed file led to a wrong corruption verdict; see docs retrospective in the field-trial retrospective.)
- Behavior stays fail-hard — no silent skipping of corrupt members.

**Tests**: fixture zip with one corrupted member → error output contains member path + hint substring.

## F3 — `--content-only` compare mode

Zip round-trips produce mtime-granularity noise (zip stores 2-second DOS timestamps; extraction rewrites dir mtimes). In the vault trial, 256/256 of one comparison's MODIFIED entries were meta-only. Add `--content-only` to `compare`:

- `MODIFIED` entries with `meta_only=true` are reclassified as `UNCHANGED` (with a `meta_differences` count in the summary so the information isn't destroyed).
- Type changes, symlink target changes, hash changes still report normally — only pure-metadata diffs are filtered.
- JSON schema: summary gains `meta_differences`; bucket membership reflects the reclassification. Table output notes the mode in the header line.

**Tests**: fixture pair with mtime-only and mode-only diffs → all unchanged + correct meta_differences count; content diff still reported; default behavior unchanged when flag absent.

## F4 — Multi-part archive groups (Google Drive split exports)

Drive exports split at ~1-2 GB into `name-1-001.zip`, `name-1-002.zip`, … Each part is independently valid zip with disjoint members. Design:

- When a zip source matches `^(?P<stem>.+)-(?P<seq>\d+)-001\.zip$` **and** siblings `-002.zip` (contiguous numbering, same stem+seq) exist in the same directory, treat the group as ONE logical archive: union of members. Print a notice listing the parts (transparency, same style as the synthetic-manifest note).
- Overlapping member paths across parts → hard error naming the duplicated member (a split archive must be disjoint; overlap means the user grabbed the wrong files).
- Opt-out: `--no-multipart` treats the file literally.
- Numbering gaps (`-001` + `-003` without `-002`) → hard error naming the missing part; silently missing members would produce false GONE diffs — the exact failure mode this tool exists to prevent.
- Works for ingestion + compare; stamping multi-part output is NOT in scope.

**Tests**: split fixture pair → correct unified diff; overlap → error; gap → error; `--no-multipart` behaves as before.

## F5 — Scan-vs-compare move attribution inconsistency

Observed: replaying 12/7→12/19 vault states through ledger scans attributed `12 moved`; the zip-level compare of the same states reported `0 moved`. Root cause unknown — prime suspect: duplicate-content pairing rules differ (scan inference may pair hash groups that compare correctly reports AMBIGUOUS, or inode-hint weighting differs, or scan doesn't apply the same disambiguation order).

**Requirement**: one shared pairing implementation. Scan-time inference and compare MUST use the same disambiguation order and the same ambiguity rules (spec 004). If scan legitimately has extra evidence (inode continuity within one machine), document exactly when outputs may differ and why — in spec 002 and 004.

**Tests**: fixture with duplicate-content moves → scan log and compare report agree on moved/ambiguous classification; regression test for the vault replay scenario shape.

## Verification

Per-item commits, full suite green, clippy `-D warnings` clean. Report real output + deviations.

## Out of scope

- Auto-scan-on-write, sync-client integrations
- Performance tuning
- Any change to the checkpoint format or ledger schema — report instead if one seems needed
