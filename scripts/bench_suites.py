#!/usr/bin/env python3
"""The history of the exact benchmark tables along main, for the dashboard (docs/bench/index.html).

Three tests compare what they measure with a table in the repository, and a pull request that
changes a value writes the table again (docs/testing.md):

- `crates/terrio/tests/data/remote_budget.txt`: the requests, bytes and round trips of remote reads;
- `crates/terrio-cli/tests/data/memory_scaling.txt`: the peak heap of commands at two sizes;
- `python/tests/data/memory_scaling.txt`: the peak memory of Python operations at two sizes.

Their history is the tables' own, in main's first-parent history: this script reads every version
of each table up to a commit and writes them to `suites.json` on the `bench-data` branch. It
measures nothing, so the daily `bench` run takes no longer.

    python3 scripts/bench_suites.py --rev <sha> --out bench-data/suites.json
"""

import argparse
import json
import math
import os
import subprocess
import sys
import tempfile
from pathlib import Path

SCHEMA = 1
SUITES = (
    ("remote", "Remote reads", "crates/terrio/tests/data/remote_budget.txt"),
    ("commands", "Command memory", "crates/terrio-cli/tests/data/memory_scaling.txt"),
    ("python", "Python memory", "python/tests/data/memory_scaling.txt"),
)


def git(repo, *args):
    return subprocess.run(
        ["git", "-C", str(repo), *args],
        check=True,
        capture_output=True,
        text=True,
        encoding="utf-8",
    ).stdout


def _number(value):
    try:
        return int(value)
    except ValueError:
        number = float(value)
        if not math.isfinite(number):
            raise ValueError(f"not a finite number: {value}")
        return number


def parse(text):
    """The columns (from the header line, `# case a b c: ...`) and the rows of a table."""
    lines = text.splitlines()
    header = next((line for line in lines if line.startswith("#")), "# case")
    columns = header.lstrip("# ").split(":")[0].split()[1:]
    rows = {}
    for line in lines:
        if line.strip() and not line.startswith("#"):
            name, *values = line.split()
            rows[name] = [_number(v) for v in values]
    return columns, rows


def history(repo, rev, path):
    """Every version of the table at `path` along `rev`'s first-parent history, oldest first:
    the commit (sha, date, subject) where it changed, its columns and rows."""
    log = git(repo, "log", "--first-parent", "--reverse", "--format=%H%x09%cs%x09%s", rev, "--", path)
    versions = []
    for line in log.splitlines():
        sha, date, subject = line.split("\t", 2)
        if not git(repo, "ls-tree", "--name-only", sha, "--", path).strip():
            if versions and not versions[-1].get("removed"):
                versions.append({"sha": sha, "date": date, "subject": subject, "columns": [], "rows": {}, "removed": True})
            continue
        text = git(repo, "show", f"{sha}:{path}")
        columns, rows = parse(text)
        if (
            versions
            and not versions[-1].get("removed")
            and versions[-1]["columns"] == columns
            and versions[-1]["rows"] == rows
        ):
            continue
        versions.append({"sha": sha, "date": date, "subject": subject, "columns": columns, "rows": rows})
    return versions


def _write_atomic(path, payload):
    path.parent.mkdir(parents=True, exist_ok=True)
    fd, tmp_name = tempfile.mkstemp(dir=path.parent, prefix=f".{path.name}.", suffix=".tmp")
    tmp = Path(tmp_name)
    try:
        with os.fdopen(fd, "w", encoding="utf-8") as handle:
            handle.write(payload)
        os.replace(tmp, path)
    except BaseException:
        tmp.unlink(missing_ok=True)
        raise


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--repo", type=Path, default=Path("."))
    parser.add_argument("--rev", default="HEAD", help="the commit of main the history ends at")
    parser.add_argument("--out", type=Path, required=True)
    args = parser.parse_args(argv)
    suites = [
        {"id": id_, "title": title, "file": path, "versions": history(args.repo, args.rev, path)}
        for id_, title, path in SUITES
    ]
    payload = json.dumps({"schema": SCHEMA, "suites": suites}, indent=1, allow_nan=False) + "\n"
    _write_atomic(args.out, payload)
    return 0


if __name__ == "__main__":
    sys.exit(main())
