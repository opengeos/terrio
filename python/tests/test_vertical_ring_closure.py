"""Regression tests for 3D rings with a vertical closing edge (issue #1542)."""

import json
import sqlite3
import struct
from contextlib import closing

import pytest

import terrio

A = [0.0, 0.0, 1.0]
B = [1.0, 1.0, 1.0]
C = [0.0, 0.0, 0.0]
RING = [A, B, C, A]


def _polygon_layer(multipolygon: bool = False) -> terrio.Layer:
    geometry = (
        {"type": "MultiPolygon", "coordinates": [[RING]]}
        if multipolygon
        else {"type": "Polygon", "coordinates": [RING]}
    )
    fc = {
        "type": "FeatureCollection",
        "features": [{"type": "Feature", "properties": {"id": 1}, "geometry": geometry}],
    }
    return terrio.Layer.from_geojson(fc, name="t", crs="EPSG:3011")


def _decode_wkb_polygon_z_ring(wkb: bytes) -> list[list[float]]:
    assert wkb[0] == 1  # little endian
    wkb_type = struct.unpack_from("<I", wkb, 1)[0]
    offset = 5
    if wkb_type == 1006:  # MultiPolygon Z
        n_polys = struct.unpack_from("<I", wkb, offset)[0]
        assert n_polys == 1
        offset += 4
        assert wkb[offset] == 1
        wkb_type = struct.unpack_from("<I", wkb, offset + 1)[0]
        offset += 5
    assert wkb_type == 1003  # Polygon Z
    n_rings = struct.unpack_from("<I", wkb, offset)[0]
    assert n_rings == 1
    offset += 4
    n_pts = struct.unpack_from("<I", wkb, offset)[0]
    offset += 4
    return [list(struct.unpack_from("<3d", wkb, offset + i * 24)) for i in range(n_pts)]


def _decode_gpkg_polygon_z_ring(blob: bytes) -> list[list[float]]:
    assert blob[:2] == b"GP"
    env_code = (blob[3] >> 1) & 0x07
    env_bytes = {0: 0, 1: 32, 2: 48, 3: 48, 4: 64}[env_code]
    return _decode_wkb_polygon_z_ring(blob[8 + env_bytes :])


@pytest.mark.parametrize("multipolygon", [False, True])
@pytest.mark.parametrize(
    ("driver", "ext"),
    [
        ("FlatGeobuf", "fgb"),
        ("GPKG", "gpkg"),
        ("GeoJSON", "geojson"),
        ("Parquet", "parquet"),
        ("GML", "gml"),
        ("KML", "kml"),
    ],
)
def test_vertical_closing_edge_round_trips_and_stores_closed_ring(
    tmp_path, multipolygon, driver, ext
):
    if driver == "KML" and multipolygon:
        # KML writes MultiPolygon as MultiGeometry; tested via single Polygon here.
        return
    layer = _polygon_layer(multipolygon=multipolygon)
    if driver in ("GML", "KML"):
        layer = terrio.Layer.from_geojson(
            {
                "type": "FeatureCollection",
                "features": [
                    {
                        "type": "Feature",
                        "properties": {"id": 1},
                        "geometry": {
                            "type": "MultiPolygon" if multipolygon else "Polygon",
                            "coordinates": [[RING]] if multipolygon else [RING],
                        },
                    }
                ],
            },
            name="t",
            crs="EPSG:4326",
        )
    path = tmp_path / f"vertical.{ext}"
    terrio.write_vector([layer], str(path), driver=driver)

    reopened = terrio.open_vector(str(path))[0].to_geojson()
    coords = reopened["features"][0]["geometry"]["coordinates"]
    got = coords[0][0] if multipolygon else coords[0]
    assert got == RING

    # Verify the raw stored geometry directly (not only Terrio readback).
    if driver == "GPKG":
        with closing(sqlite3.connect(path)) as db:
            blob = db.execute("SELECT geom FROM t").fetchone()[0]
        assert _decode_gpkg_polygon_z_ring(blob) == RING
    elif driver == "GeoJSON":
        raw = json.loads(path.read_text(encoding="utf-8"))
        raw_coords = raw["features"][0]["geometry"]["coordinates"]
        raw_ring = raw_coords[0][0] if multipolygon else raw_coords[0]
        assert raw_ring == RING
    elif driver == "Parquet":
        try:
            import pyarrow.parquet as pq
        except ImportError:
            pq = None
        if pq is not None:
            wkb = pq.read_table(path).column("geometry")[0].as_py()
            assert _decode_wkb_polygon_z_ring(wkb) == RING

    # If GDAL is installed in the test environment, independently verify the raw file.
    try:
        from osgeo import ogr
    except ImportError:
        ogr = None
    if ogr is not None and driver in ("FlatGeobuf", "GPKG", "GeoJSON", "GML", "KML"):
        ds = ogr.Open(str(path))
        assert ds is not None
        gdal_layer = ds.GetLayer(0)
        feat = gdal_layer.GetNextFeature()
        geom = feat.GetGeometryRef()
        ring = geom.GetGeometryRef(0).GetGeometryRef(0) if multipolygon else geom.GetGeometryRef(0)
        gdal_pts = [list(ring.GetPoint(i)) for i in range(ring.GetPointCount())]
        assert gdal_pts == RING
        ds = None


def test_pyogrio_wkb_and_geoarrow_keep_vertical_closing_vertex(tmp_path):
    layer = _polygon_layer(multipolygon=False)
    path = tmp_path / "vertical.fgb"
    terrio.write_vector([layer], str(path), driver="FlatGeobuf")

    raw = terrio._terrio.pyogrio_read(str(path))
    wkb = bytes(raw["wkb"][0])
    assert wkb[0] == 1
    assert struct.unpack_from("<I", wkb, 1)[0] == 1003
    assert struct.unpack_from("<I", wkb, 5)[0] == 1
    n_pts = struct.unpack_from("<I", wkb, 9)[0]
    pts = [list(struct.unpack_from("<3d", wkb, 13 + i * 24)) for i in range(n_pts)]
    assert pts == RING

    arrow_table = layer.to_arrow(geometry_encoding="geoarrow")
    reloaded = terrio.Layer.from_arrow(arrow_table)
    assert reloaded.to_geojson()["features"][0]["geometry"]["coordinates"][0] == RING
