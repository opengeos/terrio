"""GeoDataFrames given to terrio: they go through Arrow, which has the types JSON has not."""

import datetime as dt
import decimal

import pytest

import terrio
from terrio import errors

np = pytest.importorskip("numpy")
gpd = pytest.importorskip("geopandas", minversion="1.0")
pd = pytest.importorskip("pandas")
pytest.importorskip("pyarrow")
shapely = pytest.importorskip("shapely")

POINTS = [shapely.Point(i, 2 * i) for i in range(3)]

# A column of each kind, with the field type and the values terrio gives it.
COLUMNS = {
    "integer": (np.array([1, 2, 3], "int8"), "Integer", [1, 2, 3]),
    "nullable": (pd.array([1, None, 3], dtype="Int64"), "Integer", [1, None, 3]),
    "real": ([1.5, np.nan, -3], "Float", [1.5, None, -3.0]),
    "decimal": ([decimal.Decimal("1.25"), None, decimal.Decimal("3")], "Float", [1.25, None, 3.0]),
    "boolean": ([True, False, True], "Boolean", [True, False, True]),
    "text": (["é", None, "z"], "Text", ["é", None, "z"]),
    "category": (pd.Categorical(["a", None, "a"]), "Text", ["a", None, "a"]),
    "date": (
        [dt.date(2026, 1, 2), None, dt.date(2026, 3, 4)],
        "Date",
        ["2026-01-02", None, "2026-03-04"],
    ),
    "naive": (
        pd.to_datetime(["2026-01-02T03:04:05", None, "2026-03-04"], format="ISO8601"),
        "DateTime",
        ["2026-01-02T03:04:05", None, "2026-03-04T00:00:00"],
    ),
    "utc": (
        pd.to_datetime(["2026-01-02T03:04:05Z"] * 3),
        "DateTime",
        ["2026-01-02T03:04:05Z"] * 3,
    ),
    "bytes": ([b"\x00\xff", None, b""], "Blob", [b"\x00\xff", None, b""]),
    "list": ([[1, 2], None, []], "Json", ["[1,2]", None, "[]"]),
    "array": (list(np.array([[0.5, 1.5]] * 3, "float32")), "Json", ["[0.5,1.5]"] * 3),
}


def frame(columns=None, **kwargs):
    return gpd.GeoDataFrame(columns or {}, geometry=POINTS, crs="EPSG:4326", **kwargs)


@pytest.mark.parametrize("name", COLUMNS)
def test_a_column_of_each_kind_keeps_its_type_and_values(name):
    values, field_type, expected = COLUMNS[name]
    layer = terrio.Layer.from_geojson(frame({"a": values}))
    assert layer.fields == {"a": field_type}
    assert layer.columns() == {"a": expected}
    assert layer.crs == "EPSG:4326"
    assert layer.to_wkb() == [shapely.to_wkb(p) for p in POINTS]


@pytest.mark.parametrize("extension", ["gpkg", "geojson", "fgb", "parquet"])
def test_a_written_frame_reads_back(extension, tmp_path):
    path = str(tmp_path / f"out.{extension}")
    # GeoJSON has no bytes.
    kept = {k: v for k, v in COLUMNS.items() if k != "bytes" or extension != "geojson"}
    terrio.write_vector(frame({k: v for k, (v, *_) in kept.items()}), path)
    back = terrio.open_vector(path).layers[0].columns()
    # FlatGeobuf orders the features by their place.
    order = sorted(range(3), key=back["integer"].__getitem__)
    expected = {k: v for k, (*_, v) in kept.items()}
    if extension == "parquet":
        # The GeoParquet writer leaves the time zone out.
        expected["utc"] = ["2026-01-02T03:04:05"] * 3
    assert {k: [v[i] for i in order] for k, v in back.items()} == expected


def test_a_column_named_id_is_not_replaced_by_the_index():
    layer = terrio.Layer.from_geojson(frame({"id": [7, 8, 9]}))
    assert layer.columns() == {"id": [7, 8, 9]}


@pytest.mark.parametrize(
    ("index", "expected"),
    [
        (None, {}),
        (pd.Index([10, 30, 20]), {}),
        (pd.Index(["p", "q", "r"]), {"index": ["p", "q", "r"]}),
        (pd.Index([10, 30, 20], name="key"), {"key": [10, 30, 20]}),
        (
            pd.MultiIndex.from_tuples([("p", 1), ("p", 2), ("q", 1)], names=["k", "n"]),
            {"k": ["p", "p", "q"], "n": [1, 2, 1]},
        ),
    ],
)
def test_the_index_is_a_column_when_geopandas_writes_it(index, expected):
    data = frame({"a": [1, 2, 3]}, index=index)
    assert terrio.Layer.from_geojson(data).columns() == {**expected, "a": [1, 2, 3]}


def test_a_column_named_as_the_index_is_kept():
    columns = {"id": ["p", "q", "r"], "n": [1, 2, 3]}
    one = frame(columns).set_index("id", drop=False)
    assert terrio.Layer.from_geojson(one).columns() == columns
    # The other level of the index is a column.
    two = frame(columns).set_index(["id", "n"], drop=False).drop(columns="n")
    assert terrio.Layer.from_geojson(two).columns() == columns
    # Nullable storage dtypes with matching values and null positions are kept once too.
    nullable = frame(
        {"key": pd.array([1, 2, 3], dtype="Int64")}, index=pd.Index([1, 2, 3], name="key")
    )
    assert terrio.Layer.from_geojson(nullable).columns() == {"key": [1, 2, 3]}
    with_null = frame(
        {"key": pd.array([1, None, 3], dtype="Int64")},
        index=pd.Index([1.0, np.nan, 3.0], name="key"),
    )
    assert terrio.Layer.from_geojson(with_null).columns() == {"key": [1, None, 3]}


def test_an_index_pandas_has_no_name_for_is_the_id_as_before():
    data = frame({"index": [1, 2, 3], "level_0": [4, 5, 6]}, index=["p", "q", "r"])
    expected = {"id": ["p", "q", "r"], "index": [1, 2, 3], "level_0": [4, 5, 6]}
    assert terrio.Layer.from_geojson(data).columns() == expected


def test_an_index_and_a_column_of_one_name_and_other_values_are_refused():
    data = frame({"id": [1, 2, None]}, index=pd.Index([1, 2, 3], name="id"))
    with pytest.raises(errors.InvalidArgumentError, match="both named 'id'"):
        terrio.Layer.from_geojson(data)


@pytest.mark.parametrize(
    "values",
    [
        [dt.time(1, 2)] * 3,
        pd.Categorical([dt.time(1, 2)] * 3),
        pd.to_timedelta([1, 2, 3], unit="D"),
        pd.Categorical(pd.to_timedelta([1, 2, 3], unit="D")),
        pd.period_range("2026-01", periods=3, freq="M"),
    ],
)
def test_values_no_field_holds_are_refused(values):
    for others in ({}, {"properties": [{"k": 1}] * 3}):
        with pytest.raises(errors.UnsupportedError, match="column 'a' holds .*convert it to text"):
            terrio.Layer.from_geojson(frame({**others, "a": values}))


def test_uint64_within_signed_range_works_and_overflow_is_refused():
    i64_max = (1 << 63) - 1
    ok = frame({"id": np.array([0, 1, i64_max], dtype="uint64")})
    assert terrio.Layer.from_geojson(ok).columns() == {"id": [0, 1, i64_max]}

    nullable_ok = frame({"id": pd.array([1, None, i64_max], dtype="UInt64")})
    assert terrio.Layer.from_geojson(nullable_ok).columns() == {"id": [1, None, i64_max]}

    unused_overflow = frame(
        {
            "id": pd.Categorical(
                np.array([1, 2, 1], dtype="uint64"),
                categories=np.array([1, 2, i64_max + 1], dtype="uint64"),
            )
        }
    )
    assert terrio.Layer.from_geojson(unused_overflow).columns() == {"id": [1, 2, 1]}

    for values in (
        np.array([1, i64_max + 1, 2], dtype="uint64"),
        pd.Categorical(np.array([1, i64_max + 1, 1], dtype="uint64")),
    ):
        with pytest.raises(errors.UnsupportedError, match="column 'id' holds uint64 values above"):
            terrio.Layer.from_geojson(frame({"id": values}))


def test_several_geometry_columns_are_refused():
    with pytest.raises(errors.InvalidArgumentError, match=r"\(b, geometry\): keep one"):
        terrio.Layer.from_geojson(frame({"b": gpd.GeoSeries(POINTS)}))


@pytest.mark.parametrize(
    "values",
    [
        [{"k": 1}, {"j": "x"}, None],
        [[{"k": 1}], [{"j": "x"}], None],
        [1, "b", None],
    ],
)
def test_dicts_and_mixed_values_keep_going_through_json(values):
    features = terrio.Layer.from_geojson(frame({"a": values})).to_geojson()["features"]
    assert [f["properties"]["a"] for f in features] == values


def test_a_frame_without_arrow_goes_through_json(monkeypatch):
    data = frame({"a": [1, 2, 3]})
    monkeypatch.delattr(gpd.GeoDataFrame, "to_arrow")
    assert terrio.Layer.from_geojson(data).columns() == {"id": ["0", "1", "2"], "a": [1, 2, 3]}


def test_the_crs_is_the_one_given_else_the_frames_else_wgs84():
    data = frame().to_crs(32631)
    assert terrio.Layer.from_geojson(data).crs == "EPSG:32631"
    assert terrio.Layer.from_geojson(data, crs="EPSG:3857").crs == "EPSG:3857"
    assert terrio.Layer.from_geojson(data.set_crs(None, allow_override=True)).crs == "EPSG:4326"


def test_empty_frames_infinity_and_missing_geometries():
    data = frame({"a": [np.inf, 1.0, 2.0]})
    assert terrio.Layer.from_geojson(data).columns() == {"a": [np.inf, 1.0, 2.0]}
    empty = terrio.Layer.from_geojson(data.iloc[:0])
    assert (len(empty), empty.fields, empty.crs) == (0, {"a": "Float"}, "EPSG:4326")
    data.geometry = [POINTS[0], None, POINTS[2]]
    assert [g is None for g in terrio.Layer.from_geojson(data).to_wkb()] == [False, True, False]
