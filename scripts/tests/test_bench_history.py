"""The history of main's benchmarks records one run per commit and environment, orders the runs
by main's first-parent history, compares a run with an earlier run of its environment, flags
regressions at the configured thresholds, reports drift since the last release, and narrows a
regression's range with the run of a commit within it.

The runs are real gungraun output (scripts/tests/data/bench_main.jsonl: summaries of `cargo bench
-p terrio --bench instructions` and `-p terrio-cli --bench commands -- --output-format=json`),
with values scaled where a test needs a change."""

import copy
import json
import os
import subprocess
import sys
from pathlib import Path

import pytest

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import bench_history as bh

DATA = Path(__file__).resolve().parent / "data" / "bench_main.jsonl"
SCRIPT = Path(__file__).resolve().parents[1] / "bench_history.py"

ENV_A = {
    "rustc": "rustc 1.92.0 (ded5c06cf 2025-12-08)",
    "gungraun": "0.20.1",
    "valgrind": "3.22.0",
    "arch": "x86_64",
    "cpu_vendor": "AuthenticAMD",
    "glibc_tunables": "glibc.cpu.hwcaps=-ERMS",
    "cpu_flags": "avx avx2 bmi1 bmi2 fma",
    "cpu_model": "AMD EPYC 7763 64-Core Processor",
}
# Another toolchain: counts change without the code changing.
ENV_B = {**ENV_A, "rustc": "rustc 1.93.0 (254b59607 2026-01-19)"}


def real_text():
    return DATA.read_text(encoding="utf-8")


def scaled(factors=None, memory=None, cycles=None):
    """The real run with the instructions and estimated cycles of benchmarks scaled
    ({name: factor}), the estimated cycles alone scaled (cycles={name: factor}) and peak heaps
    shifted ({name: bytes})."""
    factors, memory, cycles = factors or {}, memory or {}, cycles or {}
    out = []
    for s in bh.bench_comment.summaries(real_text()):
        s = copy.deepcopy(s)
        name = bh.bench_name(s)
        for p in s["profiles"]:
            for key, metric in p["data"]["total"]["metrics"].items():
                v = metric.get("values")
                if not v or v.get("new") is None:
                    continue
                if key in ("Ir", "EstimatedCycles") and name in factors:
                    v["new"] = round(v["new"] * factors[name])
                if key == "EstimatedCycles" and name in cycles:
                    v["new"] = round(v["new"] * cycles[name])
                if key == "TotalUnits" and name in memory:
                    v["new"] = v["new"] + memory[name]
        out.append(s)
    return "\n".join(json.dumps(s) for s in out)


def names():
    return list(bh.values(real_text()))


def info(position, sha=None, release="v0.14.2"):
    sha = sha or f"{position:040x}"
    return {
        "sha": sha,
        "date": f"2026-12-{position % 28 + 1:02d}T06:00:00+00:00",
        "position": position,
        "describe": f"{release}-{position}-g{sha[:7]}",
        "release": release,
        "subject": f"commit {position}",
    }


def put(data, position, text=None, env=ENV_A, release="v0.14.2", ran=None):
    rec = info(position, release=release)
    assert bh.record(text if text is not None else real_text(), rec, env, data, ran=ran or f"2026-12-17T{position % 24:02d}:00:00+00:00")
    return rec["sha"]


def run_of(data, sha):
    return bh.find_run(bh.load_runs(data), sha)[-1]


def test_values_of_real_output():
    found = bh.values(real_text())
    assert len(found) >= 4
    cpu, cycles, _ = next(iter(found.values()))
    assert cpu > 0 and cycles >= cpu
    assert any(v[2] is not None for v in found.values()), "the commands report their peak heap"
    assert all(isinstance(x, int) for v in found.values() for x in v if x is not None)


def test_record_is_idempotent(tmp_path):
    sha = put(tmp_path, 10)
    path = bh.run_path(tmp_path, sha, bh.env_key(ENV_A))
    first = path.read_text(encoding="utf-8")
    # Recording the commit again in the same environment keeps the first record.
    assert not bh.record(scaled({names()[0]: 2.0}), info(10), ENV_A, tmp_path)
    assert path.read_text(encoding="utf-8") == first
    # Another environment adds a record of the same commit.
    assert bh.record(real_text(), info(10), ENV_B, tmp_path)
    assert len(bh.find_run(bh.load_runs(tmp_path), sha)) == 2
    rec = json.loads(first)
    assert rec["sha"] == sha and rec["env"] == bh.env_key(ENV_A) and rec["environment"]["cpu_model"].startswith("AMD")
    assert set(rec["values"]) == set(names())


def test_history_follows_first_parent_order(tmp_path):
    # Recorded out of order (30 benchmarked by hand after 40): history.json follows main.
    for position in (10, 40, 30):
        put(tmp_path, position)
    bh.write_history(tmp_path, tags=[{"name": "v0.14.2", "sha": "a" * 40, "position": 5, "date": None}], repo="o/r")
    h = json.loads((tmp_path / "history.json").read_text(encoding="utf-8"))
    assert [r["position"] for r in h["runs"]] == [10, 30, 40]
    assert sorted(b["name"] for b in h["benchmarks"]) == sorted(names())
    # Grouped by area in the order of cases.txt's sections: reprojection first.
    areas_in_order = list(dict.fromkeys(b["area"] for b in h["benchmarks"]))
    assert areas_in_order[0] == "Reprojection" and len(areas_in_order) == len({b["area"] for b in h["benchmarks"]})
    assert len(h["runs"][0]["values"]) == len(h["benchmarks"])
    assert h["environments"] == {bh.env_key(ENV_A): {k: ENV_A[k] for k in bh.ENV_FIELDS}}
    assert h["tags"][0]["name"] == "v0.14.2" and h["repo"] == "o/r"
    areas = {b["name"]: b["area"] for b in h["benchmarks"]}
    assert all(areas.values()) and "Other" not in {areas[n] for n in areas if n.startswith("cli ")}
    # Rebuilding from the same records gives the same file.
    before = (tmp_path / "history.json").read_text(encoding="utf-8")
    bh.write_history(tmp_path, tags=h["tags"], repo="o/r")
    assert (tmp_path / "history.json").read_text(encoding="utf-8") == before


def test_check_compares_with_the_same_environment(tmp_path):
    name = names()[0]
    old = put(tmp_path, 10)
    # A newer run in another environment, 50% more instructions: not compared with.
    put(tmp_path, 20, scaled({name: 1.5}), env=ENV_B)
    new = put(tmp_path, 30, scaled({name: 1.03}))
    runs = bh.load_runs(tmp_path)
    summary, issue, pair = bh.report(runs, run_of(tmp_path, new), repo="o/r")
    assert pair == (old, new)
    assert "environment changed" in summary and "rustc 1.93.0" in summary
    assert f"`{name}`" in issue and bh.marker(old, new) in issue and bh.range_marker(old, new) in issue
    assert f"https://github.com/o/r/compare/{old}...{new}" in issue
    assert "+3.0%" in issue


def test_environment_change_is_measured_on_the_same_commit(tmp_path):
    # 612c09c-like: the head recorded in two environments; the second compares with its twin.
    name = names()[0]
    put(tmp_path, 10)
    put(tmp_path, 20, scaled({name: 1.30}))  # the code changed between 10 and 20
    new_sha = info(20)["sha"]
    assert bh.record(scaled({name: 1.30 * 0.9}), info(20), ENV_B, tmp_path)
    new = next(r for r in bh.find_run(bh.load_runs(tmp_path), new_sha) if r["env"] == bh.env_key(ENV_B))
    summary, issue, _ = bh.report(bh.load_runs(tmp_path), new)
    assert issue is None
    assert "the same commit, so only the environment changed" in summary
    assert "−10.0%" in summary and "+30" not in summary


# Another machine model of another vendor, with the same flags: the same environment.
ENV_INTEL = {**ENV_A, "cpu_vendor": "GenuineIntel", "cpu_model": "Intel(R) Xeon(R) 6973P-C"}


def test_runs_on_two_machine_models_are_compared_with_a_note(tmp_path):
    name = names()[0]
    old = put(tmp_path, 10)
    new = put(tmp_path, 20, scaled({name: 1.03}), env=ENV_INTEL)
    assert bh.env_key(ENV_INTEL) == bh.env_key(ENV_A)
    runs = bh.load_runs(tmp_path)
    summary, issue, pair = bh.report(runs, run_of(tmp_path, new), repo="o/r")
    assert pair == (old, new) and "Environment change" not in summary
    note = "different machine models (AMD EPYC 7763 64-Core Processor, then Intel(R) Xeon(R) 6973P-C): the metrics can be noisier"
    assert note in summary and note in issue
    worse = [r for r in bh.compare(run_of(tmp_path, old), run_of(tmp_path, new)) if r[5] > 0]
    section = bh.tracker_section("o/r", run_of(tmp_path, old), run_of(tmp_path, new), worse)
    assert note in section and f"- [ ] `{name}`" in section
    # One machine model: no note.
    later = put(tmp_path, 30, scaled({name: 1.03}), env=ENV_INTEL)
    assert "machine models" not in bh.report(bh.load_runs(tmp_path), run_of(tmp_path, later))[0]


def test_a_record_named_by_older_environment_fields_joins_its_environment(tmp_path):
    sha = put(tmp_path, 10)
    path = bh.run_path(tmp_path, sha, bh.env_key(ENV_A))
    # Written when the vendor was part of the environment: another name, in the file and the record.
    rec = json.loads(path.read_text(encoding="utf-8"))
    rec["env"] = "0123456789"
    path.unlink()
    bh.run_path(tmp_path, sha, "0123456789").write_text(json.dumps(rec), encoding="utf-8")
    assert [r["env"] for r in bh.load_runs(tmp_path)] == [bh.env_key(ENV_A)]
    # The commit is recorded in that environment already, on either machine model.
    assert not bh.record(real_text(), info(10), ENV_INTEL, tmp_path)
    assert len(bh.load_runs(tmp_path)) == 1


@pytest.mark.parametrize(("factor", "flagged"), [(1.04, False), (1.5, True)])
def test_first_run_of_an_environment_reports_large_steps_only(tmp_path, factor, flagged):
    name = names()[0]
    old = put(tmp_path, 10)
    new = put(tmp_path, 20, scaled({name: factor}), env=ENV_B)
    runs = bh.load_runs(tmp_path)
    summary, issue, pair = bh.report(runs, run_of(tmp_path, new), repo="o/r")
    assert "Environment change" in summary
    assert f"`{name}`" in summary  # what moved across the change, for information
    assert (pair == (old, new)) == flagged and (issue is not None) == flagged
    # The tracker's section, as `check --section` writes it, says what else changed.
    base, limits = bh.baseline(runs, run_of(tmp_path, new))
    worse = [r for r in bh.compare(base, run_of(tmp_path, new), **limits) if r[5] > 0]
    assert bool(worse) == flagged
    if flagged:
        section = bh.tracker_section("o/r", base, run_of(tmp_path, new), worse)
        for text in (issue, section):
            assert "The environment changed too (rustc 1.92.0" in text and f"`{name}`" in text
        assert "in the same environment" not in issue


def test_cpu_flags_valgrind_hides_do_not_split_environments(tmp_path):
    # Runners with and without GFNI, recorded with the flags of the time.
    name = names()[0]
    flags = ENV_A["cpu_flags"]
    old = put(tmp_path, 10, env={**ENV_A, "cpu_flags": f"adx {flags} sha_ni vaes vpclmulqdq"})
    new = put(tmp_path, 20, scaled({name: 1.03}), env={**ENV_A, "cpu_flags": f"adx {flags} fsrm sha_ni vaes vpclmulqdq gfni"})
    summary, issue, pair = bh.report(bh.load_runs(tmp_path), run_of(tmp_path, new))
    assert pair == (old, new) and "+3.0%" in issue
    assert "nvironment change" not in summary
    # A re-run of a commit recorded under the old flags dedupes against the normalized environment.
    assert not bh.record(real_text(), info(10), ENV_A, tmp_path)
    assert len(bh.load_runs(tmp_path)) == 2


@pytest.mark.parametrize(
    ("factor", "flagged"),
    [(1.019, False), (1.0201, True), (0.97, False), (1.0001, False)],
)
def test_cpu_threshold(tmp_path, factor, flagged):
    name = names()[0]
    put(tmp_path, 10)
    new = put(tmp_path, 20, scaled({name: factor}))
    _, issue, _ = bh.report(bh.load_runs(tmp_path), run_of(tmp_path, new))
    assert (issue is not None) is flagged  # an improvement never opens an issue


def test_memory_needs_percent_and_floor(tmp_path):
    heaps = {n: v[2] for n, v in bh.values(real_text()).items() if v[2]}
    big = max(heaps, key=heaps.get)  # about 14 MB
    put(tmp_path, 10)
    # 6% more: flagged, as it is also over 64 KiB.
    loud = put(tmp_path, 20, scaled(memory={big: round(heaps[big] * 0.06)}))
    runs = bh.load_runs(tmp_path)
    _, issue, _ = bh.report(runs, run_of(tmp_path, loud))
    assert issue is not None and "memory (peak heap)" in issue
    # The same 6% under a 1 MB floor: not flagged.
    assert bh.report(runs, run_of(tmp_path, loud), memory_floor=1_000_000)[1] is None
    # 80 KiB more, over the floor but 0.6%: not flagged.
    quiet = put(tmp_path, 30, scaled(memory={big: 80 * 1024}))
    rows = bh.compare(run_of(tmp_path, put(tmp_path, 25)), run_of(tmp_path, quiet))
    assert [r for r in rows if r[0] == big and r[1] == "memory"][0][5] == 0
    # Heap is exact: one byte more is a change of the values, not of the flag.
    assert [r for r in rows if r[0] == big and r[1] == "memory"][0][3] - heaps[big] == 80 * 1024


@pytest.mark.parametrize(
    ("cycles", "heap", "flagged"),
    [(1.03, 0, False), (1.049, 0, False), (1.051, 0, True), (1.0, 0.03, False), (1.0, 0.049, False), (1.0, 0.051, True)],
)
def test_speed_and_memory_use_five_percent(tmp_path, cycles, heap, flagged):
    """Speed (estimated cycles) and memory move with the code's layout and small heap changes,
    so they need 5%; CPU keeps 2% (test_cpu_threshold)."""
    heaps = {n: v[2] for n, v in bh.values(real_text()).items() if v[2]}
    big = max(heaps, key=heaps.get)  # about 14 MB, far over the 64 KiB floor at 3%
    put(tmp_path, 10)
    new = put(tmp_path, 20, scaled(cycles={big: cycles}, memory={big: round(heaps[big] * heap)}))
    rows = bh.compare(run_of(tmp_path, put(tmp_path, 15)), run_of(tmp_path, new))
    assert [r for r in rows if r[0] == big and r[1] == "cpu"][0][5] == 0  # instructions unchanged
    _, issue, _ = bh.report(bh.load_runs(tmp_path), run_of(tmp_path, new))
    assert (issue is not None) is flagged


def test_cycles_threshold_is_configurable(tmp_path):
    name = names()[0]
    put(tmp_path, 10)
    new = put(tmp_path, 20, scaled(cycles={name: 1.03}))
    runs = bh.load_runs(tmp_path)
    assert bh.report(runs, run_of(tmp_path, new))[1] is None
    assert bh.report(runs, run_of(tmp_path, new), cycles_threshold=2.0)[1] is not None


def test_thresholds_are_configurable(tmp_path):
    name = names()[0]
    put(tmp_path, 10)
    new = put(tmp_path, 20, scaled({name: 1.03}))
    runs = bh.load_runs(tmp_path)
    assert bh.report(runs, run_of(tmp_path, new))[1] is not None
    assert bh.report(runs, run_of(tmp_path, new), threshold=5.0)[1] is None


def test_drift_since_the_last_release(tmp_path):
    name = names()[0]
    put(tmp_path, 5, release="v0.14.1")
    first = put(tmp_path, 10)  # the first run after v0.14.2
    put(tmp_path, 20, scaled({name: 1.015}))
    new = put(tmp_path, 30, scaled({name: 1.03}))
    runs = bh.load_runs(tmp_path)
    assert bh.since_release(runs, run_of(tmp_path, new))["sha"] == first
    summary, issue, _ = bh.report(runs, run_of(tmp_path, new))
    # +1.5% since the previous run: no issue; +3% since the release: in the summary, for the
    # instructions (2%), not the estimated cycles (5%).
    assert issue is None
    drift = summary.split("Since v0.14.2")[1]
    assert drift.startswith(f" (first run after it: `{first[:7]}`): 1 measure moved")
    assert f"`{name}`" in drift and "+3.0%" in drift


def test_narrow_keeps_the_side_of_the_step(tmp_path):
    name = names()[0]
    old = put(tmp_path, 10)
    new = put(tmp_path, 50, scaled({name: 1.10}))
    before = put(tmp_path, 20)
    after = put(tmp_path, 40, scaled({name: 1.10}))
    runs = bh.load_runs(tmp_path)
    text, rng = bh.narrow(runs, before, old, new)
    assert rng == (before, new) and "after it" in text and bh.range_marker(before, new) in text
    text, rng = bh.narrow(runs, after, before, new)
    assert rng == (before, after) and "at or before it" in text
    # Outside the range: nothing to say.
    assert bh.narrow(runs, old, before, new) == (None, None)


def test_narrow_names_the_later_of_two_steps(tmp_path):
    # Instructions step at 20, memory step at 40: the range keeps the first and names the second.
    first, second = names()[0], next(n for n, v in bh.values(real_text()).items() if v[2])
    old = put(tmp_path, 10)
    put(tmp_path, 20, scaled({first: 1.10}))
    mid = put(tmp_path, 30, scaled({first: 1.10}))
    new = put(tmp_path, 50, scaled({first: 1.10}, memory={second: 1_000_000}))
    text, rng = bh.narrow(bh.load_runs(tmp_path), mid, old, new, repo="o/r")
    assert rng == (old, mid)
    assert f"`{second}` memory" in text and f"https://github.com/o/r/compare/{mid}...{new}" in text


def test_narrow_needs_the_same_environment(tmp_path):
    name = names()[0]
    old = put(tmp_path, 10)
    new = put(tmp_path, 50, scaled({name: 1.10}))
    mid = put(tmp_path, 30, env=ENV_B)
    text, rng = bh.narrow(bh.load_runs(tmp_path), mid, old, new)
    assert rng is None and "environment differs" in text


def test_narrow_measures_from_the_first_baseline(tmp_path):
    # Two steps of 1.5% (3% in all) between 10 and 50: once the range starts after the first step,
    # its own ends differ by less than the threshold, and the commit must still be found.
    a = names()[0]
    old, at, before, new = put(tmp_path, 10), put(tmp_path, 20, scaled({a: 1.015})), put(tmp_path, 30, scaled({a: 1.015})), put(tmp_path, 50, scaled({a: 1.03}))
    body = bh.tracker_add("", regression(tmp_path, old, new))[0]
    runs = bh.load_runs(tmp_path)
    body, _ = bh.tracker_narrow(runs, at, body)
    assert bh.item_marker((old, new), (at, new)) in body
    body, comment = bh.tracker_narrow(runs, before, body)
    assert "no longer differ" not in comment
    assert bh.item_marker((old, new), (before, new)) in body


def test_a_rerun_uses_the_record_of_its_environment(tmp_path):
    # The range was run in A; the commit within it in A, then in B: A's record places the step.
    a = names()[0]
    old, new = put(tmp_path, 10), put(tmp_path, 30, scaled({a: 1.10}))
    mid = put(tmp_path, 20, scaled({a: 1.10}), ran="2026-12-17T10:00:00+00:00")
    put(tmp_path, 20, env=ENV_B, ran="2026-12-18T10:00:00+00:00")
    assert bh.narrow(bh.load_runs(tmp_path), mid, old, new)[1] == (old, mid)
    # `check` compares the run of the environment it is given, not the one recorded last.
    out = tmp_path / "out"
    for env, regression_found in ((ENV_A, "true"), (ENV_B, "false")):
        out.write_text("")
        subprocess.run(
            [sys.executable, SCRIPT, "check", "--sha", mid, "--data", tmp_path, "--env-key", bh.env_key(env)],
            env={**os.environ, "GITHUB_OUTPUT": str(out)}, check=True, capture_output=True,
        )
        assert f"regression={regression_found}\n" in out.read_text()


def test_environment_from_cpuinfo(tmp_path):
    cpuinfo = tmp_path / "cpuinfo"
    cpuinfo.write_text(
        "processor\t: 0\nvendor_id\t: AuthenticAMD\nmodel name\t: AMD EPYC 7763 64-Core Processor\n"
        "flags\t\t: fpu sse4_2 avx avx2 bmi2 avx512f fma rdrand adx fsrm gfni sha_ni vaes vpclmulqdq\n",
        encoding="utf-8",
    )
    tools = tmp_path / "main.env"
    tools.write_text("rustc=rustc 1.92.0 (ded5c06cf 2025-12-08)\nvalgrind=valgrind-3.22.0\ngungraun=0.20.1\narch=x86_64\n", encoding="utf-8")
    without_tunables = bh.environment(cpuinfo, bh.read_env(tools))
    with tools.open("a", encoding="utf-8") as f:
        f.write("glibc_tunables=glibc.cpu.hwcaps=-ERMS\n")
    env = bh.environment(cpuinfo, bh.read_env(tools))
    assert env["cpu_flags"] == "avx avx2 bmi2 fma sse4_2"  # dispatch flags Valgrind shows only
    assert env["valgrind"] == "3.22.0" and env["rustc"].startswith("rustc 1.92.0")
    # The model is recorded but does not split environments.
    assert bh.env_key({**env, "cpu_model": "AMD EPYC 9V74"}) == bh.env_key(env)
    assert bh.env_key({**env, "cpu_flags": "avx"}) != bh.env_key(env)
    # glibc's way of copying changes the counts: runs with and without it are not one environment.
    assert env["glibc_tunables"] == "glibc.cpu.hwcaps=-ERMS"
    assert bh.env_key(without_tunables) != bh.env_key(env)
    assert bh.env_changes(without_tunables, env) == "glibc_tunables ? → glibc.cpu.hwcaps=-ERMS"


def git(repo, *args):
    env = {**os.environ, "GIT_AUTHOR_NAME": "t", "GIT_AUTHOR_EMAIL": "t@example.com", "GIT_COMMITTER_NAME": "t", "GIT_COMMITTER_EMAIL": "t@example.com"}
    return subprocess.run(["git", *args], cwd=repo, env=env, check=True, capture_output=True, text=True).stdout.strip()


def test_command_line(tmp_path):
    repo, data = tmp_path / "repo", tmp_path / "data"
    repo.mkdir()
    git(repo, "init", "-q", "-b", "main")
    shas = []
    for k in range(3):
        (repo / "f").write_text(str(k))
        git(repo, "add", "f")
        git(repo, "commit", "-q", "-m", f"commit {k}")
        if k == 0:
            git(repo, "tag", "-a", "v1.0.0", "-m", "v1.0.0")
        shas.append(git(repo, "rev-parse", "HEAD"))
    tools = tmp_path / "main.env"
    tools.write_text("rustc=rustc 1.92.0\nvalgrind=valgrind-3.22.0\ngungraun=0.20.1\narch=x86_64\n")
    cpuinfo = tmp_path / "cpuinfo"
    cpuinfo.write_text("vendor_id\t: GenuineIntel\nmodel name\t: Xeon\nflags\t\t: avx2\n")
    runs = {0: real_text(), 2: scaled({names()[0]: 1.05})}
    out = tmp_path / "github_output"
    for k, text in runs.items():
        results = tmp_path / f"run{k}.json"
        results.write_text(text)
        cmd = [sys.executable, str(SCRIPT), "record", str(results), "--sha", shas[k][:10], "--data", str(data), "--git-dir", str(repo)]
        cmd += ["--env", str(tools), "--cpuinfo", str(cpuinfo), "--repo", "o/r"]
        res = subprocess.run(cmd, check=True, capture_output=True, text=True, env={**os.environ, "GITHUB_OUTPUT": str(out)})
        assert "Recorded" in res.stdout
    h = json.loads((data / "history.json").read_text())
    assert [r["sha"] for r in h["runs"]] == [shas[0], shas[2]]
    assert [r["position"] for r in h["runs"]] == [1, 3]
    assert h["runs"][1]["release"] == "v1.0.0" and h["runs"][1]["describe"].startswith("v1.0.0-2-g")
    assert h["tags"] == [{"name": "v1.0.0", "sha": shas[0], "position": 1, "date": h["tags"][0]["date"]}]
    out.write_text("")
    issue = tmp_path / "issue.md"
    cmd = [sys.executable, str(SCRIPT), "check", "--sha", shas[2], "--data", str(data), "--issue", str(issue), "--repo", "o/r"]
    res = subprocess.run(cmd, check=True, capture_output=True, text=True, env={**os.environ, "GITHUB_OUTPUT": str(out)})
    assert "1 regression" in res.stdout or "regressions" in res.stdout
    assert out.read_text().splitlines() == ["regression=true", f"old={shas[0]}", f"new={shas[2]}"]
    assert issue.read_text().startswith(bh.marker(shas[0], shas[2]))
    # Recording a commit again says so, for the workflow to skip the check.
    out.write_text("")
    cmd = [sys.executable, str(SCRIPT), "record", str(tmp_path / "run0.json"), "--sha", shas[0], "--data", str(data), "--git-dir", str(repo)]
    cmd += ["--env", str(tools), "--cpuinfo", str(cpuinfo)]
    res = subprocess.run(cmd, check=True, capture_output=True, text=True, env={**os.environ, "GITHUB_OUTPUT": str(out)})
    assert "Already recorded" in res.stdout and "recorded=false" in out.read_text()


def regression(tmp_path, old, new, repo="o/r"):
    """The tracker section of old → new, as `check --section` writes it."""
    o, n = run_of(tmp_path, old), run_of(tmp_path, new)
    return bh.tracker_section(repo, o, n, [r for r in bh.compare(o, n) if r[5] > 0])


def test_tracker_sections_ticks_and_notes(tmp_path):
    """A new tracker, a second range, a range already listed, a body edited on the web (CRLF, a
    tick, a note): the job adds only its sections and keeps everything else."""
    a, b = names()[:2]
    r1, r2 = put(tmp_path, 10), put(tmp_path, 20, scaled({a: 1.10}))
    r3 = put(tmp_path, 30, scaled({a: 1.10, b: 1.10}))
    first = regression(tmp_path, r1, r2)
    assert first.startswith(f"### `{r1[:7]}…{r2[:7]}` (10 commits, [compare](https://github.com/o/r/compare/{r1}...{r2}))")
    assert f"- [ ] `{a}`: CPU +10.0%, speed +10.0%" in first and f"`{b}`" not in first
    body, added, fresh = bh.tracker_add("", first)
    assert added and fresh and body.startswith(bh.TRACKER) and body.endswith(first)
    # The same range again, in the body as GitHub returns it after a web edit: nothing added.
    edited = body.replace(f"- [ ] `{a}`", f"- [x] `{a}`").replace("\n", "\r\n") + "\r\nNot real: a layout change.\r\n"
    again, added, _ = bh.tracker_add(edited, first)
    assert not added and again == edited.replace("\r\n", "\n")
    # A second range: appended after the user's note, the tick kept.
    second = regression(tmp_path, r2, r3)
    body, added, fresh = bh.tracker_add(edited, second)
    assert added and not fresh and f"- [x] `{a}`" in body and "Not real: a layout change." in body and body.endswith(second)
    assert body.count(bh.TRACKER) == 1
    # A tracker near GitHub's body limit: the section starts a new one.
    full = body + "x" * (bh.TRACKER_LIMIT - len(body))
    new_body, added, fresh = bh.tracker_add(full, regression(tmp_path, r1, r3))
    assert added and fresh and new_body.startswith(bh.TRACKER) and len(new_body) < 2000


def test_tracker_narrows_only_open_ranges_that_hold_the_commit(tmp_path):
    a, b = names()[:2]
    old, mid, new = put(tmp_path, 10), put(tmp_path, 20, scaled({a: 1.10})), put(tmp_path, 30, scaled({a: 1.10}))
    other_old, other_new = put(tmp_path, 40, scaled({a: 1.10})), put(tmp_path, 50, scaled({a: 1.10, b: 1.10}))
    open_range = regression(tmp_path, old, new)
    other = regression(tmp_path, other_old, other_new)  # does not hold `mid`
    body = bh.tracker_add(bh.tracker_add("", open_range)[0], other)[0] + "\nA note.\n"
    runs = bh.load_runs(tmp_path)
    narrowed, comment = bh.tracker_narrow(runs, mid, body, "o/r")
    assert f"### `{old[:7]}…{mid[:7]}` (10 commits" in narrowed and f"first found in `{old[:7]}…{new[:7]}`" in narrowed
    assert bh.item_marker((old, new), (old, mid)) in narrowed and "terrio-bench-range" not in comment
    assert narrowed.split("\n")[1:] != body.split("\n")[1:] and "A note." in narrowed
    assert other in narrowed  # untouched
    assert comment.startswith(f"**Range first found in `{old[:7]}…{new[:7]}`.**") and comment.count("**Range") == 1
    # Once every line of a range is checked, bisection leaves it alone.
    done = body.replace(f"- [ ] `{a}`: CPU +10.0%", f"- [x] `{a}`: CPU +10.0%", 1)
    assert bh.tracker_narrow(runs, mid, done, "o/r") == (done, "")
    # A sub-task of the user's, indented under a ticked line, does not keep the range open.
    noted = done.replace(f"- [x] `{a}`: CPU +10.0%, speed +10.0%", f"- [x] `{a}`: CPU +10.0%, speed +10.0%\n  - [ ] `{a}`: look at the profile", 1)
    assert bh.tracker_narrow(runs, mid, noted, "o/r") == (noted, "")
    # The body as `gh -q .body` gives it (one more newline): narrowing twice does not grow it.
    once = bh.tracker_narrow(runs, mid, body + "\n", "o/r")[0]
    assert once == bh.tracker_narrow(runs, mid, once + "\n", "o/r")[0] == narrowed.rstrip("\n") + "\n"
    # Ticked benchmarks no longer steer the bisection: with `a` ticked, only `b` is bisected.
    two = regression(tmp_path, old, other_new)  # a at 20, b at 50
    body2 = bh.tracker_add("", two)[0]
    assert f"- [ ] `{a}`" in body2 and f"- [ ] `{b}`" in body2
    both = bh.tracker_narrow(runs, mid, body2, "o/r")[1]
    assert "more than one step" in both  # a moved at mid, b only later
    only_b = bh.tracker_narrow(runs, mid, body2.replace(f"- [ ] `{a}`", f"- [x] `{a}`"), "o/r")[1]
    assert "None of the regressed measures are worse there yet" in only_b  # b's step: after mid
    # A commit run on another machine cannot place the step: a comment, the range unchanged.
    elsewhere = put(tmp_path, 25, scaled({a: 1.10}), env=ENV_B)
    same, comment = bh.tracker_narrow(bh.load_runs(tmp_path), elsewhere, body, "o/r")
    assert same == body and "environment differs" in comment


def test_tracker_command_line(tmp_path):
    name = names()[0]
    data = tmp_path / "data"
    old, new = put(data, 10), put(data, 20, scaled({name: 1.10}))
    out = tmp_path / "out"
    out.write_text("")
    env = {**os.environ, "GITHUB_OUTPUT": str(out)}
    section, issue = tmp_path / "section.md", tmp_path / "issue.md"
    subprocess.run([sys.executable, str(SCRIPT), "check", "--sha", new, "--data", str(data), "--issue", str(issue),
                    "--section", str(section), "--repo", "o/r"], check=True, capture_output=True, text=True, env=env)
    assert section.read_text() == regression(data, old, new)
    empty = tmp_path / "empty.md"
    empty.write_text("")
    res = subprocess.run([sys.executable, str(SCRIPT), "tracker-add", "--body", str(empty), "--section", str(section)],
                         check=True, capture_output=True, text=True, env=env)
    assert res.stdout.startswith(bh.TRACKER) and out.read_text().splitlines()[-2:] == ["added=true", "fresh=true"]
    body = tmp_path / "body.md"
    body.write_text(res.stdout.replace("\n", "\r\n"))
    mid = put(data, 15, scaled({name: 1.10}))
    new_body = tmp_path / "new.md"
    out.write_text("")
    res = subprocess.run([sys.executable, str(SCRIPT), "tracker-narrow", "--sha", mid, "--body", str(body), "--out", str(new_body),
                          "--data", str(data), "--repo", "o/r"], check=True, capture_output=True, text=True, env=env)
    assert "changed=true" in out.read_text() and "The range is now" in res.stdout and "terrio-bench-range" not in res.stdout
    assert bh.item_marker((old, new), (old, mid)) in new_body.read_text() and "\r" not in new_body.read_text()
    # In place, --body and --out the same file: still reported as changed.
    out.write_text("")
    subprocess.run([sys.executable, str(SCRIPT), "tracker-narrow", "--sha", mid, "--body", str(body), "--out", str(body),
                    "--data", str(data), "--repo", "o/r"], check=True, capture_output=True, text=True, env=env)
    assert "changed=true" in out.read_text() and body.read_text() == new_body.read_text()


def test_a_rerun_reports_and_a_daily_failure_of_the_history_does_not_fail_the_benchmark():
    workflow = (Path(__file__).resolve().parents[2] / ".github" / "workflows" / "bench.yml").read_text()
    history = workflow[workflow.index("\n  history:\n") :]
    # A rerun finds its commit recorded already: the comparison and the tracker must still run.
    assert "steps.record.outputs.recorded" not in history
    # A failed `bench` run of the schedule starts claude-fix-main.yml, which can't fix this job.
    assert "\n    continue-on-error: ${{ github.event_name == 'schedule' }}\n" in history
    # Without `shell: bash`, GitHub's shell has no pipefail: `check | tee` would hide a failed check.
    step = history[history.index("- name: Compare with main's earlier runs\n") :].split("\n      - ")[0]
    assert "        shell: bash" in step
    # The run just made, not another environment's record of the same commit.
    assert '--env-key "$ENV_KEY"' in step and "ENV_KEY: ${{ steps.record.outputs.env }}" in step
