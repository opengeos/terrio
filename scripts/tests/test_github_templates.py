"""The pull request template leaves the changelog entry to the author, and the issue forms follow
GitHub's form schema. Run on every pull request by the `templates` job of ci.yml."""

import importlib.util
from pathlib import Path

import yaml

ROOT = Path(__file__).resolve().parents[2]
TEMPLATE = ROOT / ".github" / "pull_request_template.md"
FORMS = ROOT / ".github" / "ISSUE_TEMPLATE"


def draft_changelog():
    spec = importlib.util.spec_from_file_location(
        "draft_changelog", ROOT / "scripts" / "draft_changelog.py"
    )
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def test_unfilled_template_gives_no_changelog_entry():
    # An empty first paragraph makes the drafter fall back to the title, rather than to a line
    # of the template's own text.
    assert draft_changelog().first_paragraph(TEMPLATE.read_text()) == ""


def test_filled_template_gives_the_authors_first_paragraph():
    entry = "`terrio warp` keeps the input's nodata value."
    template = TEMPLATE.read_text()
    assert template.count("\n## Changes\n") == 1, "the template's Changes heading moved"
    body = template.replace(
        "\n## Changes\n", f"\n{entry}\n\nCloses #1.\n\n## Changes\n"
    )
    assert draft_changelog().first_paragraph(body) == entry


def test_filled_sections_without_opening_entry_give_no_changelog_entry():
    template = TEMPLATE.read_text()
    body = template.replace("## Validation\n", "## Validation\n\nRan pytest.\n")
    assert draft_changelog().first_paragraph(body) == ""
    legacy = "## Summary\n\nAdds a flag.\n\n## Validation\n\nRan pytest.\n"
    assert draft_changelog().first_paragraph(legacy) == "Adds a flag."


def forms():
    return {
        path.name: yaml.safe_load(path.read_text())
        for path in sorted(FORMS.glob("*.yml"))
        if path.name != "config.yml"
    }


def test_issue_forms_follow_the_schema():
    for name, form in forms().items():
        assert {"name", "description", "body"} <= form.keys(), name
        fields = [item for item in form["body"] if item["type"] != "markdown"]
        assert fields, name
        ids = [item["id"] for item in fields]
        assert len(ids) == len(set(ids)), name
        labels = [item["attributes"]["label"] for item in fields]
        assert len(labels) == len(set(labels)), name
        for item in fields:
            assert item["type"] in {"input", "textarea", "dropdown", "checkboxes"}, name
            options = item["attributes"].get("options", [])
            texts = [o["label"] if isinstance(o, dict) else o for o in options]
            assert len(texts) == len(set(texts)), (name, item["id"])
            if item["type"] in {"dropdown", "checkboxes"}:
                assert options, (name, item["id"])


def test_issue_forms_list_the_same_surfaces():
    surfaces = {
        name: field["attributes"]["options"]
        for name, form in forms().items()
        for field in form["body"]
        if field.get("id") == "surface"
    }
    assert len(surfaces) == 4, surfaces  # bug, GDAL difference, performance, feature request
    assert len(set(map(tuple, surfaces.values()))) == 1, surfaces
