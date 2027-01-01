"""The `scanio` command against an independent implementation in Python.

    cargo build --release && python3 tests/cli_test.py [seed]

Every query runs on a file and through a pipe, and must print the same.
"""
import csv, datetime, io, json, os, random, select, subprocess, sys, tempfile, threading, time
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
SCANIO = os.environ.get("SCANIO", str(ROOT / "target/release" / ("scanio.exe" if os.name == "nt" else "scanio")))
checks = failures = 0


def check(name, got, want):
    global checks, failures
    checks += 1
    if got != want:
        failures += 1
        if failures < 20:
            print(f"FAIL {name}\n  got  {got!r:.600}\n  want {want!r:.600}")


def run(*args, stdin=None):
    p = subprocess.run([SCANIO, *map(str, args)], input=stdin, capture_output=True, stdin=subprocess.DEVNULL if stdin is None else None)
    return p.returncode, p.stdout.decode(), p.stderr.decode()


def to_csv(rows):
    out = io.StringIO()
    csv.writer(out, lineterminator="\n").writerows(rows)
    return out.getvalue()


def parse(text):
    """Rows of CSV. The field of a row with one empty field is not lost."""
    return [row or [""] for row in csv.reader(io.StringIO(text))]


# ── an independent model ─────────────────────────────────────────────

def number(text):
    if not text or text.strip() != text or text.lower().lstrip("+-")[:1] in ("i", "n", ""):
        return None
    try:
        return float(text)
    except ValueError:
        return None


def is_datetime(text):
    try:
        datetime.datetime.strptime(text, "%Y-%m-%d %H:%M:%S" if " " in text else "%Y-%m-%d")
        return True
    except ValueError:
        return False


def shortest(v):
    text = repr(float(v))
    return text[:-2] if text.endswith(".0") else text


def model_stats(names, rows):
    result = [["column", "type", "count", "empty", "min", "max", "avg"]]
    for i, name in enumerate(names):
        values = [r[i] for r in rows if r[i] != ""]
        numbers = [number(v) for v in values]
        low = high = avg = ""
        if not values:
            kind = "empty"
        elif None not in numbers:
            kind = "integer" if all(v.lstrip("+-").isdigit() for v in values) else "float"
            exact = int if kind == "integer" else float
            low, high = min(values, key=exact), max(values, key=exact)
            total = 0.0
            for n in numbers:
                total += n
            avg = shortest(total / len(numbers))
        elif all(v.lower() in ("true", "false") for v in values):
            kind = "boolean"
        elif all(map(is_datetime, values)):
            kind, low, high = "datetime", min(values), max(values)
        else:
            kind = "string"
        result.append([name, kind, str(len(values)), str(len(rows) - len(values)), low, high, avg])
    return result


def model_freq(name, values):
    counts = {}
    for v in values:
        counts[v] = counts.get(v, 0) + 1
    return [[name, "count"]] + [[v, str(n)] for v, n in sorted(counts.items(), key=lambda e: -e[1])]


# ── random tables ────────────────────────────────────────────────────

def random_table(r):
    columns = {
        "id": lambda i: str(9007199254740992 + r.randrange(50)),
        "level": lambda i: r.choice(["error", "info", "warn", ""]),
        "ms": lambda i: r.choice([str(r.randrange(1000)), f"{r.uniform(-50, 50):.3f}"]),
        "when": lambda i: f"2024-0{r.randint(1, 9)}-1{r.randrange(10)} 10:00:00",
        "ok": lambda i: r.choice(["true", "false"]),
        "text": lambda i: r.choice(['a, "b"', "é ü", "x" * 60, "", "7", "two\nlines", '\r\n"a",\n\n1,2\n']),
        "mostly": lambda i: "text" if i == 700 else str(i % 50),
        "nothing": lambda i: "",
    }
    names = r.sample(sorted(columns), r.randint(1, len(columns)))
    n = r.choice([0, 1, 5, 30, 1000, 20_000])
    return names, [[columns[c](i) for c in names] for i in range(n)]


def as_json(r, names, rows, array):
    lines = []
    for i, row in enumerate(rows):
        # A key may be missing in any record but the first.
        record = {c: v for c, v in zip(names, row) if i == 0 or v != "" or r.random() < 0.5}
        lines.append(json.dumps(record))
    return "[" + ",\n".join(lines) + "]" if array else "".join(line + "\n" for line in lines)


def split_files(r, directory, names, rows, kind):
    """The same rows in several files. Not each file has its rows in the same way."""
    cuts = sorted(r.randint(0, len(rows)) for _ in range(r.choice([1, 2, 5, 40])))
    parts = [rows[a:b] for a, b in zip([0] + cuts, cuts + [len(rows)])]
    paths = []
    for i, part in enumerate(parts):
        if kind == "csv":
            order = list(range(len(names)))
            if any(p.stat().st_size for p in paths):
                r.shuffle(order)
            text = to_csv([[row[at] for at in order] for row in [names] + part])
            if not part and i + 1 < len(parts) and r.random() < 0.5:
                text = ""  # the last file has the columns if no other one has
        else:
            # Only the very first record must have all columns.
            text = as_json(r, names, part, r.random() < 0.5)
            if not part:
                text = r.choice(["", "[]", "\n \n"])
        path = directory / f"part{i}.{'csv' if kind == 'csv' else r.choice(['json', 'ndjson', 'jsonl'])}"
        path.write_bytes(text.removesuffix("\n" if r.random() < 0.5 else "").encode())
        paths.append(path)
    return paths


def random_checks(directory, seed, seconds):
    r = random.Random(seed)
    end = time.time() + seconds
    files = 0
    while time.time() < end:
        files += 1
        names, rows = random_table(r)
        kind = r.choice(["csv", "ndjson", "json"]) if rows else "csv"
        text = to_csv([names] + rows) if kind == "csv" else as_json(r, names, rows, kind == "json")
        path = directory / f"t.{kind}"
        path.write_bytes(text.encode())
        several = split_files(r, directory, names, rows, kind)
        unnamed = directory / "t.log"
        unnamed.write_bytes(text.encode())
        column = r.choice(names)
        at = names.index(column)
        where, keep = [], rows
        if r.random() < 0.5 and rows:
            value = r.choice(rows)[at]
            if value.strip() and "," not in value:
                wanted = number(value)
                same = lambda v: v == value if wanted is None or number(v) is None else number(v) == wanted
                negate = r.random() < 0.5
                where = ["--where", f"{column} = {value}"] + ["--not"] * negate
                keep = [row for row in rows if same(row[at]) != negate]
        if len(names) == 1 and kind == "csv" and any(row == [""] for row in rows):
            continue  # Python's csv writes "" for these, which reads back as an empty field
        limit = r.choice([None, 0, 1, 7])
        cut = ["--limit", limit] * (limit is not None)
        queries = [
            ([], cut, [names] + keep[:limit]),
            ([], ["--count"], [[str(len(keep))]]),
            (["stats"], [], model_stats(names, keep)),
            (["freq"], cut, model_freq(column, [row[at] for row in keep])[: None if limit is None else limit + 1]),
        ]
        best = [row for row in keep if number(row[at]) is not None]
        k = 10 if limit is None else limit
        keys = sorted((number(row[at]) for row in best), reverse=True)[:k]
        for command, options, want in queries + [(["top"], cut, keys)]:
            extra = [column] if command in (["freq"], ["top"]) else []
            tail = [*extra, *where, *options]
            outputs = {
                "file": run(*command, path, *tail),
                "pipe": run(*command, "-", *tail, stdin=text.encode()),
                "several files": run(*command, *several, *tail),
                "--from": run(*command, unnamed, *tail, "--from", "csv" if kind == "csv" else "ndjson"),
            }
            for source, (code, out, err) in outputs.items():
                name = f"{seed} {kind} {len(rows)} rows, {source}: {command} {tail}"
                check(name + " code", (code, err), (0, ""))
                got = parse(out)
                if command == ["top"]:
                    check(name + " header", got[0], names)
                    got = got[1:]
                    check(name + " rows exist", all(row in best for row in got), True)
                    got = [number(row[at]) for row in got]
                check(name, got, want)
            check(f"{seed} {command} {tail} the same everywhere", len({o[1] for o in outputs.values()}), 1)
    return files


# ── nested JSON whose columns come late ──────────────────────────────

def random_object(r, depth=0):
    make = lambda: r.choice([None, r.randrange(100), r.random(), "", "text", 'q"\\é', True, [1, {"a": 2}], {}])
    keys = r.sample(["a", "b", "c", "k\"é", "long key"], r.randint(0, 4))
    return {k: random_object(r, depth + 1) if depth < 3 and r.random() < 0.3 else make() for k in keys}


def as_field(value):
    if value is None:
        return ""
    return value if isinstance(value, str) else json.dumps(value)


def leaves(record, prefix=""):
    """Name, value and whether it is an object with members, objects before their members."""
    for key, value in record.items():
        yield prefix + key, value, bool(value) and isinstance(value, dict)
        if isinstance(value, dict):
            yield from leaves(value, prefix + key + ".")


def nested_model(records, kept):
    names = [name for name, _, inner in leaves(records[0]) if not inner]
    late, plain, objects = [n for n, _, inner in leaves(records[0]) if inner], set(), {n for n, _, i in leaves(records[0]) if i}
    values = [{n: as_field(v) for n, v, _ in leaves(r)} for r in kept]
    for record in kept:
        for name, value, inner in leaves(record):
            if name not in late and name not in names:
                late.append(name)
            if inner:
                objects.add(name)
            elif value is not None and value != {}:
                plain.add(name)
    names += [n for n in late if n in plain or n not in objects]
    return model_stats(names, [[v.get(n, "") for n in names] for v in values])


def nested_checks(directory, seed, seconds):
    r = random.Random(seed)
    end = time.time() + seconds
    files = 0
    while time.time() < end:
        files += 1
        usual = {"a": 1, "b": {"c": 2, "a": {"b": "x"}}, "c": None}
        odd = r.choice([0.0005, 0.02, 1])
        n = r.choice([1, 2, 10, 300]) if odd == 1 else 20_000
        records = [{"n": i % 3, **(random_object(r) if r.random() < odd else usual)} for i in range(n)]
        if r.random() < 0.2:
            records[0] = {"n": 0}
        lines = [json.dumps(x, ensure_ascii=r.random() < 0.5) for x in records]
        layout = r.choice(["lines", "list", "pretty", "inside"])
        at = []
        if layout == "pretty":
            indent = r.choice([1, 4, "\t"])
            text = r.choice(["\n", "\r\n", ""]).join(json.dumps(x, indent=indent) for x in records)
            if len(records) > 1 and "\n" not in json.dumps(records[0], indent=indent):
                continue
        elif layout == "inside":
            whole = {"n": [1, {"x": "]}"}], "é\"": {"list": 1, "other": {}, "items": records, "after": [{}]}, "end": 'a"b'}
            text = json.dumps(whole, indent=r.choice([None, 2]))
            at = ["--at", 'é".items']
        else:
            text = "[" + ",".join(lines) + "]" if layout == "list" else "\n".join(lines)
        path = directory / "nested.json"
        path.write_bytes(text.encode())
        cut = r.randint(1, len(records))
        halves = [directory / "half1.ndjson", directory / "half2.json"]
        halves[0].write_text("\n".join(map(json.dumps, records[:cut])))
        halves[1].write_text(json.dumps(records[cut:]))
        kept = [x for x in records if x["n"] == 1]
        for tail, want in [(["--count"], len(records)), (["--where", "n = 1", "--count"], len(kept))]:
            got = {run(path, *at, *tail), run("-", *at, *tail, stdin=text.encode())}
            check(f"nested {seed} {files} {layout} {tail}", got, {(0, f"{want}\n", "")})
        got = {run(path, *at, "--columns", "n"), run("-", *at, "--columns", "n", stdin=text.encode())}
        check(f"nested {seed} {files} {layout} rows", got, {(0, "n\n" + "".join(f"{x['n']}\n" for x in records), "")})
        for where, kept in [([], records), (["--where", "n = 1"], [x for x in records if x["n"] == 1])]:
            want = nested_model(records, kept)
            for source, got in [("file", run("stats", path, *at, *where)), ("pipe", run("stats", "-", *at, *where, stdin=text.encode())),
                                ("two files", run("stats", *halves, *where))]:
                check(f"nested {seed} {files} {layout} {n} rows {source} {where}", (got[0], parse(got[1])), (0, want))
    return files


# ── fixed cases ──────────────────────────────────────────────────────

LOG = ('{"t":"10:01","level":"error","user":{"id":7}}\n{"t":"10:02","level":"info"}\n'
       '{"t":"10:03","level":"error","ms":120}\n{"t":"10:04","level":"warn","ms":7}\n')


def fixed_checks(d):
    log = d / "log.ndjson"
    log.write_text(LOG)
    check("header", run(log, "--columns", "t,user.id"), (0, "t,user.id\n10:01,7\n10:02,\n10:03,\n10:04,\n", ""))
    check("no header", run(log, "--columns", "t", "--limit", 1, "--no-header"), (0, "10:01\n", ""))
    check("late column", run("top", log, "ms", "--limit", 1), (0, "t,level,user.id,ms\n10:03,error,,120\n", ""))
    check("late column in stats", run("stats", log)[1].splitlines()[-1], "ms,integer,2,2,7,120,63.5")
    check("stats as JSON", json.loads(run("stats", log, "--format", "ndjson")[1].splitlines()[-1]),
          {"column": "ms", "type": "integer", "count": 2, "empty": 2, "min": 7, "max": 120, "avg": 63.5})
    check("freq as JSON", run("freq", log, "level", "--format", "ndjson", "--limit", 1)[1], '{"level":"error","count":2}\n')
    check("group", run(log, "--group-by", "level", "--agg", "ms", "--no-header")[1].splitlines()[0], "error,1,120,120,120,120")
    check("unknown column", run("freq", log, "nope")[0], 2)
    check("unknown column in a pipe", run("freq", "-", "nope", stdin=LOG.encode())[0], 2)
    check("unknown CSV column", run("top", "-", "nope", stdin=b"a\n1\n"), (2, "", "scanio: unknown column: nope\n"))
    check("not in the rows read", run(log, "--columns", "t,ms", "--limit", 1), (0, "t,ms\n10:01,\n", "scanio: no column 'ms' in the rows read\n"))
    check("empty pipe", run("-", stdin=b"")[::2], (1, "scanio: cannot open -: EmptyFile\n"))
    check("empty array", run("-", stdin=b"[]"), (0, "\n", ""))
    check("empty array in stats", run("stats", "-", stdin=b"[]"), (0, "column,type,count,empty,min,max,avg\n", ""))
    check("cut-off array in a pipe", run("-", "--count", stdin=b'[{"a":1},')[0], 1)
    check("byte order mark", run("-", stdin=b"\xef\xbb\xbfa,b\n1,2\n")[1], "a,b\n1,2\n")
    check("white space before JSON", run("-", stdin=b" \n" * 300 + b'{"a":1}')[1], "a\n1\n")
    check("CSV that looks like JSON", run("-", "--from", "csv", stdin=b"[a],b\n1,2\n")[1], "[a],b\n1,2\n")
    (d / "stats").write_text("a\n1\n")
    check("a file called stats", run(d / "stats")[1], "a\n1\n")

    late = d / "late.ndjson"
    late.write_text('{"a":1}\n' * 400_000 + '{"a":2,"last":{"x":5}}\n')
    check("a column in the last record", run("stats", late)[1].splitlines()[-1], "last.x,integer,1,400000,5,5,5")
    many = "{}\n" + "\n".join(json.dumps({f"k{i}": 1}) for i in range(100_001))
    check("keys that are data", run("stats", "-", "--from", "json", stdin=many.encode())[::2],
          (1, "scanio: scan failed: TooManyFields: more than 100000 different JSON keys\n"))
    check("many keys", len(run("stats", "-", stdin=many.rpartition("\n")[0].encode())[1].splitlines()), 100_001)

    schema = d / "schema.json"
    schema.write_text('{"a": {"type": "integer"}}')
    data = b"a,b\n1,x\ny,z\n"
    check("report of a pipe", (lambda o: (o[0], json.loads(o[1])["rows_invalid"]))(run("-", "--validate", schema, stdin=data)), (1, 1))
    check("valid rows", run("-", "--validate", schema, "--valid", stdin=data)[1], "a,b\n1,x\n")
    check("invalid rows", run("-", "--validate", schema, "--invalid", "--no-header", stdin=data)[1], "y,z\n")
    named = d / "named.log"
    named.write_text('{"a":1}\n{"a":"x"}\n' * 100_000)
    out = run(named, "--from", "ndjson", "--validate", schema)
    check("--from with --validate", json.loads(out[1])["rows_invalid"], 100_000)

    rows = d / "rows.csv"
    rows.write_text("n,text\n" + "".join(f"{i},value {i}\n" for i in range(50)))
    code, out, err = run(rows, "--format", "table")
    check("table", (code, out.splitlines()[:3], len(out.splitlines())), (0, [" n  text", "--  --------", " 0  value 0"], 22))
    check("table note", err, "scanio: only the first 20 rows. For everything: --format csv\n")
    check("table with a limit", len(run(rows, "--format", "table", "--limit", 30)[1].splitlines()), 32)
    check("table that fits", run(rows, "--format", "table", "--where", "n < 20")[2], "")


def several_checks(d):
    def write(name, text):
        (d / name).write_text(text)
        return d / name

    a, b = write("a.csv", "x,y\n1,p\n5,q\n"), write("b.csv", "y,x\nr,7\ns\n")
    check("columns by name", run(a, b), (0, "x,y\n1,p\n5,q\n7,r\n,s\n", ""))
    check("the order of the files", run(b, a, "--columns", "y"), (0, "y\nr\ns\np\nq\n", ""))
    check("a file twice", run(a, a, "--count"), (0, "4\n", ""))
    check("a limit over files", run(a, b, "--limit", 3), (0, "x,y\n1,p\n5,q\n7,r\n", ""))
    check("top of files", run("top", a, b, "x", "--limit", 2), (0, "x,y\n7,r\n5,q\n", ""))
    check("groups of files", run(a, a, "--group-by", "y", "--agg", "x", "--no-header")[1], "p,2,2,1,1,1\nq,2,10,5,5,5\n")
    check("a forgotten column", run("freq", a, b)[::2], (2, f"scanio: unknown column: {b}\n"))

    other = write("other.csv", "x,z\n1,2\n")
    for args in [[a, b, other, a], [a, other], ["stats", a, b, other], [a, b, other, "--count"]]:
        differs = f"scanio: cannot open {other}: ColumnsDiffer: it does not have the same columns as the files before it\n"
        check(f"other columns {args}", run(*args), (1, "", differs))
    check("a missing file", run(a, d / "gone.csv", "--count"), (1, "", f"scanio: cannot open {d / 'gone.csv'}: FileNotFound\n"))
    broken = write("broken.csv", 'x,y\n1,2\n1,"p\n')
    check("a broken file", run("stats", a, broken), (1, "", f"scanio: scan failed: {broken}: UnterminatedQuote\n"))
    empty = write("empty.csv", "")
    check("empty files", run(empty, a, empty, "--count"), (0, "2\n", ""))
    check("only empty files", run(empty, empty), (1, "", f"scanio: cannot open {empty}: EmptyFile\n"))

    j, k = write("j.ndjson", '{"t":1}\n{"t":2}\n'), write("k.json", '[{"t":3,"late":5}]')
    check("a column of a later file", run(j, k, "--columns", "t,late"), (0, "t,late\n1,\n2,\n3,5\n", ""))
    check("statistics of a later file", run("stats", j, k)[1].splitlines()[-1], "late,integer,1,2,5,5,5")
    check("a column of no file", run(j, k, "--count", "--where", "no = 1")[::2], (2, "scanio: scan failed: UnknownColumn: 'no'\n"))
    check("no records first", run(write("none.json", "[]"), j), (0, "t\n1\n2\n", ""))
    bad = write("bad.ndjson", '{"t":1}\n{"t":}\n')
    for args in [["--count", "--where", "t = 1"], ["--group-by", "t", "--agg", "t"], []]:
        code, _, err = run(j, k, bad, *args)
        check(f"broken JSON {args}", (code, f" failed: {bad}: InvalidJson: line 2: " in err), (1, True))
    code, _, err = run(a, j)
    check("CSV and JSON", (code, err), (2, f"scanio: one of {a} and {j} is CSV and the other JSON. If not, use --from\n"))
    lists = [write(f"list{i}.json", '{"n":1,"items":[{"v":%d}]}' % i) for i in range(3)]
    check("--at in every file", run(*lists, "--at", "items"), (0, "v\n0\n1\n2\n", ""))
    check("--at in every file, counted", run(*lists, "--at", "items", "--count"), (0, "3\n", ""))
    check("--at not in every file", run(lists[0], k, "--at", "items", "--count")[0], 2)
    schema = write("s.json", '{"x": {"type": "integer"}}')
    check("validate one file", run(a, b, "--validate", schema)[2].splitlines()[0], "scanio: ValidateOneFile")
    check("a pipe and a file", run("-", a, stdin=b"x,y\n")[2].splitlines()[0], "scanio: PipeWithFiles")

    if os.name != "nt":
        import resource
        many = [write(f"m{i}.csv", "id,y\n" + f"{i},1\n" * 2000) for i in range(200)]
        few = lambda: resource.setrlimit(resource.RLIMIT_NOFILE, (32, 32))
        for args, want in [
            ([*many, "--count", "--where", "y = 1"], "400000\n"),
            (["freq", *many, "id", "--limit", 3], "id,count\n0,2000\n1,2000\n2,2000\n"),
            ([*many, "--where", "id = 199", "--columns", "y", "--limit", 1], "y\n1\n"),
        ]:
            p = subprocess.run([SCANIO, *map(str, args)], capture_output=True, text=True, preexec_fn=few)
            check("more files than can be open at once", (p.returncode, p.stdout, p.stderr), (0, want, ""))


def untidy_checks(d):
    """CSV that other programs read in different ways."""
    def both(name, text, *args):
        path = d / "untidy.csv"
        path.write_bytes(text)
        got = run(path, *args)
        check(f"{name}: a pipe is like a file", run("-", *args, stdin=text), got)
        return got

    # Python's csv reads text after a closing quote in the same way.
    r = random.Random(5)
    schema = d / "untidy.json"
    schema.write_text('{"a": {"type": "string"}}')
    for n in [5] * 200 + [60_000] * 3:
        pieces = ['x', '"', '""', ',', ' ', '"a"', '"a,b"', 'tail', '1']
        lines = ["".join(r.choices(pieces, k=r.randint(1, 8))) for _ in range(n)]
        lines = [line for line in lines if len(next(csv.reader([line + "\n"]))) <= 3 and closed(line)]
        text = "a,b,c\n" + "".join(line + "\n" for line in lines)
        rows = [next(csv.reader([line])) for line in lines]
        for args, want in [([], rows), (["--columns", "b,a"], [[(row + [""])[1], row[0]] for row in rows]),
                           (["--where", "a = atail"], [row for row in rows if row[0] == "atail"])]:
            code, out, err = both("text after a quote", text.encode(), *args)
            check(f"text after a quote {args}", (code, parse(out)[1:], err), (0, want, ""))
    tail = b'a,b\n1,"x"tail\n2,"y"\n3,"p""q"r\n'
    check("text after a quote is kept", both("tail", tail), (0, 'a,b\n1,xtail\n2,y\n3,"p""qr"\n', ""))
    report = json.loads(both("tail", tail, "--validate", schema)[1])
    check("text after a quote is reported", (report["counts"], [(e["row"], e["column"], e["value"]) for e in report["errors"]]),
          ({"text_after_quote": 2}, [(1, 1, "xtail"), (3, 1, 'p"qr')]))
    check("rows without text after a quote", both("tail", tail, "--validate", schema, "--valid")[1], "a,b\n2,y\n")

    # The rows before one that is wrong are written, however few are left of them.
    for n in [0, 1, 3, 200_000]:
        rows = "1,x\n" * n
        table = "a  b\n-  -\n" + "1  x\n" * n if n else ""
        objects = '{"a":"1","b":"x"}\n' * n
        for name, text, error in [("late.csv", "a,b\n" + rows + '1,"x\n', "UnterminatedQuote\n"),
                                  ("late.ndjson", '{"a":1,"b":"x"}\n' * n + "{oops\n", None)]:
            if n == 0 and name == "late.ndjson":
                continue
            (d / name).write_text(text)
            for args, want in [([], "a,b\n" + rows), (["--limit", "900000"], "a,b\n" + rows), (["--no-header"], rows), (["--where", "a = 1"], "a,b\n" + rows),
                               (["--validate", schema, "--valid"], "a,b\n" + rows), (["--format", "table", "--limit", "900000"], table),
                               (["--format", "ndjson"], objects), (["--count"], ""), (["--validate", schema], ""), (["--group-by", "a", "--agg", "a"], "")]:
                if name == "late.ndjson" and args == ["--count"]:
                    continue  # It does not read the rows.
                for path, stdin in [(d / name, None), ("-", text.encode())]:
                    code, out, err = run(path, *args, stdin=stdin)
                    check(f"rows before an error, {path} {n} {args}", (code, out), (1, want))
                    check(f"and the error, {path} {n} {args}", err.endswith(error) if error else f"InvalidJson: line {n + 1}: " in err, True)
    (d / "typo.ndjson").write_text('{"a":1}\n' * 3)
    check("no rows if the request was wrong", run(d / "typo.ndjson", "--columns", "nope"), (2, "", "scanio: scan failed: UnknownColumn: 'nope'\n"))

    # A CR alone ends a row in other programs. In quotes it is part of the value.
    many = b'1,"x\ry"\r\n2,z\n' * 200_000
    second = d / "second.csv"
    second.write_bytes(b"a,b\n1,x\n")
    for name, rows in [("first", b"1,x\r2,y\n" + many), ("middle", many + b"1,x\r2,y\n" + many), ("last", many + b"1,x\r2,y"), ("few", b"1,x\r2,y\r\n")]:
        for args in [[], ["--count"], ["--columns", "a"], ["--where", "a = 1"], ["--where", "a = 1", "--count"], ["--format", "ndjson"],
                     ["--group-by", "a", "--agg", "b"], ["--validate", schema], ["--validate", schema, "--valid"]]:
            code, _, err = both(name, b"a,b\n" + rows, *args)
            check(f"a CR alone, {name} {args}", (code, err[:8], err.split(": ")[-1]), (1, "scanio: ", "UnsupportedLineEnding\n"))
        for args in [["stats", d / "untidy.csv"], ["freq", d / "untidy.csv", "b"], ["top", d / "untidy.csv", "a"], [second, d / "untidy.csv"], [second, d / "untidy.csv", "--count"]]:
            code, _, err = run(*args)
            check(f"a CR alone, {name} {args}", (code, err[:8], err.split(": ")[-1]), (1, "scanio: ", "UnsupportedLineEnding\n"))
    check("a CR in quotes", both("quoted", b"a,b\n" + many, "--count"), (0, "400000\n", ""))
    check("a CR in quotes is kept", both("quoted", b'a,b\n1,"x\ry"\r\n2,z\r'), (0, 'a,b\n1,"x\ry"\n2,z\n', ""))

    for rows in [b"1,x\n\n2,y\n", b"1,x\n\n2,y\n" + b"3,z\n" * 1_000_000]:
        for start in [b"\n", b"\r\n", b"\n\r\n\n", b"\xef\xbb\xbf\n", b"\n" * 70_000, b"\r\n" * 40_000]:
            plain, blank = b"a,b\n" + rows, start + b"a,b\n" + rows
            for args in [["--count"], ["--columns", "b", "--limit", 3], ["--count", "--where", "b = y"], ["stats"]]:
                if args == ["stats"]:
                    got = [run("stats", "-", stdin=text) for text in (plain, blank)]
                else:
                    got = [both("blank lines", text, *args) for text in (plain, blank)]
                check(f"{len(start)} bytes of blank lines first {args}", got[1], got[0])
    check("a blank line is a row", both("blank", b"a,b\n1,x\n\n2,y\n", "--count")[1], "3\n")
    check("only blank lines", run("-", stdin=b"\n\r\n")[::2], (1, "scanio: cannot open -: EmptyFile\n"))
    (d / "u1.csv").write_bytes(b"\n\na,b\n1,2\n")
    (d / "u2.csv").write_bytes(b"\r\nb,a\r\n3,4\r\n")
    (d / "u3.csv").write_bytes(b"\n\n")
    check("blank lines in several files", run(d / "u3.csv", d / "u1.csv", d / "u3.csv", d / "u2.csv"), (0, "a,b\n1,2\n4,3\n", ""))

    numbers = b"a,b\n1,5abc\n2,7\n3,\n4,abc\n5,-1e3\n"
    for where, want in [("b > 4", "2"), ("b >= 7", "2"), ("b < 6", "5"), ("b <= -1000", "5"), ("b != 7", "1345"), ("b = 7.0", "2"), ("b > abb", "4"), ("b IN (7, abc)", "24")]:
        for negate in [], ["--not"]:
            ids = [i for i in "12345" if (i in want) != bool(negate)]
            check(f"{where} {negate}", both(where, numbers, "--where", where, "--columns", "a", "--no-header", *negate), (0, "".join(i + "\n" for i in ids), ""))

    names = b'"a,1",b,"c ""d"""\n1,2,3\n'
    for columns, want in [('"a,1"', "1"), ('b,"a,1"', "2,1"), (' "a,1" , b ,c "d"', "1,2,3"), ('"c ""d""","b"', "3,2")]:
        check(f"--columns {columns}", both("names", names, "--columns", columns, "--no-header"), (0, want + "\n", ""))
    for columns in ['"a,1', '"b"x', '"b""']:
        check(f"--columns {columns}", both("names", names, "--columns", columns), (2, "", "scanio: bad --columns: a quote that does not enclose a name\n"))
    check("--columns a,1", both("names", names, "--columns", "a,1"), (2, "", "scanio: bad --columns: UnknownColumn\n"))


def closed(line):
    """Whether no quoted field goes on after the line."""
    return len(list(csv.reader([line + "\n", "x\n"]))) == 2


def multiline_checks(d):
    text = b'id,name,kind\n1,"ACME,\nInc.",6\n2,other,6\n'
    path = d / "multi.csv"
    path.write_bytes(text)
    schema = d / "multi.schema"
    schema.write_text('{"id": {"type": "integer", "max": 1}}')
    first = 'id,name,kind\n1,"ACME,\nInc.",6\n'
    for args, want in [
        (["--count"], "2\n"),
        (["--count", "--where", "kind = 6"], "2\n"),
        ([], text.decode()),
        (["--limit", 1], first),
        (["--columns", "name", "--where", "id = 1", "--format", "ndjson"], '{"name":"ACME,\\nInc."}\n'),
        (["--where", "id = 1", "--format", "table"], "id  name        kind\n--  ----------  ----\n 1  ACME, Inc.     6\n"),
        (["--validate", schema, "--valid"], first),
    ]:
        check(f"line break in quotes {args}", (run(path, *args), run("-", *args, stdin=text)), ((0, want, ""),) * 2)
    path.write_bytes(text + b'3,"no end,6\n4,x,6\n')
    for args in [["--count"], ["--count", "--where", "kind = 6"], []]:
        check(f"a quote without an end {args}", (run(path, *args)[0], run("-", *args, stdin=path.read_bytes())[0]), (1, 1))


def big_file_checks(d):
    """A large file is read with every core, a pipe with one. The output is the same."""
    n = 60_000
    texts = ["plain", 'a "b"', "x,y", "two\nlines", "é", ""]
    rows = [[i, texts[i * 7 % 6], i * 31 % 100] for i in range(n)]
    text = io.StringIO()
    csv.writer(text, lineterminator="\n").writerows([["id", "text", "n"], *rows])
    lines = "".join(json.dumps(dict(zip(["id", "text", "n"], row))) + "\n" for row in rows)
    for name, good, bad in [("big.csv", text.getvalue(), '7,"no end\n'), ("big.ndjson", lines, '{"id":}\n')]:
        path = d / name
        path.write_text(good, newline="", encoding="utf-8")
        for args in [[], ["--columns", "n,text"], ["--where", "n < 5"], ["--format", "ndjson"], ["--format", "ndjson", "--no-header", "--where", "n = 3"], ["--no-header"]]:
            got = run(path, *args)
            check(f"{name} {args}", got, run("-", *args, stdin=good.encode()))
            if not args:
                want = [["id", "text", "n"], *([str(v) for v in row] for row in rows)]
                check(f"{name} is what it was", list(csv.reader(io.StringIO(got[1], newline=""))) == want, True)
        path.write_text(good + bad + ("" if name == "big.csv" else good), newline="", encoding="utf-8")
        got = run(path)
        check(f"{name} with a mistake", (got[0], got[1]), (1, run("-", stdin=good.encode())[1]))


def both(d, text, *args):
    """Runs on a file and on a pipe, which must say the same."""
    (d / "x.json").write_bytes(text.encode())
    a = run(args[0], d / "x.json", *args[1:]) if args and args[0] in ("stats", "freq", "top") else run(d / "x.json", *args)
    b = run(args[0], "-", *args[1:], "--from", "json", stdin=text.encode()) if args and args[0] in ("stats", "freq", "top") else run("-", *args, "--from", "json", stdin=text.encode())
    a = (a[0], a[1], a[2].replace(str(d / "x.json"), "-"))
    check(f"file and pipe {text[:60]!r} {args}", a, b)
    return a


def shape_checks(d):
    pretty = '{\n  "a": 1,\n  "b": {\n    "c": [\n      1,\n      2\n    ]\n  }\n}\n'
    check("one object", both(d, pretty, "--columns", "a"), (0, "a\n1\n", ""))
    check("several objects", both(d, pretty * 3 + '{"a":5}\n{"a":6}', "--columns", "a"), (0, "a\n1\n1\n1\n5\n6\n", ""))
    check("a brace on the next line", both(d, '\n {"a":\n{"b":1}}\n')[1], "a.b\n1\n")
    check("a comma first", both(d, '{"a":1\n,"b":2}')[1], "a,b\n1,2\n")
    inside = '{"meta": {"n": 2, "rows": 5},\n "data": {"rows": [\n {"a":1},\n {"a":2}\n ], "x": "]"}\n}\n'
    check("a list inside", both(d, inside, "--at", "data.rows"), (0, "a\n1\n2\n", ""))
    check("a limit in a list inside", both(d, inside, "--at", "data.rows", "--limit", 1), (0, "a\n1\n", ""))
    check("an empty list inside", both(d, '{"r": []}', "--at", "r", "--count"), (0, "0\n", ""))
    check("a key with a point", both(d, '{"a.b": [{"x":1}]}', "--at", "a.b")[1], "x\n1\n")
    for at in ["nope", "meta", "meta.n", "data", "meta.rows"]:
        check(f"no list {at}", both(d, inside, "--at", at),
              (2, "", f"scanio: cannot open -: UnknownList: --at {at}: the input is not a JSON object with a list of that name\n"))
    many = "\n".join('{"rows":[{"a":%d}]}' % i for i in range(3))
    for args in [(), ("--count",), ("--where", "a > 0", "--count"), ("stats",), ("--group-by", "a", "--agg", "a")]:
        got = both(d, many, *args, "--at", "rows")
        check(f"--at with several objects {args}", (got[0], "SeveralObjects" in got[2]), (2, True))
    schema = d / "at_schema.json"
    schema.write_text('{"a": {"type": "integer", "max": 1}}')
    check("--at with --validate", json.loads(both(d, inside, "--at", "data.rows", "--validate", schema)[1])["rows_invalid"], 1)
    big = json.dumps({"rows": [{"a": i, "pad": "x" * 50} for i in range(60_000)], "z": 1}, indent=1)
    check("--at with --validate on every core", json.loads(both(d, big, "--at", "rows", "--validate", schema)[1])["rows_invalid"], 59_998)

    good = '{"a":1}\n'
    filler = "".join(json.dumps({"a": i, "pad": "x" * 90}) + "\n" for i in range(20_000))
    for text, args, line, what in [
        (good * 2 + '{"a" 1}\n' + good, (), 3, "expected : after a key"),
        (filler + '{"a":1 "b":2}\n' + filler, ("stats",), 20_001, "expected a comma or } after a value"),
        (filler + "null\n", ("stats",), 20_001, "expected an object"),
        ('{"a":1\n' + filler, (), 1, "expected a comma or } after a value"),
        ('{"a":1,\n' + filler, (), 2, "expected a key in double quotes"),
        ('{"a":"x\n' + filler, (), 1, "a string without its closing quote on the same line"),
        ('{\n "a": [1,\n 2\n}\n', (), 3, "expected a comma or ] after a value"),
        (pretty + '{\n  "a" 1\n}\n', (), 11, "expected : after a key"),
        ('{\n "a": 1\n', (), 2, "an object without its closing }"),
        ("[\n" + good + ",\n1]", ("stats",), 4, "expected an object after a comma"),
        ("[\n" + good + good + "]", ("stats",), 3, "expected a comma or ] after an object"),
        ("[" + good + "]\nx", ("stats",), 3, "text after the end of the list"),
        (good + '{"a":1}{"a":2}\n', ("--columns", "a"), 2, "text after the end of the object"),
        (good + '{"a":1,"b":oops}\n', ("--columns", "a"), 2, "a value that is not a string, a number, true, false or null"),
        (filler + '{"a":1,"b":"\t"}\n', ("--where", "a = 1", "--count"), 20_001, "a tab or another control character in a string, without an escape"),
        ("[\n" + good, ("stats",), 3, "a list without its closing ]"),
        ("[" + filler.replace("}\n", "},\n") + '{"a"}\n]', ("stats",), 20_001, "expected : after a key"),
        ('{"x":\n1 "r":[]}', ("--at", "r"), 2, "expected a comma or } after a value"),
        ('{"r":[\n{"a":1}]\n "x":1}', ("--at", "r"), 3, "expected a comma or } after a value"),
        ('{"r":[\n{"a":1}]}\nx', ("stats", "--at", "r"), 3, "text after the end of the object"),
    ]:
        code, _, err = both(d, text, *args)
        check(f"mistake {text[:40]!r} {args}", (code, err.partition("InvalidJson: ")[2]), (1, f"line {line}: {what}\n"))
    schema.write_text('{"a": {}}')
    check("a mistake with --validate", both(d, filler + '{"a" 1}', "--validate", schema)[2],
          "scanio: validate failed: InvalidJson: line 20001: expected : after a key\n")


def damaged_json_checks(d, r, n):
    """A damaged record is an error for every question, whatever it asks for."""
    first = {"a": 1, "b": "x", "c": {"d": [1, {"e": None}], "f": -0.5e3}, "g": True}

    def value(depth=0):
        kinds = [lambda: r.randint(-99, 99), lambda: r.random() * 1e9, lambda: r.choice([True, False, None, float("nan"), float("-inf")]),
                 lambda: r.choice(["", 'x"y', "\u00e9\n", "\\", "some longer text here"])]
        if depth < 3:
            kinds += [lambda: [value(depth + 1) for _ in range(r.randint(0, 3))], lambda: {k: value(depth + 1) for k in r.sample("abcd", r.randint(0, 3))}]
        return r.choice(kinds)()

    def is_records(text, is_list):
        try:
            value = json.loads(text)
        except ValueError:
            return False
        return all(isinstance(x, dict) for x in value) if is_list else isinstance(value, dict)

    for i in range(n):
        record = first if r.random() < 0.6 else {k: value() for k in r.sample("abcgh", r.randint(0, 5))}
        text = json.dumps(record, separators=r.choice([(",", ":"), (", ", ": "), (" ,\t", " : ")]))
        for _ in range(r.choice([0, 1, 1, 1, 2])):
            at = r.randrange(len(text))
            c = r.choice('{}[]",:01.-+eEtnfNI \\u\t\x01')
            text = r.choice([text[:at] + c + text[at + 1:], text[:at] + c + text[at:], text[:at] + text[at + 1:] or " "])
        # Python accepts half of a surrogate pair.
        if not text.strip() or "\\ud" in text.lower():
            continue
        in_list = f"[{json.dumps(first)},{text}]"
        for whole, valid in [(json.dumps(first) + "\n" + text + "\n", is_records(text, False)), (in_list, is_records(in_list, True))]:
            args = r.choice([("--columns", "a"), (), ("stats",), ("--where", "a != zz", "--count"), ("freq", "a")])
            code, _, err = both(d, whole, *args)
            check(f"damaged {whole!r} {args}", (code, "InvalidJson: line" in err), (0, False) if valid else (1, True))


def live_check():
    """A row is shown when it arrives, not when the pipe ends."""
    for first, second, want in [
        ("a,b\n1,2\n", "3,4\n", ["a,b", "1,2", "3,4"]),
        ('{"a":1}\n', '{"a":2}\n', ["a", "1", "2"]),
        ('[{"a":1}', ',{"a":2}]', ["a", "1", "2"]),
        ('[{"a":1},\n', '{"a":2}]', ["a", "1", "2"]),
        ('{\n"a":1\n}\n', '{\n"a":2\n}\n', ["a", "1", "2"]),
    ]:
        p = subprocess.Popen([SCANIO, "-"], stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True)
        killer = threading.Timer(20, p.kill)
        killer.start()
        p.stdin.write(first)
        p.stdin.flush()
        got = [p.stdout.readline().strip() for _ in range(2)]
        p.stdin.write(second)
        p.stdin.close()
        got.append(p.stdout.readline().strip())
        killer.cancel()
        check(f"live {first!r}", (got, p.wait()), (want, 0))


def terminal_check(d):
    if os.name == "nt":
        return
    import fcntl, pty, struct, termios
    path = d / "wide.csv"
    path.write_text(",".join(f"column{i}" for i in range(30)) + "\n" + (",".join("1" * 30) + "\n") * 40)
    for args, columns, lines, last in [
        ([path], 60, 23, "scanio: only the first 20 rows, 24 more columns do not fit. For everything: --format csv"),
        ([path, "--format", "csv"], 60, None, None),
        (["stats", path], 80, 32, None),
    ]:
        main, side = pty.openpty()
        fcntl.ioctl(side, termios.TIOCSWINSZ, struct.pack("HHHH", 24, columns, 0, 0))
        p = subprocess.Popen([SCANIO, *map(str, args)], stdout=side, stderr=side, stdin=subprocess.DEVNULL)
        os.close(side)
        out = b""
        try:
            while chunk := os.read(main, 65536):
                out += chunk
        except OSError:
            pass
        os.close(main)
        p.wait()
        shown = out.decode().replace("\r\n", "\n").splitlines()
        if lines:
            table = shown[:-1] if last else shown
            check(f"terminal {args} width", max(map(len, table)) <= columns, True)
            check(f"terminal {args}", (len(shown), last or shown[-1]), (lines, shown[-1]))
        else:
            check(f"terminal {args}", len(shown), 41)
    # Rows of a pipe are in the terminal before the pipe ends, and end after 20.
    main, side = pty.openpty()
    p = subprocess.Popen([SCANIO, "-"], stdin=subprocess.PIPE, stdout=side, stderr=side)
    # side stays open: when nothing has it open, macOS drops what was not read yet.
    killer = threading.Timer(20, p.kill)
    killer.start()
    p.stdin.write(b"name,n\nabc,1\n")
    p.stdin.flush()
    out = b""
    while out.count(b"\n") < 3 and select.select([main], [], [], 20)[0]:
        out += os.read(main, 65536)
    check("live table", out.decode().replace("\r", ""), "name  n\n----  -\nabc   1\n")
    p.stdin.write(b"abc,2\n" * 30)
    p.stdin.flush()  # but not closed
    check("a live table ends", p.wait(), 0)
    killer.cancel()
    out = b""
    while select.select([main], [], [], 1)[0]:
        out += os.read(main, 65536)
    check("live table rows", out.decode().count("abc"), 19)
    os.close(main)
    os.close(side)
    p = subprocess.Popen(f"'{SCANIO}' '{path}' --format csv | head -1; echo ${{PIPESTATUS[0]}}", shell=True, executable="/bin/bash",
                         stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True)
    check("head", p.communicate()[0].splitlines()[1], "0")


if __name__ == "__main__":
    seed = int(sys.argv[1]) if len(sys.argv) > 1 else 1
    seconds = float(sys.argv[2]) if len(sys.argv) > 2 else 15
    with tempfile.TemporaryDirectory() as directory:
        fixed_checks(Path(directory))
        shape_checks(Path(directory))
        several_checks(Path(directory))
        multiline_checks(Path(directory))
        untidy_checks(Path(directory))
        big_file_checks(Path(directory))
        damaged_json_checks(Path(directory), random.Random(seed), 150)
        live_check()
        terminal_check(Path(directory))
        files = random_checks(Path(directory), seed, seconds) + nested_checks(Path(directory), seed, seconds)
    print(f"{checks - failures}/{checks} checks of the command passed, {files} random files")
    sys.exit(failures > 0)
