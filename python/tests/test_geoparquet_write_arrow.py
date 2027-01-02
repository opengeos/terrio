"""Arrow data and GeoDataFrames written as GeoParquet, which keeps the types of their columns."""

import datetime as dt

import pytest

import terrio

pa = pytest.importorskip("pyarrow")
pq = pytest.importorskip("pyarrow.parquet")
gpd = pytest.importorskip("geopandas", minversion="1.0")
testing = pytest.importorskip("geopandas.testing")
np = pytest.importorskip("numpy")
pd = pytest.importorskip("pandas")
shapely = pytest.importorskip("shapely")

# Parquet files with nulls in a column of fixed-size lists are read by pyarrow from 26.
READS_NULL_FIXED_LISTS = int(pa.__version__.split(".")[0]) >= 26

N = 100
POINTS = [shapely.Point(i, i % 7) for i in range(N)]


def nulls(values):
    return [None if i % 9 == 4 else v for i, v in enumerate(values)]


def table():
    """A column of each of the types a layer's fields have not, with nulls."""
    fixed = [[i, i] for i in range(N)]
    columns = {
        "id": pa.array(range(N), pa.int64()),
        "small": pa.array(nulls(range(N)), pa.int8()),
        "unsigned": pa.array(nulls(range(N)), pa.uint16()),
        "single": pa.array(nulls(i / 3 for i in range(N)), pa.float32()),
        "half": pa.array(nulls(np.float16(i / 2) for i in range(N)), pa.float16()),
        "price": pa.array(nulls(range(N)), pa.decimal128(9, 2)),
        "embedding": pa.array(nulls([i, 0.1, -i] for i in range(N)), pa.list_(pa.float32())),
        "fixed": pa.array(
            nulls(fixed) if READS_NULL_FIXED_LISTS else fixed, pa.list_(pa.uint8(), 2)
        ),
        "tags": pa.array(nulls([f"t{i}"] * (i % 3) for i in range(N)), pa.large_list(pa.string())),
        "class": pa.array(nulls("abc"[i % 3] for i in range(N))).dictionary_encode(),
        "utc": pa.array(nulls(range(N)), pa.timestamp("us", "UTC")),
        "nanoseconds": pa.array(nulls(range(N)), pa.timestamp("ns")),
        "time": pa.array(nulls(dt.time(1, 2, i % 60) for i in range(N)), pa.time64("us")),
        "span": pa.array(nulls(range(N)), pa.duration("ms")),
        "struct": pa.array(nulls({"a": i, "b": str(i)} for i in range(N))),
        "bytes": pa.array(nulls(bytes([i]) for i in range(N)), pa.large_binary()),
        "geometry": pa.array([shapely.to_wkb(p) for p in POINTS], pa.binary()),
    }
    return pa.table(columns)


def check(path, expected, by_id=False):
    written = pq.read_table(path)
    attributes = expected.column_names[:-1]
    assert written.column_names == [*attributes, "geometry", "geometry_bbox"]
    if by_id:
        written = written.take(np.argsort(written["id"].to_numpy()))
    for name in attributes:
        assert written.schema.field(name).type == expected.schema.field(name).type, name
        assert written[name].to_pylist() == expected[name].to_pylist(), name
    assert written["geometry"].to_pylist() == expected["geometry"].to_pylist()


@pytest.mark.parametrize(
    "options",
    [
        {},
        {"COMPRESSION": "ZSTD", "ROW_GROUP_SIZE": "30"},
        {"SORT_BY_BBOX": "YES", "ROW_GROUP_SIZE": "30"},
    ],
)
@pytest.mark.parametrize("source", ["table", "chunks", "reader"])
def test_arrow_data_keeps_its_types(source, options, tmp_path):
    path, data = str(tmp_path / "out.parquet"), table()
    if source != "table":
        data = pa.Table.from_batches(data.to_batches(max_chunksize=33))
    given = data.to_reader() if source == "reader" else data
    terrio.write_vector(given, path, crs="EPSG:3857", options=options)
    check(path, data, by_id="SORT_BY_BBOX" in options)
    assert terrio.open_vector(path).layers[0].crs == "EPSG:3857"


@pytest.mark.parametrize("options", [{}, {"SORT_BY_BBOX": "YES"}])
def test_a_frame_keeps_its_types_and_reads_back_equal(options, tmp_path):
    path = str(tmp_path / "out.parquet")
    frame = gpd.GeoDataFrame(
        {
            "f4": np.arange(N, dtype="f4"),
            "i1": np.arange(N, dtype="i1"),
            "class": pd.Categorical(["a", "b"] * (N // 2)),
            "date": pd.date_range("2026-01-01", periods=N, tz="UTC", unit="us"),
            "span": pd.to_timedelta(np.arange(N), unit="s").as_unit("us"),
            "month": pd.period_range("2026-01", periods=N, freq="M"),
            "embedding": list(np.arange(N * 4, dtype="f4").reshape(N, 4)),
            "properties": [{"k": i} for i in range(N)],
        },
        geometry=POINTS,
        crs="EPSG:3857",
    )
    terrio.write_vector(frame, path, options=options)
    back = gpd.read_parquet(path).drop(columns="geometry_bbox", errors="ignore")
    back = back.sort_values("i1", ignore_index=True)
    testing.assert_geodataframe_equal(back, frame)


def test_an_overwrite_keeps_the_types_and_an_append_those_of_a_layer(tmp_path):
    path, data = str(tmp_path / "out.parquet"), table()
    terrio.write_vector(data.slice(50), path)
    terrio.write_vector(data, path, overwrite=True)
    check(path, data)
    plain = data.select(["id", "single", "geometry"])
    terrio.write_vector(plain, path, overwrite=True)
    terrio.write_vector(plain, path, append=True)
    assert pq.read_table(path)["id"].to_pylist() == [*range(N), *range(N)]


def test_columns_parquet_does_not_hold_go_through_a_layer(tmp_path):
    path = str(tmp_path / "out.parquet")
    data = table().select(["id", "embedding", "geometry"])
    days = pa.array([86_400_000] * N, pa.date64())
    for given in (data.append_column("day", days), data.append_column("day", days).to_reader()):
        terrio.write_vector(given, path)
        written = pq.read_table(path)
        assert written.schema.field("day").type == pa.date32()
        emb = written.schema.field("embedding")
        if hasattr(pa, "json_"):
            assert emb.type == pa.json_()
        else:
            assert emb.type == pa.string()
            assert (emb.metadata or {}).get(b"ARROW:extension:name") == b"arrow.json"


def test_other_formats_hold_the_types_of_a_layer(tmp_path):
    path = str(tmp_path / "out.gpkg")
    terrio.write_vector(table().select(["id", "single", "embedding", "geometry"]), path)
    fields = terrio.open_vector(path).layers[0].fields
    assert fields == {"id": "Integer", "single": "Float", "embedding": "Json"}


def test_geoparquet_frame_arrow_fallback_emits_warning(tmp_path):
    path = str(tmp_path / "out.parquet")
    mixed = gpd.GeoDataFrame(
        {"a": [1, "b", None]},
        geometry=POINTS[:3],
        crs="EPSG:4326",
    )
    with pytest.warns(UserWarning, match="could not be exported via Arrow"):
        terrio.write_vector(mixed, path)
    assert pq.read_table(path).num_rows == 3
