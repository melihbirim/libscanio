#!/usr/bin/env python3
"""libscanio against duckdb, polars, pyarrow and pandas: same file, same query.

Every run is one engine and one query in a fresh process. The time covers the
query, not the import. Peak memory covers the whole process, interpreter and
libraries included. Engines take turns, the first round is dropped, the rest
gives the median. A query whose answers differ between engines gets no numbers.

    python3 bench/compare.py trips.csv [--rounds 5] [--engines libscanio,pandas]

The file is NYC taxi data with a header line: csvql's bench/bench_taxi.sh gets it.
With --parquet, the other engines read a Parquet copy of the file (made first if
it does not exist, and timed), while libscanio still reads the CSV:

    python3 bench/compare.py trips.csv --parquet trips.parquet

With --ndjson, every engine reads an NDJSON copy (made first if it does not exist):

    python3 bench/compare.py trips.csv --ndjson trips.ndjson

Needs: pip install duckdb polars pyarrow pandas, and the built Python extension.
"""
import argparse
import importlib.metadata
import json
import os
import statistics
import subprocess
import sys
import time

sys.path.insert(0, os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", "python"))

ENGINES = ["libscanio", "duckdb", "polars", "pyarrow", "pandas"]
QUERIES = {
    "count": "count of all rows",
    "count_eq": "count where rate_code_id = 6",
    "count_gt": "count where trip_distance > 5",
    "rows_few": "all columns where rate_code_id = 6",
    "rows_many": "2 columns where trip_distance > 5",
    "group_by": "sum(total_amount) by passenger_count",
    "topk": "top 10 rows by total_amount",
}


def header(path):
    if path.endswith(".parquet"):
        return []
    with open(path, encoding="utf-8") as f:
        line = f.readline()
    return list(json.loads(line)) if path.endswith(".ndjson") else line.rstrip("\r\n").split(",")


def libscanio(path):
    import libscanio as s
    return {
        "count": lambda: s.count(path),
        "count_eq": lambda: s.count(path, where="rate_code_id = 6"),
        "count_gt": lambda: s.count(path, where="trip_distance > 5"),
        "rows_few": lambda: s.scan_array(path, where="rate_code_id = 6"),
        "rows_many": lambda: s.scan_array(path, columns=["trip_id", "total_amount"], where="trip_distance > 5"),
        "group_by": lambda: [(k, g["sum"]) for k, g in s.group_by(path, "passenger_count", "total_amount").items()],
        "topk": lambda: [[v for k, v in r.items() if k != "_key"] for r in s.topk(path, "total_amount", 10)],
    }


def duckdb(path):
    import duckdb
    # The fastest way found: execute() rather than sql(), which prepares the
    # query twice, and text columns given up front, so nothing is guessed.
    columns = ", ".join(f"'{name}': 'VARCHAR'" for name in header(path))
    t = f"read_csv('{path}', header=true, auto_detect=false, delim=',', quote='\"', escape='\"', columns={{{columns}}})"
    miles, amount = "try_cast(trip_distance AS DOUBLE)", "try_cast(total_amount AS DOUBLE)"
    if path.endswith(".parquet"):
        t = f"read_parquet('{path}')"
    elif path.endswith(".ndjson"):
        t = f"read_ndjson('{path}', columns={{{columns}}})"
    connection = duckdb.connect()
    run = lambda sql: connection.execute(sql).fetchall()
    return {
        "count": lambda: run(f"SELECT count(*) FROM {t}")[0][0],
        "count_eq": lambda: run(f"SELECT count(*) FROM {t} WHERE rate_code_id = '6'")[0][0],
        "count_gt": lambda: run(f"SELECT count(*) FROM {t} WHERE {miles} > 5")[0][0],
        "rows_few": lambda: run(f"SELECT * FROM {t} WHERE rate_code_id = '6'"),
        "rows_many": lambda: run(f"SELECT trip_id, total_amount FROM {t} WHERE {miles} > 5"),
        "group_by": lambda: run(f"SELECT passenger_count, sum({amount}) FROM {t} GROUP BY 1"),
        "topk": lambda: run(f"SELECT * FROM {t} ORDER BY {amount} DESC NULLS LAST LIMIT 10"),
    }


def polars(path):
    import polars as pl
    parquet = path.endswith(".parquet")
    if path.endswith(".ndjson"):
        scan = lambda: pl.scan_ndjson(path, schema=dict.fromkeys(header(path), pl.String))
    else:
        scan = lambda: pl.scan_parquet(path) if parquet else pl.scan_csv(path, infer_schema=False)
    six = pl.col("rate_code_id") == (6 if parquet else "6")
    run = lambda q: q.collect(engine="streaming")
    miles, amount = pl.col("trip_distance").cast(pl.Float64, strict=False), pl.col("total_amount").cast(pl.Float64, strict=False)
    return {
        "count": lambda: run(scan().select(pl.len())).item(),
        "count_eq": lambda: run(scan().filter(six).select(pl.len())).item(),
        "count_gt": lambda: run(scan().filter(miles > 5).select(pl.len())).item(),
        "rows_few": lambda: run(scan().filter(six)).rows(),
        "rows_many": lambda: run(scan().filter(miles > 5).select("trip_id", "total_amount")).rows(),
        "group_by": lambda: run(scan().group_by("passenger_count").agg(amount.sum())).rows(),
        "topk": lambda: run(scan().top_k(10, by=amount)).rows(),
    }


def pyarrow(path):
    if path.endswith(".ndjson"):
        return pyarrow_ndjson(path)
    import pyarrow as pa
    import pyarrow.compute as pc
    import pyarrow.csv as pacsv
    import pyarrow.dataset as ds
    types = dict.fromkeys(header(path), pa.string()) | {"trip_distance": pa.float64(), "total_amount": pa.float64()}

    parquet = path.endswith(".parquet")

    def data(**changed):
        if parquet:
            return ds.dataset(path)
        convert = pacsv.ConvertOptions(column_types=types | changed)
        return ds.dataset(path, format=ds.CsvFileFormat(convert_options=convert))

    six, far = pc.field("rate_code_id") == (6 if parquet else "6"), pc.field("trip_distance") > 5
    rows = lambda table: list(zip(*(c.to_pylist() for c in table.columns)))
    text = {"trip_distance": pa.string(), "total_amount": pa.string()}

    def topk():
        # Two passes, so that only ten rows are ever held whole.
        amounts = data().to_table(columns=["total_amount"])
        best = pc.select_k_unstable(amounts, 10, [("total_amount", "descending")])
        return rows(data(**text).take(best))

    return {
        "count": lambda: data().count_rows(),
        "count_eq": lambda: data().count_rows(filter=six),
        "count_gt": lambda: data().count_rows(filter=far),
        "rows_few": lambda: rows(data(**text).to_table(filter=six)),
        "rows_many": lambda: rows(data(total_amount=pa.string()).to_table(columns=["trip_id", "total_amount"], filter=far)),
        "group_by": lambda: rows(data().to_table(columns=["passenger_count", "total_amount"])
                                 .group_by("passenger_count").aggregate([("total_amount", "sum")])),
        "topk": topk,
    }


def pyarrow_ndjson(path):
    """Values stay text while reading: the JSON reader does not convert them."""
    import pyarrow as pa
    import pyarrow.compute as pc
    import pyarrow.dataset as ds
    import pyarrow.json as pajson
    schema = pa.schema([(name, pa.string()) for name in header(path)])
    options = pajson.ParseOptions(explicit_schema=schema, unexpected_field_behavior="ignore")
    data = lambda: ds.dataset(path, schema=schema, format=ds.JsonFileFormat(parse_options=options))
    number = lambda name: pc.field(name).cast(pa.float64())
    six, far = pc.field("rate_code_id") == "6", number("trip_distance") > 5
    rows = lambda table: list(zip(*(c.to_pylist() for c in table.columns)))

    def topk():
        amounts = data().to_table(columns={"total_amount": number("total_amount")})
        return rows(data().take(pc.select_k_unstable(amounts, 10, [("total_amount", "descending")])))

    return {
        "count": lambda: data().count_rows(),
        "count_eq": lambda: data().count_rows(filter=six),
        "count_gt": lambda: data().count_rows(filter=far),
        "rows_few": lambda: rows(data().to_table(filter=six)),
        "rows_many": lambda: rows(data().to_table(columns=["trip_id", "total_amount"], filter=far)),
        "group_by": lambda: rows(data().to_table(columns={"k": pc.field("passenger_count"), "v": number("total_amount")})
                                 .group_by("k").aggregate([("v", "sum")])),
        "topk": topk,
    }


def pandas(path):
    import pandas as pd
    if path.endswith(".ndjson"):
        return pandas_ndjson(path)
    if path.endswith(".parquet"):
        return pandas_parquet(path)

    def read(*columns, text=()):
        types = {c: str for c in text}
        return pd.read_csv(path, usecols=list(columns), dtype=types, keep_default_na=False,
                           na_values={c: [""] for c in columns if c not in text})

    rows = lambda frame: list(frame.itertuples(index=False, name=None))

    def rows_few():
        frame = pd.read_csv(path, dtype=str, keep_default_na=False)
        return rows(frame[frame["rate_code_id"] == "6"])

    def topk():
        frame = pd.read_csv(path, dtype=str, keep_default_na=False)
        amount = pd.to_numeric(frame["total_amount"], errors="coerce")
        return rows(frame.loc[amount.nlargest(10).index])

    def rows_many():
        frame = read("trip_id", "total_amount", "trip_distance", text=("trip_id", "total_amount"))
        return rows(frame.loc[frame["trip_distance"] > 5, ["trip_id", "total_amount"]])

    def group_by():
        frame = read("passenger_count", "total_amount", text=("passenger_count",))
        return list(frame.groupby("passenger_count")["total_amount"].sum().items())

    return {
        "count": lambda: len(read("trip_id", text=("trip_id",))),
        "count_eq": lambda: int((read("rate_code_id", text=("rate_code_id",))["rate_code_id"] == "6").sum()),
        "count_gt": lambda: int((read("trip_distance")["trip_distance"] > 5).sum()),
        "rows_few": rows_few,
        "rows_many": rows_many,
        "group_by": group_by,
        "topk": topk,
    }


def pandas_parquet(path):
    import pandas as pd
    read = lambda *columns, where=None: pd.read_parquet(path, columns=list(columns) or None, filters=where)
    rows = lambda frame: list(frame.itertuples(index=False, name=None))
    far, six = [("trip_distance", ">", 5)], [("rate_code_id", "==", 6)]

    def topk():
        tenth = read("total_amount")["total_amount"].nlargest(10).iloc[-1]
        return rows(read(where=[("total_amount", ">=", tenth)]).nlargest(10, "total_amount"))

    return {
        "count": lambda: len(read("trip_id")),
        "count_eq": lambda: len(read("rate_code_id", where=six)),
        "count_gt": lambda: len(read("trip_distance", where=far)),
        "rows_few": lambda: rows(read(where=six)),
        "rows_many": lambda: rows(read("trip_id", "total_amount", where=far)),
        "group_by": lambda: list(read("passenger_count", "total_amount")
                                 .groupby("passenger_count", dropna=False)["total_amount"].sum().items()),
        "topk": topk,
    }


def pandas_ndjson(path):
    """read_json has no way to read only some of the columns."""
    import pandas as pd
    read = lambda: pd.read_json(path, lines=True, dtype=False, convert_dates=False)
    number = lambda column: pd.to_numeric(column, errors="coerce")
    rows = lambda frame: list(frame.itertuples(index=False, name=None))

    def where(test, *columns):
        frame = read()
        kept = frame[test(frame)]
        return kept[list(columns)] if columns else kept

    def group_by():
        frame = read()
        return list(number(frame["total_amount"]).groupby(frame["passenger_count"], dropna=False).sum().items())

    def topk():
        frame = read()
        return rows(frame.loc[number(frame["total_amount"]).nlargest(10).index])

    six, far = lambda f: f["rate_code_id"] == "6", lambda f: number(f["trip_distance"]) > 5
    return {
        "count": lambda: len(read()),
        "count_eq": lambda: len(where(six)),
        "count_gt": lambda: len(where(far)),
        "rows_few": lambda: rows(where(six)),
        "rows_many": lambda: rows(where(far, "trip_id", "total_amount")),
        "group_by": group_by,
        "topk": topk,
    }


def make_ndjson(source, target):
    """Every value as text, as in the CSV."""
    import csv
    with open(source, encoding="utf-8", newline="") as f, open(f"{target}.tmp", "w", encoding="utf-8") as out:
        for row in csv.DictReader(f):
            out.write(json.dumps(row, separators=(",", ":")) + "\n")
    os.replace(f"{target}.tmp", target)


def make_parquet(source, target):
    """One copy for all engines, with the columns the queries compute on typed."""
    import duckdb
    columns = ", ".join(f"'{name}': 'VARCHAR'" for name in header(source))
    types = {"rate_code_id": "INTEGER", "passenger_count": "INTEGER", "trip_distance": "DOUBLE", "total_amount": "DOUBLE"}
    casts = ", ".join(f"try_cast({c} AS {t}) AS {c}" for c, t in types.items())
    start = time.perf_counter()
    duckdb.connect().execute(
        f"COPY (SELECT * REPLACE ({casts}) FROM read_csv('{source}', header=true, auto_detect=false, delim=',', "
        f"quote='\"', escape='\"', columns={{{columns}}})) TO '{target}.tmp' (FORMAT parquet, COMPRESSION zstd)")
    os.replace(f"{target}.tmp", target)
    return time.perf_counter() - start


def plain(value):
    """A cell as text, with numbers in one form: 5, 5.0 and "5.00" are the same."""
    if value is None or value != value:
        return ""
    try:
        return repr(float(value))
    except ValueError:
        return value


def answer(query, result):
    """The result in a form that does not depend on row order or on how an
    engine writes an empty cell."""
    if query.startswith("count"):
        return int(result)
    if query == "topk":
        # Rows that tie for the last place may differ, their amounts may not.
        assert all(len(row) == 51 for row in result)
        return sorted(float(row[19]) for row in result)
    if query == "group_by":
        return sorted([plain(k), round(v or 0, 2)] for k, v in result)
    import hashlib
    lines = sorted("\0".join(map(plain, row)) for row in result)
    return [len(lines), hashlib.sha256("\n".join(lines).encode()).hexdigest()]


def peak_mb():
    try:
        with open("/proc/self/status") as f:  # not ru_maxrss: it starts at the parent's size
            return next(int(line.split()[1]) for line in f if line.startswith("VmHWM")) / 1024
    except FileNotFoundError:
        import resource
        return resource.getrusage(resource.RUSAGE_SELF).ru_maxrss / 1024 ** 2


def child(engine, query, path):
    run = globals()[engine](path)[query]
    start = time.perf_counter()
    result = run()
    seconds = time.perf_counter() - start
    peak = peak_mb()
    print(json.dumps([seconds, peak, answer(query, result)]))


def main():
    p = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    p.add_argument("path")
    p.add_argument("--parquet", help="let the other engines read this Parquet copy")
    p.add_argument("--ndjson", help="let every engine read this NDJSON copy")
    p.add_argument("--rounds", type=int, default=5)
    p.add_argument("--engines", default=",".join(ENGINES))
    p.add_argument("--queries", default=",".join(QUERIES))
    a = p.parse_args()
    engines, failed = a.engines.split(","), False
    versions = {e: importlib.metadata.version(e) for e in engines if e != "libscanio"}
    converted = ""
    if a.ndjson:
        if not os.path.exists(a.ndjson):
            make_ndjson(a.path, a.ndjson)
        a.path = a.ndjson
    if a.parquet:
        if not os.path.exists(a.parquet):
            converted = f"Conversion to Parquet with DuckDB: {make_parquet(a.path, a.parquet):.1f} s"
        print(f"libscanio reads CSV; the others read Parquet ({os.path.getsize(a.parquet) / 1e6:.0f} MB). {converted}")
    print(f"{os.path.getsize(a.path) / 1e6:.0f} MB, {os.cpu_count()} cores, Python {sys.version.split()[0]},",
          ", ".join(f"{e} {v}" for e, v in versions.items()), f"\nmedian of {a.rounds}: seconds / peak MB\n")
    print("| query |", " | ".join(engines), "|\n|---" + "|---" * len(engines) + "|")
    for query in a.queries.split(","):
        runs, answers = {e: [] for e in engines}, {}
        for round_ in range(a.rounds + 1):
            for e in engines:
                out = subprocess.run([sys.executable, __file__, "--child", e, query, a.parquet if a.parquet and e != "libscanio" else a.path], capture_output=True, text=True)
                if out.returncode:
                    answers[e] = "failed: " + (out.stderr.strip().splitlines() or [f"signal {-out.returncode}"])[-1]
                    continue
                seconds, peak, answers[e] = json.loads(out.stdout)
                if round_:
                    runs[e].append((seconds, peak))
        good = {e: v for e, v in answers.items() if not str(v).startswith("failed")}
        if any(v != next(iter(good.values())) for v in good.values()):
            failed = True
            print(f"| {QUERIES[query]} | answers differ: {json.dumps(answers)[:900]} |")
            continue
        cells = [f"{statistics.median(s for s, _ in runs[e]):.3f} / {max(m for _, m in runs[e]):.0f}" if runs[e]
                 else str(answers[e]) for e in engines]
        print(f"| {QUERIES[query]} |", " | ".join(cells), "|", flush=True)
    sys.exit(failed)


if __name__ == "__main__":
    if sys.argv[1:2] == ["--child"]:
        child(*sys.argv[2:])
    else:
        main()
