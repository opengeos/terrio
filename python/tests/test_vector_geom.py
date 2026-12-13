"""Tests of the vector geometry operations (GDAL's gdal vector simplify, segmentize,
convex-hull, concave-hull, swap-xy, set-geom-type, combine and sort)."""

import json

import pytest

import terrio

LINES = {
    "type": "FeatureCollection",
    "features": [
        {
            "type": "Feature",
            "properties": {"k": "a", "v": 1},
            "geometry": {"type": "LineString", "coordinates": [[0, 0], [5, 0.1], [10, 0]]},
        },
        {
            "type": "Feature",
            "properties": {"k": "b", "v": 2},
            "geometry": {"type": "Point", "coordinates": [1, 2]},
        },
        {"type": "Feature", "properties": {"k": "a", "v": 1}, "geometry": None},
    ],
}

POINTS = {
    "type": "Feature",
    "properties": {},
    "geometry": {
        "type": "MultiPoint",
        "coordinates": [[0, 0], [10, 1], [11, 10], [1, 12], [5, 5], [5, 9], [2, 3], [8, 3]],
    },
}


def features(layer):
    """The GeoJSON features of a layer.

    Args:
        layer: The terrio Layer.

    Returns:
        The list of GeoJSON feature dicts.
    """
    return layer.to_geojson()["features"]


def test_simplify_and_segmentize():
    simple = features(terrio.simplify(LINES, 1.0))
    assert simple[0]["geometry"]["coordinates"] == [[0, 0], [10, 0]]
    assert simple[2]["geometry"] is None
    assert simple[0]["properties"] == {"k": "a", "v": 1}
    huge_coordinates = [[0, 0], [1e155, 1e155], [2e155, 0]]
    huge = {
        "type": "Feature",
        "properties": {},
        "geometry": {"type": "LineString", "coordinates": huge_coordinates},
    }
    result = features(terrio.simplify(huge, 0.3))[0]["geometry"]["coordinates"]
    # GeoJSON may serialize integral binary64 coordinates as JSON integers.
    assert [[float(value) for value in point] for point in result] == huge_coordinates
    dense = features(terrio.segmentize(LINES, 3.0))
    assert len(dense[0]["geometry"]["coordinates"]) == 5
    with pytest.raises(terrio.InvalidArgumentError):
        terrio.simplify(LINES, -1.0)


def test_hulls():
    hull = features(terrio.convex_hull(LINES))
    assert hull[0]["geometry"]["type"] == "Polygon"
    assert hull[1]["geometry"]["type"] == "Point"
    concave = features(terrio.concave_hull(POINTS, 0.0))[0]["geometry"]
    assert concave["type"] == "Polygon"
    # GEOS 3.14 gives the same 8 vertices and an area of 61.
    assert len(concave["coordinates"][0]) == 9
    # GEOS observation: ratio 0.1 leaves these two triangles disconnected.
    triangles = {
        "type": "Feature",
        "properties": {},
        "geometry": {
            "type": "MultiPolygon",
            "coordinates": [
                [[[18, -5], [15, -6], [12, -2], [18, -5]]],
                [[[8, 3], [13, 3], [10, 4], [8, 3]]],
            ],
        },
    }
    result = features(terrio.concave_hull(triangles, 0.1))[0]["geometry"]
    assert result["type"] == "MultiPolygon"
    assert len(result["coordinates"]) == 2
    assert all(len(polygon) == 1 for polygon in result["coordinates"])
    assert {frozenset(map(tuple, p[0])) for p in result["coordinates"]} == {
        frozenset(map(tuple, p[0])) for p in triangles["geometry"]["coordinates"]
    }
    pinched = {
        "type": "Feature",
        "properties": {},
        "geometry": {
            "type": "Polygon",
            "coordinates": [
                [[0, 0], [10, 0], [10, 10], [0, 10], [0, 5], [0, 0]],
                [[0, 5], [3, 3], [3, 7], [0, 5]],
            ],
        },
    }
    repaired = features(terrio.concave_hull(pinched, 0.3, tight=True, allow_holes=True))[0][
        "geometry"
    ]
    assert repaired["type"] == "Polygon"
    assert [len(ring) for ring in repaired["coordinates"]] == [6, 4]
    touching = {
        "type": "Feature",
        "properties": {},
        "geometry": {
            "type": "MultiPolygon",
            "coordinates": [
                [
                    [[0, 0], [10, 0], [10, 10], [0, 10], [0, 0]],
                    [[2, 2], [8, 1], [9, 9], [1, 8], [2, 2]],
                ],
                [[[2, 2], [4, 2], [4, 4], [2, 4], [2, 2]]],
            ],
        },
    }
    result = features(terrio.concave_hull(touching, 0.0, tight=True, allow_holes=True))[0][
        "geometry"
    ]
    assert result["type"] == "MultiPolygon"
    assert sorted(map(len, result["coordinates"])) == [1, 2]
    owner = next(polygon for polygon in result["coordinates"] if len(polygon) == 2)
    assert set(map(tuple, owner[0])) == {(0, 0), (10, 0), (10, 10), (0, 10)}
    assert len(owner[1]) == 5 and owner[1][0] == owner[1][-1]
    assert set(map(tuple, owner[1])) == {(2, 2), (8, 1), (9, 9), (1, 8)}
    with pytest.raises(terrio.InvalidArgumentError):
        terrio.concave_hull(POINTS, 2.0)


def test_swap_xy_and_set_geom_type():
    assert features(terrio.swap_xy(LINES))[1]["geometry"]["coordinates"] == [2, 1]
    multi = terrio.set_geom_type(LINES, multi=True)
    assert features(multi)[0]["geometry"]["type"] == "MultiLineString"
    assert len(features(terrio.set_geom_type(LINES, geometry_type="POINT", skip=True))) == 2
    with pytest.raises(terrio.InvalidArgumentError):
        terrio.set_geom_type(LINES, geometry_type="POINT", multi=True)
    with pytest.raises(terrio.UnsupportedError):
        terrio.set_geom_type(LINES, geometry_type="TIN")
    curved = terrio.set_geom_type(LINES, curve=True)
    assert features(curved)[0]["geometry"]["type"] == "LineString"
    assert curved.geometry_type in {"Unknown", "CompoundCurve", "MultiCurve"}


def test_combine_and_sort():
    groups = features(terrio.combine(LINES, group_by=["k"], add_extra_fields="always-identical"))
    assert [f["properties"]["k"] for f in groups] == ["a", "b"]
    assert groups[0]["properties"]["v"] == 1
    assert groups[0]["geometry"]["type"] == "GeometryCollection"
    ordered = features(terrio.sort(LINES, method="strtree"))
    assert ordered[2]["geometry"] is None
    with pytest.raises(terrio.InvalidArgumentError):
        terrio.sort(LINES, method="nope")


def test_convert_simplify(tmp_path):
    src = tmp_path / "lines.geojson"
    src.write_text(json.dumps(LINES))
    dst = tmp_path / "simple.geojson"
    terrio.convert(str(src), str(dst), simplify=1.0)
    out = json.loads(dst.read_text())["features"]
    assert out[0]["geometry"]["coordinates"] == [[0, 0], [10, 0]]


def test_curved_geometries_roundtrip_and_linearize(tmp_path):
    # 3/4 circle from (1,0) through (0,1) to (0,-1) sweeps past (-1,0)
    arc = terrio.set_geom_type("CIRCULARSTRING (1 0, 0 1, 0 -1)", multi=False)
    assert arc.geometry_type == "CircularString"
    assert arc.bounds == pytest.approx((-1.0, -1.0, 1.0, 1.0), abs=1e-9)

    gpkg = tmp_path / "arc.gpkg"
    arc.write(str(gpkg))
    reopened = terrio.open_vector(str(gpkg)).layers[0]
    assert reopened.geometry_type == "CircularString"
    assert reopened.bounds == pytest.approx((-1.0, -1.0, 1.0, 1.0), abs=1e-9)
    assert terrio.validate_gpkg(str(gpkg))["valid"]

    linear = terrio.set_geom_type(str(gpkg), linear=True)
    assert linear.geometry_type == "LineString"
    coords = features(linear)[0]["geometry"]["coordinates"]
    assert len(coords) > 40

    multi = terrio.set_geom_type(str(gpkg), multi=True)
    assert multi.geometry_type == "MultiCurve"

    # XPlanGML-style GML 3.2 Arc -> GPKG round-trip
    gml = tmp_path / "arc.gml"
    gml.write_text(
        """<?xml version="1.0" encoding="UTF-8"?>
<gml:FeatureCollection
    xmlns:gml="http://www.opengis.net/gml/3.2"
    xmlns:app="http://example.org/app"
    gml:id="fc">
  <gml:featureMember>
    <app:Parcel gml:id="f1">
      <app:geom>
        <gml:Polygon gml:id="p1" srsName="urn:ogc:def:crs:EPSG::25832" srsDimension="2">
          <gml:exterior>
            <gml:Ring>
              <gml:curveMember>
                <gml:Curve gml:id="c1">
                  <gml:segments>
                    <gml:Circle>
                      <gml:posList>500000 5700000 500010 5700010 500020 5700000</gml:posList>
                    </gml:Circle>
                  </gml:segments>
                </gml:Curve>
              </gml:curveMember>
            </gml:Ring>
          </gml:exterior>
        </gml:Polygon>
      </app:geom>
    </app:Parcel>
  </gml:featureMember>
</gml:FeatureCollection>""",
        encoding="utf-8",
    )
    out_gpkg = tmp_path / "parcel.gpkg"
    terrio.convert(str(gml), str(out_gpkg))
    parcel = terrio.open_vector(str(out_gpkg)).layers[0]
    assert parcel.geometry_type == "CurvePolygon"
    assert parcel.bounds == pytest.approx((500000.0, 5699990.0, 500020.0, 5700010.0), abs=1e-6)
    assert terrio.validate_gpkg(str(out_gpkg))["valid"]
