//! Tree walking with ignore filtering (spec 006: `.spoor` always ignored;
//! spec 018: `.git` always ignored too, plus user globs from
//! `.spoor/config.toml`).

use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use ignore::gitignore::GitignoreBuilder;
use ignore::WalkBuilder;

use crate::error::{Error, Result};

/// Basenames pruned unconditionally at any depth, as files or dirs —
/// spoor state dirs and version-control machinery. Absolute and
/// independent of user globs: they can neither be re-included nor
/// un-pruned (specs 006, 017, 018). Shared by the scan walker and the
/// watcher's event filter.
pub fn is_pruned_name(name: &OsStr) -> bool {
    name == ".spoor" || name == ".cairn" || name == ".git"
}

/// Compile `globs` (gitignore-style) into a matcher anchored at `root`.
/// Shared by the scan walker and the watcher's event filter.
pub fn build_matcher(root: &Path, globs: &[String]) -> Result<ignore::gitignore::Gitignore> {
    let mut gb = GitignoreBuilder::new(root);
    for g in globs {
        gb.add_line(None, g)
            .map_err(|e| Error::usage(format!("bad ignore glob {g:?}: {e}")))?;
    }
    gb.build().map_err(|e| Error::usage(format!("ignore globs: {e}")))
}

/// Build a sequential walker over `root` honouring `globs`
/// (gitignore-style) and always pruning `.spoor` and `.git`.
///
/// Hidden files are included; `.gitignore` files are NOT honoured —
/// the ledger records everything except explicit config globs.
pub fn build_walker(root: &Path, globs: &[String]) -> Result<ignore::Walk> {
    let matcher = build_matcher(root, globs)?;
    let root_buf: PathBuf = root.to_path_buf();
    let mut wb = WalkBuilder::new(root);
    wb.hidden(false)
        .git_ignore(false)
        .git_global(false)
        .git_exclude(false)
        .ignore(false)
        .parents(false)
        .require_git(false)
        .follow_links(false);
    wb.filter_entry(move |e| {
        if is_pruned_name(e.file_name()) {
            return false;
        }
        let Ok(rel) = e.path().strip_prefix(&root_buf) else {
            return true;
        };
        if rel.as_os_str().is_empty() {
            return true; // the root itself
        }
        let is_dir = e.file_type().is_some_and(|t| t.is_dir());
        !matcher.matched(rel, is_dir).is_ignore()
    });
    Ok(wb.build())
}
