# SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
# SPDX-License-Identifier: MIT
"""Unit tests for scripts/gdal_oracle.py against real in-memory GDAL/OGR datasets."""

from __future__ import annotations

import importlib.util
import sys
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

HAS_GDAL = importlib.util.find_spec("osgeo") is not None and importlib.util.find_spec("numpy") is not None


@unittest.skipUnless(HAS_GDAL, "GDAL Python bindings and NumPy are unavailable")
class RasterOracleTests(unittest.TestCase):
    def _make_mem_raster(
        self,
        *,
        width=8,
        height=6,
        bands=1,
        dtype=None,
        epsg=32611,
        gt=(500000.0, 30.0, 0.0, 4100000.0, 0.0, -30.0),
        nodata=None,
    ):
        import numpy as np
        from osgeo import gdal, osr

        gdal.UseExceptions()
        dtype = gdal.GDT_Byte if dtype is None else dtype
        ds = gdal.GetDriverByName("MEM").Create("", width, height, bands, dtype)
        ds.SetGeoTransform(gt)
        if epsg is not None:
            srs = osr.SpatialReference()
            srs.ImportFromEPSG(epsg)
            ds.SetSpatialRef(srs)
        for b in range(1, bands + 1):
            band = ds.GetRasterBand(b)
            band.WriteArray(np.full((height, width), b * 10, dtype=np.uint8))
            if nodata is not None:
                band.SetNoDataValue(nodata)
        return ds

    def test_identical_rasters_match_all_checks(self):
        import gdal_oracle

        a = self._make_mem_raster()
        b = self._make_mem_raster()
        diffs = gdal_oracle.compare_raster_datasets(
            a,
            b,
            check_crs_details=True,
            check_masks=True,
            check_mask_flags=True,
            check_color_table=True,
            check_color_interp=True,
            check_metadata=True,
            check_image_structure=True,
            check_statistics=True,
            check_overviews=True,
        )
        self.assertEqual(diffs, [])

    def test_detects_dropped_mask(self):
        import gdal_oracle
        import numpy as np
        from osgeo import gdal

        a = self._make_mem_raster()
        b = self._make_mem_raster()
        a.CreateMaskBand(gdal.GMF_PER_DATASET)
        mask = np.full((6, 8), 255, dtype=np.uint8)
        mask[0, 0] = 0
        a.GetRasterBand(1).GetMaskBand().WriteArray(mask)

        diffs = gdal_oracle.compare_raster_datasets(a, b, check_masks=True)
        self.assertTrue(any("mask differs" in d for d in diffs), diffs)

    def test_detects_dropped_color_table_and_interp(self):
        import gdal_oracle
        from osgeo import gdal

        a = self._make_mem_raster()
        b = self._make_mem_raster()
        ct = gdal.ColorTable()
        ct.SetColorEntry(0, (10, 20, 30, 255))
        ct.SetColorEntry(1, (40, 50, 60, 255))
        a.GetRasterBand(1).SetColorTable(ct)
        a.GetRasterBand(1).SetColorInterpretation(gdal.GCI_PaletteIndex)

        diffs = gdal_oracle.compare_raster_datasets(a, b, check_color_table=True, check_color_interp=True)
        self.assertTrue(any("color table differs" in d for d in diffs), diffs)
        self.assertTrue(any("color interp" in d for d in diffs), diffs)

    def test_detects_missing_metadata_and_statistics(self):
        import gdal_oracle

        a = self._make_mem_raster()
        b = self._make_mem_raster()
        a.SetMetadataItem("SENSOR", "TEST")
        a.GetRasterBand(1).SetMetadataItem("UNIT", "meters")
        a.GetRasterBand(1).ComputeStatistics(False)

        diffs = gdal_oracle.compare_raster_datasets(a, b, check_metadata=True, check_statistics=True)
        self.assertTrue(any("dataset metadata SENSOR" in d for d in diffs), diffs)
        self.assertTrue(any("band 1 metadata UNIT" in d for d in diffs), diffs)
        self.assertTrue(any("missing STATISTICS_MINIMUM" in d for d in diffs), diffs)

    def test_detects_dropped_datum_and_ellipsoid_names(self):
        import gdal_oracle
        from osgeo import osr

        named = osr.SpatialReference()
        named.ImportFromWkt(
            'PROJCS["custom",GEOGCS["GRS80",DATUM["unknown",'
            'SPHEROID["GRS 1980",6378137,298.257222101]],PRIMEM["Greenwich",0],'
            'UNIT["degree",0.0174532925199433]],PROJECTION["Lambert_Azimuthal_Equal_Area"],'
            'PARAMETER["latitude_of_center",45],PARAMETER["longitude_of_center",-100],'
            'PARAMETER["false_easting",0],PARAMETER["false_northing",0],UNIT["metre",1]]'
        )
        unnamed = osr.SpatialReference()
        unnamed.ImportFromWkt(
            'PROJCS["custom",GEOGCS["unknown",DATUM["unknown",'
            'SPHEROID["unnamed",6378137,298.257222101]],PRIMEM["Greenwich",0],'
            'UNIT["degree",0.0174532925199433]],PROJECTION["Lambert_Azimuthal_Equal_Area"],'
            'PARAMETER["latitude_of_center",45],PARAMETER["longitude_of_center",-100],'
            'PARAMETER["false_easting",0],PARAMETER["false_northing",0],UNIT["metre",1]]'
        )
        diffs = gdal_oracle.compare_srs(named, unnamed, check_datum_ellipsoid_names=True)
        self.assertTrue(any("name dropped" in d for d in diffs), diffs)

        renamed = osr.SpatialReference()
        renamed.ImportFromWkt(
            'PROJCS["custom",GEOGCS["GRS80",DATUM["unknown",'
            'SPHEROID["Custom_Ellipsoid",6378137,298.257222101]],PRIMEM["Greenwich",0],'
            'UNIT["degree",0.0174532925199433]],PROJECTION["Lambert_Azimuthal_Equal_Area"],'
            'PARAMETER["latitude_of_center",45],PARAMETER["longitude_of_center",-100],'
            'PARAMETER["false_easting",0],PARAMETER["false_northing",0],UNIT["metre",1]]'
        )
        diffs_renamed = gdal_oracle.compare_srs(named, renamed, check_datum_ellipsoid_names=True)
        self.assertTrue(any("name differs" in d for d in diffs_renamed), diffs_renamed)

    def test_ops_classifier_and_row_report_extra_diffs(self):
        import compare_ops_with_gdal
        import conformance

        row = {
            "name": "palette case",
            "size": "4x4x1",
            "same_size": True,
            "same_type": True,
            "same_crs": True,
            "gt_diff_px": 0.0,
            "valid_mismatch": 0,
            "exact": 1.0,
            "differing": 0,
            "within_tol": 1.0,
            "max_diff": 0.0,
            "extra_diffs": ["band 1 color table differs"],
        }
        status, detail = conformance.classify_raster(row)
        self.assertEqual(status, conformance.DIFFERS)
        self.assertIn("color table differs", detail)
        self.assertIn("extra=band 1 color table differs", compare_ops_with_gdal.format_row(row))

    def test_check_geotransform_false_defers_gt_to_caller(self):
        import gdal_oracle

        ds1 = self._make_mem_raster(gt=(0.0, 1.0, 0.0, 4.0, 0.0, -1.0))
        ds2 = self._make_mem_raster(gt=(0.01, 1.0, 0.0, 4.0, 0.0, -1.0))
        self.assertTrue(any("geotransform" in d for d in gdal_oracle.compare_raster_datasets(ds1, ds2)))
        self.assertEqual(
            gdal_oracle.compare_raster_datasets(ds1, ds2, check_geotransform=False, check_pixels=False),
            [],
        )


@unittest.skipUnless(HAS_GDAL, "GDAL Python bindings and NumPy are unavailable")
class VectorOracleTests(unittest.TestCase):
    def _make_layer(self, wkt_geoms, *, epsg=4326, subtype=None, fids=None, payloads=None):
        from osgeo import ogr, osr

        ds = ogr.GetDriverByName("MEM").CreateDataSource("")
        srs = osr.SpatialReference()
        srs.ImportFromEPSG(epsg)
        layer = ds.CreateLayer("test", srs, ogr.wkbUnknown)
        fd = ogr.FieldDefn("payload", ogr.OFTString)
        if subtype is not None:
            fd.SetSubType(subtype)
        layer.CreateField(fd)
        for idx, wkt in enumerate(wkt_geoms):
            feat = ogr.Feature(layer.GetLayerDefn())
            feat.SetField("payload", '{"ok":true}' if payloads is None else payloads[idx])
            feat.SetGeometry(ogr.CreateGeometryFromWkt(wkt))
            if fids is not None:
                feat.SetFID(fids[idx])
            layer.CreateFeature(feat)
        return ds, layer

    def test_detects_dropped_m_dimension(self):
        import gdal_oracle

        _ds1, l1 = self._make_layer(["LINESTRING ZM (0 0 1 10, 1 1 2 20)"])
        _ds2, l2 = self._make_layer(["LINESTRING Z (0 0 1, 1 1 2)"])
        diffs = gdal_oracle.compare_vector_layers(l1, l2)
        self.assertTrue(any("geometry/dimensions differ" in d for d in diffs), diffs)

    def test_detects_unclosed_xyz_ring(self):
        import gdal_oracle

        _ds1, l1 = self._make_layer(["POLYGON Z ((0 0 1, 1 0 1, 1 1 1, 0 0 2, 0 0 1))"])
        _ds2, l2 = self._make_layer(["POLYGON Z ((0 0 1, 1 0 1, 1 1 1, 0 0 2))"])
        diffs = gdal_oracle.compare_vector_layers(l1, l2)
        self.assertTrue(any("unclosed" in d for d in diffs), diffs)

    def test_detects_dropped_json_subtype(self):
        import gdal_oracle
        from osgeo import ogr

        _ds1, l1 = self._make_layer(["POINT (1 2)"], subtype=ogr.OFSTJSON)
        _ds2, l2 = self._make_layer(["POINT (1 2)"], subtype=ogr.OFSTNone)
        diffs = gdal_oracle.compare_vector_layers(l1, l2)
        self.assertTrue(any("subtype" in d for d in diffs), diffs)

    def test_identical_zm_polygon_and_json_subtype_pass(self):
        import gdal_oracle
        from osgeo import ogr

        wkt = "POLYGON ZM ((0 0 1 10, 1 0 1 20, 1 1 2 30, 0 0 1 10))"
        _ds1, l1 = self._make_layer([wkt], subtype=ogr.OFSTJSON, fids=[42])
        _ds2, l2 = self._make_layer([wkt], subtype=ogr.OFSTJSON, fids=[42])
        self.assertEqual(gdal_oracle.compare_vector_layers(l1, l2), [])

    def test_empty_geometry_type_and_dimensions_are_distinguished(self):
        import gdal_oracle

        _ds1, l1 = self._make_layer(["POINT EMPTY"])
        _ds2, l2 = self._make_layer(["LINESTRING EMPTY"])
        diffs = gdal_oracle.compare_vector_layers(l1, l2)
        self.assertTrue(any("geometry/dimensions differ" in d for d in diffs), diffs)

        _ds3, l3 = self._make_layer(["POINT Z EMPTY"])
        diffs_z = gdal_oracle.compare_vector_layers(l1, l3)
        self.assertTrue(any("geometry/dimensions differ" in d for d in diffs_z), diffs_z)

    def test_large_integers_compare_exactly(self):
        import gdal_oracle

        self.assertFalse(gdal_oracle._attr_equal(1_000_000_000, 1_000_000_001))
        self.assertTrue(gdal_oracle._attr_equal(1_000_000_000, 1_000_000_000))
        self.assertFalse(gdal_oracle._attr_equal(True, 1))

    def test_unordered_comparison_handles_reordered_features_and_catches_zm_diffs(self):
        import gdal_oracle

        _ds1, l1 = self._make_layer(["POINT ZM (1 2 3 4)", "POINT ZM (5 6 7 8)"])
        _ds2, l2 = self._make_layer(["POINT ZM (5 6 7 8)", "POINT ZM (1 2 3 4)"])
        self.assertEqual(gdal_oracle.compare_vector_layers(l1, l2, ordered=False, check_fids=False), [])

        _ds3, l3 = self._make_layer(["POINT ZM (5 6 7 9)", "POINT ZM (1 2 3 4)"])
        diffs = gdal_oracle.compare_vector_layers(l1, l3, ordered=False, check_fids=False)
        self.assertTrue(any("geometry/dimensions differ" in d for d in diffs), diffs)

    def test_json_numbers_and_key_order_are_compared_exactly(self):
        import gdal_oracle

        equal = gdal_oracle._attr_equal
        self.assertTrue(equal('{"a": [1, 2.50]}', '{"a":[1,2.5]}', json_text=True))
        for a, b in [
            ("[1]", "[1.0]"),
            ("[9007199254740993]", "[9007199254740992]"),
            ('{"a":1,"b":2}', '{"b":2,"a":1}'),
            ("[true]", "[1]"),
        ]:
            self.assertFalse(equal(a, b, json_text=True), (a, b))
        # Text that only looks like JSON is text.
        self.assertFalse(equal("[1, 2]", "[1,2]"))

    def test_an_unordered_sample_is_looked_for_in_the_whole_layer(self):
        import gdal_oracle

        def compare(expected, actual):
            _ds1, l1 = self._make_layer(["POINT (1 2)"] * len(expected), payloads=expected)
            _ds2, l2 = self._make_layer(["POINT (1 2)"] * len(actual), payloads=actual)
            return gdal_oracle.compare_vector_layers(l1, l2, ordered=False, check_fids=False, max_features=2)

        self.assertEqual(compare(["a", "b", "c"], ["c", "b", "a"]), [])
        self.assertIn("feature 1 has no match", compare(["a", "b", "c"], ["c", "x", "a"])[0])
        # Every ring of the other layer is checked, those past the limit too.
        ring = "POLYGON ((0 0,0 1,1 1,0 0))"
        _ds1, l1 = self._make_layer([ring, "POINT (1 2)"])
        _ds2, l2 = self._make_layer(["POINT (1 2)", ring.replace("0 0))", "0 0.00000001))")])
        diffs = gdal_oracle.compare_vector_layers(l1, l2, ordered=False, check_fids=False, max_features=1, coord_tol=1e-6)
        self.assertIn("feature 1", diffs[0])
        # So does a pair that matches at its place, whose rows another order of the layer parts.
        row = lambda v: (v,)  # noqa: E731
        near = lambda e, a: abs(e[0] - a[0]) <= 1e-9  # noqa: E731
        expected = [row(1.0000001000), row(1.0000001016)]
        for actual in ([row(1.0000001008), row(1.0000000992)], [row(1.0000000992), row(1.0000001008)]):
            self.assertIsNone(gdal_oracle._unmatched_pair(expected, actual, near))
        self.assertEqual(gdal_oracle._unmatched_pair(expected, [row(1.0000001008), row(2.0)], near), (1, 1))
        # An earlier match moves when a later row has no other, in a sample and in a whole layer.
        for limit in (2, None):
            _ds1, l1 = self._make_layer(["POINT (0.0000008 0)", "POINT (0.0000016 0)"])
            _ds2, l2 = self._make_layer(["POINT (0.0000008 0)", "POINT (0 0)"])
            diffs = gdal_oracle.compare_vector_layers(l1, l2, ordered=False, check_fids=False, max_features=limit, coord_tol=1e-6)
            self.assertEqual(diffs, [])
        # Two equal rows need two matches.
        self.assertIn("feature 1 has no match", compare(["a", "a", "c"], ["c", "b", "a"])[0])

    def test_sort_keys_keep_integers_exact(self):
        import gdal_oracle
        from osgeo import ogr

        key = gdal_oracle._sort_key_value
        self.assertLess(key(9007199254740992), key(9007199254740993))
        # Integers beyond the range of a float, in and out of JSON, next to floats.
        huge = 10**400
        self.assertLess(key(1.5), key(huge))
        self.assertLess(key("[9007199254740992]"), key("[9007199254740993]"))
        self.assertLess(key("[1.5]"), key(f"[{huge}]"))
        self.assertEqual(key(1.0000000001), key(1))

        texts = [f"[{huge}]", f"[{huge + 1}]", "[0.5]"]
        points = ["POINT (1 2)"] * 3
        _ds1, l1 = self._make_layer(points, payloads=texts, subtype=ogr.OFSTJSON)
        _ds2, l2 = self._make_layer(points, payloads=texts[::-1], subtype=ogr.OFSTJSON)
        self.assertEqual(gdal_oracle.compare_vector_layers(l1, l2, ordered=False, check_fids=False), [])

    def test_unordered_rows_with_one_rounded_key_match_in_either_order(self):
        import gdal_oracle

        expected = [1.0, 1.0000000001, 2.0]
        self.assertIsNone(gdal_oracle._unmatched_pair(expected, [1.0000000001, 1.0, 2.0], lambda e, a: e == a))
        # A tolerance would match a neighbor: a second match needs a second row.
        self.assertEqual(gdal_oracle._unmatched_pair([1, 1, 2], [1, 2, 2], lambda e, a: e == a), (1, 1))


if __name__ == "__main__":
    unittest.main()
