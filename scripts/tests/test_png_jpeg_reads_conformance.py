"""PNG and JPEG read comparisons: a difference is a case result, an error row a suite error."""

import json
import sys
import unittest
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import conformance

try:
    import compare_png_jpeg_with_gdal as compare
except ModuleNotFoundError:
    compare = None


class PngJpegReadsSuiteTests(unittest.TestCase):
    def suite(self, rows, code):
        """Runs the suite on canned comparison output.

        Args:
            rows: The comparison script's JSON rows.
            code: Its exit code.

        Returns:
            The suite.
        """
        outputs = [(0, "3.12.2\n", ""), (code, json.dumps(rows), "")]
        with (
            patch.object(conformance, "missing_modules", return_value=[]),
            patch.object(conformance, "run", side_effect=outputs),
        ):
            return conformance.suite_png_jpeg_reads(SimpleNamespace(data="unused"))

    def test_a_difference_is_a_differs_case_only(self):
        rows = [
            {"group": "PNG", "name": "rgb8", "status": "identical"},
            {"group": "JPEG", "name": "baseline", "status": "differs", "detail": "whole max |diff| 1"},
        ]
        suite = self.suite(rows, 1)
        self.assertEqual([c.status for c in suite.cases], [conformance.IDENTICAL, conformance.DIFFERS])
        self.assertEqual([c.group for c in suite.cases], ["PNG", "JPEG"])
        self.assertEqual(suite.reference, "GDAL 3.12.2")
        self.assertFalse(suite.error)

    def test_an_error_row_or_an_unexplained_exit_is_a_suite_error(self):
        suite = self.suite([{"group": "PNG", "name": "rgb8", "status": "error", "detail": "OSError: x"}], 1)
        self.assertIn("rgb8: OSError: x", suite.error)
        suite = self.suite([{"group": "PNG", "name": "rgb8", "status": "identical"}], 1)
        self.assertTrue(suite.error)

    def test_missing_modules_skip_the_suite(self):
        with patch.object(conformance, "missing_modules", return_value=["osgeo"]):
            suite = conformance.suite_png_jpeg_reads(SimpleNamespace(data="unused"))
        self.assertIn("osgeo", suite.skipped)
        self.assertFalse(suite.error)


@unittest.skipIf(compare is None, "needs osgeo and terrio")
class ScanRemovalTests(unittest.TestCase):
    """The scan profiles keep valid progressions of libjpeg's simple progression script."""

    # jcparam.c jpeg_simple_progression for YCbCr: (components, Ss, Se, Ah, Al).
    SCRIPT = [
        ((1, 2, 3), 0, 0, 0, 1),
        ((1,), 1, 5, 0, 2),
        ((3,), 1, 63, 0, 1),
        ((2,), 1, 63, 0, 1),
        ((1,), 6, 63, 0, 2),
        ((1,), 1, 63, 2, 1),
        ((1, 2, 3), 0, 0, 1, 0),
        ((3,), 1, 63, 1, 0),
        ((2,), 1, 63, 1, 0),
        ((1,), 1, 63, 1, 0),
    ]

    def kept(self, profile):
        return [scan for scan in self.SCRIPT if compare.SCAN_PROFILES[profile](*scan)]

    def test_every_refinement_follows_the_first_scan_it_refines(self):
        for profile in compare.SCAN_PROFILES:
            # The successive-approximation bit each (component, coefficient) has reached.
            al = {}
            for comps, ss, se, ah, scan_al in self.kept(profile):
                for c in comps:
                    for k in range(ss, se + 1):
                        expected = al.get((c, k))
                        if ah == 0:
                            self.assertIsNone(expected, f"{profile}: first scan twice for {c},{k}")
                        else:
                            self.assertEqual(expected, ah, f"{profile}: refines {c},{k} at {ah}")
                        al[(c, k)] = scan_al

    def test_dc_only_keeps_the_dc_scans(self):
        self.assertEqual([s[1:3] for s in self.kept("dc_only")], [(0, 0), (0, 0)])
        self.assertEqual(len(self.kept("dc_unrefined")), 1)


if __name__ == "__main__":
    unittest.main()
