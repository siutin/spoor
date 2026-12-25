# Spec 020: scan messages — annotations on scans

Owner-approved 2026-12-25. Rationale: scans are observations, not intents —
the meaning of a scan is often only clear later. Messages are an annotation
layer: subjective narrative about the scan, not observational data. They may
be written at scan time or retroactively, and they may be edited; the
ledger's honesty guarantee covers tree states, not the owner's descriptions.

## Schema

v3 migration, in-place, additive (same pattern as spec 019's v2): scans
table gains `message TEXT` nullable. Pre-existing scans: NULL.

## CLI

```
spoor scan -m "重組第一步：歸檔 UI"     message recorded with the scan
spoor note <scan> -m "..."            set/replace message retroactively
spoor note <scan>                     print the scan's current message
spoor note <scan> -m ""               clears the message (NULL)
```

- `<scan>` is the ordinary scan id (same resolution as --since/--until).
- `-m` on scan: one line or multiline, stored verbatim, no length limit.
- Merge scans (`spoor branch merge`) auto-get
  `merge of '<lane>' (scans A–B)` unless the user passes `-m` on the merge
  command — user message wins, but the lineage columns remain the machine
  truth either way.
- Errors: `note` on a nonexistent scan id; `note` with no -m prints, with
  -m writes — never interactive.

## Display

- **timeline**: window header appends ` — <message>` when present
  (first line only if multiline; ellipsis if over ~60 chars in the header;
  full message shown in `--json` and by `spoor note`).
- **scan command** summary prints the message line when set.
- **branch list**: tip scan's message shown in the lane line when present.
- **status**: unchanged (no scan being created).
- JSON: `message` key on scan/window objects; absent (not null) when unset,
  consistent with zero-friction.

## Edge cases

- Multiline messages: stored verbatim; display truncation as above.
- Messages on abandoned-lane scans: follow the lane's visibility.
- Purge deletes rows — messages die with them (already-covered destructive op).
- Non-UTF8 / control chars: Rust strings are UTF-8 by construction; store
  as-is, no sanitizing beyond terminal display conventions already used.
- `spoor scan -m` on a scan that turns out to be a no-op (no changes):
  scan rows are still written per current behavior — message goes with it.

## Tests

1. scan -m round-trips through timeline header, scan output, note, JSON.
2. note set/replace/clear/print on an old scan.
3. Merge scan auto-message; -m override on merge wins.
4. Multiline: first-line-in-header, full in note/JSON.
5. Migration: v2 ledger opens, messages NULL, zero-friction output unchanged.
6. note errors: bad scan id, correct exit codes.
