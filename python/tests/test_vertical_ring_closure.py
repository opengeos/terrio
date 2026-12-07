"""Regressions for vertical closing edges and repeated ring vertices (#1542, #1562)."""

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


def _polygon_layer(multipolygon: bool = False, crs: str = "EPSG:3011") -> terrio.Layer:
    geometry = (
        {"type": "MultiPolygon", "coordinates": [[RING]]}
        if multipolygon
        else {"type": "Polygon", "coordinates": [RING]}
    )
    fc = {
        "type": "FeatureCollection",
        "features": [{"type": "Feature", "properties": {"id": 1}, "geometry": geometry}],
    }
    return terrio.Layer.from_geojson(fc, name="t", crs=crs)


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


DRIVER_CASES = [
    ("FlatGeobuf", "fgb", False),
    ("FlatGeobuf", "fgb", True),
    ("GPKG", "gpkg", False),
    ("GPKG", "gpkg", True),
    ("GeoJSON", "geojson", False),
    ("GeoJSON", "geojson", True),
    ("Parquet", "parquet", False),
    ("Parquet", "parquet", True),
    ("GML", "gml", False),
    ("GML", "gml", True),
    ("KML", "kml", False),
]


@pytest.mark.parametrize(("driver", "ext"), [("GPKG", "gpkg"), ("FlatGeobuf", "fgb")])
@pytest.mark.parametrize("multipolygon", [False, True])
def test_repeated_closing_vertices_are_stored_exactly(tmp_path, driver, ext, multipolygon):
    """Preserve duplicate vertices, independently inspected with GDAL/OGR.

    Args:
        tmp_path: Scratch directory for source and destination files.
        driver: Output driver name.
        ext: Output filename extension.
        multipolygon: Whether to wrap each polygon in a MultiPolygon.
    """
    ogr = pytest.importorskip("osgeo.ogr")
    a, b, c = [0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [1.0, 1.0, 0.0]
    rings = [[a, b, c, a, a], [a, b, a, a], [a, a, a], [a, b, c, c, a]]
    features = []
    for i, ring in enumerate(rings):
        # Exercise both exterior and interior rings, even for degenerate mesh faces.
        coordinates = [[ring, ring]] if multipolygon else [ring, ring]
        features.append(
            {
                "type": "Feature",
                "properties": {"id": i},
                "geometry": {
                    "type": "MultiPolygon" if multipolygon else "Polygon",
                    "coordinates": coordinates,
                },
            }
        )
    source = tmp_path / "duplicates.geojson"
    source.write_text(
        json.dumps({"type": "FeatureCollection", "features": features}), encoding="utf-8"
    )
    layer = terrio.Layer.from_geojson(json.loads(source.read_text()), name="t", crs="EPSG:3011")
    output = tmp_path / f"duplicates.{ext}"
    for mode in ("whole", "stream", "readback"):
        if mode == "whole":
            terrio.write_vector([layer], str(output), driver=driver)
        elif mode == "stream":
            terrio.convert(str(source), str(output), format=driver)
        else:
            terrio.write_vector(terrio.open_vector(str(output)).layers, str(output), driver=driver)
        ds = ogr.Open(str(output))
        assert ds is not None
        assert ds.GetLayer(0).GetFeatureCount() == len(rings)
        for feature in ds.GetLayer(0):
            expected = rings[feature.GetField("id")]
            geometry = feature.GetGeometryRef()
            polygon = geometry.GetGeometryRef(0) if multipolygon else geometry
            assert polygon.GetGeometryCount() == 2
            for index in range(2):
                ring = polygon.GetGeometryRef(index)
                assert [list(ring.GetPoint(i)) for i in range(ring.GetPointCount())] == expected, (
                    mode
                )
        ds = None
        if driver == "GPKG":
            with closing(sqlite3.connect(output)) as db:
                assert db.execute("PRAGMA integrity_check").fetchone() == ("ok",)


@pytest.mark.parametrize(("driver", "ext", "multipolygon"), DRIVER_CASES)
def test_vertical_closing_edge_round_trips_and_stores_closed_ring(
    tmp_path, driver, ext, multipolygon
):
    crs = "EPSG:4326" if driver in ("GML", "KML") else "EPSG:3011"
    layer = _polygon_layer(multipolygon=multipolygon, crs=crs)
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


@pytest.mark.parametrize("multipolygon", [False, True])
def test_vertical_closing_edge_raw_parquet_wkb(tmp_path, multipolygon):
    pq = pytest.importorskip("pyarrow.parquet")
    layer = _polygon_layer(multipolygon=multipolygon)
    path = tmp_path / "vertical.parquet"
    terrio.write_vector([layer], str(path), driver="Parquet")
    wkb = pq.read_table(path).column("geometry")[0].as_py()
    assert _decode_wkb_polygon_z_ring(wkb) == RING


@pytest.mark.parametrize(
    ("driver", "ext", "multipolygon"),
    [case for case in DRIVER_CASES if case[0] != "Parquet"],
)
def test_vertical_closing_edge_gdal_verification(tmp_path, driver, ext, multipolygon):
    ogr = pytest.importorskip("osgeo.ogr")
    crs = "EPSG:4326" if driver in ("GML", "KML") else "EPSG:3011"
    layer = _polygon_layer(multipolygon=multipolygon, crs=crs)
    path = tmp_path / f"vertical.{ext}"
    terrio.write_vector([layer], str(path), driver=driver)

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
    assert _decode_wkb_polygon_z_ring(wkb) == RING

    arrow_table = layer.to_arrow(geometry_encoding="geoarrow")
    reloaded = terrio.Layer.from_arrow(arrow_table)
    assert reloaded.to_geojson()["features"][0]["geometry"]["coordinates"][0] == RING
