"""Tests for geometry-level GML 3.2 parsing/serialization (`terrio.Geometry`) and
GML write options (`COMPOUND_CURVE`, `SRSNAME_FORMAT`), cross-checked against GDAL when installed.
"""

from __future__ import annotations

import pytest

import terrio

try:
    from osgeo import ogr, osr

    ogr.UseExceptions()
    osr.UseExceptions()
    HAS_GDAL = True
except ImportError:
    HAS_GDAL = False


COMPOUND_WKT = "COMPOUNDCURVE ((0 0, 4 0), CIRCULARSTRING (4 0, 5 1, 4 2), (4 2, 0 2, 0 0))"
CURVE_POLYGON_WKT = (
    "CURVEPOLYGON ("
    "COMPOUNDCURVE ((0 0, 4 0), CIRCULARSTRING (4 0, 5 1, 4 2), (4 2, 0 2, 0 0)), "
    "(1 0.5, 2 0.5, 2 1.5, 1 1.5, 1 0.5))"
)


def test_geometry_from_wkt_wkb_and_gml_roundtrip():
    g = terrio.Geometry.from_wkt(COMPOUND_WKT)
    assert g.geometry_type == "CompoundCurve"
    assert g.is_curved is True
    assert g.is_empty is False
    assert g.has_z is False
    assert g.bounds == (0.0, 0.0, 5.0, 2.0)

    # ISO WKB round-trip
    wkb = g.to_wkb()
    assert isinstance(wkb, bytes)
    g_wkb = terrio.Geometry.from_wkb(wkb)
    assert g_wkb == g
    assert g_wkb.to_wkb() == wkb

    # Default GML 3.2 (CompositeCurve, matching GDAL)
    gml_default = g.to_gml(
        crs="EPSG:25832",
        srs_name_format="ogc_urn",
        gml_id="g1",
        namespace_decl=True,
    )
    assert gml_default.startswith(
        '<gml:CompositeCurve xmlns:gml="http://www.opengis.net/gml/3.2" '
        'srsName="urn:ogc:def:crs:EPSG::25832" gml:id="g1">'
    )
    assert terrio.Geometry.from_gml(gml_default) == g

    # Single gml:Curve with gml:segments (XPlanGML style)
    gml_curve = g.to_gml(
        crs="EPSG:25832",
        srs_name_format="ogc_urn",
        gml_id="g1",
        namespace_decl=True,
        compound_curve="curve",
    )
    assert gml_curve.startswith(
        '<gml:Curve xmlns:gml="http://www.opengis.net/gml/3.2" '
        'srsName="urn:ogc:def:crs:EPSG::25832" gml:id="g1"><gml:segments>'
    )
    assert "CompositeCurve" not in gml_curve
    assert "<gml:LineStringSegment><gml:posList>0 0 4 0</gml:posList></gml:LineStringSegment>" in (
        gml_curve
    )
    assert "<gml:ArcString><gml:posList>4 0 5 1 4 2</gml:posList></gml:ArcString>" in gml_curve
    assert terrio.Geometry.from_gml(gml_curve) == g


def test_curve_polygon_compound_curve_as_single_gml_curve():
    cp = terrio.Geometry.from_wkt(CURVE_POLYGON_WKT)
    assert cp.geometry_type == "CurvePolygon"
    assert cp.is_curved is True

    gml_curve = cp.to_gml(
        crs="EPSG:25832",
        gml_id="p1",
        namespace_decl=True,
        compound_curve="curve",
    )
    assert "CompositeCurve" not in gml_curve
    assert gml_curve.count("<gml:curveMember>") == 1
    assert '<gml:Ring><gml:curveMember><gml:Curve gml:id="p1.0"><gml:segments>' in gml_curve
    assert terrio.Geometry.from_gml(gml_curve) == cp

    # Default CompositeCurve mode emits one curveMember per segment inside Ring
    gml_default = cp.to_gml(gml_id="p1")
    assert gml_default.count("<gml:curveMember>") == 3
    assert terrio.Geometry.from_gml(gml_default) == cp


def test_srsname_formats_and_axis_order():
    pt = terrio.Geometry.from_wkt("POINT (12.24 43.56)")

    short_xml = pt.to_gml(crs="EPSG:4326", srs_name_format="short", gml_id="p1")
    assert short_xml == (
        '<gml:Point srsName="EPSG:4326" gml:id="p1"><gml:pos>12.24 43.56</gml:pos></gml:Point>'
    )
    assert terrio.Geometry.from_gml(short_xml) == pt

    urn_xml = pt.to_gml(crs="EPSG:4326", srs_name_format="ogc_urn", gml_id="p1")
    assert urn_xml == (
        '<gml:Point srsName="urn:ogc:def:crs:EPSG::4326" gml:id="p1">'
        "<gml:pos>43.56 12.24</gml:pos></gml:Point>"
    )
    assert terrio.Geometry.from_gml(urn_xml) == pt
    assert terrio.Geometry.from_gml(urn_xml, swap_coordinates="no") == terrio.Geometry.from_wkt(
        "POINT (43.56 12.24)"
    )

    url_xml = pt.to_gml(crs="EPSG:4326", srs_name_format="ogc_url")
    assert url_xml == (
        '<gml:Point srsName="http://www.opengis.net/def/crs/EPSG/0/4326">'
        "<gml:pos>43.56 12.24</gml:pos></gml:Point>"
    )
    assert terrio.Geometry.from_gml(url_xml) == pt


def test_linear_and_curve_conversion_and_errors():
    arc = terrio.Geometry.from_wkt("CIRCULARSTRING (0 0, 1 1, 2 0)")
    lin = arc.to_linear()
    assert lin.geometry_type == "LineString"
    assert lin.is_curved is False

    lin_coarse = arc.to_linear(45.0)
    assert lin_coarse.geometry_type == "LineString"

    promoted = lin.to_curve()
    assert promoted.geometry_type == "CompoundCurve"
    assert promoted.is_curved is True

    with pytest.raises(terrio.InvalidArgumentError):
        arc.to_linear(0.0)
    with pytest.raises(terrio.InvalidArgumentError):
        arc.to_gml(gml_id="")
    with pytest.raises(terrio.InvalidArgumentError):
        arc.to_gml(srs_name_format="bogus")
    with pytest.raises(terrio.InvalidArgumentError):
        arc.to_gml(compound_curve="bogus")
    with pytest.raises(terrio.InvalidDataError):
        terrio.Geometry.from_gml("<not-a-geometry/>")
    with pytest.raises(terrio.InvalidDataError):
        terrio.Geometry.from_wkb(b"\x01")
    with pytest.raises(terrio.InvalidDataError):
        terrio.Geometry.from_wkt("NOT WKT")


def test_layer_write_gml_compound_curve_and_srsname_options(tmp_path):
    xplan_xml = """<?xml version="1.0" encoding="utf-8"?>
<gml:FeatureCollection xmlns:gml="http://www.opengis.net/gml/3.2" xmlns:app="urn:test" gml:id="fc1">
  <gml:featureMember>
    <app:Plan gml:id="f1">
      <app:geom>
        <gml:Polygon srsName="EPSG:25832" gml:id="p1">
          <gml:exterior>
            <gml:Ring>
              <gml:curveMember>
                <gml:Curve gml:id="c1">
                  <gml:segments>
                    <gml:LineStringSegment>
                      <gml:posList>0 0 4 0</gml:posList>
                    </gml:LineStringSegment>
                    <gml:Arc><gml:posList>4 0 5 1 4 2</gml:posList></gml:Arc>
                    <gml:LineStringSegment>
                      <gml:posList>4 2 0 2 0 0</gml:posList>
                    </gml:LineStringSegment>
                  </gml:segments>
                </gml:Curve>
              </gml:curveMember>
            </gml:Ring>
          </gml:exterior>
        </gml:Polygon>
      </app:geom>
    </app:Plan>
  </gml:featureMember>
</gml:FeatureCollection>
"""
    src = tmp_path / "in.gml"
    src.write_text(xplan_xml, encoding="utf-8")
    layer = terrio.open_vector(str(src)).layers[0]

    # Write to bytes with COMPOUND_CURVE=CURVE and SRSNAME_FORMAT=SHORT
    opts = {"COMPOUND_CURVE": "CURVE", "SRSNAME_FORMAT": "SHORT"}
    raw = layer.to_bytes("out.gml", options=opts).decode("utf-8")
    assert "CompositeCurve" not in raw
    assert 'srsName="EPSG:25832"' in raw
    assert "<gml:LineStringSegment>" in raw
    assert "<gml:ArcString>" in raw

    # Write to disk and round-trip
    dst = tmp_path / "out.gml"
    layer.write(str(dst), options={"COMPOUND_CURVE": "CURVE", "SRSNAME_FORMAT": "OGC_URL"})
    written = dst.read_text(encoding="utf-8")
    assert "CompositeCurve" not in written
    assert 'srsName="http://www.opengis.net/def/crs/EPSG/0/25832"' in written
    reopened = terrio.open_vector(str(dst)).layers[0]
    assert reopened.to_wkb() == layer.to_wkb()


@pytest.mark.skipif(not HAS_GDAL, reason="GDAL not installed")
def test_geometry_gml_matches_gdal():
    srs = osr.SpatialReference()
    srs.ImportFromEPSG(25832)

    wkts = [
        "POINT (500000 5700000)",
        "POINT Z (500000 5700000 42.5)",
        "LINESTRING (500000 5700000, 500010 5700010)",
        "CIRCULARSTRING (500000 5700000, 500010 5700010, 500020 5700000)",
        COMPOUND_WKT,
        CURVE_POLYGON_WKT,
        "MULTICURVE ((0 0, 1 1), COMPOUNDCURVE ((1 1, 2 1), CIRCULARSTRING (2 1, 3 2, 4 1)))",
        (
            "MULTISURFACE (((0 0, 1 0, 1 1, 0 0)), "
            "CURVEPOLYGON (COMPOUNDCURVE ((0 0, 4 0), "
            "CIRCULARSTRING (4 0, 5 1, 4 2), (4 2, 0 2, 0 0))))"
        ),
    ]
    for wkt in wkts:
        g_terrio = terrio.Geometry.from_wkt(wkt)
        g_gdal = ogr.CreateGeometryFromWkt(wkt)
        g_gdal.AssignSpatialReference(srs)

        # GDAL ExportToGML -> terrio Geometry.from_gml -> ISO WKB equality
        gdal_gml = g_gdal.ExportToGML(["FORMAT=GML32", "GMLID=g1", "NAMESPACE_DECL=YES"])
        parsed_by_terrio = terrio.Geometry.from_gml(gdal_gml)
        assert parsed_by_terrio.to_wkb() == bytes(g_gdal.ExportToIsoWkb()), (
            f"GDAL->terrio mismatch for {wkt}"
        )

        # terrio to_gml (both composite_curve and curve modes) -> GDAL CreateGeometryFromGML
        for cc_mode in ("composite_curve", "curve"):
            terrio_gml = g_terrio.to_gml(
                crs="EPSG:25832",
                srs_name_format="ogc_urn",
                gml_id="g1",
                namespace_decl=True,
                compound_curve=cc_mode,
            )
            if cc_mode == "curve":
                assert "CompositeCurve" not in terrio_gml
            parsed_by_gdal = ogr.CreateGeometryFromGML(terrio_gml)
            assert parsed_by_gdal is not None, f"GDAL failed to parse {terrio_gml}"
            assert bytes(parsed_by_gdal.ExportToIsoWkb()) == g_terrio.to_wkb(), (
                f"terrio({cc_mode})->GDAL mismatch for {wkt}: {terrio_gml}"
            )


def test_geometry_empty_wkt_roundtrip_and_invalid_gml_id():
    empty_line = terrio.Geometry.from_wkt("LINESTRING EMPTY")
    assert empty_line.is_empty
    assert empty_line.to_wkt() == "LINESTRING EMPTY"
    assert (
        terrio.Geometry.from_wkt(terrio.Geometry.from_wkb(empty_line.to_wkb()).to_wkt()).to_wkt()
        == "LINESTRING EMPTY"
    )
    pt = terrio.Geometry.from_wkt("POINT (1 2)")
    for bad in ("", "1abc", "a b", "a:b", "a\x00b"):
        with pytest.raises(ValueError):
            pt.to_gml(gml_id=bad)
