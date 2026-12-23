# spoor

Content-addressed directory ledger, snapshot diffing, and reconciliation tool for Linux.

`spoor` anchors file identity to **content hashes** rather than paths, so files survive reorganizations, renames, and archive round-trips as themselves. It keeps a ledger of where everything has been, exports portable hash-stamped snapshots, diffs any two trees (yours or a collaborator's), and safely reconciles a drifted directory toward a desired final state — with dry-run plans, quarantine instead of deletion, and journaled rollback.

## Features

- **Ledger + scan** — a `.spoor/` state dir inside the tree records every path's hash, metadata, and event history; `scan` rehashes everything and attributes moves by content
- **Timeline + log** — windowed history per scan (`timeline`) and raw event stream (`log`), with per-event file-mtime stamps and checkpoint-corroborated move attribution
- **Checkpoints** — every scan drops a compressed manifest under `.spoor/checkpoints/`; any `checkpoint:<ref>` is addressable as a compare/plan source (`checkpoint:latest`, `checkpoint:3`, `checkpoint:2024-05`)
- **Compare** — diff live dirs, stamped/foreign archives (`.tar.zst`/`.tar`/`.tar.gz`/`.zip`), bare manifests, `ledger:<path>`, and `checkpoint:<ref>`; Drive-style multi-volume zip groups (`stem-001.zip` + `-002.zip`…) resolve as one archive; `--content-only` ignores metadata-only differences
- **Canonical zip hashing** — zips are identified by member contents (`cz1:`), so repacked archives still match; oversized/unsupported zips fall back to raw bytes (`b3:`)
- **Reconcile** — `plan` (read-only) → `apply` (journaled, interactive or `--yes`) → `rollback`; conflicts default to keep-both, nothing is ever deleted — only quarantined
- **Stamp + verify** — export a self-describing snapshot bundle (tar+zst or zip, or manifest-only) and re-verify contents against it later
- **Watch daemon** — optional inotify recorder that captures exact move pairs for precise attribution; scanning stays authoritative

## Quickstart

```sh
cargo install --path .
cd /path/to/your/tree
spoor init        # create the ledger, first scan
# reorganize as much as you like — online or offline
spoor scan        # moves attributed by content hash
spoor timeline    # what happened, window by window
```

> **Renamed from `cairn`.** An existing `.cairn/` state dir is renamed to `.spoor/` automatically on first use (a note is printed; both dirs present is an error). The disposable ingest cache moved from `~/.cache/cairn` to `~/.cache/spoor` — the old one can simply be deleted.

**User guide: [`docs/user-guide.md`](docs/user-guide.md)** — workflows, command reference, safety model, FAQ.

Design specification: `docs/specs/`.
