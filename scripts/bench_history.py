#!/usr/bin/env python3
"""Keep the history of main's benchmarks, and compare each run with an earlier one of main.

bench.yml benchmarks main daily (and an older commit of main on demand) under Valgrind: CPU
instructions (Callgrind's `Ir`), estimated cycles (`EstimatedCycles`) and the peak heap of the
operation (DHAT's `TotalUnits`), the measures scripts/bench_comment.py posts on pull requests.
This script keeps them on the orphan `bench-data` branch, checked out at `--data`:

- `runs/<sha>-<environment>.json`: one record per commit and environment, written once;
- `history.json`: every record in the order of main's first-parent history, rebuilt from the
  records, which the dashboard (docs/bench/index.html) reads.

An environment is what changes the counts besides the code: the Rust toolchain, the gungraun and
Valgrind versions, the glibc tunables and the CPU flags that run-time dispatch reads and Valgrind shows (such as AVX2).
Counts are compared within an environment. Only the first run of a new one is compared with the
latest run of another, at higher thresholds: a larger step is reported as a regression that may come
from the environment, as a new Rust release would else hide what the code did meanwhile. The CPU
vendor and model are recorded but are not part of it, as runners of one flag set count alike
(Callgrind simulates fixed caches, see bench.yml: an Intel Xeon 6973P-C and an AMD EPYC 9V74
matched on 64 of 66 benchmarks within 3%); a comparison of two runs on different machine models
says so, as its metrics can be noisier.

    # Record a run (JSON of `cargo bench -- --output-format=json`) of commit <sha>:
    python3 scripts/bench_history.py record main.json --sha <sha> --data bench-data \\
        --env main.env --cpuinfo main.cpuinfo
    # Compare it with the latest earlier run of main in the same environment, and with the first
    # run since the latest release; write the job summary and, on a regression, the issue:
    python3 scripts/bench_history.py check --sha <sha> --data bench-data --issue issue.md
    # After benchmarking an older commit (bisection), narrow a regression's range old..new:
    python3 scripts/bench_history.py narrow --sha <sha> --range <old> <new> --data bench-data
    # The tracker issue, as the history job keeps it (check --section writes a regression's section):
    python3 scripts/bench_history.py tracker-add --body tracker.md --section section.md > new.md
    python3 scripts/bench_history.py tracker-narrow --sha <sha> --body tracker.md --out new.md --data bench-data
    # Print the environment of this machine:
    python3 scripts/bench_history.py environment

Counts repeat between runs (instructions within 0.01%, estimated cycles within 0.1%, heap
exactly), so CPU's threshold is tight: 2%. Speed and memory use 5% (and 64 KiB for memory): a
change elsewhere can move the code's layout and the simulated cache misses by 1 to 2%, and a
small heap change is rarely worth an issue.
"""

import argparse
import datetime as dt
import hashlib
import json
import os
import platform
import re
import subprocess
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import bench_comment

SCHEMA = 1
# (key in a record, column of bench_comment.MEASURES) of each measure, in that order.
MEASURES = (("cpu", "CPU"), ("cycles", "speed"), ("memory", "memory"))
NAMES = {"cpu": "CPU (instructions)", "cycles": "speed (est. cycles)", "memory": "memory (peak heap)"}
THRESHOLD = 2.0  # percent, CPU (instructions)
CYCLES_THRESHOLD = 5.0  # percent, speed (estimated cycles)
MEMORY_THRESHOLD = 5.0  # percent
MEMORY_FLOOR = 64 * 1024  # bytes: a smaller memory change is not flagged, whatever its percent
# Across an environment change, the thresholds of CPU and speed times this: another Rust release alone
# moves many benchmarks a little. Not those of the peak heap: from Rust 1.100.1 to 1.101.0 (and 38
# commits), none of 84 benchmarks' moved by more than 0.11%.
ENVIRONMENT_FACTOR = 2.5

# The CPU flags that run-time dispatch reads, in the crates (is_x86_feature_detected!), their
# dependencies and glibc's string functions, of those Valgrind shows to the program. It answers
# CPUID itself, whatever the host has: AVX-512, ADX, FSRM, GFNI, SHA-NI, VAES and VPCLMULQDQ are always
# absent (3.22 and 3.26), so hosts that differ by these run the same code and count alike.
DISPATCH_FLAGS = "aes avx avx2 bmi1 bmi2 erms f16c fma lzcnt abm movbe pclmulqdq popcnt sse4_1 sse4_2 ssse3".split()
ENV_FIELDS = ("rustc", "gungraun", "valgrind", "arch", "glibc_tunables", "cpu_flags")


# ---------------------------------------------------------------------------------------------
# Environment


def _run(*cmd, cwd=None):
    """The stripped stdout of `cmd`, or None when it cannot run or fails."""
    try:
        out = subprocess.run(cmd, cwd=cwd, check=True, capture_output=True, text=True)
    except (OSError, subprocess.CalledProcessError):
        return None
    return out.stdout.strip()


def read_env(path):
    """The `key=value` lines bench.yml writes next to the results (rustc, valgrind, gungraun, arch,
    glibc_tunables)."""
    out = {}
    for line in Path(path).read_text(encoding="utf-8").splitlines():
        key, sep, value = line.partition("=")
        if sep:
            out[key.strip()] = value.strip()
    return out


def environment(cpuinfo="/proc/cpuinfo", given=None):
    """The environment of a run: what changes the counts besides the code, and the CPU model.
    `given` holds the tool versions measured on the benchmarking machine; those it lacks are
    probed on this one."""
    given = given or {}
    model = vendor = None
    flags = set()
    try:
        text = Path(cpuinfo).read_text(encoding="utf-8")
    except OSError:
        text = ""
    for line in text.splitlines():
        key, _, value = line.partition(":")
        key, value = key.strip(), value.strip()
        if key == "model name" and model is None:
            model = value
        elif key == "vendor_id" and vendor is None:
            vendor = value
        elif key == "flags" and not flags:
            flags = set(value.split())
    gungraun = given.get("gungraun")
    if gungraun is None:
        try:
            cargo_toml = (Path(__file__).resolve().parents[1] / "Cargo.toml").read_text(encoding="utf-8")
            found = re.search(r'^gungraun = "=([^"]+)"$', cargo_toml, re.MULTILINE)
            gungraun = found.group(1) if found else None
        except OSError:
            pass
    valgrind = given.get("valgrind") or _run("valgrind", "--version")
    return {
        "rustc": given.get("rustc") or _run("rustc", "-V"),
        "gungraun": gungraun,
        "valgrind": valgrind.removeprefix("valgrind-") if valgrind else None,
        "arch": given.get("arch") or platform.machine(),
        "glibc_tunables": given.get("glibc_tunables"),
        "cpu_vendor": vendor,
        "cpu_flags": dispatch_flags(flags),
        "cpu_model": model,
    }


def dispatch_flags(flags):
    """The flags of `flags` that change what runs, in one order."""
    return " ".join(f for f in DISPATCH_FLAGS if f in flags)


def env_key(env):
    """A short, stable name of an environment: a hash of the fields that change the counts."""
    text = json.dumps({k: env.get(k) for k in ENV_FIELDS}, sort_keys=True)
    return hashlib.sha256(text.encode()).hexdigest()[:10]


def env_changes(a, b):
    """What differs between two environments, as text."""
    def shown(k, v):
        return (v or "?").removeprefix(f"{k} ")

    return ", ".join(f"{k} {shown(k, a.get(k))} → {shown(k, b.get(k))}" for k in ENV_FIELDS if a.get(k) != b.get(k))


# ---------------------------------------------------------------------------------------------
# Records


def bench_name(summary):
    function, case = summary["function_name"], summary.get("id")
    return f"{function} {case}" if case else function


def values(text):
    """{benchmark name: [instructions, estimated cycles, peak heap]} of a run's JSON, a measure
    None when the run did not report it."""
    out = {}
    for s in bench_comment.summaries(text):
        out[bench_name(s)] = [None if pair is None else pair[1] for pair in bench_comment.metrics(s)]
    return dict(sorted(out.items()))


def git_info(sha, git_dir):
    """The commit's full SHA, committer date, position on the first-parent history (its number of
    first-parent ancestors, itself included), `git describe --tags` and its latest tag."""

    def git(*args):
        return _run("git", *args, cwd=git_dir)

    full = git("rev-parse", "--verify", f"{sha}^{{commit}}")
    if not full:
        raise SystemExit(f"error: {sha} is not a commit of {git_dir}")
    return {
        "sha": full,
        "date": git("show", "-s", "--format=%cI", full),
        "position": int(git("rev-list", "--count", "--first-parent", full)),
        "describe": git("describe", "--tags", full),
        "release": git("describe", "--tags", "--abbrev=0", full),
        "subject": git("show", "-s", "--format=%s", full),
    }


def release_tags(git_dir, ref="HEAD"):
    """[{name, sha, position, date}] of the tags reachable from `ref`, oldest first."""
    text = _run("git", "tag", "--merged", ref, cwd=git_dir) or ""
    tags = []
    for name in text.splitlines():
        sha = _run("git", "rev-parse", f"refs/tags/{name}^{{commit}}", cwd=git_dir)
        if not sha:
            continue
        position = _run("git", "rev-list", "--count", "--first-parent", sha, cwd=git_dir)
        date = _run("git", "show", "-s", "--format=%cI", sha, cwd=git_dir)
        if position:
            tags.append({"name": name, "sha": sha, "position": int(position), "date": date})
    return sorted(tags, key=lambda t: (t["position"], t["name"]))


def run_path(data, sha, key):
    return Path(data) / "runs" / f"{sha}-{key}.json"


def load_runs(data):
    """Every record under `data`/runs, in history order: by first-parent position, then by run date.
    A record's environment is named again from its fields ([`ENV_FIELDS`] or [`DISPATCH_FLAGS`] may have
    changed since it was written, its file name keeps the old name); of a commit's records that then share one, the
    first run is kept."""
    runs = []
    for path in sorted((Path(data) / "runs").glob("*.json")):
        r = json.loads(path.read_text(encoding="utf-8"))
        if r["environment"].get("cpu_flags") is not None:
            r["environment"]["cpu_flags"] = dispatch_flags(r["environment"]["cpu_flags"].split())
        r["env"] = env_key(r["environment"])
        runs.append(r)
    runs.sort(key=lambda r: (r["position"], r["ran"], r["env"]))
    seen = set()
    return [r for r in runs if (r["sha"], r["env"]) not in seen and not seen.add((r["sha"], r["env"]))]


def record(results_text, info, env, data, ran=None, url=None):
    """Write the record of a run; False when the commit already has one in this environment (the
    record is kept as it was: counts repeat, and the first one stays the reference)."""
    key = env_key(env)
    path = run_path(data, info["sha"], key)
    if path.exists() or any(r["sha"] == info["sha"] and r["env"] == key for r in load_runs(data)):
        return False
    rec = {
        "schema": SCHEMA,
        **info,
        "ran": ran or dt.datetime.now(dt.timezone.utc).replace(microsecond=0).isoformat(),
        "env": key,
        "environment": env,
        "url": url,
        "values": values(results_text),
    }
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(json.dumps(rec, indent=1, sort_keys=True) + "\n", encoding="utf-8")
    return True


def labels():
    """{benchmark name: (area, what it runs)} from cases.txt and bench_comment's tables, in the
    order of cases.txt's sections."""
    out = {f"cli {case}": (area, command) for case, (area, command) in bench_comment.commands().items()}
    for name, what in bench_comment.WHAT.items():
        out[name] = (bench_comment.LIBRARY_AREA.get(name.split()[0], "Other"), what)
    return out


def area_of(name, known):
    if name in known:
        return known[name]
    return (bench_comment.LIBRARY_AREA.get(name.split()[0], "Other"), "")


def history(data, tags=(), repo=None):
    """The dashboard's history.json: the records in history order, columnar ({names}, one row of
    values per run), the environments and the release tags."""
    runs = load_runs(data)
    known = labels()
    # By area, in the order of cases.txt's sections, then by name.
    rank = {}
    for area, _ in known.values():
        rank.setdefault(area, len(rank))
    names = sorted({n for r in runs for n in r["values"]}, key=lambda n: (rank.get(area_of(n, known)[0], len(rank)), n))
    envs = {}
    for r in runs:
        envs.setdefault(r["env"], {k: r["environment"].get(k) for k in ENV_FIELDS})
    return {
        "schema": SCHEMA,
        "repo": repo,
        "measures": [m for m, _ in MEASURES],
        "benchmarks": [{"name": n, "area": area_of(n, known)[0], "what": area_of(n, known)[1]} for n in names],
        "environments": envs,
        "tags": list(tags),
        "runs": [
            {
                **{k: r.get(k) for k in ("sha", "position", "date", "ran", "describe", "release", "subject", "env", "url")},
                "cpu": r["environment"].get("cpu_model"),
                "values": [r["values"].get(n) for n in names],
            }
            for r in runs
        ],
    }


def write_history(data, tags=(), repo=None):
    path = Path(data) / "history.json"
    path.write_text(json.dumps(history(data, tags, repo), separators=(",", ":")) + "\n", encoding="utf-8")
    return path


# ---------------------------------------------------------------------------------------------
# Comparisons


def find_run(runs, sha):
    """The records of a commit (a full SHA or a prefix of at least 7 characters)."""
    return [r for r in runs if r["sha"].startswith(sha)] if len(sha) >= 7 else []


def previous(runs, new, same_env=True):
    """The latest record of an earlier commit than `new`, in its environment or in any."""
    earlier = [r for r in runs if r["position"] < new["position"] and (not same_env or r["env"] == new["env"])]
    return earlier[-1] if earlier else None


def baseline(runs, new, threshold=THRESHOLD, cycles_threshold=CYCLES_THRESHOLD, **memory):
    """(record, thresholds) that `new` is checked against: the latest earlier run in its environment.
    For the first run of an environment, it is the latest earlier run in any other, at higher thresholds,
    unless `new`'s commit has a record in another environment: that one was checked, and the two differ
    by the environment alone. The record is None when there is no such earlier run."""
    old = previous(runs, new)
    if old is None and not any(r["sha"] == new["sha"] and r["env"] != new["env"] for r in runs):
        old = previous(runs, new, same_env=False)
        threshold, cycles_threshold = threshold * ENVIRONMENT_FACTOR, cycles_threshold * ENVIRONMENT_FACTOR
    return old, {"threshold": threshold, "cycles_threshold": cycles_threshold, **memory}


def since_release(runs, new):
    """The first record in `new`'s environment since its latest release tag: on a commit that
    describes to the same tag, and earlier than `new`."""
    if not new.get("release"):
        return None
    same = [r for r in runs if r["env"] == new["env"] and r.get("release") == new["release"] and r["position"] < new["position"]]
    return same[0] if same else None


def compare(old, new, threshold=THRESHOLD, cycles_threshold=CYCLES_THRESHOLD, memory_threshold=MEMORY_THRESHOLD, memory_floor=MEMORY_FLOOR):
    """[(benchmark, measure, old, new, percent, +1 worse / -1 better / 0)] of the benchmarks
    and measures both records report."""
    rows = []
    for name in sorted(set(old["values"]) & set(new["values"])):
        for i, (measure, _) in enumerate(MEASURES):
            a, b = old["values"][name][i], new["values"][name][i]
            if a is None or b is None:
                continue
            pct = (b - a) / a * 100.0 if a else (float("inf") if b else 0.0)
            if measure == "memory":
                flag = abs(pct) >= memory_threshold and abs(b - a) >= memory_floor
            else:
                flag = abs(pct) >= (cycles_threshold if measure == "cycles" else threshold)
            rows.append((name, measure, a, b, pct, (1 if b > a else -1) if flag else 0))
    return rows


def short(sha):
    return sha[:7]


def unit(measure):
    return "B" if measure == "memory" else ""


def table(rows, header="| benchmark | measure | before → after | change |"):
    out = [header, "|---|---|---:|---:|"]
    for name, measure, a, b, pct, flag in rows:
        mark = "⚠️ " if flag > 0 else "✅ " if flag < 0 else ""
        out.append(
            f"| {mark}`{name}` | {NAMES[measure]} | {bench_comment.count(a, unit(measure))} → "
            f"{bench_comment.count(b, unit(measure))} | **{bench_comment.percent(round(pct, 2))}** |"
        )
    return out


def machines_note(old, new):
    """A line saying that `old` and `new` ran on different machine models, or None."""
    a, b = old["environment"].get("cpu_model"), new["environment"].get("cpu_model")
    if a == b:
        return None
    return f"🖥️ These runs used different machine models ({a or 'unknown'}, then {b or 'unknown'}): the metrics can be noisier."


def environment_note(old, new):
    """A line saying that `old` and `new` ran in different environments, or None."""
    if env_key(old["environment"]) == env_key(new["environment"]):
        return None
    return (
        f"🔀 The environment changed too ({env_changes(old['environment'], new['environment'])}): the step may come from it, not from "
        f"the code. Run the `bench` workflow with `ref` set to `{short(old['sha'])}` first, which records it in the new environment."
    )


def notes(old, new):
    """The lines that qualify a comparison of `old` and `new`."""
    return [n for n in (environment_note(old, new), machines_note(old, new)) if n]


def compare_link(repo, old, new):
    return f"https://github.com/{repo}/compare/{old}...{new}" if repo else ""


def report(runs, new, repo=None, **thresholds):
    """The check of `new`: (Markdown summary, issue body or None, (old sha, new sha) or None)."""
    out = [f"### Benchmarks of main at `{short(new['sha'])}`" + (f" ({new['describe']})" if new.get("describe") else "")]
    issue = None
    pair = None
    old = previous(runs, new)
    # The same commit in another environment, when recorded, isolates the environment's effect.
    twin = [r for r in runs if r["sha"] == new["sha"] and r["env"] != new["env"]]
    last = twin[-1] if twin else previous(runs, new, same_env=False)
    envs = {r["env"]: r["environment"] for r in runs}
    if last is not None and last["env"] != new["env"]:
        change = env_changes(envs[last["env"]], new["environment"])
        if old is None:
            out += [
                "",
                (
                    f"🔀 **Environment change** from `{short(last['sha'])}`{' in the previous environment' if twin else ''} ({change}): this is the first run in this "
                    "environment. "
                    + (
                        "Steps on one commit are not regressions."
                        if twin
                        else f"CPU and speed need {ENVIRONMENT_FACTOR:g} times the usual thresholds to be regressions, the peak heap the usual ones."
                    )
                ),
            ]
            moved = sorted((r for r in compare(last, new, **thresholds) if r[5]), key=lambda r: (-r[5], -abs(r[4])))
            what = "the same commit, so only the environment changed" if twin else f"{new['position'] - last['position']} commits apart, code and environment"
            if moved:
                out += ["", f"<details><summary>{len(moved)} measure{'s' if len(moved) != 1 else ''} moved across the change ({what})</summary>", "", *table(moved), "</details>"]
            else:
                out += ["", f"All measures match across the change ({what})."]
        else:
            out += ["", f"🔀 The environment changed since `{short(last['sha'])}` ({change}): compared with `{short(old['sha'])}`, the latest run in this one."]
        if old is None and not twin:
            across, limits = baseline(runs, new, **thresholds)
            rows = compare(across, new, **limits)
            worse = sorted((r for r in rows if r[5] > 0), key=lambda r: -r[4])
            if worse:
                better = sorted((r for r in rows if r[5] < 0), key=lambda r: r[4])
                out += ["", f"⚠️ **{len(worse)} regression{'s' if len(worse) != 1 else ''}** across the change", "", *table(worse)]
                pair = (across["sha"], new["sha"])
                issue = issue_body(repo, across, new, worse, better)
    if old is None and last is None:
        out += ["", "First recorded run: nothing to compare with yet."]
    if old is not None:
        rows = compare(old, new, **thresholds)
        worse = sorted((r for r in rows if r[5] > 0), key=lambda r: -r[4])
        better = sorted((r for r in rows if r[5] < 0), key=lambda r: r[4])
        link = compare_link(repo, old["sha"], new["sha"])
        span = f"[`{short(old['sha'])}…{short(new['sha'])}`]({link})" if link else f"`{short(old['sha'])}…{short(new['sha'])}`"
        commits = new["position"] - old["position"]
        out += ["", f"Compared with {span}, {commits} commit{'s' if commits != 1 else ''} earlier on main:"]
        if machines_note(old, new):
            out += ["", machines_note(old, new)]
        if worse:
            out += ["", f"⚠️ **{len(worse)} regression{'s' if len(worse) != 1 else ''}**", "", *table(worse)]
        if better:
            out += ["", f"✅ {len(better)} improvement{'s' if len(better) != 1 else ''}", "", *table(better)]
        if not worse and not better:
            out += ["", f"🟢 All {len({r[0] for r in rows})} benchmarks match."]
        if worse:
            pair = (old["sha"], new["sha"])
            issue = issue_body(repo, old, new, worse, better)
    base = since_release(runs, new)
    if base is not None and old is not None and base["sha"] == old["sha"]:
        out += ["", f"Since {new['release']}: as above, `{short(base['sha'])}` being the first run after it."]
    elif base is not None:
        # Worse first, the largest first; then better, the largest first.
        moved = sorted((r for r in compare(base, new, **thresholds) if r[5]), key=lambda r: (-r[5], -abs(r[4])))
        out += ["", f"<details><summary>Since {new['release']} (first run after it: `{short(base['sha'])}`): {len(moved)} measure{'s' if len(moved) != 1 else ''} moved</summary>", ""]
        out += [*table(moved)] if moved else ["All benchmarks match."]
        out += ["</details>"]
    return "\n".join(out) + "\n", issue, pair


def marker(old, new):
    return f"<!-- terrio-bench-main: {old} {new} -->"


def range_marker(old, new):
    return f"<!-- terrio-bench-range: {old} {new} -->"


def issue_body(repo, old, new, worse, better):
    link = compare_link(repo, old["sha"], new["sha"])
    commits = new["position"] - old["position"]
    lines = [
        marker(old["sha"], new["sha"]),
        range_marker(old["sha"], new["sha"]),
        f"The daily benchmarks of main found {len(worse)} measure{'s' if len(worse) != 1 else ''} worse "
        f"between `{short(old['sha'])}` and `{short(new['sha'])}` ({commits} commit{'s' if commits != 1 else ''}"
        + (f", [compare]({link})" if link else "")
        + (")." if environment_note(old, new) else "), in the same environment."),
        *(line for note in notes(old, new) for line in ("", note)),
        "",
        *table(worse),
    ]
    if better:
        lines += ["", "<details><summary>Improved in the same range</summary>", "", *table(better), "</details>"]
    lines += [
        "",
        (
            "Counts repeat between runs on one machine model (instructions within 0.01%, estimated cycles within 0.1%, "
            "peak heap exactly): a flagged change comes from the code, unless the runs used different machine models or environments."
        ),
        "",
        (
            "To find the commit, run the `bench` workflow on main with `ref` set to a commit in the range: it "
            "benchmarks that commit, records it in the history and narrows this range in the tracker issue."
        ),
    ]
    return "\n".join(lines) + "\n"


# The tracker: one open issue for every regression of main, a section per commit range with a line
# to check per benchmark. Only the lines the job wrote are edited; ticks and notes stay.
TRACKER = "<!-- terrio-bench-tracker -->"
ITEM = re.compile(r"<!-- terrio-bench-item: ([0-9a-f]{40}) ([0-9a-f]{40}) ([0-9a-f]{40}) ([0-9a-f]{40}) -->")
SHORT = {"cpu": "CPU", "cycles": "speed", "memory": "memory"}
UNCHECKED = re.compile(r"- \[ \] `([^`]+)`: ")  # a line the job wrote, not an indented note
# GitHub refuses an issue body over 65,536 characters: past this, a new tracker starts.
TRACKER_LIMIT = 60_000


def item_marker(first, now):
    """The hidden marker of a range: the range first reported, then the range now."""
    return f"<!-- terrio-bench-item: {first[0]} {first[1]} {now[0]} {now[1]} -->"


def span(repo, old_sha, new_sha, commits):
    link = compare_link(repo, old_sha, new_sha)
    text = f"`{short(old_sha)}…{short(new_sha)}`"
    return f"{text} ({commits} commit{'s' if commits != 1 else ''}" + (f", [compare]({link}))" if link else ")")


def heading(repo, first, now, commits):
    found = "" if tuple(first) == tuple(now) else f", first found in `{short(first[0])}…{short(first[1])}`"
    return f"### {span(repo, now[0], now[1], commits)}{found} {item_marker(first, now)}"


def tracker_section(repo, old, new, worse):
    """The section of a regression of old → new: its range, and a line per benchmark worse in it."""
    by_name = {}
    for name, measure, _, _, pct, _ in worse:
        by_name.setdefault(name, []).append(f"{SHORT[measure]} {bench_comment.percent(round(pct, 2))}")
    lines = [heading(repo, (old["sha"], new["sha"]), (old["sha"], new["sha"]), new["position"] - old["position"])]
    lines += notes(old, new)
    lines += [f"- [ ] `{name}`: {', '.join(parts)}" for name, parts in by_name.items()]
    return "\n".join(lines) + "\n"


def tracker_header():
    return (
        f"{TRACKER}\n"
        "Benchmarks of main that got worse, under the commit range where they did, one line each. Check a line "
        "once it is inspected: fixed, accepted, or not a real regression (say which under it). Each new range "
        "also comes as a comment, with the full table.\n\n"
        "To find the commit, run the `bench` workflow on main with `ref` set to a commit in a range: it benchmarks "
        "that commit and narrows every range that holds it and still has a line to check.\n"
    )


def tracker_add(body, section):
    """(body, added, fresh): the tracker's body with `section` at the end, unless its range is already
    in it; fresh when the tracker is full, and the body is a new tracker's."""
    body = (body or "").replace("\r\n", "\n")
    first = ITEM.search(section).groups()[:2]
    if any(m.groups()[:2] == first for m in ITEM.finditer(body)):
        return body, False, False
    fresh = TRACKER not in body or len(body) + len(section) + 2 > TRACKER_LIMIT
    if fresh:
        body = tracker_header()
    return body.rstrip("\n") + "\n\n" + section, True, fresh


def tracker_narrow(runs, sha, body, repo=None, **thresholds):
    """(body, comment): every range of the tracker that holds `sha` and has an unchecked line,
    narrowed with its run. A range whose lines are all checked is left alone."""
    lines = (body or "").replace("\r\n", "\n").split("\n")
    notes = []
    for i, line in enumerate(lines):
        m = ITEM.search(line)
        if not m:
            continue
        rest = lines[i + 1 :]
        end = next((k for k, l in enumerate(rest) if ITEM.search(l)), len(rest))
        # Ticked benchmarks are judged already (fixed, accepted, not real): bisect the others.
        unchecked = {u.group(1) for note in rest[:end] if (u := UNCHECKED.match(note))}
        if not unchecked:
            continue
        first, now = m.groups()[:2], m.groups()[2:]
        text, rng = narrow(runs, sha, *now, repo=repo, only=unchecked, base_sha=first[0], **thresholds)
        if not text:
            continue
        text = "\n".join(l for l in text.split("\n") if not l.startswith("<!-- terrio-bench-range: "))
        notes.append(f"**Range first found in `{short(first[0])}…{short(first[1])}`.** {text}".rstrip("\n"))
        if rng:
            commits = next(r for r in runs if r["sha"] == rng[1])["position"] - next(r for r in runs if r["sha"] == rng[0])["position"]
            lines[i] = heading(repo, first, rng, commits)
    return "\n".join(lines).rstrip("\n") + "\n", "\n\n".join(notes) + ("\n" if notes else "")


def narrow(runs, sha, old_sha, new_sha, repo=None, only=None, base_sha=None, **thresholds):
    """(Markdown, new range or None) after benchmarking `sha` between `old_sha` and `new_sha`:
    the range keeps the side where the regressed measures of old → new changed. They are measured
    from `base_sha`, the start of the range first found: once narrowed, a range's own ends can differ
    by less than the threshold."""
    olds, news = find_run(runs, old_sha), find_run(runs, new_sha)
    mids = find_run(runs, sha)
    if not (olds and news and mids):
        return None, None
    ends = {r["env"] for r in olds} & {r["env"] for r in news}
    mid = next((r for r in reversed(mids) if r["env"] in ends), mids[-1])
    if not olds[0]["position"] < mid["position"] < news[0]["position"]:
        return None, None
    by_env = {r["env"]: r for r in olds}
    old = by_env.get(mid["env"])
    new = {r["env"]: r for r in news}.get(mid["env"])
    head = f"Benchmarked `{short(mid['sha'])}`, between `{short(old_sha)}` and `{short(new_sha)}`."
    if old is None or new is None:
        return head + (
            " Its environment differs from the range's ends, so it cannot place the regression: "
            "run the ends again with `ref` (they are recorded in the new environment too), then this commit.\n"
        ), None
    base = next((r for r in find_run(runs, base_sha or old_sha) if r["env"] == mid["env"]), old)
    regressed = {(r[0], r[1]) for r in compare(base, new, **thresholds) if r[5] > 0 and (only is None or r[0] in only)}
    if not regressed:
        return head + " The range's ends no longer differ in this environment.\n", None
    at_mid = {(r[0], r[1]) for r in compare(base, mid, **thresholds) if r[5] > 0} & regressed
    if at_mid == regressed:
        rng = (old["sha"], mid["sha"])
        verdict = "All the regressed measures are already worse there: the regression is at or before it."
    elif not at_mid:
        rng = (mid["sha"], new["sha"])
        verdict = "None of the regressed measures are worse there yet: the regression is after it."
    else:
        rng = (old["sha"], mid["sha"])
        later = ", ".join(f"`{n}` {m}" for n, m in sorted(regressed - at_mid))
        rest = compare_link(repo, mid["sha"], new["sha"])
        rest = f"[`{short(mid['sha'])}…{short(new['sha'])}`]({rest})" if rest else f"`{short(mid['sha'])}…{short(new['sha'])}`"
        verdict = (
            f"Some measures are already worse there, others ({later}) only later: more than one step. The range keeps "
            f"the first; the later step is in {rest}, to bisect separately (add it to the tracker issue by hand, or follow it with "
            f"`scripts/bench_history.py narrow` locally)."
        )
    remaining = next(r for r in runs if r["sha"] == rng[1])["position"] - next(r for r in runs if r["sha"] == rng[0])["position"]
    link = compare_link(repo, *rng)
    span = f"[`{short(rng[0])}…{short(rng[1])}`]({link})" if link else f"`{short(rng[0])}…{short(rng[1])}`"
    text = f"{head} {verdict}\n\nThe range is now {span}, {remaining} commit{'s' if remaining != 1 else ''}"
    if remaining == 1:
        text += f": `{short(rng[1])}` is the commit."
    else:
        text += f". Next, benchmark a commit near the middle of `git rev-list --first-parent {short(rng[0])}..{short(rng[1])}`."
    return text + "\n\n" + range_marker(*rng) + "\n", rng


# ---------------------------------------------------------------------------------------------
# Command line


def add_thresholds(p):
    p.add_argument("--threshold", type=float, default=THRESHOLD, help="percent for CPU (default %(default)s)")
    p.add_argument("--cycles-threshold", type=float, default=CYCLES_THRESHOLD, help="percent for speed, the estimated cycles (default %(default)s)")
    p.add_argument("--memory-threshold", type=float, default=MEMORY_THRESHOLD, help="percent for memory (default %(default)s)")
    p.add_argument("--memory-floor", type=int, default=MEMORY_FLOOR, help="bytes for memory (default %(default)s)")


def thresholds(args):
    return {"threshold": args.threshold, "cycles_threshold": args.cycles_threshold, "memory_threshold": args.memory_threshold, "memory_floor": args.memory_floor}


def github_output(**pairs):
    path = os.environ.get("GITHUB_OUTPUT")
    if path:
        with open(path, "a", encoding="utf-8") as f:
            for k, v in pairs.items():
                f.write(f"{k}={v}\n")


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    sub = parser.add_subparsers(dest="command", required=True)

    sub.add_parser("environment", help="print this machine's environment as JSON")

    p = sub.add_parser("record", help="record a run and rebuild history.json")
    p.add_argument("results", help="the run's JSON (cargo bench -- --output-format=json)")
    p.add_argument("--sha", required=True)
    p.add_argument("--data", required=True, help="the bench-data checkout")
    p.add_argument("--git-dir", default=".", help="a checkout with main's history and tags")
    p.add_argument("--env", help="the tool versions of the benchmarking machine, `key=value` lines (rustc, valgrind, gungraun, arch)")
    p.add_argument("--cpuinfo", default="/proc/cpuinfo", help="/proc/cpuinfo of the benchmarking machine")
    p.add_argument("--url", help="the workflow run")
    p.add_argument("--repo", default=os.environ.get("GITHUB_REPOSITORY"))

    p = sub.add_parser("rebuild", help="rebuild history.json from the records")
    p.add_argument("--data", required=True)
    p.add_argument("--git-dir", default=".")
    p.add_argument("--repo", default=os.environ.get("GITHUB_REPOSITORY"))

    p = sub.add_parser("check", help="compare a recorded run with main's earlier runs")
    p.add_argument("--sha", required=True)
    p.add_argument("--data", required=True)
    p.add_argument("--env-key", help="the environment of the run, as `record` outputs it (default: the one recorded last)")
    p.add_argument("--issue", help="write the issue body here on a regression")
    p.add_argument("--section", help="write the regression's section of the tracker issue here")
    p.add_argument("--repo", default=os.environ.get("GITHUB_REPOSITORY"))
    add_thresholds(p)

    p = sub.add_parser("tracker-add", help="print the tracker issue's body with a regression's section added")
    p.add_argument("--body", required=True, help="the tracker's body now (an empty file for a new tracker)")
    p.add_argument("--section", required=True, help="the section `check --section` wrote")

    p = sub.add_parser("tracker-narrow", help="narrow the tracker's ranges with the run of a commit; print the comment")
    p.add_argument("--sha", required=True)
    p.add_argument("--body", required=True, help="the tracker's body now")
    p.add_argument("--out", required=True, help="write the tracker's new body here")
    p.add_argument("--data", required=True)
    p.add_argument("--repo", default=os.environ.get("GITHUB_REPOSITORY"))
    add_thresholds(p)

    p = sub.add_parser("narrow", help="narrow a regression's range with the run of a commit within it")
    p.add_argument("--sha", required=True)
    p.add_argument("--range", nargs=2, required=True, metavar=("OLD", "NEW"))
    p.add_argument("--data", required=True)
    p.add_argument("--repo", default=os.environ.get("GITHUB_REPOSITORY"))
    add_thresholds(p)

    args = parser.parse_args(argv)
    if args.command == "environment":
        print(json.dumps(environment(), indent=1, sort_keys=True))
        return 0
    if args.command == "tracker-add":
        body, added, fresh = tracker_add(Path(args.body).read_text(encoding="utf-8"), Path(args.section).read_text(encoding="utf-8"))
        sys.stdout.write(body)
        github_output(added=str(added).lower(), fresh=str(fresh).lower())
        return 0
    if args.command in ("record", "rebuild"):
        if args.command == "record":
            env = environment(args.cpuinfo, read_env(args.env) if args.env else None)
            info = git_info(args.sha, args.git_dir)
            text = Path(args.results).read_text(encoding="utf-8")
            added = record(text, info, env, args.data, url=args.url)
            print(f"{'Recorded' if added else 'Already recorded'} {info['sha']} in environment {env_key(env)}.")
            github_output(recorded=str(added).lower(), sha=info["sha"], env=env_key(env))
        write_history(args.data, release_tags(args.git_dir), args.repo)
        return 0
    runs = load_runs(args.data)
    if args.command == "check":
        mine = [r for r in find_run(runs, args.sha) if args.env_key in (None, r["env"])]
        if not mine:
            raise SystemExit(f"error: {args.sha} has no record in {args.data}")
        summary, issue, pair = report(runs, mine[-1], args.repo, **thresholds(args))
        sys.stdout.write(summary)
        if issue and args.issue:
            Path(args.issue).write_text(issue, encoding="utf-8")
        if issue and args.section:
            old, limits = baseline(runs, mine[-1], **thresholds(args))
            worse = [r for r in compare(old, mine[-1], **limits) if r[5] > 0]
            Path(args.section).write_text(tracker_section(args.repo, old, mine[-1], worse), encoding="utf-8")
        github_output(regression=str(issue is not None).lower(), old=pair[0] if pair else "", new=pair[1] if pair else "")
        return 0
    if args.command == "tracker-narrow":
        original = Path(args.body).read_text(encoding="utf-8").replace("\r\n", "\n")
        body, comment = tracker_narrow(runs, args.sha, original, args.repo, **thresholds(args))
        Path(args.out).write_text(body, encoding="utf-8")
        sys.stdout.write(comment)
        github_output(changed=str(body.rstrip("\n") != original.rstrip("\n")).lower())
        return 0
    text, rng = narrow(runs, args.sha, *args.range, repo=args.repo, **thresholds(args))
    if text:
        sys.stdout.write(text)
    github_output(narrowed=str(rng is not None).lower(), old=rng[0] if rng else "", new=rng[1] if rng else "")
    return 0


if __name__ == "__main__":
    sys.exit(main())
