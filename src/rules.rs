//! Ignore rules: `.gitignore`, `.ignore` and `.rgignore` files.

#[cfg(unix)]
use std::os::unix::ffi::OsStrExt;
#[cfg(target_os = "wasi")]
use std::os::wasi::ffi::OsStrExt;
use std::{collections::HashMap, ffi::OsStr, path::Path, sync::Arc};

use ignore::{
  Match,
  gitignore::{Gitignore, GitignoreBuilder},
};

struct LitRule {
  name: Box<[u8]>,
  rooted: bool,
  dir_only: bool,
}

#[derive(Clone, Copy)]
struct RuleMeta {
  idx: u32,
  whitelisted: bool,
  dir_only: bool,
}

struct PrefixRule {
  prefix: Box<[u8]>,
  meta: RuleMeta,
}

struct SuffixRule {
  suffix: Box<[u8]>,
  meta: RuleMeta,
}

struct GlobRule {
  pat: Box<[u8]>,
  /// Required literal substring (or prefix if `rooted && req_at_start`) for
  /// fast rejection before running the glob matcher.
  req: Box<[u8]>,
  req_at_start: bool,
  rooted: bool,
  meta: RuleMeta,
}

/// Lock-free, zero-allocation matcher for standard `.gitignore` files.
/// Tracks rule indices so later rules (including `!` whitelists) always win.
struct FastIgnore {
  /// Exact basename matches (`tags`, `!.gitignore`, `Module.symvers`).
  exact_base: HashMap<Box<[u8]>, RuleMeta>,
  /// Exact rooted relative-path matches (`/vmlinux`, `/include/config/`).
  exact_rel: HashMap<Box<[u8]>, RuleMeta>,
  max_rel_len: usize,
  /// Simple `*.ext` rules (where `ext` contains no `.` or metacharacters).
  simple_ext: HashMap<Box<[u8]>, RuleMeta>,
  /// Basename prefix rules (`.*`, `patches-*`, `cscope.*`, `sphinx_*/`).
  prefixes: Vec<PrefixRule>,
  prefix_first_mask: u128,
  /// Basename suffix rules (`*.mod.c`, `*.dt.yaml`, `*~`).
  suffixes: Vec<SuffixRule>,
  suffix_last_mask: u128,
  /// Remaining single-star / char-class glob rules (`*.asn1.[ch]`,
  /// `*.c.[012]*.*`, `*.o.*`, `\#*#`, `/arch/*/include/generated/`).
  globs: Vec<GlobRule>,
}

impl FastIgnore {
  #[inline]
  fn matched(&self, rel: &[u8], basename: &[u8], is_dir: bool) -> Option<bool> {
    let mut best: Option<(u32, bool)> = None;
    let mut consider = |m: RuleMeta| {
      if (!m.dir_only || is_dir) && best.is_none_or(|(idx, _)| m.idx > idx) {
        best = Some((m.idx, m.whitelisted));
      }
    };

    if !self.exact_base.is_empty()
      && let Some(&m) = self.exact_base.get(basename)
    {
      consider(m);
    }
    if rel.len() <= self.max_rel_len
      && let Some(&m) = self.exact_rel.get(rel)
    {
      consider(m);
    }
    if !self.simple_ext.is_empty()
      && let Some(dot) = memchr::memrchr(b'.', basename)
      && let Some(&m) = self.simple_ext.get(&basename[dot + 1..])
    {
      consider(m);
    }
    if !self.prefixes.is_empty()
      && let Some(&first) = basename.first()
      && (first >= 128 || (self.prefix_first_mask & (1u128 << first)) != 0)
    {
      for r in &self.prefixes {
        if basename.starts_with(&r.prefix) {
          consider(r.meta);
        }
      }
    }
    if !self.suffixes.is_empty()
      && let Some(&last) = basename.last()
      && (last >= 128 || (self.suffix_last_mask & (1u128 << last)) != 0)
    {
      for r in &self.suffixes {
        if basename.ends_with(&r.suffix) {
          consider(r.meta);
        }
      }
    }
    for r in &self.globs {
      if r.meta.dir_only && !is_dir {
        continue;
      }
      if best.is_some_and(|(idx, _)| r.meta.idx <= idx) {
        continue;
      }
      let target = if r.rooted { rel } else { basename };
      if !r.req.is_empty() {
        if r.req_at_start {
          if !target.starts_with(&r.req) {
            continue;
          }
        } else if memchr::memmem::find(target, &r.req).is_none() {
          continue;
        }
      }
      if glob_match(&r.pat, target) {
        best = Some((r.meta.idx, r.meta.whitelisted));
      }
    }
    // `Some(true)` = ignored, `Some(false)` = whitelisted.
    best.map(|(_, wl)| !wl)
  }
}

/// Exact non-allocating gitignore glob matcher supporting `*` (non-`/`), `?`
/// (non-`/`), and ASCII `[abc]` / `[a-z]` classes.
fn glob_match(pat: &[u8], text: &[u8]) -> bool {
  let (mut pi, mut ti) = (0usize, 0usize);
  let mut star_pi: Option<usize> = None;
  let mut star_ti = 0usize;

  while ti < text.len() {
    if pi < pat.len() {
      match pat[pi] {
        b'*' => {
          star_pi = Some(pi + 1);
          star_ti = ti;
          pi += 1;
          continue;
        }
        b'?' if text[ti] != b'/' => {
          pi += 1;
          ti += 1;
          continue;
        }
        b'[' => {
          if let Some((matched, next_pi)) = match_class(pat, pi, text[ti])
            && matched
          {
            pi = next_pi;
            ti += 1;
            continue;
          }
        }
        c if c == text[ti] => {
          pi += 1;
          ti += 1;
          continue;
        }
        _ => {}
      }
    }
    if let Some(sp) = star_pi {
      // `*` cannot cross a path separator `/`.
      if text[star_ti] == b'/' {
        return false;
      }
      star_ti += 1;
      ti = star_ti;
      pi = sp;
    } else {
      return false;
    }
  }
  while pi < pat.len() && pat[pi] == b'*' {
    pi += 1;
  }
  pi == pat.len()
}

/// Matches a validated ASCII `[...]` class starting at `pat[pi] == b'['`.
fn match_class(pat: &[u8], pi: usize, ch: u8) -> Option<(bool, usize)> {
  if ch == b'/' {
    return None;
  }
  let mut i = pi + 1;
  let mut matched = false;
  while i < pat.len() {
    if pat[i] == b']' && i > pi + 1 {
      return Some((matched, i + 1));
    }
    if i + 2 < pat.len() && pat[i + 1] == b'-' && pat[i + 2] != b']' {
      if ch >= pat[i] && ch <= pat[i + 2] {
        matched = true;
      }
      i += 3;
    } else {
      if ch == pat[i] {
        matched = true;
      }
      i += 1;
    }
  }
  None
}

/// Validates that any `[...]` in `pat` is a simple positive ASCII class
/// supported by [`match_class`] and returns the longest literal segment for
/// fast rejection.
fn validate_glob_and_hint(pat: &[u8]) -> Option<(Box<[u8]>, bool)> {
  let mut i = 0;
  let mut best_lit: &[u8] = b"";
  let mut best_at_start = false;
  let mut lit_start: Option<usize> = Some(0);

  while i < pat.len() {
    match pat[i] {
      b'*' => {
        if i + 1 < pat.len() && pat[i + 1] == b'*' {
          return None;
        }
        if let Some(s) = lit_start {
          let seg = &pat[s..i];
          if seg.len() > best_lit.len() {
            best_lit = seg;
            best_at_start = s == 0;
          }
          lit_start = None;
        }
        i += 1;
      }
      b'?' => {
        if let Some(s) = lit_start {
          let seg = &pat[s..i];
          if seg.len() > best_lit.len() {
            best_lit = seg;
            best_at_start = s == 0;
          }
          lit_start = None;
        }
        i += 1;
      }
      b'[' => {
        if let Some(s) = lit_start {
          let seg = &pat[s..i];
          if seg.len() > best_lit.len() {
            best_lit = seg;
            best_at_start = s == 0;
          }
          lit_start = None;
        }
        i += 1;
        if i >= pat.len() || matches!(pat[i], b'!' | b'^' | b']') {
          return None;
        }
        let mut closed = false;
        while i < pat.len() {
          let b = pat[i];
          if b == b']' {
            closed = true;
            i += 1;
            break;
          }
          if b >= 128 || matches!(b, b'\\' | b':' | b'[' | b'/') {
            return None;
          }
          i += 1;
        }
        if !closed {
          return None;
        }
      }
      b'\\' => return None,
      _ => {
        if lit_start.is_none() {
          lit_start = Some(i);
        }
        i += 1;
      }
    }
  }
  if let Some(s) = lit_start {
    let seg = &pat[s..];
    if seg.len() > best_lit.len() {
      best_lit = seg;
      best_at_start = s == 0;
    }
  }
  Some((best_lit.into(), best_at_start))
}

fn try_build_fast_ignore(contents: &[String]) -> Option<FastIgnore> {
  let mut exact_base: HashMap<Box<[u8]>, RuleMeta> = HashMap::new();
  let mut exact_rel: HashMap<Box<[u8]>, RuleMeta> = HashMap::new();
  let mut max_rel_len = 0usize;
  let mut simple_ext: HashMap<Box<[u8]>, RuleMeta> = HashMap::new();
  let mut prefixes: Vec<PrefixRule> = Vec::new();
  let mut prefix_first_mask = 0u128;
  let mut suffixes: Vec<SuffixRule> = Vec::new();
  let mut suffix_last_mask = 0u128;
  let mut globs: Vec<GlobRule> = Vec::new();
  let mut idx = 0u32;

  let insert_map =
    |map: &mut HashMap<Box<[u8]>, RuleMeta>, key: &[u8], meta: RuleMeta| {
      if let Some(prev) = map.get(key)
        && meta.dir_only
        && !prev.dir_only
      {
        // A later dir-only rule does not override an earlier any-type rule for
        // files; fall back to `Gitignore` to preserve both.
        return false;
      }
      map.insert(key.into(), meta);
      true
    };

  for text in contents {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    for line in text.lines() {
      if line.is_empty() || line.starts_with('#') {
        continue;
      }
      if line.ends_with(' ') {
        return None;
      }
      let (whitelisted, rest) = if let Some(r) = line.strip_prefix('!') {
        (true, r)
      } else if let Some(r) = line.strip_prefix(r"\#") {
        // Escaped leading `#` matches literal `#`.
        (false, &line[1..1 + 1 + r.len()])
      } else if let Some(r) = line.strip_prefix(r"\!") {
        (false, &line[1..1 + 1 + r.len()])
      } else {
        (false, line)
      };
      if rest.is_empty() || rest.contains('\\') || rest.contains("**") {
        return None;
      }
      let dir_only = rest.ends_with('/');
      let rest = rest.strip_suffix('/').unwrap_or(rest);
      if rest.is_empty() {
        return None;
      }
      let leading_slash = rest.starts_with('/');
      let pat = rest.strip_prefix('/').unwrap_or(rest);
      if pat.is_empty() || pat == "." || pat == ".." {
        return None;
      }
      // In gitignore, a pattern with any `/` (other than a trailing `/`) is
      // anchored relative to the directory of the ignore file.
      let rooted = leading_slash || pat.contains('/');
      let pb = pat.as_bytes();
      let meta = RuleMeta { idx, whitelisted, dir_only };
      idx += 1;

      let has_meta = pb.iter().any(|&b| matches!(b, b'*' | b'?' | b'['));
      if !has_meta {
        if rooted {
          max_rel_len = max_rel_len.max(pb.len());
          if !insert_map(&mut exact_rel, pb, meta) {
            return None;
          }
        } else if !insert_map(&mut exact_base, pb, meta) {
          return None;
        }
        continue;
      }

      if !rooted {
        // `*.ext` (single leading `*`, no other metachars, no extra `.`)
        if let Some(suf) = pb.strip_prefix(b"*")
          && !suf.is_empty()
          && !suf.iter().any(|&b| matches!(b, b'*' | b'?' | b'['))
        {
          if let Some(ext) = suf.strip_prefix(b".")
            && !ext.is_empty()
            && !ext.contains(&b'.')
          {
            if !insert_map(&mut simple_ext, ext, meta) {
              return None;
            }
            continue;
          }
          if let Some(&last) = suf.last()
            && last < 128
          {
            suffix_last_mask |= 1u128 << last;
          }
          suffixes.push(SuffixRule { suffix: suf.into(), meta });
          continue;
        }
        // `prefix*` (single trailing `*`, no other metachars)
        if let Some(pre) = pb.strip_suffix(b"*")
          && !pre.is_empty()
          && !pre.iter().any(|&b| matches!(b, b'*' | b'?' | b'['))
        {
          if let Some(&first) = pre.first()
            && first < 128
          {
            prefix_first_mask |= 1u128 << first;
          }
          prefixes.push(PrefixRule { prefix: pre.into(), meta });
          continue;
        }
      }

      let (req, req_at_start) = validate_glob_and_hint(pb)?;
      globs.push(GlobRule { pat: pb.into(), req, req_at_start, rooted, meta });
    }
  }

  if idx == 0 {
    return None;
  }
  Some(FastIgnore {
    exact_base,
    exact_rel,
    max_rel_len,
    simple_ext,
    prefixes,
    prefix_first_mask,
    suffixes,
    suffix_last_mask,
    globs,
  })
}

enum IgnRules {
  /// Ignore files containing only simple literal rules (`foo`, `/foo`,
  /// `foo/`, `/foo/`): matched directly without hash maps or pools.
  Literals(Box<[LitRule]>),
  /// Lock-free, zero-allocation fast matcher for complex `.gitignore` files.
  Fast(Box<FastIgnore>),
  /// One independent `Gitignore` per worker thread for shallow ignore files
  /// using features outside `FastIgnore` (such as `**`), eliminating pool
  /// contention.
  PerThread(Box<[Gitignore]>),
  /// Single `Gitignore` for deep fallback ignore files.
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
      IgnRules::Fast(fast) => match fast.matched(rel, basename, is_dir) {
        Some(res) => return Some(res),
        None => node = n.parent.as_ref(),
      },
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
    if let Some(fast) = try_build_fast_ignore(&contents) {
      return Some(Arc::new(IgnNode {
        parent,
        rules: IgnRules::Fast(Box::new(fast)),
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

#[cfg(test)]
mod tests {
  use super::try_build_fast_ignore;

  #[test]
  fn fast_ignore_matches_linux_style_rules() {
    let content = "\
# comment
.*
*.o
*.mod.c
*.asn1.[ch]
*.c.[012]*.*
*.o.*
/vmlinux
/include/generated/
/arch/*/include/generated/
!.gitignore
!.clang-format
patches-*
\\#*#
*~
";
    let fast = try_build_fast_ignore(&[content.to_string()]).unwrap();
    // Ignored cases.
    assert_eq!(fast.matched(b"a/foo.o", b"foo.o", false), Some(true));
    assert_eq!(fast.matched(b"a/foo.mod.c", b"foo.mod.c", false), Some(true));
    assert_eq!(fast.matched(b"a/x.asn1.c", b"x.asn1.c", false), Some(true));
    assert_eq!(fast.matched(b"a/x.asn1.h", b"x.asn1.h", false), Some(true));
    assert_eq!(
      fast.matched(b"a/x.c.012r.rtl", b"x.c.012r.rtl", false),
      Some(true)
    );
    assert_eq!(fast.matched(b"a/x.o.d", b"x.o.d", false), Some(true));
    assert_eq!(fast.matched(b"vmlinux", b"vmlinux", false), Some(true));
    assert_eq!(
      fast.matched(b"include/generated", b"generated", true),
      Some(true)
    );
    assert_eq!(
      fast.matched(b"arch/x86/include/generated", b"generated", true),
      Some(true)
    );
    assert_eq!(fast.matched(b".hidden", b".hidden", false), Some(true));
    assert_eq!(fast.matched(b"patches-1", b"patches-1", true), Some(true));
    assert_eq!(fast.matched(b"a/#foo#", b"#foo#", false), Some(true));
    assert_eq!(fast.matched(b"a/foo~", b"foo~", false), Some(true));

    // Whitelisted cases (override earlier `.*`).
    assert_eq!(
      fast.matched(b"a/.gitignore", b".gitignore", false),
      Some(false)
    );
    assert_eq!(
      fast.matched(b".clang-format", b".clang-format", false),
      Some(false)
    );

    // Non-matching cases.
    assert_eq!(fast.matched(b"a/foo.c", b"foo.c", false), None);
    assert_eq!(fast.matched(b"sub/vmlinux", b"vmlinux", false), None);
    assert_eq!(fast.matched(b"include/generated", b"generated", false), None);
    assert_eq!(
      fast.matched(b"arch/x86/kvm/include/generated", b"generated", true),
      None
    );
    assert_eq!(fast.matched(b"a/x.asn1.s", b"x.asn1.s", false), None);
  }
}
