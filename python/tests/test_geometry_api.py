# SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
# SPDX-License-Identifier: MIT

"""Tests for Geometry JSON-FG, EWKB, single<->multi, reprojection, and WKB-in/WKB-out APIs."""

from __future__ import annotations

import json
import re
import struct

import pytest

import terrio

CURVED_WKTS = [
    "CIRCULARSTRING (0 0, 1 1, 2 0)",
    "CIRCULARSTRING Z (0 0 10, 1 1 15, 2 0 20)",
    "CIRCULARSTRING EMPTY",
    "COMPOUNDCURVE ((0 0, 1 0), CIRCULARSTRING (1 0, 2 1, 3 0))",
    "COMPOUNDCURVE EMPTY",
    "CURVEPOLYGON (CIRCULARSTRING (0 0, 2 0, 0 0))",
    (
        "CURVEPOLYGON (COMPOUNDCURVE ((0 0, 4 0), CIRCULARSTRING (4 0, 5 1, 4 2), "
        "(4 2, 0 2, 0 0)), (1 0.5, 2 0.5, 2 1.5, 1 1.5, 1 0.5))"
    ),
    "CURVEPOLYGON EMPTY",
    (
        "MULTICURVE ((0 0, 1 1), CIRCULARSTRING (1 1, 2 2, 3 1), "
        "COMPOUNDCURVE ((0 0, 1 0), CIRCULARSTRING (1 0, 2 1, 3 0)))"
    ),
    "MULTICURVE EMPTY",
    (
        "MULTISURFACE (((0 0, 2 0, 2 2, 0 2, 0 0)), "
        "CURVEPOLYGON (CIRCULARSTRING (10 0, 12 0, 10 0)))"
    ),
    "MULTISURFACE EMPTY",
]


@pytest.mark.parametrize("wkt", CURVED_WKTS)
def test_jsonfg_roundtrip_and_geojson_linearization(wkt: str) -> None:
    geom = terrio.Geometry.from_wkt(wkt)
    fg = geom.to_jsonfg()
    assert fg == geom.to_geojson(allow_curve=True)
    back = terrio.Geometry.from_geojson(fg)
    assert back == geom

    # Plain GeoJSON mode linearizes curved geometries.
    plain = geom.to_geojson()
    plain_geom = terrio.Geometry.from_geojson(plain)
    assert not plain_geom.is_curved


def test_jsonfg_validation_errors_report_reason() -> None:
    bad_inputs = [
        "{bad json",
        "[]",
        '{"coordinates": [1, 2]}',
        '{"type": "PolyhedralSurface", "coordinates": []}',
        '{"type": "Point", "coordinates": [1]}',
        '{"type": "CircularString", "coordinates": [[0, 0], [1, 1]]}',
        '{"type": "CompoundCurve", "geometries": [{"type": "Point", "coordinates": [0, 0]}]}',
        (
            '{"type": "CompoundCurve", "geometries": ['
            '{"type": "LineString", "coordinates": [[0, 0], [1, 0]]},'
            '{"type": "CircularString", "coordinates": [[9, 0], [10, 1], [11, 0]]}]}'
        ),
        (
            '{"type": "CurvePolygon", "geometries": ['
            '{"type": "LineString", "coordinates": [[0, 0], [1, 0], [1, 1]]}]}'
        ),
    ]
    for bad in bad_inputs:
        with pytest.raises(ValueError) as exc:
            terrio.Geometry.from_geojson(bad)
        assert str(exc.value)


def test_jsonfg_parity_with_gdal() -> None:
    ogr = pytest.importorskip("osgeo.ogr")
    for wkt in CURVED_WKTS:
        g_gdal = ogr.CreateGeometryFromWkt(wkt)
        gdal_fg = g_gdal.ExportToJson(["ALLOW_CURVE=YES"])
        g_terrio = terrio.Geometry.from_geojson(gdal_fg)
        assert json.loads(g_terrio.to_jsonfg()) == json.loads(gdal_fg)
        # GDAL reads terrio's JSON-FG output back cleanly with identical ISO WKB.
        back_gdal = ogr.CreateGeometryFromJson(g_terrio.to_jsonfg())
        assert back_gdal is not None
        assert bytes(back_gdal.ExportToIsoWkb()) == g_terrio.to_wkb()


def test_ewkb_roundtrip_and_shapely_byte_parity() -> None:
    arc = terrio.Geometry.from_wkt("CIRCULARSTRING Z (0 0 10, 1 1 20, 2 0 30)")
    ewkb = arc.to_ewkb(25832)
    assert ewkb[0] == 1
    assert struct.unpack("<I", ewkb[1:5])[0] == (8 | 0x8000_0000 | 0x2000_0000)
    assert struct.unpack("<i", ewkb[5:9])[0] == 25832
    decoded, srid = terrio.Geometry.from_ewkb(ewkb)
    assert decoded == arc
    assert srid == 25832
    assert terrio.Geometry.from_wkb(ewkb) == arc

    # Without SRID
    ewkb_no_srid = arc.to_ewkb()
    assert terrio.Geometry.from_ewkb(ewkb_no_srid) == (arc, None)

    # Trailing bytes rejected by from_ewkb
    with pytest.raises(ValueError):
        terrio.Geometry.from_ewkb(ewkb + b"\x00")

    shapely = pytest.importorskip("shapely")
    for wkt in [
        "POINT (1 2)",
        "POINT Z (1 2 3)",
        "MULTIPOINT Z ((1 2 3), (4 5 6))",
        "POLYGON Z ((0 0 1, 2 0 1, 2 2 1, 0 2 1, 0 0 1))",
        "GEOMETRYCOLLECTION (POINT (1 2), LINESTRING (0 0, 1 1))",
    ]:
        s_geom = shapely.set_srid(shapely.from_wkt(wkt), 25832)
        expected = shapely.to_wkb(s_geom, flavor="extended", include_srid=True, byte_order=1)
        got = terrio.Geometry.from_wkt(wkt).to_ewkb(25832)
        assert got == expected
        assert terrio.wkb_to_ewkb(terrio.Geometry.from_wkt(wkt).to_wkb(), 25832) == expected


def test_single_multi_and_force_to_preserve_arcs() -> None:
    arc = terrio.Geometry.from_wkt("CIRCULARSTRING Z (0 0 5, 1 1 6, 2 0 7)")
    mc = arc.to_multi()
    assert mc.geometry_type == "MultiCurve"
    assert mc.is_curved
    assert mc.has_z
    assert mc.to_single() == arc
    assert mc.force_to("CircularString") == arc

    cp = terrio.Geometry.from_wkt("CURVEPOLYGON (CIRCULARSTRING (0 0, 2 0, 0 0))")
    ms = cp.to_multi()
    assert ms.geometry_type == "MultiSurface"
    assert ms.to_single() == cp

    # Multi with >1 member stays multi on to_single
    two = terrio.Geometry.from_wkt("MULTICURVE ((0 0, 1 0), CIRCULARSTRING (1 0, 2 1, 3 0))")
    assert two.to_single() == two


def test_wkb_scalar_and_batch_functions() -> None:
    gml = (
        '<gml:Curve xmlns:gml="http://www.opengis.net/gml/3.2" '
        'srsName="urn:ogc:def:crs:EPSG::25832"><gml:segments>'
        "<gml:LineStringSegment>"
        "<gml:posList>500000 5700000 500010 5700000</gml:posList>"
        "</gml:LineStringSegment>"
        "<gml:ArcString>"
        "<gml:posList>500010 5700000 500020 5700010 500030 5700000</gml:posList>"
        "</gml:ArcString>"
        "</gml:segments></gml:Curve>"
    )
    wkb = terrio.gml_to_wkb(gml)
    assert isinstance(wkb, bytes)
    assert terrio.is_curved_wkb(wkb) is True

    # Exact arc bounds (semi-circle above y=5700000 reaches y=5700010).
    bounds = terrio.wkb_bounds(wkb)
    assert bounds == pytest.approx((500000.0, 5700000.0, 500030.0, 5700010.0), abs=1e-9)

    # GML round-trip with COMPOUND_CURVE=CURVE
    gml_out = terrio.wkb_to_gml(wkb, crs="EPSG:25832", compound_curve="curve", gml_id="c1")
    assert "<gml:Curve" in gml_out
    assert "CompositeCurve" not in gml_out
    assert terrio.gml_to_wkb(gml_out) == wkb

    # JSON-FG round-trip via WKB functions
    fg = terrio.wkb_to_geojson(wkb, allow_curve=True)
    assert json.loads(fg)["type"] == "CompoundCurve"
    assert terrio.geojson_to_wkb(fg) == wkb

    # Plain GeoJSON linearizes
    gj = terrio.wkb_to_geojson(wkb)
    assert json.loads(gj)["type"] == "LineString"

    # Linearize and promote back
    lin_wkb = terrio.to_linear_wkb(wkb, 10.0)
    assert terrio.is_curved_wkb(lin_wkb) is False
    cur_wkb = terrio.to_curve_wkb(lin_wkb)
    assert terrio.is_curved_wkb(cur_wkb) is True

    # Single <-> multi and force_to on WKB
    multi_wkb = terrio.to_multi_wkb(wkb)
    assert terrio.Geometry.from_wkb(multi_wkb).geometry_type == "MultiCurve"
    assert terrio.to_single_wkb(multi_wkb) == wkb
    assert terrio.force_to_wkb(wkb, "MultiCurve") == multi_wkb

    # Reproject WKB preserving arcs and optional EWKB SRID
    wgs_ewkb = terrio.reproject_wkb(wkb, "EPSG:25832", "EPSG:4326", srid=4326)
    wgs_geom, wgs_srid = terrio.Geometry.from_ewkb(wgs_ewkb)
    assert wgs_srid == 4326
    assert wgs_geom.geometry_type == "CompoundCurve"
    back_wkb = terrio.reproject_wkb(wgs_ewkb, "EPSG:4326", "EPSG:25832")
    back_bounds = terrio.wkb_bounds(back_wkb)
    assert back_bounds == pytest.approx(bounds, abs=1e-5)

    # Sequence inputs preserve None and report failing index
    batch = [wkb, None, lin_wkb]
    assert terrio.is_curved_wkb(batch) == [True, None, False]
    batch_bounds = terrio.wkb_bounds(batch)
    assert batch_bounds[0] == pytest.approx(bounds, abs=1e-9)
    assert batch_bounds[1] is None
    assert batch_bounds[2] is not None
    batch_fg = terrio.wkb_to_geojson(batch, allow_curve=True)
    assert batch_fg[1] is None
    assert terrio.geojson_to_wkb(batch_fg) == batch
    batch_gml = terrio.wkb_to_gml(batch, compound_curve="curve")
    assert batch_gml[1] is None
    assert terrio.gml_to_wkb(batch_gml) == batch
    batch_multi = terrio.to_multi_wkb(batch)
    assert batch_multi[1] is None
    assert terrio.to_single_wkb(batch_multi) == batch

    with pytest.raises(ValueError, match="feature 1"):
        terrio.to_linear_wkb([wkb, b"\x01\x99"])


def test_wkb_arrow_array_roundtrip() -> None:
    pa = pytest.importorskip("pyarrow")
    arc_wkb = terrio.Geometry.from_wkt(
        "CIRCULARSTRING (500000 5700000, 500010 5700010, 500020 5700000)"
    ).to_wkb()
    pt_wkb = terrio.Geometry.from_wkt("POINT (500000 5700000)").to_wkb()

    for typ in (pa.binary(), pa.large_binary(), pa.binary_view()):
        arr = pa.array([arc_wkb, None, pt_wkb], type=typ)
        reproj = terrio.reproject_wkb(arr, "EPSG:25832", "EPSG:4326")
        assert isinstance(reproj, pa.Array)
        assert reproj.type == typ
        assert reproj.to_pylist()[1] is None
        assert terrio.is_curved_wkb(reproj) == [True, None, False]

        lin = terrio.to_linear_wkb(arr)
        assert isinstance(lin, pa.Array)
        assert terrio.is_curved_wkb(lin) == [False, None, False]

        multi = terrio.to_multi_wkb(arr)
        assert isinstance(multi, pa.Array)
        single = terrio.to_single_wkb(multi)
        assert single.to_pylist() == [arc_wkb, None, pt_wkb]

    chunked = pa.chunked_array([pa.array([arc_wkb]), pa.array([None, pt_wkb])])
    assert terrio.is_curved_wkb(chunked) == [True, None, False]

    # GeoArrow CRS metadata on an Arrow column updates to dst_crs while keeping unrelated keys.
    geo_field = pa.field(
        "geometry",
        pa.binary(),
        metadata={
            b"ARROW:extension:name": b"geoarrow.wkb",
            b"ARROW:extension:metadata": json.dumps(
                {"crs": "EPSG:25832", "edges": "planar"}
            ).encode(),
            b"custom_key": b"keep_me",
        },
    )
    geo_values = pa.array([arc_wkb, pt_wkb], type=pa.binary())

    class _GeoArrowColumn:
        def __arrow_c_array__(self, requested_schema=None):
            return geo_field.__arrow_c_schema__(), geo_values.__arrow_c_array__(requested_schema)[1]

    reproj_geoarrow = terrio.reproject_wkb(_GeoArrowColumn(), "EPSG:25832", "EPSG:4326")
    schema_capsule, _ = reproj_geoarrow.__arrow_c_array__()
    schema_out = pa.Field._import_from_c_capsule(schema_capsule)
    meta = {k.decode(): v.decode() for k, v in (schema_out.metadata or {}).items()}
    assert meta.get("custom_key") == "keep_me"
    ext_meta = json.loads(meta["ARROW:extension:metadata"])
    assert ext_meta.get("edges") == "planar"
    assert "25832" not in json.dumps(ext_meta.get("crs"))
    assert "4326" in json.dumps(ext_meta.get("crs"))


def test_force_to_explicit_dims_and_batch_worker_warnings() -> None:
    import warnings

    pt = terrio.Geometry.from_wkt("POINT (1 2)")
    mpz = pt.force_to("MultiPointZ")
    assert mpz.geometry_type == "MultiPoint"
    assert mpz.has_z is True
    assert terrio.Geometry.from_wkb(terrio.force_to_wkb(pt.to_wkb(), "MultiPointZ")).has_z is True

    warn_gml = (
        '<gml:Point xmlns:gml="http://www.opengis.net/gml/3.2" srsName="">'
        "<gml:pos>1 2</gml:pos></gml:Point>"
    )
    with warnings.catch_warnings(record=True) as caught:
        warnings.simplefilter("always")
        out = terrio.gml_to_wkb([warn_gml, warn_gml])
        assert len(out) == 2
    assert any(issubclass(w.category, UserWarning) for w in caught)

    with warnings.catch_warnings(record=True) as caught_err:
        warnings.simplefilter("always")
        with pytest.raises(ValueError):
            terrio.gml_to_wkb([warn_gml, "<gml:Bad/>"])
    assert any(issubclass(w.category, UserWarning) for w in caught_err)


def test_gml_rejects_discontinuous_curves_unclosed_rings_and_writes_circle() -> None:
    # 1. Discontinuous segments in GML Curve fail with a descriptive error.
    disc = (
        '<gml:Curve xmlns:gml="http://www.opengis.net/gml/3.2"><gml:segments>'
        "<gml:LineStringSegment><gml:posList>0 0 1 0</gml:posList></gml:LineStringSegment>"
        "<gml:Arc><gml:posList>5 5 6 6 7 5</gml:posList></gml:Arc>"
        "</gml:segments></gml:Curve>"
    )
    with pytest.raises(ValueError, match="contiguous"):
        terrio.Geometry.from_gml(disc)

    # 2. Unclosed LinearRing warns by default and fails with accept_unclosed_ring=False.
    unclosed = (
        '<gml:Polygon xmlns:gml="http://www.opengis.net/gml/3.2">'
        "<gml:exterior><gml:LinearRing>"
        "<gml:posList>0 0 1 0 1 1 0 1</gml:posList>"
        "</gml:LinearRing></gml:exterior></gml:Polygon>"
    )
    with pytest.warns(UserWarning, match="non-closed ring"):
        poly = terrio.Geometry.from_gml(unclosed)
    assert poly.geometry_type == "Polygon"
    with pytest.raises(ValueError, match="non-closed ring"):
        terrio.Geometry.from_gml(unclosed, accept_unclosed_ring=False)
    with pytest.raises(ValueError, match="non-closed ring"):
        terrio.gml_to_wkb(unclosed, accept_unclosed_ring=False)

    # 3. 4-point ArcString error carries the specific reason in ValueError.
    bad_arc = (
        '<gml:Curve xmlns:gml="http://www.opengis.net/gml/3.2"><gml:segments>'
        "<gml:ArcString><gml:posList>0 0 1 1 2 0 3 1</gml:posList></gml:ArcString>"
        "</gml:segments></gml:Curve>"
    )
    with pytest.raises(ValueError, match="ArcString"):
        terrio.Geometry.from_gml(bad_arc)

    bad_multi = (
        '<gml:MultiCurve xmlns:gml="http://www.opengis.net/gml/3.2">'
        "<gml:curveMember><gml:Curve><gml:segments>"
        "<gml:ArcString><gml:posList>0 0 1 1 2 0 3 1</gml:posList></gml:ArcString>"
        "</gml:segments></gml:Curve></gml:curveMember></gml:MultiCurve>"
    )
    with pytest.raises(ValueError, match="ArcString"):
        terrio.Geometry.from_gml(bad_multi)

    # 4. 3-point SQL/MM full circle writes <gml:Circle> with 3 distinct points.
    circle = terrio.Geometry.from_wkt("CIRCULARSTRING (0 0, 2 0, 0 0)")
    xml = circle.to_gml(gml_id="g1")
    assert xml == (
        '<gml:Curve gml:id="g1"><gml:segments>'
        "<gml:Circle><gml:posList>0 0 1 1 2 0</gml:posList></gml:Circle>"
        "</gml:segments></gml:Curve>"
    )

    # 5. from_wkb / from_ewkb and WKB functions accept bytes, bytearray, and memoryview.
    wkb = circle.to_wkb()
    ewkb = circle.to_ewkb(25832)
    for payload in (wkb, bytearray(wkb), memoryview(wkb)):
        assert terrio.Geometry.from_wkb(payload) == circle
        assert terrio.is_curved_wkb(payload) is True
        assert terrio.wkb_bounds(payload) == pytest.approx((0.0, -1.0, 2.0, 1.0), abs=1e-9)
    for payload in (ewkb, bytearray(ewkb), memoryview(ewkb)):
        assert terrio.Geometry.from_ewkb(payload) == (circle, 25832)


def test_gml_circle_and_bytearray_parity_with_gdal() -> None:
    ogr = pytest.importorskip("osgeo.ogr")
    circle = terrio.Geometry.from_wkt("CIRCULARSTRING (0 0, 2 0, 0 0)")
    g_gdal = ogr.CreateGeometryFromWkt("CIRCULARSTRING (0 0, 2 0, 0 0)")
    assert circle.to_gml(gml_id="g1") == g_gdal.ExportToGML(["FORMAT=GML32", "GMLID=g1"])
    gdal_ba = g_gdal.ExportToIsoWkb()
    assert isinstance(gdal_ba, bytearray)
    assert terrio.Geometry.from_wkb(gdal_ba) == circle


def _unclosed_polygon_wkb() -> bytes:
    """Little-endian ISO WKB for POLYGON ((0 0, 1 0, 1 1, 0 1)) (missing closing vertex)."""
    pts = [(0.0, 0.0), (1.0, 0.0), (1.0, 1.0), (0.0, 1.0)]
    buf = bytearray(struct.pack("<BIII", 1, 3, 1, len(pts)))
    for x, y in pts:
        buf.extend(struct.pack("<2d", x, y))
    return bytes(buf)


def test_unclosed_wkb_rings_warn_and_list_warnings_include_feature_index() -> None:
    import warnings

    unclosed_poly = _unclosed_polygon_wkb()
    closed_poly = terrio.Geometry.from_wkt("POLYGON ((0 0, 1 0, 1 1, 0 1, 0 0))").to_wkb()
    unclosed_cp = terrio.Geometry.from_wkt(
        "CURVEPOLYGON (COMPOUNDCURVE ((0 0, 1 0, 1 1, 0 1)))"
    ).to_wkb()
    closed_cp = terrio.Geometry.from_wkt(
        "CURVEPOLYGON (COMPOUNDCURVE ((0 0, 1 0, 1 1, 0 1, 0 0)))"
    ).to_wkb()

    # Every WKB entry point warns on unclosed rings for single inputs.
    single_calls = [
        lambda b: terrio.Geometry.from_wkb(b),
        lambda b: terrio.Geometry.from_ewkb(b),
        lambda b: terrio.wkb_to_gml(b),
        lambda b: terrio.wkb_to_geojson(b),
        lambda b: terrio.wkb_to_geojson(b, allow_curve=True),
        lambda b: terrio.to_multi_wkb(b),
        lambda b: terrio.to_single_wkb(b),
        lambda b: terrio.to_linear_wkb(b),
        lambda b: terrio.to_curve_wkb(b),
        lambda b: terrio.wkb_to_ewkb(b, 25832),
        lambda b: terrio.wkb_bounds(b),
        lambda b: terrio.is_curved_wkb(b),
        lambda b: terrio.reproject_wkb(b, "EPSG:25832", "EPSG:25832"),
        lambda b: terrio.force_to_wkb(b, "POLYGON"),
    ]
    for fn in single_calls:
        for bad in (unclosed_poly, unclosed_cp):
            with warnings.catch_warnings(record=True) as caught:
                warnings.simplefilter("always")
                fn(bad)
            msgs = [str(w.message) for w in caught if issubclass(w.category, UserWarning)]
            assert msgs == ["WKB: non-closed ring detected"], msgs
        with warnings.catch_warnings(record=True) as clean:
            warnings.simplefilter("always")
            fn(closed_poly)
            fn(closed_cp)
        assert not [w for w in clean if issubclass(w.category, UserWarning)]

    # force_to_wkb refuses closing an unclosed CurvePolygon when forced to POLYGON, matching GDAL.
    with pytest.warns(UserWarning, match="non-closed ring"):
        forced_unclosed = terrio.force_to_wkb(unclosed_cp, "POLYGON")
    assert forced_unclosed == unclosed_cp
    forced_closed = terrio.force_to_wkb(closed_cp, "POLYGON")
    assert terrio.Geometry.from_wkb(forced_closed).geometry_type == "Polygon"

    # List calls report one warning per offending item tagged with `feature {i}: `.
    unclosed_gml = (
        '<gml:Polygon xmlns:gml="http://www.opengis.net/gml/3.2">'
        "<gml:exterior><gml:LinearRing>"
        "<gml:posList>0 0 1 0 1 1 0 1</gml:posList>"
        "</gml:LinearRing></gml:exterior></gml:Polygon>"
    )
    closed_gml = (
        '<gml:Polygon xmlns:gml="http://www.opengis.net/gml/3.2">'
        "<gml:exterior><gml:LinearRing>"
        "<gml:posList>0 0 1 0 1 1 0 1 0 0</gml:posList>"
        "</gml:LinearRing></gml:exterior></gml:Polygon>"
    )
    with warnings.catch_warnings(record=True) as gml_caught:
        warnings.simplefilter("always")
        terrio.gml_to_wkb([unclosed_gml, closed_gml, unclosed_gml, None])
    gml_msgs = [str(w.message) for w in gml_caught if issubclass(w.category, UserWarning)]
    assert gml_msgs == [
        "feature 0: GML: non-closed ring detected",
        "feature 2: GML: non-closed ring detected",
    ]

    for batch_fn in (
        lambda items: terrio.wkb_to_gml(items),
        lambda items: terrio.wkb_to_geojson(items),
        lambda items: terrio.to_multi_wkb(items),
        lambda items: terrio.to_linear_wkb(items),
        lambda items: terrio.force_to_wkb(items, "POLYGON"),
    ):
        with warnings.catch_warnings(record=True) as wkb_caught:
            warnings.simplefilter("always")
            batch_fn([unclosed_poly, closed_poly, unclosed_cp, None])
        wkb_msgs = [str(w.message) for w in wkb_caught if issubclass(w.category, UserWarning)]
        assert wkb_msgs == [
            "feature 0: WKB: non-closed ring detected",
            "feature 2: WKB: non-closed ring detected",
        ]


def test_is_curved_arcs_only_and_has_arcs() -> None:
    cases = [
        ("POINT (0 0)", False, False),
        ("LINESTRING (0 0, 1 1)", False, False),
        ("POLYGON ((0 0, 1 0, 1 1, 0 0))", False, False),
        ("CIRCULARSTRING EMPTY", True, True),
        ("CIRCULARSTRING (0 0, 1 1, 2 0)", True, True),
        ("COMPOUNDCURVE EMPTY", True, False),
        ("COMPOUNDCURVE ((0 0, 1 0, 1 1))", True, False),
        ("COMPOUNDCURVE ((0 0, 1 0), CIRCULARSTRING (1 0, 2 1, 3 0))", True, True),
        ("CURVEPOLYGON EMPTY", True, False),
        ("CURVEPOLYGON ((0 0, 1 0, 1 1, 0 0))", True, False),
        ("CURVEPOLYGON (COMPOUNDCURVE ((0 0, 1 0, 1 1, 0 0)))", True, False),
        ("CURVEPOLYGON (CIRCULARSTRING (0 0, 2 0, 0 0))", True, True),
        (
            "CURVEPOLYGON ((0 0, 10 0, 10 10, 0 10, 0 0), CIRCULARSTRING (2 2, 4 2, 2 2))",
            True,
            True,
        ),
        ("MULTICURVE EMPTY", True, False),
        ("MULTICURVE ((0 0, 1 1))", True, False),
        ("MULTICURVE (CIRCULARSTRING (0 0, 1 1, 2 0))", True, True),
        ("MULTISURFACE EMPTY", True, False),
        ("MULTISURFACE (((0 0, 1 0, 1 1, 0 0)))", True, False),
        ("MULTISURFACE (CURVEPOLYGON ((0 0, 1 0, 1 1, 0 0)))", True, False),
        ("MULTISURFACE (CURVEPOLYGON (CIRCULARSTRING (0 0, 2 0, 0 0)))", True, True),
        ("GEOMETRYCOLLECTION (CURVEPOLYGON ((0 0, 1 0, 1 1, 0 0)))", True, False),
        ("GEOMETRYCOLLECTION (CURVEPOLYGON (CIRCULARSTRING (0 0, 2 0, 0 0)))", True, True),
    ]
    wkbs: list[bytes | None] = []
    expected_curved: list[bool | None] = []
    expected_arcs: list[bool | None] = []
    for wkt, curved, arcs in cases:
        geom = terrio.Geometry.from_wkt(wkt)
        wkb = geom.to_wkb()
        assert geom.is_curved is curved, wkt
        assert geom.has_arcs is arcs, wkt
        assert terrio.is_curved_wkb(wkb) is curved, wkt
        assert terrio.is_curved_wkb(wkb, arcs_only=False) is curved, wkt
        assert terrio.is_curved_wkb(wkb, arcs_only=True) is arcs, wkt
        wkbs.append(wkb)
        expected_curved.append(curved)
        expected_arcs.append(arcs)

    wkbs.append(None)
    expected_curved.append(None)
    expected_arcs.append(None)
    assert terrio.is_curved_wkb(wkbs) == expected_curved
    assert terrio.is_curved_wkb(wkbs, arcs_only=True) == expected_arcs

    ogr = pytest.importorskip("osgeo.ogr")
    for wkt, _, _ in cases:
        g_gdal = ogr.CreateGeometryFromWkt(wkt)
        wkb = bytes(g_gdal.ExportToIsoWkb())
        assert terrio.is_curved_wkb(wkb, arcs_only=False) is bool(g_gdal.HasCurveGeometry(False)), (
            wkt
        )
        assert terrio.is_curved_wkb(wkb, arcs_only=True) is bool(g_gdal.HasCurveGeometry(True)), wkt


def test_reusable_transformer_matches_reproject_wkb_and_handles_all_inputs() -> None:
    square = "POLYGON (({0} {1}, {2} {1}, {2} {3}, {0} {3}, {0} {1}))"
    geoms = [
        terrio.Geometry.from_wkt(square.format(565000 + i * 10, 5935000, 565010 + i * 10, 5935010))
        for i in range(5)
    ]
    wkbs = [g.to_wkb() for g in geoms]

    tx = terrio.Transformer("EPSG:25832", "EPSG:4326")
    assert tx.src_crs == "EPSG:25832"
    assert tx.dst_crs == "EPSG:4326"
    assert not tx.is_identity
    assert "EPSG:25832" in repr(tx) and "EPSG:4326" in repr(tx)

    # Single WKB bytes match reproject_wkb identically.
    single_out = [tx.transform_wkb(w) for w in wkbs]
    ref_out = [terrio.reproject_wkb(w, "EPSG:25832", "EPSG:4326") for w in wkbs]
    assert single_out == ref_out

    # Sequence with None and optional srid match reproject_wkb.
    seq_in = [wkbs[0], None, wkbs[1]]
    assert tx.transform_wkb(seq_in, srid=4326) == terrio.reproject_wkb(
        seq_in, "EPSG:25832", "EPSG:4326", srid=4326
    )

    # transform_geometry matches Geometry.reproject.
    assert (
        tx.transform_geometry(geoms[0]).to_wkb()
        == geoms[0].reproject("EPSG:25832", "EPSG:4326").to_wkb()
    )

    # inverse() round-trips coordinates back to EPSG:25832.
    inv = tx.inverse()
    assert (inv.src_crs, inv.dst_crs) == ("EPSG:4326", "EPSG:25832")
    roundtrip = terrio.Geometry.from_wkb(inv.transform_wkb(single_out[0]))
    orig_b = geoms[0].bounds
    rt_b = roundtrip.bounds
    assert orig_b is not None and rt_b is not None
    assert all(abs(a - b) < 1e-4 for a, b in zip(orig_b, rt_b, strict=True))

    # Identity transformer fast path preserves WKB and handles srid.
    ident = terrio.Transformer("EPSG:25832", "EPSG:25832")
    assert ident.is_identity
    assert ident.transform_wkb(wkbs[0]) == wkbs[0]
    assert ident.transform_wkb([wkbs[0], None]) == [wkbs[0], None]
    assert ident.transform_geometry(geoms[0]).to_wkb() == wkbs[0]
    ewkb = ident.transform_wkb(wkbs[0], srid=25832)
    _, srid = terrio.Geometry.from_ewkb(ewkb)
    assert srid == 25832

    # Invalid CRS is refused at construction.
    with pytest.raises(terrio.CRSError):
        terrio.Transformer("NOT_A_CRS", "EPSG:4326")

    # GeoArrow binary array updates CRS metadata while keeping unrelated keys.
    pa = pytest.importorskip("pyarrow")
    import json
    import warnings

    geo_field = pa.field(
        "geometry",
        pa.binary(),
        metadata={
            b"ARROW:extension:name": b"geoarrow.wkb",
            b"ARROW:extension:metadata": json.dumps(
                {"crs": "EPSG:25832", "edges": "planar"}
            ).encode(),
            b"custom_key": b"keep_me",
        },
    )
    geo_values = pa.array([wkbs[0], None, wkbs[1]], type=pa.binary())

    class _GeoArrowColumn:
        def __arrow_c_array__(self, requested_schema=None):
            return geo_field.__arrow_c_schema__(), geo_values.__arrow_c_array__(requested_schema)[1]

    reproj_geoarrow = tx.transform_wkb(_GeoArrowColumn())
    schema_capsule, _ = reproj_geoarrow.__arrow_c_array__()
    schema_out = pa.Field._import_from_c_capsule(schema_capsule)
    meta = {k.decode(): v.decode() for k, v in (schema_out.metadata or {}).items()}
    assert meta.get("custom_key") == "keep_me"
    ext_meta = json.loads(meta["ARROW:extension:metadata"])
    assert ext_meta.get("edges") == "planar"
    assert "25832" not in json.dumps(ext_meta.get("crs"))
    assert "4326" in json.dumps(ext_meta.get("crs"))
    assert pa.array(reproj_geoarrow).to_pylist() == [single_out[0], None, single_out[1]]

    # warn_unclosed_ring=False silences unclosed-ring warnings on single and batch calls.
    unclosed_poly = struct.pack("<BIII", 1, 3, 1, 4) + b"".join(
        struct.pack("<dd", *p)
        for p in [(565000, 5935000), (565010, 5935000), (565010, 5935010), (565000, 5935010)]
    )
    with warnings.catch_warnings(record=True) as caught:
        warnings.simplefilter("always")
        tx.transform_wkb(unclosed_poly, warn_unclosed_ring=False)
        tx.transform_wkb([unclosed_poly, None], warn_unclosed_ring=False)
    assert not [w for w in caught if issubclass(w.category, UserWarning)], caught


def test_reused_only_best_transformer_is_not_poisoned_by_missing_grid_refusal() -> None:
    import warnings

    terrio.set_network_enabled(False)
    terrio.set_grid_search_paths([])
    try:
        tx = terrio.Transformer("EPSG:25832", "EPSG:31467", only_best=True)
        in_grid = terrio.Geometry.from_wkt("POINT (565000 5935000)")
        outside_grid = terrio.Geometry.from_wkt("POINT (0 0)")

        # First call inside BETA2007 coverage refuses with CRSError and emits no warning.
        with warnings.catch_warnings(record=True) as caught:
            warnings.simplefilter("always")
            with pytest.raises(terrio.CRSError, match="ONLY_BEST=YES.*de_adv_BETA2007"):
                tx.transform_wkb(in_grid.to_wkb())
        assert not [w for w in caught if issubclass(w.category, UserWarning)], caught

        # Subsequent call outside grid coverage must still succeed (transformer not poisoned).
        out_wkb = tx.transform_wkb(outside_grid.to_wkb())
        assert terrio.Geometry.from_wkb(out_wkb).geometry_type == "Point"
        out_geom = tx.transform_geometry(outside_grid)
        assert out_geom.geometry_type == "Point"

        # Another call inside grid coverage still refuses with ONLY_BEST=YES.
        with pytest.raises(terrio.CRSError, match="ONLY_BEST=YES.*de_adv_BETA2007"):
            tx.transform_geometry(in_grid)
    finally:
        terrio.set_grid_search_paths(None)
        terrio.set_network_enabled(None)


def test_non_finite_coordinate_epochs_raise_value_error() -> None:
    geom = terrio.Geometry.from_wkt("POINT (565000 5935000)")
    wkb = geom.to_wkb()
    bad_epochs = [float("inf"), float("-inf"), float("nan")]

    for bad in bad_epochs:
        for src, dst in [("EPSG:25832", "EPSG:25832"), ("EPSG:25832", "EPSG:4326")]:
            for kwargs in (
                {"s_coord_epoch": bad},
                {"t_coord_epoch": bad},
                {"s_coord_epoch": bad, "t_coord_epoch": bad},
            ):
                with pytest.raises(ValueError, match="epoch must be finite"):
                    terrio.Transformer(src, dst, **kwargs)
                with pytest.raises(ValueError, match="epoch must be finite"):
                    terrio.reproject_wkb(wkb, src, dst, **kwargs)
                with pytest.raises(ValueError, match="epoch must be finite"):
                    terrio.reproject_wkb([wkb], src, dst, **kwargs)
                with pytest.raises(ValueError, match="epoch must be finite"):
                    geom.reproject(src, dst, **kwargs)


def test_shared_transformer_concurrent_threads() -> None:
    from concurrent.futures import ThreadPoolExecutor

    tx = terrio.Transformer("EPSG:25832", "EPSG:4326")
    wkbs = [
        terrio.Geometry.from_wkt(f"POINT ({565000 + i * 10} {5935000 + i * 10})").to_wkb()
        for i in range(64)
    ]
    expected = [tx.transform_wkb(w) for w in wkbs]

    def run_chunk(chunk: list[bytes]) -> list[bytes]:
        return [tx.transform_wkb(w) for w in chunk]

    with ThreadPoolExecutor(max_workers=4) as pool:
        chunks = [wkbs[i::4] for i in range(4)]
        futures = [pool.submit(run_chunk, c) for c in chunks]
        results = [f.result() for f in futures]

    for offset, res in enumerate(results):
        assert res == expected[offset::4]


def test_shared_only_best_transformer_concurrent_refusal_does_not_fail_good_batch() -> None:
    import threading
    import warnings
    from concurrent.futures import ThreadPoolExecutor

    terrio.set_network_enabled(False)
    terrio.set_grid_search_paths([])
    try:
        tx = terrio.Transformer("EPSG:25832", "EPSG:31467", only_best=True)
        in_grid = terrio.Geometry.from_wkt("POINT (565000 5935000)").to_wkb()
        good_batch = [terrio.Geometry.from_wkt(f"POINT ({i} {i})").to_wkb() for i in range(64)]
        expected_good = tx.transform_wkb(good_batch)
        barrier = threading.Barrier(2)

        def fail_loop() -> int:
            barrier.wait()
            refusals = 0
            for _ in range(100):
                with pytest.raises(terrio.CRSError, match="ONLY_BEST=YES.*de_adv_BETA2007"):
                    tx.transform_wkb(in_grid)
                refusals += 1
            return refusals

        def good_loop() -> None:
            barrier.wait()
            for _ in range(100):
                assert tx.transform_wkb(good_batch) == expected_good

        with warnings.catch_warnings():
            warnings.simplefilter("ignore", UserWarning)
            with ThreadPoolExecutor(max_workers=2) as pool:
                f_bad = pool.submit(fail_loop)
                f_good = pool.submit(good_loop)
                assert f_bad.result() == 100
                f_good.result()
    finally:
        terrio.set_grid_search_paths(None)
        terrio.set_network_enabled(None)


def test_failed_batch_rollback_clears_missing_grid_names_and_restores_gate() -> None:
    import warnings

    terrio.set_network_enabled(False)
    terrio.set_grid_search_paths([])
    try:
        # 1. Rolled-back CONUS missing-grid names must not leak into a later Alaska warning.
        tx_nad = terrio.Transformer("EPSG:4267", "EPSG:4326")
        conus = terrio.Geometry.from_wkt("POINT (-100 40)").to_wkb()
        alaska = terrio.Geometry.from_wkt("POINT (-150 62)").to_wkb()
        with warnings.catch_warnings(record=True) as caught_fail:
            warnings.simplefilter("always")
            with pytest.raises(terrio.InvalidDataError):
                tx_nad.transform_wkb([conus, b""])
        assert not [w for w in caught_fail if issubclass(w.category, UserWarning)], caught_fail

        with warnings.catch_warnings(record=True) as caught_ak:
            warnings.simplefilter("always")
            tx_nad.transform_wkb(alaska)
        ak_msgs = [str(w.message) for w in caught_ak if issubclass(w.category, UserWarning)]
        assert any("us_noaa_alaska.tif" in m for m in ak_msgs), ak_msgs
        assert not any("us_noaa_conus.tif" in m for m in ak_msgs), ak_msgs

        # 2. Failed batch that consumed missing_grid_checked without setting bit 2 must restore
        # the advisory gate so the next successful in-grid call still warns.
        tx_de = terrio.Transformer("EPSG:25832", "EPSG:31467")
        outside = terrio.Geometry.from_wkt("POINT (0 0)").to_wkb()
        inside = terrio.Geometry.from_wkt("POINT (565000 5935000)").to_wkb()
        with warnings.catch_warnings(record=True) as caught_fail2:
            warnings.simplefilter("always")
            with pytest.raises(terrio.InvalidDataError):
                tx_de.transform_wkb([outside, b""])
        assert not [w for w in caught_fail2 if issubclass(w.category, UserWarning)], caught_fail2

        with warnings.catch_warnings(record=True) as caught_de:
            warnings.simplefilter("always")
            tx_de.transform_wkb(inside)
        de_msgs = [str(w.message) for w in caught_de if issubclass(w.category, UserWarning)]
        assert any("de_adv_BETA2007" in m for m in de_msgs), de_msgs

        # 3. A gate already consumed by an earlier successful call stays consumed after a later
        # failed batch.
        tx_consumed = terrio.Transformer("EPSG:25832", "EPSG:31467")
        with warnings.catch_warnings():
            warnings.simplefilter("ignore", UserWarning)
            tx_consumed.transform_wkb(outside)
        with pytest.raises(terrio.InvalidDataError):
            tx_consumed.transform_wkb([outside, b""])
        with warnings.catch_warnings(record=True) as caught_after:
            warnings.simplefilter("always")
            tx_consumed.transform_wkb(inside)
        after_msgs = [str(w.message) for w in caught_after if issubclass(w.category, UserWarning)]
        assert not any("de_adv_BETA2007" in m for m in after_msgs), after_msgs
    finally:
        terrio.set_grid_search_paths(None)
        terrio.set_network_enabled(None)


def test_unsupported_iso_wkb_types_raise_unsupported_error() -> None:
    ring = struct.pack("<I", 4) + b"".join(
        struct.pack("<dd", *p) for p in [(0, 0), (1, 0), (1, 1), (0, 0)]
    )
    triangle = struct.pack("<BII", 1, 17, 1) + ring
    tin = struct.pack("<BII", 1, 16, 1) + triangle
    polyhedral = struct.pack("<BII", 1, 15, 1) + struct.pack("<BII", 1, 3, 1) + ring

    for expected, wkb in [
        ("unsupported WKB geometry type 17 (Triangle)", triangle),
        ("unsupported WKB geometry type 16 (TIN)", tin),
        ("unsupported WKB geometry type 15 (PolyhedralSurface)", polyhedral),
    ]:
        with pytest.raises(terrio.UnsupportedError, match=re.escape(expected)):
            terrio.Geometry.from_wkb(wkb)
        with pytest.raises(terrio.UnsupportedError, match=re.escape(expected)):
            terrio.Geometry.from_ewkb(wkb)
        with pytest.raises(terrio.UnsupportedError, match=re.escape(expected)):
            terrio.wkb_bounds(wkb)

    with pytest.raises(terrio.InvalidDataError):
        terrio.Geometry.from_wkb(struct.pack("<BI", 1, 999))


def test_wkb_warn_unclosed_ring_false_silences_warnings() -> None:
    import warnings

    unclosed_poly = struct.pack("<BIII", 1, 3, 1, 4) + b"".join(
        struct.pack("<dd", *p) for p in [(0, 0), (1, 0), (1, 1), (0, 1)]
    )
    unclosed_cp = terrio.Geometry.from_wkt(
        "CURVEPOLYGON (COMPOUNDCURVE ((0 0, 1 0, 1 1, 0 1)))"
    ).to_wkb()

    quiet_single_calls = [
        lambda b: terrio.Geometry.from_wkb(b, warn_unclosed_ring=False),
        lambda b: terrio.Geometry.from_ewkb(b, warn_unclosed_ring=False),
        lambda b: terrio.wkb_to_gml(b, gml_id="g1", warn_unclosed_ring=False),
        lambda b: terrio.wkb_to_geojson(b, allow_curve=True, warn_unclosed_ring=False),
        lambda b: terrio.to_multi_wkb(b, warn_unclosed_ring=False),
        lambda b: terrio.to_single_wkb(b, warn_unclosed_ring=False),
        lambda b: terrio.to_linear_wkb(b, warn_unclosed_ring=False),
        lambda b: terrio.to_curve_wkb(b, warn_unclosed_ring=False),
        lambda b: terrio.wkb_to_ewkb(b, 25832, warn_unclosed_ring=False),
        lambda b: terrio.wkb_bounds(b, warn_unclosed_ring=False),
        lambda b: terrio.is_curved_wkb(b, arcs_only=True, warn_unclosed_ring=False),
        lambda b: terrio.reproject_wkb(b, "EPSG:25832", "EPSG:25833", warn_unclosed_ring=False),
        lambda b: terrio.force_to_wkb(b, "POLYGON", warn_unclosed_ring=False),
    ]
    for fn in quiet_single_calls:
        for bad in (unclosed_poly, unclosed_cp):
            with warnings.catch_warnings(record=True) as caught:
                warnings.simplefilter("always")
                fn(bad)
            assert not [w for w in caught if issubclass(w.category, UserWarning)], caught

    quiet_batch_calls = [
        lambda items: terrio.wkb_to_gml(items, warn_unclosed_ring=False),
        lambda items: terrio.wkb_to_geojson(items, warn_unclosed_ring=False),
        lambda items: terrio.to_multi_wkb(items, warn_unclosed_ring=False),
        lambda items: terrio.to_single_wkb(items, warn_unclosed_ring=False),
        lambda items: terrio.to_linear_wkb(items, warn_unclosed_ring=False),
        lambda items: terrio.to_curve_wkb(items, warn_unclosed_ring=False),
        lambda items: terrio.wkb_to_ewkb(items, 25832, warn_unclosed_ring=False),
        lambda items: terrio.wkb_bounds(items, warn_unclosed_ring=False),
        lambda items: terrio.is_curved_wkb(items, warn_unclosed_ring=False),
        lambda items: terrio.reproject_wkb(
            items, "EPSG:25832", "EPSG:25833", warn_unclosed_ring=False
        ),
        lambda items: terrio.force_to_wkb(items, "POLYGON", warn_unclosed_ring=False),
    ]
    for fn in quiet_batch_calls:
        with warnings.catch_warnings(record=True) as caught:
            warnings.simplefilter("always")
            fn([unclosed_poly, unclosed_cp, None])
        assert not [w for w in caught if issubclass(w.category, UserWarning)], caught


def test_refused_reproject_wkb_does_not_emit_duplicate_warnings() -> None:
    import warnings

    terrio.set_network_enabled(False)
    terrio.set_grid_search_paths([])
    try:
        point = terrio.Geometry.from_wkt("POINT (565000 5935000)").to_wkb()
        with warnings.catch_warnings(record=True) as caught:
            warnings.simplefilter("always")
            with pytest.raises(terrio.CRSError, match="ONLY_BEST=YES.*de_adv_BETA2007"):
                terrio.reproject_wkb(point, "EPSG:25832", "EPSG:31467", only_best=True)
        assert not [w for w in caught if issubclass(w.category, UserWarning)], [
            str(w.message) for w in caught
        ]

        # Batch refusal also emits no warning.
        with warnings.catch_warnings(record=True) as caught:
            warnings.simplefilter("always")
            with pytest.raises(terrio.CRSError, match="ONLY_BEST=YES"):
                terrio.reproject_wkb([point], "EPSG:25832", "EPSG:31467", only_best=True)
        assert not [w for w in caught if issubclass(w.category, UserWarning)], [
            str(w.message) for w in caught
        ]

        # A line whose first vertex is outside the area of use and second vertex triggers
        # ONLY_BEST=YES missing-grid refusal must not emit an outside-area warning alongside
        # raising.
        line = terrio.Geometry.from_wkt("LINESTRING (0 0, 565000 5935000)").to_wkb()
        with warnings.catch_warnings(record=True) as caught:
            warnings.simplefilter("always")
            with pytest.raises(terrio.CRSError, match="ONLY_BEST=YES"):
                terrio.reproject_wkb(line, "EPSG:25832", "EPSG:31467", only_best=True)
        assert not [w for w in caught if issubclass(w.category, UserWarning)], [
            str(w.message) for w in caught
        ]

        # When only_best=False succeeds with a fallback, the advisory missing-grid warning
        # still fires.
        with warnings.catch_warnings(record=True) as caught:
            warnings.simplefilter("always")
            terrio.reproject_wkb(point, "EPSG:25832", "EPSG:31467", only_best=False)
        assert any("missing grid" in str(w.message) for w in caught), [
            str(w.message) for w in caught
        ]
    finally:
        terrio.set_grid_search_paths(None)
        terrio.set_network_enabled(None)
