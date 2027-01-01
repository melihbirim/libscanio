"""Tests for libscanio's Python binding — the actual dlopen() path via
ctypes, same reasoning as examples/smoke_test.py: passing Rust tests does
not prove the built shared library works for a real consumer.

No pytest dependency: plain asserts, same convention as csvql's own
python/test_csvql.py.
"""

import os
import sys
import tempfile
from pathlib import Path

sys.path.insert(0, str(Path(__file__).parent.parent))

import libscanio  # noqa: E402

passed = 0
total = 0


def check(label, actual, expected):
    global passed, total
    total += 1
    if actual == expected:
        print(f"PASS  {label}")
        passed += 1
    else:
        print(f"FAIL  {label}\n    expected: {expected!r}\n    actual:   {actual!r}")


def check_raises(label, fn, exc=libscanio.ScanError):
    global passed, total
    total += 1
    try:
        fn()
    except exc:
        print(f"PASS  {label}")
        passed += 1
    except Exception as e:  # noqa: BLE001
        print(f"FAIL  {label}\n    wrong exception: {type(e).__name__}: {e}")
    else:
        print(f"FAIL  {label}\n    no exception raised")


check("shared library reports its optimization mode",
      libscanio.build_mode() in {"Debug", "ReleaseSafe", "ReleaseFast", "ReleaseSmall"}, True)

tmp = tempfile.NamedTemporaryFile(mode="w", suffix=".csv", delete=False)
tmp.write("customer_id,name,revenue\n1,Alice,500\n2,Bob,1500\n3,Carol,2500\n")
tmp.close()
P = tmp.name

try:
    # The exact target shape from the original ask.
    rows = list(libscanio.scan(P, columns=["customer_id", "revenue"], where="revenue > 1000", limit=100))
    check("filtered+projected+limited scan", rows, [
        {"customer_id": "2", "revenue": "1500"},
        {"customer_id": "3", "revenue": "2500"},
    ])

    check("scan with no options returns all columns, all rows", len(list(libscanio.scan(P))), 3)

    all_rows = list(libscanio.scan(P))
    check("default row shape includes every column", set(all_rows[0].keys()), {"customer_id", "name", "revenue"})

    check("limit alone", len(list(libscanio.scan(P, limit=1))), 1)

    check("AND in where", list(libscanio.scan(P, where="revenue > 1000 AND name = Bob")), [
        {"customer_id": "2", "name": "Bob", "revenue": "1500"},
    ])

    check("IN in where", [r["customer_id"] for r in libscanio.scan(P, where="name IN (Alice, Carol)")], ["1", "3"])
    check("IN composes with AND", [r["customer_id"] for r in libscanio.scan(P, where="name IN (Alice, Carol) AND revenue > 1000")], ["3"])
    check("IN with no matches", list(libscanio.scan(P, where="name IN (Zed, Yolanda)")), [])
    check_raises("IN with no values raises", lambda: list(libscanio.scan(P, where="name IN ()")))

    arr = libscanio.scan_array(P, columns=["customer_id", "revenue"], where="revenue > 1000")
    check("scan_array: tuples, filtered+projected", arr, [("2", "1500"), ("3", "2500")])

    arr_dict = libscanio.scan_array(P, columns=["customer_id", "revenue"], where="revenue > 1000", as_dict=True)
    check("scan_array: as_dict", arr_dict, [
        {"customer_id": "2", "revenue": "1500"},
        {"customer_id": "3", "revenue": "2500"},
    ])

    check("scan_array: no matches returns empty list", libscanio.scan_array(P, where="revenue > 99999"), [])
    check("scan_array: no filter returns every row", len(libscanio.scan_array(P)), 3)

    # Regression test for a real use-after-free: scan()'s open logic used
    # to let the ctypes objects backing WHERE predicates (the encoded
    # value bytes, the predicate array, the options struct) go out of
    # scope and get freed the instant the open helper returned, since
    # nothing kept them referenced for the rest of the generator's life.
    # the engine may view that memory rather than copy it
    # — reading it after it's freed is undefined behavior. This was
    # invisible on tiny fixtures (freed bytes often aren't overwritten
    # before the next read, by luck) and only showed up reliably at
    # real-file scale, where enough intervening allocator churn corrupts
    # the freed memory before it's read again. Deliberately forcing that
    # same churn here (bytes objects allocated and discarded between
    # every next() call) makes the bug reproduce on a tiny fixture too,
    # instead of depending on scanning a 417MB file to catch it.
    big = tempfile.NamedTemporaryFile(mode="w", suffix=".csv", delete=False)
    big.write("id,category\n")
    for i in range(500):
        big.write(f"{i},{'even' if i % 2 == 0 else 'odd'}\n")
    big.close()
    try:
        it = libscanio.scan(big.name, where="category = even")
        results = []
        for _ in range(300):
            churn = [bytes(64) for _ in range(500)]  # force allocator reuse of freed memory
            del churn
            try:
                results.append(next(it))
            except StopIteration:
                break
        check("scan() survives allocator churn between rows (UAF regression)", len(results), 250)
    finally:
        os.unlink(big.name)

    check_raises("unknown column in columns raises", lambda: list(libscanio.scan(P, columns=["nope"])))
    check_raises("unknown column in where raises", lambda: list(libscanio.scan(P, where="nope > 5")))
    check_raises("missing file raises", lambda: list(libscanio.scan("/tmp/libscanio_test_does_not_exist.csv")))

    check("schema returns column names in order", libscanio.schema(P), ["customer_id", "name", "revenue"])

    check("count with no filter", libscanio.count(P), 3)
    check("count with a filter", libscanio.count(P, where="revenue > 1000"), 2)

    agg = libscanio.aggregate(P, "revenue")
    check("aggregate: count", agg["count"], 3)
    check("aggregate: sum", agg["sum"], 4500.0)
    check("aggregate: min", agg["min"], 500.0)
    check("aggregate: max", agg["max"], 2500.0)
    check("aggregate: avg", agg["avg"], 1500.0)

    agg_filtered = libscanio.aggregate(P, "revenue", where="revenue > 1000")
    check("aggregate composes with where", agg_filtered["count"], 2)

    top2 = libscanio.topk(P, "revenue", 2)
    check("topk: 2 highest revenue, best first", [r["customer_id"] for r in top2], ["3", "2"])
    check("topk: includes the sort key", top2[0]["_key"], 2500.0)

    bottom1 = libscanio.topk(P, "revenue", 1, descending=False)
    check("topk: ascending", bottom1[0]["customer_id"], "1")

    ordered_asc = libscanio.order_by(P, "revenue")
    check("order_by: ascending, all rows", [r["customer_id"] for r in ordered_asc], ["1", "2", "3"])

    ordered_desc = libscanio.order_by(P, "revenue", descending=True)
    check("order_by: descending", [r["customer_id"] for r in ordered_desc], ["3", "2", "1"])

    ordered_filtered = libscanio.order_by(P, "revenue", where="revenue > 1000", descending=True)
    check("order_by: composes with where", [r["customer_id"] for r in ordered_filtered], ["3", "2"])

    ordered_empty = libscanio.order_by(P, "revenue", where="revenue > 99999")
    check("order_by: empty result set", ordered_empty, [])

    desc = libscanio.describe(P)
    check(
        "describe: basic types",
        {d["column"]: d["type"] for d in desc},
        {"customer_id": "integer", "name": "string", "revenue": "integer"},
    )

    prof = libscanio.profile(P)
    check("profile: columns", prof["columns"], ["customer_id", "name", "revenue"])
    check("profile: row_count", prof["row_count"], 3)
    check("profile: flags revenue as numeric", "revenue" in prof["numeric_columns"], True)
    check("profile: does not flag name as numeric", "name" in prof["numeric_columns"], False)
    check("profile: numeric column has real aggregate", prof["numeric_columns"]["revenue"]["sum"], 4500.0)

    # Repeated scans — same allocator-fault-only-after-repeated-use reasoning as csvql's own test.
    for i in range(200):
        list(libscanio.scan(P, where=f"revenue > {i}"))
    total += 1
    passed += 1
    print("PASS  200 consecutive scans (crosses allocator page boundaries)")
finally:
    os.unlink(P)


# NDJSON and JSON-array coverage — real gap until now: format inference
# (.ndjson/.jsonl/.json -> the NDJSON scanner, sniffed from content for
# .json specifically) happens at the C ABI level with no format option
# exposed to Python at all, so this was "should work, per the core-level
# tests" rather than actually verified through ctypes/dlopen(). Same
# fixture shape as the CSV tests above, for direct comparison.
ndjson_tmp = tempfile.NamedTemporaryFile(mode="w", suffix=".ndjson", delete=False)
ndjson_tmp.write(
    '{"customer_id":"1","name":"Alice","revenue":"500"}\n'
    '{"customer_id":"2","name":"Bob","revenue":"1500"}\n'
    '{"customer_id":"3","name":"Carol","revenue":"2500"}\n'
)
ndjson_tmp.close()
ND = ndjson_tmp.name

json_array_tmp = tempfile.NamedTemporaryFile(mode="w", suffix=".json", delete=False)
json_array_tmp.write(
    '[{"customer_id":"1","name":"Alice","revenue":"500"},'
    '{"customer_id":"2","name":"Bob","revenue":"1500"},'
    '{"customer_id":"3","name":"Carol","revenue":"2500"}]'
)
json_array_tmp.close()
JA = json_array_tmp.name

try:
    check("ndjson: schema", libscanio.schema(ND), ["customer_id", "name", "revenue"])
    check("ndjson: count with no filter", libscanio.count(ND), 3)
    check("ndjson: scan with filter", list(libscanio.scan(ND, where="revenue > 1000")), [
        {"customer_id": "2", "name": "Bob", "revenue": "1500"},
        {"customer_id": "3", "name": "Carol", "revenue": "2500"},
    ])
    check(
        "ndjson: scan_array projected",
        libscanio.scan_array(ND, columns=["customer_id", "revenue"], where="revenue > 1000"),
        [("2", "1500"), ("3", "2500")],
    )
    agg_nd = libscanio.aggregate(ND, "revenue")
    check("ndjson: aggregate sum", agg_nd["sum"], 4500.0)

    # null is empty wherever the key stands, and every call agrees on it.
    null_rows = ['{"a":1,"b":"x"}', '{"a":null,"b":"x"}', '{"b":"x","a":null}', '{"a":"null","b":"x"}']
    for ext, text in ((".ndjson", "\n".join(null_rows)), (".json", "[" + ",\n".join(null_rows) + "]")):
        with tempfile.TemporaryDirectory() as null_dir:
            null_path = os.path.join(null_dir, "nulls" + ext)
            with open(null_path, "w") as f:
                f.write(text)
            check(f"null {ext}: scan", [r["a"] for r in libscanio.scan(null_path)], ["1", "", "", "null"])
            check(f"null {ext}: scan_array", libscanio.scan_array(null_path), [("1", "x"), ("", "x"), ("", "x"), ("null", "x")])
            for value, n in (("null", 1), ("1", 1)):
                check(f"null {ext}: a = {value}, count and scan agree",
                      (libscanio.count(null_path, where=f"a = {value}"), len(libscanio.scan_array(null_path, where=f"a = {value}"))), (n, n))
            check(f"null {ext}: required", [e.row for e in libscanio.validate_report(null_path, {"a": {"required": True}}).errors], [2, 3])

    check("json array: schema", libscanio.schema(JA), ["customer_id", "name", "revenue"])
    check("json array: count with no filter", libscanio.count(JA), 3)
    check("json array: scan with filter", list(libscanio.scan(JA, where="revenue > 1000")), [
        {"customer_id": "2", "name": "Bob", "revenue": "1500"},
        {"customer_id": "3", "name": "Carol", "revenue": "2500"},
    ])
    check(
        "json array: scan_array projected",
        libscanio.scan_array(JA, columns=["customer_id", "revenue"], where="revenue > 1000"),
        [("2", "1500"), ("3", "2500")],
    )
    agg_ja = libscanio.aggregate(JA, "revenue")
    check("json array: aggregate sum", agg_ja["sum"], 4500.0)
finally:
    os.unlink(ND)
    os.unlink(JA)


# describe(): dedicated fixture covering every type category, not just
# the integer/string columns the CSV fixture above happens to have.
describe_tmp = tempfile.NamedTemporaryFile(mode="w", suffix=".csv", delete=False)
describe_tmp.write(
    "id,price,active,created_at,notes\n"
    "1,19.99,true,2023-05-26T22:00:00Z,\n"
    "2,29.50,false,2023-06-01T10:15:30Z,\n"
    "3,9.75,true,2023-07-04T00:00:00Z,\n"
)
describe_tmp.close()
DESC_P = describe_tmp.name
try:
    desc_full = {d["column"]: d["type"] for d in libscanio.describe(DESC_P)}
    check(
        "describe: float/boolean/datetime/empty",
        desc_full,
        {"id": "integer", "price": "float", "active": "boolean", "created_at": "datetime", "notes": "empty"},
    )
finally:
    os.unlink(DESC_P)

alnum_tmp = tempfile.NamedTemporaryFile(mode="w", suffix=".csv", delete=False)
alnum_tmp.write("order_id,amount\nORD001,50\nORD002,1500\n")
alnum_tmp.close()
ALNUM_P = alnum_tmp.name
try:
    check(
        "describe: alphanumeric ID column stays string, not integer",
        {d["column"]: d["type"] for d in libscanio.describe(ALNUM_P)},
        {"order_id": "string", "amount": "integer"},
    )
finally:
    os.unlink(ALNUM_P)


# ---------------------------------------------------------------------
# A row with MORE fields than the header used to raise IndexError out of
# scan(), killing the iteration. Real files hit this. Extra fields get a
# positional colN key, which is
# what the Node client and the scanio CLI emit for the same row.
RAGGED_P = "_test_ragged.csv"
with open(RAGGED_P, "w") as f:
    f.write("id,name,city\n1,Smith,London,EXTRA\n2,Alice,Paris\n3,Bo\n")
try:
    rows = list(libscanio.scan(RAGGED_P))
    check("scan: a row longer than the header does not raise", len(rows), 3)
    check("scan: the extra field is kept under a positional key", rows[0].get("col3"), "EXTRA")
    check("scan: header columns of that row are still correct",
          [rows[0]["id"], rows[0]["name"], rows[0]["city"]], ["1", "Smith", "London"])
    check("scan: a row shorter than the header just omits the missing key",
          sorted(rows[2].keys()), ["id", "name"])
    check("scan: normal rows are untouched", rows[1], {"id": "2", "name": "Alice", "city": "Paris"})

    arr = libscanio.scan_array(RAGGED_P, as_dict=True)
    check("scan_array(as_dict): ragged row does not raise", len(arr), 3)
    check("scan_array(as_dict): header columns still correct", arr[0]["city"], "London")

    check("count: unaffected by ragged rows", libscanio.count(RAGGED_P), 3)
    check("order_by: ragged row does not raise",
          len(libscanio.order_by(RAGGED_P, "id")), 3)
finally:
    os.unlink(RAGGED_P)

# RFC 4180 quoting. The header goes through the same splitter as every
# other row, so a quoted column name has to come back unquoted too.
QUOTED_P = "_test_quoted.csv"
with open(QUOTED_P, "w", encoding="utf-8") as f:
    f.write('id,"name",city\n')
    f.write('1,"Smith, John",London\n')
    f.write('2,"He said ""hi""",Paris\n')
    f.write('3,he said "hi",Berlin\n')
try:
    check("quoted CSV: header quoting is stripped", libscanio.schema(QUOTED_P), ["id", "name", "city"])
    rows = list(libscanio.scan(QUOTED_P))
    check("quoted CSV: a delimiter inside quotes does not split the field", rows, [
        {"id": "1", "name": "Smith, John", "city": "London"},
        {"id": "2", "name": 'He said "hi"', "city": "Paris"},
        {"id": "3", "name": 'he said "hi"', "city": "Berlin"},
    ])
    check("quoted CSV: scan_array agrees with scan",
          libscanio.scan_array(QUOTED_P),
          [("1", "Smith, John", "London"), ("2", 'He said "hi"', "Paris"), ("3", 'he said "hi"', "Berlin")])
    check("quoted CSV: a quoted value is filterable by its real content",
          len(list(libscanio.scan(QUOTED_P, where="name = Smith, John"))), 1)
finally:
    os.unlink(QUOTED_P)

# Records over several lines, in every entry point and next to Python's own reader.
import csv as _csv
MULTI_P = "_test_multiline.csv"
MULTI = [["1", "ACME,\nInc.", "7"], ["2", 'say "hi"\r\n\r\nbye', "9"], ["3", "\n", "8"]] * 30_000
with open(MULTI_P, "w", encoding="utf-8", newline="") as f:
    _csv.writer(f).writerows([["id", "two\nlines", "n"], *MULTI])
try:
    want = [tuple(row) for row in MULTI]
    check("line breaks in quotes: schema", libscanio.schema(MULTI_P), ["id", "two\nlines", "n"])
    check("line breaks in quotes: count", libscanio.count(MULTI_P), len(want))
    check("line breaks in quotes: count with a filter", libscanio.count(MULTI_P, where="n > 7"), 60_000)
    check("line breaks in quotes: scan", [tuple(r.values()) for r in libscanio.scan(MULTI_P)] == want, True)
    check("line breaks in quotes: scan_array", libscanio.scan_array(MULTI_P) == want, True)
    check("line breaks in quotes: scan_array of a column", libscanio.scan_array(MULTI_P, columns=["two\nlines"]) == [(r[1],) for r in want], True)
    check("line breaks in quotes: aggregate", libscanio.aggregate(MULTI_P, "n")["sum"], 24.0 * 30_000)
    check("line breaks in quotes: topk", libscanio.topk(MULTI_P, "n", 1)[0]["two\nlines"], 'say "hi"\r\n\r\nbye')
    check("line breaks in quotes: order_by", [r["id"] for r in libscanio.order_by(MULTI_P, "n")] == ["1"] * 30_000 + ["3"] * 30_000 + ["2"] * 30_000, True)
    check("line breaks in quotes: validate", libscanio.validate(MULTI_P, {"n": {"type": "integer", "max": 9}}), True)
finally:
    os.unlink(MULTI_P)

# A quote that does not end. Every entry point must say so.
BADQ_P = "_test_badquote.csv"
with open(BADQ_P, "w", encoding="utf-8") as f:
    f.write('a,b\n1,"oops\n')
try:
    check_raises("unterminated quote: scan reports it", lambda: list(libscanio.scan(BADQ_P)))
    check_raises("unterminated quote: scan_array reports it", lambda: libscanio.scan_array(BADQ_P))
    check_raises("unterminated quote: aggregate reports it", lambda: libscanio.aggregate(BADQ_P, "b"))
    check_raises("unterminated quote: topk reports it", lambda: libscanio.topk(BADQ_P, "b", 2))
    check_raises("unterminated quote: order_by reports it", lambda: libscanio.order_by(BADQ_P, "b"))
    check_raises("unterminated quote: describe reports it", lambda: libscanio.describe(BADQ_P))
finally:
    os.unlink(BADQ_P)

# ---------------------------------------------------------------------
# Import validation. The rules live in the core, so these tests are also the
# Python client's half of the promise that Node gets the same answers —
# tests/differential_test.py checks the two against each other directly.
VAL_P = "_test_validate.csv"
with open(VAL_P, "w", encoding="utf-8") as f:
    f.write("id,name,amount,status\n")
    f.write("1,Alice,100,new\n")
    f.write("x,Bob,-5,bogus\n")
    f.write("3,,20,paid\n")
VAL_SCHEMA = {
    "id": {"type": "integer", "required": True},
    "name": {"required": True},
    "amount": {"type": "float", "min": 0},
    "status": {"one_of": ["new", "paid", "shipped"]},
}
untidy = os.path.join(tempfile.mkdtemp(), "untidy.csv")
with open(untidy, "w") as f:
    f.write('\n\na,b\n1,"x"tail\n2,5abc\n3,7\n')
check("untidy CSV: blank lines first, text after a quote is kept",
      libscanio.scan_array(untidy), [("1", "xtail"), ("2", "5abc"), ("3", "7")])
check("untidy CSV: text is neither more nor less than a number",
      [libscanio.count(untidy, where=w) for w in ("b > 4", "b <= 9", "b != 7")], [1, 1, 2])
check("untidy CSV: text after a quote is reported",
      libscanio.validate_report(untidy, {"a": {"type": "integer"}}).counts, {"text_after_quote": 1})

try:
    r = libscanio.validate_report(VAL_P, VAL_SCHEMA)
    check("validate: row totals", (r.rows_total, r.rows_valid, r.rows_invalid), (3, 1, 2))
    check("validate: ok is False when any row failed", r.ok, False)
    check("validate: every failure is counted", r.errors_total, 4)
    check("validate: counts are keyed by rule name",
          r.counts, {"bad_type": 1, "below_min": 1, "not_in_set": 1, "missing_required": 1})
    check("validate: an error names the row, column and offending value",
          (r.errors[0].row, r.errors[0].column, r.errors[0].column_name,
           r.errors[0].rule, r.errors[0].value),
          (2, 0, "id", "bad_type", "x"))
    check("validate: a clean run reports ok",
          libscanio.validate_report(VAL_P, {"name": {}}).ok, True)

    # The cap bounds what is STORED, never what is counted — the whole
    # point is that a wholly-broken file still produces a report.
    capped = libscanio.validate_report(VAL_P, {"id": {"type": "integer"}}, max_errors=0)
    check("validate: max_errors=0 falls back to the default, not to zero errors",
          len(capped.errors), 1)
    r2 = libscanio.validate_report(VAL_P, VAL_SCHEMA, max_errors=2)
    check("validate: max_errors caps the stored list", len(r2.errors), 2)
    check("validate: ...but not the totals", r2.errors_total, 4)
    check("validate: ...and says so", r2.truncated, True)

    # validate_iter is the streaming half: the row AND its reasons, so an
    # importer can write both sides in one pass.
    seen = list(libscanio.validate_iter(VAL_P, VAL_SCHEMA))
    check("validate_iter: yields every row, not just the bad ones", len(seen), 3)
    check("validate_iter: a passing row carries no errors", seen[0][1], [])
    check("validate_iter: a failing row carries the row itself",
          seen[1][0], {"id": "x", "name": "Bob", "amount": "-5", "status": "bogus"})
    check("validate_iter: ...and every rule it broke",
          sorted(e.rule for e in seen[1][1]), ["bad_type", "below_min", "not_in_set"])
    check("validate_iter: agrees with validate on which rows are clean",
          sum(1 for _, errs in seen if not errs), r.rows_valid)

    check_raises("validate: an unknown column is an error, not an unenforced rule",
                 lambda: libscanio.validate_report(VAL_P, {"nope": {"required": True}}))
    check_raises("validate: a misspelled rule name is an error too",
                 lambda: libscanio.validate_report(VAL_P, {"id": {"requred": True}}))
    check_raises("validate_iter: same, before any row is yielded",
                 lambda: list(libscanio.validate_iter(VAL_P, {"nope": {}})))

    inferred = libscanio.infer_schema(VAL_P)
    check("infer_schema: names every column", sorted(inferred), ["amount", "id", "name", "status"])
    check("infer_schema: types what it can, leaves the rest open",
          inferred["amount"], {"type": "integer"})
    check("infer_schema: required=True marks them all",
          libscanio.infer_schema(VAL_P, required=True)["id"], {"required": True})
    check("infer_schema: its own output validates the file it came from",
          libscanio.validate_report(VAL_P, inferred).ok, True)
finally:
    os.unlink(VAL_P)

# A blank cell is absent, not badly typed — the rule that keeps a report
# about a sparse column readable.
BLANK_P = "_test_validate_blank.csv"
with open(BLANK_P, "w", encoding="utf-8") as f:
    f.write("id,note\n1,\n2,   \n3,hello\n")
try:
    r = libscanio.validate_report(BLANK_P, {"note": {"type": "integer"}})
    check("validate: blank cells are not type errors", r.errors_total, 1)
    check("validate: ...only the real value is", r.errors[0].value, "hello")
    r = libscanio.validate_report(BLANK_P, {"note": {"required": True}})
    check("validate: required treats a whitespace-only cell as blank", r.errors_total, 2)
finally:
    os.unlink(BLANK_P)

# ---------------------------------------------------------------------
# negate: the complement of a WHERE clause. The property that matters is
# that the two halves PARTITION the file — every row in exactly one, no
# row in both, none lost.
NEG_P = "_test_negate.csv"
with open(NEG_P, "w", encoding="utf-8") as f:
    f.write("id,city,amount\n1,London,10\n2,Paris,20\n3,London,30\n4,Berlin,40\n5,Paris,50\n")
try:
    kept = libscanio.scan_array(NEG_P, where="city = London")
    dropped = libscanio.scan_array(NEG_P, where="city = London", negate=True)
    check("negate: scan_array returns the complement", len(dropped), 3)
    check("negate: the two halves partition the file",
          len(kept) + len(dropped), libscanio.count(NEG_P))
    check("negate: no row appears in both halves",
          set(r[0] for r in kept) & set(r[0] for r in dropped), set())
    check("negate: count agrees with scan_array",
          libscanio.count(NEG_P, "city = London", negate=True), len(dropped))
    check("negate: scan() streams the same rows scan_array() collects",
          [tuple(r.values()) for r in libscanio.scan(NEG_P, where="city = London", negate=True)],
          [tuple(r) for r in dropped])

    # NOT(a AND b) is the negation of the CONJUNCTION, not of each clause —
    # a row failing either half belongs in the complement.
    both = libscanio.scan_array(NEG_P, where="city = London AND amount > 20")
    neither = libscanio.scan_array(NEG_P, where="city = London AND amount > 20", negate=True)
    check("negate: inverts the whole AND-list, not each clause", len(both), 1)
    check("negate: ...so everything else is rejected", len(neither), 4)

    check("negate: with no where, nothing matches", libscanio.count(NEG_P, negate=True), 0)
    check("negate: ...and scan yields nothing", list(libscanio.scan(NEG_P, negate=True)), [])
    check("negate: composes with columns and limit",
          libscanio.scan_array(NEG_P, columns=["city"], where="city = London",
                               limit=2, negate=True),
          [("Paris",), ("Berlin",)])
finally:
    os.unlink(NEG_P)

# A row too short to test the column cannot satisfy the predicate, so it
# belongs with the rejects — the answer an import wants.
NEG_R = "_test_negate_ragged.csv"
with open(NEG_R, "w", encoding="utf-8") as f:
    f.write("a,b\n1,10\n2\n3,30\n")
try:
    check("negate: a truncated row counts as rejected",
          libscanio.count(NEG_R, "b >= 0", negate=True), 1)
    check("negate: ...and is not lost from the partition",
          libscanio.count(NEG_R, "b >= 0") + libscanio.count(NEG_R, "b >= 0", negate=True),
          libscanio.count(NEG_R))
finally:
    os.unlink(NEG_R)


# Batch transport: compare complete values/errors, not only row counts.
import tempfile
import json
with tempfile.TemporaryDirectory() as batch_tmp:
    for fmt in ("csv", "ndjson", "json"):
        bp = os.path.join(batch_tmp, "rows." + fmt)
        records = [{"a": "1", "b": "Zürich"}, {"a": "bad", "b": 'quote"'},
                   {"a": "3", "b": "tail"}, {"a": "4", "b": "last"}]
        with open(bp, "w", encoding="utf-8", newline="") as f:
            if fmt == "csv":
                import csv
                writer = csv.writer(f); writer.writerow(["a", "b"])
                writer.writerows([r["a"], r["b"]] for r in records)
            elif fmt == "ndjson":
                f.write("\n".join(json.dumps(r) for r in records))
            else:
                json.dump(records, f)
        rules = {"a": {"type": "integer", "min": 2}}
        expected = list(libscanio.scan(bp))
        errors = list(libscanio.validate_iter(bp, rules))
        for size in (1, 2, 3, 8192):
            batches = list(libscanio.scan_batches(bp, batch_size=size))
            check(f"{fmt} batches {size}: values/order/retention", [r for b in batches for r in b], expected)
            check(f"{fmt} batches {size}: size bound", all(0 < len(b) <= size for b in batches), True)
            check(f"{fmt} validation batches {size}: full errors",
                  [r for b in libscanio.validate_batches(bp, rules, batch_size=size) for r in b], errors)
        check(f"{fmt} batches: projection/filter/limit/negate",
              [r for b in libscanio.scan_batches(bp, columns=["b"], where="a = 1", negate=True, limit=2) for r in b],
              list(libscanio.scan(bp, columns=["b"], where="a = 1", negate=True, limit=2)))
        check(f"{fmt} batches: byte target", [len(b) for b in libscanio.scan_batches(bp, target_bytes=1)], [1]*4)
        check(f"{fmt} batches: tuple output", [r for b in libscanio.scan_batches(bp, as_dict=False) for r in b],
              [tuple(r.values()) for r in expected])
        check(f"{fmt} batches: empty selection", list(libscanio.scan_batches(bp, where="a = absent")), [])
        for _ in range(10):
            it = libscanio.validate_batches(bp, rules, batch_size=1)
            next(it); it.close()
        for kwargs in ({"batch_size": 0}, {"batch_size": 65537}, {"batch_size": True}, {"target_bytes": 0}):
            check_raises(f"{fmt} invalid batch options {kwargs}", lambda kw=kwargs: list(libscanio.scan_batches(bp, **kw)), ValueError)
    bp = os.path.join(batch_tmp, "ragged.csv")
    with open(bp, "w") as f: f.write("a,b\n1,2,extra\n3\n")
    check("batches: ragged rows", [r for b in libscanio.scan_batches(bp) for r in b], list(libscanio.scan(bp)))
    check("validation batches: ragged errors", [r for b in libscanio.validate_batches(bp, {}) for r in b], list(libscanio.validate_iter(bp, {})))
    with open(bp, "w") as f: f.write('a,b\n1,good\n2,"unterminated\n')
    it = libscanio.scan_batches(bp, batch_size=1)
    check("batches: valid batch before malformed row", next(it), [{"a":"1", "b":"good"}])
    check_raises("batches: malformed row raises", lambda: next(it))
    with open(bp, "w") as f: f.write('a,b\n1,nul\x00tail\n')
    check("batches: embedded NUL preserved", next(libscanio.scan_batches(bp))[0]["b"], "nul\x00tail")


# Native routing preserves every parsed value and error, and never overwrites.
with tempfile.TemporaryDirectory() as tmp_import:
    import csv
    import io
    import json
    source = Path(tmp_import) / 'input.csv'
    good = Path(tmp_import) / 'good.csv'
    bad = Path(tmp_import) / 'bad.jsonl'
    records = [['1', 'Zürich'], ['bad', 'quote"'], ['3', 'comma,value']]
    rules = {'a': {'type': 'integer', 'min': 2}}
    for fmt in ('csv', 'ndjson', 'json'):
        source = Path(tmp_import) / ('input.' + fmt)
        objects = [dict(zip(['a', 'b'], row)) for row in records]
        if fmt == 'csv':
            with open(source, 'w', newline='', encoding='utf-8') as f:
                writer = csv.writer(f); writer.writerow(['a', 'b']); writer.writerows(records)
        else:
            source.write_text(json.dumps(objects) if fmt == 'json' else '\n'.join(map(json.dumps, objects)), encoding='utf-8')
        expected_good = io.StringIO(newline='')
        writer = csv.writer(expected_good); writer.writerow(['a','b'])
        expected_bad = []
        for row, errors in libscanio.validate_iter(str(source), rules):
            values = list(row.values())
            if errors:
                expected_bad.append(json.dumps({'values':values,'errors':[e.as_dict() for e in errors]}, ensure_ascii=False, separators=(',', ':'))+'\n')
            else: writer.writerow(values)
        stats = libscanio.validate_to_files(str(source), rules, str(good), str(bad))
        check(f'{fmt} native import totals', stats, dict(rows_total=3,rows_valid=1,rows_invalid=2,errors_total=2))
        check(f'{fmt} native import accepted bytes', good.read_bytes(), expected_good.getvalue().encode())
        check(f'{fmt} native import rejected bytes', bad.read_bytes(), ''.join(expected_bad).encode())
        good.unlink(); bad.unlink()
    source = Path(tmp_import) / 'input.csv'
    source.write_text('a,b\n1,2,extra\n3\n', encoding='utf-8')
    stats = libscanio.validate_to_files(str(source), {}, str(good), str(bad))
    check('native import retains ragged fields', [json.loads(line)['values'] for line in bad.read_text().splitlines()], [['1','2','extra'],['3']])
    good.unlink(); bad.unlink()
    source.write_text('v\n\n', encoding='utf-8')
    libscanio.validate_to_files(str(source), {}, str(good), str(bad))
    check('native import single empty field CSV', good.read_bytes(), b'v\r\n""\r\n')
    good.unlink(); bad.unlink()
    source.write_text('a,a\n1,2\n', encoding='utf-8')
    libscanio.validate_to_files(str(source), {'a':{'min':5}}, str(good), str(bad))
    check('native import duplicate names retain both values', json.loads(bad.read_text())['values'], ['1','2'])
    good.unlink(); bad.unlink()
    original = source.read_bytes()
    check_raises('native import refuses source overwrite', lambda: libscanio.validate_to_files(str(source), {}, str(source), str(bad)))
    check('native import input untouched', source.read_bytes(), original)
    bad.write_text('keep')
    check_raises('native import refuses existing rejection file', lambda: libscanio.validate_to_files(str(source), {}, str(good), str(bad)))
    check('native import existing output untouched', bad.read_text(), 'keep')
    check('native import removes first output if second open fails', good.exists(), False)
    bad.unlink()
    check_raises('native import identical outputs', lambda: libscanio.validate_to_files(str(source), {}, str(good), str(good)))
    check('native import identical output cleanup', good.exists(), False)
    for data in (b'a,b\n1,ok\n2,"unterminated\n', b'a\n\xff\n'):
        source.write_bytes(data)
        check_raises('native import malformed input', lambda: libscanio.validate_to_files(str(source), {}, str(good), str(bad)))
        check('native import removes partial outputs', (good.exists(),bad.exists()), (False,False))


# Uploaded-byte validation: no output files and only failures cross the ABI.
rules = {"a": {"type": "integer", "required": True}}
for fmt, valid, invalid in [
    ("csv", b"a,b\n1,ok\n2,yes\n", b"a,b\n1,ok\nbad,no\nwrong,yes\n"),
    ("ndjson", b'{"a":1,"b":"ok"}\n', b'{"a":1,"b":"ok"}\n{"a":"bad","b":"no"}\n{"a":"wrong","b":"yes"}\n'),
    ("json", b'[{"a":1,"b":"ok"}]', b'[{"a":1,"b":"ok"},{"a":"bad","b":"no"},{"a":"wrong","b":"yes"}]'),
]:
    check(f'{fmt} fast valid bool', libscanio.validate(valid, rules, format=fmt) is True, True)
    check(f'{fmt} fast invalid bool', libscanio.validate(invalid, rules, format=fmt) is False, True)
    check(f'{fmt} full valid empty', libscanio.validate(valid, rules, mode='full', format=fmt), [])
    failed = libscanio.validate(invalid, rules, mode='full', format=fmt)
    check(f'{fmt} full every failure', [r['values'] for r in failed], [['bad','no'],['wrong','yes']])
    check(f'{fmt} error has no row number', 'row' in failed[0]['errors'][0], False)
    with tempfile.TemporaryDirectory() as td:
        p = Path(td) / ('input.' + fmt)
        p.write_bytes(invalid)
        check(f'{fmt} path parity', libscanio.validate(p, rules, mode='full'), failed)

check('default input format CSV', libscanio.validate(b'a\n1\n', rules), True)
check('header only valid', libscanio.validate(b'a\n', rules), True)
check('full has no failure cap', len(libscanio.validate(b'a\n' + b'bad\n' * 250, rules, mode='full')), 250)
check('fast stops before malformed tail', libscanio.validate(b'a\nbad\n"unterminated', rules), False)
check_raises('full sees malformed tail', lambda: libscanio.validate(b'a\nbad\n"unterminated', rules, mode='full'))
check_raises('fast sees malformed first record', lambda: libscanio.validate(b'a\n"unterminated', rules))
check_raises('empty bytes raise', lambda: libscanio.validate(b'', {}))
check_raises('unknown schema column', lambda: libscanio.validate(b'a\n1\n', {'missing': {}}))
check_raises('bad mode', lambda: libscanio.validate(b'a\n', {}, mode='slow'), ValueError)
check_raises('bad format', lambda: libscanio.validate(b'a\n', {}, format='xml'), ValueError)
check_raises('bad UTF8 even without rules', lambda: libscanio.validate(b'a\n\xff\n', {}))
check('NUL and unicode preserved', libscanio.validate('a\n"é\x00"\n'.encode(), rules, mode='full')[0]['values'], ['é\x00'])
check('ragged fields retained', libscanio.validate(b'a\n1,extra\n', {}, mode='full')[0]['values'], ['1','extra'])
check('duplicate headers retained', libscanio.validate(b'a,a\nbad,2\n', rules, mode='full')[0]['values'], ['bad','2'])
check('large record crosses buffers', libscanio.validate(b'a\n' + b'x' * 200000 + b'\n', rules, mode='full')[0]['values'], ['x' * 200000])


# CPython extension vs the retained C JSON bridge: exact result contracts.
from libscanio import _native, _loader
import ctypes
check('CPython core is ReleaseFast', _native.build_mode(), 'ReleaseFast')
for payload, fmt in [(b'a,b\n1,ok\n-2,\nbad,x\n5,too-long\n1,ok,extra\n', 1),
                     (b'[{"a":1,"b":"ok"},{"a":-2,"b":""},{"a":"bad","b":"x"}]', 2)]:
    sch = {'a': {'type':'integer', 'min':0}, 'b': {'required':True, 'min_len':2, 'max_len':3}}
    lib = _loader.load()
    for full in [False, True]:
        ptr = lib.scanio_validate_outcome(payload, len(payload), json.dumps(sch).encode(), fmt, full)
        if not ptr: raise AssertionError('JSON reference failed')
        try: expected = json.loads(ctypes.string_at(ptr))
        finally: lib.scanio_outcome_free(ptr)
        actual = _native.validate(payload, json.dumps(sch).encode(), fmt, full)
        check(f'CPython/JSON parity format={fmt} full={full}', actual, expected)
        if full:
            original = json.loads(json.dumps(actual))
            for _ in range(100): _native.validate(payload, json.dumps(sch).encode(), fmt, True)
            check('CPython retained output owns its strings', actual, original)
            actual[0]['errors'][0]['rule'] = 'edited'
            check('CPython failures are independent', actual[1:], original[1:])
check_raises('CPython raw input type', lambda: _native.validate('a', b'{}', 1, 0), TypeError)
check_raises('CPython raw format', lambda: _native.validate(b'a', b'{}', 3, 0), ValueError)
check_raises('CPython raw mode', lambda: _native.validate(b'a', b'{}', 1, 2), ValueError)
for _ in range(100):
    try: libscanio.validate(b'a\nbad\n"unfinished', rules, mode='full')
    except libscanio.ScanError: pass
    else: raise AssertionError('malformed tail accepted')
check('CPython usable after partial-result failures', libscanio.validate(b'a\n1\n', rules), True)


# A long native scan must remain interruptible while holding the GIL.
import signal
if hasattr(signal, 'setitimer'):
    payload = b'a\n' + b'1\n' * 2000000
    previous = signal.getsignal(signal.SIGALRM)
    def interrupt_validation(signum, frame):
        raise KeyboardInterrupt
    signal.signal(signal.SIGALRM, interrupt_validation)
    try:
        signal.setitimer(signal.ITIMER_REAL, 0.001)
        check_raises('CPython long scan handles signals', lambda: libscanio.validate(payload, rules), KeyboardInterrupt)
    finally:
        signal.setitimer(signal.ITIMER_REAL, 0)
        signal.signal(signal.SIGALRM, previous)


# Containers must participate in GC once published to mutable Python callers.
import gc
import weakref
class CycleMarker:
    pass
result = libscanio.validate(b'a\nbad\n', rules, mode='full')
check('CPython published containers are GC tracked',
      all(gc.is_tracked(x) for x in [result, result[0], result[0]['values'], result[0]['errors']]), True)
marker = CycleMarker()
reference = weakref.ref(marker)
result[0]['values'].extend([marker, result])
result[0]['errors'].append(result)
del marker, result
gc.collect()
check('CPython caller-created cycles are collected', reference() is None, True)

# Nested JSON: members of objects are columns, lists are JSON text.
import os
import tempfile
nested = [
    '{"id":1,"user":{"name":"Ada","address":{"city":"London"}},"tags":["a", "b"]}',
    '{"user":{"address":{"city":"Oslo"}},"id":2,"tags":null}',
    '{"id":3,"user":null,"new":{"x":1}}',
]
with tempfile.TemporaryDirectory() as directory:
    for suffix, text in [('ndjson', '\n'.join(nested)), ('json', '[' + ','.join(nested) + ']')]:
        path = os.path.join(directory, 'nested.' + suffix)
        with open(path, 'w') as f:
            f.write(text)
        city = 'user.address.city'
        check(f'nested {suffix}: rows', list(libscanio.scan(path)), [
            {'id': '1', 'user.name': 'Ada', city: 'London', 'tags': '["a", "b"]'},
            {'id': '2', 'user.name': '', city: 'Oslo', 'tags': ''},
            {'id': '3', 'user.name': '', city: '', 'tags': ''},
        ])
        check(f'nested {suffix}: where', libscanio.count(path, where=city + ' = Oslo'), 1)
        check(f'nested {suffix}: IN', list(libscanio.scan(path, columns=['id'], where=city + ' IN (Oslo, Rome)')), [{'id': '2'}])
        check(f'nested {suffix}: group_by', list(libscanio.group_by(path, city, 'id')), ['London', 'Oslo', ''])
        check(f'nested {suffix}: topk', [r[city] for r in libscanio.topk(path, 'id', 2)], ['', 'Oslo'])

# A column that is named works if any record has it. A typo is an error.
with tempfile.TemporaryDirectory() as directory:
    for suffix, text in [('ndjson', '\n'.join(nested)), ('json', '[' + ','.join(nested) + ']')]:
        path = os.path.join(directory, 'late.' + suffix)
        with open(path, 'w') as f:
            f.write(text)
        check(f'late column {suffix}: columns', list(libscanio.scan(path, columns=['id', 'new.x'])),
              [{'id': '1', 'new.x': ''}, {'id': '2', 'new.x': ''}, {'id': '3', 'new.x': '1'}])
        check(f'late column {suffix}: where', [list(r) for r in libscanio.scan(path, where='new.x = 1')],
              [['id', 'user.name', 'user.address.city', 'tags']])
        check(f'late column {suffix}: count', libscanio.count(path, where='new.x = 1'), 1)
        for name, call in [('scan', lambda: list(libscanio.scan(path, columns=['usr.id']))),
                           ('scan_array', lambda: libscanio.scan_array(path, where='usr.id = 1')),
                           ('count', lambda: libscanio.count(path, where='usr.id = 1')),
                           ('group_by', lambda: libscanio.group_by(path, 'usr.id', 'id')),
                           ('topk', lambda: libscanio.topk(path, 'usr.id', 1)),
                           ('order_by', lambda: libscanio.order_by(path, 'usr.id')),
                           ('aggregate', lambda: libscanio.aggregate(path, 'usr.id'))]:
            try:
                call()
                message = 'no error'
            except libscanio.ScanError as e:
                message = str(e)
            check(f'late column {suffix}: typo in {name}', "'usr.id'" in message, True)

# A column in a filter can have any name that has no operator in it.
with tempfile.TemporaryDirectory() as directory:
    path = os.path.join(directory, 'names.csv')
    with open(path, 'w') as f:
        f.write('First Name,e-mail\nAda,a=b\nBob,c\n')
    check('where: name with a space', libscanio.count(path, where='First Name = Ada'), 1)
    check('where: name with a dash', libscanio.count(path, where='e-mail=a=b AND First Name IN (Ada, Eve)'), 1)
    check_raises('where: unknown name', lambda: libscanio.count(path, where='Last Name = Ada'))

# group_by gives the same groups in every format, with and without a filter.
import os
import tempfile
records = [('a', 1), ('b', 2), ('a', 3)]
as_json = ['{"k":"%s","v":%d}' % r for r in records]
with tempfile.TemporaryDirectory() as directory:
    for suffix, text in [
        ('csv', 'k,v\n' + ''.join('%s,%d\n' % r for r in records)),
        ('ndjson', '\n'.join(as_json)),
        ('json', '[' + ','.join(as_json) + ']'),
    ]:
        path = os.path.join(directory, 'groups.' + suffix)
        with open(path, 'w') as f:
            f.write(text)
        for where in (None, 'v > 0'):
            groups = libscanio.group_by(path, 'k', 'v', where=where)
            check(f'group_by {suffix} where={where}', {k: (g['count'], g['sum']) for k, g in groups.items()},
                  {'a': (2, 4.0), 'b': (1, 2.0)})

# Rules can name such a column too, in every way to validate.
with tempfile.TemporaryDirectory() as directory:
    late = ['{"id":1}', '{"id":2,"user":{"mail":"a@b"}}', '{"id":3,"user":{"mail":"far too long"}}']
    rule, typo = {'user.mail': {'max_len': 5}}, {'user.mial': {'max_len': 5}}
    good, bad = os.path.join(directory, 'good'), os.path.join(directory, 'bad')
    for suffix, text in [('ndjson', '\n'.join(late)), ('json', '[' + ','.join(late) + ']')]:
        path = os.path.join(directory, 'rules.' + suffix)
        with open(path, 'w') as f:
            f.write(text)
        report = libscanio.validate_report(path, rule)
        check(f'late rule {suffix}: report', [(e.row, e.column_name, e.value) for e in report.errors], [(3, 'user.mail', 'far too long')])
        check(f'late rule {suffix}: fast', libscanio.validate(path, rule), False)
        check(f'late rule {suffix}: bytes', libscanio.validate(text.encode(), {'user.mail': {'max_len': 50}}, format=suffix), True)
        check(f'late rule {suffix}: full', [r['values'] for r in libscanio.validate(path, rule, mode='full')], [['3', 'far too long']])
        check(f'late rule {suffix}: iter', [(row, len(errors)) for row, errors in libscanio.validate_iter(path, rule)],
              [({'id': '1', 'user.mail': ''}, 0), ({'id': '2', 'user.mail': 'a@b'}, 0), ({'id': '3', 'user.mail': 'far too long'}, 1)])
        libscanio.validate_to_files(path, rule, good, bad)
        with open(good, newline='') as f:
            check(f'late rule {suffix}: accepted file', f.read(), 'id,user.mail\r\n1,\r\n2,a@b\r\n')
        os.unlink(good), os.unlink(bad)
        for name, call in [('validate', lambda: libscanio.validate(path, typo)),
                           ('full', lambda: libscanio.validate(path, typo, mode='full')),
                           ('report', lambda: libscanio.validate_report(path, typo)),
                           ('iter', lambda: list(libscanio.validate_iter(path, typo))),
                           ('batches', lambda: list(libscanio.validate_batches(path, typo))),
                           ('to_files', lambda: libscanio.validate_to_files(path, typo, good, bad))]:
            try:
                call()
                message = 'no error'
            except libscanio.ScanError as e:
                message = str(e)
            check(f'late rule {suffix}: a typo in {name} is named', message.endswith("UnknownColumn: 'user.mial'") or message, True)
        check(f'late rule {suffix}: a typo leaves no files', (os.path.exists(good), os.path.exists(bad)), (False, False))

with tempfile.TemporaryDirectory() as td:
    path = os.path.join(td, 'DATA.NDJSON')
    with open(path, 'w', encoding='utf-8-sig') as f:
        f.write('{"a":1}\n{"a":2,"b":3}\n')
    check('upper case extension and byte order mark', (libscanio.schema(path), libscanio.count(path, where='b = 3')), (['a'], 1))
    path = os.path.join(td, 'x.json')
    with open(path, 'w') as f:
        f.write('[{"a":1},{"a":2}] \n')
    check('a list in batches', [list(libscanio.scan_batches(path, batch_size=n)) for n in (1, 2, 3)],
          [[[{'a': '1'}], [{'a': '2'}]]] + [[[{'a': '1'}, {'a': '2'}]]] * 2)
    # A mistake is an error for every function, also behind what it needs.
    for text in ('[{"a":1},{"a":2}] {"a":3}', '[{"a":1},{"a":2},]', '[{"a":1},{"a":2,"c" 3}]', '[{"a":1},{"a":2,"c":oops}]'):
        with open(path, 'w') as f:
            f.write(text)
        for name, call in {
            'scan': lambda: list(libscanio.scan(path, columns=['a'])), 'scan_array': lambda: libscanio.scan_array(path, columns=['a']),
            'scan_batches': lambda: list(libscanio.scan_batches(path, columns=['a'])), 'count': lambda: libscanio.count(path, where='a > 0'),
            'aggregate': lambda: libscanio.aggregate(path, 'a'), 'validate': lambda: libscanio.validate(path, {}),
        }.items():
            check_raises(f'{name} of {text}', call)
    with open(path, 'w') as f:
        json.dump([{'a': float('nan')}, {'a': float('-inf')}], f)
    check('NaN from Python', libscanio.scan_array(path), [('NaN',), ('-Infinity',)])

    path = os.path.join(td, 'ragged.csv')
    with open(path, 'w') as f:
        f.write('a,b\n1,2\n3\n4,5,6\n' + '7,8\n' * 100_000)
    want = [('1', '2'), ('3',), ('4', '5', '6')]
    check('scan_array keeps rows of any length', libscanio.scan_array(path)[:3], want)
    check('scan_array keeps rows of any length, with a limit', libscanio.scan_array(path, limit=3), want)
    check('scan_array keeps rows of any length, as dictionaries', libscanio.scan_array(path, as_dict=True), list(libscanio.scan(path)))
    check('scan_array of some columns fills missing fields', libscanio.scan_array(path, columns=['b'], limit=None)[:3], [('2',), ('',), ('5',)])
    path = os.path.join(td, 'empty.json')
    with open(path, 'w') as f:
        f.write('[]')
    check('an empty array', (libscanio.schema(path), libscanio.scan_array(path, where='a = 1'), libscanio.count(path, where='a = 1'),
                             libscanio.aggregate(path, 'a')['count'], libscanio.validate(path, {'a': {'type': 'integer'}})), ([], [], 0, 0, True))

for text, n in {'a = 1': 1, 'b =': 1, 'b !=': 1, 'a IN(1,2)': 2, 'b = x or y': 0}.items():
    with tempfile.TemporaryDirectory() as td:
        path = os.path.join(td, 'w.csv')
        with open(path, 'w') as f:
            f.write('a,b\n1,\n2,z\n')
        check(f'where {text}', libscanio.count(path, where=text), n)
        for wrong in ('a == 1', 'a <> 1', 'a => 1', 'a = "1"', "a = '1'", "a IN ('1', '2')", 'a = 1 OR a = 2', 'a = 1 and b = z', 'a = 1 or b IN (z)'):
            try:
                got = libscanio.count(path, where=wrong)
            except libscanio.ScanError as e:
                got = 'invalid WHERE' in str(e) or 'unknown column' in str(e)
            check(f'where {wrong} is an error', got, True)

# Out of memory is an exception, and the process goes on. Only Linux enforces
# this limit.
if sys.platform == 'linux':
    import subprocess
    with tempfile.TemporaryDirectory() as td:
        path = os.path.join(td, 'big.csv')
        with open(path, 'w') as f:
            f.write('k,v\n')
            f.writelines(f'key-{i:040},{i}\n' for i in range(400_000))
        code = """if True:
            import resource, sys
            sys.path.insert(0, sys.argv[1])
            import libscanio as s
            path = sys.argv[2]
            s.count(path)
            used = int(open('/proc/self/statm').read().split()[0]) * resource.getpagesize()
            resource.setrlimit(resource.RLIMIT_AS, (used + (24 << 20), -1))
            for f in (lambda: s.scan_array(path), lambda: s.order_by(path, 'v'), lambda: s.topk(path, 'v', 10 ** 6),
                      lambda: s.group_by(path, 'k', 'v')):
                try:
                    f()
                    print('no error')
                except MemoryError:
                    print('MemoryError')
            print(s.count(path))
        """
        root = str(Path(libscanio.__file__).parent.parent)
        done = subprocess.run([sys.executable, '-c', code, root, path], capture_output=True, text=True)
        check('out of memory', (done.stdout.split('\n'), done.returncode), (['MemoryError'] * 4 + ['400000', ''], 0))

print(f"\n{passed}/{total} Python binding tests passed")
sys.exit(0 if passed == total else 1)
