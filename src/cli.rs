//! Command-line arguments and the search configuration.

#[cfg(unix)]
use std::os::unix::ffi::OsStrExt;
#[cfg(target_os = "wasi")]
use std::os::wasi::ffi::OsStrExt;
use std::{
  ffi::OsStr,
  io::{self, IsTerminal},
};

use crate::{matcher::Matcher, sched::THREADS};
use ignore::{
  overrides::{Override, OverrideBuilder},
  types::{Types, TypesBuilder},
};

/// Default number of operations one worker keeps in flight while data comes
/// from the cache. Keeping this small keeps active read buffers inside each
/// core's L2 cache and leaves directories in the work-stealing deques.
pub(crate) const DEFAULT_DEPTH: usize = 2;

/// Default thread limit on macOS. There the backend opens files with plain
/// `openat` calls on the worker threads, and concurrent opens contend in the
/// kernel: past a few threads, each open costs more than the added thread
/// gains. Measured on the Linux tree (M4 Pro, 14 cores, warm cache): 0.8 to
/// 1.0 s with 3 to 4 threads, 2.1 s with 8, 4.0 s with 14.
pub(crate) const MACOS_THREADS: usize = 4;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Mode {
  Lines,
  Count,
  Files,
}

pub(crate) struct Config {
  pub(crate) matcher: Matcher,
  pub(crate) mode: Mode,
  /// Select the lines that do not match (`-v`).
  pub(crate) invert: bool,
  /// Show each match on its own line, not the whole line (`-o`).
  pub(crate) only_matching: bool,
  /// Stop searching a file after this many matching lines (`-m`).
  pub(crate) max_count: Option<u64>,
  /// List the files that would be searched, and search nothing
  /// (`--files`).
  pub(crate) list_files: bool,
  pub(crate) line_numbers: bool,
  /// Show each file's path once, above its matches (as ripgrep on a
  /// terminal).
  pub(crate) heading: bool,
  /// Color paths, line numbers and matches.
  pub(crate) color: bool,
  pub(crate) with_filename: bool,
  pub(crate) hidden: bool,
  pub(crate) no_ignore: bool,
  pub(crate) text: bool,
  /// File type filters (`-t`, `-T`).
  pub(crate) types: Types,
  pub(crate) has_types: bool,
  /// Globs (`-g`).
  pub(crate) globs: Override,
  pub(crate) has_globs: bool,
  pub(crate) threads: usize,
  /// Directory lister threads.
  pub(crate) listers: usize,
  /// Operations one worker keeps in flight.
  pub(crate) depth: usize,
}

/// `parse_args` returns this as its error when help was asked for.
pub(crate) const HELP: &str = "help";

pub(crate) const USAGE: &str = "\
usage: rip [OPTIONS] PATTERN [PATH ...]
       rip [OPTIONS] -e PATTERN ... [PATH ...]
       rip [OPTIONS] --files [PATH ...]

options:
  -e, --regexp PATTERN     a pattern to search for (repeatable)
  -F, --fixed-strings      treat patterns as literal strings
  -i, --ignore-case        case insensitive search
  -S, --smart-case         case insensitive unless the pattern has uppercase
  -w, --word-regexp        match only whole words
  -v, --invert-match       show the lines that do not match
  -o, --only-matching      show only the matched parts, each on its own
                           line
  -n, --line-number        show line numbers (default on a terminal)
  -N, --no-line-number     do not show line numbers
      --heading            show each path once, above its matches
                           (default on a terminal)
      --no-heading         show the path on each line
      --color WHEN         color output: always, never or auto (default)
  -c, --count              show the count of matching lines per file
  -m, --max-count N        stop searching a file after N matching lines
  -l, --files-with-matches show only the paths of files that match
      --files              show the files that would be searched, and
                           search nothing
  -H, --with-filename      show the file path for each match
  -I, --no-filename        do not show file paths
  -., --hidden             search hidden files and directories
      --no-ignore          do not use .gitignore, .ignore or .rgignore
  -u                       -u: --no-ignore, -uu: also --hidden, -uuu: also -a
  -a, --text               search binary files as text
  -t, --type TYPE          search only files of TYPE (repeatable)
  -T, --type-not TYPE      do not search files of TYPE (repeatable)
      --type-list          show all file types and their globs
  -g, --glob GLOB          search only paths that match GLOB; a leading !
                           excludes them instead (repeatable)
  -j, --threads N          number of worker threads (default: CPUs, at
                           most 4 on macOS)
      --depth N            I/O operations each thread keeps in flight
                           while data is cached (default: 2)
      --listers N          threads that list directories while the disk is
                           slow (default: 4 x threads)
  -h, --help               show this help
";

pub(crate) fn parse_args() -> Result<(Config, Vec<Vec<u8>>), String> {
  let args: Vec<Vec<u8>> =
    std::env::args_os().skip(1).map(|a| a.as_bytes().to_vec()).collect();
  let mut patterns: Vec<String> = Vec::new();
  let mut positional: Vec<Vec<u8>> = Vec::new();
  let (mut fixed, mut icase, mut smart, mut word) =
    (false, false, false, false);
  let mut line_numbers: Option<bool> = None;
  let mut heading: Option<bool> = None;
  let mut color: Option<bool> = None;
  let mut mode = Mode::Lines;
  let mut invert = false;
  let mut only_matching = false;
  let mut max_count: Option<u64> = None;
  let mut list_files = false;
  let mut with_filename: Option<bool> = None;
  let (mut hidden, mut no_ignore, mut text) = (false, false, false);
  let mut threads = std::thread::available_parallelism().map_or(4, |n| n.get());
  if cfg!(target_os = "macos") {
    threads = threads.min(MACOS_THREADS);
  }
  if !THREADS {
    threads = 1;
  }
  let mut depth = DEFAULT_DEPTH;
  let mut listers: Option<usize> = None;
  let mut types: Option<TypesBuilder> = None;
  let mut type_list = false;
  let mut globs: Vec<String> = Vec::new();
  fn get_types(types: &mut Option<TypesBuilder>) -> &mut TypesBuilder {
    types.get_or_insert_with(|| {
      let mut b = TypesBuilder::new();
      b.add_defaults();
      b
    })
  }

  let mut i = 0;
  let mut only_positional = false;
  // The value of an option: the part after `=` (`--glob=*.rs`), else the
  // next argument.
  let take = |i: &mut usize,
              inline: &mut Option<Vec<u8>>,
              flag: &str|
   -> Result<Vec<u8>, String> {
    if let Some(v) = inline.take() {
      return Ok(v);
    }
    *i += 1;
    args.get(*i).cloned().ok_or_else(|| format!("{flag} needs a value"))
  };
  let utf8 = |v: Vec<u8>| {
    String::from_utf8(v).map_err(|_| "pattern is not valid UTF-8".to_string())
  };

  while i < args.len() {
    let a = args[i].clone();
    if only_positional || a.first() != Some(&b'-') || a == b"-" {
      positional.push(a);
      i += 1;
      continue;
    }
    // `--name=value` gives `--name` its value.
    let (a, mut inline) = match a.iter().position(|&c| c == b'=') {
      Some(eq) if a.starts_with(b"--") => {
        (a[..eq].to_vec(), Some(a[eq + 1..].to_vec()))
      }
      _ => (a, None),
    };
    match a.as_slice() {
      b"--" => only_positional = true,
      b"--regexp" => {
        patterns.push(utf8(take(&mut i, &mut inline, "--regexp")?)?)
      }
      b"--fixed-strings" => fixed = true,
      b"--ignore-case" => icase = true,
      b"--smart-case" => smart = true,
      b"--word-regexp" => word = true,
      b"--invert-match" => invert = true,
      b"--only-matching" => only_matching = true,
      b"--line-number" => line_numbers = Some(true),
      b"--no-line-number" => line_numbers = Some(false),
      b"--heading" => heading = Some(true),
      b"--no-heading" => heading = Some(false),
      b"--color" => {
        color = match take(&mut i, &mut inline, "--color")?.as_slice() {
          b"always" => Some(true),
          b"never" => Some(false),
          b"auto" => None,
          _ => return Err("--color needs always, never or auto".to_string()),
        }
      }
      b"--count" => mode = Mode::Count,
      b"--max-count" => {
        max_count = Some(
          String::from_utf8_lossy(&take(&mut i, &mut inline, "--max-count")?)
            .parse()
            .map_err(|_| "--max-count needs a number".to_string())?,
        )
      }
      b"--files-with-matches" => mode = Mode::Files,
      b"--files" => list_files = true,
      b"--with-filename" => with_filename = Some(true),
      b"--no-filename" => with_filename = Some(false),
      b"--hidden" => hidden = true,
      b"--no-ignore" => no_ignore = true,
      b"--text" => text = true,
      b"--type" => {
        get_types(&mut types).select(&String::from_utf8_lossy(&take(
          &mut i,
          &mut inline,
          "--type",
        )?));
      }
      b"--type-not" => {
        get_types(&mut types).negate(&String::from_utf8_lossy(&take(
          &mut i,
          &mut inline,
          "--type-not",
        )?));
      }
      b"--type-list" => type_list = true,
      b"--glob" => globs.push(
        String::from_utf8_lossy(&take(&mut i, &mut inline, "--glob")?).into(),
      ),
      b"--threads" => {
        threads =
          String::from_utf8_lossy(&take(&mut i, &mut inline, "--threads")?)
            .parse()
            .map_err(|_| "--threads needs a number".to_string())?
      }
      b"--depth" => {
        depth = String::from_utf8_lossy(&take(&mut i, &mut inline, "--depth")?)
          .parse()
          .map_err(|_| "--depth needs a number".to_string())?
      }
      b"--listers" => {
        listers = Some(
          String::from_utf8_lossy(&take(&mut i, &mut inline, "--listers")?)
            .parse()
            .map_err(|_| "--listers needs a number".to_string())?,
        )
      }
      b"--help" => return Err(HELP.to_string()),
      long if long.starts_with(b"--") => {
        return Err(format!(
          "unknown option {}",
          String::from_utf8_lossy(long)
        ));
      }
      short => {
        // A cluster of short flags, such as -inw or -uu.
        let mut j = 1;
        while j < short.len() {
          match short[j] {
            b'F' => fixed = true,
            b'i' => icase = true,
            b'S' => smart = true,
            b'w' => word = true,
            b'v' => invert = true,
            b'o' => only_matching = true,
            b'n' => line_numbers = Some(true),
            b'N' => line_numbers = Some(false),
            b'c' => mode = Mode::Count,
            b'l' => mode = Mode::Files,
            b'H' => with_filename = Some(true),
            b'I' => with_filename = Some(false),
            b'.' => hidden = true,
            b'a' => text = true,
            b'u' => {
              if no_ignore && hidden {
                text = true;
              } else if no_ignore {
                hidden = true;
              }
              no_ignore = true;
            }
            b'h' => return Err(HELP.to_string()),
            b'e' | b'j' | b't' | b'T' | b'g' | b'm' => {
              let flag = short[j];
              let rest = &short[j + 1..];
              let val = if rest.is_empty() {
                take(&mut i, &mut inline, &format!("-{}", flag as char))?
              } else {
                rest.to_vec()
              };
              if flag == b'e' {
                patterns.push(utf8(val)?);
              } else if flag == b't' {
                get_types(&mut types).select(&String::from_utf8_lossy(&val));
              } else if flag == b'T' {
                get_types(&mut types).negate(&String::from_utf8_lossy(&val));
              } else if flag == b'g' {
                globs.push(String::from_utf8_lossy(&val).into());
              } else if flag == b'm' {
                max_count = Some(
                  String::from_utf8_lossy(&val)
                    .parse()
                    .map_err(|_| "-m needs a number".to_string())?,
                );
              } else {
                threads = String::from_utf8_lossy(&val)
                  .parse()
                  .map_err(|_| "-j needs a number".to_string())?;
              }
              break;
            }
            c => return Err(format!("unknown option -{}", c as char)),
          }
          j += 1;
        }
      }
    }
    if inline.is_some() {
      return Err(format!("{} takes no value", String::from_utf8_lossy(&a)));
    }
    i += 1;
  }

  if type_list {
    for def in get_types(&mut types).definitions() {
      println!("{}: {}", def.name(), def.globs().join(", "));
    }
    std::process::exit(0);
  }
  let has_types = types.is_some();
  let types = match types {
    Some(t) => t.build().map_err(|e| e.to_string())?,
    None => Types::empty(),
  };
  let has_globs = !globs.is_empty();
  let globs = if has_globs {
    // As ripgrep: globs are relative to the current directory.
    let mut ob =
      OverrideBuilder::new(std::env::current_dir().unwrap_or_default());
    for g in &globs {
      ob.add(g).map_err(|e| e.to_string())?;
    }
    ob.build().map_err(|e| e.to_string())?
  } else {
    Override::empty()
  };

  // With --files, every argument is a path.
  if list_files {
    patterns = vec![String::new()];
  }
  if patterns.is_empty() {
    if positional.is_empty() {
      return Err(String::new());
    }
    patterns.push(utf8(positional.remove(0))?);
  }
  let parts: Vec<String> = patterns
    .iter()
    .map(|p| if fixed { regex_syntax::escape(p) } else { p.clone() })
    .map(|p| if word { format!(r"\b(?:{p})\b") } else { p })
    .collect();
  let pattern = if parts.len() == 1 {
    parts.into_iter().next().unwrap_or_default()
  } else {
    parts.iter().map(|p| format!("(?:{p})")).collect::<Vec<_>>().join("|")
  };
  if smart && !icase {
    icase = !patterns.iter().any(|p| p.chars().any(char::is_uppercase));
  }
  let matcher = Matcher::new(&pattern, icase)?;

  // Without a filename choice, show names unless the only path is one file.
  let with_filename = with_filename.unwrap_or_else(|| {
    !(positional.len() == 1
      && std::fs::metadata(OsStr::from_bytes(&positional[0]))
        .is_ok_and(|m| !m.is_dir()))
  });

  let tty = io::stdout().is_terminal();
  let cfg = Config {
    matcher,
    mode,
    invert,
    // As ripgrep: with -v, whole lines are shown.
    only_matching: only_matching && !invert,
    max_count,
    list_files,
    // As ripgrep: line numbers, headings and colors on a terminal.
    line_numbers: line_numbers.unwrap_or(tty),
    heading: heading.unwrap_or(tty) && with_filename && mode == Mode::Lines,
    color: color.unwrap_or(tty),
    with_filename,
    hidden,
    no_ignore,
    text,
    types,
    has_types,
    globs,
    has_globs,
    // Without threads, `-j` has no effect.
    threads: if THREADS { threads.max(1) } else { 1 },
    depth: depth.max(1),
    listers: listers.unwrap_or(4 * threads).max(1),
  };
  Ok((cfg, positional))
}

#[cfg(test)]
impl Config {
  /// A configuration for unit tests: `pattern` in `mode`, piped output.
  pub(crate) fn for_test(pattern: &str, mode: Mode) -> Self {
    Config {
      matcher: Matcher::new(pattern, false).unwrap(),
      mode,
      invert: false,
      only_matching: false,
      max_count: None,
      list_files: false,
      line_numbers: true,
      heading: false,
      color: false,
      with_filename: true,
      hidden: false,
      no_ignore: false,
      text: false,
      types: Types::empty(),
      has_types: false,
      globs: Override::empty(),
      has_globs: false,
      threads: 1,
      listers: 1,
      depth: DEFAULT_DEPTH,
    }
  }
}
