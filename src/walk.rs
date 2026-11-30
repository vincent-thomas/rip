//! Work items, and turning a directory listing into work for its children.

#[cfg(unix)]
use std::os::unix::ffi::OsStrExt;
#[cfg(target_os = "wasi")]
use std::os::wasi::ffi::OsStrExt;
use std::{
  ffi::{CString, OsStr},
  path::Path,
  sync::Arc,
};

use ignore::Match;
use lio::api::{FileType, ReadDirBuf, resource::Resource};

use crate::{
  bigfile::BigFile,
  cli::Config,
  output::{OUT_FLUSH, PATH_COLOR, colored, flush},
  rules::{IgnNode, IgnoreFiles, ignore_match, load_ignores},
};

/// Metadata carried after a directory has been opened.
pub(crate) struct DirMeta {
  pub(crate) path: Vec<u8>,
  pub(crate) ign: Option<Arc<IgnNode>>,
  pub(crate) in_git: bool,
}

pub(crate) struct DirWork {
  pub(crate) parent: Resource,
  pub(crate) name: CString,
  pub(crate) meta: DirMeta,
}

pub(crate) struct FileWork {
  pub(crate) parent: Resource,
  pub(crate) name: CString,
  pub(crate) path: Vec<u8>,
  /// Named on the command line (binary files are handled differently).
  pub(crate) explicit: bool,
}

pub(crate) enum Work {
  Dir(DirWork),
  File(FileWork),
  /// Range `.1` of a big file.
  Range(Arc<BigFile>, usize),
}

/// Directory entries either directly from a single `ReadDirBuf` (zero copy) or
/// accumulated across multiple `readdir` calls.
pub(crate) enum DirEntries<'a> {
  Buf(&'a ReadDirBuf),
  Collected { names: &'a [u8], entries: &'a [(usize, usize, Option<FileType>)] },
}

impl DirEntries<'_> {
  #[inline]
  fn for_each(&self, mut f: impl FnMut(&[u8], Option<FileType>)) {
    match self {
      Self::Buf(buf) => {
        for e in buf.iter() {
          f(e.name, e.file_type);
        }
      }
      Self::Collected { names, entries } => {
        for &(s, l, ft) in *entries {
          f(&names[s..s + l], ft);
        }
      }
    }
  }
}

/// Filters the entries of directory `d` (open as `fd`) and returns the work
/// for its children. Under `--files`, matching files are written directly to
/// `list_out` instead of being queued as work items.
#[allow(clippy::too_many_arguments)]
#[hotpath::measure]
pub(crate) fn children(
  cfg: &Config,
  d: &DirMeta,
  fd: &Resource,
  dir_entries: DirEntries<'_>,
  worker_id: usize,
  path_buf: &mut Vec<u8>,
  out: &mut Vec<Work>,
  list_out: &mut Vec<u8>,
  listed: &mut bool,
) {
  let mut found = IgnoreFiles::default();
  if !cfg.no_ignore {
    dir_entries.for_each(|n, _| {
      if n.first() == Some(&b'.') {
        match n {
          b".git" => found.git = true,
          b".gitignore" => found.gitignore = true,
          b".ignore" => found.ignore = true,
          b".rgignore" => found.rgignore = true,
          _ => {}
        }
      }
    });
  }
  let in_git = d.in_git || found.git;
  let ign = if cfg.no_ignore {
    d.ign.clone()
  } else {
    load_ignores(&d.path, &found, in_git, d.ign.clone(), cfg.threads)
  };

  path_buf.clear();
  path_buf.extend_from_slice(&d.path);
  if !d.path.is_empty() && !d.path.ends_with(b"/") {
    path_buf.push(b'/');
  }
  let prefix_len = path_buf.len();
  let fast_skip_hidden =
    !cfg.hidden && !cfg.has_globs && !cfg.has_types && ign.is_none();

  dir_entries.for_each(|n, ft| {
    // Fast skip for hidden entries when no rule could whitelist them.
    if fast_skip_hidden && n.first() == Some(&b'.') {
      return;
    }
    let is_dir = match ft {
      Some(FileType::Directory) => true,
      Some(FileType::File) => false,
      Some(FileType::Unknown) | None => {
        path_buf.truncate(prefix_len);
        path_buf.extend_from_slice(n);
        match std::fs::symlink_metadata(OsStr::from_bytes(path_buf)) {
          Ok(m) if m.is_dir() => true,
          Ok(m) if m.is_file() => false,
          _ => return,
        }
      }
      _ => return,
    };

    path_buf.truncate(prefix_len);
    path_buf.extend_from_slice(n);

    // As in ripgrep: a glob wins over everything else.
    let globbed = if cfg.has_globs {
      match cfg.globs.matched(Path::new(OsStr::from_bytes(path_buf)), is_dir) {
        Match::Ignore(_) => return,
        Match::Whitelist(_) => true,
        Match::None => false,
      }
    } else {
      false
    };
    if !globbed {
      // Then ignore rules, then file types. A whitelist rule or a selected
      // type wins over the hidden-file rule.
      let mut whitelisted = if ign.is_some() {
        match ignore_match(ign.as_ref(), path_buf, n, is_dir, worker_id) {
          Some(true) => return,
          w => w == Some(false),
        }
      } else {
        false
      };
      if cfg.has_types {
        match cfg.types.matched(OsStr::from_bytes(n), is_dir) {
          Match::Ignore(_) => return,
          Match::Whitelist(_) => whitelisted = true,
          Match::None => {}
        }
      }
      if !whitelisted && !cfg.hidden && n.first() == Some(&b'.') {
        return;
      }
    }
    if !is_dir && cfg.list_files {
      colored(cfg, PATH_COLOR, path_buf, list_out);
      list_out.push(b'\n');
      *listed = true;
      if list_out.len() >= OUT_FLUSH {
        flush(list_out);
      }
      return;
    }
    let Ok(cname) = CString::new(n) else { return };
    out.push(if is_dir {
      Work::Dir(DirWork {
        parent: fd.clone(),
        name: cname,
        meta: DirMeta { path: path_buf.clone(), ign: ign.clone(), in_git },
      })
    } else {
      Work::File(FileWork {
        parent: fd.clone(),
        name: cname,
        path: path_buf.clone(),
        explicit: false,
      })
    });
  });
}
