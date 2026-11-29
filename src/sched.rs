//! State shared by all threads: work queues, pending count, parking.

use std::{
  io::{self},
  sync::{
    Condvar, Mutex,
    atomic::{AtomicBool, AtomicUsize, Ordering},
  },
  time::Duration,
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
/// Some disks serve parallel requests well, and more in flight is faster.
/// Others slow down as requests pile up: each one takes longer, and fewer
/// finish per second. So the limit follows latency (Netflix's Gradient2):
/// while recent operations take about as long as the long-run average, it
/// grows; when they take much longer, requests are queueing on the disk,
/// and it shrinks. Only operations that went to the kernel's ring count:
/// one that finished at its submit found its data cached.
pub(crate) struct DiskLimit {
  /// Operations on the ring now, over all workers.
  waiting: AtomicUsize,
  /// The current limit on `waiting`.
  limit: AtomicUsize,
  gradient: Mutex<Gradient>,
}

struct Gradient {
  /// The limit, before rounding.
  estimate: f64,
  max: f64,
  /// Long-run average latency, in seconds (0 before the first window).
  long: f64,
  /// Latencies in the current window.
  sum: f64,
  count: u32,
  // DEBUG
  lo: f64,
  hi: f64,
  updates: u64,
}

impl DiskLimit {
  /// The fewest operations the limit allows in flight.
  const MIN: f64 = 2.0;
  /// Latency samples averaged per update.
  const WINDOW: u32 = 8;
  /// How many windows the long-run average spans.
  const LONG: f64 = 75.0;
  /// How much longer than the long-run average recent latency may be
  /// before the limit shrinks.
  const TOLERANCE: f64 = 1.5;
  /// How far one update moves the limit towards its new value.
  const SMOOTHING: f64 = 0.2;

  /// A limit that starts at `start` and never exceeds `max`.
  pub(crate) fn new(start: usize, max: usize) -> Self {
    let max = max.max(Self::MIN as usize) as f64;
    let estimate = (start as f64).clamp(Self::MIN, max);
    Self {
      waiting: AtomicUsize::new(0),
      limit: AtomicUsize::new(estimate as usize),
      gradient: Mutex::new(Gradient {
        estimate,
        max,
        long: 0.0,
        sum: 0.0,
        count: 0,
        lo: estimate,
        hi: estimate,
        updates: 0,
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

  /// Records that an operation from `sent` finished after `latency`.
  pub(crate) fn done(&self, latency: Duration) {
    self.waiting.fetch_sub(1, Ordering::Relaxed);
    let mut g = self.gradient.lock().unwrap_or_else(|e| e.into_inner());
    g.sum += latency.as_secs_f64();
    g.count += 1;
    if g.count < Self::WINDOW {
      return;
    }
    let short = g.sum / f64::from(g.count);
    (g.sum, g.count) = (0.0, 0);
    if g.long == 0.0 {
      g.long = short;
      return;
    }
    g.long += (short - g.long) / Self::LONG;
    // When latency fell a lot (the queue drained), let the average follow.
    if g.long > 2.0 * short {
      g.long *= 0.95;
    }
    let gradient = (Self::TOLERANCE * g.long / short).clamp(0.5, 1.0);
    let queue = g.estimate.sqrt();
    let target = g.estimate * gradient + queue;
    g.estimate = (g.estimate * (1.0 - Self::SMOOTHING)
      + target * Self::SMOOTHING)
      .clamp(Self::MIN, g.max);
    self.limit.store(g.estimate as usize, Ordering::Relaxed);
    g.lo = g.lo.min(g.estimate);
    g.hi = g.hi.max(g.estimate);
    g.updates += 1;
  }

  // DEBUG
  pub(crate) fn report(&self) {
    let g = self.gradient.lock().unwrap_or_else(|e| e.into_inner());
    eprintln!("disk limit: lo {:.1} hi {:.1} final {:.1} updates {} long {:.3} ms", g.lo, g.hi, g.estimate, g.updates, g.long * 1e3);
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
