"""Shapefile MultiPatch (shape type 31) read, conversion, spatial filter and GDAL parity tests.

Regression tests for #1619.
"""

from __future__ import annotations

import json
import struct
import warnings
import zipfile
from pathlib import Path

import pytest

import terrio
import terrio.pyogrio as tpg

SHP_MULTIPATCH = 31
PART_TRIANGLE_STRIP = 0
PART_TRIANGLE_FAN = 1
PART_OUTER_RING = 2
PART_INNER_RING = 3
PART_FIRST_RING = 4
PART_RING = 5


def _shp_header(
    shape_type: int, words: int, bbox=(0.0, 0.0, 10.0, 10.0, 0.0, 10.0, 0.0, 0.0)
) -> bytes:
    return (
        struct.pack(">7i", 9994, 0, 0, 0, 0, 0, words)
        + struct.pack("<2i", 1000, shape_type)
        + struct.pack("<8d", *bbox)
    )


def _write_layer(directory: Path, name: str, shape_type: int, contents: list[bytes]) -> Path:
    records, index, offset = b"", b"", 50
    for number, content in enumerate(contents, 1):
        records += struct.pack(">2i", number, len(content) // 2) + content
        index += struct.pack(">2i", offset, len(content) // 2)
        offset += 4 + len(content) // 2
    (directory / f"{name}.shp").write_bytes(
        _shp_header(shape_type, 50 + len(records) // 2) + records
    )
    (directory / f"{name}.shx").write_bytes(_shp_header(shape_type, 50 + len(index) // 2) + index)
    dbf = struct.pack("<4BIHH", 3, 126, 1, 1, len(contents), 65, 5) + bytes(20)
    dbf += b"id".ljust(11, b"\0") + b"N" + bytes(4) + bytes([4, 0]) + bytes(14) + b"\r"
    dbf += b"".join(b" " + str(i).rjust(4).encode() for i in range(1, len(contents) + 1)) + b"\x1a"
    (directory / f"{name}.dbf").write_bytes(dbf)
    return directory / f"{name}.shp"


def _multipatch_record(
    parts: list[tuple[int, list[tuple[float, float, float]]]],
    m_values: list[float] | None = None,
) -> bytes:
    starts: list[int] = []
    part_types: list[int] = []
    pts: list[tuple[float, float]] = []
    zs: list[float] = []
    for part_type, coords in parts:
        starts.append(len(pts))
        part_types.append(part_type)
        for x, y, z in coords:
            pts.append((x, y))
            zs.append(z)
    xs = [p[0] for p in pts] or [0.0]
    ys = [p[1] for p in pts] or [0.0]
    content = struct.pack(
        "<i4d2i",
        SHP_MULTIPATCH,
        min(xs),
        min(ys),
        max(xs),
        max(ys),
        len(parts),
        len(pts),
    )
    content += b"".join(struct.pack("<i", s) for s in starts)
    content += b"".join(struct.pack("<i", t) for t in part_types)
    content += b"".join(struct.pack("<2d", *p) for p in pts)
    content += struct.pack("<2d", min(zs) if zs else 0.0, max(zs) if zs else 0.0)
    content += b"".join(struct.pack("<d", z) for z in zs)
    if m_values is not None:
        valid_m = [m for m in m_values if m > -1e38]
        mmin, mmax = (min(valid_m), max(valid_m)) if valid_m else (0.0, 0.0)
        content += struct.pack("<2d", mmin, mmax)
        content += b"".join(struct.pack("<d", m) for m in m_values)
    return content


def _multipolygon_rings_xyz(geom_json: dict) -> list[list[list[tuple[float, float, float]]]]:
    assert geom_json["type"] == "MultiPolygon"
    return [
        [[tuple(coord[:3]) for coord in ring] for ring in poly] for poly in geom_json["coordinates"]
    ]


def test_issue_1619_reproduction(tmp_path):
    """Exact scenario from #1619: outer ring, triangle strip, and triangle fan with Z."""
    ring = [(0, 0, 1), (0, 1, 1), (1, 1, 1), (1, 0, 1), (0, 0, 1)]
    quad = [(0, 0, 1), (1, 0, 1), (0, 1, 1), (1, 1, 1)]
    fan = [(0, 0, 1), (1, 0, 1), (1, 1, 1), (0, 1, 1)]
    shp = _write_layer(
        tmp_path,
        "multipatch",
        SHP_MULTIPATCH,
        [
            _multipatch_record([(PART_OUTER_RING, ring)]),
            _multipatch_record([(PART_TRIANGLE_STRIP, quad)]),
            _multipatch_record([(PART_TRIANGLE_FAN, fan)]),
        ],
    )

    with warnings.catch_warnings(record=True) as caught:
        warnings.simplefilter("always")
        layer = terrio.open_vector(str(shp)).layers[0]
        wkb = layer.to_wkb()

    assert len(caught) == 0
    assert layer.geometry_type == "MultiPolygon Z"
    assert layer.columns()["id"] == [1, 2, 3]
    assert layer.bounds == (0.0, 0.0, 1.0, 1.0)
    assert len(wkb) == 3
    for g in wkb:
        assert g is not None
        assert struct.unpack_from("<I", g, 1)[0] == 1006  # ISO WKB MultiPolygon Z

    # Conversion to GeoJSON preserves all 3D polygons and triangles.
    geojson_out = tmp_path / "multipatch.geojson"
    terrio.convert(str(shp), str(geojson_out))
    features = json.loads(geojson_out.read_text())["features"]
    assert [f["geometry"]["type"] for f in features] == [
        "MultiPolygon",
        "MultiPolygon",
        "MultiPolygon",
    ]
    assert len(features[0]["geometry"]["coordinates"]) == 1  # outer ring
    assert len(features[1]["geometry"]["coordinates"]) == 2  # 4-pt triangle strip -> 2 triangles
    assert len(features[2]["geometry"]["coordinates"]) == 2  # 4-pt triangle fan -> 2 triangles

    # Conversion to GeoPackage and FlatGeobuf preserves geometry type, Z, and counts.
    for ext in ("gpkg", "fgb"):
        out = tmp_path / f"multipatch.{ext}"
        terrio.convert(str(shp), str(out))
        rt = terrio.open_vector(str(out)).layers[0]
        assert rt.geometry_type == "MultiPolygon Z"
        assert len(rt) == 3
        assert rt.bounds == (0.0, 0.0, 1.0, 1.0)


def test_multipatch_all_part_types_and_measures(tmp_path):
    """Covers OuterRing+InnerRing, TriangleStrip, TriangleFan, FirstRing+Ring, mixed, and M."""
    cw_outer = [(0, 0, 1), (0, 4, 1), (4, 4, 1), (4, 0, 1), (0, 0, 1)]
    ccw_hole = [(1, 1, 1), (3, 1, 1), (3, 3, 1), (1, 3, 1), (1, 1, 1)]
    cw_outer2 = [(6, 0, 2), (6, 4, 2), (10, 4, 2), (10, 0, 2), (6, 0, 2)]
    strip5 = [(0, 0, 1), (1, 0, 2), (0, 1, 3), (1, 1, 4), (2, 0, 5)]
    fan4 = [(0, 0, 1), (1, 0, 2), (1, 1, 3), (0, 1, 4)]

    shp = _write_layer(
        tmp_path,
        "parts",
        SHP_MULTIPATCH,
        [
            _multipatch_record([(PART_OUTER_RING, cw_outer), (PART_INNER_RING, ccw_hole)]),
            _multipatch_record([(PART_TRIANGLE_STRIP, strip5)]),
            _multipatch_record([(PART_TRIANGLE_FAN, fan4)]),
            _multipatch_record(
                [(PART_FIRST_RING, cw_outer), (PART_RING, ccw_hole), (PART_FIRST_RING, cw_outer2)]
            ),
            _multipatch_record(
                [
                    (PART_OUTER_RING, cw_outer),
                    (PART_INNER_RING, ccw_hole),
                    (PART_TRIANGLE_STRIP, strip5[:4]),
                    (PART_TRIANGLE_FAN, fan4),
                ]
            ),
        ],
    )

    geojson_out = tmp_path / "parts.geojson"
    terrio.convert(str(shp), str(geojson_out))
    features = json.loads(geojson_out.read_text())["features"]

    # Feature 0: OuterRing + InnerRing -> 1 polygon with 1 hole
    f0 = features[0]["geometry"]["coordinates"]
    assert len(f0) == 1 and len(f0[0]) == 2

    # Feature 1: 5-pt TriangleStrip -> 3 triangles
    f1 = features[1]["geometry"]["coordinates"]
    assert len(f1) == 3
    assert [pt[2] for pt in f1[0][0]] == [1.0, 2.0, 3.0, 1.0]
    assert [pt[2] for pt in f1[1][0]] == [2.0, 3.0, 4.0, 2.0]
    assert [pt[2] for pt in f1[2][0]] == [3.0, 4.0, 5.0, 3.0]

    # Feature 2: 4-pt TriangleFan -> 2 triangles
    f2 = features[2]["geometry"]["coordinates"]
    assert len(f2) == 2
    assert [pt[2] for pt in f2[0][0]] == [1.0, 2.0, 3.0, 1.0]
    assert [pt[2] for pt in f2[1][0]] == [1.0, 3.0, 4.0, 1.0]

    # Feature 3: FirstRing + Ring + FirstRing -> 2 polygons (first has 1 hole, second has 0 holes)
    f3 = features[3]["geometry"]["coordinates"]
    assert len(f3) == 2
    assert len(f3[0]) == 2
    assert len(f3[1]) == 1

    # Feature 4: Mixed (1 polygon with hole + 2 strip tris + 2 fan tris = 5 polygons)
    f4 = features[4]["geometry"]["coordinates"]
    assert len(f4) == 5
    assert len(f4[0]) == 2

    # With M values (valid M -> MultiPolygon ZM; nodata M <= -1e38 -> MultiPolygon Z)
    shp_zm = _write_layer(
        tmp_path,
        "with_m",
        SHP_MULTIPATCH,
        [
            _multipatch_record(
                [(PART_OUTER_RING, cw_outer)], m_values=[10.0, 20.0, 30.0, 40.0, 10.0]
            )
        ],
    )
    lyr_zm = terrio.open_vector(str(shp_zm)).layers[0]
    assert lyr_zm.geometry_type == "MultiPolygon ZM"
    wkb_zm = lyr_zm.to_wkb()[0]
    assert struct.unpack_from("<I", wkb_zm, 1)[0] == 3006  # ISO WKB MultiPolygon ZM

    shp_nodata_m = _write_layer(
        tmp_path,
        "nodata_m",
        SHP_MULTIPATCH,
        [_multipatch_record([(PART_OUTER_RING, cw_outer)], m_values=[-1e39] * 5)],
    )
    lyr_z = terrio.open_vector(str(shp_nodata_m)).layers[0]
    assert lyr_z.geometry_type == "MultiPolygon Z"
    wkb_z = lyr_z.to_wkb()[0]
    assert struct.unpack_from("<I", wkb_z, 1)[0] == 1006  # ISO WKB MultiPolygon Z


def test_multipatch_spatial_filter_stream_pyogrio_and_zip(tmp_path):
    """Spatial filter, streaming, pyogrio read_info, and ZIP bytes read agree on MultiPatch."""
    r1 = _multipatch_record(
        [(PART_OUTER_RING, [(0, 0, 1), (0, 1, 1), (1, 1, 1), (1, 0, 1), (0, 0, 1)])]
    )
    r2 = _multipatch_record(
        [(PART_TRIANGLE_STRIP, [(10, 10, 1), (11, 10, 2), (10, 11, 3), (11, 11, 4)])]
    )
    r3 = _multipatch_record(
        [(PART_TRIANGLE_FAN, [(20, 20, 1), (21, 20, 2), (21, 21, 3), (20, 21, 4)])]
    )
    shp = _write_layer(tmp_path, "spat", SHP_MULTIPATCH, [r1, r2, r3])

    bbox = (9.5, 9.5, 11.5, 11.5)
    eager = terrio.open_vector(str(shp), bbox=bbox).layers[0]
    assert eager.geometry_type == "MultiPolygon Z"
    assert eager.columns()["id"] == [2]
    assert eager.bounds == (10.0, 10.0, 11.0, 11.0)

    streamed = terrio.open_stream(str(shp), bbox=bbox).read_all()
    assert streamed.columns()["id"] == [2]
    assert streamed.to_wkb() == eager.to_wkb()

    info = tpg.read_info(str(shp))
    assert info["geometry_type"] == "MultiPolygon Z"
    assert info["features"] == 3
    assert info["total_bounds"] == (0.0, 0.0, 21.0, 21.0)

    archive = tmp_path / "spat.zip"
    with zipfile.ZipFile(archive, "w") as zf:
        for ext in ("shp", "shx", "dbf"):
            zf.write(tmp_path / f"spat.{ext}", f"spat.{ext}")
    archived = terrio.open_bytes(archive.read_bytes(), "spat.zip").layers[0]
    assert archived.geometry_type == "MultiPolygon Z"
    assert len(archived) == 3
    assert archived.bounds == (0.0, 0.0, 21.0, 21.0)


def test_multipatch_matches_gdal_ogr(tmp_path):
    """Compare decoded MultiPatch rings and triangles against live GDAL/OGR."""
    ogr = pytest.importorskip("osgeo.ogr")

    cw_outer = [(0.0, 0.0, 1.0), (0.0, 4.0, 1.0), (4.0, 4.0, 1.0), (4.0, 0.0, 1.0), (0.0, 0.0, 1.0)]
    ccw_hole = [(1.0, 1.0, 1.0), (3.0, 1.0, 1.0), (3.0, 3.0, 1.0), (1.0, 3.0, 1.0), (1.0, 1.0, 1.0)]
    wall = [(0.0, 0.0, 0.0), (4.0, 0.0, 0.0), (4.0, 0.0, 4.0), (0.0, 0.0, 4.0), (0.0, 0.0, 0.0)]
    window = [(1.0, 0.0, 1.0), (3.0, 0.0, 1.0), (3.0, 0.0, 3.0), (1.0, 0.0, 3.0), (1.0, 0.0, 1.0)]
    strip5 = [(0.0, 0.0, 1.0), (1.0, 0.0, 2.0), (0.0, 1.0, 3.0), (1.0, 1.0, 4.0), (2.0, 0.0, 5.0)]
    fan4 = [(0.0, 0.0, 1.0), (1.0, 0.0, 2.0), (1.0, 1.0, 3.0), (0.0, 1.0, 4.0)]

    cases = [
        ("outer", [(PART_OUTER_RING, cw_outer)], True),
        ("outer_inner", [(PART_OUTER_RING, cw_outer), (PART_INNER_RING, ccw_hole)], True),
        ("wall_window", [(PART_OUTER_RING, wall), (PART_INNER_RING, window)], True),
        ("strip5", [(PART_TRIANGLE_STRIP, strip5)], True),
        ("fan4", [(PART_TRIANGLE_FAN, fan4)], True),
        ("first_ring_hole", [(PART_FIRST_RING, cw_outer), (PART_RING, ccw_hole)], True),
        (
            "outer_plus_unknown",
            [(PART_OUTER_RING, cw_outer), (7, strip5[:3])],
            True,
        ),
        (
            "mixed",
            [
                (PART_OUTER_RING, cw_outer),
                (PART_INNER_RING, ccw_hole),
                (PART_TRIANGLE_STRIP, strip5[:4]),
                (PART_TRIANGLE_FAN, fan4),
            ],
            # GDAL places TINs before ring polygons in ForceToMultiPolygon;
            # terrio preserves record part order.
            False,
        ),
    ]

    with ogr.ExceptionMgr():
        for name, parts, exact_order in cases:
            shp = _write_layer(
                tmp_path, f"gdal_{name}", SHP_MULTIPATCH, [_multipatch_record(parts)]
            )

            # GDAL reference flattened to MultiPolygon Z
            ds = ogr.Open(str(shp))
            feat = ds.GetLayer(0).GetNextFeature()
            gdal_mp = ogr.ForceToMultiPolygon(feat.GetGeometryRef().Clone())
            gdal_polys = _multipolygon_rings_xyz(json.loads(gdal_mp.ExportToJson()))

            # Terrio output (preserve original ring winding by checking via WKB -> OGR)
            wkb = terrio.open_vector(str(shp)).layers[0].to_wkb()[0]
            terrio_geom = ogr.CreateGeometryFromWkb(wkb)
            terrio_polys = _multipolygon_rings_xyz(json.loads(terrio_geom.ExportToJson()))

            if exact_order:
                assert terrio_polys == gdal_polys, f"mismatch for {name}"
            else:
                assert sorted(terrio_polys) == sorted(gdal_polys), (
                    f"polygon set mismatch for {name}"
                )


def test_multipatch_ogr_authored_matches_gdal(tmp_path):
    """Compare Terrio against GDAL/OGR on OGR-authored MultiPatch (shape type 31) shapefiles."""
    ogr = pytest.importorskip("osgeo.ogr")

    cases = [
        (
            "polyhedral_building",
            ogr.wkbPolyhedralSurfaceZ,
            [
                "POLYHEDRALSURFACE Z ("
                "((0 0 0,0 4 0,4 4 0,4 0 0,0 0 0)),"
                "((0 0 0,4 0 0,4 0 4,0 0 4,0 0 0),(1 0 1,3 0 1,3 0 3,1 0 3,1 0 1)),"
                "((0 0 4,4 0 4,4 4 4,0 4 4,0 0 4))"
                ")"
            ],
        ),
        (
            "tin_strip",
            ogr.wkbTINZ,
            [
                "TIN Z ("
                "((0 0 1,1 0 2,0 1 3,0 0 1)),"
                "((1 0 2,0 1 3,1 1 4,1 0 2)),"
                "((0 1 3,1 1 4,2 0 5,0 1 3))"
                ")"
            ],
        ),
    ]

    with ogr.ExceptionMgr():
        drv = ogr.GetDriverByName("ESRI Shapefile")
        for name, geom_type, wkts in cases:
            shp = tmp_path / f"ogr_authored_{name}.shp"
            ds = drv.CreateDataSource(str(shp))
            lyr = ds.CreateLayer(name, geom_type=geom_type)
            for wkt in wkts:
                feat = ogr.Feature(lyr.GetLayerDefn())
                feat.SetGeometry(ogr.CreateGeometryFromWkt(wkt))
                lyr.CreateFeature(feat)
            ds = None

            # Confirm OGR actually wrote a MultiPatch (shape type 31) shapefile.
            assert struct.unpack_from("<i", shp.read_bytes(), 32)[0] == SHP_MULTIPATCH

            ref_ds = ogr.Open(str(shp))
            ref_lyr = ref_ds.GetLayer(0)
            ref_polys_list = []
            for feat in ref_lyr:
                gdal_mp = ogr.ForceToMultiPolygon(feat.GetGeometryRef().Clone())
                ref_polys_list.append(_multipolygon_rings_xyz(json.loads(gdal_mp.ExportToJson())))
            ref_ds = None

            terrio_lyr = terrio.open_vector(str(shp)).layers[0]
            assert terrio_lyr.geometry_type == "MultiPolygon Z"
            wkbs = terrio_lyr.to_wkb()
            assert len(wkbs) == len(ref_polys_list)
            for wkb, gdal_polys in zip(wkbs, ref_polys_list, strict=True):
                terrio_geom = ogr.CreateGeometryFromWkb(wkb)
                terrio_polys = _multipolygon_rings_xyz(json.loads(terrio_geom.ExportToJson()))
                assert terrio_polys == gdal_polys, f"OGR-authored mismatch for {name}"


def test_multipatch_arrow_geopandas_and_shapefile_roundtrip(tmp_path):
    """MultiPatch converts cleanly to Arrow, GeoPandas, and PolygonZ Shapefile with Z intact."""
    ring = [(0.0, 0.0, 2.5), (0.0, 1.0, 2.5), (1.0, 1.0, 2.5), (1.0, 0.0, 2.5), (0.0, 0.0, 2.5)]
    quad = [(0.0, 0.0, 1.0), (1.0, 0.0, 2.0), (0.0, 1.0, 3.0), (1.0, 1.0, 4.0)]
    shp = _write_layer(
        tmp_path,
        "export",
        SHP_MULTIPATCH,
        [
            _multipatch_record([(PART_OUTER_RING, ring)]),
            _multipatch_record([(PART_TRIANGLE_STRIP, quad)]),
        ],
    )

    # Shapefile conversion writes PolygonZ records with all polygons and Z coordinates.
    out_shp = tmp_path / "out_polyz.shp"
    terrio.convert(str(shp), str(out_shp))
    rt = terrio.open_vector(str(out_shp)).layers[0]
    assert rt.geometry_type == "Polygon Z"
    assert len(rt) == 2
    assert rt.bounds == (0.0, 0.0, 1.0, 1.0)

    # Arrow table preserves 3D WKB geometries.
    pa = pytest.importorskip("pyarrow")
    table = pa.table(terrio.open_vector(str(shp)).layers[0].to_arrow())
    assert table.num_rows == 2
    assert "geometry" in table.column_names

    # GeoPandas DataFrame via pyogrio preserves 3D MultiPolygon geometries with Z.
    pytest.importorskip("geopandas")
    gdf = tpg.read_dataframe(str(shp))
    assert len(gdf) == 2
    assert all(g.has_z for g in gdf.geometry)
    assert all(g.geom_type == "MultiPolygon" for g in gdf.geometry)
    assert len(gdf.geometry.iloc[0].geoms) == 1
    assert len(gdf.geometry.iloc[1].geoms) == 2
