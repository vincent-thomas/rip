//! State shared by all threads: work queues, pending count, parking.

use std::{
  io::{self},
  sync::{
    Condvar, Mutex,
    atomic::{AtomicBool, AtomicUsize, Ordering},
  },
  time::{Duration, Instant},
};

use crossbeam_deque::{Injector, Steal, Stealer, Worker};
use lio::api::resource::Resource;

use crate::{
  cli::Config,
  walk::{DirWork, Work},
};

/// Whether lrg runs on several threads. A WASI component has one thread, so
/// there lrg runs one worker on the main thread and no lister threads.
pub(crate) const THREADS: bool = cfg!(not(target_os = "wasi"));

/// Lets idle threads sleep until new work arrives.
pub(crate) struct Parker {
  pub(crate) lock: Mutex<()>,
  pub(crate) cv: Condvar,
  pub(crate) sleepers: AtomicUsize,
}

impl Parker {
  pub(crate) fn new() -> Self {
    Self {
      lock: Mutex::new(()),
      cv: Condvar::new(),
      sleepers: AtomicUsize::new(0),
    }
  }

  /// Sleeps until woken or `timeout` passes. The timeout bounds the delay
  /// from a wake-up that races with going to sleep.
  pub(crate) fn park(&self, timeout: Duration) {
    let guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
    self.sleepers.fetch_add(1, Ordering::SeqCst);
    let _ = self.cv.wait_timeout(guard, timeout);
    self.sleepers.fetch_sub(1, Ordering::SeqCst);
  }

  pub(crate) fn wake(&self) {
    if self.sleepers.load(Ordering::SeqCst) > 0 {
      self.cv.notify_all();
    }
  }

  pub(crate) fn wake_one(&self) {
    if self.sleepers.load(Ordering::SeqCst) > 0 {
      self.cv.notify_one();
    }
  }
}

/// A limit on how many operations may wait on the disk at once, shared by
/// all workers, since they share the disk.
///
/// Some disks serve parallel requests well, and more in flight gets more
/// done. Others get slower as requests pile up: each one waits longer, and
/// fewer finish per second. So the limit climbs towards the depth that
/// finishes the most operations per second: every window it measures that
/// rate, and keeps moving the limit the way that raised it. When a move
/// changes nothing, it lowers the limit, since depth that does not help
/// only adds waiting. Only operations that went to the kernel's ring count:
/// one that finished at its submit found its data cached.
pub(crate) struct DiskLimit {
  /// Operations on the ring now, over all workers.
  waiting: AtomicUsize,
  /// The current limit on `waiting`.
  limit: AtomicUsize,
  climb: Mutex<Climb>,
}

struct Climb {
  /// The limit, before rounding.
  estimate: f64,
  max: f64,
  /// Whether the last move raised the limit.
  up: bool,
  /// Operations per second in the window before this one (0 before the
  /// first).
  last_rate: f64,
  /// The current window: when it began and what finished in it.
  start: Instant,
  done: u32,
  // DEBUG
  lo: f64,
  hi: f64,
  moves: u64,
}

impl DiskLimit {
  /// The fewest operations the limit allows in flight.
  const MIN: f64 = 2.0;
  /// A window lasts at least this long, and until this many finished.
  const WINDOW: Duration = Duration::from_millis(25);
  const WINDOW_OPS: u32 = 16;
  /// How much one move changes the limit.
  const STEP: f64 = 1.5;
  /// A change in rate smaller than this counts as no change.
  const SAME: f64 = 0.05;

  /// A limit that starts at `start` and never exceeds `max`.
  pub(crate) fn new(start: usize, max: usize) -> Self {
    let max = max.max(Self::MIN as usize) as f64;
    let estimate = (start as f64).clamp(Self::MIN, max);
    Self {
      waiting: AtomicUsize::new(0),
      limit: AtomicUsize::new(estimate as usize),
      climb: Mutex::new(Climb {
        estimate,
        max,
        // The first move tries fewer.
        up: false,
        last_rate: 0.0,
        start: Instant::now(),
        done: 0,
        lo: estimate,
        hi: estimate,
        moves: 0,
      }),
    }
  }

  /// Whether one more operation may start.
  pub(crate) fn room(&self) -> bool {
    self.waiting.load(Ordering::Relaxed) < self.limit.load(Ordering::Relaxed)
  }

  /// Records an operation that went to the ring.
  pub(crate) fn sent(&self) {
    self.waiting.fetch_add(1, Ordering::Relaxed);
  }

  /// Records that an operation from `sent` finished.
  pub(crate) fn done(&self) {
    self.waiting.fetch_sub(1, Ordering::Relaxed);
    let mut c = self.climb.lock().unwrap_or_else(|e| e.into_inner());
    c.done += 1;
    let elapsed = c.start.elapsed();
    if c.done < Self::WINDOW_OPS || elapsed < Self::WINDOW {
      return;
    }
    let rate = f64::from(c.done) / elapsed.as_secs_f64();
    (c.start, c.done) = (Instant::now(), 0);
    if c.last_rate > 0.0 {
      if rate < c.last_rate * (1.0 - Self::SAME) {
        // That move made it worse: go the other way.
        c.up = !c.up;
      } else if rate <= c.last_rate * (1.0 + Self::SAME) {
        // No gain: less depth means less waiting.
        c.up = false;
      }
    }
    c.last_rate = rate;
    let factor = if c.up { Self::STEP } else { 1.0 / Self::STEP };
    c.estimate = (c.estimate * factor).clamp(Self::MIN, c.max);
    self.limit.store(c.estimate.round() as usize, Ordering::Relaxed);
    c.lo = c.lo.min(c.estimate);
    c.hi = c.hi.max(c.estimate);
    c.moves += 1;
  }

  // DEBUG
  pub(crate) fn report(&self) {
    let c = self.climb.lock().unwrap_or_else(|e| e.into_inner());
    eprintln!(
      "disk limit: lo {:.1} hi {:.1} final {:.1} moves {} last rate {:.0}/s",
      c.lo, c.hi, c.estimate, c.moves, c.last_rate
    );
  }
}

pub(crate) struct Shared {
  pub(crate) cfg: Config,
  /// How many operations may wait on the disk at once.
  pub(crate) disk: DiskLimit,
  pub(crate) injector: Injector<Work>,
  pub(crate) stealers: Vec<Stealer<Work>>,
  /// Opened directories waiting for a lister thread.
  pub(crate) listings: Injector<(DirWork, Resource)>,
  pub(crate) lister_park: Parker,
  /// Set once a worker needs listers; the main thread then starts them.
  pub(crate) want_listers: AtomicBool,
  pub(crate) main_park: Parker,
  /// Work items (directories and files) pushed and not yet finished.
  pub(crate) pending: AtomicUsize,
  pub(crate) park: Parker,
  pub(crate) matched: AtomicBool,
  pub(crate) errored: AtomicBool,
}

impl Shared {
  pub(crate) fn done(&self) -> bool {
    self.pending.load(Ordering::Acquire) == 0
  }

  /// Marks one work item finished. The last one wakes every parked thread so
  /// they can exit.
  pub(crate) fn finish_item(&self) {
    if self.pending.fetch_sub(1, Ordering::AcqRel) == 1 {
      self.park.wake();
      self.lister_park.wake();
      self.main_park.wake();
    }
  }

  pub(crate) fn find_work(&self, local: &Worker<Work>) -> Option<Work> {
    if let Some(w) = local.pop() {
      return Some(w);
    }
    loop {
      let s = self.injector.steal_batch_and_pop(local).or_else(|| {
        self.stealers.iter().map(|s| s.steal_batch_and_pop(local)).collect()
      });
      match s {
        Steal::Success(w) => return Some(w),
        Steal::Empty => return None,
        Steal::Retry => {}
      }
    }
  }

  pub(crate) fn error(&self, path: &[u8], err: &io::Error) {
    self.errored.store(true, Ordering::Relaxed);
    let shown = if path.is_empty() { b".".as_slice() } else { path };
    eprintln!("lrg: {}: {err}", String::from_utf8_lossy(shown));
  }
}
