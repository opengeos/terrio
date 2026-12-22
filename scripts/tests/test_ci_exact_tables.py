"""The exact tables of remote reads and command memory run daily, in daily-failure fixes and
`ci:all` pull requests, and nowhere else (docs/testing.md, "Exact tables, checked daily")."""

import re
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
WORKFLOWS = [ROOT / ".github" / "workflows" / name for name in ("ci.yml", "ci-platforms.yml")]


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
    cases = [
        (("schedule",), True),
        (("workflow_dispatch",), True),
        (("pull_request", "ci-fix/abc123"), True),
        (("pull_request", "feature", ["ci:all"]), True),
        (("pull_request", "feature", ["ci:bench"]), False),
        (("push",), False),
        (("merge_group",), False),
    ]
    for workflow in WORKFLOWS:
        profile = env(workflow, "NEXTEST_PROFILE")
        for args, run in cases:
            assert evaluate(profile, *args) == ("default" if run else "pr"), (workflow.name, args)


def test_ci_job_level_nextest_profile_overrides():
    ci = (ROOT / ".github" / "workflows" / "ci.yml").read_text()
    assert "nextest_profile: ${{ steps.pick.outputs.nextest_profile }}" in job_block(ci, "changes")
    assert "NEXTEST_PROFILE: ${{ needs.changes.outputs.nextest_profile }}" in job_block(ci, "check")
    for job in ("gdal", "real-data"):
        assert "NEXTEST_PROFILE: pr" in job_block(ci, job), job
