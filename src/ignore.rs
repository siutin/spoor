//! Tree walking with ignore filtering (spec 006: `.spoor` always ignored,
//! plus user globs from `.spoor/config.toml`).

use std::path::{Path, PathBuf};

use ignore::gitignore::GitignoreBuilder;
use ignore::WalkBuilder;

use crate::error::{Error, Result};

/// Compile `globs` (gitignore-style) into a matcher anchored at `root`.
/// Shared by the scan walker and the watcher's event filter.
pub fn build_matcher(root: &Path, globs: &[String]) -> Result<ignore::gitignore::Gitignore> {
    let mut gb = GitignoreBuilder::new(root);
    for g in globs {
        if let Some(err) = gb.add(g) {
            return Err(Error::usage(format!("bad ignore glob {g:?}: {err}")));
        }
    }
    gb.build().map_err(|e| Error::usage(format!("ignore globs: {e}")))
}

/// Build a sequential walker over `root` honouring `globs`
/// (gitignore-style) and always pruning `.spoor` directories.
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
        if e.file_name() == ".spoor" || e.file_name() == ".cairn" {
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
