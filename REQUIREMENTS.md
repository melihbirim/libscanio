# Requirements

## Current priority: rewrite in Rust

Replace the Zig implementation with Rust. Correctness first, then speed.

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
- Few dependencies: `memchr` in the core, `napi` in the Node.js addon.
- `unsafe` only at the C boundary.

## Known differences from the Zig version

- `GROUP BY` returns groups in the order they first appear. Zig returned hash table order, which was arbitrary. The CLI still sorts.
- Sorting a column that mixes numbers and text has no consistent order (`10 < 1a`, `1a < 9`, `9 < 10`). Both versions return some order; they can differ.
- Cases where Zig read out of bounds are defined: `scanio_collect_columnar` fills missing fields with empty values, and a parallel columnar result over 4 GiB in one column is an error.
- Running out of memory ends the process. Zig returned an `OutOfMemory` error.

## Open questions

- In JSON input, `null` reads as the text `null` on the fast path and as an empty value on the slow path, so the same value can print differently depending on key order. Kept as it was. Which one should it be?
- A JSON object with 4096 or more structural characters fails with `InvalidJson`. Kept as it was. Should the limit go?
