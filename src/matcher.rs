//! Pattern matching and SIMD newline counting.
//!
//! Compiles patterns once into a `Matcher` shared across all workers, with
//! per-thread `MatcherState` (so `regex_automata::meta::Cache` never contends
//! on a shared pool). Simple literals and ASCII case-insensitive literals use
//! dedicated SIMD searchers.

use regex_automata::{
  Input,
  meta::{self, Cache, Regex},
  util::iter::Searcher,
};
use regex_syntax::{
  ParserBuilder,
  hir::{
    Class, ClassBytes, ClassBytesRange, ClassUnicode, ClassUnicodeRange, Hir,
    HirKind, Look,
  },
};

/// A compiled pattern matcher, immutable and shared across all worker threads.
pub(crate) enum Matcher {
  /// Non-empty exact literal containing no newline.
  Literal { finder: Box<memchr::memmem::Finder<'static>>, len: usize },
  /// Non-empty ASCII case-insensitive literal containing no newline and no
  /// characters with non-ASCII Unicode case foldings.
  AsciiIcase(AsciiIcaseFinder),
  /// Non-empty ASCII case-insensitive literal containing `k` or `s` (which
  /// also fold to U+212A / U+017F in Unicode). Uses the SIMD ASCII finder
  /// whenever the buffer lacks those UTF-8 sequences, and falls back to `re`.
  AsciiIcaseUnicode {
    icase: AsciiIcaseFinder,
    re: Regex,
    has_s: bool,
    has_k: bool,
  },
  /// Non-empty exact or ASCII case-insensitive literal with line (`^`/`$`)
  /// and/or word (`\b`) boundary anchors.
  AnchoredLiteral(Box<AnchoredLiteralMatcher>),
  /// Non-empty exact literal followed by simple deterministic character-class
  /// steps (e.g. `struct\s\w+`, `fn \w+`). Searches with `memmem` and checks
  /// ASCII classes inline, falling back to `re` on non-ASCII bytes.
  LiteralPrefix(Box<LiteralPrefixMatcher>),
  /// General regex with newlines stripped from its HIR so matches never cross
  /// a line break, plus an optional ASCII-intersected regex for pure-ASCII
  /// buffers.
  Regex { re: Regex, ascii_re: Option<Regex>, can_match_empty: bool },
}

/// A [`Matcher`] resolved for a specific buffer.
#[derive(Clone, Copy)]
pub(crate) enum BufMatcher<'a> {
  Literal { finder: &'a memchr::memmem::Finder<'static>, len: usize },
  AsciiIcase(&'a AsciiIcaseFinder),
  AnchoredLiteral(&'a AnchoredLiteralMatcher),
  LiteralPrefix(&'a LiteralPrefixMatcher),
  Regex { re: &'a Regex, can_match_empty: bool, use_ascii: bool },
}

/// Per-thread mutable scratch state for a [`Matcher`].
pub(crate) struct MatcherState {
  cache: Option<Cache>,
  ascii_cache: Option<Cache>,
}

impl Matcher {
  /// Compiles `pattern` with rip's line-oriented multi-line semantics.
  pub(crate) fn new(pattern: &str, icase: bool) -> Result<Self, String> {
    let hir = ParserBuilder::new()
      .utf8(false)
      .multi_line(true)
      .case_insensitive(icase)
      .build()
      .parse(pattern)
      .map_err(|e| e.to_string())?;
    let hir = strip_newlines(hir);

    if let Some(lit) = extract_literal(&hir) {
      let len = lit.len();
      let finder = Box::new(memchr::memmem::Finder::new(&lit).into_owned());
      return Ok(Self::Literal { finder, len });
    }
    let icase_info = extract_ascii_icase(&hir);
    if let Some((lower, mask, false, false)) = icase_info {
      return Ok(Self::AsciiIcase(AsciiIcaseFinder::new(lower, mask)));
    }

    let can_match_empty = hir.properties().minimum_len() == Some(0);
    let build_meta = |h: &Hir| -> Result<Regex, String> {
      meta::Builder::new()
        .configure(
          meta::Config::new()
            .utf8_empty(false)
            .nfa_size_limit(Some(100 << 20))
            .hybrid_cache_capacity(1000 << 20),
        )
        .build_from_hir(h)
        .map_err(|e| e.to_string())
    };
    let re = build_meta(&hir)?;

    if let Some((lower, mask, has_s, has_k)) = icase_info {
      return Ok(Self::AsciiIcaseUnicode {
        icase: AsciiIcaseFinder::new(lower, mask),
        re,
        has_s,
        has_k,
      });
    }
    if let Some(anchored) = extract_anchored_literal(&hir, &re) {
      return Ok(Self::AnchoredLiteral(Box::new(anchored)));
    }
    if let Some((prefix, steps)) = extract_literal_prefix(&hir) {
      let prefix_len = prefix.len();
      let finder = memchr::memmem::Finder::new(&prefix).into_owned();
      return Ok(Self::LiteralPrefix(Box::new(LiteralPrefixMatcher {
        finder,
        prefix_len,
        steps,
        re,
      })));
    }

    let ascii_re = if has_unicode_features(&hir) {
      let ascii_hir = intersect_ascii(&hir);
      build_meta(&ascii_hir).ok()
    } else {
      None
    };
    Ok(Self::Regex { re, ascii_re, can_match_empty })
  }

  /// Creates the per-thread state used when searching with this matcher.
  pub(crate) fn create_state(&self) -> MatcherState {
    match self {
      Self::Literal { .. } | Self::AsciiIcase(_) => {
        MatcherState { cache: None, ascii_cache: None }
      }
      Self::AsciiIcaseUnicode { re, .. } => {
        MatcherState { cache: Some(re.create_cache()), ascii_cache: None }
      }
      Self::AnchoredLiteral(al) => {
        MatcherState { cache: Some(al.re.create_cache()), ascii_cache: None }
      }
      Self::LiteralPrefix(lp) => {
        MatcherState { cache: Some(lp.re.create_cache()), ascii_cache: None }
      }
      Self::Regex { re, ascii_re, .. } => MatcherState {
        cache: Some(re.create_cache()),
        ascii_cache: ascii_re.as_ref().map(Regex::create_cache),
      },
    }
  }

  /// Resolves the fastest exact matcher for `buf`.
  #[inline]
  pub(crate) fn for_buf(&self, buf: &[u8]) -> BufMatcher<'_> {
    match self {
      Self::Literal { finder, len } => {
        BufMatcher::Literal { finder, len: *len }
      }
      Self::AsciiIcase(icase) => BufMatcher::AsciiIcase(icase),
      Self::AsciiIcaseUnicode { icase, re, has_s, has_k } => {
        // U+017F (long s) = \xc5\xbf, U+212A (Kelvin) = \xe2\x84\xaa.
        let needs_unicode = (*has_s
          && memchr::memmem::find(buf, b"\xc5\xbf").is_some())
          || (*has_k && memchr::memmem::find(buf, b"\xe2\x84\xaa").is_some());
        if !needs_unicode {
          BufMatcher::AsciiIcase(icase)
        } else {
          BufMatcher::Regex { re, can_match_empty: false, use_ascii: false }
        }
      }
      Self::AnchoredLiteral(al) => {
        let needs_unicode = (al.has_s
          && memchr::memmem::find(buf, b"\xc5\xbf").is_some())
          || (al.has_k && memchr::memmem::find(buf, b"\xe2\x84\xaa").is_some());
        if !needs_unicode {
          BufMatcher::AnchoredLiteral(al)
        } else {
          BufMatcher::Regex {
            re: &al.re,
            can_match_empty: false,
            use_ascii: false,
          }
        }
      }
      Self::LiteralPrefix(lp) => BufMatcher::LiteralPrefix(lp),
      Self::Regex { re, ascii_re, can_match_empty } => {
        if let Some(are) = ascii_re
          && buf.is_ascii()
        {
          BufMatcher::Regex {
            re: are,
            can_match_empty: *can_match_empty,
            use_ascii: true,
          }
        } else {
          BufMatcher::Regex {
            re,
            can_match_empty: *can_match_empty,
            use_ascii: false,
          }
        }
      }
    }
  }

  /// Invokes `f(start, end)` for every non-overlapping match in `line`.
  #[inline]
  pub(crate) fn find_all_in_line(
    &self,
    st: &mut MatcherState,
    line: &[u8],
    f: impl FnMut(usize, usize),
  ) {
    self.for_buf(line).find_all_in_line(st, line, f);
  }
}

impl BufMatcher<'_> {
  /// Whether this matcher can match an empty slice.
  #[inline]
  pub(crate) fn can_match_empty(&self) -> bool {
    match self {
      Self::Literal { .. }
      | Self::AsciiIcase(_)
      | Self::AnchoredLiteral(_)
      | Self::LiteralPrefix(_) => false,
      Self::Regex { can_match_empty, .. } => *can_match_empty,
    }
  }

  /// Returns `true` if `buf` contains at least one match (only valid when
  /// `!self.can_match_empty()`).
  #[inline]
  pub(crate) fn is_match(&self, st: &mut MatcherState, buf: &[u8]) -> bool {
    match self {
      Self::Literal { finder, .. } => finder.find(buf).is_some(),
      Self::AsciiIcase(f) => f.find(buf).is_some(),
      Self::AnchoredLiteral(al) => al.find_at(st, buf, 0).is_some(),
      Self::LiteralPrefix(lp) => lp.find_at(st, buf, 0).is_some(),
      Self::Regex { re, use_ascii, .. } => {
        let cache = select_cache(st, *use_ascii);
        re.is_match_with(cache, &Input::new(buf))
      }
    }
  }

  /// Finds the next match in `buf` starting at or after `pos`, returning
  /// `(start, end)` relative to `buf`.
  #[inline]
  pub(crate) fn find_at(
    &self,
    st: &mut MatcherState,
    buf: &[u8],
    pos: usize,
  ) -> Option<(usize, usize)> {
    match self {
      Self::Literal { finder, len } => {
        finder.find(&buf[pos..]).map(|i| (pos + i, pos + i + *len))
      }
      Self::AsciiIcase(f) => {
        f.find(&buf[pos..]).map(|i| (pos + i, pos + i + f.len()))
      }
      Self::AnchoredLiteral(al) => al.find_at(st, buf, pos),
      Self::LiteralPrefix(lp) => lp.find_at(st, buf, pos),
      Self::Regex { re, use_ascii, .. } => {
        let cache = select_cache(st, *use_ascii);
        let input = Input::new(buf).span(pos..buf.len());
        re.search_with(cache, &input).map(|m| (m.start(), m.end()))
      }
    }
  }

  /// Finds the end offset of the next match in `buf` starting at or after
  /// `pos` using forward-only search. Valid when `!self.can_match_empty()`.
  #[inline]
  pub(crate) fn find_end_at(
    &self,
    st: &mut MatcherState,
    buf: &[u8],
    pos: usize,
  ) -> Option<usize> {
    match self {
      Self::Literal { finder, len } => {
        finder.find(&buf[pos..]).map(|i| pos + i + *len)
      }
      Self::AsciiIcase(f) => f.find(&buf[pos..]).map(|i| pos + i + f.len()),
      Self::AnchoredLiteral(al) => al.find_at(st, buf, pos).map(|(_, end)| end),
      Self::LiteralPrefix(lp) => lp.find_at(st, buf, pos).map(|(_, end)| end),
      Self::Regex { re, use_ascii, .. } => {
        let cache = select_cache(st, *use_ascii);
        let input = Input::new(buf).span(pos..buf.len());
        re.search_half_with(cache, &input).map(|m| m.offset())
      }
    }
  }

  /// Invokes `f(start, end)` for every non-overlapping match in `line`.
  #[inline]
  pub(crate) fn find_all_in_line(
    &self,
    st: &mut MatcherState,
    line: &[u8],
    mut f: impl FnMut(usize, usize),
  ) {
    match self {
      Self::Literal { finder, len } => {
        for start in finder.find_iter(line) {
          f(start, start + *len);
        }
      }
      Self::AsciiIcase(ic) => {
        let n = ic.len();
        let mut at = 0;
        while at + n <= line.len() {
          let Some(rel) = ic.find(&line[at..]) else { break };
          let start = at + rel;
          let end = start + n;
          f(start, end);
          at = end;
        }
      }
      Self::AnchoredLiteral(al) => {
        let mut at = 0;
        while at < line.len() {
          let Some((s, e)) = al.find_at(st, line, at) else { break };
          f(s, e);
          at = e;
        }
      }
      Self::LiteralPrefix(lp) => {
        let mut at = 0;
        while at < line.len() {
          let Some((s, e)) = lp.find_at(st, line, at) else { break };
          f(s, e);
          at = e;
        }
      }
      Self::Regex { re, can_match_empty, use_ascii } => {
        let cache = select_cache(st, *use_ascii);
        if !can_match_empty {
          let mut at = 0;
          while at < line.len() {
            let input = Input::new(line).span(at..line.len());
            let Some(m) = re.search_with(cache, &input) else { break };
            f(m.start(), m.end());
            at = m.end();
          }
        } else {
          let mut it = Searcher::new(Input::new(line));
          while let Some(m) =
            it.advance(|input| Ok(re.search_with(cache, input)))
          {
            f(m.start(), m.end());
          }
        }
      }
    }
  }

  /// Counts all non-overlapping matches in `line`.
  #[inline]
  pub(crate) fn count_in_line(
    &self,
    st: &mut MatcherState,
    line: &[u8],
  ) -> u64 {
    let mut n = 0u64;
    self.find_all_in_line(st, line, |_, _| n += 1);
    n
  }
}

#[inline]
fn select_cache(st: &mut MatcherState, use_ascii: bool) -> &mut Cache {
  if use_ascii {
    st.ascii_cache.as_mut().expect("ascii regex matcher state")
  } else {
    st.cache.as_mut().expect("regex matcher state")
  }
}

#[derive(Clone, Copy)]
struct AsciiStep {
  /// Bitmask for ASCII bytes `0..128`.
  ascii: u128,
  /// Minimum occurrences (`0` or `1`).
  min: u8,
  /// Whether `+` / `*` (unbounded greedy) vs single / `?`.
  unbounded: bool,
}

enum Verify {
  Match(usize),
  NoMatch,
  Fallback,
}

// Allocated once at startup inside `Box<AnchoredLiteralMatcher>`; keeping the
// `Finder` inline avoids an extra indirection in the search loop.
#[allow(clippy::large_enum_variant)]
enum AnchoredInner {
  Exact { finder: memchr::memmem::Finder<'static>, len: usize },
  Icase(AsciiIcaseFinder),
}

/// Fast matcher for exact or ASCII case-insensitive literals with line
/// (`^`/`$`) and/or word (`\b`) anchors (`-w foo`, `-w -i error`, `^static `,
/// `foo$`, `^foo$`).
pub(crate) struct AnchoredLiteralMatcher {
  inner: AnchoredInner,
  line_start: bool,
  line_end: bool,
  word_start: bool,
  word_end: bool,
  starts_word: bool,
  ends_word: bool,
  has_s: bool,
  has_k: bool,
  re: Regex,
}

#[inline]
fn is_ascii_word(b: u8) -> bool {
  b.is_ascii_alphanumeric() || b == b'_'
}

impl AnchoredLiteralMatcher {
  #[inline]
  fn len(&self) -> usize {
    match &self.inner {
      AnchoredInner::Exact { len, .. } => *len,
      AnchoredInner::Icase(f) => f.len(),
    }
  }

  #[inline]
  fn find_inner(&self, haystack: &[u8]) -> Option<usize> {
    match &self.inner {
      AnchoredInner::Exact { finder, .. } => finder.find(haystack),
      AnchoredInner::Icase(f) => f.find(haystack),
    }
  }

  #[inline]
  fn check_bounds(&self, buf: &[u8], cand: usize, end: usize) -> Verify {
    if self.line_start && cand > 0 && buf[cand - 1] != b'\n' {
      return Verify::NoMatch;
    }
    if self.line_end && end < buf.len() && buf[end] != b'\n' {
      return Verify::NoMatch;
    }
    if self.word_start {
      if cand > 0 {
        let b = buf[cand - 1];
        if b >= 0x80 {
          return Verify::Fallback;
        }
        if is_ascii_word(b) == self.starts_word {
          return Verify::NoMatch;
        }
      } else if !self.starts_word {
        return Verify::NoMatch;
      }
    }
    if self.word_end {
      if end < buf.len() {
        let b = buf[end];
        if b >= 0x80 {
          return Verify::Fallback;
        }
        if is_ascii_word(b) == self.ends_word {
          return Verify::NoMatch;
        }
      } else if !self.ends_word {
        return Verify::NoMatch;
      }
    }
    Verify::Match(end)
  }

  #[inline]
  fn find_at(
    &self,
    st: &mut MatcherState,
    buf: &[u8],
    mut pos: usize,
  ) -> Option<(usize, usize)> {
    let n = self.len();
    while pos + n <= buf.len() {
      let rel = self.find_inner(&buf[pos..])?;
      let cand = pos + rel;
      let end = cand + n;
      match self.check_bounds(buf, cand, end) {
        Verify::Match(e) => return Some((cand, e)),
        Verify::NoMatch => pos = cand + 1,
        Verify::Fallback => {
          let cache = st.cache.as_mut().expect("regex matcher state");
          let input = Input::new(buf).span(cand..buf.len());
          return self
            .re
            .search_with(cache, &input)
            .map(|m| (m.start(), m.end()));
        }
      }
    }
    None
  }
}

/// Fast matcher for `<literal> + <simple deterministic class steps>`.
pub(crate) struct LiteralPrefixMatcher {
  finder: memchr::memmem::Finder<'static>,
  prefix_len: usize,
  steps: Vec<AsciiStep>,
  re: Regex,
}

impl LiteralPrefixMatcher {
  #[inline]
  fn verify_at(&self, buf: &[u8], cand: usize) -> Verify {
    let len = buf.len();
    let mut p = cand + self.prefix_len;
    for step in &self.steps {
      if step.unbounded {
        let start_p = p;
        while p < len {
          let b = buf[p];
          if b >= 0x80 {
            return Verify::Fallback;
          }
          if (step.ascii & (1u128 << b)) == 0 {
            break;
          }
          p += 1;
        }
        if p - start_p < step.min as usize {
          return Verify::NoMatch;
        }
      } else if p < len {
        let b = buf[p];
        if b >= 0x80 {
          return Verify::Fallback;
        }
        if (step.ascii & (1u128 << b)) != 0 {
          p += 1;
        } else if step.min > 0 {
          return Verify::NoMatch;
        }
      } else if step.min > 0 {
        return Verify::NoMatch;
      }
    }
    Verify::Match(p)
  }

  #[inline]
  fn find_at(
    &self,
    st: &mut MatcherState,
    buf: &[u8],
    mut pos: usize,
  ) -> Option<(usize, usize)> {
    while pos + self.prefix_len <= buf.len() {
      let rel = self.finder.find(&buf[pos..])?;
      let cand = pos + rel;
      match self.verify_at(buf, cand) {
        Verify::Match(end) => return Some((cand, end)),
        Verify::NoMatch => pos = cand + 1,
        Verify::Fallback => {
          let cache = st.cache.as_mut().expect("regex matcher state");
          let input = Input::new(buf).span(cand..buf.len());
          return self
            .re
            .search_with(cache, &input)
            .map(|m| (m.start(), m.end()));
        }
      }
    }
    None
  }
}

/// Removes `'\n'` / `b'\n'` from every character class and turns any literal
/// containing `b'\n'` into `Hir::fail()`. Since rip matches single lines,
/// this prevents the regex engine from ever matching across a newline.
fn strip_newlines(hir: Hir) -> Hir {
  match hir.into_kind() {
    HirKind::Empty => Hir::empty(),
    HirKind::Literal(lit) => {
      if lit.0.contains(&b'\n') {
        Hir::fail()
      } else {
        Hir::literal(lit.0)
      }
    }
    HirKind::Class(Class::Unicode(mut cls)) => {
      cls.difference(&ClassUnicode::new([ClassUnicodeRange::new('\n', '\n')]));
      Hir::class(Class::Unicode(cls))
    }
    HirKind::Class(Class::Bytes(mut cls)) => {
      cls.difference(&ClassBytes::new([ClassBytesRange::new(b'\n', b'\n')]));
      Hir::class(Class::Bytes(cls))
    }
    HirKind::Look(look) => Hir::look(look),
    HirKind::Repetition(mut rep) => {
      rep.sub = Box::new(strip_newlines(*rep.sub));
      Hir::repetition(rep)
    }
    HirKind::Capture(mut cap) => {
      cap.sub = Box::new(strip_newlines(*cap.sub));
      Hir::capture(cap)
    }
    HirKind::Concat(subs) => {
      Hir::concat(subs.into_iter().map(strip_newlines).collect())
    }
    HirKind::Alternation(subs) => {
      Hir::alternation(subs.into_iter().map(strip_newlines).collect())
    }
  }
}

/// Extracts a non-empty exact literal (without newlines) if `hir` is one.
fn extract_literal(hir: &Hir) -> Option<Vec<u8>> {
  match hir.kind() {
    HirKind::Literal(lit) if !lit.0.is_empty() && !lit.0.contains(&b'\n') => {
      Some(lit.0.to_vec())
    }
    _ => None,
  }
}

/// Extracts an anchored exact or ASCII case-insensitive literal (`^foo`,
/// `foo$`, `-w foo`, `-w -i error`, `^foo$`).
fn extract_anchored_literal(
  hir: &Hir,
  re: &Regex,
) -> Option<AnchoredLiteralMatcher> {
  let HirKind::Concat(subs) = hir.kind() else { return None };
  if subs.len() < 2 {
    return None;
  }
  let mut lo = 0;
  let mut hi = subs.len();
  let (mut line_start, mut line_end) = (false, false);
  let (mut word_start, mut word_end) = (false, false);

  while lo < hi {
    match subs[lo].kind() {
      HirKind::Look(Look::StartLF) => line_start = true,
      HirKind::Look(Look::WordUnicode | Look::WordAscii) => word_start = true,
      _ => break,
    }
    lo += 1;
  }
  while hi > lo {
    match subs[hi - 1].kind() {
      HirKind::Look(Look::EndLF) => line_end = true,
      HirKind::Look(Look::WordUnicode | Look::WordAscii) => word_end = true,
      _ => break,
    }
    hi -= 1;
  }
  if lo >= hi || !(line_start || line_end || word_start || word_end) {
    return None;
  }

  let mid = if hi - lo == 1 {
    let mut h = &subs[lo];
    while let HirKind::Capture(c) = h.kind() {
      h = &c.sub;
    }
    h.clone()
  } else {
    Hir::concat(subs[lo..hi].to_vec())
  };

  let (inner, first_b, last_b, has_s, has_k) = if let Some(lit) =
    extract_literal(&mid)
  {
    let first_b = lit[0];
    let last_b = lit[lit.len() - 1];
    let len = lit.len();
    let finder = memchr::memmem::Finder::new(&lit).into_owned();
    (AnchoredInner::Exact { finder, len }, first_b, last_b, false, false)
  } else if let Some((lower, mask, has_s, has_k)) = extract_ascii_icase(&mid) {
    let first_b = lower[0];
    let last_b = lower[lower.len() - 1];
    (
      AnchoredInner::Icase(AsciiIcaseFinder::new(lower, mask)),
      first_b,
      last_b,
      has_s,
      has_k,
    )
  } else {
    return None;
  };

  if (word_start && first_b >= 0x80) || (word_end && last_b >= 0x80) {
    return None;
  }
  Some(AnchoredLiteralMatcher {
    inner,
    line_start,
    line_end,
    word_start,
    word_end,
    starts_word: is_ascii_word(first_b),
    ends_word: is_ascii_word(last_b),
    has_s,
    has_k,
    re: re.clone(),
  })
}

/// Extracts `(lower, mask, has_s, has_k)` if `hir` is a non-empty sequence of
/// exact ASCII bytes and ASCII letter case-folding classes. `has_s` / `has_k`
/// are set when `s` (U+017F) or `k` (U+212A) appear in Unicode mode.
fn extract_ascii_icase(hir: &Hir) -> Option<(Vec<u8>, Vec<u8>, bool, bool)> {
  let mut lower = Vec::new();
  let mut mask = Vec::new();
  let mut has_alpha = false;
  let mut has_s = false;
  let mut has_k = false;
  let mut push_piece = |h: &Hir| -> bool {
    match h.kind() {
      HirKind::Literal(lit) => {
        if lit.0.contains(&b'\n') {
          return false;
        }
        lower.extend_from_slice(&lit.0);
        mask.resize(lower.len(), 0);
        true
      }
      HirKind::Class(Class::Unicode(cls)) => {
        let ranges = cls.ranges();
        if ranges.len() == 2
          && ranges[0].start() == ranges[0].end()
          && ranges[1].start() == ranges[1].end()
        {
          let a = ranges[0].start();
          let b = ranges[1].start();
          if a.is_ascii_uppercase() && b == a.to_ascii_lowercase() {
            lower.push(b as u8);
            mask.push(0x20);
            has_alpha = true;
            return true;
          }
        }
        if ranges.len() == 3
          && ranges[0].start() == ranges[0].end()
          && ranges[1].start() == ranges[1].end()
          && ranges[2].start() == ranges[2].end()
        {
          let (a, b, c) =
            (ranges[0].start(), ranges[1].start(), ranges[2].start());
          if a == 'S' && b == 's' && c == '\u{017f}' {
            lower.push(b's');
            mask.push(0x20);
            has_alpha = true;
            has_s = true;
            return true;
          }
          if a == 'K' && b == 'k' && c == '\u{212a}' {
            lower.push(b'k');
            mask.push(0x20);
            has_alpha = true;
            has_k = true;
            return true;
          }
        }
        false
      }
      HirKind::Class(Class::Bytes(cls)) => {
        let ranges = cls.ranges();
        if ranges.len() == 2
          && ranges[0].start() == ranges[0].end()
          && ranges[1].start() == ranges[1].end()
        {
          let a = ranges[0].start();
          let b = ranges[1].start();
          if a.is_ascii_uppercase() && b == a + 32 {
            lower.push(b);
            mask.push(0x20);
            has_alpha = true;
            return true;
          }
        }
        false
      }
      _ => false,
    }
  };

  match hir.kind() {
    HirKind::Concat(subs) => {
      for s in subs {
        if !push_piece(s) {
          return None;
        }
      }
    }
    _ => {
      if !push_piece(hir) {
        return None;
      }
    }
  }
  if lower.is_empty() || !has_alpha {
    return None;
  }
  Some((lower, mask, has_s, has_k))
}

/// Converts the ASCII subset of a character class into a 128-bit mask.
fn class_ascii_mask(cls: &Class) -> u128 {
  let mut mask = 0u128;
  match cls {
    Class::Unicode(u) => {
      for r in u.ranges() {
        let s = r.start() as u32;
        if s >= 128 {
          break;
        }
        let e = (r.end() as u32).min(127);
        for b in s..=e {
          mask |= 1u128 << b;
        }
      }
    }
    Class::Bytes(bs) => {
      for r in bs.ranges() {
        let s = r.start();
        if s >= 128 {
          break;
        }
        let e = r.end().min(127);
        for b in s..=e {
          mask |= 1u128 << b;
        }
      }
    }
  }
  mask
}

/// Extracts `(prefix, steps)` when `hir` is `<literal> + <1..=4 deterministic
/// class steps>` (such as `struct\s\w+`, `fn \w+`, `class\s+\w+`).
fn extract_literal_prefix(hir: &Hir) -> Option<(Vec<u8>, Vec<AsciiStep>)> {
  let HirKind::Concat(subs) = hir.kind() else { return None };
  if subs.len() < 2 || subs.len() > 5 {
    return None;
  }
  let HirKind::Literal(lit) = subs[0].kind() else { return None };
  if lit.0.is_empty() || lit.0.contains(&b'\n') {
    return None;
  }
  let mut steps = Vec::with_capacity(subs.len() - 1);
  for sub in &subs[1..] {
    let step = match sub.kind() {
      HirKind::Class(cls) => {
        AsciiStep { ascii: class_ascii_mask(cls), min: 1, unbounded: false }
      }
      HirKind::Repetition(rep) if rep.greedy => {
        let HirKind::Class(cls) = rep.sub.kind() else { return None };
        let ascii = class_ascii_mask(cls);
        match (rep.min, rep.max) {
          (1, None) => AsciiStep { ascii, min: 1, unbounded: true },
          (0, None) => AsciiStep { ascii, min: 0, unbounded: true },
          (0, Some(1)) => AsciiStep { ascii, min: 0, unbounded: false },
          (1, Some(1)) => AsciiStep { ascii, min: 1, unbounded: false },
          _ => return None,
        }
      }
      _ => return None,
    };
    steps.push(step);
  }
  // Ensure greedy matching needs no backtracking: any non-final variable-length
  // step must be disjoint from the next (required) step.
  for i in 0..steps.len().saturating_sub(1) {
    let variable = steps[i].unbounded || steps[i].min == 0;
    if variable
      && (steps[i + 1].min == 0 || (steps[i].ascii & steps[i + 1].ascii) != 0)
    {
      return None;
    }
  }
  Some((lit.0.to_vec(), steps))
}

/// Whether `hir` contains any non-ASCII Unicode classes or Unicode word
/// boundaries that simplify when searching pure-ASCII buffers.
fn has_unicode_features(hir: &Hir) -> bool {
  match hir.kind() {
    HirKind::Empty | HirKind::Literal(_) => false,
    HirKind::Class(Class::Bytes(_)) => false,
    HirKind::Class(Class::Unicode(u)) => {
      u.ranges().iter().any(|r| (r.end() as u32) >= 128)
    }
    HirKind::Look(look) => matches!(
      look,
      Look::WordUnicode
        | Look::WordUnicodeNegate
        | Look::WordStartUnicode
        | Look::WordEndUnicode
        | Look::WordStartHalfUnicode
        | Look::WordEndHalfUnicode
    ),
    HirKind::Repetition(rep) => has_unicode_features(&rep.sub),
    HirKind::Capture(cap) => has_unicode_features(&cap.sub),
    HirKind::Concat(subs) | HirKind::Alternation(subs) => {
      subs.iter().any(has_unicode_features)
    }
  }
}

/// Intersects `hir` with ASCII bytes (`0x00..=0x7F`), turning Unicode classes
/// and word boundaries into 1-byte ASCII equivalents. Exact on pure-ASCII
/// buffers.
fn intersect_ascii(hir: &Hir) -> Hir {
  match hir.kind() {
    HirKind::Empty => Hir::empty(),
    HirKind::Literal(lit) => {
      if lit.0.is_ascii() {
        Hir::literal(lit.0.clone())
      } else {
        Hir::fail()
      }
    }
    HirKind::Class(Class::Bytes(bs)) => {
      let mut out = ClassBytes::empty();
      for r in bs.ranges() {
        if r.start() < 128 {
          out.push(ClassBytesRange::new(r.start(), r.end().min(127)));
        }
      }
      Hir::class(Class::Bytes(out))
    }
    HirKind::Class(Class::Unicode(u)) => {
      let mut out = ClassBytes::empty();
      for r in u.ranges() {
        let s = r.start() as u32;
        if s < 128 {
          let e = (r.end() as u32).min(127);
          out.push(ClassBytesRange::new(s as u8, e as u8));
        }
      }
      Hir::class(Class::Bytes(out))
    }
    HirKind::Look(look) => Hir::look(match look {
      Look::WordUnicode => Look::WordAscii,
      Look::WordUnicodeNegate => Look::WordAsciiNegate,
      Look::WordStartUnicode => Look::WordStartAscii,
      Look::WordEndUnicode => Look::WordEndAscii,
      Look::WordStartHalfUnicode => Look::WordStartHalfAscii,
      Look::WordEndHalfUnicode => Look::WordEndHalfAscii,
      other => *other,
    }),
    HirKind::Repetition(rep) => {
      let mut r = rep.clone();
      r.sub = Box::new(intersect_ascii(&rep.sub));
      Hir::repetition(r)
    }
    HirKind::Capture(cap) => {
      let mut c = cap.clone();
      c.sub = Box::new(intersect_ascii(&cap.sub));
      Hir::capture(c)
    }
    HirKind::Concat(subs) => {
      Hir::concat(subs.iter().map(intersect_ascii).collect())
    }
    HirKind::Alternation(subs) => {
      Hir::alternation(subs.iter().map(intersect_ascii).collect())
    }
  }
}

/// Approximate English/source-code byte frequency rank (smaller = rarer).
fn byte_rarity(b: u8, ci: bool) -> u8 {
  // Lowercase English/code frequency order: space, e, t, a, o, i, n, s, r, ...
  let base: u8 = match b {
    b' ' | b'\t' | b'\n' => 250,
    b'e' => 240,
    b't' => 235,
    b'a' => 230,
    b'o' => 225,
    b'i' => 220,
    b'n' => 215,
    b's' => 210,
    b'r' => 205,
    b'h' => 195,
    b'l' => 190,
    b'd' => 185,
    b'c' => 180,
    b'u' => 175,
    b'm' => 170,
    b'f' => 165,
    b'p' => 160,
    b'g' => 155,
    b'w' => 150,
    b'y' => 145,
    b'b' => 140,
    b'v' => 130,
    b'k' => 120,
    b'x' => 100,
    b'j' => 90,
    b'q' => 85,
    b'z' => 80,
    b'_' | b'.' | b',' | b';' | b'(' | b')' => 160,
    b'0'..=b'9' => 135,
    _ => 70,
  };
  // Case-insensitive letters match two byte values, so penalize slightly vs
  // an exact non-letter byte of similar frequency.
  if ci { base.saturating_add(5) } else { base }
}

/// SIMD two-byte rare-pair finder for ASCII case-insensitive literals.
///
/// For any ASCII letter `c` (`b'a'..=b'z'`), `(x | 0x20) == c` holds if and
/// only if `x == c` or `x == c - 32`. Non-letter bytes use mask `0x00` for
/// exact comparison.
pub(crate) struct AsciiIcaseFinder {
  lower: Vec<u8>,
  mask: Vec<u8>,
  rare1: usize,
  rare2: usize,
}

impl AsciiIcaseFinder {
  fn new(lower: Vec<u8>, mask: Vec<u8>) -> Self {
    let mut best1 = 0;
    let mut rank1 = u8::MAX;
    for i in 0..lower.len() {
      let r = byte_rarity(lower[i], mask[i] != 0);
      if r < rank1 {
        rank1 = r;
        best1 = i;
      }
    }
    let mut best2 = if best1 == 0 && lower.len() > 1 { 1 } else { 0 };
    let mut rank2 = u8::MAX;
    for i in 0..lower.len() {
      if i == best1 {
        continue;
      }
      // Prefer a different byte value from `best1` so the two checks are
      // independent even on repeated characters (e.g., "error").
      let r = byte_rarity(lower[i], mask[i] != 0)
        .saturating_add(if lower[i] == lower[best1] { 30 } else { 0 });
      if r < rank2 {
        rank2 = r;
        best2 = i;
      }
    }
    Self { lower, mask, rare1: best1, rare2: best2 }
  }

  #[inline]
  pub(crate) fn len(&self) -> usize {
    self.lower.len()
  }

  #[inline]
  fn verify(&self, haystack: &[u8], pos: usize) -> bool {
    let slice = &haystack[pos..pos + self.lower.len()];
    for i in 0..self.lower.len() {
      if (slice[i] | self.mask[i]) != self.lower[i] {
        return false;
      }
    }
    true
  }

  #[inline]
  pub(crate) fn find(&self, haystack: &[u8]) -> Option<usize> {
    let n = self.lower.len();
    if haystack.len() < n {
      return None;
    }
    if n == 1 {
      let b = self.lower[0];
      return if self.mask[0] != 0 {
        memchr::memchr2(b, b ^ 0x20, haystack)
      } else {
        memchr::memchr(b, haystack)
      };
    }

    #[cfg(target_arch = "aarch64")]
    {
      if haystack.len() >= n + 15 {
        // SAFETY: NEON is always available on aarch64.
        return unsafe { self.find_neon(haystack) };
      }
    }

    #[cfg(target_arch = "x86_64")]
    {
      if haystack.len() >= n + 31 && std::arch::is_x86_feature_detected!("avx2")
      {
        // SAFETY: AVX2 availability verified above.
        return unsafe { self.find_avx2(haystack) };
      }
      if haystack.len() >= n + 15 {
        // SAFETY: SSE2 is always available on x86_64.
        return unsafe { self.find_sse2(haystack) };
      }
    }

    #[cfg(all(target_arch = "wasm32", target_feature = "simd128"))]
    {
      if haystack.len() >= n + 15 {
        // SAFETY: `simd128` target feature is enabled at compile time.
        return unsafe { self.find_simd128(haystack) };
      }
    }

    self.find_scalar(haystack, 0)
  }

  fn find_scalar(&self, haystack: &[u8], mut start: usize) -> Option<usize> {
    let n = self.lower.len();
    let max_start = haystack.len().checked_sub(n)?;
    let r1 = self.rare1;
    let b1 = self.lower[r1];
    let ci1 = self.mask[r1] != 0;
    let r2 = self.rare2;
    let b2 = self.lower[r2];
    let m2 = self.mask[r2];
    while start <= max_start {
      let sub = &haystack[start + r1..=max_start + r1];
      let rel = if ci1 {
        memchr::memchr2(b1, b1 ^ 0x20, sub)?
      } else {
        memchr::memchr(b1, sub)?
      };
      let cand = start + rel;
      if (haystack[cand + r2] | m2) == b2 && self.verify(haystack, cand) {
        return Some(cand);
      }
      start = cand + 1;
    }
    None
  }

  #[cfg(target_arch = "aarch64")]
  unsafe fn find_neon(&self, haystack: &[u8]) -> Option<usize> {
    use std::arch::aarch64::*;
    let n = self.lower.len();
    let end = haystack.len() - n + 1;
    let ptr = haystack.as_ptr();
    let r1 = self.rare1;
    let r2 = self.rare2;

    unsafe {
      let v_lo1 = vdupq_n_u8(self.lower[r1]);
      let v_m1 = vdupq_n_u8(self.mask[r1]);
      let v_lo2 = vdupq_n_u8(self.lower[r2]);
      let v_m2 = vdupq_n_u8(self.mask[r2]);
      // Bit weights to compact 16 lane matches into a 16-bit mask.
      const BITS: [u8; 16] =
        [1, 2, 4, 8, 16, 32, 64, 128, 1, 2, 4, 8, 16, 32, 64, 128];
      let v_bits = vld1q_u8(BITS.as_ptr());

      let mut i = 0usize;
      while i + 16 <= end {
        let a = vorrq_u8(vld1q_u8(ptr.add(i + r1)), v_m1);
        let b = vorrq_u8(vld1q_u8(ptr.add(i + r2)), v_m2);
        let eq = vandq_u8(vceqq_u8(a, v_lo1), vceqq_u8(b, v_lo2));
        if vmaxvq_u8(eq) != 0 {
          let masked = vandq_u8(eq, v_bits);
          let lo = vaddv_u8(vget_low_u8(masked)) as u32;
          let hi = vaddv_u8(vget_high_u8(masked)) as u32;
          let mut bits = lo | (hi << 8);
          while bits != 0 {
            let tz = bits.trailing_zeros() as usize;
            if self.verify(haystack, i + tz) {
              return Some(i + tz);
            }
            bits &= bits - 1;
          }
        }
        i += 16;
      }
      self.find_scalar(haystack, i)
    }
  }

  #[cfg(target_arch = "x86_64")]
  #[target_feature(enable = "avx2")]
  unsafe fn find_avx2(&self, haystack: &[u8]) -> Option<usize> {
    use std::arch::x86_64::*;
    let n = self.lower.len();
    let end = haystack.len() - n + 1;
    let ptr = haystack.as_ptr();
    let r1 = self.rare1;
    let r2 = self.rare2;

    unsafe {
      let v_lo1 = _mm256_set1_epi8(self.lower[r1] as i8);
      let v_m1 = _mm256_set1_epi8(self.mask[r1] as i8);
      let v_lo2 = _mm256_set1_epi8(self.lower[r2] as i8);
      let v_m2 = _mm256_set1_epi8(self.mask[r2] as i8);

      let mut i = 0usize;
      while i + 32 <= end {
        let a = _mm256_or_si256(
          _mm256_loadu_si256(ptr.add(i + r1) as *const __m256i),
          v_m1,
        );
        let b = _mm256_or_si256(
          _mm256_loadu_si256(ptr.add(i + r2) as *const __m256i),
          v_m2,
        );
        let eq = _mm256_and_si256(
          _mm256_cmpeq_epi8(a, v_lo1),
          _mm256_cmpeq_epi8(b, v_lo2),
        );
        let mut bits = _mm256_movemask_epi8(eq) as u32;
        while bits != 0 {
          let tz = bits.trailing_zeros() as usize;
          if self.verify(haystack, i + tz) {
            return Some(i + tz);
          }
          bits &= bits - 1;
        }
        i += 32;
      }
      self.find_scalar(haystack, i)
    }
  }

  #[cfg(target_arch = "x86_64")]
  unsafe fn find_sse2(&self, haystack: &[u8]) -> Option<usize> {
    use std::arch::x86_64::*;
    let n = self.lower.len();
    let end = haystack.len() - n + 1;
    let ptr = haystack.as_ptr();
    let r1 = self.rare1;
    let r2 = self.rare2;

    unsafe {
      let v_lo1 = _mm_set1_epi8(self.lower[r1] as i8);
      let v_m1 = _mm_set1_epi8(self.mask[r1] as i8);
      let v_lo2 = _mm_set1_epi8(self.lower[r2] as i8);
      let v_m2 = _mm_set1_epi8(self.mask[r2] as i8);

      let mut i = 0usize;
      while i + 16 <= end {
        let a = _mm_or_si128(
          _mm_loadu_si128(ptr.add(i + r1) as *const __m128i),
          v_m1,
        );
        let b = _mm_or_si128(
          _mm_loadu_si128(ptr.add(i + r2) as *const __m128i),
          v_m2,
        );
        let eq =
          _mm_and_si128(_mm_cmpeq_epi8(a, v_lo1), _mm_cmpeq_epi8(b, v_lo2));
        let mut bits = _mm_movemask_epi8(eq) as u32;
        while bits != 0 {
          let tz = bits.trailing_zeros() as usize;
          if self.verify(haystack, i + tz) {
            return Some(i + tz);
          }
          bits &= bits - 1;
        }
        i += 16;
      }
      self.find_scalar(haystack, i)
    }
  }

  #[cfg(all(target_arch = "wasm32", target_feature = "simd128"))]
  unsafe fn find_simd128(&self, haystack: &[u8]) -> Option<usize> {
    use std::arch::wasm32::*;
    let n = self.lower.len();
    let end = haystack.len() - n + 1;
    let ptr = haystack.as_ptr();
    let r1 = self.rare1;
    let r2 = self.rare2;

    unsafe {
      let v_lo1 = u8x16_splat(self.lower[r1]);
      let v_m1 = u8x16_splat(self.mask[r1]);
      let v_lo2 = u8x16_splat(self.lower[r2]);
      let v_m2 = u8x16_splat(self.mask[r2]);

      let mut i = 0usize;
      while i + 16 <= end {
        let a = v128_or(v128_load(ptr.add(i + r1) as *const v128), v_m1);
        let b = v128_or(v128_load(ptr.add(i + r2) as *const v128), v_m2);
        let eq = v128_and(u8x16_eq(a, v_lo1), u8x16_eq(b, v_lo2));
        let mut bits = u8x16_bitmask(eq) as u32;
        while bits != 0 {
          let tz = bits.trailing_zeros() as usize;
          if self.verify(haystack, i + tz) {
            return Some(i + tz);
          }
          bits &= bits - 1;
        }
        i += 16;
      }
      self.find_scalar(haystack, i)
    }
  }
}

/// Counts `b'\n'` bytes in `buf` using SIMD when available.
#[inline]
pub(crate) fn count_newlines(buf: &[u8]) -> u64 {
  #[cfg(target_arch = "aarch64")]
  {
    if buf.len() >= 64 {
      // SAFETY: NEON is always available on aarch64.
      return unsafe { count_newlines_neon(buf) };
    }
  }
  #[cfg(target_arch = "x86_64")]
  {
    if buf.len() >= 128 && std::arch::is_x86_feature_detected!("avx2") {
      // SAFETY: AVX2 availability verified above.
      return unsafe { count_newlines_avx2(buf) };
    }
    if buf.len() >= 64 {
      // SAFETY: SSE2 is always available on x86_64.
      return unsafe { count_newlines_sse2(buf) };
    }
  }
  #[cfg(all(target_arch = "wasm32", target_feature = "simd128"))]
  {
    if buf.len() >= 64 {
      // SAFETY: `simd128` target feature is enabled at compile time.
      return unsafe { count_newlines_simd128(buf) };
    }
  }
  count_newlines_swar(buf)
}

#[inline]
fn count_newlines_swar(buf: &[u8]) -> u64 {
  let mut total = 0u64;
  let (chunks, rem) = buf.as_chunks::<8>();
  for &c in chunks {
    let w = u64::from_ne_bytes(c);
    let x = w ^ 0x0A0A_0A0A_0A0A_0A0A;
    let lo = (x & 0x7F7F_7F7F_7F7F_7F7F) + 0x7F7F_7F7F_7F7F_7F7F;
    let eq = !(lo | x) & 0x8080_8080_8080_8080;
    total += eq.count_ones() as u64;
  }
  for &b in rem {
    total += u64::from(b == b'\n');
  }
  total
}

#[cfg(target_arch = "aarch64")]
unsafe fn count_newlines_neon(buf: &[u8]) -> u64 {
  use std::arch::aarch64::*;
  let mut total = 0u64;
  let mut ptr = buf.as_ptr();
  let mut rem = buf.len();

  unsafe {
    let nl = vdupq_n_u8(b'\n');
    while rem >= 64 {
      let iters = (rem / 64).min(255);
      let mut a0 = vdupq_n_u8(0);
      let mut a1 = vdupq_n_u8(0);
      let mut a2 = vdupq_n_u8(0);
      let mut a3 = vdupq_n_u8(0);
      for _ in 0..iters {
        a0 = vsubq_u8(a0, vceqq_u8(vld1q_u8(ptr), nl));
        a1 = vsubq_u8(a1, vceqq_u8(vld1q_u8(ptr.add(16)), nl));
        a2 = vsubq_u8(a2, vceqq_u8(vld1q_u8(ptr.add(32)), nl));
        a3 = vsubq_u8(a3, vceqq_u8(vld1q_u8(ptr.add(48)), nl));
        ptr = ptr.add(64);
      }
      total += vaddlvq_u8(a0) as u64
        + vaddlvq_u8(a1) as u64
        + vaddlvq_u8(a2) as u64
        + vaddlvq_u8(a3) as u64;
      rem -= iters * 64;
    }
    if rem > 0 {
      total += count_newlines_swar(std::slice::from_raw_parts(ptr, rem));
    }
  }
  total
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn count_newlines_avx2(buf: &[u8]) -> u64 {
  use std::arch::x86_64::*;
  let mut total = 0u64;
  let mut ptr = buf.as_ptr();
  let mut rem = buf.len();

  unsafe {
    let nl = _mm256_set1_epi8(b'\n' as i8);
    let zero = _mm256_setzero_si256();
    while rem >= 128 {
      let iters = (rem / 128).min(255);
      let mut a0 = zero;
      let mut a1 = zero;
      let mut a2 = zero;
      let mut a3 = zero;
      for _ in 0..iters {
        a0 = _mm256_sub_epi8(
          a0,
          _mm256_cmpeq_epi8(_mm256_loadu_si256(ptr as *const __m256i), nl),
        );
        a1 = _mm256_sub_epi8(
          a1,
          _mm256_cmpeq_epi8(
            _mm256_loadu_si256(ptr.add(32) as *const __m256i),
            nl,
          ),
        );
        a2 = _mm256_sub_epi8(
          a2,
          _mm256_cmpeq_epi8(
            _mm256_loadu_si256(ptr.add(64) as *const __m256i),
            nl,
          ),
        );
        a3 = _mm256_sub_epi8(
          a3,
          _mm256_cmpeq_epi8(
            _mm256_loadu_si256(ptr.add(96) as *const __m256i),
            nl,
          ),
        );
        ptr = ptr.add(128);
      }
      let s = _mm256_add_epi64(
        _mm256_add_epi64(_mm256_sad_epu8(a0, zero), _mm256_sad_epu8(a1, zero)),
        _mm256_add_epi64(_mm256_sad_epu8(a2, zero), _mm256_sad_epu8(a3, zero)),
      );
      total += (_mm256_extract_epi64(s, 0)
        + _mm256_extract_epi64(s, 1)
        + _mm256_extract_epi64(s, 2)
        + _mm256_extract_epi64(s, 3)) as u64;
      rem -= iters * 128;
    }
    if rem > 0 {
      total += count_newlines_swar(std::slice::from_raw_parts(ptr, rem));
    }
  }
  total
}

#[cfg(target_arch = "x86_64")]
unsafe fn count_newlines_sse2(buf: &[u8]) -> u64 {
  use std::arch::x86_64::*;
  let mut total = 0u64;
  let mut ptr = buf.as_ptr();
  let mut rem = buf.len();

  unsafe {
    let nl = _mm_set1_epi8(b'\n' as i8);
    let zero = _mm_setzero_si128();
    while rem >= 64 {
      let iters = (rem / 64).min(255);
      let mut a0 = zero;
      let mut a1 = zero;
      let mut a2 = zero;
      let mut a3 = zero;
      for _ in 0..iters {
        a0 = _mm_sub_epi8(
          a0,
          _mm_cmpeq_epi8(_mm_loadu_si128(ptr as *const __m128i), nl),
        );
        a1 = _mm_sub_epi8(
          a1,
          _mm_cmpeq_epi8(_mm_loadu_si128(ptr.add(16) as *const __m128i), nl),
        );
        a2 = _mm_sub_epi8(
          a2,
          _mm_cmpeq_epi8(_mm_loadu_si128(ptr.add(32) as *const __m128i), nl),
        );
        a3 = _mm_sub_epi8(
          a3,
          _mm_cmpeq_epi8(_mm_loadu_si128(ptr.add(48) as *const __m128i), nl),
        );
        ptr = ptr.add(64);
      }
      let s = _mm_add_epi64(
        _mm_add_epi64(_mm_sad_epu8(a0, zero), _mm_sad_epu8(a1, zero)),
        _mm_add_epi64(_mm_sad_epu8(a2, zero), _mm_sad_epu8(a3, zero)),
      );
      total +=
        (_mm_cvtsi128_si64(s) + _mm_cvtsi128_si64(_mm_srli_si128(s, 8))) as u64;
      rem -= iters * 64;
    }
    if rem > 0 {
      total += count_newlines_swar(std::slice::from_raw_parts(ptr, rem));
    }
  }
  total
}

#[cfg(all(target_arch = "wasm32", target_feature = "simd128"))]
unsafe fn count_newlines_simd128(buf: &[u8]) -> u64 {
  use std::arch::wasm32::*;
  let mut total = 0u64;
  let mut ptr = buf.as_ptr();
  let mut rem = buf.len();

  unsafe {
    let nl = u8x16_splat(b'\n');
    let zero = u8x16_splat(0);
    while rem >= 64 {
      let iters = (rem / 64).min(255);
      let mut a0 = zero;
      let mut a1 = zero;
      let mut a2 = zero;
      let mut a3 = zero;
      for _ in 0..iters {
        a0 = i8x16_sub(a0, u8x16_eq(v128_load(ptr as *const v128), nl));
        a1 = i8x16_sub(a1, u8x16_eq(v128_load(ptr.add(16) as *const v128), nl));
        a2 = i8x16_sub(a2, u8x16_eq(v128_load(ptr.add(32) as *const v128), nl));
        a3 = i8x16_sub(a3, u8x16_eq(v128_load(ptr.add(48) as *const v128), nl));
        ptr = ptr.add(64);
      }
      let s01 = i16x8_add(
        u16x8_extadd_pairwise_u8x16(a0),
        u16x8_extadd_pairwise_u8x16(a1),
      );
      let s23 = i16x8_add(
        u16x8_extadd_pairwise_u8x16(a2),
        u16x8_extadd_pairwise_u8x16(a3),
      );
      let s = u32x4_extadd_pairwise_u16x8(i16x8_add(s01, s23));
      total += u32x4_extract_lane::<0>(s) as u64
        + u32x4_extract_lane::<1>(s) as u64
        + u32x4_extract_lane::<2>(s) as u64
        + u32x4_extract_lane::<3>(s) as u64;
      rem -= iters * 64;
    }
    if rem > 0 {
      total += count_newlines_swar(std::slice::from_raw_parts(ptr, rem));
    }
  }
  total
}

#[cfg(test)]
mod tests {
  use super::{Matcher, count_newlines, count_newlines_swar};

  #[test]
  fn count_newlines_matches_naive_across_sizes() {
    let mut buf = Vec::new();
    for i in 0..20_000usize {
      let b = (i % 256) as u8;
      buf.push(b);
      if i % 17 == 0 {
        buf.push(b'\n');
      }
    }
    for len in
      [0, 1, 7, 8, 9, 15, 16, 63, 64, 65, 127, 128, 129, 4096, buf.len()]
    {
      let s = &buf[..len];
      let want = s.iter().filter(|&&b| b == b'\n').count() as u64;
      assert_eq!(count_newlines_swar(s), want, "swar len={len}");
      assert_eq!(count_newlines(s), want, "simd len={len}");
    }
  }

  #[test]
  fn ascii_icase_matcher_finds_all_cases() {
    let m = Matcher::new("error", true).unwrap();
    assert!(matches!(m, Matcher::AsciiIcase(_)));
    let mut st = m.create_state();
    let hay = b"xx ERROR yy Error zz eRrOr\n0123456789abcdef error";
    let mut hits = Vec::new();
    m.find_all_in_line(&mut st, hay, |s, e| hits.push((s, e)));
    assert_eq!(hits, [(3, 8), (12, 17), (21, 26), (44, 49)]);
  }

  #[test]
  fn unicode_special_fold_uses_ascii_fast_path_and_matches_unicode() {
    // 's' and 'k' have non-ASCII Unicode foldings (U+017F, U+212A).
    let ms = Matcher::new("struct", true).unwrap();
    assert!(matches!(ms, Matcher::AsciiIcaseUnicode { .. }));
    let mut st = ms.create_state();
    // Non-ASCII comments like © still stay on the SIMD ASCII fast path.
    let with_copy = "/* © */ STRUCT foo".as_bytes();
    assert!(matches!(ms.for_buf(with_copy), super::BufMatcher::AsciiIcase(_)));
    assert!(ms.for_buf(with_copy).is_match(&mut st, with_copy));
    let u = "x \u{017f}truct y".as_bytes();
    assert!(ms.for_buf(u).is_match(&mut st, u));

    let mk = Matcher::new("kelvin", true).unwrap();
    assert!(matches!(mk, Matcher::AsciiIcaseUnicode { .. }));
    let mut st = mk.create_state();
    let uk = "\u{212a}ELVIN".as_bytes();
    assert!(mk.for_buf(uk).is_match(&mut st, uk));
  }

  #[test]
  fn literal_prefix_matcher_handles_ascii_newlines_and_unicode_fallback() {
    let m = Matcher::new(r"struct\s\w+", false).unwrap();
    assert!(matches!(m, Matcher::LiteralPrefix(_)));
    let mut st = m.create_state();
    let hay = "struct\nfoo\nstruct bar struct na\u{00ef}ve struct\u{00a0}baz"
      .as_bytes();
    let mut hits = Vec::new();
    m.find_all_in_line(&mut st, hay, |s, e| {
      hits.push(String::from_utf8_lossy(&hay[s..e]).into_owned());
    });
    assert_eq!(
      hits,
      ["struct bar", "struct na\u{00ef}ve", "struct\u{00a0}baz"]
    );

    // Overlapping prefix literal.
    let m2 = Matcher::new(r"aa\s\w+", false).unwrap();
    assert!(matches!(m2, Matcher::LiteralPrefix(_)));
    let mut st2 = m2.create_state();
    let mut hits2 = Vec::new();
    m2.find_all_in_line(&mut st2, b"aaa foo", |s, e| hits2.push((s, e)));
    assert_eq!(hits2, [(1, 7)]);
  }

  #[test]
  fn anchored_literal_matcher_handles_word_and_line_anchors() {
    let w = Matcher::new(r"\b(?:foo)\b", false).unwrap();
    assert!(matches!(w, Matcher::AnchoredLiteral(_)));
    let mut st = w.create_state();
    let mut hits = Vec::new();
    let hay = "foobar foo bar_foo foo\u{00e9} foo".as_bytes();
    w.find_all_in_line(&mut st, hay, |s, e| hits.push((s, e)));
    assert_eq!(hits, [(7, 10), (25, 28)]);

    let wi = Matcher::new(r"\b(?:error)\b", true).unwrap();
    assert!(matches!(wi, Matcher::AnchoredLiteral(_)));
    let mut st = wi.create_state();
    let mut hits = Vec::new();
    wi.find_all_in_line(&mut st, b"errors ERROR Error_1 error", |s, e| {
      hits.push((s, e))
    });
    assert_eq!(hits, [(7, 12), (21, 26)]);

    let anc = Matcher::new("^static ", false).unwrap();
    assert!(matches!(anc, Matcher::AnchoredLiteral(_)));
    let mut st = anc.create_state();
    let buf = b"int static x;\nstatic int y;\n";
    assert_eq!(anc.for_buf(buf).find_at(&mut st, buf, 0), Some((14, 21)));
  }
}
