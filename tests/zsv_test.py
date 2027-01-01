"""The `scanio` command on the CSV files of zsv's own tests.

    cargo build --release && python3 tests/zsv_test.py

`zsv/data` is from https://github.com/liquidaty/zsv (MIT, see `zsv/LICENSE`): the
files about quotes, line ends, blank lines and other encodings. `zsv/expected` is what
`zsv select -W` 1.4.4 makes of them with its default parser. For quoted_nonstandard.csv
that is the output zsv's tests expect. zsv's fast parser, `--parser fast`, is not for
quotes in unusual places, and loses rows in several of these files.
"""
import csv, io, os, subprocess, sys, tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
SCANIO = os.environ.get("SCANIO", str(ROOT / "target/release" / ("scanio.exe" if os.name == "nt" else "scanio")))
DATA, EXPECTED = ROOT / "tests/zsv/data", ROOT / "tests/zsv/expected"
ENCODING = ("utf-8", "surrogateescape")

# Where scanio is different on purpose.
UNTERMINATED = {"quoted3.csv"}  # zsv reads the rest of the file as one value
# A CR alone ends a row in zsv, and is an error here. DuckDB does not read these files either.
LONE_CR = {"crlf-2.csv", "mixed-line-endings.csv"}
ERRORS = {name: "UnterminatedQuote" for name in UNTERMINATED} | {name: "UnsupportedLineEnding" for name in LONE_CR}
# Rows with nothing but commas before the header: zsv skips them, here the first is the header.
DIFFERENT = {"blank-leading-rows.csv"}
checks = failures = 0


def check(name, got, want):
    global checks, failures
    checks += 1
    if got != want:
        failures += 1
        print(f"FAIL {name}\n  got  {got!r:.400}\n  want {want!r:.400}")


def run(*args, stdin=None):
    p = subprocess.run([SCANIO, *map(str, args)], input=stdin, stdin=subprocess.DEVNULL if stdin is None else None, capture_output=True)
    return p.returncode, p.stdout, p.stderr.decode()


def rows(data):
    """Rows as wide as the header: zsv fills and cuts them, scanio does not."""
    table = [row or [""] for row in csv.reader(io.StringIO(data.decode(*ENCODING), newline=""))]
    return [(row + [""] * len(table[0]))[:len(table[0])] for row in table]


def main():
    for path in sorted(DATA.iterdir()):
        name, text = path.name, path.read_bytes()
        both = {"file": lambda *a: run(path, *a), "pipe": lambda *a: run("-", "--from", "csv", *a, stdin=text)}
        if name in ERRORS:
            for source, scanio in both.items():
                for args in [["--count"], [], ["--no-header"]]:
                    code, _, err = scanio(*args)
                    check(f"{name} {source} {args}", (code, err), (1, f"scanio: scan failed: {ERRORS[name]}\n"))
            continue
        want = rows((EXPECTED / name).read_bytes())
        for source, scanio in both.items():
            code, out, err = scanio()
            got = rows(out)
            if name == "blank-leading-rows.csv":
                check(f"{name} {source}: the blank rows", [set(row) for row in got[:2]], [{""}, {""}])
                got = [row[:len(want[0])] for row in got[2:]]
            check(f"{name} {source}", (code, got, err), (0, want, ""))
            # A projection takes another way through the code than whole rows.
            if name not in DIFFERENT and len(set(want[0])) == len(want[0]):
                names = ['"' + c.replace('"', '""') + '"' for c in want[0]]
                code, out, err = scanio("--columns", ",".join(reversed(names)))
                check(f"{name} {source}: columns", (code, rows(out), err), (0, [row[::-1] for row in want], ""))

    # The same rows many times over, for every core and with the quotes at other
    # places in the blocks that are read.
    with tempfile.TemporaryDirectory() as directory:
        big = Path(directory) / "big.csv"
        for name in ["quoted_nonstandard.csv", "quoted.csv", "echo-quoted.csv", "embedded.csv", "embedded_dos.csv"]:
            text, want = (DATA / name).read_bytes(), rows((EXPECTED / name).read_bytes())
            end = text.index(b"\n") + 1
            header, body = text[:end], text[end:].rstrip(b"\r\n") + (b"\r\n" if b"\r\n" in text else b"\n")
            times = 12_000_000 // len(body)
            for shift in range(3):
                big.write_bytes(b"x" * shift + header + body * times)
                check(f"{name} {times} times: count", run(big, "--count"), (0, f"{(len(want) - 1) * times}\n".encode(), ""))
                code, out, err = run(big, "--no-header")
                _, once, _ = run(DATA / name, "--no-header")
                check(f"{name} {times} times", (code, out == once * times, err), (0, True, ""))
    print(f"{checks - failures}/{checks} checks with the files of zsv passed")
    sys.exit(failures > 0)


if __name__ == "__main__":
    main()
