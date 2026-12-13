"""The pull request template leaves the changelog entry to the author, and the issue forms follow
GitHub's form schema. Run on every pull request by the `templates` job of ci.yml."""

import importlib.util
import unittest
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


def forms():
    return {
        path.name: yaml.safe_load(path.read_text())
        for path in sorted(FORMS.glob("*.yml"))
        if path.name != "config.yml"
    }


class TestGitHubTemplates(unittest.TestCase):
    def test_unfilled_template_gives_no_changelog_entry(self):
        # An empty first paragraph makes the drafter fall back to the title, rather than to a line
        # of the template's own text.
        self.assertEqual(draft_changelog().first_paragraph(TEMPLATE.read_text()), "")

    def test_filled_template_gives_the_authors_first_paragraph(self):
        entry = "`terrio warp` keeps the input's nodata value."
        template = TEMPLATE.read_text()
        self.assertEqual(template.count("\n## Changes\n"), 1, "the template's Changes heading moved")
        body = template.replace(
            "\n## Changes\n", f"\n{entry}\n\nCloses #1.\n\n## Changes\n"
        )
        self.assertEqual(draft_changelog().first_paragraph(body), entry)

    def test_filled_sections_without_opening_entry_give_no_changelog_entry(self):
        template = TEMPLATE.read_text()
        body = template.replace("## Validation\n", "## Validation\n\nRan pytest.\n")
        self.assertEqual(draft_changelog().first_paragraph(body), "")
        # CRLF line endings (from the GitHub web editor) must also split at template sections.
        self.assertEqual(draft_changelog().first_paragraph(body.replace("\n", "\r\n")), "")
        legacy_changes = "## Changes\n\n- Adds a flag.\n"
        self.assertEqual(draft_changelog().first_paragraph(legacy_changes), "")
        legacy = "## Summary\n\nAdds a flag.\n\n## Validation\n\nRan pytest.\n"
        self.assertEqual(draft_changelog().first_paragraph(legacy), "Adds a flag.")

    def test_issue_forms_follow_the_schema(self):
        for name, form in forms().items():
            self.assertLessEqual({"name", "description", "body"}, form.keys(), name)
            fields = [item for item in form["body"] if item["type"] != "markdown"]
            self.assertTrue(fields, name)
            ids = [item["id"] for item in fields]
            self.assertEqual(len(ids), len(set(ids)), name)
            labels = [item["attributes"]["label"] for item in fields]
            self.assertEqual(len(labels), len(set(labels)), name)
            for item in fields:
                self.assertIn(item["type"], {"input", "textarea", "dropdown", "checkboxes"}, name)
                options = item["attributes"].get("options", [])
                if item["type"] == "dropdown":
                    self.assertTrue(options, (name, item["id"]))
                    self.assertTrue(all(isinstance(o, str) for o in options), (name, item["id"]))
                    texts = options
                elif item["type"] == "checkboxes":
                    self.assertTrue(options, (name, item["id"]))
                    self.assertTrue(
                        all(isinstance(o, dict) and isinstance(o.get("label"), str) for o in options),
                        (name, item["id"]),
                    )
                    texts = [o["label"] for o in options]
                else:
                    texts = []
                self.assertEqual(len(texts), len(set(texts)), (name, item["id"]))

    def test_issue_forms_list_the_same_surfaces(self):
        surfaces = {
            name: field["attributes"]["options"]
            for name, form in forms().items()
            for field in form["body"]
            if field.get("id") == "surface"
        }
        self.assertEqual(len(surfaces), 4, surfaces)  # bug, GDAL difference, performance, feature request
        self.assertEqual(len(set(map(tuple, surfaces.values()))), 1, surfaces)
