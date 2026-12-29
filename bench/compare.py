#!/usr/bin/env python3
"""libscanio against duckdb, polars, pyarrow and pandas: same file, same query.

Every run is one engine and one query in a fresh process. The time covers the
query, not the import. Peak memory covers the whole process, interpreter and
libraries included. Engines take turns, the first round is dropped, the rest
gives the median. A query whose answers differ between engines gets no numbers.

    python3 bench/compare.py trips.csv [--rounds 5] [--engines libscanio,pandas]

The file is NYC taxi data with a header line: csvql's bench/bench_taxi.sh gets it.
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
    "topk": "top 10 by total_amount",
}


def header(path):
    with open(path, encoding="utf-8") as f:
        return f.readline().rstrip("\r\n").split(",")


def libscanio(path):
    import libscanio as s
    return {
        "count": lambda: s.count(path),
        "count_eq": lambda: s.count(path, where="rate_code_id = 6"),
        "count_gt": lambda: s.count(path, where="trip_distance > 5"),
        "rows_few": lambda: s.scan_array(path, where="rate_code_id = 6"),
        "rows_many": lambda: s.scan_array(path, columns=["trip_id", "total_amount"], where="trip_distance > 5"),
        "group_by": lambda: [(k, g["sum"]) for k, g in s.group_by(path, "passenger_count", "total_amount").items()],
        "topk": lambda: [r["_key"] for r in s.topk(path, "total_amount", 10)],
    }


def duckdb(path):
    import duckdb
    # The fastest way found: execute() rather than sql(), which prepares the
    # query twice, and text columns given up front, so nothing is guessed.
    columns = ", ".join(f"'{name}': 'VARCHAR'" for name in header(path))
    t = f"read_csv('{path}', header=true, auto_detect=false, delim=',', quote='\"', escape='\"', columns={{{columns}}})"
    miles, amount = "try_cast(trip_distance AS DOUBLE)", "try_cast(total_amount AS DOUBLE)"
    connection = duckdb.connect()
    run = lambda sql: connection.execute(sql).fetchall()
    return {
        "count": lambda: run(f"SELECT count(*) FROM {t}")[0][0],
        "count_eq": lambda: run(f"SELECT count(*) FROM {t} WHERE rate_code_id = '6'")[0][0],
        "count_gt": lambda: run(f"SELECT count(*) FROM {t} WHERE {miles} > 5")[0][0],
        "rows_few": lambda: run(f"SELECT * FROM {t} WHERE rate_code_id = '6'"),
        "rows_many": lambda: run(f"SELECT trip_id, total_amount FROM {t} WHERE {miles} > 5"),
        "group_by": lambda: run(f"SELECT passenger_count, sum({amount}) FROM {t} GROUP BY 1"),
        "topk": lambda: [r[0] for r in run(f"SELECT {amount} a FROM {t} ORDER BY a DESC NULLS LAST LIMIT 10")],
    }


def polars(path):
    import polars as pl
    scan = lambda: pl.scan_csv(path, infer_schema=False)
    run = lambda q: q.collect(engine="streaming")
    miles, amount = pl.col("trip_distance").cast(pl.Float64, strict=False), pl.col("total_amount").cast(pl.Float64, strict=False)
    return {
        "count": lambda: run(scan().select(pl.len())).item(),
        "count_eq": lambda: run(scan().filter(pl.col("rate_code_id") == "6").select(pl.len())).item(),
        "count_gt": lambda: run(scan().filter(miles > 5).select(pl.len())).item(),
        "rows_few": lambda: run(scan().filter(pl.col("rate_code_id") == "6")).rows(),
        "rows_many": lambda: run(scan().filter(miles > 5).select("trip_id", "total_amount")).rows(),
        "group_by": lambda: run(scan().group_by("passenger_count").agg(amount.sum())).rows(),
        "topk": lambda: run(scan().select(amount).top_k(10, by="total_amount"))["total_amount"].to_list(),
    }


def pyarrow(path):
    import pyarrow as pa
    import pyarrow.compute as pc
    import pyarrow.csv as pacsv
    import pyarrow.dataset as ds
    types = dict.fromkeys(header(path), pa.string()) | {"trip_distance": pa.float64(), "total_amount": pa.float64()}

    def data(**changed):
        convert = pacsv.ConvertOptions(column_types=types | changed)
        return ds.dataset(path, format=ds.CsvFileFormat(convert_options=convert))

    six, far = pc.field("rate_code_id") == "6", pc.field("trip_distance") > 5
    rows = lambda table: list(zip(*(c.to_pylist() for c in table.columns)))
    text = {"trip_distance": pa.string(), "total_amount": pa.string()}
    return {
        "count": lambda: data().count_rows(),
        "count_eq": lambda: data().count_rows(filter=six),
        "count_gt": lambda: data().count_rows(filter=far),
        "rows_few": lambda: rows(data(**text).to_table(filter=six)),
        "rows_many": lambda: rows(data(total_amount=pa.string()).to_table(columns=["trip_id", "total_amount"], filter=far)),
        "group_by": lambda: rows(data().to_table(columns=["passenger_count", "total_amount"])
                                 .group_by("passenger_count").aggregate([("total_amount", "sum")])),
        "topk": lambda: (lambda t: t.take(pc.select_k_unstable(t, 10, [("total_amount", "descending")]))[0].to_pylist())(
            data().to_table(columns=["total_amount"])),
    }


def pandas(path):
    import pandas as pd

    def read(*columns, text=()):
        types = {c: str for c in text}
        return pd.read_csv(path, usecols=list(columns), dtype=types, keep_default_na=False,
                           na_values={c: [""] for c in columns if c not in text})

    rows = lambda frame: list(frame.itertuples(index=False, name=None))

    def rows_few():
        frame = pd.read_csv(path, dtype=str, keep_default_na=False)
        return rows(frame[frame["rate_code_id"] == "6"])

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
        "topk": lambda: read("total_amount")["total_amount"].nlargest(10).tolist(),
    }


def answer(query, result):
    """The result in a form that does not depend on row order or on how an
    engine writes an empty cell."""
    if query.startswith("count"):
        return int(result)
    if query == "topk":
        return [round(v, 6) for v in result]
    if query == "group_by":
        return sorted([k or "", round(v, 2)] for k, v in result)
    import hashlib
    lines = sorted("\0".join(v or "" for v in row) for row in result)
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
    p.add_argument("--rounds", type=int, default=5)
    p.add_argument("--engines", default=",".join(ENGINES))
    p.add_argument("--queries", default=",".join(QUERIES))
    a = p.parse_args()
    engines, failed = a.engines.split(","), False
    versions = {e: importlib.metadata.version(e) for e in engines if e != "libscanio"}
    print(f"{os.path.getsize(a.path) / 1e6:.0f} MB, {os.cpu_count()} cores, Python {sys.version.split()[0]},",
          ", ".join(f"{e} {v}" for e, v in versions.items()), f"\nmedian of {a.rounds}: seconds / peak MB\n")
    print("| query |", " | ".join(engines), "|\n|---" + "|---" * len(engines) + "|")
    for query in a.queries.split(","):
        runs, answers = {e: [] for e in engines}, {}
        for round_ in range(a.rounds + 1):
            for e in engines:
                out = subprocess.run([sys.executable, __file__, "--child", e, query, a.path], capture_output=True, text=True)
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
