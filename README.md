# rip

A recursive line searcher in the style of ripgrep, built on `lio`.

```sh
cargo build --release
target/release/rip [OPTIONS] PATTERN [PATH ...]
```

`rip --help` lists the options. Output, exit codes, `.gitignore` /
`.ignore` / `.rgignore` handling, hidden files and binary files follow
ripgrep 14. On a terminal, rip shows headings, line numbers and colors, as
ripgrep does.

## How it works

- **One io_uring ring per worker thread.** Each worker owns one `Lio` driver
  and keeps many directory opens, file opens and file reads in flight. One
  kernel entry submits and reaps work for many files.
- **Adaptive depth.** While data comes from the page cache, a worker keeps
  2 operations in flight (`--depth 2`), so work stays spread across threads
  without queuing cached reads ahead of L2 cache. When waits get long (the
  disk), it ramps from 16 up to 256 to keep the disk queue full. ripgrep
  keeps 3 to 5 reads in flight on a cold cache.
- **Lister threads for cold directories.** `getdents64` has no io_uring
  operation and blocks on a cold directory. A worker that waits on the disk
  hands opened directories to lister threads. They start only when needed.
- **Fast ignore & zero-copy walk.** Simple `.gitignore` / `.ignore` rules run
  through a lock-free matcher (extension, exact basename/relative path,
  prefix/suffix, and non-allocating globs) instead of per-entry regex globsets,
  falling back to `ignore::gitignore` for complex rules. Single-buffer
  directories are scanned directly from `ReadDirBuf`, and files share a
  per-directory prefix handle instead of allocating a full path per file.
- **SIMD pattern matching.** Exact literals use `memmem`, ASCII
  case-insensitive literals use a two-rare-byte AVX2/SSE2/NEON searcher,
  word/line-anchored literals (`-w`, `^`, `$`) and literal-prefix patterns
  (`struct\s\w+`) verify inline around `memmem`, and general regexes use
  per-thread `regex-automata` caches with HIR newline stripping and
  ASCII-only fast paths.
- **Large files in parallel.** A file of 8 MiB or more is split into 1 MiB
  ranges that all workers search and format in parallel, flushing completed
  prefix ranges in file order. Each range read starts at a 64-byte boundary:
  on AMD CPUs, the kernel copies from the page cache several times slower
  when the file offset and the buffer are at different offsets within a cache
  line. While the data comes from the page cache, a worker keeps one range in
  flight, so the range is still in its L2 cache when it is searched.
- **Streaming reads.** Other files go through one reused 256 KiB buffer per
  operation. A file larger than the buffer streams through it.
- **mimalloc.** Work items are allocated on one thread and freed on another.
  glibc's allocator serializes that on arena locks.

## Results

4 vCPUs on a [Vers](https://vers.sh) VM with an AMD EPYC 7443, Linux 6.12.
Corpus: the Linux 6.12 source tree (86,615 files) and one 1.3 GB text file
(all `*.c`/`*.h` files concatenated). Median of 7 interleaved warm runs,
lio `1c4f46c`, ripgrep 14.1.0.

### Warm tree (Linux 6.12, 86,615 files)

| Pattern | ripgrep | rip | Speedup |
| --- | --- | --- | --- |
| `--files` | 144 ms | 26 ms | 5.5x |
| `-c PM_RESUME` | 265 ms | 169 ms | 1.57x |
| `-c the` | 362 ms | 201 ms | 1.80x |
| `-c -i error` | 335 ms | 201 ms | 1.67x |
| `-c -i struct` | 449 ms | 209 ms | 2.15x |
| `-n 'struct\s\w+'` | 499 ms | 263 ms | 1.90x |
| `-w -c struct` | 416 ms | 224 ms | 1.86x |
| `-w -i -c error` | 335 ms | 202 ms | 1.66x |
| `-c '^static '` | 338 ms | 198 ms | 1.70x |
| `-c 'return 0;$'` | 312 ms | 180 ms | 1.73x |

### Warm big file (1.3 GB)

| Pattern | ripgrep | rip | Speedup |
| --- | --- | --- | --- |
| `-c PM_RESUME` | 132 ms | 47 ms | 2.81x |
| `-c the` | 235 ms | 53 ms | 4.42x |
| `-c -i error` | 242 ms | 51 ms | 4.78x |
| `-c -i struct` | 622 ms | 73 ms | 8.51x |
| `-c 'struct\s\w+'` | 519 ms | 76 ms | 6.84x |
| `-n 'struct\s\w+'` | 824 ms | 188 ms | 4.38x |
| `-w -c struct` | 500 ms | 67 ms | 7.52x |
| `-w -i -c error` | 271 ms | 50 ms | 5.46x |
| `-c '^static '` | 267 ms | 54 ms | 4.96x |

### Cold cache

On the VM above, the host caches the disk, and the VM cannot clear that
cache. So cold numbers come from [Vers](https://vers.sh) VMs instead: each
run starts from a restored copy of a VM whose page cache was empty, so the
data comes from storage. 4 vCPUs, Linux 6.12 source tree (86k files,
1.6 GB), ripgrep 14.1.0.

Disk speed differs a lot between copies, so each copy runs both tools, each
on different data: a different part of the tree, or a different one of two
1.15 GB text files. The data and the order rotate over the copies, and a
least-squares fit (copy + data + order + tool) gives the speedup.

| Case | Runs | rip speedup over ripgrep | 95% range |
| --- | --- | --- | --- |
| Search (`-uuu -a`, no match), 12 groups of directories | 48 | 1.41x | 1.27x to 1.58x |
| `--files`, two halves of the tree | 32 | 1.28x | 1.08x to 1.52x |
| One 1.15 GB text file (`-c PM_RESUME`) | 16 | 3.41x | 2.58x to 4.52x |

rip keeps 40 to 115 reads in flight on a cold search, against 3 to 5 for
ripgrep. On the big file, rip reads at a median of 1.36 GB/s against
0.40 GB/s for ripgrep, in about 1,230 read requests against 4,400, with
about 9 in flight against 2: each thread searches its own 1 MiB ranges.
The big-file changes since (one range in flight while cached, aligned
reads) did not change the cold time: 0.999x and 0.95x, 8 copies each.

Where the limits are:

- **Cold tree:** the Vers storage gets faster only up to about 16 reads in
  flight (random 4 KiB reads: 270 per second at 1 in flight, 1,800 at 16).
  rip passes that point, so more reads in flight do not help there. On
  `--files`, most time goes to listing directories (`getdents64`, which has
  no io_uring operation), and more lister threads did not make it faster.
  A local NVMe disk keeps getting faster with more reads in flight, so rip
  may gain more there. That is not measured yet.
- **Warm tree:** most time goes to work both tools must do: the kernel copies
  file data (about 28%), path lookups, and the pattern scan. io_uring removes
  syscall overhead, but that is a small part. A large gain here would need an
  index, which is a different kind of tool.
- **Large single files:** ripgrep searches one file on one thread. rip uses
  all cores.

## WASI

rip also builds as a WASI 0.3 component, on lio's WASI backend. With
[mise](https://mise.jdx.dev), which installs the Rust version, the target and
wasmtime from `mise.toml`:

```sh
mise install
mise run build-wasi
wasmtime run -S p3 --dir .::/ target/wasm32-wasip3/release/rip.wasm PATTERN
```

Without mise:

```sh
rustup toolchain install 1.100.0 --profile minimal --target wasm32-wasip3
cargo +1.100.0 build --release --target wasm32-wasip3
```

`--dir .::/` gives rip the current directory. A WASI program sees only the
directories passed with `--dir`.

A WASI component has one thread. So there rip runs one worker on the main
thread, starts no lister threads, ignores `-j`, and does not split big files
into ranges. It also uses the default allocator, since mimalloc is C code.
Expect it to be much slower than on Linux, where io_uring and all cores do
the work. CI builds it and lints it, but does not run it yet.

## macOS

On macOS, lio has no io_uring: it runs each open and read on the worker
thread itself. Opens made at the same time contend in the kernel, so more
threads make a search slower. rip uses at most 4 threads there by default
(`-j` sets more).

Linux tree, warm cache, Apple M4 Pro (14 cores), `-c PM_RESUME`:

| Threads | ripgrep | rip |
| --- | --- | --- |
| 3 | 0.91 s | 0.82 s |
| 4 | 1.02 s | 0.94 s |
| 8 | 2.11 s | 2.09 s |
| 14 (ripgrep's default) | 3.9 s | 4.0 s |

With the default threads of each tool, rip is about 2.7 to 4 times faster
than ripgrep here, with about a seventh of its CPU time. Nearly all of the
time is in `openat`. The same happens with no Endpoint Security extension
enabled.

## Known differences from ripgrep

- A NUL byte deep inside a large file: ripgrep stops at the border of its
  64 KiB read buffer, rip at the line before the NUL. The output can differ
  by a few lines. NUL bytes in the first 64 KiB behave the same.
- Not implemented: global gitignore files, `.gitignore` files in parent
  directories of the search root, following symlinks, context lines (`-A`,
  `-B`, `-C`), replacements, custom file types (`--type-add`), case-insensitive
  globs (`--iglob`), PCRE2, and multiline search.
- File types come from the `ignore` crate rip is built with. A newer crate
  can know more types, or more globs for a type, than ripgrep 14.1.0.
- `-o -c -v` counts the selected lines. ripgrep counts the matches in them,
  which is always 0.
- A pattern that contains a NUL byte is not rejected as ripgrep does.
- Fast only on Linux: the speed comes from the io_uring backend. The WASI
  build works on one thread (see [WASI](#wasi)).

## Code layout

| File | What it holds |
| --- | --- |
| `src/main.rs` | Start-up: roots, threads, exit code. |
| `src/cli.rs` | Arguments, `--help`, and the search configuration. |
| `src/sched.rs` | State all threads share: work queues, pending count, parking. |
| `src/walk.rs` | Work items, and turning a directory listing into work. |
| `src/rules.rs` | Ignore rules (`.gitignore`, `.ignore`, `.rgignore`). |
| `src/worker.rs` | Worker threads: one lio ring each, the main I/O loop. |
| `src/lister.rs` | Threads that list cold directories. |
| `src/bigfile.rs` | Big files: split into ranges, output put back in order. |
| `src/matcher.rs` | Pattern matchers (SIMD literals, anchored/prefix, regex) and newline counting. |
| `src/search.rs` | Searching a buffer of lines, and binary files. |
| `src/output.rs` | Output format (paths, line numbers, colors) and stdout. |

## Development

Rust 1.88 or later, on Linux.

```sh
cargo test --release
```

Unit tests cover the line search, binary handling and how big-file ranges
split lines. Integration tests (`tests/cli.rs`) run the binary on generated
trees. One of them checks that the parallel range search gives the same
output as the single-thread path.

Compare with ripgrep (needs `rg`; run it in a directory to search). It
checks that the sorted output and the exit code are the same:

```sh
scripts/compare.sh -n 'fn \w+'
```

Compare speed (the first command is the baseline):

```sh
scripts/bench.py 10 rg=rg rip=target/release/rip -- -c 'fn \w+'
```

Profile with [hotpath](https://hotpath.rs). The feature times the main
functions and the time spent in `lio.run()` (`lio_run`). lio does most
kernel work inside the submit calls, before `lio.run()`, so `lio_run` shows
waiting, not the I/O itself. Without the feature, the profiling macros
compile to nothing:

```sh
cargo build --release --features hotpath
HOTPATH_OUTPUT_PATH=report.txt target/release/rip PATTERN
```

CI (`.github/workflows/ci.yml`) checks formatting, clippy (warnings are
errors), the tests, the hotpath build, the build on Rust 1.88, and the WASI
build.
