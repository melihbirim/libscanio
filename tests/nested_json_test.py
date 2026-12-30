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
def find(o, name):
    """The values that `name` leads to, in file order."""
    out = []
    for k, v in o.items():
        if k == name: out.append(v)
        elif isinstance(v, dict) and name.startswith(k + '.'): out += find(v, name[len(k)+1:])
    return out
def outcome(f):
    try: return f()
    except s.ScanError as e: return str(e)
def named_columns(r, p, recs, names, rows, ctx):
    """Columns that the first record does not have."""
    paths = {'.'.join(c) for x in recs for c in columns(x)} | {c.split('.')[0] for c in names} | {'nope', 'user.nope'}
    extra = sorted(c for c in paths if c and c not in names)
    a, b = r.choice(extra), r.choice(extra)
    want = [[(find(x, c) or [''])[-1] for c in (a, b)] for x in recs]
    want = [['' if v is None else v for v in row] for row in want]
    missing = [c for c in dict.fromkeys((a, b)) if not any(find(x, c) for x in recs)]
    known = r.choice([c for c in names if c] or [a])
    got = outcome(lambda: [list(x) for x in s.scan_array(p, columns=[a, known, b])])
    lazy = outcome(lambda: [list(x.values()) for x in s.scan(p, columns=[a])])
    if missing:
        assert isinstance(got, str) and 'UnknownColumn' in got and all(repr(c)[1:-1] in got or not c.isprintable() for c in missing), (ctx, got)
        assert isinstance(lazy, str) == (a in missing), (ctx, lazy)
        for f in (lambda: s.topk(p, missing[0], 2), lambda: s.order_by(p, missing[0]), lambda: s.aggregate(p, missing[0]),
                  lambda: s.group_by(p, missing[0], a), lambda: s.group_by(p, a, missing[0])):
            assert 'UnknownColumn' in str(outcome(f)), ctx
        # A limit that stops the scan leaves nothing to check.
        if len(recs) > 1: assert len(s.scan_array(p, columns=[a, b], limit=1)) == 1, ctx
        return 1
    assert len(got) == len(recs) == len(lazy), (ctx, got)
    for g, l, w in zip(got, lazy, want):
        assert same(g[0], w[0]) and same(g[2], w[1]) and same(l[0], w[0]), (ctx, a, b, g, w)
    groups = {}
    for g in got: groups[g[0]] = groups.get(g[0], 0) + 1
    assert list(s.group_by(p, a, b)) == list(groups), ctx
    # The other rows are the same as without the name, and do not have the column.
    key = lambda row: tuple(row.values())
    everything = [key(x) for x in s.scan(p)]
    assert sorted(map(key, s.order_by(p, a))) == sorted(everything), ctx
    if all(ch.isalnum() and ch.isascii() or ch in '._' for ch in a):
        for w, f in ((f'{a} = 5', lambda v: v == '5'), (f'{a} != 5', lambda v: v != '5')):
            keep = [f(g[0]) for g in got]
            assert s.count(p, where=w) == sum(keep), (ctx, w)
            assert [key(x) for x in s.scan(p, where=w)] == [x for x, k in zip(everything, keep) if k], (ctx, w)
            assert [list(x) for x in s.scan_array(p, where=w)] == [x for x, k in zip(rows, keep) if k], (ctx, w)
    return 0
directory = tempfile.TemporaryDirectory(); found = unknown = 0; tmp = directory.name; n = 0; hits = 0; nested = 0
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
        bad = named_columns(r, p, recs, names, rows, ctx); unknown += bad; found += not bad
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
assert nested and hits and found and unknown
print(f'{n} values in {2 * files} files match, columns named in {found} and unknown in {unknown}')
