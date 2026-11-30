//! Searching a buffer of lines, and binary-file handling as in ripgrep.

use crate::{
  cli::{Config, Mode},
  matcher::{MatcherState, count_newlines},
  output::write_line,
};

/// Search progress through one file, carried across the blocks of a file
/// that is read in more than one part.
#[derive(Default)]
pub(crate) struct SearchState {
  /// Matching lines so far (with `-o -c`, matches).
  pub(crate) count: u64,
  /// Matching lines so far, for `-m`.
  pub(crate) lines: u64,
  /// Lines before the current block (counted only with line numbers).
  pub(crate) line_no: u64,
  /// File offset of the first NUL byte, once the search stopped there.
  pub(crate) binary_at: Option<u64>,
  /// Matching lines from the binary data on (not shown).
  pub(crate) binary_hits: u64,
  /// The heading for this file was written.
  pub(crate) headed: bool,
}

/// Searches `buf`, which holds whole lines (the last one may lack its
/// newline) and starts at file offset `off`, and appends output for `path`
/// to `out`.
///
/// A NUL byte makes the file binary. As in ripgrep, the search then stops
/// before the line that holds it. `whole` says that `buf` is the whole file:
/// then the scan for a NUL byte runs only if a line matched, since most files
/// do not match and their output does not depend on it.
///
/// Returns `false` when the rest of the file need not be searched: the file
/// is binary, or one match is enough.
#[allow(clippy::too_many_arguments)]
#[hotpath::measure]
pub(crate) fn search_lines(
  cfg: &Config,
  ms: &mut MatcherState,
  path: &[u8],
  buf: &[u8],
  off: u64,
  whole: bool,
  explicit: bool,
  st: &mut SearchState,
  out: &mut Vec<u8>,
) -> bool {
  let buf = strip_bom(buf, off);
  let mut headed = st.headed;
  // ripgrep counts all matches of a file named on the command line.
  if cfg.text || (explicit && cfg.mode == Mode::Count) {
    let more = scan(cfg, ms, buf, st, &mut |ms, n, l| {
      write_line(cfg, ms, path, n, l, &mut headed, out)
    });
    st.headed = headed;
    return more;
  }
  if whole {
    let mark = (out.len(), st.count, st.line_no, headed);
    let more = scan(cfg, ms, buf, st, &mut |ms, n, l| {
      write_line(cfg, ms, path, n, l, &mut headed, out)
    });
    st.headed = headed;
    if st.count == mark.1 {
      return more;
    }
    let Some(z) = memchr::memchr(0, buf) else { return more };
    // Binary: take back the output and search again up to the NUL byte.
    out.truncate(mark.0);
    (st.count, st.line_no, st.headed) = (mark.1, mark.2, mark.3);
    return stop_at_binary(cfg, ms, path, buf, off, z, explicit, st, out);
  }
  match memchr::memchr(0, buf) {
    None => {
      let more = scan(cfg, ms, buf, st, &mut |ms, n, l| {
        write_line(cfg, ms, path, n, l, &mut headed, out)
      });
      st.headed = headed;
      more
    }
    Some(z) => stop_at_binary(cfg, ms, path, buf, off, z, explicit, st, out),
  }
}

/// `buf` without the UTF-8 byte order mark that starts a file, if it starts
/// at file offset `off` 0. ripgrep drops the mark before the search.
pub(crate) fn strip_bom(buf: &[u8], off: u64) -> &[u8] {
  match buf.strip_prefix(b"\xef\xbb\xbf") {
    Some(rest) if off == 0 => rest,
    _ => buf,
  }
}

/// ripgrep reads files in blocks of this size and drops the whole block that
/// holds a NUL byte. A NUL in the first block hides all of a file's lines.
pub(crate) const BINARY_HEAD: u64 = 64 * 1024;

/// Where output stops for a NUL byte at index `z` of `buf`, which starts at
/// file offset `off`: before the line that holds it, or before everything
/// when it is in the file's first block.
pub(crate) fn binary_cut(buf: &[u8], off: u64, z: usize) -> usize {
  if off + (z as u64) < BINARY_HEAD {
    return 0;
  }
  memchr::memrchr(b'\n', &buf[..z]).map_or(0, |i| i + 1)
}

/// Searches the lines of `buf` before its binary data (NUL byte at `z`),
/// and records where that starts. For a file named on the command line, it
/// also counts the matches in the rest of `buf`, which ripgrep reports as
/// "binary file matches". Returns `false`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn stop_at_binary(
  cfg: &Config,
  ms: &mut MatcherState,
  path: &[u8],
  buf: &[u8],
  off: u64,
  z: usize,
  explicit: bool,
  st: &mut SearchState,
  out: &mut Vec<u8>,
) -> bool {
  let cut = binary_cut(buf, off, z);
  let mut headed = st.headed;
  scan(cfg, ms, &buf[..cut], st, &mut |ms, n, l| {
    write_line(cfg, ms, path, n, l, &mut headed, out)
  });
  st.headed = headed;
  if explicit {
    let mut rest = SearchState::default();
    scan(cfg, ms, &buf[cut..], &mut rest, &mut |_, _, _| {});
    st.binary_hits += rest.count;
  }
  st.binary_at = Some(off + z as u64);
  false
}

/// The search loop. Counts matching lines in `st` and, in `Lines` mode,
/// passes each one to `emit` with its line number (1-based, after the
/// `st.line_no` lines before `buf`; counted only with line numbers).
#[hotpath::measure]
pub(crate) fn scan(
  cfg: &Config,
  ms: &mut MatcherState,
  buf: &[u8],
  st: &mut SearchState,
  emit: &mut dyn FnMut(&mut MatcherState, u64, &[u8]),
) -> bool {
  let max = cfg.max_count.unwrap_or(u64::MAX);
  if st.lines >= max {
    return false;
  }
  if cfg.invert {
    return scan_inverted(cfg, ms, buf, st, emit);
  }
  let len = buf.len();
  if len == 0 {
    return true;
  }
  let m = cfg.matcher.for_buf(buf);

  // Fast paths when the pattern cannot match an empty string (and by HIR
  // newline stripping, cannot match across `\n`): no reverse line-start scan
  // is needed for `-l` or `-c`.
  if !m.can_match_empty() {
    if cfg.mode == Mode::Files {
      if m.is_match(ms, buf) {
        st.count += 1;
        st.lines += 1;
        return false;
      }
      return true;
    }
    if cfg.mode == Mode::Count {
      let mut pos = 0;
      while pos < len {
        let Some(end) = m.find_end_at(ms, buf, pos) else { break };
        st.count += 1;
        let le = memchr::memchr(b'\n', &buf[end..]).map_or(len, |i| end + i);
        if cfg.only_matching {
          let line_slice = &buf[..le];
          let mut at = end;
          while at < le {
            let Some(next_end) = m.find_end_at(ms, line_slice, at) else {
              break;
            };
            st.count += 1;
            at = next_end;
          }
        }
        st.lines += 1;
        if st.lines >= max {
          return false;
        }
        pos = le + 1;
      }
      return true;
    }
  }

  let mut pos = 0;
  let mut counted_to = 0;

  if !m.can_match_empty() {
    // Matches are non-empty and never contain `\n` (guaranteed by HIR
    // newline stripping), so forward-only `find_end_at` suffices: `end - 1`
    // is on the exact same line as `start`.
    while pos < len {
      let Some(end) = m.find_end_at(ms, buf, pos) else { break };
      let ls =
        memchr::memrchr(b'\n', &buf[pos..end]).map_or(pos, |i| pos + i + 1);
      let le = memchr::memchr(b'\n', &buf[end..]).map_or(len, |i| end + i);
      st.count += 1;
      if cfg.line_numbers {
        if ls > counted_to {
          st.line_no += count_newlines(&buf[counted_to..ls]);
        }
        emit(ms, st.line_no + 1, &buf[ls..le]);
        if le < len {
          st.line_no += 1;
          counted_to = le + 1;
        } else {
          counted_to = len;
        }
      } else {
        emit(ms, 1, &buf[ls..le]);
      }
      st.lines += 1;
      if st.lines >= max {
        // Lines after this one are not counted: the search stops here.
        return false;
      }
      pos = le + 1;
    }
    if cfg.line_numbers && counted_to < len {
      st.line_no += count_newlines(&buf[counted_to..]);
    }
    return true;
  }

  while pos < len {
    let Some((start, end)) = m.find_at(ms, buf, pos) else { break };
    let ls =
      memchr::memrchr(b'\n', &buf[pos..start]).map_or(pos, |i| pos + i + 1);
    if ls >= len {
      break;
    }
    let le = memchr::memchr(b'\n', &buf[end..]).map_or(len, |i| end + i);
    st.count += 1;
    match cfg.mode {
      Mode::Files => return false,
      // As ripgrep: with -o, each match counts.
      Mode::Count if cfg.only_matching => {
        st.count += m.count_in_line(ms, &buf[ls..le]) - 1;
      }
      Mode::Count => {}
      Mode::Lines => {
        if cfg.line_numbers {
          if ls > counted_to {
            st.line_no += count_newlines(&buf[counted_to..ls]);
          }
          emit(ms, st.line_no + 1, &buf[ls..le]);
          if le < len {
            st.line_no += 1;
            counted_to = le + 1;
          } else {
            counted_to = len;
          }
        } else {
          emit(ms, 1, &buf[ls..le]);
        }
      }
    }
    st.lines += 1;
    if st.lines >= max {
      // Lines after this one are not counted: the search stops here.
      return false;
    }
    pos = le + 1;
  }
  if cfg.line_numbers && counted_to < len {
    st.line_no += count_newlines(&buf[counted_to..]);
  }
  true
}

/// `scan` for `-v`: selects the lines between the matching lines.
fn scan_inverted(
  cfg: &Config,
  ms: &mut MatcherState,
  buf: &[u8],
  st: &mut SearchState,
  emit: &mut dyn FnMut(&mut MatcherState, u64, &[u8]),
) -> bool {
  let len = buf.len();
  let max = cfg.max_count.unwrap_or(u64::MAX);
  // Start of the first line not yet handled, and where to search next.
  let (mut at, mut pos) = (0, 0);
  let m = cfg.matcher.for_buf(buf);
  let can_empty = m.can_match_empty();
  loop {
    // The next matching line, as in `scan`.
    let mut found = None;
    if pos < len {
      if !can_empty {
        if let Some(end) = m.find_end_at(ms, buf, pos) {
          let ls =
            memchr::memrchr(b'\n', &buf[pos..end]).map_or(pos, |i| pos + i + 1);
          let le = memchr::memchr(b'\n', &buf[end..]).map_or(len, |i| end + i);
          found = Some((ls, le));
        }
      } else if let Some((start, end)) = m.find_at(ms, buf, pos) {
        let ls =
          memchr::memrchr(b'\n', &buf[pos..start]).map_or(pos, |i| pos + i + 1);
        if ls < len {
          let le = memchr::memchr(b'\n', &buf[end..]).map_or(len, |i| end + i);
          found = Some((ls, le));
        }
      }
    }
    // Every line before it is selected.
    let stop = found.map_or(len, |(ls, _)| ls);
    if at < stop {
      match cfg.mode {
        Mode::Files => {
          st.count += 1;
          st.lines += 1;
          return false;
        }
        Mode::Count if cfg.max_count.is_none() => {
          let n =
            count_newlines(&buf[at..stop]) + u64::from(buf[stop - 1] != b'\n');
          st.count += n;
          st.line_no += n;
          st.lines += n;
        }
        _ => {
          while at < stop {
            let le =
              memchr::memchr(b'\n', &buf[at..stop]).map_or(stop, |i| at + i);
            st.count += 1;
            if cfg.mode == Mode::Lines {
              emit(ms, st.line_no + 1, &buf[at..le]);
            }
            st.line_no += 1;
            st.lines += 1;
            if st.lines >= max {
              return false;
            }
            at = le + 1;
          }
        }
      }
    }
    let Some((_, le)) = found else { return true };
    st.line_no += 1;
    at = le + 1;
    pos = at;
  }
}

#[cfg(test)]
mod tests {
  use super::{SearchState, binary_cut, scan, search_lines, strip_bom};
  use crate::cli::{Config, Mode};

  /// The matching lines of `buf` with their line numbers.
  fn lines(pattern: &str, buf: &[u8]) -> Vec<(u64, String)> {
    let cfg = Config::for_test(pattern, Mode::Lines);
    let mut ms = cfg.matcher.create_state();
    let mut found = Vec::new();
    let mut st = SearchState::default();
    scan(&cfg, &mut ms, buf, &mut st, &mut |_, n, l| {
      found.push((n, String::from_utf8_lossy(l).into_owned()))
    });
    assert_eq!(st.count as usize, found.len());
    found
  }

  #[test]
  fn finds_each_matching_line_once() {
    let buf = b"one\ntwo two\nthree\ntwo";
    assert_eq!(lines("two", buf), [(2, "two two".into()), (4, "two".into())]);
  }

  #[test]
  fn inverted_selects_the_other_lines() {
    let mut cfg = Config::for_test("x", Mode::Lines);
    cfg.invert = true;
    let mut ms = cfg.matcher.create_state();
    let mut found = Vec::new();
    let mut st = SearchState::default();
    scan(&cfg, &mut ms, b"a\nx\n\nbx\nc", &mut st, &mut |_, n, l| {
      found.push((n, String::from_utf8_lossy(l).into_owned()))
    });
    assert_eq!(found, [(1, "a".into()), (3, "".into()), (5, "c".into())]);
    assert_eq!((st.count, st.line_no), (3, 5));
  }

  #[test]
  fn anchors_apply_per_line() {
    assert_eq!(lines("^b$", b"a\nb\nab\n"), [(2, "b".into())]);
  }

  #[test]
  fn a_match_across_lines_counts_only_if_a_line_matches_alone() {
    // `a\sb` matches "a\nb" across the line break; no single line matches.
    assert_eq!(lines(r"a\sb", b"xa\nbx\n"), []);
    // The next line still gets searched.
    assert_eq!(lines(r"a\sb", b"xa\nbx\na b\n"), [(3, "a b".into())]);
  }

  #[test]
  fn line_numbers_continue_across_blocks() {
    let cfg = Config::for_test("x", Mode::Lines);
    let mut ms = cfg.matcher.create_state();
    let mut st = SearchState::default();
    let mut nos = Vec::new();
    for block in [&b"a\nx\n"[..], b"b\nc\nx\n"] {
      scan(&cfg, &mut ms, block, &mut st, &mut |_, n, _| nos.push(n));
    }
    assert_eq!(nos, [2, 5]);
  }

  #[test]
  fn a_byte_order_mark_starts_no_line() {
    let buf = b"\xef\xbb\xbf^x\n";
    assert_eq!(strip_bom(buf, 0), b"^x\n");
    // Only at the start of the file.
    assert_eq!(strip_bom(buf, 5), buf);
  }

  #[test]
  fn binary_cut_hides_the_first_block() {
    // A NUL in the first 64 KiB hides every line, as in ripgrep.
    assert_eq!(binary_cut(b"line\n\0", 0, 5), 0);
    // Later, output stops before the line that holds the NUL.
    assert_eq!(binary_cut(b"line\nab\0", 1 << 20, 7), 5);
  }

  #[test]
  fn binary_file_found_by_the_walk_is_skipped() {
    let cfg = Config::for_test("needle", Mode::Lines);
    let mut ms = cfg.matcher.create_state();
    let mut st = SearchState::default();
    let mut out = Vec::new();
    let buf = b"needle\n\0\n";
    let more =
      search_lines(&cfg, &mut ms, b"f", buf, 0, true, false, &mut st, &mut out);
    assert!(!more);
    assert!(out.is_empty());
    assert_eq!(st.binary_at, Some(7));
  }
}
