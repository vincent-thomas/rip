//! Big files: split into ranges that all workers search, output in order.

use std::{
  io::{self},
  sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicUsize, Ordering},
  },
};

use lio::api::{self, resource::Resource};

use crate::{
  cli::{Config, Mode},
  output::{
    LINE_NO_COLOR, MATCH_COLOR, PATH_COLOR, RESET, colored, finish, flush,
    itoa, write_line, write_line_body,
  },
  search::{SearchState, binary_cut, scan, strip_bom},
  walk::Work,
  worker::{Ev, POOL_MAX_CAP, Slot, Tail, WorkerThread},
};

/// Files at least this large are searched in ranges, on several threads.
pub(crate) const BIG_FILE: u64 = 8 << 20;

/// Size of one range of a big file.
pub(crate) const RANGE: u64 = 1 << 20;

/// Extra room in a range buffer for the end of the range's last line.
pub(crate) const RANGE_SLACK: usize = 64 * 1024;

/// Ranges one worker keeps in flight (their buffers are large).
pub(crate) const MAX_RANGES: usize = 4;

/// Flush threshold for streaming big-file output (reduces `write` syscalls
/// when a single big file emits tens of megabytes).
const BIG_FLUSH: usize = 256 * 1024;

/// Ordered writer state for a [`BigFile`]. Protected by a mutex so ranges are
/// always formatted and flushed to stdout in strict file order while other
/// workers continue reading and searching later ranges.
pub(crate) struct BigWriter {
  next: usize,
  lines_before: u64,
  count: u64,
  binary_at: Option<u64>,
  binary_hits: u64,
  headed: bool,
  stopped: bool,
  out: Vec<u8>,
}

/// A file large enough to search in ranges on several threads. Each range
/// owns the lines that start inside it.
pub(crate) struct BigFile {
  pub(crate) path: Vec<u8>,
  pub(crate) explicit: bool,
  pub(crate) fd: Resource,
  pub(crate) size: u64,
  /// Pre-formatted `<path>:` prefix (including color escapes) when showing
  /// line numbers without headings.
  pub(crate) path_prefix: Vec<u8>,
  /// Whether completed prefix ranges can be flushed incrementally to stdout.
  pub(crate) can_stream_flush: bool,
  /// Set once output for this file is complete (`-l` hit or binary NUL), so
  /// remaining queued ranges can skip I/O and searching.
  pub(crate) stop: AtomicBool,
  /// The result of each range, filled as ranges finish in any order.
  pub(crate) results: Vec<Mutex<Option<RangeResult>>>,
  /// Drains contiguous finished ranges in file order.
  pub(crate) writer: Mutex<BigWriter>,
  /// Ranges not yet finished. The thread that finishes the last one writes
  /// any remaining output and runs `finish()`.
  pub(crate) left: AtomicUsize,
}

#[derive(Default)]
pub(crate) struct RangeResult {
  /// Matching lines.
  pub(crate) count: u64,
  /// Lines in the range (counted only with line numbers).
  pub(crate) newlines: u64,
  /// Pre-formatted output bytes:
  /// - When `!cfg.line_numbers`: complete ready-to-write output lines.
  /// - When `cfg.line_numbers`: pre-colored / `-o`-split line bodies (each
  ///   terminated by `\n`), indexed by `entries`.
  pub(crate) lines: Vec<u8>,
  /// `(relative_line_no, end_offset_in_lines)` for each output line when
  /// `cfg.line_numbers` is true.
  pub(crate) entries: Vec<(u64, usize)>,
  /// File offset of a NUL byte in the range: output stops there, as in
  /// ripgrep.
  pub(crate) binary_at: Option<u64>,
  /// Matching lines from the NUL byte on (not shown).
  pub(crate) binary_hits: u64,
}

/// Range reads start at a multiple of this. The kernel copies from the page
/// cache much faster when the file offset and the buffer (page-aligned) are
/// at the same offset within a cache line: on an AMD EPYC 7443 VM, 5x
/// faster.
pub(crate) const READ_ALIGN: u64 = 64;

/// The file offset a range read starts at: at or before `start - 1`, so the
/// byte before the range tells whether a line starts at `start`.
pub(crate) fn range_base(start: u64) -> u64 {
  start.saturating_sub(1) / READ_ALIGN * READ_ALIGN
}

/// Whether `data`, read from file offset `base`, holds all the lines of the
/// range that ends at `end`: it reaches `end`, and the line that holds byte
/// `end - 1` has ended. (Also complete at the end of the file.)
pub(crate) fn range_complete(data: &[u8], base: u64, end: u64) -> bool {
  let e = (end - base) as usize;
  data.len() >= e && memchr::memchr(b'\n', &data[e - 1..]).is_some()
}

/// The part of `data` (read from file offset `base`) that holds the lines
/// of the range `start..end` of a file of `size` bytes. A range owns the
/// lines that start inside it: from the first line start at or after
/// `start`, to the end of the line that holds byte `end - 1`. `base` is at
/// or before `start - 1` (0 for the first range), so `data` holds the byte
/// that tells whether a line starts at `start`.
pub(crate) fn owned_lines(
  data: &[u8],
  start: u64,
  end: u64,
  base: u64,
  size: u64,
) -> std::ops::Range<usize> {
  // Index of `end` in `data`.
  let e = (end - base) as usize;
  let from = if start == 0 {
    0
  } else {
    // Index of byte `start - 1`.
    let s = (start - 1 - base) as usize;
    memchr::memchr(b'\n', &data[s..]).map_or(data.len(), |j| s + j + 1)
  };
  let to = if end >= size {
    data.len()
  } else {
    memchr::memchr(b'\n', &data[e - 1..]).map_or(data.len(), |k| e - 1 + k + 1)
  };
  // No line starts in the range: one long line covers all of it.
  if from < e && from < to { from..to } else { 0..0 }
}

fn append_range_output(
  cfg: &Config,
  big: &BigFile,
  r: &RangeResult,
  w: &mut BigWriter,
) {
  if cfg.mode != Mode::Lines || r.lines.is_empty() {
    return;
  }
  if cfg.heading && !w.headed {
    w.headed = true;
    w.out.push(b'\n');
    colored(cfg, PATH_COLOR, &big.path, &mut w.out);
    w.out.push(b'\n');
  }
  if !cfg.line_numbers {
    w.out.extend_from_slice(&r.lines);
    if big.can_stream_flush && w.out.len() >= BIG_FLUSH {
      flush(&mut w.out);
    }
    return;
  }

  let path_prefix = &big.path_prefix;
  let lines_before = w.lines_before;
  let est_per_line = path_prefix.len() + if cfg.color { 28 } else { 12 };
  w.out.reserve(r.lines.len() + r.entries.len() * est_per_line);

  let mut num_buf = [0u8; 20];
  let mut start = 0usize;
  if !cfg.color && path_prefix.is_empty() {
    for &(rel_no, end) in &r.entries {
      let num = itoa(lines_before + rel_no, &mut num_buf);
      w.out.extend_from_slice(num);
      w.out.push(b':');
      w.out.extend_from_slice(&r.lines[start..end]);
      start = end;
    }
  } else if !cfg.color {
    for &(rel_no, end) in &r.entries {
      let num = itoa(lines_before + rel_no, &mut num_buf);
      w.out.extend_from_slice(path_prefix);
      w.out.extend_from_slice(num);
      w.out.push(b':');
      w.out.extend_from_slice(&r.lines[start..end]);
      start = end;
    }
  } else {
    for &(rel_no, end) in &r.entries {
      let num = itoa(lines_before + rel_no, &mut num_buf);
      w.out.extend_from_slice(path_prefix);
      w.out.extend_from_slice(LINE_NO_COLOR);
      w.out.extend_from_slice(num);
      w.out.extend_from_slice(RESET);
      w.out.push(b':');
      w.out.extend_from_slice(&r.lines[start..end]);
      start = end;
    }
  }
  if big.can_stream_flush && w.out.len() >= BIG_FLUSH {
    flush(&mut w.out);
  }
}

fn drain_ready(cfg: &Config, big: &BigFile, w: &mut BigWriter) {
  while w.next < big.results.len() && !w.stopped {
    let Some(r) =
      big.results[w.next].lock().unwrap_or_else(|e| e.into_inner()).take()
    else {
      break;
    };
    w.count += r.count;
    append_range_output(cfg, big, &r, w);
    w.lines_before += r.newlines;
    w.next += 1;
    if r.binary_at.is_some() {
      w.binary_at = r.binary_at;
      w.binary_hits = r.binary_hits;
      w.stopped = true;
      big.stop.store(true, Ordering::Release);
      break;
    }
    if cfg.mode == Mode::Files && w.count > 0 {
      w.stopped = true;
      big.stop.store(true, Ordering::Release);
      break;
    }
  }
}

/// The parts of a worker that search a big file in ranges.
impl WorkerThread<'_> {
  pub(crate) fn read_range(
    &mut self,
    id: usize,
    fd: &Resource,
    buf: Vec<u8>,
    offset: u64,
  ) {
    let q = self.evq.clone();
    let before = self.evq.borrow().len();
    api::read_at(fd, Tail(buf), offset)
      .with_lio(&self.lio)
      .when_done(move |r| q.borrow_mut().push(Ev::RangeRead(id, r)));
    // lio delivers a read of cached data during the submit.
    self.range_cached = self.evq.borrow().len() > before;
  }

  pub(crate) fn file_stat(
    &mut self,
    id: usize,
    stat: io::Result<api::FileStat>,
  ) {
    let Some(Slot::File { dir, name, fd: Some(fd), held, explicit, .. }) =
      &mut self.slots[id]
    else {
      unreachable!("file stat for an unopened file slot");
    };
    let data = std::mem::take(held);
    let size = match stat {
      Ok(st) if st.size >= BIG_FILE => st.size,
      // Not big (or unknown): go on block by block.
      _ => return self.file_more(id, data),
    };
    // Split the file into ranges that any worker can take.
    let n = size.div_ceil(RANGE) as usize;
    let mut file_path =
      Vec::with_capacity(dir.prefix.len() + name.as_bytes().len());
    file_path.extend_from_slice(&dir.prefix);
    file_path.extend_from_slice(name.as_bytes());
    let cfg = &self.shared.cfg;
    let mut path_prefix = Vec::new();
    if cfg.line_numbers && !cfg.heading && cfg.with_filename {
      colored(cfg, PATH_COLOR, &file_path, &mut path_prefix);
      path_prefix.push(b':');
    }
    let big = Arc::new(BigFile {
      path: file_path,
      explicit: *explicit,
      fd: fd.clone(),
      size,
      path_prefix,
      can_stream_flush: !cfg.heading,
      stop: AtomicBool::new(false),
      results: (0..n).map(|_| Mutex::new(None)).collect(),
      writer: Mutex::new(BigWriter {
        next: 0,
        lines_before: 0,
        count: 0,
        binary_at: None,
        binary_hits: 0,
        headed: false,
        stopped: false,
        out: Vec::with_capacity(if cfg.mode == Mode::Lines {
          2 * BIG_FLUSH
        } else {
          0
        }),
      }),
      left: AtomicUsize::new(n),
    });
    self.recycle(data);
    if n > 1 {
      self.shared.pending.0.fetch_add(n - 1, Ordering::AcqRel);
    }
    for idx in (0..n).rev() {
      self.local.push(Work::Range(big.clone(), idx));
    }
    self.shared.park.0.wake();
    self.take(id);
  }

  #[hotpath::measure]
  pub(crate) fn range_read(&mut self, id: usize, n: usize, data: Vec<u8>) {
    let Some(Slot::Range(big, idx)) = &self.slots[id] else {
      unreachable!("range read for a non-range slot");
    };
    let (big, idx) = (big.clone(), *idx);
    if big.stop.load(Ordering::Acquire) {
      self.ranges -= 1;
      if data.capacity() <= POOL_MAX_CAP {
        self.range_pool.push(data);
      }
      self.release(id);
      self.range_skip(&big);
      return;
    }
    let start = idx as u64 * RANGE;
    let end = (start + RANGE).min(big.size);
    let base = range_base(start);
    let eof = n == 0 || base + data.len() as u64 >= big.size;
    if !eof && !range_complete(&data, base, end) {
      let mut data = data;
      if data.len() == data.capacity() {
        data.reserve(RANGE_SLACK);
      }
      let offset = base + data.len() as u64;
      let fd = big.fd.clone();
      self.read_range(id, &fd, data, offset);
      return;
    }
    self.ranges -= 1;
    self.release(id);

    let lines = owned_lines(&data, start, end, base, big.size);
    let mut from = lines.start;
    let mut region = &data[lines];
    if start == 0 {
      let rest = strip_bom(region, 0);
      from += region.len() - rest.len();
      region = rest;
    }

    let r = self.search_range_region(&big, base + from as u64, region);
    if data.capacity() <= POOL_MAX_CAP {
      self.range_pool.push(data);
    }
    self.range_done(&big, idx, r);
  }

  fn search_range_region(
    &mut self,
    big: &BigFile,
    region_off: u64,
    mut region: &[u8],
  ) -> RangeResult {
    let cfg = &self.shared.cfg;
    let mut r = RangeResult::default();
    if !cfg.text
      && !(big.explicit && cfg.mode == Mode::Count)
      && let Some(z) = memchr::memchr(0, region)
    {
      // Binary: search only the lines before the NUL byte.
      r.binary_at = Some(region_off + z as u64);
      let cut = binary_cut(region, region_off, z);
      if big.explicit {
        let mut rest = SearchState::default();
        scan(cfg, &mut self.ms, &region[cut..], &mut rest, &mut |_, _, _| {});
        r.binary_hits = rest.count;
      }
      region = &region[..cut];
    }
    let mut st = SearchState::default();
    if cfg.mode != Mode::Lines {
      scan(cfg, &mut self.ms, region, &mut st, &mut |_, _, _| {});
    } else if !cfg.line_numbers {
      // Without line numbers, each worker formats complete output lines in
      // parallel. The heading (if any) is emitted once by the ordered writer.
      let mut headed = true;
      let out = &mut r.lines;
      let path = &big.path;
      scan(cfg, &mut self.ms, region, &mut st, &mut |ms, line_no, line| {
        write_line(cfg, ms, path, line_no, line, &mut headed, out);
      });
    } else if cfg.only_matching {
      let (out, entries) = (&mut r.lines, &mut r.entries);
      scan(cfg, &mut self.ms, region, &mut st, &mut |ms, line_no, line| {
        cfg.matcher.find_all_in_line(ms, line, |s, e| {
          if s < e {
            colored(cfg, MATCH_COLOR, &line[s..e], out);
          }
          out.push(b'\n');
          entries.push((line_no, out.len()));
        });
      });
    } else {
      // With line numbers, color matches (if enabled) in parallel and record
      // each line's end offset so the ordered writer never re-scans or runs
      // the regex.
      let (out, entries) = (&mut r.lines, &mut r.entries);
      scan(cfg, &mut self.ms, region, &mut st, &mut |ms, line_no, line| {
        write_line_body(cfg, ms, line, out);
        entries.push((line_no, out.len()));
      });
    }
    r.count = st.count;
    r.newlines = st.line_no;
    r
  }

  /// Stores the result of range `idx` and drains any contiguous completed
  /// ranges in file order. The last range finishes the file.
  #[hotpath::measure]
  pub(crate) fn range_done(
    &mut self,
    big: &BigFile,
    idx: usize,
    r: RangeResult,
  ) {
    let cfg = &self.shared.cfg;
    *big.results[idx].lock().unwrap_or_else(|e| e.into_inner()) = Some(r);
    if let Ok(mut w) = big.writer.try_lock() {
      drain_ready(cfg, big, &mut w);
    }
    if big.left.fetch_sub(1, Ordering::AcqRel) == 1 {
      self.finish_big(big);
    }
  }

  /// Finishes a range skipped because `big.stop` was already set.
  pub(crate) fn range_skip(&mut self, big: &BigFile) {
    if big.left.fetch_sub(1, Ordering::AcqRel) == 1 {
      self.finish_big(big);
    }
  }

  fn finish_big(&mut self, big: &BigFile) {
    let cfg = &self.shared.cfg;
    let mut w = big.writer.lock().unwrap_or_else(|e| e.into_inner());
    drain_ready(cfg, big, &mut w);
    let st = SearchState {
      count: w.count,
      lines: 0,
      line_no: 0,
      binary_at: w.binary_at,
      binary_hits: w.binary_hits,
      headed: w.headed,
    };
    if finish(cfg, &big.path, big.explicit, &st, &mut w.out) {
      self.mark_matched();
    }
    flush(&mut w.out);
  }
}

#[cfg(test)]
mod tests {
  use super::{owned_lines, range_base, range_complete};

  /// The lines a range owns in `file`: reads it as a worker does (from
  /// `range_base(start)`) and returns the owned text. Reading from one byte
  /// before `start` must give the same lines.
  fn owned(file: &[u8], start: u64, end: u64) -> &[u8] {
    let size = file.len() as u64;
    let base = range_base(start);
    let data = &file[base as usize..];
    let r = owned_lines(data, start, end, base, size);
    let near = start.saturating_sub(1);
    let near_data = &file[near as usize..];
    let n = owned_lines(near_data, start, end, near, size);
    assert_eq!(&data[r.clone()], &near_data[n], "range {start}..{end}");
    &data[r]
  }

  #[test]
  fn range_reads_start_aligned_before_the_range() {
    assert_eq!(range_base(0), 0);
    assert_eq!(range_base(1), 0);
    assert_eq!(range_base(64), 0);
    assert_eq!(range_base(65), 64);
    assert_eq!(range_base(1 << 20), (1 << 20) - 64);
  }

  #[test]
  fn ranges_own_the_lines_that_start_in_them() {
    let file = b"aa\nbbbb\ncc\ndddd\n";
    // Byte offsets: "aa\n" 0..3, "bbbb\n" 3..8, "cc\n" 8..11, "dddd\n" 11..16.
    assert_eq!(owned(file, 0, 5), b"aa\nbbbb\n"); // "bbbb" starts at 3 < 5
    assert_eq!(owned(file, 5, 10), b"cc\n"); // "bbbb" started before 5
    assert_eq!(owned(file, 10, 16), b"dddd\n");
    // A line that starts exactly at the range start belongs to the range.
    assert_eq!(owned(file, 3, 8), b"bbbb\n");
    assert_eq!(owned(file, 8, 11), b"cc\n");
  }

  #[test]
  fn every_line_is_owned_by_exactly_one_range() {
    let mut file = Vec::new();
    for i in 0..500 {
      file.extend(std::iter::repeat_n(b'x', i * 37 % 91));
      file.push(b'\n');
    }
    file.extend_from_slice(b"last line, no newline");
    for size in [1, 7, 64, 100, 1000] {
      let mut joined = Vec::new();
      let mut start = 0;
      while start < file.len() as u64 {
        let end = (start + size).min(file.len() as u64);
        joined.extend_from_slice(owned(&file, start, end));
        start = end;
      }
      assert!(joined == file, "range size {size}");
    }
  }

  #[test]
  fn a_line_longer_than_the_range_leaves_it_empty() {
    let file = b"a\nxxxxxxxxxxxxxxxxxxxx\nb\n";
    assert_eq!(owned(file, 4, 12), b"");
  }

  #[test]
  fn complete_once_the_last_line_ends() {
    // Range 2..6 read from base 1: needs data through the newline after
    // byte 5.
    assert!(!range_complete(b"bcd", 1, 6)); // does not reach `end`
    assert!(!range_complete(b"bcdefg", 1, 6)); // the line has not ended
    assert!(range_complete(b"bcdef\n", 1, 6));
    assert!(range_complete(b"bcde\nxyz", 1, 6));
  }
}
