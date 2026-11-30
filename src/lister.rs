//! Lister threads: list cold directories so a worker's ring keeps running.

use std::{
  io::{self},
  sync::atomic::Ordering,
  time::Duration,
};

use crossbeam_deque::Steal;
use lio::{
  Lio,
  api::{self, FileType, ReadDirBuf, resource::Resource},
};

use crate::{
  output::flush,
  sched::Shared,
  walk::{DirEntries, DirMeta, Work, children},
  worker::{RDBUF_BYTES, RDBUF_ENTRIES},
};

/// Runs `lio` until the one operation behind `rx` completes.
pub(crate) fn wait_one<T>(
  lio: &Lio,
  mut rx: api::Receiver<T>,
) -> io::Result<T> {
  loop {
    if let Some(v) = rx.try_recv() {
      return Ok(v);
    }
    lio.run()?;
  }
}

/// Lists directories that workers opened, so a cold directory blocks a
/// lister and not a worker's ring.
pub(crate) struct Lister<'a> {
  pub(crate) shared: &'a Shared,
  pub(crate) id: usize,
  pub(crate) lio: Lio,
  pub(crate) rdbuf: Option<ReadDirBuf>,
  pub(crate) names: Vec<u8>,
  pub(crate) entries: Vec<(usize, usize, Option<FileType>)>,
  pub(crate) path_buf: Vec<u8>,
  pub(crate) work: Vec<Work>,
  pub(crate) out: Vec<u8>,
  pub(crate) matched: bool,
}

impl Lister<'_> {
  pub(crate) fn run(&mut self) {
    let shared = self.shared;
    loop {
      let (d, fd) = match shared.listings.steal() {
        Steal::Success(v) => v,
        Steal::Retry => continue,
        Steal::Empty => {
          if shared.done() {
            flush(&mut self.out);
            if self.matched {
              shared.matched.store(true, Ordering::Relaxed);
            }
            return;
          }
          flush(&mut self.out);
          shared.lister_park.park(Duration::from_millis(20));
          continue;
        }
      };
      self.process_dir(&d, &fd);
      shared.finish_item();
    }
  }

  /// Reads all entries of directory `fd` and queues its children.
  #[hotpath::measure]
  fn process_dir(&mut self, d: &DirMeta, fd: &Resource) {
    let shared = self.shared;
    let buf = self
      .rdbuf
      .take()
      .unwrap_or_else(|| ReadDirBuf::with_capacity(RDBUF_BYTES, RDBUF_ENTRIES));
    let rx = api::readdir(fd, buf).with_lio(&self.lio).send();
    let buf = match wait_one(&self.lio, rx) {
      Ok(Ok(buf)) => buf,
      Ok(Err(e)) | Err(e) => {
        shared.error(&d.path, &e);
        return;
      }
    };
    if buf.result.eof {
      // Fast path: directory fit in one `readdir` call; read directly from
      // `buf` without copying names or entries.
      children(
        &shared.cfg,
        d,
        fd,
        DirEntries::Buf(&buf),
        self.id,
        &mut self.path_buf,
        &mut self.work,
        &mut self.out,
        &mut self.matched,
      );
      self.rdbuf = Some(buf);
    } else {
      self.names.clear();
      self.entries.clear();
      for e in buf.iter() {
        self.entries.push((self.names.len(), e.name.len(), e.file_type));
        self.names.extend_from_slice(e.name);
      }
      let mut cur = buf;
      loop {
        let rx = api::readdir(fd, cur).with_lio(&self.lio).send();
        cur = match wait_one(&self.lio, rx) {
          Ok(Ok(b)) => b,
          Ok(Err(e)) | Err(e) => {
            shared.error(&d.path, &e);
            return;
          }
        };
        for e in cur.iter() {
          self.entries.push((self.names.len(), e.name.len(), e.file_type));
          self.names.extend_from_slice(e.name);
        }
        if cur.result.eof {
          self.rdbuf = Some(cur);
          break;
        }
      }
      children(
        &shared.cfg,
        d,
        fd,
        DirEntries::Collected { names: &self.names, entries: &self.entries },
        self.id,
        &mut self.path_buf,
        &mut self.work,
        &mut self.out,
        &mut self.matched,
      );
    }

    let n = self.work.len();
    if n > 0 {
      shared.pending.0.fetch_add(n, Ordering::AcqRel);
      for w in self.work.drain(..) {
        shared.injector.push(w);
      }
      shared.park.0.wake();
    }
  }
}
