#!/usr/bin/env python3
"""Keep the history of the timed slice (bench-timed.yml) on the `bench-data` branch.

The slice times terrio and GDAL 3.13.3 on one runner with scripts/perf_matrix.py: the cells whose
gains come from threads, which the Valgrind benchmarks run one at a time and cannot show. A cell's
figure is terrio's time over GDAL's in the same run, which leaves out most of the runner's speed.
The history is shown on the dashboard only: nothing here compares runs or opens an issue, as wall
time on shared runners moves by more than the counts' thresholds.

- `timed/<time>-<sha>.json`: one record per run (`out/<cell>.jsonl` of the run, read together);
- `timed.json`: every record, oldest first, which the dashboard (docs/bench/index.html) reads.

    python3 scripts/bench_timed.py record out --sha <sha> --data bench-data --url <run url>
"""

import argparse
import datetime as dt
import json
from pathlib import Path

SCHEMA = 1


def _tool_ok(r, tool):
    return isinstance(r.get(tool), dict) and f"{tool}_error" not in r


def rows(out):
    """The results in `out/<cell>.jsonl`: {key: [terrio s, GDAL s, terrio / GDAL, terrio's counts,
    values]}, None where a tool failed (in one sample or more), and the machine of the first file.
    The counts are of a read over HTTP only, and None otherwise: requests, bytes received and peak
    memory in MB. `values` compares terrio's output with GDAL's: "exact", "within_tol",
    "checksum_match", or how it differs."""
    cells, machine = {}, {}
    for path in sorted(Path(out).glob("*.jsonl")):
        cell = path.stem
        for line in path.read_text(encoding="utf-8").splitlines():
            r = json.loads(line)
            if "machine" in r:
                machine = machine or r["machine"]
                continue
            # A tool that failed after a first sample has both a time, of that sample, and an error.
            terrio_ok = _tool_ok(r, "terrio")
            gdal_ok = _tool_ok(r, "gdal")
            terrio_s = r["terrio"]["total_s"] if terrio_ok else None
            gdal_s = r["gdal"]["total_s"] if gdal_ok else None
            ratio = r.get("time_ratio") if terrio_ok and gdal_ok else None
            key = f"{cell} {r['format']} {r['fixture']} {r['access']} {r['source']}"
            t = r.get("terrio")
            counts = [t["requests"], t["read_bytes"], round(t["rss_mb"])] if terrio_ok and "requests" in t else None
            cells[key] = [terrio_s, gdal_s, ratio, counts, r.get("values")]
    return cells, machine


def record(out, sha, data, url=None, now=None):
    """Writes the run's record and returns its path."""
    cells, machine = rows(out)
    when = (now or dt.datetime.now(dt.timezone.utc)).strftime("%Y-%m-%dT%H:%M:%SZ")
    rec = {"schema": SCHEMA, "sha": sha, "time": when, "url": url, "cpu": machine.get("cpu"),
           "threads": machine.get("threads"), "cells": cells}
    path = Path(data) / "timed" / f"{when.replace(':', '')}-{sha[:12]}.json"
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(json.dumps(rec, indent=1) + "\n", encoding="utf-8")
    return path


def history(data):
    """Writes `timed.json` from the records, oldest first, and returns it."""
    runs = [json.loads(p.read_text(encoding="utf-8")) for p in sorted((Path(data) / "timed").glob("*.json"))]
    runs.sort(key=lambda r: r["time"])
    doc = {"schema": SCHEMA, "runs": runs}
    (Path(data) / "timed.json").write_text(json.dumps(doc) + "\n", encoding="utf-8")
    return doc


def main(argv=None):
    p = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    sub = p.add_subparsers(dest="cmd", required=True)
    r = sub.add_parser("record", help="record a run, then write timed.json")
    r.add_argument("out", help="the run's directory of <cell>.jsonl")
    r.add_argument("--sha", required=True)
    r.add_argument("--data", required=True, help="the bench-data checkout")
    r.add_argument("--url")
    a = p.parse_args(argv)
    path = record(a.out, a.sha, a.data, a.url)
    doc = history(a.data)
    print(f"{path}: {len(json.loads(path.read_text())['cells'])} cells; {len(doc['runs'])} runs in timed.json")


if __name__ == "__main__":
    main()
