# libscanio

Scan and filter structured data without loading it. Your family's RAM-friendly data scanner.
Written in Rust; used from Python, Node.js, C and the command line.

**[Try it in your browser](https://libscanio.birim.one)**: the `scanio` command on your own files, without
installing anything. Nothing is uploaded.

## Problem

Filtering a big CSV/NDJSON file usually means loading it fully into
memory first (pandas, a JS array, a naive parser). Memory use then tracks
file size — a 10GB file costs 10GB+ of RAM, or it crashes.

## Solution

libscanio reads in a fixed-size buffer and never holds more than that,
regardless of file size. Filter, count, aggregate, or stream rows from
CSV, NDJSON, or JSON arrays — from Python, Node, C, Rust, or the `scanio`
CLI, one `Query` API underneath all of them. See
[docs/DESIGN.md](docs/DESIGN.md) for how the buffer bound works.

## Performance

Peak RSS (physical memory actually used, not the file size) tracks the
fixed-size read buffer, not the file — a 1MB file and an 11GB file both
cost about the same handful of megabytes of RAM to scan. Time scales with
the data instead: bigger file, more time, never more memory. That's an
architectural property, verifiable directly from `docs/DESIGN.md`'s
chunked-read design, not a benchmark claim against any other engine.

Against other engines, on real NYC taxi data (1M rows, 425 MB, 51 columns; a
4-core Linux VM). All five gave the same answers:

| | libscanio | DuckDB | Polars | PyArrow | pandas |
|---|---|---|---|---|---|
| 1st places | 7 of 7 | 0 of 7 | 0 of 7 | 0 of 7 | 0 of 7 |
| peak memory | 25–59 MB | 270–319 MB | 454–652 MB | 182–248 MB | 120–1,675 MB |

![Time per query and memory for libscanio, DuckDB, Polars, PyArrow and pandas](https://raw.githubusercontent.com/melihbirim/libscanio/main/docs/compare-1m.svg)

libscanio is also first on all seven with 20M rows (8.5 GB) and with NDJSON. On
CSV the count of all rows is the closest: 0.38 s for 20M rows, Polars 0.50 s.
DuckDB and Polars are much faster on most queries once the file is converted to Parquet, which
libscanio does not read: convert if you query the same file many times.
The queries, the method and every number: [docs/BENCHMARKS.md](docs/BENCHMARKS.md).

## Status

CSV + NDJSON + JSON arrays; filter/project/limit/count; count/sum/min/max/avg
aggregates; single-column GROUP BY (`group_by()`, CSV parallel path — see
[ROADMAP.md](ROADMAP.md) for real numbers against DuckDB/Polars/PyArrow);
O(N log K) top-K; single-column ORDER BY; per-column type inference
(`describe()`); schema validation for imports (`validate()`); a C ABI;
Python and [Node](node/) bindings; an [MCP server](mcp/). No multi-column
GROUP BY/ORDER BY yet. The Rust core is a crate in this repository, not
published on crates.io.

CSV quoting follows RFC 4180, with line breaks in quoted fields. A record that
goes over several lines can have up to 16 MiB: a longer one is an
`UnterminatedQuote` error, because then a quote is probably missing.
Rows with more or fewer fields than the header are handled: extras get a
positional `colN` key, missing ones are absent.

A broken CSV quote or a mistake in a JSON record, such as `{"a": 1, "c" 3}`,
`{"a": oops}` or `{"a": 1,}`, is an error everywhere, also when the query does not
need that column. Only a plain `count()` does not notice broken JSON, because it does not
read the records. `NaN`, `Infinity` and `-Infinity` are not JSON, but accepted, because
Python writes them. Lists and objects can be 1,024 levels deep.

## Quickstart

```python
import libscanio

for row in libscanio.scan("sample.csv", columns=["trip_id", "cab_type"], where="cab_type = yellow"):
    print(row)  # {'trip_id': '649084905', 'cab_type': 'yellow'}

# scan_array() does the whole filtered scan in one call instead of one row
# at a time — faster, but materializes the whole result (not memory-bounded).
rows = libscanio.scan_array("sample.csv", columns=["trip_id", "cab_type"], where="cab_type = yellow")
```

```js
const libscanio = require('libscanio');

for await (const row of libscanio.scan("sample.csv", { columns: ["trip_id", "cab_type"], where: "cab_type = yellow" })) {
    console.log(row); // { trip_id: '649084905', cab_type: 'yellow' }
}

const rows = libscanio.scanArray("sample.csv", { columns: ["trip_id", "cab_type"], where: "cab_type = yellow" });
```

```bash
# CLI — no interpreter, no imports, no FFI. Streams results as found.
scanio sample.csv --where "cab_type = yellow" --columns trip_id,cab_type
scanio sample.csv --where "revenue > 1000 AND cab_type = yellow" --count
scanio events.ndjson --where "status IN (open, pending)" --format ndjson
scanio sample.csv --group-by cab_type --agg total_amount

scanio stats app.ndjson                              # type, empty values, min, max, avg per column
scanio freq app.ndjson level                         # how often each value occurs
scanio top app.ndjson ms --where "level = error"     # the 10 rows with the largest ms
scanio logs/*.ndjson --count --where "level = error"  # several files, as if they were one
scanio stats tweets.json --at statuses                # the rows are in a list inside the JSON object
tail -f app.ndjson | scanio - --where "level = error" --columns time,msg
```

In a terminal the output is a table with the first 20 rows; `--limit` shows more.
In a pipe or a file it is CSV with every row, after a line with the column names
that `--no-header` leaves out.

Next to other commands, on 1M taxi rows (4-core Linux VM, Intel Xeon 2.10 GHz):

| | scanio | jq | qsv | zsv | DuckDB |
|---|---|---|---|---|---|
| count with a filter, 425 MB CSV | **0.050 s** | – | – | 0.385 s | 0.447 s |
| 2 columns of every row, same CSV | **0.049 s** | – | 0.658 s | 0.094 s | 0.475 s |
| how often each value occurs, same CSV | **0.073 s** | – | 1.4 s, 0.20 s with an index | 0.671 s | 0.447 s |
| statistics of every column, same CSV | **0.455 s** | – | 3.3 s, 0.92 s with an index | 79 s | 2.1 s |
| count with a filter, 1.4 GB NDJSON | **0.246 s** | 17.2 s | – | – | 0.616 s |
| how often each value occurs, same NDJSON | **0.296 s** | 20.9 s | – | – | 0.636 s |

For zsv this is the faster of its two parsers. qsv counts rows faster once it has an
index. zsv's fast parser is as fast as `scanio` for files with many quotes, but can lose
rows without an error if the quotes do not follow the standard. Take jq to change the shape of
JSON, qsv for its many CSV commands, DuckDB for SQL, joins and Parquet, and
`scanio` for a quick question about a large file or a pipe.
[Every number and command](docs/BENCHMARKS.md#in-the-terminal-jq-qsv-zsv-and-duckdb).

Several files are read as one table, in the order given. CSV files must have the
same columns, in any order: they are matched by name, and another set of columns
is an error. JSON files may lack columns, like any record. Empty files are
skipped. `--validate` takes one file, and so do the Python and Node.js functions.

Not a general query language: one table, flags, no joins, no multi-column
GROUP BY, no SQL. `--group-by`/`--agg` cover the single-column case; for
anything past that (joins, multi-column GROUP BY, real SQL), see
[csvql](https://github.com/melihbirim/csvql).

```rust
use scanio_core::{Op, Predicate, Query, QueryOptions};

let mut q = Query::open("sample.csv", QueryOptions {
    columns: Some(vec![0, 24]), // trip_id, cab_type
    predicates: vec![Predicate::new(24, Op::Eq, "yellow")],
    ..Default::default()
})?;
while q.advance()? {
    // q.row().get(0), q.row().get(1)
}
```

```c
#include <libscanio.h>

scanio_t *s = scanio_open("data.csv", NULL);
const char **fields;
size_t n;
while (scanio_next(s, &fields, &n) == 1) {
    // fields[0..n)
}
scanio_close(s);
```

## CSV, NDJSON, and JSON files

Python and Node accept `.csv`, `.ndjson`, and `.json` paths — one object
per NDJSON line, or an array of objects for JSON. Same scan,
filter, count, and validation APIs across all three. Values are always
strings, including numeric JSON values; JSON `null` is an empty string. See
[Python](python/README.md#supported-file-formats) and
[Node](node/README.md#supported-file-formats) examples.

### Nested JSON

The members of an object are columns of their own, named with dots. A list
is one column that holds its JSON text.

```python
# {"id": 1, "user": {"name": "Ada", "address": {"city": "London"}}, "tags": ["a", "b"]}
libscanio.scan("events.ndjson", where="user.address.city = London")
# {'id': '1', 'user.name': 'Ada', 'user.address.city': 'London', 'tags': '["a", "b"]'}
```

The first record decides the columns. In later records a missing value is
empty and a value without a column is left out: a new key, or plain text where
the first record has an object. An object where the first record has a plain
value or `null` is kept as its JSON text.

A column that you name in a query or a validation schema works even if the first
record does not have it. If no record has it, the scan ends with an `UnknownColumn` error that names
it, so a typo such as `usr.name` is not an empty result. That takes reading the
whole file: rows that are streamed come before the error, and a `limit` that
stops the scan early skips the check, as does `validate()` in its fast mode when
it stops at an invalid record. In CSV an unknown name fails at once. Validated
rows, and the accepted file of `validate_to_files()`, have these columns after
those of the first record.

Blank lines in NDJSON are skipped. A line that is not a JSON object is an
`InvalidJson` error, never a missing row. Only a plain `count()` does not notice:
it counts lines without reading them.

A JSON array has objects with one comma between them, ends with `]`, and nothing
follows it. Anything else is an `InvalidJson` error, in a plain `count()` too. `[]` has no rows and no columns.

Input has to be a file: a pipe is a `NotAFile` error. CSV lines end with `\n` or
`\r\n`, also in one file. A `\r` anywhere else outside quotes, as on old Macs or in files put
together from several systems, is an `UnsupportedLineEnding` error, as in DuckDB: other
programs start a new row there. In quotes it is part of the value.

CSV that is not quite right: blank lines before the header are skipped, and later
ones are rows with one empty field. Text after a closing quote is kept, so `"a"b` is
`ab`, and validation reports it as `text_after_quote`. A quote that does not end is
an `UnterminatedQuote` error.

## Filters

`column OP value`, joined with ` AND `. `OP` is one of `=`, `!=`, `>`, `>=`, `<`,
`<=`, or `IN (a, b)`. Values are written without quotes, and `city =` finds empty
values. `==`, `<>`, quoted values and `OR` are errors. To compare with a value
that starts with `=`, `<` or `>`, put a space before it: `a = =x`.

With `>`, `>=`, `<` and `<=`, a number is compared with numbers only: `amount > 4`
does not find `5abc` or an empty value, and `day >= 2024` finds no dates. Write
`day >= 2024-01-01` for those: any other value is compared as text.

## The rows a filter rejects

`negate=True`/`negate: true`/`--not` returns the complement of a filter:
the rows it rejects, not the ones it accepts. Built for imports — the
rejects are usually the small side, so pulling just them is cheaper than
pulling everything that passed. It inverts the whole `where` clause. With
no `where` it matches nothing: keeping everything negated is keeping
nothing.

```python
rejects = libscanio.scan_array("orders.csv", where=RULES, negate=True)
```

```bash
scanio orders.csv --where "amount >= 0" --not --count   # how many failed
```

## Validating an import

A loader needs a reason per bad row, not just a filter. `validate_report()`
checks every row against a schema in one pass:

```python
schema = {
    "id":     {"type": "integer", "required": True},
    "email":  {"required": True, "max_len": 255},
    "amount": {"type": "float", "min": 0},
    "status": {"one_of": ["new", "paid", "shipped"]},
}
report = libscanio.validate_report("orders.csv", schema)
print(f"{report.rows_valid:,} of {report.rows_total:,} rows loadable")
for e in report.errors:
    print(f"  row {e.row}, {e.column_name}: {e.rule} ({e.value!r})")
```

Rule keys: `type` (`any`/`integer`/`float`/`boolean`/`datetime`/`string`),
`required`, `min`, `max`, `min_len`, `max_len`, `one_of`. No schema yet?
`infer_schema(path)` drafts one from the file itself. Edit it.

Same thing from the CLI, where report mode doubles as a shell gate:

```bash
scanio orders.csv --validate schema.json            # JSON report; exit 1 if any row failed
scanio orders.csv --validate schema.json --invalid  # ...or stream just the rows that failed
```

For streaming an import row-by-row with failures attached, use
`validate_iter()` (Python) / `validateIter()` (Node). For file-to-file
imports in one native pass, see [docs/NATIVE_IMPORT.md](docs/NATIVE_IMPORT.md).
Full rule reference, benchmarks, and edge cases:
[docs/VALIDATION_PERFORMANCE.md](docs/VALIDATION_PERFORMANCE.md).

## Build

Requires [Rust](https://www.rust-lang.org/tools/install) 1.88 or later.

```bash
cargo build --release                                # -> target/release/{scanio,libscanio.so,...}
cargo test                                           # core tests
python3 tests/c_abi_test.py                          # the C library, loaded from Python
(cd python && python3 setup.py build_ext --inplace)  # Python extension
python3 python/tests/test_scan.py
(cd node && npm run build && npm test)               # Node addon
python3 tests/differential_test.py                   # every client, same queries, cross-checked
python3 tests/cli_test.py                            # the command, against a model in Python
python3 tests/zsv_test.py                            # the command, on the CSV files of zsv's own tests
```

## Non-goals

Not a database, not a dataframe, not a SQL engine, no query optimizer, no
distributed execution, no mutation APIs (open/scan/close only — no write
path). See [ROADMAP.md](ROADMAP.md) for the full list and reasoning.

## Using this with Claude Code

[skills/libscanio/SKILL.md](skills/libscanio/SKILL.md) is a Claude Code
[skill](https://docs.claude.com/en/docs/claude-code/skills) — Claude Code
auto-discovers it and loads it only when a task matches its description.

```bash
mkdir -p .claude/skills/libscanio
curl -fsSL https://raw.githubusercontent.com/melihbirim/libscanio/main/skills/libscanio/SKILL.md \
  -o .claude/skills/libscanio/SKILL.md
```

Use `~/.claude/skills/libscanio/` instead to make it available in every
project. No CLAUDE.md edit needed — skills are discovered by directory.

## Docs

- [docs/BENCHMARKS.md](docs/BENCHMARKS.md) — every speed/memory comparison, method and numbers
- [docs/DESIGN.md](docs/DESIGN.md) — chunked-read architecture, allocator notes
- [ROADMAP.md](ROADMAP.md) — milestone history, what's next
- [include/libscanio.h](include/libscanio.h) — C ABI reference

## License

Apache-2.0 — see [LICENSE.md](LICENSE.md).
