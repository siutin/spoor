# Spec 018: fix ignore-glob loading + ignore `.git` by default

## Bug 1: user ignore globs never worked

`src/ignore.rs` `build_matcher` calls `GitignoreBuilder::add(g)` per config
glob — but `add` takes a path to a gitignore FILE, not a glob string. Any
non-empty `ignore` config either errors (`Is a directory`) or silently does
nothing. Owner-verified live: `ignore = [".git"]` fails with
`bad ignore glob ".git": .git: line 1: Is a directory (os error 21)`.

Fix: use `GitignoreBuilder::add_line(None, g)` (the correct API for glob
strings), preserving anchored-at-root semantics.

## Feature 2: `.git` is always ignored, like `.spoor`

Rationale: `.git` directories are version-control machinery, not user
content — objects churn constantly and drown real changes in noise. The
walker already always prunes `.spoor`; extend the same treatment to `.git`
directories at any depth. Deliberately simple: no opt-out config in this
spec (document in the user guide that tracking git internals is a non-goal;
if demand appears, a future spec can add `ignore_git = false`).

Order of evaluation: `.git`/`.spoor` pruning is absolute and independent of
user globs — user globs can neither re-include them nor break the pruning.

## Edge cases

- A `.git` FILE (git worktree pointer, `gitdir: ...`) — prune it too: it is
  still machinery. Symlinks named `.git` are followed nowhere anyway
  (follow_links(false)); exclude them as entries.
- Watch daemon event filter must apply identical rules (it shares the
  matcher — verify, fix if diverged).
- Foreign-archive ingestion is NOT affected: ingest hashes archives as
  given; the ignore layer is scan/watch/status only. (Comparing a zip that
  contains .git against a tree that ignores it shows GONE/INTRODUCED —
  correct, that's what the user asked their tree to mean. Document one line
  in the user guide.)
- Entries already in a ledger under `.git` paths: not special-cased — they
  tombstone out as deletes on the next scan, once. (Owner's production
  ledger has zero such entries; note the one-time behavior in the user
  guide migration section.)

## Tests

1. `ignore = ["*.log", "build/"]` actually excludes matching paths in scan
   and status — the regression test that would have caught bug 1.
2. `.git` directory with objects inside a scanned tree: absent from
   entries, absent from status, no events.
3. `.git` as a file (worktree pointer): excluded.
4. Nested `a/b/.git` excluded at any depth; a file named `x.git` is NOT
   excluded (exact name match only).
5. User glob cannot re-include `.git` (e.g. `!keep/.git` has no effect).
6. Watcher: create inside `.git` produces no events.
