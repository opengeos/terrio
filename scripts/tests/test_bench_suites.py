"""Tests of scripts/bench_suites.py: the history of the exact benchmark tables along main."""

import json
import os
import subprocess
import sys
from pathlib import Path

import pytest

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import bench_suites as bs

REMOTE = "crates/terrio/tests/data/remote_budget.txt"
PYTHON = "python/tests/data/memory_scaling.txt"


def git(repo, *args):
    env = {**os.environ, "GIT_AUTHOR_NAME": "t", "GIT_AUTHOR_EMAIL": "t@example.com", "GIT_COMMITTER_NAME": "t", "GIT_COMMITTER_EMAIL": "t@example.com"}
    return subprocess.run(["git", *args], cwd=repo, env=env, check=True, capture_output=True, text=True).stdout.strip()


def commit(repo, files, message):
    for path, text in files.items():
        (repo / path).parent.mkdir(parents=True, exist_ok=True)
        (repo / path).write_text(text)
        git(repo, "add", path)
    git(repo, "commit", "-q", "-m", message)
    return git(repo, "rev-parse", "HEAD")


def test_the_versions_of_each_table_along_main(tmp_path):
    repo = tmp_path / "repo"
    repo.mkdir()
    git(repo, "init", "-q", "-b", "main")
    added = commit(repo, {REMOTE: "# case requests bytes: written by the test\ncog 2 100\nzarr 6 50\n"}, "add the table")
    commit(repo, {"README": "unrelated"}, "unrelated")
    changed = commit(repo, {REMOTE: "# case requests bytes: written by the test\ncog 2 100\nzarr 5 50\n"}, "zarr: one request less")
    # A change on a branch counts where main merges it, at the merge commit.
    git(repo, "switch", "-q", "-c", "side")
    commit(repo, {REMOTE: "# case requests bytes round_trips: written by the test\ncog 2 100 2\nzarr 5 50 5\n"}, "round trips")
    git(repo, "switch", "-q", "main")
    git(repo, "merge", "-q", "--no-ff", "-m", "Merge side", "side")
    merged = git(repo, "rev-parse", "HEAD")
    python = commit(repo, {PYTHON: "# case peak_small_MiB peak_large_MiB: written by the test\nwarp 8.7 127.1\n"}, "python table")
    out = tmp_path / "suites.json"
    assert bs.main(["--repo", str(repo), "--rev", "main", "--out", str(out)]) == 0
    suites = {s["id"]: s for s in json.loads(out.read_text())["suites"]}
    assert list(suites) == ["remote", "commands", "python"]
    remote = suites["remote"]["versions"]
    assert [v["sha"] for v in remote] == [added, changed, merged]
    assert remote[0]["columns"] == ["requests", "bytes"] and remote[0]["rows"] == {"cog": [2, 100], "zarr": [6, 50]}
    assert remote[2]["columns"] == ["requests", "bytes", "round_trips"] and remote[2]["rows"]["zarr"] == [5, 50, 5]
    assert remote[2]["subject"] == "Merge side" and len(remote[2]["date"]) == 10
    assert suites["commands"]["versions"] == []
    assert suites["python"]["versions"][0]["sha"] == python
    assert suites["python"]["versions"][0]["rows"] == {"warp": [8.7, 127.1]}
    # Up to an earlier commit, the later versions are not there.
    assert bs.main(["--repo", str(repo), "--rev", changed, "--out", str(out)]) == 0
    assert [v["sha"] for v in json.loads(out.read_text())["suites"][0]["versions"]] == [added, changed]


def test_parse_handles_integers_floats_and_scientific_notation():
    columns, rows = bs.parse("# case requests bytes peak_small_MiB: note\ncog 2 1e6 8.5\n")
    assert columns == ["requests", "bytes", "peak_small_MiB"]
    assert rows == {"cog": [2, 1_000_000.0, 8.5]}
    assert isinstance(rows["cog"][0], int)


@pytest.mark.parametrize("bad", ["nan", "inf", "-inf"])
def test_parse_rejects_non_finite_numbers(bad):
    with pytest.raises(ValueError, match="not a finite number"):
        bs.parse(f"# case requests: note\ncog {bad}\n")


def test_table_deletion_and_identical_restoration_are_recorded(tmp_path):
    repo = tmp_path / "repo"
    repo.mkdir()
    git(repo, "init", "-q", "-b", "main")
    table = "# case requests bytes: written by the test\ncog 2 100\n"
    added = commit(repo, {REMOTE: table}, "add table")
    # Comment-only edit should still be suppressed.
    commit(repo, {REMOTE: "# case requests bytes: updated comment\ncog 2 100\n"}, "comment only")
    git(repo, "rm", "-q", REMOTE)
    git(repo, "commit", "-q", "-m", "remove table")
    removed = git(repo, "rev-parse", "HEAD")
    restored = commit(repo, {REMOTE: table}, "restore table")

    versions = bs.history(repo, "main", REMOTE)
    assert [v["sha"] for v in versions] == [added, removed, restored]
    assert versions[1]["removed"] is True and versions[1]["columns"] == [] and versions[1]["rows"] == {}
    assert "removed" not in versions[2] and versions[2]["rows"] == {"cog": [2, 100]}


def test_the_history_job_writes_main_s_tables_and_goes_on_when_it_fails():
    # A bisection run records an older commit; the tables still end at main's head, and a failure
    # of this extra must not stop the record.
    workflow = (Path(__file__).resolve().parents[2] / ".github" / "workflows" / "bench.yml").read_text()
    lines = [line.strip() for line in workflow.splitlines() if "bench_suites.py" in line and not line.strip().startswith("#")]
    assert len(lines) == 1
    assert "--rev origin/main" in lines[0] and lines[0].endswith("||")
