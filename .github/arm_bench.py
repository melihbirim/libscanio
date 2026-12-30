"""Temporary: times the CSV splitting of several builds in turns.

arm_bench.py NAME=PYTHON_DIR ...
"""
import json, os, random, statistics, subprocess, sys, tempfile

CHILD = """if True:
    import json, sys, time
    sys.path.insert(0, sys.argv[1])
    import libscanio as s
    path, times = sys.argv[2], {}
    queries = {
        'count where': lambda: s.count(path, where='n > 5'),
        'aggregate': lambda: s.aggregate(path, 'v'),
        'group_by': lambda: s.group_by(path, 'g', 'v'),
        '2 columns where': lambda: s.scan_array(path, columns=['id', 'v'], where='n > 5'),
        'one thread': lambda: sum(len(b) for b in s.scan_batches(path, columns=['id'], where='v < -1')),
    }
    answers = {}
    for name, f in queries.items():
        best = 9e9
        for _ in range(3):
            t = time.perf_counter(); r = f(); best = min(best, time.perf_counter() - t)
        times[name] = best * 1000
        answers[name] = hash(repr(r)) if name == '2 columns where' else repr(r)
    print(json.dumps([times, answers]))
"""


def write(path, rows, filler):
    """`v` is the last column, so whole lines are split."""
    r = random.Random(1)
    tails = [filler(r) for _ in range(500)]
    n = len(tails[0])
    with open(path, 'w') as f:
        f.write('id,g,n,' + ','.join(f'c{i}' for i in range(n)) + ',v\n')
        for i in range(rows):
            f.write(f'{i},{r.randrange(9)},{r.random() * 7:.2f},{",".join(r.choice(tails))},{r.random() * 90:.2f}\n')


def taxi(r):
    number = lambda: f'{r.uniform(-90, 90):.{r.choice([1, 2, 6, 14])}f}'
    word = lambda: r.choice(['yellow', 'CSH', '0', '1', 'Manhattan', 'MN13', '005400', '2012-08-31 22:00:00', 'Hudson Yards-Chelsea-Flatiron-Union Square'])
    return [number() if i % 3 == 0 else word() for i in range(45)] + ['0101000020E6100000E6CE4C309C7F52C0BA675DA3E55E4440'] * 2


FILES = {
    'like taxi': (500_000, taxi),
    'short fields': (1_000_000, lambda r: [str(r.randrange(100)) for _ in range(40)]),
    'long fields': (300_000, lambda r: ['x' * r.randrange(60, 200) for _ in range(6)]),
}
builds = dict(a.split('=', 1) for a in sys.argv[1:])
env = {**os.environ, 'PYTHONHASHSEED': '0'}
print(f'cores: {os.cpu_count()}')
with tempfile.TemporaryDirectory() as d:
    for name, (rows, filler) in FILES.items():
        path = os.path.join(d, 'x.csv')
        write(path, rows, filler)
        results, answers = {b: [] for b in builds}, []
        for _ in range(6):
            for b, where in builds.items():
                out = json.loads(subprocess.check_output([sys.executable, '-c', CHILD, where, path], env=env))
                results[b].append(out[0])
                answers.append(out[1])
        assert all(a == answers[0] for a in answers), 'different answers'
        print(f'\n{name}: {rows:,} rows, {os.path.getsize(path) >> 20} MB. Median ms, first round dropped')
        print(f'{"":18}' + ''.join(f'{b:>10}' for b in builds) + '   first/last')
        for q in results[next(iter(builds))][0]:
            m = [statistics.median(r[q] for r in results[b][1:]) for b in builds]
            print(f'{q:18}' + ''.join(f'{x:10.1f}' for x in m) + f'{m[0] / m[-1]:10.2f}x')
