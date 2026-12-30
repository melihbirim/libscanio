#!/usr/bin/env python3
"""Draws the output of bench/compare.py as an SVG, every query and every engine.

    python3 bench/chart.py "1M rows, 425 MB" docs/compare-1m.svg results.txt [more.txt]

With --one-question as the last argument, for the output of compare.py --convert,
the time of the conversion is part of every query. With --without-pandas, pandas is
only a line of text, for when its bars would make all others too short to compare.

Each panel has its own scale, linear and from zero.
"""
import re
import sys
from html import escape

NAMES = {"libscanio": "libscanio", "duckdb": "DuckDB", "polars": "Polars", "pyarrow": "PyArrow", "pandas": "pandas"}
CONVERSION = "conversion to Parquet"
WIDTH, GAP, TOP, ROW, HEAD = 880, 40, 74, 24, 34
PANEL, LABEL, VALUE = (WIDTH - GAP - 48) / 2, 74, 62
STYLE = """
text{font:13px system-ui,-apple-system,"Segoe UI",sans-serif;fill:#191919}
.bg{fill:#fff}.title{font-size:17px;font-weight:600}.head{font-weight:600}.soft{fill:#666}
.us{fill:#2a78d6}.other{fill:#b4b4b4}.base{stroke:#cfcfcf}
@media(prefers-color-scheme:dark){text{fill:#efefef}.bg{fill:#191919}.soft{fill:#9c9c9c}
.us{fill:#3987e5}.other{fill:#6a6a6a}.base{stroke:#4a4a4a}}
"""


def results(paths):
    """{query: {engine: (seconds, MB) or None}}, and the settings line."""
    found, about = {}, ""
    for path in paths:
        engines = []
        with open(path, encoding="utf-8") as f:
            first = f.readline().strip().rstrip(",")
            if first.startswith("libscanio reads CSV"):  # compare.py --parquet
                first = "libscanio on CSV, the others on Parquet. " + f.readline().strip().rstrip(",")
            about = about or first
            for line in f:
                cells = [c.strip() for c in line.strip().strip("|").split("|")]
                if cells[0] == "query":
                    engines = cells[1:]
                elif engines and re.match(r"([\d.]+ / \d+|-)$", cells[1] if len(cells) > 1 else ""):
                    pairs = [re.fullmatch(r"([\d.]+) / (\d+)", c) for c in cells[1:]]
                    found[cells[0]] = {e: (float(m[1]), int(m[2])) if m else None for e, m in zip(engines, pairs)}
    return found, about


def number(v, unit):
    return f"{v:,.0f} MB" if unit == "MB" else f"{v:.3f} s" if v < 1 else f"{v:.1f} s"


def panel(x, y, title, values, unit):
    room = PANEL - LABEL - VALUE
    top = max(v for v in values.values() if v is not None)
    out = [f'<text class="head" x="{x}" y="{y + 14}">{escape(title)}</text>']
    for i, (engine, v) in enumerate(values.items()):
        cy = y + HEAD + i * ROW
        out.append(f'<text class="{"head" if engine == "libscanio" else "soft"}" x="{x + LABEL - 8}" y="{cy + 4}" text-anchor="end">{NAMES[engine]}</text>')
        left = x + LABEL
        if v is None:
            out.append(f'<text class="soft" x="{left + 6}" y="{cy + 4}">not run: needs more memory than the machine has</text>')
            continue
        w = max(v / top * room, 1)
        r = min(4, w / 2)
        out.append(f'<path class="{"us" if engine == "libscanio" else "other"}" d="M{left} {cy - 7}h{w - r:.1f}q{r:.1f} 0 {r:.1f} {r:.1f}v{14 - 2 * r:.1f}q0 {r:.1f} -{r:.1f} {r:.1f}h-{w - r:.1f}z"/>')
        out.append(f'<text x="{left + w + 6:.1f}" y="{cy + 4}">{number(v, unit)}</text>')
    out.append(f'<path class="base" d="M{x + LABEL} {y + HEAD - 12}v{ROW * len(values)}"/>')
    return out


def main(title, target, *paths):
    one_question, without_pandas = "--one-question" in paths, "--without-pandas" in paths
    found, about = results([p for p in paths if not p.startswith("--")])
    note = "NYC taxi data, 51 columns. Every engine returned the same answer."
    cost = found.pop(CONVERSION, {})
    if one_question:
        found = {q: {e: (v[0] + cost[e][0], max(v[1], cost[e][1])) if cost.get(e) else v for e, v in row.items()}
                 for q, row in found.items()}
        note = "libscanio reads the CSV, the others convert it to Parquet first. Same answers."
    if without_pandas:
        times = [row.pop("pandas")[0] for row in found.values()]
        note = f"NYC taxi data, 51 columns. Same answers. Not drawn: pandas, {min(times):.0f} to {max(times):.0f} s."
    engines = [e for e in NAMES if any(row.get(e) for row in found.values())]
    panels = [(q, {e: (row.get(e) or (None,))[0] for e in engines}, "s") for q, row in found.items()]
    memory = {e: max(row[e][1] for row in found.values() if row.get(e)) for e in engines}
    panels.append(("most memory used by any query", memory, "MB"))
    step = HEAD + ROW * len(engines) + 18
    height = TOP + step * ((len(panels) + 1) // 2) + 36
    out = [f'<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 {WIDTH} {height}" width="{WIDTH}" height="{height}" role="img" aria-label="{escape(title)}: time per query and peak memory">',
           f"<style>{STYLE}</style>", f'<rect class="bg" width="{WIDTH}" height="{height}" rx="6"/>',
           f'<text class="title" x="24" y="34">{escape(title)}: time per query, shorter is better</text>',
           f'<text class="soft" x="24" y="55">Each panel has its own scale, from zero. {note}</text>']
    for i, p in enumerate(panels):
        out += panel(24 + (i % 2) * (PANEL + GAP), TOP + (i // 2) * step, *p)
    out.append(f'<text class="soft" x="24" y="{height - 16}">{escape(about)}</text></svg>')
    with open(target, "w", encoding="utf-8") as f:
        f.write("\n".join(out) + "\n")


if __name__ == "__main__":
    main(*sys.argv[1:])
