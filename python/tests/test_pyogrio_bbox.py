"""`bbox=` and `mask=` of `terrio.pyogrio.read_dataframe`: the drivers that find features by their
bounding boxes read only those near it, and the result is that of a whole read of which the
features that intersect it are kept."""

import json

import pytest

import terrio

gpd = pytest.importorskip("geopandas")
shapely = pytest.importorskip("shapely")
testing = pytest.importorskip("geopandas.testing")
tpg = pytest.importorskip("terrio.pyogrio")

EXTENSIONS = ["parquet", "gpkg", "fgb", "shp", "geojson"]


@pytest.fixture(scope="module")
def folder(tmp_path_factory):
    """Triangles, whose bounding boxes meet an area that they do not, one of them missing."""
    folder = tmp_path_factory.mktemp("bbox")
    features = []
    for i in range(400):
        x, y = i % 20, i // 20
        ring = [[x, y], [x + 0.9, y], [x, y + 0.9], [x, y]]
        geometry = None if i == 210 else {"type": "Polygon", "coordinates": [ring]}
        properties = {"i": i, "name": None if i % 7 == 0 else f"n{i}", "large": i + 2**40}
        features.append({"type": "Feature", "properties": properties, "geometry": geometry})
    document = {"type": "FeatureCollection", "features": features}
    (folder / "all.geojson").write_text(json.dumps(document))
    for extension in EXTENSIONS[:-1]:
        terrio.convert(str(folder / "all.geojson"), str(folder / f"all.{extension}"))
    return folder


AREAS = {
    "some": {"bbox": (3.5, 4.2, 9.5, 11.1)},
    "corner of a box": {"bbox": (5.8, 5.8, 5.85, 5.85)},
    "point": {"bbox": (5.0, 5.0, 5.0, 5.0)},
    "swapped": {"bbox": (9.5, 11.1, 3.5, 4.2)},
    "all": {"bbox": (-1e3, -1e3, 1e3, 1e3)},
    "none": {"bbox": (100, 100, 101, 101)},
    "mask": {"mask": shapely.Point(8, 9).buffer(4)},
    "two masks": {"mask": shapely.union(shapely.box(0, 0, 1, 1), shapely.box(18, 18, 19, 19))},
    "empty mask": {"mask": shapely.Polygon()},
}


@pytest.mark.parametrize("area", AREAS)
@pytest.mark.parametrize("extension", EXTENSIONS)
def test_the_features_are_those_of_a_whole_read(folder, extension, area):
    path = folder / f"all.{extension}"
    shape = AREAS[area].get("mask")
    shape = shapely.box(*AREAS[area]["bbox"]) if shape is None else shape
    for where, columns, geometry in (
        (None, None, True),
        ("i > 90 AND name IS NOT NULL", None, True),
        ("i > 90", ["large"], True),
        (None, ["name", "i"], False),
    ):
        kwargs = {"where": where, "columns": columns, "fid_as_index": True}
        whole = tpg.read_dataframe(path, **kwargs)
        whole = whole[whole.intersects(shape)]
        for skip, limit in ((0, None), (2, 5)):
            part = tpg.read_dataframe(
                path,
                **AREAS[area],
                **kwargs,
                read_geometry=geometry,
                skip_features=skip,
                max_features=limit,
            )
            expected = whole.iloc[skip:][:limit]
            assert list(part.index) == list(expected.index)
            assert {str(part[c].dtype) for c in part if c in ("i", "large")} <= {"int32", "int64"}
            for name in part.columns.drop("geometry", errors="ignore"):
                a, b = part[name], expected[name]
                assert a.isna().tolist() == b.isna().tolist()
                assert a.dropna().tolist() == b.dropna().tolist()
            if geometry:
                testing.assert_geoseries_equal(part.geometry, expected.geometry)
                assert part.crs == whole.crs


def test_the_row_groups_away_from_the_area_are_not_read(folder, tmp_path):
    """Their bytes are overwritten: a read that decoded them would fail."""
    pq = pytest.importorskip("pyarrow.parquet")
    source = folder / "all.parquet"
    table = pq.read_table(source).replace_schema_metadata(
        {b"geo": pq.read_metadata(source).metadata[b"geo"]}
    )
    path = tmp_path / "broken.parquet"
    pq.write_table(table, path, row_group_size=100)
    meta = pq.read_metadata(path)
    data = bytearray(path.read_bytes())
    for group in range(1, meta.num_row_groups):
        for column in range(meta.num_columns):
            chunk = meta.row_group(group).column(column)
            start = chunk.dictionary_page_offset or chunk.data_page_offset
            size = chunk.total_compressed_size
            data[start : start + size] = b"\xff" * size
    path.write_bytes(data)
    with pytest.raises(tpg.errors.DataSourceError):
        tpg.read_dataframe(path)
    for columns in (None, ["i"]):
        read = tpg.read_dataframe(path, bbox=(0.1, 0.1, 2.1, 1.1), columns=columns)
        assert list(read["i"]) == [0, 1, 2, 20, 21, 22]


@pytest.mark.parametrize("extension", ["parquet", "gpkg"])
def test_nullable_integer_dtype_depends_on_area(tmp_path, extension):
    """As pyogrio, a nullable integer column is integer when no null falls in the read area."""
    features = [
        {
            "type": "Feature",
            "properties": {"v": None if i == 0 else i},
            "geometry": {"type": "Point", "coordinates": [i * 10.0, 0.0]},
        }
        for i in range(4)
    ]
    src = tmp_path / "nullable.geojson"
    src.write_text(json.dumps({"type": "FeatureCollection", "features": features}))
    path = tmp_path / f"nullable.{extension}"
    terrio.convert(str(src), str(path))

    with_null = tpg.read_dataframe(path, bbox=(-1.0, -1.0, 11.0, 1.0))
    assert str(with_null["v"].dtype) == "float64"
    assert with_null["v"].isna().tolist() == [True, False]

    without_null = tpg.read_dataframe(path, bbox=(19.0, -1.0, 31.0, 1.0))
    assert str(without_null["v"].dtype) in {"int32", "int64"}
    assert without_null["v"].tolist() == [2, 3]
