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
  about 16 operations in flight, so work stays spread across threads. When
  waits get long (the disk), it raises that to 256 to keep the disk queue
  full. ripgrep keeps 3 to 5 reads in flight on a cold cache.
- **Lister threads for cold directories.** `getdents64` has no io_uring
  operation and blocks on a cold directory. A worker that waits on the disk
  hands opened directories to lister threads. They start only when needed.
- **Large files in parallel.** A file of 8 MiB or more is split into 1 MiB
  ranges that all workers search. Output is written in file order. Each
  range read starts at a 64-byte boundary: on AMD CPUs, the kernel copies
  from the page cache several times slower when the file offset and the
  buffer are at different offsets within a cache line. While the data comes
  from the page cache, a worker keeps one range in flight, so the range is
  still in its L2 cache when it is searched.
- **Streaming reads.** Other files go through one reused 256 KiB buffer per
  operation. A file larger than the buffer streams through it.
- **mimalloc.** Work items are allocated on one thread and freed on another.
  glibc's allocator serializes that on arena locks.

## Results

4 vCPUs, Linux 6.18, virtio disk (2.3 GB/s sequential). Corpus: the Linux
source tree (97k files, 1.4 GB) and one 1.15 GB text file. Median of 6 to 12
alternating runs (`scripts/bench.py`), lio `1c4f46c`, ripgrep 14.1.0.

| Case | ripgrep | rip | Speedup |
| --- | --- | --- | --- |
| Tree, warm cache (4 patterns) | 246 to 864 ms | 240 to 722 ms | 1.02x to 1.20x |
| Tree, warm cache, `--files` | 145 ms | 95 ms | 1.53x |
| One 1.15 GB file, warm (4 patterns) | 174 to 739 ms | 71 to 431 ms | 1.7x to 5.8x |

On a warm tree, rip uses 13% to 26% less CPU time than ripgrep, and its
wall time is from 2% to 20% shorter. With `--files`, it uses less than half
the CPU time. Results change by a few percent between runs and between
machine restarts.

The big-file patterns are `-c PM_RESUME`, `-c the`, `-c -i error` and
`-n 'struct\s\w+'` (15 alternating runs each). The same file and patterns,
warm, on a [Vers](https://vers.sh) VM with an AMD EPYC 7443 (4 vCPUs on 2
cores, 10 runs each):

| Pattern | ripgrep | rip | Speedup |
| --- | --- | --- | --- |
| `-c PM_RESUME` | 132 ms | 45 ms | 2.9x |
| `-c the` | 223 ms | 55 ms | 4.0x |
| `-c -i error` | 223 ms | 69 ms | 3.2x |
| `-n 'struct\s\w+'` | 680 ms | 370 ms | 1.8x |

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
