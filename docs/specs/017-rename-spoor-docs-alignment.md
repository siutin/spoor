# Spec 017: rename cairn → spoor + documentation alignment

## Part 1: Rename

The tool publishes as **spoor** (tracker metaphor: following the trail files
leave). Rename everywhere:

- Crate name, binary name, all CLI help/usage text, man-style docs.
- State directory `.cairn` → `.spoor`. **Migration**: when any command
  resolves a root that has `.cairn/` but no `.spoor/`, rename the directory
  in place (atomic, same filesystem — it always is, being a child of the
  root) and print one note line to stderr. Never silently operate on the
  legacy path without migrating; never migrate if `.spoor/` already exists
  (error and report the conflict instead).
- Cache dir `~/.cache/cairn` → `~/.cache/spoor`. No migration — ingest cache
  is disposable; a note in the user guide says the old one can be deleted.
- Env vars, config keys, pid/log file names inside the state dir unchanged
  except their containing path.
- Stamp/manifest tool labels: new writes say `spoor`; reading must not care
  (labels are informational — verify this stays true; if any code path
  asserts on the label, loosen it and note it in the report).
- GitHub-facing text: README, user guide, spec cross-references.
- Internal code identifiers: module/crate-level renames only where they are
  user-visible (binary, paths, messages). Rust-internal type and module
  names may stay as-is — churn is not worth it — except the crate name
  itself.

## Part 2: Documentation alignment

README.md and docs/user-guide.md currently describe the P1–P4 feature set.
Bring them to current reality:

1. README: accurate feature list — ledger/scan/timeline/checkpoints/compare
   (incl. foreign zip/tar/stamp sources, Drive multi-volume groups,
   `--content-only`)/plan-apply-rollback reconcile/stamp+verify/watch daemon/
   canonical zip hashing. Short quickstart. No stale claims.
2. User guide: add sections for `timeline` (incl. corroboration display
   semantics — impossible/uncorroborated notes, mtime timestamps),
   `checkpoints` and `checkpoint:` addressing, canonical zip hashing incl.
   the cz1/b3 tag meaning and the upgrade-wave migration note, multi-volume
   archives, `--content-only`. Smooth any example text left awkward by the
   privacy scrub.
3. Specs stay as historical design record — do not retro-edit them except
   fixing cross-references that break.

## Invariants

- Ledger format unchanged — post-migration operation on an existing ledger
  must be byte-compatible (same sqlite content; only the directory name
  differs).
- All tests updated for the rename; full suite green; clippy clean.
- The rename commit(s) must not reintroduce any scrubbed strings.

## Tests

1. Migration: fixture tree with `.cairn` ledger ⇒ first `spoor scan`
   renames to `.spoor`, ledger intact, subsequent scans normal; conflict
   case (both dirs) errors cleanly.
2. `spoor --help` and error messages never print `cairn`.
3. Stamps written pre-rename (tool label cairn) still verify post-rename.
