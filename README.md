# cairn

Content-addressed directory ledger, snapshot diffing, and reconciliation tool for Linux.

`cairn` anchors file identity to **content hashes** rather than paths, so files survive reorganizations, renames, and archive round-trips as themselves. It keeps a ledger of where everything has been, exports portable hash-stamped snapshots, diffs any two trees (yours or a collaborator's), and safely reconciles a drifted directory toward a desired final state — with dry-run plans, quarantine instead of deletion, and journaled rollback.

## Quickstart

```sh
cargo install --path .
cd /path/to/your/tree
cairn init        # create the ledger, first scan
# reorganize as much as you like — online or offline
cairn scan        # moves attributed by content hash
cairn log         # what happened
```

**User guide: [`docs/user-guide.md`](docs/user-guide.md)** — workflows, command reference, safety model, FAQ.

Design specification: `docs/specs/` (000–009). Status: feature-complete (P1–P4), 121 tests green.
