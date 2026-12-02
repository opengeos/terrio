"""A GeoPackage tile comparison that differs is a case result, not a suite error."""

import json
import sys
import tempfile
import unittest
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import conformance


class GpkgTilesSuiteTests(unittest.TestCase):
    def suite(self, rows, code):
        with tempfile.TemporaryDirectory() as data:
            (Path(data) / "landsat7.tif").touch()
            with (
                patch.object(conformance, "missing_modules", return_value=[]),
                patch.object(conformance, "run", return_value=(code, json.dumps(rows), "")),
            ):
                return conformance.suite_gpkg_tiles(SimpleNamespace(data=data))

    def test_a_difference_is_a_differs_case_only(self):
        suite = self.suite([{"name": "png", "status": "identical"}, {"name": "jpeg", "status": "differs", "detail": "whole"}], 1)
        self.assertEqual([c.status for c in suite.cases], [conformance.IDENTICAL, conformance.DIFFERS])
        self.assertFalse(suite.error)

    def test_an_error_row_or_an_unexplained_exit_is_a_suite_error(self):
        suite = self.suite([{"name": "png", "status": "error", "detail": "OSError: x"}], 1)
        self.assertIn("png: OSError: x", suite.error)
        suite = self.suite([{"name": "png", "status": "identical"}], 1)
        self.assertTrue(suite.error)


if __name__ == "__main__":
    unittest.main()
