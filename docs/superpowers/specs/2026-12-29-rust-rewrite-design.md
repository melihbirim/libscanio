# Rust rewrite

## Why

The owner asked for libscanio in Rust, with correctness as the first concern. Requirements are in `REQUIREMENTS.md`.

## Approaches

| Approach | Trade-off |
|---|---|
| **Full replacement, same interfaces** (chosen) | One language in the end. Everything must match before Zig can go |
| Rust core beside Zig, move callers over time | Two engines to keep equal for as long as it lasts |
| Rust wrapper around the Zig library | Small, but it is not a rewrite |

## Design

A Cargo workspace: one safe core crate and four thin crates for C, Python, Node.js and the CLI.

- A source (`Scanner` for CSV, `NdjsonScanner` for JSON) has `advance()` and `row()`. A row borrows the read buffer. Unescaped values live in a side buffer, so most fields are never copied.
- `Query` adds filters, projection and limit on top of a source.
- Parallel work splits the file into byte ranges aligned to lines. Each worker reads its range with positional reads through its own buffer.
- Errors carry the names the Zig version exposed, because Python, Node.js and CLI users see them.
- Panics never cross the C boundary.

## Steps

1. CSV scan and filter
2. Parallel scan
3. NDJSON and JSON
4. Aggregates, top-k, sorting
5. Validation
6. C, Python, Node.js, CLI
7. CI, release, documentation, delete Zig

## Checks

- The Zig unit tests, ported.
- A differential fuzzer that loads the Zig and Rust shared libraries side by side and compares every C function on generated files, valid and malformed.
- The existing Python, Node.js, smoke and differential suites.
- Time and peak memory against the Zig build on the same machine.
