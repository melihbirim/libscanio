#!/usr/bin/env python3
"""Nested JSON against a small model on top of Python's own json module.

Random records are read with every function that reads rows, as NDJSON and as
an array, and compared value by value.

    python3 tests/nested_json_test.py [files] [first seed]
"""
import json
import os
import random
import sys
import tempfile

sys.path.insert(0, os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", "python"))
import libscanio as s  # noqa: E402

files = int(sys.argv[1]) if len(sys.argv) > 1 else 1000
lo = int(sys.argv[2]) if len(sys.argv) > 2 else 0
hi = lo + files
KEYS = ['a','b','id','user','x y','é','q"k','a.b','']
def value(r, d):
    t = r.random()
    if t < .3: return r.choice([0,1,5,-3,12,100])
    if t < .45: return r.choice(['','x','5','a "q"','é\n','}{][',',:','\\'])
    if t < .55: return None
    if t < .62: return r.choice([True, False])
    if t < .7 or d > 3: return [value(r, 9) for _ in range(r.randint(0,3))]
    if t < .75: return [{'k': r.choice(['}', ']', 1])}]
    return obj(r, d+1)
def obj(r, d=0, base=None):
    if base is not None and r.random() < .9:
        o = {}
        items = list(base.items())
        if r.random() < .3: r.shuffle(items)
        for k, v in items:
            if r.random() < .06: continue
            o[k] = obj(r, d+1, v) if isinstance(v, dict) and v and r.random() < .9 else value(r, d)
        if r.random() < .2: o[r.choice(KEYS)] = value(r, d)
        return o
    ks = r.sample(KEYS, r.randint(1 if d == 0 else 0, 5)); return {k: value(r, d) for k in ks}
def dump(r, v):
    return json.dumps(v, ensure_ascii=r.random() < .5, separators=r.choice([(',',':'),(', ',': '),(' , ',' : ')]))
def columns(o, path=()):
    out = []
    for k, v in o.items():
        out += columns(v, path+(k,)) if isinstance(v, dict) and v else [path+(k,)]
    return out
def cell(o, path):
    for k in path[:-1]:
        o = o.get(k) if isinstance(o, dict) else None
        if not isinstance(o, dict): return ''
    v = o.get(path[-1])
    return '' if v is None else v
def same(got, want):   # objects and lists come back as their JSON text
    if isinstance(want, str): return got == want
    if isinstance(want, bool): return got == ('true' if want else 'false')
    if isinstance(want, (dict, list)): return json.loads(got) == want
    return got == str(want)
directory = tempfile.TemporaryDirectory(); tmp = directory.name; n = 0; hits = 0; nested = 0
for seed in range(lo, hi):
    r = random.Random(seed); first = obj(r); recs = [first] + [obj(r, 0, first) for _ in range(r.choice([0,3,30]))]
    cols = columns(first); names = ['.'.join(c) for c in cols]; nested += any(len(c) > 1 for c in cols)
    line = [dump(r, x) for x in recs]
    for suffix, text in (('ndjson', '\n'.join(line) + r.choice(['', '\n'])), ('json', '[' + r.choice([',', ' ,\n']).join(line) + ']')):
        p = f'{tmp}/f.{suffix}'
        with open(p, 'w', encoding='utf-8', newline='') as f: f.write(text)
        ctx = (seed, suffix)
        assert s.schema(p) == names, ctx
        rows = [list(x) for x in s.scan_array(p)]
        assert len(rows) == len(recs), ctx
        for row, rec in zip(rows, recs):
            assert len(row) == len(cols), ctx
            for g, c in zip(row, cols): assert same(g, cell(rec, c)), (ctx, g, c, cell(rec, c)); n += 1
        assert s.count(p) == len(recs), ctx
        usable = [i for i, c in enumerate(names) if names.count(c) == 1 and all(ch.isalnum() and ch.isascii() or ch in '._' for ch in c) and c]
        if usable:
            i = r.choice(usable); name = names[i]
            for w, f in ((f'{name} = 5', lambda v: v == '5'), (f'{name} > 0', None)):
                got = s.count(p, where=w); want = len(s.scan_array(p, where=w)); assert got == want, (ctx, w, got, want)
                if f: assert got == sum(f(row[i]) for row in rows), (ctx, w); hits += got
            assert [x[0] for x in s.scan_array(p, columns=[name])] == [row[i] for row in rows], ctx
            g = s.group_by(p, name, name); w = {}
            for row in rows: w[row[i]] = w.get(row[i], 0) + 1
            assert list(g) == list(w), ctx
assert nested and hits
print(f'{n} values in {2 * files} files match')
