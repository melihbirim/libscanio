#!/usr/bin/env python3
"""Every function of include/libscanio.h, called through the built library.

Usage: python3 tests/c_abi_test.py   (after cargo build --release)
"""
import ctypes
import json
import os
import re
import sys
import tempfile
import unittest
from ctypes import byref

REPO = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
sys.path.insert(0, os.path.join(REPO, "python"))
from libscanio._loader import CAgg, CImportStats, COptions, CPredicate, load  # noqa: E402

lib = load()
EQ, NEQ, GT, GTE, LT, LTE, IN = range(7)
PEOPLE = "id,city,amount\n1,Austin,50\n2,Austin,1500\n3,Denver,2500\n4,Boston,9\n"
INTEGER_ID = b'{"id":{"type":"integer"}}'


def strings(values):
    return (ctypes.c_char_p * len(values))(*values)


def predicate(column, op, value):
    if op == IN:
        return CPredicate(column, op, b"", strings(value), len(value))
    return CPredicate(column, op, value, None, 0)


def options(where=(), columns=None, limit=-1, max_column=-1, negate=0):
    cols = (ctypes.c_size_t * len(columns))(*columns) if columns else None
    preds = (CPredicate * len(where))(*(predicate(*p) for p in where)) if where else None
    return COptions(cols, len(columns or ()), preds, len(where), limit, max_column, negate)


def last_error():
    return lib.scanio_last_error()


class CAbi(unittest.TestCase):
    def setUp(self):
        self.dir = tempfile.TemporaryDirectory()
        self.addCleanup(self.dir.cleanup)
        self.people = self.file("people.csv", PEOPLE)

    def path(self, name):
        return os.path.join(self.dir.name, name).encode()

    def file(self, name, text):
        with open(self.path(name), "w", encoding="utf-8", newline="") as f:
            f.write(text)
        return self.path(name)

    def open(self, path=None, **opts):
        ctx = lib.scanio_open(path or self.people, byref(options(**opts)))
        self.assertTrue(ctx, last_error())
        self.addCleanup(lib.scanio_close, ctx)
        return ctx

    def validator(self, path, schema=INTEGER_ID):
        v = lib.scanio_validator_open(path, schema)
        self.assertTrue(v, last_error())
        self.addCleanup(lib.scanio_validator_close, v)
        return v

    @staticmethod
    def rows(ctx, step=None, *extra):
        step = step or lib.scanio_next
        fields, n, out = ctypes.POINTER(ctypes.c_char_p)(), ctypes.c_size_t(), []
        while (rc := step(ctx, byref(fields), byref(n), *extra)) == 1:
            out.append([fields[i] for i in range(n.value)])
        assert rc == 0, last_error()
        return out

    def ids(self, **opts):
        return [r[0] for r in self.rows(self.open(**opts))]

    def test_every_declared_function_is_exported(self):
        with open(os.path.join(REPO, "include", "libscanio.h"), encoding="utf-8") as f:
            names = set(re.findall(r"\b(scanio_\w+)\s*\(", re.sub(r"/\*.*?\*/", "", f.read(), flags=re.S)))
        self.assertGreater(len(names), 35)
        self.assertEqual([n for n in names if not hasattr(lib, n)], [])

    def test_options(self):
        self.assertEqual(self.ids(), [b"1", b"2", b"3", b"4"])
        self.assertEqual(self.rows(lib.scanio_open(self.people, None))[0], [b"1", b"Austin", b"50"])
        self.assertEqual(self.ids(where=[(2, GT, b"1000")]), [b"2", b"3"])
        self.assertEqual(self.ids(where=[(2, GT, b"1000")], limit=1), [b"2"])
        self.assertEqual(self.ids(where=[(1, IN, [b"Denver", b"Boston"])]), [b"3", b"4"])
        self.assertEqual(self.ids(where=[(1, EQ, b"Austin"), (2, LTE, b"50.0")]), [b"1"])
        self.assertEqual(self.ids(where=[(1, NEQ, b"Austin")], negate=1), [b"1", b"2"])
        self.assertEqual(self.ids(negate=1), [])
        self.assertEqual(self.rows(self.open(columns=[2, 0], limit=1)), [[b"50", b"1"]])
        self.assertEqual(self.rows(self.open(columns=[0], where=[(1, EQ, b"Denver")], max_column=1)), [[b"3"]])

    def test_columns(self):
        ctx = self.open()
        self.assertEqual(lib.scanio_n_columns(ctx), 3)
        self.assertEqual(lib.scanio_column_name(ctx, 1), b"city")
        self.assertIsNone(lib.scanio_column_name(ctx, 3))
        self.assertEqual(lib.scanio_column_index(ctx, b"amount"), 2)
        self.assertEqual(lib.scanio_column_index(ctx, b"nope"), ctypes.c_size_t(-1).value)

    def test_errors(self):
        self.assertIsNone(lib.scanio_open(self.path("missing.csv"), None))
        self.assertIn(b"FileNotFound", last_error())
        ctx = self.open(self.file("bad.csv", 'a\n1\n"2\n'))
        fields, n = ctypes.POINTER(ctypes.c_char_p)(), ctypes.c_size_t()
        self.assertEqual(lib.scanio_next(ctx, byref(fields), byref(n)), 1)
        self.assertEqual(lib.scanio_next(ctx, byref(fields), byref(n)), -1)
        self.assertIn(b"UnterminatedQuote", last_error())

    def test_count(self):
        self.assertEqual(lib.scanio_count(self.open()), 4)
        self.assertEqual(lib.scanio_count(self.open(where=[(2, LT, b"100")])), 2)

    def test_aggregate(self):
        agg = CAgg()
        self.assertEqual(lib.scanio_aggregate(self.open(), 2, byref(agg)), 0)
        self.assertEqual((agg.count, agg.sum, agg.min, agg.max, agg.avg, agg.has_values), (4, 4059, 9, 2500, 1014.75, 1))
        self.assertEqual(lib.scanio_aggregate(self.open(), 1, byref(agg)), 0)
        self.assertEqual((agg.count, agg.has_values), (0, 0))

    def test_topk(self):
        for opts, k, descending, want in [
            ({}, 2, 1, [b"3", b"2"]),
            ({}, 9, 0, [b"4", b"1", b"2", b"3"]),
            ({"where": [(1, EQ, b"Austin")]}, 1, 1, [b"2"]),
        ]:
            top, key = lib.scanio_topk(self.open(**opts), 2, k, descending), ctypes.c_double()
            self.assertTrue(top, last_error())
            self.assertEqual([r[0] for r in self.rows(top, lib.scanio_topk_next, byref(key))], want)
            lib.scanio_topk_close(top)

    def test_order_by(self):
        for opts, descending, want in [
            ({}, 0, [b"4", b"1", b"2", b"3"]),
            ({"where": [(1, NEQ, b"Boston")]}, 1, [b"3", b"2", b"1"]),
        ]:
            ordered = lib.scanio_order_by(self.open(**opts), 2, descending)
            self.assertTrue(ordered, last_error())
            self.assertEqual([r[0] for r in self.rows(ordered, lib.scanio_order_by_next)], want)
            lib.scanio_order_by_close(ordered)

    def test_collect(self):
        c, size = lib.scanio_collect(self.open(where=[(1, EQ, b"Austin")])), ctypes.c_size_t()
        data = ctypes.string_at(lib.scanio_collect_data(c, byref(size)), size.value)
        self.assertEqual(data, b"1\0Austin\x0050\x002\0Austin\x001500\0")
        self.assertEqual((lib.scanio_collect_n_rows(c), lib.scanio_collect_n_cols(c)), (2, 3))
        lib.scanio_collect_close(c)
        c = lib.scanio_collect(self.open(where=[(1, EQ, b"none")]))
        self.assertEqual(lib.scanio_collect_n_rows(c), 0)
        lib.scanio_collect_close(c)

    def columns(self, c):
        self.assertTrue(c, last_error())
        n, size, out = lib.scanio_collect_columnar_n_rows(c), ctypes.c_size_t(), []
        for i in range(lib.scanio_collect_columnar_n_cols(c)):
            offsets = lib.scanio_collect_columnar_offsets(c, i, byref(size))
            self.assertEqual(size.value, n + 1)
            ends = offsets[: n + 1]
            pointer = lib.scanio_collect_columnar_data(c, i, byref(size))
            data = ctypes.string_at(pointer, size.value) if size.value else b""
            out.append([data[a:b] for a, b in zip(ends, ends[1:])])
        lib.scanio_collect_columnar_close(c)
        return out

    def test_columnar(self):
        want = [[b"2", b"3"], [b"Austin", b"Denver"], [b"1500", b"2500"]]
        self.assertEqual(self.columns(lib.scanio_collect_columnar(self.open(where=[(2, GT, b"1000")]))), want)
        one = (CPredicate * 1)(predicate(2, GT, b"1000"))
        other = (CPredicate * 1)(predicate(2, LTE, b"1000"))
        for threads in (0, 1, 4):
            for preds, negate in ((one, 0), (other, 1)):
                c = lib.scanio_parallel_collect_columnar(self.people, b",", preds, 1, negate, threads)
                self.assertEqual(self.columns(c), want)

    def test_validate(self):
        path = self.file("v.csv", "id,amount\n1,10\nx,20\n3,30\n")
        v = lib.scanio_validate(path, INTEGER_ID, 100)
        report = json.loads(lib.scanio_validate_json(v))
        lib.scanio_validate_free(v)
        self.assertEqual((report["rows_total"], report["counts"]), (3, {"bad_type": 1}))
        self.assertEqual(report["errors"], [{"row": 2, "column": 0, "column_name": "id", "rule": "bad_type", "value": "x"}])
        self.assertIsNone(lib.scanio_validate(path, b'{"id":{"type":"intger"}}', 100))
        self.assertIn(b"BadSchema", last_error())
        self.assertIsNone(lib.scanio_validate(path, b'{"nope":{}}', 100))
        self.assertIn(b"UnknownColumn", last_error())

    def test_rules_for_columns_that_the_first_record_lacks(self):
        path = self.file("late.ndjson", '{"id":1}\n{"id":2,"mail":"far too long"}\n')
        v = lib.scanio_validate(path, b'{"mail":{"max_len":5}}', 100)
        report = json.loads(lib.scanio_validate_json(v))
        lib.scanio_validate_free(v)
        self.assertEqual(report["errors"], [{"row": 2, "column": 1, "column_name": "mail", "rule": "too_long", "value": "far too long"}])
        self.assertIsNone(lib.scanio_validate(path, b'{"mial":{}}', 100))
        self.assertIn(b"UnknownColumn: 'mial'", last_error())
        self.assertIsNone(lib.scanio_validate(path, b'{"mi\\u0000al":{}}', 100))
        self.assertIn(b"UnknownColumn: 'mi\\0al'", last_error())

    def test_streaming_validator(self):
        v = self.validator(self.file("v.csv", "id,amount\n1,10\nx,20\n3,30\n"))
        fields, n = ctypes.POINTER(ctypes.c_char_p)(), ctypes.c_size_t()
        errors, number, seen = ctypes.c_char_p(), ctypes.c_uint64(), []
        while lib.scanio_validator_next(v, byref(fields), byref(n), byref(errors), byref(number)) == 1:
            seen.append((number.value, fields[0], errors.value and json.loads(errors.value)[0]["rule"]))
        self.assertEqual(seen, [(1, b"1", None), (2, b"x", "bad_type"), (3, b"3", None)])
        totals = [getattr(lib, "scanio_validator_rows_" + k)(v) for k in ("total", "valid", "invalid")]
        self.assertEqual(totals, [3, 2, 1])
        self.assertEqual((lib.scanio_validator_n_columns(v), lib.scanio_validator_column_name(v, 1)), (2, b"amount"))

    def batches(self, step, ctx, max_rows, target_bytes):
        out, size = [], ctypes.c_size_t()
        batch = ctypes.c_void_p()
        while (rc := step(ctx, max_rows, target_bytes, byref(batch))) == 1:
            out.append(json.loads(ctypes.string_at(lib.scanio_batch_json(batch, byref(size)), size.value)))
            lib.scanio_batch_free(batch)
        self.assertEqual(rc, 0, last_error())
        return out

    def test_batches(self):
        ids = lambda batches: [[r[0] for r in b] for b in batches]
        self.assertEqual(ids(self.batches(lib.scanio_next_batch, self.open(), 3, 1 << 20)), [["1", "2", "3"], ["4"]])
        self.assertEqual(ids(self.batches(lib.scanio_next_batch, self.open(), 3, 1)), [["1"], ["2"], ["3"], ["4"]])
        self.assertEqual(lib.scanio_next_batch(self.open(), 0, 1, byref(ctypes.c_void_p())), -1)
        # A batch outlives the scan it came from.
        ctx, batch, size = lib.scanio_open(self.people, None), ctypes.c_void_p(), ctypes.c_size_t()
        self.assertEqual(lib.scanio_next_batch(ctx, 1, 1, byref(batch)), 1)
        lib.scanio_close(ctx)
        text = ctypes.string_at(lib.scanio_batch_json(batch, byref(size)), size.value)
        lib.scanio_batch_free(batch)
        self.assertEqual(text, b'[["1","Austin","50"]]')
        v = self.validator(self.file("v.csv", "id\n1\nbad\n"))
        [[good, bad]] = self.batches(lib.scanio_validator_next_batch, v, 10, 1 << 20)
        self.assertEqual(good, {"number": 1, "values": ["1"]})
        self.assertEqual((bad["number"], bad["errors"][0]["value"]), (2, "bad"))
        self.assertEqual(lib.scanio_validator_rows_invalid(v), 1)

    def test_outcome(self):
        def outcome(data, schema, fmt, full):
            p = lib.scanio_validate_outcome(data, len(data or b""), schema, fmt, full)
            if not p:
                return None
            text = ctypes.string_at(p)
            lib.scanio_outcome_free(p)
            return json.loads(text)

        self.assertIs(outcome(b"id\n1\n", INTEGER_ID, 1, 0), True)
        self.assertIs(outcome(b"id\nx\n", INTEGER_ID, 1, 0), False)
        self.assertEqual(outcome(b'{"id":"x"}\n', INTEGER_ID, 2, 1)[0]["values"], ["x"])
        for bad in [(None, b"{}", 1, 0), (b"a\n", None, 1, 0), (b"a\n", b"{}", 3, 0), (b"a\n", b"{}", 1, 2)]:
            self.assertIsNone(outcome(*bad))

    def test_validate_to_files(self):
        source, stats = self.file("v.csv", "id\n1\nx\n"), CImportStats()
        good, bad = self.path("good.csv"), self.path("bad.jsonl")
        self.assertEqual(lib.scanio_validate_to_files(source, INTEGER_ID, good, bad, byref(stats)), 0)
        self.assertEqual((stats.rows_total, stats.rows_valid, stats.rows_invalid, stats.errors_total), (2, 1, 1, 1))
        with open(good, "rb") as f:
            self.assertEqual(f.read(), b"id\r\n1\r\n")
        self.assertEqual(lib.scanio_validate_to_files(source, INTEGER_ID, good, bad, byref(stats)), -1)

    def test_null_arguments(self):
        self.assertIsNone(lib.scanio_open(None, None))
        self.assertIsNone(lib.scanio_validate(None, b"{}", 1))
        self.assertIsNone(lib.scanio_validate(self.people, None, 1))
        self.assertIsNone(lib.scanio_validator_open(self.people, None))
        self.assertIsNone(lib.scanio_validate_json(None))
        for close in ("scanio_close", "scanio_topk_close", "scanio_order_by_close", "scanio_collect_close",
                      "scanio_collect_columnar_close", "scanio_validate_free", "scanio_validator_close",
                      "scanio_batch_free", "scanio_outcome_free"):
            getattr(lib, close)(None)

    def test_build_mode(self):
        self.assertEqual(lib.scanio_build_mode(), b"ReleaseFast")


if __name__ == "__main__":
    unittest.main()
