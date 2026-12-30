"""Tests for the ratcheted conformance baseline and PR suite selector."""

import json
import sys
import tempfile
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import conformance
import select_conformance_suites as selector


class ConformanceReportTests(unittest.TestCase):
    def test_summary_preserves_underscores_in_heading_links(self):
        suite = conformance.Suite("iau", "IAU_2015 planetary CRSs", "GDAL/PROJ", "")
        report = conformance.markdown([suite], None, [])
        self.assertIn("[IAU_2015 planetary CRSs](#iau_2015-planetary-crss)", report)


class ConformanceBaselineTests(unittest.TestCase):
    def sample_baseline(self):
        return {
            "schema_version": 1,
            "description": "test baseline",
            "allowed_skips": {"hecras": "separate job"},
            "allowed_diffs": {"ops": {"warp::known case": "documented #703"}},
        }

    def test_repo_baseline_file_is_valid_and_references_known_suites(self):
        baseline_path = Path(__file__).resolve().parents[1] / "conformance-baseline.json"
        baseline = conformance.load_baseline(baseline_path)
        self.assertEqual(baseline["schema_version"], 1)
        for suite_key in baseline["allowed_skips"]:
            self.assertIn(suite_key, conformance.SUITES)
        for suite_key in baseline["allowed_diffs"]:
            self.assertIn(suite_key, conformance.SUITES)

    def test_clean_run_with_allowed_diff_and_skip_passes(self):
        suites = [
            conformance.Suite("hecras", "HEC-RAS", "h5py", "", skipped="no corpus"),
            conformance.Suite(
                "ops",
                "Ops",
                "GDAL",
                "",
                cases=[
                    conformance.Case("warp", "ok case", conformance.IDENTICAL),
                    conformance.Case("warp", "known case", conformance.DIFFERS, "known"),
                ],
            ),
        ]
        result = conformance.evaluate_baseline(suites, self.sample_baseline())
        self.assertEqual(result["errors"], [])
        self.assertEqual(result["unexpected_skips"], [])
        self.assertEqual(result["unexpected_diffs"], [])
        self.assertEqual(result["resolved_skips"], [])
        self.assertEqual(result["resolved_diffs"], [])

    def test_new_diff_and_unexpected_skip_and_error_fail(self):
        suites = [
            conformance.Suite("deflate", "Deflate", "GDAL", "", error="No module named affine"),
            conformance.Suite("blend", "Blend", "GDAL", "", skipped="needs GDAL 3.13"),
            conformance.Suite(
                "ops",
                "Ops",
                "GDAL",
                "",
                cases=[
                    conformance.Case("warp", "known case", conformance.DIFFERS, "known"),
                    conformance.Case("warp", "new regression", conformance.DIFFERS, "42 pixels differ"),
                ],
            ),
        ]
        result = conformance.evaluate_baseline(suites, self.sample_baseline())
        self.assertEqual(len(result["errors"]), 1)
        self.assertEqual(result["unexpected_skips"], [("blend", "needs GDAL 3.13")])
        self.assertEqual(
            result["unexpected_diffs"],
            [("ops", "warp", "new regression", "42 pixels differ")],
        )
        md = conformance.baseline_markdown(result)
        self.assertIn("Baseline check failed", md)
        self.assertIn("new regression", md)
        self.assertIn("`blend`", md)

    def test_resolved_entries_are_reported_as_improvements(self):
        suites = [
            conformance.Suite(
                "ops",
                "Ops",
                "GDAL",
                "",
                cases=[conformance.Case("warp", "known case", conformance.IDENTICAL)],
            ),
            conformance.Suite(
                "hecras",
                "HEC-RAS",
                "h5py",
                "",
                cases=[conformance.Case("hecras", "mesh", conformance.IDENTICAL)],
            ),
        ]
        result = conformance.evaluate_baseline(suites, self.sample_baseline())
        self.assertEqual(result["unexpected_diffs"], [])
        self.assertEqual(result["resolved_skips"], ["hecras"])
        self.assertEqual(result["resolved_diffs"], [("ops", "warp::known case")])
        md = conformance.baseline_markdown(result)
        self.assertIn("Baseline check passed", md)
        self.assertIn("Difference resolved: `ops` / `warp::known case`", md)

    def test_same_case_name_in_different_group_is_not_masked(self):
        suites = [
            conformance.Suite(
                "ops",
                "Ops",
                "GDAL",
                "",
                cases=[
                    conformance.Case("warp", "known case", conformance.DIFFERS, "known"),
                    conformance.Case("translate", "known case", conformance.DIFFERS, "new group diff"),
                ],
            )
        ]
        result = conformance.evaluate_baseline(suites, self.sample_baseline())
        self.assertEqual(result["errors"], [])
        self.assertEqual(
            result["unexpected_diffs"],
            [("ops", "translate", "known case", "new group diff")],
        )

    def test_duplicate_group_and_name_diff_fails_as_error(self):
        suites = [
            conformance.Suite(
                "ops",
                "Ops",
                "GDAL",
                "",
                cases=[
                    conformance.Case("warp", "known case", conformance.DIFFERS, "first"),
                    conformance.Case("warp", "known case", conformance.DIFFERS, "duplicate"),
                ],
            )
        ]
        result = conformance.evaluate_baseline(suites, self.sample_baseline())
        self.assertEqual(len(result["errors"]), 1)
        self.assertIn("duplicate differing case key(s): warp::known case", result["errors"][0][1])
        md = conformance.baseline_markdown(result)
        self.assertIn("Suite errors:", md)

    def test_subset_run_ignores_unexecuted_baseline_suites(self):
        suites = [
            conformance.Suite(
                "windows",
                "Windows",
                "GDAL",
                "",
                cases=[conformance.Case("GTiff", "win1", conformance.IDENTICAL)],
            )
        ]
        result = conformance.evaluate_baseline(suites, self.sample_baseline())
        self.assertEqual(result["errors"], [])
        self.assertEqual(result["unexpected_skips"], [])
        self.assertEqual(result["unexpected_diffs"], [])
        self.assertEqual(result["resolved_skips"], [])
        self.assertEqual(result["resolved_diffs"], [])

    def test_write_baseline_preserves_unexecuted_suites_and_reasons(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "baseline.json"
            suites = [
                conformance.Suite(
                    "ops",
                    "Ops",
                    "GDAL",
                    "",
                    cases=[
                        conformance.Case("warp", "known case", conformance.DIFFERS, "new detail"),
                        conformance.Case("warp", "added case", conformance.DIFFERS, "added detail"),
                    ],
                )
            ]
            conformance.write_baseline(suites, path, existing=self.sample_baseline())
            loaded = conformance.load_baseline(path)
            self.assertEqual(loaded["allowed_skips"], {"hecras": "separate job"})
            self.assertEqual(loaded["allowed_diffs"]["ops"]["warp::known case"], "documented #703")
            self.assertEqual(loaded["allowed_diffs"]["ops"]["warp::added case"], "added detail")

    def test_write_baseline_preserves_diffs_when_suite_is_skipped(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "baseline.json"
            suites = [conformance.Suite("ops", "Ops", "GDAL", "", skipped="missing osgeo")]
            conformance.write_baseline(suites, path, existing=self.sample_baseline())
            loaded = conformance.load_baseline(path)
            self.assertEqual(loaded["allowed_skips"]["ops"], "missing osgeo")
            self.assertEqual(loaded["allowed_diffs"]["ops"]["warp::known case"], "documented #703")

    def test_invalid_baseline_rejected(self):
        with tempfile.TemporaryDirectory() as tmp:
            bad = Path(tmp) / "bad.json"
            bad.write_text(json.dumps({"schema_version": 99}))
            with self.assertRaises(ValueError):
                conformance.load_baseline(bad)


class PrSuiteSelectorTests(unittest.TestCase):
    def test_all_configured_suites_exist(self):
        for _, suites in selector.RULES:
            for suite in suites:
                self.assertIn(suite, conformance.SUITES)

    def test_docs_only_selects_nothing(self):
        self.assertEqual(selector.select_suites(["docs/testing.md", "README.md"]), [])

    def test_dot_prefixed_paths_preserve_leading_dot(self):
        self.assertEqual(selector.select_suites([".github/workflows/ci-extended.yml"]), [])
        self.assertEqual(
            selector.select_suites(["./crates/terrio-crs/src/geokeys.rs"]),
            selector.select_suites(["crates/terrio-crs/src/geokeys.rs"]),
        )

    def test_crs_changes_select_crs_suites(self):
        suites = selector.select_suites(["crates/terrio-crs/src/geokeys.rs"])
        self.assertIn("crs-list", suites)
        self.assertIn("projjson-export", suites)
        self.assertIn("transform-bounds", suites)

    def test_warp_and_driver_changes_deduplicate_suites(self):
        suites = selector.select_suites(
            [
                "crates/terrio/src/ops/warp.rs",
                "crates/terrio/src/drivers/gtiff_write.rs",
                "python/python/terrio/rio/warp.py",
            ]
        )
        self.assertEqual(len(suites), len(set(suites)))
        self.assertIn("ops", suites)
        self.assertIn("raster-roundtrip", suites)
        self.assertIn("raster-masks", suites)
        self.assertIn("tiff-block-tags", suites)

    def test_comparison_script_changes_select_their_suites(self):
        self.assertIn("compound-crs", selector.select_suites(["scripts/compare_compound_crs_with_gdal.py"]))
        self.assertIn("analysis-output", selector.select_suites(["scripts/compare_raster_analysis_with_gdal.py"]))
        self.assertIn("ops", selector.select_suites(["scripts/compare_ops_with_gdal.py"]))
        self.assertIn("arrow", selector.select_suites(["crates/terrio/src/arrow.rs"]))
        self.assertIn("arrow", selector.select_suites(["scripts/compare_arrow_with_gdal.py"]))
        self.assertEqual(
            selector.select_suites(["scripts/compare_with_gdal.py"]),
            ["summaries", "subdatasets", "vector-roundtrip"],
        )


class PamXmlParsingTests(unittest.TestCase):
    def test_declared_handles_embedded_xml_declaration_in_jp2_aux_xml(self):
        import compare_pam_metadata_with_gdal as pam

        xml_body = (
            "<PAMDataset>\n"
            '  <Metadata domain="xml:gml.root-instance" format="xml">\n'
            '    <?xml version="1.0" encoding="UTF-8"?>\n'
            '    <gml:FeatureCollection xmlns:gml="http://www.opengis.net/gml"/>\n'
            "  </Metadata>\n"
            '  <Metadata><MDI key="AREA_OR_POINT">Area</MDI></Metadata>\n'
            '  <PAMRasterBand band="1">\n'
            '    <Metadata><MDI key="STATISTICS_MINIMUM">0</MDI></Metadata>\n'
            "  </PAMRasterBand>\n"
            "</PAMDataset>\n"
        )
        summary = {
            "metadata": {"AREA_OR_POINT": "Area", "OTHER": "ignored"},
            "bands": [
                {
                    "description": None,
                    "offset": None,
                    "scale": None,
                    "unit": None,
                    "metadata": {"STATISTICS_MINIMUM": "0", "EXTRA": "ignored"},
                }
            ],
        }
        with tempfile.TemporaryDirectory() as tmp:
            aux = Path(tmp) / "s2_l1c_B01.jp2.aux.xml"
            aux.write_text(xml_body, encoding="utf-8")
            got = pam.declared(summary, aux)
        self.assertEqual(got["metadata"], {"AREA_OR_POINT": "Area"})
        self.assertEqual(got["bands"], [{"metadata": {"STATISTICS_MINIMUM": "0"}}])


if __name__ == "__main__":
    unittest.main()
