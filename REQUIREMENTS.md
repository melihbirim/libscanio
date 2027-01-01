# Requirements

## Current priority: 1.0

One well tested release instead of several small ones. The version is set and the
[release notes](docs/releases/v1.0.0.md) are written, but it waits for the command line below.

The Rust version has replaced Zig in this repository. The last Zig version is 0.2.2, in the git history.

### Before 1.0

- [x] `group_by` without a filter is right on JSON files.
- [x] Nested JSON: objects are columns such as `user.id`, lists are JSON text. A column that is named in a query or a validation schema works even if the first record does not have it.
- [x] NDJSON in `bench/compare.py`, against the same engines.
- [x] Blank and broken NDJSON lines mean the same everywhere.
- [x] Every core for `topk`, `aggregate`, `group_by` and `scan_array` in every format, with the results of one thread to the last bit. `scan`, and `scan_array` with a limit, stay on one thread.
- [x] A validation schema can name a JSON column that the first record lacks, like a query.
- [x] Every core for validation: outcome, report and files, with the results of one thread.
- [x] Every core for `order_by`, also with the results of one thread.
- [x] Profile `group_by` and `scan_array` with a filter and few columns, where Polars is closest on CSV. Two thirds of the work was splitting lines into fields, which now looks at 64 bytes at once.
- [x] Line breaks in quoted CSV fields, everywhere and on every core. A plain `count` was wrong for them.
- [x] The command writes rows with every core, in the order of the file.
- [x] Untidy CSV: text after a closing quote is kept and reported, blank lines before the header are skipped, and `>` and the like compare a number with numbers only.
- [x] No core waits for the others between two blocks: `topk`, `aggregate`, `group_by`, `stats`, `freq` and validation.
- [x] Every open question below has an answer. After 1.0 the answers cannot change without a 2.0.

- [x] The command line for people in a terminal, see below.

After 1.0, if a test shows that it is worth it: a Polars plugin, where libscanio reads and filters the file and Polars does the rest.

Later, if someone needs it: Parquet, one row per list element, `tags[0]`.

## The command line

For people who look into logs and exports in a terminal. `xsv` for JSON and CSV, but small.

Decided:

- Rows have a line with the column names first. `--no-header` leaves it out. `--format ndjson` has the names in every row, as now, and `--count` prints a number only.
- Short commands next to `scanio <file> [options]`, which stays:
  - `scanio stats <file>`: per column its type, empty values, minimum, maximum and average.
  - `scanio freq <file> <column>`: every value and how often it occurs, most frequent first.
  - `scanio top <file> <column>`: the 10 rows with the largest numbers.
- Several files are one table: `scanio logs/*.ndjson --count`. Columns are matched by name.
- `--where`, `--limit` and `--format` mean the same in every command.
- In a terminal the output is a table with aligned columns that fits the screen, and only the first 20 rows unless `--limit` says otherwise, with a note on stderr that there are more. In a pipe or a file: CSV with every row.

Chosen while building it:

- `-` as the file reads a pipe. JSON is recognised by a `{` or `[` at the start, and `--from csv` or `--from ndjson` overrules that. A pipe is read on one thread, so it is slower than a file.
- Every core also writes rows: each takes the next 512 KB of the file, less with more than 4 cores, and waits for its turn to write. So the order is that of the file, and memory stayed below 16 MB in every test. CSV that would be written as it was read is copied, and not split and put together again. One core reads tables in a terminal, `--limit`, pipes, JSON lists and JSON objects over several lines.
- Rows of a pipe are shown as they arrive, so `tail -f app.log | scanio -` works.
- A file with the name of a command is read with `./stats`.
- A JSON object may go over several lines, in the packages too: found by testing with real files from GitHub, where 24 did not work. It is kept in memory as a whole, like any row.
- `--at data.items` reads the list inside a JSON object, without keeping the object in memory. Only in the command so far. It needs an input that is one object: with several, the lists of the others would be missing, so that is an error.
- `InvalidJson` comes with the line and the reason in the command. The packages still give only the name.
- `stats` looks at every value, not at a sample. It finds JSON columns that only later records have, in the whole file. With `--where` it finds those of the matching records. More than 100,000 different keys are an error: then they are data and not names. In a terminal `stats` still shows every column of the file, and `freq` the first 20 values.
- Several files give exactly what one file with all of their rows gives, on every core too. The first file with a record has the columns. A CSV file with other columns is an error before the first row. CSV and JSON do not mix. Empty files are left out, because a log of a quiet day is one. The last word of `freq` and `top` is the column. `--validate` takes one file: its row numbers would not say in which file a row is. A pipe does not go together with files. In the packages it is not offered yet.
- `top` has the column it sorts by first in a terminal, where not every column may fit.
- A column with a comma in its name is written as in CSV: `--columns '"a,1",b'`. Everywhere else the name is enough as it is.
- One more dependency, `terminal_size`, only in the command: the width of the screen.

Not planned: joins, splitting files, a query language.

## The browser playground

To try libscanio without installing it. In `web/`, on Cloudflare Pages.

- It runs the `scanio` command itself, as WebAssembly, so its output is that of the installed one. What you type is the command to run at home.
- A file is read from the disk piece by piece, so its size does not matter. Nothing is uploaded, and the page's headers allow no other connection.
- One thread. That needs no shared memory, so it works in every current browser and on phones. More threads would need a pool of workers, as csvql's playground has: only if people ask for it.
- The samples, 1M orders as CSV and as nested NDJSON, are generated in the browser.
- A result over 1 GB is an error, because the page has to hold it for the download.

## The rewrite in Rust

Correctness first, then speed.

### Must hold

1. Python, Node.js, C and CLI interfaces stay as they are. Existing test suites pass without edits to what they assert.
2. Output is identical to the Zig version (0.2.2), including error names, except for the differences listed below.
3. Time and peak memory are no worse than the Zig version on the same machine.
4. Memory stays bounded: files are read in chunks, never mapped or loaded whole.

## Decisions

- Full replacement in this repository. Zig is deleted once Rust matches it.
- `include/libscanio.h` and the CPython C files stay. Only the library behind them changes.
- The Node.js addon uses `napi-rs`.
- Few dependencies: `memchr` and `ryu` in the core, `napi` in the Node.js addon, `terminal_size` in the command.
- `unsafe` only at the C boundary.
- Every JSON record is checked to its end, whatever a query needs of it, and so are the commas between the objects of a list and what follows the list ([issue 11](https://github.com/melihbirim/libscanio/issues/11)). Correctness comes first, and DuckDB does it too. Only a plain `count` of lines does not read them. There is no option to turn it off. On 1M NDJSON rows (1.4 GB, 4 cores) it costs 5–22% on most queries, and 59% when the command writes two columns of the matching rows.
- `NaN`, `Infinity` and `-Infinity` are accepted, although they are not JSON: Python writes them by default, and refusing them would refuse many real files.

## Known differences from the Zig version

- `GROUP BY` returns groups in the order they first appear. Zig returned hash table order, which was arbitrary. The CLI still sorts.
- Sorting a column that mixes numbers and text has no consistent order (`10 < 1a`, `1a < 9`, `9 < 10`). Rust returns some order. Zig returned some order or crashed.
- Cases where Zig read out of bounds are defined: `scanio_collect_columnar` fills missing fields with empty values, and a parallel columnar result over 4 GiB in one column is an error.
- A bad `--where` clause after an `IN (...)` clause is an error. The Zig CLI crashed on it (double free).
- `scanio_parallel_collect_columnar` counts the header's columns with the delimiter it was given. Zig always used `,`.
- `scanio_last_error` is kept per thread. Zig kept one for the whole process.
- JSON `null` is always an empty value. Zig returned the text `null` when the keys came in header order, so a filter could find rows that its count missed.
- A JSON object can have any number of fields. Zig rejected 4096 or more structural characters. Objects and lists nested more than 1024 deep are rejected.
- Nested JSON objects are columns such as `user.id`, and lists are columns with their JSON text. Zig failed with `NestedValueNotSupported`.
- A string that ends in a backslash inside a JSON list (`["C:\\"]`) is valid. Zig rejected the record.
- When a JSON record has the same key twice, `scan_array` and a filtered `count` see both values, as `scan` does.
- In Python, a column in a `where` can have any name without an operator in it, as in Node.js and the CLI. Before, only letters, digits and `_`.
- Blank NDJSON lines are skipped everywhere, and a broken one is an error everywhere but in a plain `count`, which does not read the lines. Zig: `scan` failed on both, `scan_array` and a filtered `count` skipped both, a plain `count` counted both.
- A JSON array that is cut off in the middle of a record is an error everywhere, and so is one that is cut off between two records or has something other than objects in it. Text after its closing `]` is an error too, and so is a comma that is missing or too many. Zig ignored the text in `scan`; `count` and `scan_array` dropped the record and read on after the `]`.
- Every mistake in a JSON record is an error, also in a column that the query does not need: `{"a":1,}`, `{"a":oops}`, `{"a":01}`. Zig accepted these. `NaN` and `Infinity` are still accepted.
- A quoted CSV field can have line breaks. A record over several lines can have up to 16 MiB: without a limit one missing quote would read the rest of the file into memory. The threads cut the file at a line break outside quotes, which shows as soon as a quote comes near. Where none does in 64 KiB they assume so, and if the piece before ends inside quotes, what comes after is cut again and read again. Zig failed, and its plain `count` counted lines.
- A CSV quote that does not end is an error everywhere, also behind the last column that is needed. Zig did not look there.
- In Node.js, an argument of the wrong type is a `TypeError`. Zig treated it as empty, 0 or missing, so `limit: '10'` returned no rows.
- A `.csv` file that starts with `[` is CSV everywhere. Zig read it as JSON in `count` and `scan_array`.
- A JSON column that the first record lacks can be named in a query or a validation schema. It is an `UnknownColumn` error at the end of the scan if no record has it. Zig knew only the columns of the first record.
- White space after a JSON number or literal is never part of the value. Zig kept a tab or a newline.
- `GROUP BY` without a filter works on JSON. Zig read the JSON as CSV and returned wrong groups.
- `GROUP BY` on a whole CSV file uses memory for its groups only. Zig kept 16 bytes per row until the end.
- A UTF-8 byte order mark at the start of a file is skipped. Zig made it part of the first CSV column's name and failed on a JSON array.
- `.JSON`, `.NDJSON` and `.JSONL` are JSON in upper case too. Zig read them as CSV.
- A JSON array may start after any amount of white space. In Zig some functions looked at the first 256 bytes only, and then failed or counted lines.
- A sum too large for a number is `Infinity` in Node.js, as `inf` in Python. With Zig it was a `SyntaxError`.
- `[]` is a table without rows. Zig failed with `EmptyFile`.
- In a `where`, `==`, `<>`, quoted values and `OR` are errors. Taken literally, as in Zig, they matched nothing or too much. `a IN(1,2)` and `a =` work in every client.
- In Python, `scan_array` keeps CSV rows that are longer or shorter than the header as they are, like `scan`, Node.js and the CLI. Without a limit it cut and filled them.
- A pipe is a `NotAFile` error, and a CSV file with a `\r` outside quotes that no `\n` follows, as on old Macs, is an `UnsupportedLineEnding` error, as in DuckDB. Zig said `EmptyFile` and found no rows.
- Running out of memory is an `OutOfMemory` error, as in Zig, wherever the size depends on the data. A small allocation that fails still ends the process, and so does Linux itself when it has promised more memory than there is.

## Open questions

None.
