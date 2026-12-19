# cairn

Content-addressed directory ledger, snapshot diffing, and reconciliation tool for Linux.

`cairn` anchors file identity to **content hashes** rather than paths, so files survive reorganizations, renames, and archive round-trips as themselves. It keeps a ledger of where everything has been, exports portable hash-stamped snapshots, diffs any two trees (yours or a collaborator's), and safely reconciles a drifted directory toward a desired final state — with dry-run plans, quarantine instead of deletion, and journaled rollback.

Status: specification phase. See `docs/specs/`.
