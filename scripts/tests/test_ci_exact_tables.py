"""The exact tables of remote reads and memory run daily, in daily-failure fixes and `ci:all` pull
requests, and nowhere else (docs/testing.md, "Exact tables, checked daily")."""

import json
import os
import re
import shutil
import subprocess
import textwrap
from pathlib import Path

import pytest

ROOT = Path(__file__).resolve().parents[2]
WORKFLOWS = [ROOT / ".github" / "workflows" / name for name in ("ci.yml", "ci-platforms.yml")]

LEFT_OUT = "--ignore=tests/test_memory_scaling.py"
CASES = [
    (("schedule",), True),
    (("workflow_dispatch",), True),
    (("pull_request", "ci-fix/abc123"), True),
    (("pull_request", "feature", ["ci:all"]), True),
    (("pull_request", "feature", ["ci:bench"]), False),
    (("push",), False),
    (("merge_group",), False),
]


def evaluate(expression, event, head_ref="", labels=()):
    """A GitHub expression of the forms used here, with its operators' rules: `a && b` is b when a
    is truthy, else a; `a || b` is a when a is truthy, else b; an empty string is false."""
    context = {
        "github.event_name": repr(event),
        "github.head_ref": repr(head_ref),
        "github.event.pull_request.labels.*.name": repr(list(labels)),
    }
    py = expression
    py = re.sub(r"startsWith\(([^,]+), ([^)]+)\)", r"(\1).startswith(\2)", py)
    py = re.sub(r"contains\(([^,]+), ([^)]+)\)", r"((\2) in (\1))", py)
    for name, value in context.items():
        py = py.replace(name, value)
    py = re.sub(r"!(?=\()", "not ", py)
    py = py.replace("&&", " and ").replace("||", " or ")
    return eval(py)  # noqa: S307 - the workflow's own text, with constants only


def env(workflow, name):
    match = re.search(rf"^  {name}: \$\{{\{{ (.+) \}}\}}$", workflow.read_text(), re.M)
    assert match, f"{workflow.name}: no workflow-level {name}"
    return match.group(1)


def job_block(text, job):
    match = re.search(rf"^  {job}:\n(.*?)(?=^  \S|\Z)", text, re.M | re.S)
    assert match, f"missing job {job}"
    return match.group(1)


def test_the_tables_run_daily_and_in_fixes_only():
    for workflow in WORKFLOWS:
        profile = env(workflow, "NEXTEST_PROFILE")
        for args, run in CASES:
            assert evaluate(profile, *args) == ("default" if run else "pr"), (workflow.name, args)
    # The Python table: in ci.yml, the python job takes the choice of the `changes` job (below).
    addopts = env(WORKFLOWS[1], "PYTEST_ADDOPTS")
    for args, run in CASES:
        assert evaluate(addopts, *args) == ("" if run else LEFT_OUT), args


def test_ci_changes_job_emits_nextest_profile(tmp_path):
    """The `changes` job's shell logic is what `check` and `python` actually consume."""
    if not shutil.which("bash") or not shutil.which("jq"):
        pytest.skip("needs bash and jq")
    ci = (ROOT / ".github" / "workflows" / "ci.yml").read_text()
    match = re.search(
        r"(          emit\(\) \{\n.*?emit nextest_profile pr\n          fi)",
        job_block(ci, "changes"),
        re.S,
    )
    assert match, "missing nextest_profile gate in changes job"
    script = textwrap.dedent(match.group(1))
    for args, run in CASES:
        event = args[0]
        head_ref = args[1] if len(args) > 1 else ""
        labels = args[2] if len(args) > 2 else []
        out = tmp_path / "github_output"
        out.write_text("")
        run_env = {
            **os.environ,
            "GITHUB_OUTPUT": str(out),
            "EVENT": event,
            "PR": "",
            "HEAD_REF": head_ref,
            "EVENT_LABELS": json.dumps(labels),
        }
        result = subprocess.run(["bash", "-eu", "-c", script], env=run_env, check=True)
        assert result.returncode == 0
        expected = f"nextest_profile={'default' if run else 'pr'}\n"
        assert out.read_text() == expected, args


def test_ci_job_level_nextest_profile_overrides():
    ci = (ROOT / ".github" / "workflows" / "ci.yml").read_text()
    assert "nextest_profile: ${{ steps.pick.outputs.nextest_profile }}" in job_block(ci, "changes")
    assert "NEXTEST_PROFILE: ${{ needs.changes.outputs.nextest_profile }}" in job_block(ci, "check")
    for job in ("gdal", "real-data"):
        assert "NEXTEST_PROFILE: pr" in job_block(ci, job), job
    assert (
        "PYTEST_ADDOPTS: ${{ needs.changes.outputs.nextest_profile == 'pr' && '%s' || '' }}" % LEFT_OUT
    ) in job_block(ci, "python")
    assert f"PYTEST_ADDOPTS: {LEFT_OUT}\n" in job_block(ci, "real-data")


def test_a_release_leaves_the_python_table_out():
    """Its wheels are another build than the one the table was written with."""
    text = (ROOT / ".github/workflows/release-build.yml").read_text()
    runs = [line for line in text.splitlines() if "run: python -m pytest" in line]
    assert runs and all(LEFT_OUT in line for line in runs)


def test_the_exact_tables_workflow_installs_what_the_python_table_needs():
    """A module the Python memory test skips without is installed, or the job passes unchecked."""
    test = (ROOT / "python" / "tests" / "test_memory_scaling.py").read_text()
    workflow = (ROOT / ".github" / "workflows" / "exact-tables.yml").read_text()
    needed = re.findall(r'importorskip\("([^"]+)"\)', test)
    install = re.search(r"pip install (.+)", workflow).group(1).split()
    assert needed and not set(needed) - set(install), (needed, install)
