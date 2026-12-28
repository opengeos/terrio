"""spatial_join against GeoPandas' sjoin, from data in memory and from files."""

import json

import numpy as np
import pytest

import terrio

gpd = pytest.importorskip("geopandas")
shapely = pytest.importorskip("shapely")


def _shapes(kind, seed, n=80):
    """Shapes on a grid of 10 by 10, so that many share an edge, a corner or a point."""
    rng = np.random.default_rng(seed)
    x, y = rng.integers(0, 10, (2, n))
    if kind == "points":
        return shapely.points(x, y)
    if kind == "boxes":
        w, h = rng.integers(1, 5, (2, n))
        return shapely.box(x, y, x + w, y + h)
    if kind == "lines":
        dx, dy = rng.integers(1, 5, (2, n))
        return shapely.linestrings(np.stack([[x, y], [x + dx, y + dy]]).transpose(2, 0, 1))
    # Rings of 200 vertices, and a disc beside each.
    r = rng.uniform(1, 4, n)
    rings = shapely.difference(
        shapely.buffer(shapely.points(x, y), r, quad_segs=50),
        shapely.buffer(shapely.points(x, y), r / 2, quad_segs=50),
    )
    return shapely.union(rings, shapely.buffer(shapely.points(x + 30, y), r, quad_segs=50))


KINDS = ["points", "boxes", "lines", "rings"]


def _rows(columns, wkb):
    return list(zip(*(list(columns[c]) for c in ("a", "b", "n_right")), wkb, strict=True))


@pytest.mark.parametrize("how", ["inner", "left"])
@pytest.mark.parametrize("predicate", ["intersects", "within", "contains"])
@pytest.mark.parametrize("kinds", [(a, b) for a in KINDS for b in KINDS])
def test_joins_as_geopandas_does(tmp_path, kinds, predicate, how):
    left = gpd.GeoDataFrame(
        {"a": range(80), "n": 1.5}, geometry=_shapes(kinds[0], 1), crs="EPSG:4326"
    )
    left.loc[7, "geometry"] = None
    right = gpd.GeoDataFrame(
        {"b": range(80), "n": 2.5}, geometry=_shapes(kinds[1], 2), crs="EPSG:4326"
    )
    expected = gpd.sjoin(left, right, how=how, predicate=predicate)
    expected = expected.sort_values(["a", "b"])
    options = {"predicate": predicate, "how": how}
    layer = terrio.spatial_join(left, right, **options)
    assert list(layer.fields) == ["a", "n", "b", "n_right"]
    assert layer.crs == "EPSG:4326"
    rows = _rows(layer.columns(), layer.to_wkb())
    assert rows == _rows(
        expected.astype(object).where(expected.notna(), None), expected.geometry.to_wkb()
    )
    # From files, a part at a time where the formats allow it.
    extension = ("parquet", "gpkg", "geojsonl")[KINDS.index(kinds[0]) % 3]
    src, dst = (str(tmp_path / f"{name}.{extension}") for name in ("left", "out"))
    terrio.write_vector(left, src)
    terrio.write_vector(right, str(tmp_path / "right.gpkg"))
    assert terrio.spatial_join(src, tmp_path / "right.gpkg", dst, **options) is None
    written = terrio.open_vector(dst)[0].columns()
    # A GeoJSON file without features has no fields.
    assert list(written.get("a", [])) == expected["a"].tolist()
    assert list(written.get("b", [])) == [None if b != b else b for b in expected["b"]]
    with pytest.raises(terrio.InvalidArgumentError, match="already exists"):
        terrio.spatial_join(src, right, dst, **options)


@pytest.mark.parametrize("extension", ["parquet", "gpkg", "geojson"])
def test_embeddings_joined_from_a_file_stay_lists(tmp_path, extension):
    pa = pytest.importorskip("pyarrow")
    pq = pytest.importorskip("pyarrow.parquet")
    points = gpd.GeoDataFrame({"label": ["a", "b", "c"]}, geometry=shapely.points([0, 1, 9], 0))
    src, right, dst = (str(tmp_path / f) for f in (f"points.{extension}", "r.parquet", "o.parquet"))
    terrio.write_vector(points.set_crs(4326), src)
    embedding = pa.array([[0.1, None, 0.3], None], pa.list_(pa.float32(), 3))
    geometry = shapely.to_wkb(shapely.box([-0.5, 0.5], -1, [1.5, 1.5], 1)).tolist()
    geo = b'{"version":"1.1.0","primary_column":"geometry","columns":{"geometry":'
    geo += b'{"encoding":"WKB","geometry_types":["Polygon"]}}}'
    table = pa.table({"embedding": embedding, "geometry": pa.array(geometry, pa.binary())})
    pq.write_table(table.replace_schema_metadata({b"geo": geo}), right)
    assert terrio.spatial_join(src, right, dst, how="left") is None
    assert pq.read_table(dst, columns=["label"])["label"].to_pylist() == ["a", "b", "b", "c"]
    assert pq.read_schema(dst).field("embedding").type == pa.list_(pa.float32(), 3)
    expected = embedding.take(pa.array([0, 0, 1, None])).to_pylist()
    joined = terrio.open_vector(dst)[0].columns()["embedding"]
    assert [value and json.loads(value) for value in joined] == expected
    try:
        pq.read_table(right)
    except pa.ArrowInvalid:
        # Older versions (20, 23) cannot read null lists of fixed size, even from their own files.
        return
    assert pq.read_table(dst)["embedding"].to_pylist() == expected


def test_refuses_what_it_cannot_join(tmp_path):
    left = gpd.GeoDataFrame({"a": [1]}, geometry=gpd.GeoSeries.from_xy([0], [0]), crs=4326)
    two, dst = str(tmp_path / "two.gpkg"), str(tmp_path / "out.gpkg")
    terrio.write_vector(terrio.concat([left, left], mode="stack"), two)
    for options, match in (
        ({"predicate": "near"}, "intersects, within or contains"),
        ({"how": "right"}, "inner or left"),
        ({"right": two, "right_layer": "missing"}, "missing"),
        ({"right": two}, "2 layers: choose one with right_layer="),
        ({"left": two}, "2 layers: choose one with layer="),
        ({"left": two, "dst": dst}, "2 layers: choose one"),
        ({"right": left.to_crs(3857)}, "same CRS"),
    ):
        with pytest.raises(terrio.TerrioError, match=match):
            terrio.spatial_join(**{"left": left, "right": left, **options})
    assert not (tmp_path / "out.gpkg").exists()
    dbf = tmp_path / "existing.dbf"
    dbf.write_bytes(b"keep")
    with pytest.raises(terrio.InvalidArgumentError, match="already exists"):
        terrio.spatial_join(left, left, str(tmp_path / "existing.shp"))
    assert dbf.read_bytes() == b"keep"
