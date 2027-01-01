# SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
# SPDX-License-Identifier: MIT
"""Differential vector geometry and schema fuzz tests against live OGR.

Part of #1739 (Workstream 3): generates 2D/Z/M/ZM geometries (including duplicate
closing vertices, vertical closing edges, degenerate rings, holes, and mixed geometry
types) and edge-case attribute schemas (including ``fid`` collisions, non-ASCII text,
nulls, and rich field types), then verifies round-trips against live ``osgeo.ogr`` via
``scripts/gdal_oracle.py`` across GeoPackage, FlatGeobuf, Shapefile, GeoParquet, and
GeoJSON.

Uses Hypothesis when installed (installed in CI), with a deterministic seeded fallback
for minimal local environments.
"""

from __future__ import annotations

import functools
import importlib.util
import random
import sys
from pathlib import Path

import pytest

import terrio

SCRIPTS_DIR = Path(__file__).resolve().parents[2] / "scripts"
if str(SCRIPTS_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPTS_DIR))

ogr = pytest.importorskip("osgeo.ogr")
osr = pytest.importorskip("osgeo.osr")
gdal = pytest.importorskip("osgeo.gdal")

import gdal_oracle  # noqa: E402

gdal.UseExceptions()
ogr.UseExceptions()
osr.UseExceptions()

HAS_HYPOTHESIS = importlib.util.find_spec("hypothesis") is not None


def _write_ogr_gpkg(
    path: Path,
    geom_type: int,
    wkt_list: list[str | None],
    attrs_list: list[dict],
    *,
    fids: list[int] | None = None,
    extra_fields: list[tuple[str, int, int]] | None = None,
) -> Path:
    ds = ogr.GetDriverByName("GPKG").CreateDataSource(str(path))
    srs = osr.SpatialReference()
    srs.ImportFromEPSG(4326)
    layer = ds.CreateLayer("fuzz", srs, geom_type)
    layer.CreateField(ogr.FieldDefn("row_key", ogr.OFTInteger))
    layer.CreateField(ogr.FieldDefn("label", ogr.OFTString))
    layer.CreateField(ogr.FieldDefn("count", ogr.OFTInteger64))
    layer.CreateField(ogr.FieldDefn("score", ogr.OFTReal))
    for fname, ftype, fsub in extra_fields or []:
        fd = ogr.FieldDefn(fname, ftype)
        if fsub:
            fd.SetSubType(fsub)
        layer.CreateField(fd)
    for idx, (wkt, attrs) in enumerate(zip(wkt_list, attrs_list, strict=True)):
        feat = ogr.Feature(layer.GetLayerDefn())
        if fids is not None:
            feat.SetFID(fids[idx])
        feat.SetField("row_key", idx)
        for key, val in attrs.items():
            if val is not None:
                feat.SetField(key, val)
        if wkt is not None:
            feat.SetGeometry(ogr.CreateGeometryFromWkt(wkt))
        layer.CreateFeature(feat)
    ds = None
    return path


@functools.lru_cache(maxsize=1)
def _has_working_parquet_driver() -> bool:
    drv = ogr.GetDriverByName("Parquet")
    if drv is None:
        return False
    probe = "/vsimem/_terrio_parquet_probe.parquet"
    try:
        ds = drv.CreateDataSource(probe)
        if ds is None:
            return False
        ds.CreateLayer("probe", None, ogr.wkbPoint)
        ds = None
        rd = ogr.Open(probe)
        ok = rd is not None
        rd = None
        return ok
    except RuntimeError:
        return False
    finally:
        try:
            gdal.Unlink(probe)
        except RuntimeError:
            pass


def _open_ogr_or_skip(path: Path):
    if path.suffix == ".parquet" and not _has_working_parquet_driver():
        pytest.skip("GDAL Parquet driver unavailable in this environment")
    ds = ogr.Open(str(path))
    assert ds is not None, f"GDAL failed to open {path}"
    return ds


def _adversarial_polygon_z_cases(seed: int) -> list[str]:
    rng = random.Random(seed)
    cases = [
        # Vertical closing edge: penultimate vertex shares XY with first, differs in Z (#1542).
        "POLYGON Z ((0 0 10, 2 0 10, 2 2 15, 0 0 25, 0 0 10))",
        # Repeated closing vertex: exact duplicate of first vertex before closure (#1562).
        "POLYGON Z ((1 1 5, 4 1 5, 4 4 8, 1 4 8, 1 1 5, 1 1 5))",
        # Polygon Z with interior hole having a vertical closing edge.
        "POLYGON Z ((0 0 0, 10 0 0, 10 10 0, 0 10 0, 0 0 0), (2 2 1, 5 2 1, 5 5 2, 2 2 9, 2 2 1))",
        # Degenerate zero-area collinear ring (4 vertices, closed).
        "POLYGON Z ((0 0 1, 1 1 2, 2 2 3, 0 0 1))",
    ]
    for _ in range(5):
        x0, y0 = round(rng.uniform(-50, 50), 3), round(rng.uniform(-30, 30), 3)
        dx, dy = round(rng.uniform(0.5, 5.0), 3), round(rng.uniform(0.5, 5.0), 3)
        z0, z1 = round(rng.uniform(0, 100), 2), round(rng.uniform(101, 200), 2)
        ring = (
            f"{x0} {y0} {z0}, {x0 + dx} {y0} {z0}, "
            f"{x0 + dx} {y0 + dy} {z1}, {x0} {y0 + dy} {z1}, {x0} {y0} {z0}"
        )
        cases.append(f"POLYGON Z (({ring}))")
    return cases


@pytest.mark.parametrize("ext", [".gpkg", ".fgb", ".parquet"])
def test_adversarial_polygon_z_rings_roundtrip_against_ogr(tmp_path: Path, ext: str):
    """Vertical closing edges, duplicate closing vertices, degenerate rings, and Z holes survive."""
    wkts = _adversarial_polygon_z_cases(1739)
    labels = ["ascii", "café", "森林", "лес", None, "", 'quote"test', "comma,test", "line"]
    attrs = [
        {
            "label": labels[i % len(labels)],
            "count": None if i == 3 else (i * 10**9),
            "score": None if i == 4 else (i + 0.25),
        }
        for i in range(len(wkts))
    ]
    src = _write_ogr_gpkg(tmp_path / "src_polyz.gpkg", ogr.wkbPolygon25D, wkts, attrs)
    out = tmp_path / f"out_polyz{ext}"

    layer = terrio.open_vector(str(src)).layers[0]
    layer.write(str(out))

    ref_ds, got_ds = ogr.Open(str(src)), _open_ogr_or_skip(out)
    diffs = gdal_oracle.compare_vector_layers(
        ref_ds.GetLayer(0),
        got_ds.GetLayer(0),
        check_fids=False,
        check_field_types=(ext != ".parquet"),
        check_field_subtypes=True,
        check_crs=True,
        check_ring_closure=True,
        check_exact_vertices=True,
        ordered=(ext != ".fgb"),
        coord_tol=0.0,
    )
    assert not diffs, f"Polygon Z roundtrip diffs for {ext}: {diffs}"


@pytest.mark.parametrize("ext", [".gpkg", ".fgb", ".parquet", ".shp"])
def test_measured_m_only_geometries_survive_roundtrip(tmp_path: Path, ext: str):
    """Pure 2D+M (no Z) geometries survive GPKG, FGB, GeoParquet and Shapefile roundtrips."""
    wkts = [
        "LINESTRING M (0 0 10.5, 1 2 20.25, 2 4 30.75)",
        "LINESTRING M (-10.5 45.25 0.5, -10.0 45.5 1.5)",
    ]
    attrs = [
        {"label": "m_1", "count": 1, "score": 1.5},
        {"label": "m_2", "count": 2, "score": 2.5},
    ]
    src = _write_ogr_gpkg(tmp_path / "src_m.gpkg", ogr.wkbLineStringM, wkts, attrs)
    out = tmp_path / f"out_m{ext}"

    layer = terrio.open_vector(str(src)).layers[0]
    layer.write(str(out))

    ref_ds, got_ds = ogr.Open(str(src)), _open_ogr_or_skip(out)
    diffs = gdal_oracle.compare_vector_layers(
        ref_ds.GetLayer(0),
        got_ds.GetLayer(0),
        check_fids=False,
        check_field_types=False,
        check_field_subtypes=False,
        check_crs=True,
        check_ring_closure=True,
        check_exact_vertices=True,
        ordered=(ext != ".fgb"),
        null_empty_str_equal=(ext == ".shp"),
        coord_tol=0.0,
    )
    assert not diffs, f"LineString M roundtrip diffs for {ext}: {diffs}"


@pytest.mark.parametrize("ext", [".gpkg", ".fgb", ".parquet", ".shp", ".geojson"])
def test_measured_zm_geometries_survive_roundtrip_and_wkb(tmp_path: Path, ext: str):
    """M and ZM coordinates survive Layer.write, Layer.to_wkb, and OGR readback (#1620)."""
    wkts = [
        "LINESTRING ZM (0 0 1 10, 1 2 3 20, 2 4 5 30)",
        "LINESTRING ZM (-10.5 45.25 100.5 0.5, -10.0 45.5 105.0 1.5)",
    ]
    attrs = [
        {"label": "track_1", "count": 1, "score": 1.5},
        {"label": "track_2", "count": 2, "score": 2.5},
    ]
    src = _write_ogr_gpkg(tmp_path / "src_zm.gpkg", ogr.wkbLineStringZM, wkts, attrs)
    out = tmp_path / f"out_zm{ext}"

    layer = terrio.open_vector(str(src)).layers[0]
    wkbs = layer.to_wkb()
    assert len(wkbs) == len(wkts)
    for wkb_bytes, expected_wkt in zip(wkbs, wkts, strict=True):
        g_wkb = ogr.CreateGeometryFromWkb(bytes(wkb_bytes))
        g_exp = ogr.CreateGeometryFromWkt(expected_wkt)
        assert gdal_oracle._coords_equal(
            gdal_oracle._geometry_coords(g_wkb), gdal_oracle._geometry_coords(g_exp), 1e-9
        )

    layer.write(str(out))
    ref_ds, got_ds = ogr.Open(str(src)), _open_ogr_or_skip(out)
    if ext == ".geojson":
        # RFC 7946 GeoJSON carries XYZ and drops M; verify XYZ vertices match exactly.
        got_lyr = got_ds.GetLayer(0)
        got_lyr.ResetReading()
        for feat, expected_wkt in zip(got_lyr, wkts, strict=True):
            gg = feat.GetGeometryRef()
            rg = ogr.CreateGeometryFromWkt(expected_wkt)
            rg.SetMeasured(False)
            assert gdal_oracle._coords_equal(
                gdal_oracle._geometry_coords(gg), gdal_oracle._geometry_coords(rg), 1e-6
            )
    else:
        diffs = gdal_oracle.compare_vector_layers(
            ref_ds.GetLayer(0),
            got_ds.GetLayer(0),
            check_fids=False,
            check_field_types=False,
            check_field_subtypes=False,
            check_crs=True,
            check_ring_closure=True,
            check_exact_vertices=True,
            ordered=(ext != ".fgb"),
            null_empty_str_equal=(ext == ".shp"),
            coord_tol=0.0,
        )
        assert not diffs, f"LineString ZM roundtrip diffs for {ext}: {diffs}"


@pytest.mark.parametrize("ext", [".gpkg", ".fgb", ".parquet", ".geojson"])
def test_mixed_geometry_types_and_null_geometries_roundtrip(tmp_path: Path, ext: str):
    """Mixed Point/LineString/Polygon/Multi* and NULL geometries survive across 4 vector formats."""
    wkts: list[str | None] = [
        "POINT (1.5 2.5)",
        "LINESTRING (0 0, 1 1, 2 0)",
        "POLYGON ((0 0, 4 0, 4 4, 0 4, 0 0), (1 1, 2 1, 2 2, 1 2, 1 1))",
        "MULTIPOINT ((3 4), (5 6))",
        "MULTILINESTRING ((0 0, 1 0), (2 2, 3 3))",
        "MULTIPOLYGON (((0 0, 1 0, 1 1, 0 1, 0 0)), ((2 2, 3 2, 3 3, 2 3, 2 2)))",
        None,
    ]
    attrs = [{"label": f"mix_{i}", "count": i * 10, "score": i + 0.5} for i in range(len(wkts))]
    src = _write_ogr_gpkg(tmp_path / "src_mixed.gpkg", ogr.wkbUnknown, wkts, attrs)
    out = tmp_path / f"out_mixed{ext}"

    layer = terrio.open_vector(str(src)).layers[0]
    layer.write(str(out))

    ref_ds, got_ds = ogr.Open(str(src)), _open_ogr_or_skip(out)
    diffs = gdal_oracle.compare_vector_layers(
        ref_ds.GetLayer(0),
        got_ds.GetLayer(0),
        check_fids=False,
        check_field_types=False,
        check_field_subtypes=False,
        check_crs=True,
        check_ring_closure=True,
        check_exact_vertices=True,
        ordered=(ext != ".fgb"),
        coord_tol=0.0,
    )
    assert not diffs, f"Mixed geometry roundtrip diffs for {ext}: {diffs}"


@pytest.mark.parametrize("ext", [".gpkg", ".fgb", ".parquet", ".geojson", ".shp"])
def test_fid_collisions_and_rich_unicode_schema_roundtrip(tmp_path: Path, ext: str):
    """Explicit FIDs, fid/FID/id attribute collisions, Unicode, nulls, and JSON fields roundtrip."""
    wkts = [
        "POINT (-122.4194 37.7749)",
        "POINT (139.6917 35.6895)",
        "POINT (2.3522 48.8566)",
        "POINT (30.5234 50.4501)",
    ]
    extra_fields = [
        ("id", ogr.OFTInteger64, ogr.OFSTNone),
        ("ogc_fid", ogr.OFTInteger, ogr.OFSTNone),
        ("flag", ogr.OFTInteger, ogr.OFSTBoolean),
        ("meta", ogr.OFTString, ogr.OFSTJSON),
    ]
    attrs = [
        {
            "label": "café",
            "count": -9876543210,
            "score": 1.25,
            "id": 100,
            "ogc_fid": 7,
            "flag": 1,
            "meta": '{"city":"SF","tags":[1,2]}',
        },
        {
            "label": "東京",
            "count": None,
            "score": -42.5,
            "id": 200,
            "ogc_fid": 8,
            "flag": 0,
            "meta": '{"city":"Tokyo"}',
        },
        {
            "label": None,
            "count": 0,
            "score": None,
            "id": 300,
            "ogc_fid": 9,
            "flag": 1,
            "meta": None,
        },
        {
            "label": "Київ",
            "count": 42,
            "score": 0.0,
            "id": 400,
            "ogc_fid": 10,
            "flag": 0,
            "meta": "[1, 2, 3]",
        },
    ]
    explicit_fids = [10, 250, 9999, 50000]
    src = _write_ogr_gpkg(
        tmp_path / "src_fid_schema.gpkg",
        ogr.wkbPoint,
        wkts,
        attrs,
        fids=explicit_fids,
        extra_fields=extra_fields,
    )
    out = tmp_path / f"out_fid_schema{ext}"

    layer = terrio.open_vector(str(src)).layers[0]
    if ext == ".gpkg":
        terrio.write_vector(layer, str(out), preserve_fid=True)
    else:
        layer.write(str(out))

    ref_ds, got_ds = ogr.Open(str(src)), _open_ogr_or_skip(out)
    diffs = gdal_oracle.compare_vector_layers(
        ref_ds.GetLayer(0),
        got_ds.GetLayer(0),
        check_fids=(ext == ".gpkg"),
        check_field_types=False,
        check_field_subtypes=(ext == ".gpkg"),
        check_crs=True,
        check_ring_closure=True,
        check_exact_vertices=True,
        ordered=(ext != ".fgb"),
        null_empty_str_equal=(ext == ".shp"),
        coord_tol=0.0,
    )
    assert not diffs, f"FID/schema roundtrip diffs for {ext}: {diffs}"


def _assert_linestring_zm_roundtrip(tmp: Path, coords: list[tuple[float, float, float, float]]):
    pts = ", ".join(f"{x} {y} {z} {m}" for x, y, z, m in coords)
    src = _write_ogr_gpkg(
        tmp / "src.gpkg",
        ogr.wkbLineStringZM,
        [f"LINESTRING ZM ({pts})"],
        [{"label": "fuzz", "count": len(coords), "score": 1.0}],
    )
    layer = terrio.open_vector(str(src)).layers[0]
    for ext in (".gpkg", ".fgb", ".shp"):
        out = tmp / f"out{ext}"
        layer.write(str(out))
        ref_ds, got_ds = ogr.Open(str(src)), ogr.Open(str(out))
        diffs = gdal_oracle.compare_vector_layers(
            ref_ds.GetLayer(0),
            got_ds.GetLayer(0),
            check_fids=False,
            check_field_types=False,
            check_field_subtypes=False,
            check_crs=True,
            check_ring_closure=True,
            check_exact_vertices=True,
            ordered=(ext != ".fgb"),
            null_empty_str_equal=(ext == ".shp"),
            coord_tol=0.0,
        )
        assert not diffs, f"Fuzz LineString ZM {ext} diffs: {diffs}"


def _assert_polygon_2d_z_roundtrip(
    tmp: Path,
    x0: float,
    y0: float,
    dx: float,
    dy: float,
    z0: float | None,
    vertical_close: bool,
):
    if z0 is None:
        ring = f"{x0} {y0}, {x0 + dx} {y0}, {x0 + dx} {y0 + dy}, {x0} {y0 + dy}, {x0} {y0}"
        wkt = f"POLYGON (({ring}))"
        gtype = ogr.wkbPolygon
    else:
        z_mid = round(z0 + 5.5, 2)
        if vertical_close:
            z_pen = round(z0 + 12.25, 2)
            ring = (
                f"{x0} {y0} {z0}, {x0 + dx} {y0} {z0}, {x0 + dx} {y0 + dy} {z_mid}, "
                f"{x0} {y0} {z_pen}, {x0} {y0} {z0}"
            )
        else:
            ring = (
                f"{x0} {y0} {z0}, {x0 + dx} {y0} {z0}, {x0 + dx} {y0 + dy} {z_mid}, "
                f"{x0} {y0 + dy} {z_mid}, {x0} {y0} {z0}"
            )
        wkt = f"POLYGON Z (({ring}))"
        gtype = ogr.wkbPolygon25D

    src = _write_ogr_gpkg(
        tmp / "src_poly.gpkg",
        gtype,
        [wkt],
        [{"label": "poly", "count": 1, "score": 2.0}],
    )
    layer = terrio.open_vector(str(src)).layers[0]
    for ext in (".gpkg", ".fgb", ".geojson"):
        out = tmp / f"out_poly{ext}"
        layer.write(str(out))
        ref_ds, got_ds = ogr.Open(str(src)), ogr.Open(str(out))
        # GDAL assigns 3D OGC:CRS84h to GeoJSON layers with Z geometries vs 2D EPSG:4326 in GPKG.
        diffs = gdal_oracle.compare_vector_layers(
            ref_ds.GetLayer(0),
            got_ds.GetLayer(0),
            check_fids=False,
            check_field_types=False,
            check_field_subtypes=False,
            check_crs=(ext != ".geojson" or z0 is None),
            check_ring_closure=True,
            check_exact_vertices=True,
            ordered=(ext != ".fgb"),
            coord_tol=0.0,
        )
        assert not diffs, f"Fuzz Polygon {ext} diffs: {diffs}"
        if ext == ".geojson" and z0 is not None:
            assert (
                got_ds.GetLayer(0).GetSpatialRef().ExportToProj4()
                == ref_ds.GetLayer(0).GetSpatialRef().ExportToProj4()
            )


if HAS_HYPOTHESIS:
    from hypothesis import given, settings
    from hypothesis import strategies as st

    @settings(max_examples=20, deadline=None)
    @given(
        coords=st.lists(
            st.tuples(
                st.floats(-120.0, 120.0, allow_nan=False, allow_infinity=False).map(
                    lambda v: round(v, 4)
                ),
                st.floats(-60.0, 60.0, allow_nan=False, allow_infinity=False).map(
                    lambda v: round(v, 4)
                ),
                st.floats(-500.0, 5000.0, allow_nan=False, allow_infinity=False).map(
                    lambda v: round(v, 2)
                ),
                st.floats(0.0, 1000.0, allow_nan=False, allow_infinity=False).map(
                    lambda v: round(v, 2)
                ),
            ),
            min_size=2,
            max_size=6,
        )
    )
    def test_hypothesis_linestring_zm_roundtrip(tmp_path_factory, coords):
        """Arbitrary LineString ZM round-trips identically through GPKG, FGB, and Shapefile."""
        _assert_linestring_zm_roundtrip(tmp_path_factory.mktemp("hyp_zm"), coords)

    @settings(max_examples=20, deadline=None)
    @given(
        x0=st.floats(-100.0, 100.0, allow_nan=False, allow_infinity=False).map(
            lambda v: round(v, 3)
        ),
        y0=st.floats(-50.0, 50.0, allow_nan=False, allow_infinity=False).map(lambda v: round(v, 3)),
        dx=st.floats(0.5, 10.0, allow_nan=False, allow_infinity=False).map(lambda v: round(v, 3)),
        dy=st.floats(0.5, 10.0, allow_nan=False, allow_infinity=False).map(lambda v: round(v, 3)),
        z0=st.one_of(
            st.none(),
            st.floats(-100.0, 2000.0, allow_nan=False, allow_infinity=False).map(
                lambda v: round(v, 2)
            ),
        ),
        vertical_close=st.booleans(),
    )
    def test_hypothesis_polygon_ring_closure_roundtrip(
        tmp_path_factory, x0, y0, dx, dy, z0, vertical_close
    ):
        """Arbitrary 2D/Z polygons (including vertical closing edges) survive GPKG/FGB/GeoJSON."""
        _assert_polygon_2d_z_roundtrip(
            tmp_path_factory.mktemp("hyp_poly"), x0, y0, dx, dy, z0, vertical_close
        )
else:

    def test_seeded_linestring_zm_and_polygon_roundtrip(tmp_path: Path):
        """Deterministic seeded fallback when Hypothesis is not installed."""
        rng = random.Random(1739)
        for case_idx in range(15):
            n = rng.randint(2, 6)
            coords = [
                (
                    round(rng.uniform(-120.0, 120.0), 4),
                    round(rng.uniform(-60.0, 60.0), 4),
                    round(rng.uniform(-500.0, 5000.0), 2),
                    round(rng.uniform(0.0, 1000.0), 2),
                )
                for _ in range(n)
            ]
            sub = tmp_path / f"zm_{case_idx}"
            sub.mkdir()
            _assert_linestring_zm_roundtrip(sub, coords)

            sub_p = tmp_path / f"poly_{case_idx}"
            sub_p.mkdir()
            _assert_polygon_2d_z_roundtrip(
                sub_p,
                round(rng.uniform(-100.0, 100.0), 3),
                round(rng.uniform(-50.0, 50.0), 3),
                round(rng.uniform(0.5, 10.0), 3),
                round(rng.uniform(0.5, 10.0), 3),
                None if case_idx % 3 == 0 else round(rng.uniform(-100.0, 2000.0), 2),
                case_idx % 2 == 1,
            )
