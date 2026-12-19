# 009 — Phase 4 Implementation Plan + Watcher Semantics

Scope: P4 — `cairn watch`: inotify-based recorder feeding exact move pairs into the ledger between scans. This document is both spec and plan (P4 was intentionally thin in 000–005; the semantics are locked here before implementation).

## Watcher semantics (new spec material, locking now)

### Role in the architecture

The watcher **refines attribution, never replaces scanning**. Scan remains the sole authority on tree state (paranoid full hashing, locked decision #4). The watcher's only products are:

1. **Exact move pairs** — inotify `IN_MOVED_FROM`/`IN_MOVED_TO` cookie pairs, written to `events` with `source='watch'`, `detail` carrying the cookie and nanosecond-precise ts
2. **Change hints** — a dirty-paths journal (`.cairn/watch-hints.jsonl`) of creates/modifies/deletes, so the user can see what would change since last scan, and so a crash-interrupted watch leaves an auditable trail

The watcher **never hashes content** and **never writes `entries`**. Ledger current-state mutation happens only in `scan`. When scan runs, watcher-attributed move pairs are consumed: scan inference suppresses its own create+delete interpretation for paths already explained by watch events (spec 002 attribution rule).

### inotify realities the design must handle

- **No recursive watching**: one watch descriptor per directory, added on discovery and on `IN_CREATE|IN_ISDIR`; removed implicitly on `IN_DELETE_SELF`. A moved subtree keeps its existing watches — paths must be re-resolved via the move event, not re-registered.
- **Cookie pairing window**: `IN_MOVED_FROM` and `IN_MOVED_TO` share a cookie but arrive as separate events. Pair within a short flush window (default 100 ms debounce). Unpaired `FROM` after the window = delete-hint; unpaired `TO` = create-hint (move-in from outside the tree or cross-filesystem).
- **`IN_Q_OVERFLOW`**: kernel queue overflow means events were silently lost — the watcher must log it, mark hints as unreliable-from-that-point, and print a notice telling the user a scan is required for correct attribution. Never pretend completeness.
- **Cross-filesystem moves** are copy+delete at the fs level; they will surface as unpaired events — correct behavior, scan's hash reconciliation still attributes them as moves.

### Lifecycle

- `cairn watch` runs foreground with clean SIGTERM/SIGINT shutdown (flush pending pairs first). `--daemon` double-forks, writes `.cairn/watch.pid`, logs to `.cairn/watch.log`.
- `cairn watch --stop` / `--status` for daemon control.
- Single instance enforced by pidfile + liveness check; stale pidfile (dead pid) is reclaimed with a warning.
- Watcher startup performs **no implicit scan** — it notes its startup time in the hints journal; attribution quality for changes before startup is scan's job as usual.

### What the watcher is not

- Not a trigger for auto-scan or auto-anything. It records; the user scans. (Auto-scan-on-idle is a possible future enhancement, explicitly out of scope.)
- Not a correctness requirement: everything the watcher does is advisory refinement. Tree state correctness never depends on it.

## Implementation shape

```
src/
  watch.rs       # inotify loop, wd→path registry, cookie pairing buffer, hint journal
  watchd.rs      # daemonize, pidfile, signal handling, --stop/--status
```

Dep addition: `inotify` crate (or `notify` with inotify backend — decision left to implementer, but raw `inotify` crate preferred: `notify`'s abstraction layer is exactly what we don't need since we're Linux-only by design and need cookie-level control `notify` hides).

CLI wiring: `watch` gains `--daemon/--stop/--status`. Scan learns to consume `watch` events per spec 002 (mostly implemented in P1's attribution logic — verify, close gaps).

## Milestones

### M1 — Core watcher
Foreground watch on a fixture tree: create/move/delete/modify events captured; move pairs correctly paired by cookie; hint journal written; events with `source='watch'` land in ledger.

**Tests** (inotify is real in CI on Linux): rename file while watching → exactly one watch-attributed move event; move-in from outside → unpaired create-hint; new subdirectory → watch added recursively, events inside it captured.

### M2 — Scan integration
Scan consumes watch events: a move witnessed by the watcher is attributed `source='watch'` in events even when offline scan inference would also find it; watcher attribution wins per spec 002.

**Tests**: move file with watcher running, then scan → event source is `watch`; move file with watcher stopped, scan → `scan`-inferred as before (regression check); mixed case (half moves witnessed, half offline) → correct attribution per-path.

### M3 — Daemon + lifecycle
`--daemon/--stop/--status`, pidfile discipline, log rotation-free append, SIGTERM flush.

**Tests**: daemonize, status reports alive, stop clean; stale pidfile reclaim; double-start refused.

### M4 — Overflow + adversarial
Queue overflow simulation (small buffer test build or stress fixture) → warning + unreliable marking; thousands of rapid renames → no lost pairing in the events that were captured, no crash; watch of a tree being simultaneously reconciled by `apply` — no deadlock, no corruption (both write disjoint ledger parts, but prove it).

## Acceptance gate for P4 (spec 000)

Move attribution is exact for watcher-witnessed moves even across scans; watcher downtime degrades gracefully to scan inference (both cases tested); full suite green; clippy clean.

## Out of scope

- fanotify (needs root for whole-filesystem views; inotify-per-dir suffices)
- Auto-scan triggers, debounce-driven live ledger updates
- Any GUI/notification surface
