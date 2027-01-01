# Benchmarks

libscanio against DuckDB, Polars, PyArrow and pandas: same file, same query,
same machine. Every engine gave the same answer to every query below; a query
whose answers differ gets no numbers.

**Machine:** cloud VM, Linux, 4 cores (Intel Xeon 2.10 GHz), 15 GB RAM.
**Versions:** Python 3.13.18, duckdb 2.0.1, polars 2.2.0, pyarrow 27.0.0, pandas 3.1.2, libscanio on the way to 1.0 (Rust).
**Data:** [NYC taxi trips](https://blobs.duckdb.org/data/nyc-taxi-dataset/), 51 columns, CSV.

## Same CSV, 1M rows, 425 MB

| | libscanio | DuckDB | Polars | PyArrow | pandas |
|---|---|---|---|---|---|
| 1st places | 7 of 7 | 0 of 7 | 0 of 7 | 0 of 7 | 0 of 7 |
| average place | 1.0 | 3.0 | 2.0 | 4.6 | 4.4 |
| peak memory | 25–59 MB | 270–319 MB | 454–652 MB | 182–248 MB | 120–1,675 MB |

| query | libscanio | DuckDB | Polars | PyArrow | pandas | libscanio's place |
|---|---|---|---|---|---|---|
| count of all rows | **0.022 s** | 0.284 s | 0.037 s | 0.859 s | 0.694 s | 1st |
| count where rate_code_id = 6 | **0.032 s** | 0.279 s | 0.153 s | 0.915 s | 0.522 s | 1st |
| count where trip_distance > 5 | **0.046 s** | 0.292 s | 0.171 s | 0.931 s | 0.518 s | 1st |
| all columns where rate_code_id = 6 | **0.033 s** | 0.564 s | 0.386 s | 1.6 s | 7.9 s | 1st |
| 2 columns where trip_distance > 5 | **0.072 s** | 0.301 s | 0.216 s | 1.0 s | 1.1 s | 1st |
| sum(total_amount) by passenger_count | **0.057 s** | 0.299 s | 0.167 s | 0.965 s | 0.634 s | 1st |
| top 10 rows by total_amount | **0.050 s** | 0.497 s | 0.378 s | 2.3 s | 8.4 s | 1st |

![1M rows: time per query and memory](compare-1m.svg)

## Same CSV, 20M rows, 8.5 GB

| | libscanio | DuckDB | Polars | PyArrow | pandas |
|---|---|---|---|---|---|
| 1st places | 7 of 7 | 0 of 7 | 0 of 7 | 0 of 7 | 0 of 5 |
| average place | 1.0 | 3.0 | 2.0 | 4.7 | 4.0 |
| peak memory | 25–573 MB | 362–832 MB | 502–8,202 MB | 182–779 MB | 354–2,076 MB |

| query | libscanio | DuckDB | Polars | PyArrow | pandas | libscanio's place |
|---|---|---|---|---|---|---|
| count of all rows | **0.384 s** | 5.3 s | 0.504 s | 16.8 s | 13.4 s | 1st |
| count where rate_code_id = 6 | **0.698 s** | 5.2 s | 2.5 s | 17.6 s | 10.0 s | 1st |
| count where trip_distance > 5 | **0.830 s** | 5.1 s | 2.6 s | 18.3 s | 9.5 s | 1st |
| all columns where rate_code_id = 6 | **0.612 s** | 9.8 s | 7.2 s | 32.4 s | out of memory | 1st |
| 2 columns where trip_distance > 5 | **1.3 s** | 5.6 s | 3.7 s | 19.9 s | 19.0 s | 1st |
| sum(total_amount) by passenger_count | **0.972 s** | 5.3 s | 2.6 s | 18.2 s | 11.8 s | 1st |
| top 10 rows by total_amount | **0.894 s** | 9.9 s | 6.8 s | 41.0 s | out of memory | 1st |

![20M rows: time per query and memory](compare-20m.svg)

pandas runs out of memory in the two queries that return whole rows: it loads
the whole file, which takes more than this machine's 15 GB.

libscanio's memory follows the result, not the file: `scan_array` holds every row
it returns, which is what the two-column query shows.

## Same NDJSON, 1M rows, 1.4 GB

The same rows with every value as text, one object per line.

| | libscanio | DuckDB | Polars | PyArrow | pandas |
|---|---|---|---|---|---|
| 1st places | 7 of 7 | 0 of 7 | 0 of 7 | 0 of 7 | 0 of 7 |
| average place | 1.0 | 2.0 | 3.6 | 3.4 | 5.0 |
| peak memory | 25–60 MB | 177–226 MB | 1,383–1,471 MB | 223–317 MB | 11,906–11,907 MB |

| query | libscanio | DuckDB | Polars | PyArrow | pandas | libscanio's place |
|---|---|---|---|---|---|---|
| count of all rows | **0.051 s** | 0.282 s | 0.428 s | 0.650 s | 23.8 s | 1st |
| count where rate_code_id = 6 | **0.269 s** | 0.365 s | 0.881 s | 0.723 s | 23.6 s | 1st |
| count where trip_distance > 5 | **0.244 s** | 0.387 s | 0.918 s | 0.703 s | 24.0 s | 1st |
| all columns where rate_code_id = 6 | **0.234 s** | 0.772 s | 1.2 s | 1.6 s | 23.5 s | 1st |
| 2 columns where trip_distance > 5 | **0.270 s** | 0.422 s | 0.964 s | 0.784 s | 24.1 s | 1st |
| sum(total_amount) by passenger_count | **0.246 s** | 0.384 s | 0.916 s | 0.755 s | 24.7 s | 1st |
| top 10 rows by total_amount | **0.242 s** | 0.723 s | 1.1 s | 1.9 s | 24.6 s | 1st |

![1M rows as NDJSON: time per query and memory](compare-ndjson-1m.svg)

pandas is left out of this chart: next to its bars all others look the same. It
was measured on its own afterwards, not in turns with them.

## In the terminal: jq, qsv, zsv and DuckDB

The `scanio` command against four other commands: same file, same question.
Every tool gave the same answer; for `stats`, whose reports differ per tool, only
the number of columns was compared.

**Machine:** cloud VM, Linux, 4 cores (Intel Xeon 2.10 GHz), 15 GB RAM.
**Versions:** jq 1.7, qsv 16.1.0 (`qsvlite`), zsv 1.4.4, DuckDB 2.0.1, `scanio` on the way to 1.0.
**Data:** the 1M taxi rows from above. Best of 5 runs, of 2 for
jq and how often each value occurs in NDJSON, one for `zsv desc`. The time is that of
the whole command, with its start, and the file is in the disk cache.

CSV, 425 MB:

| question | scanio | zsv, fast parser | zsv, default parser | qsv | qsv with index | DuckDB |
|---|---|---|---|---|---|---|
| count rows | 0.027 s | 0.029 s | 0.086 s | 0.631 s | **0.009 s** | 0.440 s |
| first 10 rows | **0.002 s** | – | 0.003 s | 0.656 s | 0.010 s | 0.234 s |
| 2 columns of every row | **0.049 s** | 0.096 s | 0.094 s | 0.658 s | 0.646 s | 0.475 s |
| all columns of every row | **0.041 s** | 0.397 s | 0.407 s | 1.3 s | – | 1.5 s |
| count where total_amount > 50 | **0.050 s** | 0.387 s | 0.385 s | – | – | 0.447 s |
| 2 columns where cab_type = green | **0.059 s** | 0.369 s | 0.367 s | 0.675 s | 0.688 s | 0.444 s |
| how often each pickup_ntaname occurs | **0.073 s** | 0.671 s | 0.684 s | 1.4 s | 0.201 s | 0.447 s |
| average total_amount by cab_type | **0.063 s** | 0.568 s | 0.571 s | – | – | 0.460 s |
| statistics of all 51 columns | **0.455 s** | – | 79 s | 3.3 s | 0.916 s | 2.1 s |

A CSV file full of quotes, 66 MB, 700,000 rows, 10 of the 12 columns like `"a,b 1"`:

| question | scanio | zsv, fast parser | zsv, default parser | qsv | DuckDB |
|---|---|---|---|---|---|
| count rows | 0.010 s | **0.007 s** | 0.034 s | 0.117 s | 0.146 s |
| 2 columns of every row | 0.020 s | 0.020 s | 0.043 s | 0.136 s | 0.279 s |

NDJSON, 1.4 GB:

| question | scanio | jq | DuckDB |
|---|---|---|---|
| count rows | **0.056 s** | 16.0 s | 0.588 s |
| first 10 rows | **0.003 s** | 0.006 s | 0.271 s |
| count where total_amount > 50 | **0.246 s** | 17.2 s | 0.616 s |
| 2 columns where cab_type = green | **0.265 s** | 17.8 s | 0.655 s |
| how often each pickup_ntaname occurs | **0.296 s** | 20.9 s | 0.636 s |
| average total_amount by cab_type | **0.297 s** | 18.8 s | 0.704 s |
| statistics of all 51 columns | **1.1 s** | – | 1.6 s |

Peak memory was below 35 MB for `scanio` and jq, and 80–353 MB for DuckDB. qsv
and zsv were below 35 MB too, except for the text search with an index (1 GB with qsv).

- A dash means that the tool has no short command for it, or that it was not measured.
- zsv has two parsers, and was compiled for this machine. It counted and selected
  with every core (`--parallel`). `zsv sql` and `zsv desc` use one core.
- **zsv's fast parser (`--parser fast`) can lose rows without an error.** It is made for
  files whose quotes follow the standard. `quoted_nonstandard.csv`, a file from
  zsv's own tests, has 100 records and quotes in the middle of values: it returned only
  the header. zsv tests that file with its default parser only, which returned all 100,
  as `scanio` does.
  With 4 cores the fast parser also counted 999,997 instead of 1,000,000 records in a file
  of ours with line breaks in quotes; the default parser counted them right.
- DuckDB writes many rows faster with `copy` than in its shell, where all columns took
  6.2 s.
- `scanio` copies columns that follow each other as they are in the file, so all of
  them are not slower than two.
- Making the qsv index took 0.6–2.0 s, which is not in the table.
- `qsv frequency` first examines every column and saves the result. That first run
  took 25 s without an index and 9 s with one. The table has the later runs.
- The reports of `qsv stats` and of DuckDB's `summarize` say more than those of
  `scanio stats`, such as the standard deviation, and `zsv desc` says less.
- qsv 16.1.0 from crates.io did not compile. One line of its `json` command, which
  is not used here, was removed.

**When to take which:**

- **jq** changes the shape of any JSON. `scanio` only reads records.
- **qsv** has far more commands for CSV, such as joins, sorting and splitting, and its
  index makes repeated work on one file fast.
- **zsv** with its fast parser is as fast as `scanio` for files with many quotes, if those
  follow the standard. It also compares files and reads CSV as spreadsheets do.
- **DuckDB** has all of SQL, joins and Parquet.
- **scanio** answers a quick question about a large CSV or JSON file, or a pipe,
  without SQL, an index or much memory.

The commands, with `$F` as the file:

These are for zsv's fast parser. Without `--parser fast`, zsv uses its default one.

```bash
scanio $F --count
qsv count $F
zsv count $F --parallel --parser fast
jq -n 'reduce inputs as $x (0; . + 1)' $F
duckdb -c "select count(*) from '$F'"

scanio $F --limit 10
qsv slice --len 10 $F
zsv select -L 11 $F -W
jq -nc 'limit(10; inputs)' $F
duckdb -c "select * from '$F' limit 10"

scanio $F --columns trip_id,total_amount
qsv select trip_id,total_amount $F
zsv select $F -W --parallel --parser fast -- trip_id total_amount
duckdb -c "copy (select trip_id, total_amount from '$F') to '/dev/stdout' (format csv, header)"

scanio $F
qsv select 1- $F
zsv select $F -W --parallel --parser fast
duckdb -c "copy (select * from '$F') to '/dev/stdout' (format csv, header)"

scanio $F --where "total_amount > 50" --count
zsv sql $F --parser fast "select count(*) from data where cast(total_amount as real) > 50"
jq -n 'reduce (inputs | select((.total_amount | tonumber) > 50)) as $x (0; . + 1)' $F
duckdb -c "select count(*) from '$F' where total_amount::double > 50"

scanio $F --where "cab_type = green" --columns trip_id,total_amount
qsv search -s cab_type '^green$' $F | qsv select trip_id,total_amount
zsv sql $F --parser fast "select trip_id, total_amount from data where cab_type = 'green'"
jq -r 'select(.cab_type == "green") | [.trip_id, .total_amount] | @csv' $F
duckdb -c "select trip_id, total_amount from '$F' where cab_type = 'green'"

scanio freq $F pickup_ntaname
qsv frequency -s pickup_ntaname -l 0 $F
zsv sql $F --parser fast "select pickup_ntaname, count(*) c from data group by 1 order by c desc"
jq -nr 'reduce inputs as $x ({}; .[$x.pickup_ntaname // ""] += 1) | to_entries[] | [.key, .value] | @csv' $F
duckdb -c "select pickup_ntaname, count(*) c from '$F' group by 1 order by c desc"

scanio $F --group-by cab_type --agg total_amount
zsv sql $F --parser fast "select cab_type, avg(cast(total_amount as real)) from data group by 1"
jq -nr 'reduce inputs as $x ({}; .[$x.cab_type] |= [(.[0] // 0) + 1, (.[1] // 0) + ($x.total_amount | tonumber)]) | to_entries[] | [.key, .value[1] / .value[0]] | @csv' $F
duckdb -c "select cab_type, avg(total_amount::double) from '$F' group by 1"

scanio stats $F
qsv stats --force $F
zsv desc $F
duckdb -c "summarize select * from '$F'"
```

## Converting to Parquet first

libscanio does not read Parquet, the format the other engines are fastest on:
compressed and stored by column. So here each of them first converts the CSV to
Parquet, with the columns the queries compute on as numbers, and then reads its
own copy. libscanio reads the CSV. snappy was faster to write than zstd in all
three engines, so that is what is shown.

| | 1M rows: time / peak memory | file | 20M rows: time / peak memory | file |
|---|---|---|---|---|
| DuckDB | 2.6 s / 1,842 MB | 112 MB | 41.5 s / 2,663 MB | 2,226 MB |
| Polars | 1.0 s / 771 MB | 113 MB | 18.2 s / 874 MB | 2,217 MB |
| PyArrow | 3.9 s / 177 MB | 130 MB | 77.5 s / 547 MB | 2,570 MB |

**For one question, reading the CSV is faster than any conversion. For the same
question again and again, Parquet mostly is.** The last column says after how many runs
converting and then querying has taken less time than libscanio on the CSV. A
high number, or "never", means that both take about as long.

### 1M rows

| query | libscanio, CSV | DuckDB, Parquet | Polars, Parquet | PyArrow, Parquet | converting pays off after |
|---|---|---|---|---|---|
| count of all rows | 0.021 s | 0.005 s | 0.005 s | 0.043 s | 63 (Polars) |
| count where rate_code_id = 6 | 0.032 s | 0.007 s | 0.007 s | 0.058 s | 42 (Polars) |
| count where trip_distance > 5 | 0.043 s | 0.008 s | 0.011 s | 0.099 s | 32 (Polars) |
| all columns where rate_code_id = 6 | 0.031 s | 0.082 s | 0.046 s | 0.085 s | never |
| 2 columns where trip_distance > 5 | 0.071 s | 0.052 s | 0.055 s | 0.144 s | 66 (Polars) |
| sum(total_amount) by passenger_count | 0.054 s | 0.010 s | 0.015 s | 0.101 s | 27 (Polars) |
| top 10 rows by total_amount | 0.049 s | 0.082 s | 0.110 s | 0.733 s | never |

### 20M rows

| query | libscanio, CSV | libscanio in turns with the others | DuckDB, Parquet | Polars, Parquet | PyArrow, Parquet | converting pays off after |
|---|---|---|---|---|---|---|
| count of all rows | 0.387 s | 0.409 s | 0.019 s | 0.011 s | 0.848 s | 49 (Polars) |
| count where rate_code_id = 6 | 0.553 s | 0.819 s | 0.031 s | 0.019 s | 1.1 s | 35 (Polars) |
| count where trip_distance > 5 | 0.806 s | 0.828 s | 0.045 s | 0.075 s | 1.8 s | 25 (Polars) |
| all columns where rate_code_id = 6 | 0.557 s | 0.840 s | 1.1 s | 0.680 s | 1.5 s | never |
| 2 columns where trip_distance > 5 | 1.2 s | 1.3 s | 0.805 s | 0.953 s | 2.8 s | 62 (Polars) |
| sum(total_amount) by passenger_count | 0.991 s | 1.0 s | 0.068 s | 0.109 s | 1.9 s | 21 (Polars) |
| top 10 rows by total_amount | 0.884 s | 0.932 s | 0.101 s | 1.7 s | 12.9 s | 53 (DuckDB) |

libscanio has two columns because the CSV and the three Parquet files together
are larger than this machine's memory. Run in turns with the others, it may have
to read the CSV from disk again. The first column is libscanio alone, median of
5, as for someone who keeps asking the same file; the last column uses it.

PyArrow's top 10 was measured on its own, median of 10. All 10 answers were right,
but in 4 of the runs the process crashed when it ended.

![20M rows, one question, conversion included](compare-parquet-20m.svg)

## The queries

| query | libscanio (Python) | the same in SQL |
|---|---|---|
| count of all rows | `count(path)` | `SELECT count(*) FROM trips` |
| count where rate_code_id = 6 | `count(path, where="rate_code_id = 6")` | `SELECT count(*) FROM trips WHERE rate_code_id = '6'` |
| count where trip_distance > 5 | `count(path, where="trip_distance > 5")` | `SELECT count(*) FROM trips WHERE trip_distance > 5` |
| all columns where rate_code_id = 6 | `scan_array(path, where="rate_code_id = 6")` | `SELECT * FROM trips WHERE rate_code_id = '6'` |
| 2 columns where trip_distance > 5 | `scan_array(path, columns=["trip_id", "total_amount"], where="trip_distance > 5")` | `SELECT trip_id, total_amount FROM trips WHERE trip_distance > 5` |
| sum(total_amount) by passenger_count | `group_by(path, "passenger_count", "total_amount")` | `SELECT passenger_count, sum(total_amount) FROM trips GROUP BY 1` |
| top 10 rows by total_amount | `topk(path, "total_amount", 10)` | `SELECT * FROM trips ORDER BY total_amount DESC LIMIT 10` |

What each engine runs, line by line: [`bench/compare.py`](../bench/compare.py).

## How it is measured

- Each run is a new process. The time covers the query, not the import. The
  1M-row file is in the page cache; the 20M-row file may be only partly, which is
  why libscanio's times for the same query differ between the 20M tables.
- Engines take turns. The first round is dropped; the tables show the median of
  5 rounds (1M rows) and 3 rounds (20M rows and NDJSON).
- Queries that return rows return them as Python tuples, in every engine.
- Memory is the peak of the whole process, including Python and the engine's
  libraries. It counts file pages that an engine maps, which the system can take
  back, so a high number is not always memory the engine must have.
- DuckDB, Polars and PyArrow read text columns and convert only what a query
  computes on, as libscanio does. DuckDB is given the column names and types, its
  fastest setting. pandas reads only the columns a query needs.

Run it yourself (the file comes from csvql's
[`bench/bench_taxi.sh`](https://github.com/melihbirim/csvql/blob/main/bench/bench_taxi.sh)):

```bash
pip install duckdb polars pyarrow pandas
python3 bench/compare.py sample.csv > results.txt
python3 bench/compare.py sample.csv --ndjson sample.ndjson
python3 bench/compare.py sample.csv --convert . --engines libscanio,duckdb,polars,pyarrow
python3 bench/chart.py "1M rows, 425 MB" chart.svg results.txt
```

## Earlier numbers: the Zig version, Apple M2 Pro

**These numbers were measured on the Zig version (0.2.x and earlier), before
the Rust rewrite. They have not been measured again on the same machine.**

**North star: scan faster, using less memory, than the alternatives.**
Measured, not assumed — same file, same query, same machine, cross-checked
row counts (including one independent `awk` ground truth per fixture,
outside every engine under test) before any number was trusted.

**Fixture:** real NYC taxi trip data (not synthetic) — `sample.csv`
(417MB, 1,000,000 rows, 51 columns), `trips.csv` (8.5GB, 20,000,000 rows,
same schema), and `trips_16gb.csv` (17GB, 40,000,000 rows, same schema
again), all from the [csvql](https://github.com/melihbirim/csvql) repo's
`bench/.taxi-data/`.

**Query:** `WHERE rate_code_id = '6'` — column 6 of 51 (early in the row),
matching 26 of 1,000,000 rows at the 417MB scale (0.0026% selectivity).
Chosen deliberately: a bare single-column count on a narrow synthetic
fixture (the previous version of this page) is a best case for
general-purpose columnar engines, not a fixture libscanio has any
particular edge on. A wide row with an early, highly selective filter is
the case `stop_after_column` (`scanner.rs`) is built for — the per-row
field split stops the instant the WHERE column is captured, so 45 of the
row's 51 columns are never touched.

Time is wall clock, RSS is peak resident set size (physical memory
actually used — see [DESIGN.md](DESIGN.md#what-is-rss)), via
`/usr/bin/time -l` (macOS). Machine: Apple M2 Pro, 16GB RAM. 417MB numbers
are the median of 3 runs; 8.5GB is a single run (each engine there takes
several seconds to tens of seconds — three reps wasn't worth the extra
wait for numbers already this far apart). Engines: `libscanio` (Python +
Node, the real published packages), `duckdb` (`read_csv_auto`, all
columns forced to string — no type inference, same as libscanio, for a
fair comparison), `pyarrow.dataset` (same, forced string column type),
`polars` (`scan_csv(infer_schema=False)`, lazy, `engine="streaming"`).

### 417MB, 1M rows, 51 columns

| engine | time | peak RSS |
|---|---|---|
| **libscanio (Python)** | **0.023s** | 30.1MB |
| **libscanio (Node)** | **0.016s** | 53.6MB |
| polars | 0.122s | 537.7MB |
| duckdb | 0.306s | 238.0MB |
| pyarrow.dataset | 0.785s | 158.9MB |

libscanio wins both axes against all three: 5.3-49x faster, 4-18x less
memory. (Was 0.097s/16.3MB Python, 0.089s/40.3MB Node before a real fix —
`parallelCountRowsWhere()` existed since M9 but was never wired into the
WHERE-filtered count path; see ROADMAP.md.)

### 8.5GB, 20M rows, same schema (20x bigger file)

| engine | time | peak RSS |
|---|---|---|
| **libscanio (Node)** | **1.46s** | 53.7MB |
| **libscanio (Python)** | **1.75s** | 30.2MB |
| duckdb | 3.08s | 393.2MB |
| pyarrow.dataset | 16.03s | 182.0MB |
| polars | 16.63s | 2399.7MB |

libscanio now wins both axes outright, including against duckdb (was
4.03s/4.06s before the same `parallelCountRowsWhere()` wiring fix
mentioned above — this table used to be the one honest loss). RSS barely
moved going from 417MB to 8.5GB (20x the file), while every other
engine's memory scaled with the file: polars 538MB → 2.4GB, pyarrow
159MB → 182MB, duckdb 238MB → 393MB.

### 17GB, 40M rows, same schema (checking the win holds at 2x again)

Not a special case at 8.5GB — same query, same schema, `trips_16gb.csv`:

| engine | time | peak RSS |
|---|---|---|
| **libscanio (Python)** | **3.40s** | 30.2MB |
| duckdb | 7.01s | 460.8MB |

634/40,000,000 rows matched, confirmed against an independent `awk` scan
before either engine's number was trusted (same discipline as every
other row in this doc). libscanio still wins both axes by roughly the
same margin as at 8.5GB — the lead isn't a one-scale fluke.

Row counts matched exactly across every engine, all three fixtures — 26 at
417MB, 317 at 8.5GB, 634 at 17GB — confirmed against an independent `awk`
scan of the raw file before any engine's number was trusted.

### Other query shapes (417MB fixture)

Same rigor, same file, three more shapes: a bare count (no WHERE), a
2-column projection, and all 51 columns — plus schema validation, which
only libscanio has a built-in feature for. All row counts cross-checked;
`invalid=58` matched between libscanio and a naive hand-rolled Python
check.

| query | libscanio (Python) | libscanio (Node) | duckdb | pyarrow.dataset | polars |
|---|---|---|---|---|---|
| `count()`, no WHERE | **0.016s** / **28.1MB** | 0.016s / 50.9MB | 0.299s / 207.3MB | 0.760s / 157.2MB | 0.015s / 473.0MB |
| 2 columns, WHERE rate_code_id=6 | 0.177s / **16.6MB** | 0.352s / 40.4MB | 0.317s / 210.9MB | 0.818s / 161.8MB | **0.124s** / 546.3MB |
| all 51 columns, WHERE rate_code_id=6 | **0.049s** / **29.1MB** | 0.347s / 40.4MB | 0.437s / 298.2MB | 1.330s / 188.2MB | 0.235s / 882.6MB |
| validate (4 rules) | **0.391s** / **16.5MB** | — | n/a | n/a | n/a |

**Honest reading, not spun**: polars is still faster than libscanio on
the 2-column projection (its native Rust column scan is genuinely quick
at that specific shape) — reported as measured, not hidden. The bare
`count()` gap above was closed by a real fix, not a benchmark trick:
`count()` with no WHERE now dispatches to `parallelCountRows()` (already
existed in the parallel module, was simply never wired into the C ABI or
Node binding — see ROADMAP.md) instead of a single-threaded newline scan,
taking Python from 0.059s to 0.016s and Node from 0.050s to 0.016s,
essentially tied with polars now instead of 3-4x behind. libscanio wins
outright, both axes, on the shape its `stop_after_column` design actually
targets: a highly selective WHERE returning full rows. Every shape,
libscanio uses 4-30x less memory than every alternative, including the
one case (2-column projection) it still loses on time. Node's
`scanArray()` with `columns` set falls back to the single-threaded path
(the parallel collector doesn't support projection yet — see
ROADMAP.md), which is why it's slower than Python there.

validate() has no equivalent built into duckdb/pyarrow/polars (schema
rules like `min`/`max`/`required` per column, not just type casting), so
the only real comparison is against a naive hand-rolled Python loop doing
the same four checks: **0.391s vs 5.920s — 15.1x faster**, matching
libscanio's already-documented validation performance
([docs/VALIDATION_PERFORMANCE.md](VALIDATION_PERFORMANCE.md)).

Reproduce:

```bash
python3 bench/real/bench_libscanio.py  <file>   # WHERE rate_code_id=6; _node.js for Node
python3 bench/real/bench_count.py      <file>   # bare count(), no WHERE
python3 bench/real/bench_select2.py    <file>   # 2-column projection + WHERE
python3 bench/real/bench_selectall.py  <file>   # all columns + WHERE
python3 bench/real/bench_validate.py   <file>   # schema validation
```

Each has a `_duckdb.py`/`_pyarrow.py`/`_polars.py` sibling (see
`bench/real/`) except `bench_validate.py`, which has a `_naive.py` sibling
instead (no engine but libscanio has a built-in schema validator). Wrap
any of them in `/usr/bin/time -l` (macOS) or `/usr/bin/time -v` (Linux)
for RSS. Fixtures: `bench/.taxi-data/{sample,trips}.csv` in the
[csvql](https://github.com/melihbirim/csvql) repo.
