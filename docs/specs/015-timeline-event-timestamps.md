# Spec 015: timeline per-event timestamps, chronological ordering

## Requirement (owner request, amended)

Every event line in `cairn timeline` displays a timestamp and events are
ordered chronologically. The timestamp must be the **file's mtime** (when the
content was actually written), not the scan's observation time — in the
zip-snapshot workflow scan time is only "when we noticed", while mtimes
survive the zip→rsync chain as genuine vault write times.

## Behavior

1. Each event line is prefixed with a timestamp rendered `MM-DD HH:MM` (local
   time; the window header already carries the date context).
2. Timestamp source per event kind, from after-state unless noted:
   - **create / modify / move**: the mtime of the after-state entry — looked
     up in the ledger entries for current state, or in the checkpoint
     manifest of the event's scan (preferred when available, since entries
     mutate; scan-k checkpoint = state after scan k).
   - **delete**: the last-known mtime of the tombstoned entry (when the file
     was last written before it died) — from the window's before-checkpoint or
     the entries tombstone record.
   - Fallback when no mtime is recoverable (missing checkpoint and entry):
     the event's own ts. Never fail the display over a missing timestamp.
3. Events within a window sort by (displayed timestamp, id) ascending.
   Windows themselves unchanged.
4. Dir-collapse lines use the earliest member's timestamp.
5. JSON events carry both `ts` (event record) and `mtime` (displayed source,
   null on fallback).
6. Move semantics caveat (document in --help or man-style note, not in
   output): a pure move does not change mtime, so the timestamp reflects the
   content's last write, not when the move happened — the most meaningful
   time available in a snapshot workflow.

## Invariants

- Display layer only; no schema or attribution changes.
- `cairn log` unchanged (raw record).
- Corroboration notes, aggregation, counts unchanged.

## Tests

1. Fixture: create/modify/delete events with distinct known mtimes — lines
   show those mtimes, not the scan time.
2. Ordering within a window follows mtime even when event ids were inserted
   in a different order.
3. Delete line shows the tombstone mtime.
4. Fallback: no checkpoint/entry mtime recoverable ⇒ event ts used.
5. JSON carries ts and mtime.
