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

struct LitRule {
  name: Box<[u8]>,
  rooted: bool,
  dir_only: bool,
}

enum IgnRules {
  /// Ignore files containing only simple literal rules (`foo`, `/foo`,
  /// `foo/`, `/foo/`): matched directly without building a `GlobSet` or
  /// contending on internal pools.
  Literals(Box<[LitRule]>),
  /// One independent `Gitignore` per worker thread for shallow complex ignore
  /// files (such as the repo root `.gitignore`), eliminating pool contention.
  PerThread(Box<[Gitignore]>),
  /// Single `Gitignore` for deep complex ignore files.
  Single(Gitignore),
}

/// The ignore rules of one directory, linked to the rules of its parent.
pub(crate) struct IgnNode {
  pub(crate) parent: Option<Arc<IgnNode>>,
  rules: IgnRules,
  /// Length of the directory's display path prefix (with its separator).
  pub(crate) prefix: usize,
  /// Nesting depth of ignore nodes (0 for the topmost ignore file).
  depth: u16,
}

/// `Some(true)` if an ignore rule ignores `path`, `Some(false)` if a rule
/// whitelists it, `None` if no rule matches.
pub(crate) fn ignore_match(
  mut node: Option<&Arc<IgnNode>>,
  path: &[u8],
  basename: &[u8],
  is_dir: bool,
  worker_id: usize,
) -> Option<bool> {
  while let Some(n) = node {
    let rel = &path[n.prefix.min(path.len())..];
    match &n.rules {
      IgnRules::Literals(lits) => {
        for r in lits {
          if r.dir_only && !is_dir {
            continue;
          }
          let target = if r.rooted { rel } else { basename };
          if target == &*r.name {
            return Some(true);
          }
        }
        node = n.parent.as_ref();
      }
      IgnRules::PerThread(gis) => {
        let gi = &gis[worker_id % gis.len()];
        match gi.matched(Path::new(OsStr::from_bytes(rel)), is_dir) {
          Match::Ignore(_) => return Some(true),
          Match::Whitelist(_) => return Some(false),
          Match::None => node = n.parent.as_ref(),
        }
      }
      IgnRules::Single(gi) => {
        match gi.matched(Path::new(OsStr::from_bytes(rel)), is_dir) {
          Match::Ignore(_) => return Some(true),
          Match::Whitelist(_) => return Some(false),
          Match::None => node = n.parent.as_ref(),
        }
      }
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

/// Tries to parse all ignore file contents as pure literal rules (no globs,
/// escapes, whitelists, trailing spaces, or multi-component paths).
fn parse_simple_literals(contents: &[String]) -> Option<Vec<LitRule>> {
  let mut rules = Vec::new();
  for text in contents {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    for line in text.lines() {
      if line.is_empty() || line.starts_with('#') {
        continue;
      }
      if line.ends_with(' ') || line.starts_with('!') {
        return None;
      }
      if line.bytes().any(|b| matches!(b, b'*' | b'?' | b'[' | b'\\')) {
        return None;
      }
      let rooted = line.starts_with('/');
      let s = line.strip_prefix('/').unwrap_or(line);
      let dir_only = s.ends_with('/');
      let s = s.strip_suffix('/').unwrap_or(s);
      if s.is_empty() || s.contains('/') || s == "." || s == ".." {
        return None;
      }
      rules.push(LitRule { name: s.as_bytes().into(), rooted, dir_only });
    }
  }
  Some(rules)
}

fn build_gitignore_from_contents(contents: &[String]) -> Option<Gitignore> {
  let mut b = GitignoreBuilder::new("");
  for text in contents {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    for line in text.lines() {
      let _ = b.add_line(None, line);
    }
  }
  match b.build() {
    Ok(gi) if !gi.is_empty() => Some(gi),
    _ => None,
  }
}

/// Builds the ignore rules for directory `path` from its ignore files.
#[hotpath::measure]
pub(crate) fn load_ignores(
  path: &[u8],
  found: &IgnoreFiles,
  in_git: bool,
  parent: Option<Arc<IgnNode>>,
  threads: usize,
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
  let mut buf = Vec::with_capacity(path.len() + 20);
  buf.extend_from_slice(path);
  if !path.is_empty() && !path.ends_with(b"/") {
    buf.push(b'/');
  }
  let prefix = buf.len();
  let mut contents: Vec<String> = Vec::with_capacity(n);
  let mut non_utf8 = false;
  for &f in &files[..n] {
    buf.truncate(prefix);
    buf.extend_from_slice(f);
    // A missing or unreadable ignore file adds no rules.
    if let Ok(bytes) = std::fs::read(Path::new(OsStr::from_bytes(&buf))) {
      match String::from_utf8(bytes) {
        Ok(s) => contents.push(s),
        Err(_) => {
          non_utf8 = true;
          break;
        }
      }
    }
  }

  let depth = parent.as_ref().map_or(0, |p| p.depth.saturating_add(1));

  if !non_utf8 {
    if contents.is_empty() {
      return parent;
    }
    if let Some(lits) = parse_simple_literals(&contents) {
      if lits.is_empty() {
        return parent;
      }
      return Some(Arc::new(IgnNode {
        parent,
        rules: IgnRules::Literals(lits.into_boxed_slice()),
        prefix,
        depth,
      }));
    }
    let rules = if depth <= 1 && threads > 1 {
      let mut gis = Vec::with_capacity(threads);
      for _ in 0..threads {
        let gi = build_gitignore_from_contents(&contents)?;
        gis.push(gi);
      }
      IgnRules::PerThread(gis.into_boxed_slice())
    } else {
      IgnRules::Single(build_gitignore_from_contents(&contents)?)
    };
    return Some(Arc::new(IgnNode { parent, rules, prefix, depth }));
  }

  let mut b = GitignoreBuilder::new("");
  for &f in &files[..n] {
    buf.truncate(prefix);
    buf.extend_from_slice(f);
    let _ = b.add(Path::new(OsStr::from_bytes(&buf)));
  }
  match b.build() {
    Ok(gi) if !gi.is_empty() => Some(Arc::new(IgnNode {
      parent,
      rules: IgnRules::Single(gi),
      prefix,
      depth,
    })),
    _ => parent,
  }
}

/// Whether some ancestor of `path` (not `path` itself) holds a `.git`.
pub(crate) fn parent_in_git(path: &Path) -> bool {
  let Ok(abs) = std::fs::canonicalize(path) else { return false };
  abs.ancestors().skip(1).any(|a| a.join(".git").exists())
}
