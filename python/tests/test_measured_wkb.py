"""Regression tests for measured (M and ZM) ISO WKB exports and geometry_type names."""

import sqlite3
import struct

import pytest

import terrio

DIMS = {0: "", 1: " Z", 2: " M", 3: " ZM"}
NAMES = {
    1: "POINT",
    2: "LINESTRING",
    3: "POLYGON",
    4: "MULTIPOINT",
    5: "MULTILINESTRING",
    6: "MULTIPOLYGON",
    7: "GEOMETRYCOLLECTION",
}


def _wkb_to_wkt(b: bytes, pos: int = 0) -> tuple[str, int]:
    """Little-endian ISO WKB to ISO WKT, with the byte position after it."""
    assert b[pos] == 1
    code = struct.unpack_from("<I", b, pos + 1)[0]
    base, dim = code % 1000, code // 1000
    n = 2 + (dim in (1, 3)) + (dim in (2, 3))
    pos += 5

    def points(p: int, count: int) -> tuple[str, int]:
        pts = [struct.unpack_from(f"<{n}d", b, p + 8 * n * i) for i in range(count)]
        return ", ".join(" ".join(f"{v:g}" for v in pt) for pt in pts), p + 8 * n * count

    if base == 1:
        text, pos = points(pos, 1)
        return f"POINT{DIMS[dim]} ({text})", pos
    count = struct.unpack_from("<I", b, pos)[0]
    pos += 4
    if count == 0:
        return f"{NAMES[base]}{DIMS[dim]} EMPTY", pos
    if base == 2:
        text, pos = points(pos, count)
        return f"LINESTRING{DIMS[dim]} ({text})", pos
    parts = []
    for _ in range(count):
        if base == 3:
            k = struct.unpack_from("<I", b, pos)[0]
            text, pos = points(pos + 4, k)
            parts.append(f"({text})")
        elif base == 7:
            text, pos = _wkb_to_wkt(b, pos)
            parts.append(text)
        else:
            text, pos = _wkb_to_wkt(b, pos)
            text = text[text.index("(") + 1 : -1]
            parts.append(f"({text})")
    return f"{NAMES[base]}{DIMS[dim]} ({', '.join(parts)})", pos


def _gpkg_wkb(path) -> bytes:
    """ISO WKB of the first geometry in a GeoPackage, stripped of its GP header."""
    with sqlite3.connect(path) as db:
        table, column = db.execute(
            "SELECT table_name, column_name FROM gpkg_geometry_columns"
        ).fetchone()
        blob = db.execute(f'SELECT "{column}" FROM "{table}"').fetchone()[0]
    envelope = {0: 0, 1: 32, 2: 48, 3: 48, 4: 64}[(blob[3] >> 1) & 7]
    return blob[8 + envelope :]


def _write_shapefile(directory, name: str, shape_type: int, content: bytes):
    header = struct.pack(">7i", 9994, 0, 0, 0, 0, 0, 50 + 4 + len(content) // 2) + struct.pack(
        "<2i8d", 1000, shape_type, 0, 0, 2, 3, 0, 9, 0, 9
    )
    shp = directory / f"{name}.shp"
    shp.write_bytes(header + struct.pack(">2i", 1, len(content) // 2) + content)
    (directory / f"{name}.shx").write_bytes(
        header[:24]
        + struct.pack(">i", 54)
        + header[28:]
        + struct.pack(">2i", 50, len(content) // 2)
    )
    (directory / f"{name}.dbf").write_bytes(
        struct.pack("<4BIHH", 3, 126, 1, 1, 1, 65, 5)
        + bytes(20)
        + b"id".ljust(11, b"\0")
        + b"N"
        + bytes(4)
        + bytes([4, 0])
        + bytes(14)
        + b"\r"
        + b"    1"
        + b"\x1a"
    )
    return shp


def _doubles(values) -> bytes:
    return b"".join(struct.pack("<d", v) for v in values)


def _multi(shape_type: int, xy, z=None, m=None, parts: bool = True) -> bytes:
    xs, ys = [p[0] for p in xy], [p[1] for p in xy]
    content = struct.pack("<i4d", shape_type, min(xs), min(ys), max(xs), max(ys))
    content += (
        struct.pack("<2i", 1, len(xy)) + struct.pack("<i", 0)
        if parts
        else struct.pack("<i", len(xy))
    )
    content += _doubles(v for p in xy for v in p)
    for values in (z, m):
        if values is not None:
            content += _doubles([min(values), max(values)] + values)
    return content


_LINE = [(0, 0), (1, 1)]
_RING = [(0, 0), (0, 1), (1, 0), (0, 0)]

MEASURED_SHAPEFILE_CASES = [
    ("PointM", 21, struct.pack("<i3d", 21, 1, 2, 7), "Point M", "POINT M (1 2 7)"),
    (
        "MultiPointM",
        28,
        _multi(28, [(1, 2), (2, 3)], m=[5, 6], parts=False),
        "MultiPoint M",
        "MULTIPOINT M ((1 2 5), (2 3 6))",
    ),
    (
        "PolyLineM",
        23,
        _multi(23, _LINE, m=[9, 8]),
        "LineString M",
        "LINESTRING M (0 0 9, 1 1 8)",
    ),
    (
        "PolygonM",
        25,
        _multi(25, _RING, m=[1, 2, 3, 1]),
        "Polygon M",
        "POLYGON M ((0 0 1, 0 1 2, 1 0 3, 0 0 1))",
    ),
    (
        "PointZM",
        11,
        struct.pack("<i4d", 11, 1, 2, 3, 7),
        "Point ZM",
        "POINT ZM (1 2 3 7)",
    ),
    (
        "MultiPointZM",
        18,
        _multi(18, [(1, 2), (2, 3)], z=[3, 4], m=[5, 6], parts=False),
        "MultiPoint ZM",
        "MULTIPOINT ZM ((1 2 3 5), (2 3 4 6))",
    ),
    (
        "PolyLineZM",
        13,
        _multi(13, _LINE, z=[1, 2], m=[9, 8]),
        "LineString ZM",
        "LINESTRING ZM (0 0 1 9, 1 1 2 8)",
    ),
    (
        "PolygonZM",
        15,
        _multi(15, _RING, z=[5, 5, 5, 5], m=[1, 2, 3, 1]),
        "Polygon ZM",
        "POLYGON ZM ((0 0 5 1, 0 1 5 2, 1 0 5 3, 0 0 5 1))",
    ),
]


def _arrow_wkb_list(pa, arrow_source):
    """Reads the WKB binary column from an Arrow table/stream source without extension wrapping."""
    try:
        pa.unregister_extension_type("geoarrow.wkb")
    except KeyError:
        pass
    if isinstance(arrow_source, terrio.FeatureStream):
        table = pa.RecordBatchReader.from_stream(arrow_source).read_all()
    else:
        table = pa.table(arrow_source)
    return table.column("geometry").to_pylist()


def _shapely_supports_measured_wkb(shapely) -> bool:
    """Measured WKB/WKT and `has_m` require Shapely 2.1+ with GEOS 3.12+."""
    parts = []
    for token in shapely.__version__.split(".")[:2]:
        digits = "".join(ch for ch in token if ch.isdigit())
        parts.append(int(digits) if digits else 0)
    return tuple(parts) >= (2, 1) and shapely.geos_version >= (3, 12, 0)


@pytest.mark.parametrize(
    ("label", "shape_type", "content", "expected_type", "expected_wkt"),
    MEASURED_SHAPEFILE_CASES,
)
def test_measured_shapefile_wkb_exports_and_gpkg_round_trip(
    tmp_path, label, shape_type, content, expected_type, expected_wkt
):
    shp = _write_shapefile(tmp_path, label, shape_type, content)
    layer = terrio.open_vector(str(shp)).layers[0]
    assert layer.geometry_type == expected_type

    wkb = layer.to_wkb()[0]
    assert _wkb_to_wkt(wkb)[0] == expected_wkt

    stream_layer = terrio.open_stream(str(shp)).read_all()
    assert stream_layer.geometry_type == expected_type
    assert stream_layer.to_wkb()[0] == wkb

    gpkg = tmp_path / f"{label}.gpkg"
    layer.write(str(gpkg))
    assert _gpkg_wkb(gpkg) == wkb

    reopened = terrio.open_vector(str(gpkg)).layers[0]
    assert reopened.geometry_type == expected_type
    assert reopened.to_wkb()[0] == wkb
    assert terrio.open_stream(str(gpkg)).read_all().to_wkb()[0] == wkb
    assert terrio.info(str(gpkg))["layers"][0]["geometry_type"] == expected_type


@pytest.mark.parametrize(
    ("label", "shape_type", "content", "expected_type", "expected_wkt"),
    MEASURED_SHAPEFILE_CASES,
)
def test_measured_shapefile_arrow_and_geopandas(
    tmp_path, label, shape_type, content, expected_type, expected_wkt
):
    pa = pytest.importorskip("pyarrow")

    shp = _write_shapefile(tmp_path, label, shape_type, content)
    layer = terrio.open_vector(str(shp)).layers[0]
    expected_wkb = layer.to_wkb()[0]
    assert _wkb_to_wkt(expected_wkb)[0] == expected_wkt

    # Default WKB Arrow export and open_stream Arrow PyCapsule export.
    arrow_wkb = _arrow_wkb_list(pa, layer.to_arrow())
    assert arrow_wkb == [expected_wkb]
    stream_wkb = _arrow_wkb_list(pa, terrio.open_stream(str(shp)))
    assert stream_wkb == [expected_wkb]

    # Round-trip through Arrow WKB back to a terrio Layer.
    back = terrio.from_arrow(layer.to_arrow(), name=label)
    assert back.geometry_type == expected_type
    assert back.to_wkb() == [expected_wkb]

    # GeoDataFrame via to_geopandas() and via GeoDataFrame.from_arrow() when Shapely/GEOS
    # supports measured WKB.
    gpd = pytest.importorskip("geopandas")
    shapely = pytest.importorskip("shapely")
    if not _shapely_supports_measured_wkb(shapely):
        pytest.skip("measured WKB consumer checks require Shapely >= 2.1 and GEOS >= 3.12")

    gdf = layer.to_geopandas()
    geom = gdf.geometry.iloc[0]
    assert geom.has_m
    assert geom.has_z == ("Z" in expected_type)
    assert geom.wkt == expected_wkt

    gdf_arrow = gpd.GeoDataFrame.from_arrow(layer.to_arrow())
    assert gdf_arrow.geometry.iloc[0].wkt == expected_wkt


def test_unmeasured_z_shapefiles_stay_z_not_zm(tmp_path):
    """PointZ/PolyLineZ/PolygonZ/MultiPointZ without M or with ESRI nodata M stay Z."""
    nodata_m = -1e39
    cases = [
        ("PointZ_short", 11, struct.pack("<i3d", 11, 1, 2, 3), "Point Z", "POINT Z (1 2 3)"),
        (
            "PointZ_nodata_m",
            11,
            struct.pack("<i4d", 11, 1, 2, 3, nodata_m),
            "Point Z",
            "POINT Z (1 2 3)",
        ),
        (
            "MultiPointZ_nodata_m",
            18,
            _multi(18, [(1, 2), (2, 3)], z=[3, 4], m=[nodata_m, nodata_m], parts=False),
            "MultiPoint Z",
            "MULTIPOINT Z ((1 2 3), (2 3 4))",
        ),
        (
            "PolyLineZ_short",
            13,
            _multi(13, _LINE, z=[1, 2], m=None),
            "LineString Z",
            "LINESTRING Z (0 0 1, 1 1 2)",
        ),
        (
            "PolygonZ_nodata_m",
            15,
            _multi(15, _RING, z=[5, 5, 5, 5], m=[nodata_m] * 4),
            "Polygon Z",
            "POLYGON Z ((0 0 5, 0 1 5, 1 0 5, 0 0 5))",
        ),
    ]
    for label, shape_type, content, expected_type, expected_wkt in cases:
        shp = _write_shapefile(tmp_path, label, shape_type, content)
        layer = terrio.open_vector(str(shp)).layers[0]
        assert layer.geometry_type == expected_type, label
        assert _wkb_to_wkt(layer.to_wkb()[0])[0] == expected_wkt, label


def test_empty_and_mixed_collection_wkb_round_trip(tmp_path):
    pa = pytest.importorskip("pyarrow")

    # Build ISO WKB for empty geometries, measured multi-part geometries, and mixed collections.
    p_m = struct.pack("<BI3d", 1, 2001, 1.0, 2.0, 7.0)
    p_z = struct.pack("<BI3d", 1, 1001, 3.0, 4.0, 10.0)
    ls_m = struct.pack("<BII6d", 1, 2002, 2, 0.0, 0.0, 1.0, 1.0, 2.0, 2.0)
    mls_m = struct.pack("<BII", 1, 2005, 1) + ls_m
    poly_m = struct.pack(
        "<BIII12d",
        1,
        2003,
        1,
        4,
        0.0,
        0.0,
        1.0,
        1.0,
        0.0,
        2.0,
        0.0,
        1.0,
        3.0,
        0.0,
        0.0,
        9.0,
    )
    mpoly_m = struct.pack("<BII", 1, 2006, 1) + poly_m
    gc_mixed = struct.pack("<BII", 1, 3007, 2) + p_m + p_z
    gc_promoted = (
        struct.pack("<BII", 1, 3007, 2)
        + struct.pack("<BI4d", 1, 3001, 1.0, 2.0, 0.0, 7.0)
        + struct.pack("<BI4d", 1, 3001, 3.0, 4.0, 10.0, 0.0)
    )
    empty_line = struct.pack("<BII", 1, 2, 0)
    empty_poly = struct.pack("<BII", 1, 3, 0)
    empty_gc = struct.pack("<BII", 1, 7, 0)

    inputs = [mls_m, mpoly_m, gc_mixed, empty_line, empty_poly, empty_gc, None]
    expected_wkb = [mls_m, mpoly_m, gc_promoted, empty_line, empty_poly, empty_gc, None]
    tbl = pa.table({"geometry": pa.array(inputs, type=pa.binary())})
    layer = terrio.from_arrow(tbl, name="mixed")
    out = layer.to_wkb()
    assert out == expected_wkb

    # Round-trip the mixed collection through GeoPackage (both whole read and stream).
    gpkg = tmp_path / "mixed_gc.gpkg"
    layer.write(str(gpkg))
    assert terrio.open_vector(str(gpkg)).layers[0].to_wkb() == expected_wkb
    assert terrio.open_stream(str(gpkg)).read_all().to_wkb() == expected_wkb

    expected_wkts = [
        "MULTILINESTRING M ((0 0 1, 1 2 2))",
        "MULTIPOLYGON M (((0 0 1, 1 0 2, 0 1 3, 0 0 9)))",
        "GEOMETRYCOLLECTION ZM (POINT ZM (1 2 0 7), POINT ZM (3 4 10 0))",
        "LINESTRING EMPTY",
        "POLYGON EMPTY",
        "GEOMETRYCOLLECTION EMPTY",
    ]
    for wkb, expected in zip(out[:-1], expected_wkts, strict=True):
        assert _wkb_to_wkt(wkb)[0] == expected

    shapely = pytest.importorskip("shapely")
    if not _shapely_supports_measured_wkb(shapely):
        pytest.skip("measured WKB consumer checks require Shapely >= 2.1 and GEOS >= 3.12")
    for wkb, expected in zip(out[:-1], expected_wkts, strict=True):
        assert shapely.from_wkb(wkb).wkt == expected
