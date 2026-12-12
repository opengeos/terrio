# SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
# SPDX-License-Identifier: MIT
"""Differential vector geometry and schema fuzz tests against live OGR.

Part of #1739 (Workstream 3): generates 2D/Z/M/ZM geometries (including duplicate
closing vertices, vertical closing edges, and holes) and edge-case attribute
schemas, then verifies exact round-trips against live osgeo.ogr across
GeoPackage, FlatGeobuf, GeoParquet, GeoJSON, and Shapefile.

Uses Hypothesis when installed, with a deterministic seeded fallback so the
suite runs cleanly in environments without Hypothesis.
"""

from __future__ import annotations

import functools
import importlib.util
import random
from pathlib import Path

import pytest

import terrio

ogr = pytest.importorskip("osgeo.ogr")
osr = pytest.importorskip("osgeo.osr")
gdal = pytest.importorskip("osgeo.gdal")

gdal.UseExceptions()
ogr.UseExceptions()
osr.UseExceptions()

HAS_HYPOTHESIS = importlib.util.find_spec("hypothesis") is not None


def _extract_coords(geom: ogr.Geometry | None):
    if geom is None or geom.IsEmpty():
        return None
    gtype = geom.GetGeometryType()
    has_z = bool(ogr.GT_HasZ(gtype))
    has_m = bool(ogr.GT_HasM(gtype))
    flat = ogr.GT_Flatten(gtype)
    if geom.GetGeometryCount() > 0:
        return (
            flat,
            has_z,
            has_m,
            [_extract_coords(geom.GetGeometryRef(i)) for i in range(geom.GetGeometryCount())],
        )
    pts = []
    for i in range(geom.GetPointCount()):
        if has_z and has_m:
            pts.append(
                (
                    round(geom.GetX(i), 6),
                    round(geom.GetY(i), 6),
                    round(geom.GetZ(i), 6),
                    round(geom.GetM(i), 6),
                )
            )
        elif has_z:
            pts.append((round(geom.GetX(i), 6), round(geom.GetY(i), 6), round(geom.GetZ(i), 6)))
        elif has_m:
            pts.append((round(geom.GetX(i), 6), round(geom.GetY(i), 6), round(geom.GetM(i), 6)))
        else:
            pts.append((round(geom.GetX(i), 6), round(geom.GetY(i), 6)))
    return (flat, has_z, has_m, pts)


def _assert_rings_closed(geom: ogr.Geometry | None) -> None:
    if geom is None or geom.IsEmpty():
        return
    flat = ogr.GT_Flatten(geom.GetGeometryType())
    if flat == ogr.wkbPolygon:
        has_z = bool(ogr.GT_HasZ(geom.GetGeometryType()))
        for r in range(geom.GetGeometryCount()):
            ring = geom.GetGeometryRef(r)
            n = ring.GetPointCount()
            assert n >= 4, f"degenerate ring with {n} vertices"
            p0 = (
                (ring.GetX(0), ring.GetY(0), ring.GetZ(0))
                if has_z
                else (ring.GetX(0), ring.GetY(0))
            )
            pn = (
                (ring.GetX(n - 1), ring.GetY(n - 1), ring.GetZ(n - 1))
                if has_z
                else (ring.GetX(n - 1), ring.GetY(n - 1))
            )
            assert p0 == pn, f"unclosed ring: {p0} != {pn}"
    elif geom.GetGeometryCount() > 0:
        for i in range(geom.GetGeometryCount()):
            _assert_rings_closed(geom.GetGeometryRef(i))


def _write_ogr_gpkg(
    path: Path, geom_type: int, wkt_list: list[str], attrs_list: list[dict]
) -> Path:
    ds = ogr.GetDriverByName("GPKG").CreateDataSource(str(path))
    srs = osr.SpatialReference()
    srs.ImportFromEPSG(4326)
    layer = ds.CreateLayer("fuzz", srs, geom_type)
    layer.CreateField(ogr.FieldDefn("row_key", ogr.OFTInteger))
    layer.CreateField(ogr.FieldDefn("label", ogr.OFTString))
    layer.CreateField(ogr.FieldDefn("count", ogr.OFTInteger64))
    layer.CreateField(ogr.FieldDefn("score", ogr.OFTReal))
    for idx, (wkt, attrs) in enumerate(zip(wkt_list, attrs_list, strict=True)):
        feat = ogr.Feature(layer.GetLayerDefn())
        feat.SetField("row_key", idx)
        if attrs["label"] is not None:
            feat.SetField("label", attrs["label"])
        if attrs["count"] is not None:
            feat.SetField("count", attrs["count"])
        if attrs["score"] is not None:
            feat.SetField("score", attrs["score"])
        feat.SetGeometry(ogr.CreateGeometryFromWkt(wkt))
        layer.CreateFeature(feat)
    ds = None
    return path


def _features_by_key(layer: ogr.Layer) -> dict[int, tuple[dict, ogr.Geometry | None]]:
    out = {}
    layer.ResetReading()
    for feat in layer:
        key = int(feat.GetField("row_key"))
        g = feat.GetGeometryRef()
        out[key] = (
            {
                "label": feat.GetField("label"),
                "count": feat.GetField("count"),
                "score": feat.GetField("score"),
            },
            g.Clone() if g is not None else None,
        )
    return out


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


@pytest.mark.parametrize("ext", [".gpkg", ".fgb"])
def test_adversarial_polygon_z_rings_roundtrip_against_ogr(tmp_path: Path, ext: str):
    """Vertical closing edges, duplicate closing vertices, and Z holes survive terrio roundtrips."""
    wkts = _adversarial_polygon_z_cases(1739)
    labels = ["ascii", "café", "森林", "лес", None, "", 'quote"test', "comma,test"]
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
    ref_map, got_map = _features_by_key(ref_ds.GetLayer(0)), _features_by_key(got_ds.GetLayer(0))
    assert set(got_map) == set(ref_map)
    for key in sorted(ref_map):
        rattrs, rg = ref_map[key]
        gattrs, gg = got_map[key]
        _assert_rings_closed(gg)
        assert _extract_coords(gg) == _extract_coords(rg)
        assert gattrs == rattrs


@pytest.mark.parametrize("ext", [".gpkg", ".fgb", ".parquet"])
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
    # Verify in-memory WKB export keeps M too.
    wkbs = layer.to_wkb()
    assert len(wkbs) == len(wkts)
    for wkb_bytes, expected_wkt in zip(wkbs, wkts, strict=True):
        g_wkb = ogr.CreateGeometryFromWkb(bytes(wkb_bytes))
        g_exp = ogr.CreateGeometryFromWkt(expected_wkt)
        assert _extract_coords(g_wkb) == _extract_coords(g_exp)

    layer.write(str(out))
    ref_ds, got_ds = ogr.Open(str(src)), _open_ogr_or_skip(out)
    ref_map, got_map = _features_by_key(ref_ds.GetLayer(0)), _features_by_key(got_ds.GetLayer(0))
    assert set(got_map) == set(ref_map)
    for key in sorted(ref_map):
        assert _extract_coords(got_map[key][1]) == _extract_coords(ref_map[key][1])


@pytest.mark.parametrize("ext", [".gpkg", ".fgb", ".parquet", ".geojson", ".shp"])
def test_random_2d_points_and_unicode_schema_roundtrip(tmp_path: Path, ext: str):
    """2D points, unicode text, and nulls round-trip identically against OGR across 5 formats."""
    rng = random.Random(2026)
    wkts = [
        f"POINT ({round(rng.uniform(-170, 170), 5)} {round(rng.uniform(-80, 80), 5)})"
        for _ in range(12)
    ]
    unicode_vals = [
        "hello",
        "forêt",
        "München",
        "東京",
        "Київ",
        None,
        "a'b",
        "x y",
        "001",
        "line",
        "null",
        "true",
    ]
    attrs = [
        {
            "label": unicode_vals[i],
            "count": None if i == 5 else (i - 6) * 1000,
            "score": None if i == 2 else round(rng.uniform(-100, 100), 4),
        }
        for i in range(12)
    ]
    src = _write_ogr_gpkg(tmp_path / "src_pts.gpkg", ogr.wkbPoint, wkts, attrs)
    out = tmp_path / f"out_pts{ext}"

    layer = terrio.open_vector(str(src)).layers[0]
    layer.write(str(out))

    ref_ds, got_ds = ogr.Open(str(src)), _open_ogr_or_skip(out)
    ref_map, got_map = _features_by_key(ref_ds.GetLayer(0)), _features_by_key(got_ds.GetLayer(0))
    assert set(got_map) == set(ref_map)
    for key in sorted(ref_map):
        rattrs, rg = ref_map[key]
        gattrs, gg = got_map[key]
        assert _extract_coords(gg) == _extract_coords(rg)
        for field in ("label", "count", "score"):
            ev, av = rattrs[field], gattrs[field]
            # Shapefile DBF represents empty/null strings uniformly as empty or None.
            if ext == ".shp" and field == "label" and (ev is None or av is None):
                assert (ev or "") == (av or "")
                continue
            if isinstance(ev, float) and isinstance(av, float):
                assert av == pytest.approx(ev, rel=1e-6, abs=1e-6)
            else:
                assert av == ev


def _assert_linestring_zm_roundtrip(tmp: Path, coords: list[tuple[float, float, float, float]]):
    pts = ", ".join(f"{x} {y} {z} {m}" for x, y, z, m in coords)
    src = _write_ogr_gpkg(
        tmp / "src.gpkg",
        ogr.wkbLineStringZM,
        [f"LINESTRING ZM ({pts})"],
        [{"label": "fuzz", "count": len(coords), "score": 1.0}],
    )
    layer = terrio.open_vector(str(src)).layers[0]
    for ext in (".gpkg", ".fgb"):
        out = tmp / f"out{ext}"
        layer.write(str(out))
        ref_ds, got_ds = ogr.Open(str(src)), ogr.Open(str(out))
        ref_feat = ref_ds.GetLayer(0).GetNextFeature()
        got_feat = got_ds.GetLayer(0).GetNextFeature()
        assert _extract_coords(got_feat.GetGeometryRef()) == _extract_coords(
            ref_feat.GetGeometryRef()
        )


if HAS_HYPOTHESIS:
    from hypothesis import given, settings
    from hypothesis import strategies as st

    @settings(max_examples=15, deadline=None)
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
        """Arbitrary LineString ZM round-trips identically through GPKG and FGB."""
        _assert_linestring_zm_roundtrip(tmp_path_factory.mktemp("hyp_zm"), coords)
else:

    def test_seeded_linestring_zm_roundtrip(tmp_path: Path):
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
            sub = tmp_path / f"case_{case_idx}"
            sub.mkdir()
            _assert_linestring_zm_roundtrip(sub, coords)
