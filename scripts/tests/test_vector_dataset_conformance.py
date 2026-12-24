"""Known integer subtype value differences must not hide other regressions."""

import copy
import sys
import subprocess
import tempfile
import unittest
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import patch

from osgeo import gdal

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import conformance
import compare_vector_dataset_with_gdal as comparison
from compare_vector_dataset_with_gdal import DIFFERS, IDENTICAL, compare_dumps


class IntegerSubtypeWaiverTests(unittest.TestCase):
    def setUp(self):
        self.reference = {
            "layer": {
                "fields": [("i", "Integer"), ("name", "String")],
                "crs": "4326",
                "features": [("POINT (0 0)", [100000, "kept"])],
            }
        }
        self.actual = copy.deepcopy(self.reference)
        self.actual["layer"]["features"][0][1][0] = 32767

    def compare(self):
        return compare_dumps(
            "subtype", self.actual, self.reference, ignore_field_values=("i",)
        )["status"]

    def test_only_expected_value_can_be_waived(self):
        self.assertEqual(self.compare(), IDENTICAL)

    def test_other_field_value_still_fails(self):
        self.actual["layer"]["features"][0][1][1] = "wrong"
        self.assertEqual(self.compare(), DIFFERS)

    def test_geometry_still_fails(self):
        self.actual["layer"]["features"][0] = ("POINT (1 0)", [32767, "kept"])
        self.assertEqual(self.compare(), DIFFERS)

    def test_crs_still_fails(self):
        self.actual["layer"]["crs"] = "3857"
        self.assertEqual(self.compare(), DIFFERS)

    def test_missing_feature_still_fails(self):
        self.actual["layer"]["features"].clear()
        self.assertEqual(self.compare(), DIFFERS)


class DatasetSuitePrerequisiteTests(unittest.TestCase):
    def test_old_gdal_reports_a_skip(self):
        with patch.object(gdal, "VersionInfo", return_value="3120200"):
            result = conformance.suite_vector_dataset(
                SimpleNamespace(data="unused", terrio="unused")
            )
        self.assertIn("GDAL >= 3.13", result.skipped)

    def test_missing_required_fixture_reports_a_skip(self):
        fixtures = (
            "countries.gpkg", "UScounties.gpkg", "multi.gpkg", "TN_Counties.geojson",
            "las_vegas_roads.geojson", "hike_gps_trace.csv",
            "ne_places/ne_10m_populated_places_simple.shp",
        )
        for missing in fixtures:
            with (
                self.subTest(missing=missing),
                tempfile.TemporaryDirectory() as directory,
                patch.object(gdal, "VersionInfo", return_value="3130300"),
                patch.object(conformance.shutil, "which", return_value="/test/tool"),
            ):
                for name in fixtures:
                    if name != missing:
                        fixture = Path(directory, name)
                        fixture.parent.mkdir(parents=True, exist_ok=True)
                        fixture.touch()
                result = conformance.suite_vector_dataset(
                    SimpleNamespace(data=directory, terrio="unused")
                )
            self.assertIn("vector test data", result.skipped)


class ChildTimeoutTests(unittest.TestCase):
    def test_command_timeout_is_a_failure(self):
        with patch.object(comparison.subprocess, "run", side_effect=subprocess.TimeoutExpired("terrio", 1)):
            with self.assertRaisesRegex(RuntimeError, "terrio.*timed out after 1s"):
                comparison.run(["terrio", "create"], timeout=1)

    def test_help_timeout_reports_command_unavailable(self):
        with (
            patch.object(comparison.shutil, "which", return_value="/test/gdal"),
            patch.object(comparison.subprocess, "run", side_effect=subprocess.TimeoutExpired("gdal", 60)),
        ):
            self.assertFalse(comparison.has_gdal_command("vector", "update"))


class ParquetFixedListFallbackTests(unittest.TestCase):
    def test_reads_all_columns_when_reference_is_readable(self):
        expected = {
            "ints": ("IntegerList", "None", [[1, 2], None]),
            "fixed_doubles": ("RealList", "None", [[1.0, 2.0], None]),
        }
        with patch.object(comparison, "read_fields", side_effect=[expected, expected]) as mock_read:
            mine, ref, skipped = comparison.read_parquet_list_fields("out.parquet", "ref.parquet")
        self.assertEqual(mine, expected)
        self.assertEqual(ref, expected)
        self.assertEqual(skipped, [])
        self.assertEqual(mock_read.call_args_list[0].args, ("ref.parquet",))
        self.assertEqual(mock_read.call_args_list[1].args, ("out.parquet",))

    def test_skips_only_unreadable_fixed_size_list_values_on_older_libarrow(self):
        ref_types = {
            "ints": ("IntegerList", "None"),
            "fixed_doubles": ("RealList", "None"),
            "fixed_strings": ("StringList", "None"),
        }
        out_types = dict(ref_types)
        arrow_err = RuntimeError(
            "ReadNext() failed: Expected all lists to be of size=2 but index 2 had size=0"
        )

        def fake_read(path, open_options=(), ignored_fields=()):
            ignored = set(ignored_fields)
            active = [f for f in ref_types if f not in ignored]
            if any(f.startswith("fixed_") for f in active):
                raise arrow_err
            return {"ints": ("IntegerList", "None", [[1, 2], None])}

        with (
            patch.object(comparison, "read_fields", side_effect=fake_read),
            patch.object(
                comparison,
                "read_field_types",
                side_effect=lambda p: ref_types if p == "ref.parquet" else out_types,
            ),
        ):
            mine, ref, skipped = comparison.read_parquet_list_fields("out.parquet", "ref.parquet")

        self.assertEqual(skipped, ["fixed_doubles", "fixed_strings"])
        self.assertEqual(ref["ints"], ("IntegerList", "None", [[1, 2], None]))
        self.assertEqual(mine["ints"], ("IntegerList", "None", [[1, 2], None]))
        self.assertEqual(ref["fixed_doubles"], ("RealList", "None", None))
        self.assertEqual(mine["fixed_doubles"], ("RealList", "None", None))
        result = comparison.compare_features(
            "convert-lists-lists.parquet",
            {k: repr(v) for k, v in mine.items()},
            {k: repr(v) for k, v in ref.items()},
            skipped_values=skipped,
        )
        self.assertEqual(result["status"], IDENTICAL)
        self.assertEqual(
            result["detail"],
            "1 fields: types, subtypes and values; 2 fields: types and subtypes only",
        )

    def test_missing_or_retyped_skipped_column_in_output_still_differs(self):
        ref_types = {"ints": ("IntegerList", "None"), "fixed_doubles": ("RealList", "None")}
        arrow_err = RuntimeError("Expected all lists to be of size=2 but index 2 had size=0")
        variants = {
            "missing": {"ints": ("IntegerList", "None")},
            "wrong_type": {"ints": ("IntegerList", "None"), "fixed_doubles": ("String", "None")},
            "wrong_subtype": {"ints": ("IntegerList", "None"), "fixed_doubles": ("RealList", "Float32")},
        }

        for label, out_types in variants.items():
            with self.subTest(variant=label):
                def fake_read(path, open_options=(), ignored_fields=(), out_types=out_types):
                    types = ref_types if path == "ref.parquet" else out_types
                    ignored = set(ignored_fields)
                    self.assertTrue(ignored.issubset(types))
                    if "fixed_doubles" in types and "fixed_doubles" not in ignored:
                        raise arrow_err
                    return {"ints": ("IntegerList", "None", [[1, 2]])}

                with (
                    patch.object(comparison, "read_fields", side_effect=fake_read),
                    patch.object(
                        comparison,
                        "read_field_types",
                        side_effect=lambda p, out_types=out_types: ref_types if p == "ref.parquet" else out_types,
                    ),
                ):
                    mine, ref, skipped = comparison.read_parquet_list_fields("out.parquet", "ref.parquet")

                self.assertEqual(skipped, ["fixed_doubles"])
                self.assertEqual(
                    comparison.compare_features(
                        "convert-lists-lists.parquet",
                        {k: repr(v) for k, v in mine.items()},
                        {k: repr(v) for k, v in ref.items()},
                        skipped_values=skipped,
                    )["status"],
                    DIFFERS,
                )

    def test_output_error_propagates_when_reference_is_readable(self):
        with patch.object(
            comparison,
            "read_fields",
            side_effect=[
                {"fixed_doubles": ("RealList", "None", [[1.0, 2.0], None])},
                RuntimeError("Expected all lists to be of size=2 but index 2 had size=0"),
            ],
        ):
            with self.assertRaisesRegex(RuntimeError, "Expected all lists to be of size=2"):
                comparison.read_parquet_list_fields("out.parquet", "ref.parquet")

    def test_unrelated_reference_error_propagates(self):
        with patch.object(comparison, "read_fields", side_effect=RuntimeError("corrupt parquet footer")):
            with self.assertRaisesRegex(RuntimeError, "corrupt parquet footer"):
                comparison.read_parquet_list_fields("out.parquet", "ref.parquet")


if __name__ == "__main__":
    unittest.main()
