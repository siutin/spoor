# spoor — agent rules

## Commits

- NEVER include `Generated with Devin`, `Co-Authored-By: Devin`, or any
  tool/agent trailer or attribution in commit messages. Commits are plain:
  subject, blank line, body explaining why. The repo history was scrubbed of
  these once already — do not reintroduce them.
- Author is whoever the local git config says; do not override it.

## Verification

- `cargo test` may flake on watch tests in parallel (host inotify limits);
  run serially (`--test-threads=1`) for a definitive result.
- `cargo clippy --all-targets -- -D warnings` must be clean.
