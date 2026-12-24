# SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
# SPDX-License-Identifier: MIT
"""The parity checker parses the exports it claims to parse, and passes on the workspace."""

import importlib.util
import pathlib
import unittest

spec = importlib.util.spec_from_file_location("check_binding_parity", pathlib.Path(__file__).parents[1] / "check_binding_parity.py")
check_binding_parity = importlib.util.module_from_spec(spec)
spec.loader.exec_module(check_binding_parity)

ROOT = pathlib.Path(__file__).parents[2]


class PythonExportsTests(unittest.TestCase):
    def test_lists_all_names(self):
        names = check_binding_parity.python_exports(ROOT)
        for name in ["warp", "translate", "open_raster", "open_vector", "Raster", "Layer", "NetcdfWriter", "partition", "zonal_stats"]:
            self.assertIn(name, names)


class RExportsTests(unittest.TestCase):
    def test_lists_all_exports(self):
        names = check_binding_parity.r_exports(ROOT)
        for name in ["tr_warp", "tr_raster", "as_terrio", "as_sf", "tr_version", "tr_zonal_stats"]:
            self.assertIn(name, names)


class JsExportsTests(unittest.TestCase):
    def test_lists_module_level_exports_only(self):
        names = check_binding_parity.js_exports(ROOT)
        # Free functions and classes, whatever the attribute layout.
        for name in ["warp", "translate", "open", "openVector", "openUrl", "openOapif", "listUrl", "Dataset", "RemoteDataset",
                     "NetcdfGroups", "rasterFromArray", "fromGeoJSON", "initThreadPool", "takeWarnings"]:
            self.assertIn(name, names)
        # Methods and getters of impl blocks are not exports.
        for name in ["width", "crs", "readBand", "toBytes", "transform"]:
            self.assertNotIn(name, names)


class CellNamesTests(unittest.TestCase):
    def test_takes_names_and_skips_notes(self):
        self.assertEqual(check_binding_parity.cell_names("`open_raster`, `open`"), {"open_raster", "open"})
        self.assertEqual(check_binding_parity.cell_names("`Dataset.transform`, `Dataset.crs`"), set())
        self.assertEqual(check_binding_parity.cell_names("none"), set())
        self.assertEqual(check_binding_parity.cell_names("none (a workaround, with a comma)"), set())
        self.assertEqual(check_binding_parity.cell_names("[a workaround]"), set())
        self.assertEqual(check_binding_parity.cell_names("`openVector`, `fromGeoJSON`, `Dataset`"), {"openVector", "fromGeoJSON", "Dataset"})


class CrosswalkNamesTests(unittest.TestCase):
    def test_reads_the_crosswalk_tables(self):
        markdown = (ROOT / "docs" / "parity.md").read_text()
        python = check_binding_parity.crosswalk_names(markdown, 2)
        js = check_binding_parity.crosswalk_names(markdown, 3)
        r = check_binding_parity.crosswalk_names(markdown, 4)
        for name in ["warp", "open_raster", "Raster", "Layer", "NetcdfWriter"]:
            self.assertIn(name, python)
        for name in ["warp", "openVector", "Dataset", "NetcdfGroups", "initThreadPool"]:
            self.assertIn(name, js)
        for name in ["tr_warp", "tr_raster", "as_terrio", "tr_version"]:
            self.assertIn(name, r)
        # The naming table and the header rows are not part of the crosswalk.
        for name in ["Operation", "Core", "Python", "JS", "R", "dst_srs", "t_srs"]:
            self.assertNotIn(name, python | js | r)


class WorkspaceTests(unittest.TestCase):
    def test_the_crosswalk_matches_the_exports(self):
        self.assertEqual(check_binding_parity.check(ROOT, list_names=False), 0)


if __name__ == "__main__":
    unittest.main()
