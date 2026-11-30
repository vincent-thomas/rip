//! Formatting matches (paths, line numbers, colors) and writing to stdout.

use std::{
  io::{self, Write},
  sync::atomic::{AtomicBool, Ordering},
};

use crate::{
  cli::{Config, Mode},
  matcher::MatcherState,
  search::SearchState,
};

/// Output is written once a thread has buffered this much.
pub(crate) const OUT_FLUSH: usize = 64 * 1024;

/// Set once any output was written.
pub(crate) static WROTE: AtomicBool = AtomicBool::new(false);

/// Output uses headings (set once at startup).
pub(crate) static HEADING: AtomicBool = AtomicBool::new(false);

/// Writes `out` to stdout and clears it.
#[hotpath::measure]
pub(crate) fn flush(out: &mut Vec<u8>) {
  if out.is_empty() {
    return;
  }
  let mut stdout = io::stdout().lock();
  // Under headings, each file starts with a blank separator line; the first
  // file of the output does not need it.
  let first = !WROTE.swap(true, Ordering::Relaxed);
  let skip =
    usize::from(first && HEADING.load(Ordering::Relaxed) && out[0] == b'\n');
  if let Err(e) = stdout.write_all(&out[skip..]).and_then(|()| stdout.flush()) {
    if e.kind() == io::ErrorKind::BrokenPipe {
      std::process::exit(0);
    }
    eprintln!("rip: {e}");
    std::process::exit(2);
  }
  out.clear();
}

pub(crate) const PATH_COLOR: &[u8] = b"\x1b[0m\x1b[35m";

pub(crate) const LINE_NO_COLOR: &[u8] = b"\x1b[0m\x1b[32m";

pub(crate) const MATCH_COLOR: &[u8] = b"\x1b[0m\x1b[1m\x1b[31m";

pub(crate) const RESET: &[u8] = b"\x1b[0m";

/// Appends `part`, in `color` if colors are on.
pub(crate) fn colored(
  cfg: &Config,
  color: &[u8],
  part: &[u8],
  out: &mut Vec<u8>,
) {
  if cfg.color {
    out.extend_from_slice(color);
    out.extend_from_slice(part);
    out.extend_from_slice(RESET);
  } else {
    out.extend_from_slice(part);
  }
}

/// Appends one matching line: `path:line_no:line`, or under a heading, with
/// the parts that `cfg` asks for. `headed` tracks whether this file's
/// heading was written.
#[allow(clippy::too_many_arguments)]
pub(crate) fn write_line(
  cfg: &Config,
  ms: &mut MatcherState,
  path: &[u8],
  line_no: u64,
  line: &[u8],
  headed: &mut bool,
  out: &mut Vec<u8>,
) {
  if cfg.heading && !*headed {
    *headed = true;
    // A blank line between files. `flush` drops it before the first.
    out.push(b'\n');
    colored(cfg, PATH_COLOR, path, out);
    out.push(b'\n');
  }
  if cfg.only_matching {
    // As ripgrep, an empty match gives an empty line.
    cfg.matcher.find_all_in_line(ms, line, |s, e| {
      prefix(cfg, path, line_no, out);
      if s < e {
        colored(cfg, MATCH_COLOR, &line[s..e], out);
      }
      out.push(b'\n');
    });
    return;
  }
  out.reserve(path.len() + line.len() + 32);
  prefix(cfg, path, line_no, out);
  if cfg.color {
    let mut at = 0;
    cfg.matcher.find_all_in_line(ms, line, |s, e| {
      if s == e {
        return;
      }
      out.extend_from_slice(&line[at..s]);
      colored(cfg, MATCH_COLOR, &line[s..e], out);
      at = e;
    });
    out.extend_from_slice(&line[at..]);
  } else {
    out.extend_from_slice(line);
  }
  out.push(b'\n');
}

/// Appends the path (without headings) and the line number of a line.
fn prefix(cfg: &Config, path: &[u8], line_no: u64, out: &mut Vec<u8>) {
  if !cfg.heading && cfg.with_filename {
    colored(cfg, PATH_COLOR, path, out);
    out.push(b':');
  }
  if cfg.line_numbers {
    write_line_no(cfg, line_no, out);
  }
}

/// Appends `<line_no>:` (colored if `cfg.color`).
#[inline]
fn write_line_no(cfg: &Config, line_no: u64, out: &mut Vec<u8>) {
  colored(cfg, LINE_NO_COLOR, itoa(line_no, &mut [0; 20]), out);
  out.push(b':');
}

/// Appends the body of a matching line (with match colors if `cfg.color`) and
/// a trailing newline.
#[inline]
pub(crate) fn write_line_body(
  cfg: &Config,
  ms: &mut MatcherState,
  line: &[u8],
  out: &mut Vec<u8>,
) {
  if cfg.color {
    let mut at = 0;
    cfg.matcher.find_all_in_line(ms, line, |s, e| {
      if s == e {
        return;
      }
      out.extend_from_slice(&line[at..s]);
      colored(cfg, MATCH_COLOR, &line[s..e], out);
      at = e;
    });
    out.extend_from_slice(&line[at..]);
  } else {
    out.extend_from_slice(line);
  }
  out.push(b'\n');
}

/// Writes the per-file output (for `-c` and `-l`, and the note that ends
/// the matches of a binary file). Returns whether the file matched.
pub(crate) fn finish(
  cfg: &Config,
  path: &[u8],
  explicit: bool,
  st: &SearchState,
  out: &mut Vec<u8>,
) -> bool {
  // For a file named on the command line, matches in binary data count.
  let hits = if explicit { st.count + st.binary_hits } else { st.count };
  if hits == 0 {
    return false;
  }
  match cfg.mode {
    Mode::Lines => {
      if let Some(z) = st.binary_at.filter(|_| !explicit || st.binary_hits > 0)
      {
        // As ripgrep, on stdout.
        if cfg.with_filename {
          colored(cfg, PATH_COLOR, path, out);
          out.extend_from_slice(b": ");
        }
        if !explicit {
          out.extend_from_slice(
            b"WARNING: stopped searching binary file after match",
          );
        } else {
          out.extend_from_slice(b"binary file matches");
        }
        out.extend_from_slice(b" (found \"\\0\" byte around offset ");
        out.extend_from_slice(itoa(z, &mut [0; 20]));
        out.extend_from_slice(b")\n");
      }
    }
    // ripgrep leaves a binary file out of the counts of a recursive search.
    Mode::Count if st.binary_at.is_some() => return false,
    Mode::Files => {
      colored(cfg, PATH_COLOR, path, out);
      out.push(b'\n');
    }
    Mode::Count => {
      if cfg.with_filename {
        colored(cfg, PATH_COLOR, path, out);
        out.push(b':');
      }
      out.extend_from_slice(itoa(st.count, &mut [0; 20]));
      out.push(b'\n');
    }
  }
  true
}

const DIGITS2: &[u8; 200] = b"\
  0001020304050607080910111213141516171819\
  2021222324252627282930313233343536373839\
  4041424344454647484950515253545556575859\
  6061626364656667686970717273747576777879\
  8081828384858687888990919293949596979899";

#[inline]
pub(crate) fn itoa(mut n: u64, buf: &mut [u8; 20]) -> &[u8] {
  let mut i = buf.len();
  while n >= 100 {
    let rem = ((n % 100) as usize) * 2;
    n /= 100;
    i -= 2;
    buf[i] = DIGITS2[rem];
    buf[i + 1] = DIGITS2[rem + 1];
  }
  if n >= 10 {
    let rem = (n as usize) * 2;
    i -= 2;
    buf[i] = DIGITS2[rem];
    buf[i + 1] = DIGITS2[rem + 1];
  } else {
    i -= 1;
    buf[i] = b'0' + n as u8;
  }
  &buf[i..]
}
