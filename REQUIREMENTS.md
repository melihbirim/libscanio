# Requirements

## Current priority: rewrite in Rust

Replace the Zig implementation with Rust. Correctness first, then speed.

Status: the Rust version has replaced Zig in this repository. The last Zig version is 0.2.2, in the git history. Still to do: a first run of `ci.yml` and `release.yml` (only `packages.yml` has run), and new benchmark numbers on the machine used in `docs/BENCHMARKS.md`.

### Must hold

1. Python, Node.js, C and CLI interfaces stay as they are. Existing test suites pass without edits to what they assert.
2. Output is identical to the Zig version (0.2.2), including error names, except for the differences listed below.
3. Time and peak memory are no worse than the Zig version on the same machine.
4. Memory stays bounded: files are read in chunks, never mapped or loaded whole.

### Not goals

New features, new formats, changed defaults.

## Decisions

- Full replacement in this repository. Zig is deleted once Rust matches it.
- `include/libscanio.h` and the CPython C files stay. Only the library behind them changes.
- The Node.js addon uses `napi-rs`.
- Few dependencies: `memchr` and `ryu` in the core, `napi` in the Node.js addon.
- `unsafe` only at the C boundary.

## Known differences from the Zig version

- `GROUP BY` returns groups in the order they first appear. Zig returned hash table order, which was arbitrary. The CLI still sorts.
- Sorting a column that mixes numbers and text has no consistent order (`10 < 1a`, `1a < 9`, `9 < 10`). Rust returns some order. Zig returned some order or crashed.
- Cases where Zig read out of bounds are defined: `scanio_collect_columnar` fills missing fields with empty values, and a parallel columnar result over 4 GiB in one column is an error.
- A bad `--where` clause after an `IN (...)` clause is an error. The Zig CLI crashed on it (double free).
- `scanio_parallel_collect_columnar` counts the header's columns with the delimiter it was given. Zig always used `,`.
- `scanio_last_error` is kept per thread. Zig kept one for the whole process.
- Running out of memory ends the process. Zig returned an `OutOfMemory` error.

## Open questions

- In JSON input, `null` reads as the text `null` on the fast path and as an empty value on the slow path, so the same value can print differently depending on key order, and `a = null` can find rows that a count of the same filter misses. Kept as it was. Which one should it be?
- A JSON object with 4096 or more structural characters fails with `InvalidJson`. Kept as it was. Should the limit go?
- In the Node.js package, an argument of the wrong type (`where: 5`) is treated as missing. Kept as it was. Should it be an error?
