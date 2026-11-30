//! Ignore rules: `.gitignore`, `.ignore` and `.rgignore` files.

#[cfg(unix)]
use std::os::unix::ffi::OsStrExt;
#[cfg(target_os = "wasi")]
use std::os::wasi::ffi::OsStrExt;
use std::{ffi::OsStr, path::Path, sync::Arc};

use ignore::{
  Match,
  gitignore::{Gitignore, GitignoreBuilder},
};

/// The ignore rules of one directory, linked to the rules of its parent.
pub(crate) struct IgnNode {
  pub(crate) parent: Option<Arc<IgnNode>>,
  pub(crate) gi: Gitignore,
  /// Length of the directory's display path prefix (with its separator).
  pub(crate) prefix: usize,
}

/// `Some(true)` if an ignore rule ignores `path`, `Some(false)` if a rule
/// whitelists it, `None` if no rule matches.
pub(crate) fn ignore_match(
  mut node: Option<&Arc<IgnNode>>,
  path: &[u8],
  is_dir: bool,
) -> Option<bool> {
  while let Some(n) = node {
    let rel = &path[n.prefix.min(path.len())..];
    match n.gi.matched(Path::new(OsStr::from_bytes(rel)), is_dir) {
      Match::Ignore(_) => return Some(true),
      Match::Whitelist(_) => return Some(false),
      Match::None => node = n.parent.as_ref(),
    }
  }
  None
}

/// Ignore-related entries spotted in a directory listing.
#[derive(Default)]
pub(crate) struct IgnoreFiles {
  pub(crate) git: bool,
  pub(crate) gitignore: bool,
  pub(crate) ignore: bool,
  pub(crate) rgignore: bool,
}

/// Builds the ignore rules for directory `path` from its ignore files.
#[hotpath::measure]
pub(crate) fn load_ignores(
  path: &[u8],
  found: &IgnoreFiles,
  in_git: bool,
  parent: Option<Arc<IgnNode>>,
) -> Option<Arc<IgnNode>> {
  // Lowest precedence first: later rules win.
  let mut files: [&[u8]; 4] = [b""; 4];
  let mut n = 0;
  if in_git && found.git {
    files[n] = b".git/info/exclude";
    n += 1;
  }
  if in_git && found.gitignore {
    files[n] = b".gitignore";
    n += 1;
  }
  if found.ignore {
    files[n] = b".ignore";
    n += 1;
  }
  if found.rgignore {
    files[n] = b".rgignore";
    n += 1;
  }
  if n == 0 {
    return parent;
  }
  let mut b = GitignoreBuilder::new("");
  let mut buf = Vec::with_capacity(path.len() + 20);
  buf.extend_from_slice(path);
  if !path.is_empty() && !path.ends_with(b"/") {
    buf.push(b'/');
  }
  let prefix = buf.len();
  for &f in &files[..n] {
    buf.truncate(prefix);
    buf.extend_from_slice(f);
    // A missing or unreadable ignore file adds no rules.
    let _ = b.add(Path::new(OsStr::from_bytes(&buf)));
  }
  match b.build() {
    Ok(gi) if !gi.is_empty() => Some(Arc::new(IgnNode { parent, gi, prefix })),
    _ => parent,
  }
}

/// Whether some ancestor of `path` (not `path` itself) holds a `.git`.
pub(crate) fn parent_in_git(path: &Path) -> bool {
  let Ok(abs) = std::fs::canonicalize(path) else { return false };
  abs.ancestors().skip(1).any(|a| a.join(".git").exists())
}
