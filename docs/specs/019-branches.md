# Spec 019: branches — narrative lanes for scans

Owner-approved design direction (2026-12-25): branches fork the *narrative*,
not content — there is one real tree, so a branch is a labeled lane of scans.
Main stays the coarse storyline; branch scans are the fine-grained detail,
drill-in on demand. Discarding a branch means it never happened *in the
story* (rows are retained but hidden — the ledger does not lie about what
was observed).

## Core model

- Every scan belongs to exactly one **branch** (a text label). The branch
  that always exists is `main`; all pre-feature scans migrate to `main`.
- `.spoor` gains a tiny piece of state: **current branch** (kv table or
  state file — implementer's choice, but not a config.toml key; it is
  workflow state, not configuration). Default `main`.
- `spoor scan` records onto the current branch. No new required flags —
  a user who never touches branches sees zero behavior change.
- Schema: scans table gains `branch TEXT NOT NULL DEFAULT 'main'` and
  nullable merge-metadata columns (`merged_branch TEXT`,
  `merge_base_scan INTEGER`, `merge_tip_scan INTEGER`). Ledger format
  migration: additive, in-place, like prior migrations.

## The merge trick (why no replay)

A scan is a state-to-state observation. The merge scan is therefore just
**an ordinary scan recorded on main at merge time**, annotated with the
branch lineage. The diff engine already computes main-tip → tree-now, which
IS the aggregate — no event replay, no squashing logic, no conflict concept.
Branch scans are never copied or moved; they stay in their lane as detail.

## CLI

```
spoor branch                        list lanes: name, scan count, base/tip scan,
                                    state (open|merged|abandoned); '*' on current
spoor branch start <name>           create lane at current position, switch to it.
                                    Errors if name exists (incl. abandoned — pick
                                    a new name or purge first)
spoor branch switch <name>          switch current lane; `main` is just a name.
                                    Errors if lane does not exist
spoor branch merge <name>           the payoff: performs a fresh scan onto main,
                                    annotated merged_branch/base/tip; marks the
                                    lane merged; switches current back to main.
                                    Refuses if lane already merged/abandoned or
                                    has zero scans. Works regardless of which
                                    lane you're on
spoor branch abandon <name>         lane hidden everywhere (scans retained,
                                    flagged abandoned); switches back to main if
                                    current. Requires confirmation unless --yes
spoor branch purge <name>           actually deletes the lane's scan rows.
                                    Only for abandoned lanes; --yes required.
                                    This is the one destructive op — document loudly
```

Restrictions (v1, documented as deliberate): branches always merge into
`main`; starting a branch while on another branch is allowed (base = where
you are) but merging is still to-main-only. No branch-of-branch merging.

## Surface integration

- **timeline** (the main event): default shows `main` lane only. A merge scan
  renders as one window whose header carries the lineage:
  `scan 8 — merge of 'reorg-dec' (scans 5–7)`. New flags:
  `--branch <name>` (show that lane's windows instead) and
  `--expand-merges` (after each merge window, print the branch's own windows
  indented as a sub-section). `--include-abandoned` for the forensic case.
- **status**: header line gains lane context when not on main:
  `on branch 'reorg-dec' — 3 scans since branching from scan 4`.
- **scan summary**: prints the lane when not main.
- **checkpoint: refs, --since/--until**: scan ids stay global and unchanged;
  lanes affect display grouping, not addressing.
- **compare/stamp/apply/reconcile/watch**: untouched — they operate on scan
  records regardless of lane. (Watch-daemon scans go to current lane, which
  is correct: the lane is where you are working.)

## Edge cases

- Zero-scan lane merge → error suggesting `abandon` instead.
- Merge when tree unchanged since main tip → the merge scan is an empty
  window; still recorded (lineage matters) but timeline `--show-empty`
  rules apply. Note in user guide.
- Abandoning the lane you're on → auto-switch to main first.
- `main` cannot be abandoned/purged.
- Branch scans happening while main also advances (user switches back and
  forth): legal — lanes are labels, not forks. The merge scan still diffs
  main-tip → tree-now, so nothing is double-counted or lost; document that
  interleaving makes branch windows less coherent as a *story*, user's choice.

## Tests

1. Golden path: start lane, scan 3×, merge → main timeline shows one merge
   window with correct aggregate counts; `--branch` shows the 3 originals;
   `--expand-merges` shows both nested.
2. No-branch user: every scan on main, timeline byte-identical to
   pre-feature behavior (migration regression test).
3. Abandon hides lane from timeline and list; `--include-abandoned` revives;
   purge deletes rows.
4. Refusals: double-merge, merge abandoned, merge zero-scan, abandon main,
   duplicate name.
5. Interleaved lanes: scan main, branch, scan branch, switch main scan,
   switch back, merge — aggregate still correct (state-to-state honesty).
6. Migration: open a pre-feature ledger, scans intact on main, current=main.

## Out of scope

Content branching (impossible — one tree), merge into non-main lanes,
branch renaming, remote sync of lanes.
