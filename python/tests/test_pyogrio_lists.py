"""Fields that hold lists through `terrio.pyogrio`: a NumPy array of the type of the list per
feature. The OGR types expected are those pyogrio 0.13 gives with GDAL 3.12.4 (GeoJSON, read one
field at a time) and those of GDAL 3.13.3's Parquet driver."""

import json

import numpy as np
import pytest

gpd = pytest.importorskip("geopandas")

import terrio  # noqa: E402
import terrio.pyogrio as tpg  # noqa: E402
from terrio.pyogrio._read import read  # noqa: E402

NAN = float("nan")


def _fields(path, **kwargs):
    """`{name: (OGR type, subtype, dtype, values)}`."""
    meta, _, _, data = read(str(path), **kwargs)
    names, types, subtypes = meta["fields"], meta["ogr_types"], meta["ogr_subtypes"]
    return dict(zip(names, zip(types, subtypes, meta["dtypes"], data, strict=True), strict=True))


def _same(values, expected, dtype):
    assert len(values) == len(expected)
    for value, want in zip(values, expected, strict=True):
        if want is None:
            assert value is None
        else:
            assert isinstance(value, np.ndarray)
            if dtype != "str":
                assert value.dtype == dtype
            else:  # pyogrio's arrays of no text are float64.
                assert value.dtype.kind == ("U" if want else "f")
            np.testing.assert_array_equal(value, np.array(want, dtype=value.dtype))


INT, REAL = "OFTIntegerList", "OFTRealList"
# By type of the items in Arrow: the lists of four features, those read when they differ, the dtype
# of the arrays, and the OGR type and subtype.
CASES = {
    "bool": (
        [[True, None], None, [], [False]],
        [[1, 0], None, [], [0]],
        "int32",
        INT,
        "OFSTBoolean",
    ),
    "int8": ([[1, None], None, [], [-3]], [[1, 0], None, [], [-3]], "int32", INT, "OFSTNone"),
    "uint16": ([[1, 65535], None, [], [3]], None, "int32", INT, "OFSTNone"),
    "int32": ([[1, -(2**31)], None, [], [3]], None, "int32", INT, "OFSTNone"),
    "uint32": ([[1, 2**32 - 1], None, [], [3]], None, "int64", "OFTInteger64List", "OFSTNone"),
    "int64": ([[1, 2**62 + 1], None, [], [3]], None, "int64", "OFTInteger64List", "OFSTNone"),
    "float32": ([[0.1, NAN], None, [], [3.5]], None, "float32", REAL, "OFSTFloat32"),
    "float64": ([[0.1, NAN], None, [], [1e300]], None, "float64", REAL, "OFSTNone"),
    "string": ([["a", "é\n"], None, [], ["c"]], None, "str", "OFTStringList", "OFSTNone"),
}


@pytest.mark.parametrize("item", CASES)
def test_parquet_lists_are_arrays_of_their_type(tmp_path, item):
    pa = pytest.importorskip("pyarrow")
    from pyarrow import parquet

    lists, expected, dtype, ogr, subtype = CASES[item]
    expected = expected or lists
    column = pa.array(lists, pa.list_(pa.type_for_alias(item)))
    points = gpd.GeoSeries.from_xy(range(4), range(4), crs=4326)
    path = tmp_path / "lists.parquet"
    gpd.GeoDataFrame({"n": range(4)}, geometry=points).to_parquet(path)
    parquet.write_table(parquet.read_table(path).append_column("v", column), path)

    got = _fields(path)["v"]
    assert got[:3] == (ogr, subtype, f"list({dtype})")
    _same(got[3], expected, dtype)
    # The type is that of the column, whatever the features read.
    for kwargs, rows in [
        ({"skip_features": 1, "max_features": 2}, [1, 2]),
        ({"where": "n = 3"}, [3]),
    ]:
        some = _fields(path, **kwargs)["v"]
        assert some[:3] == got[:3]
        _same(some[3], [expected[i] for i in rows], dtype)
    _same(tpg.read_dataframe(path)["v"], expected, dtype)
    # A field not asked for is not decoded.
    raw = terrio._terrio.pyogrio_read(str(path), columns=["n"])
    assert ([f[0] for f in raw["fields"]], len(raw["columns"])) == (["n"], 1)
    for columns in (["n"], ("n",), {"n"}, np.array(["n"]), []):
        assert list(tpg.read_dataframe(path, columns=columns)) == [*columns, "geometry"]


def test_missing_reals_are_nan(tmp_path):
    pa = pytest.importorskip("pyarrow")
    from pyarrow import parquet

    path = tmp_path / "missing.parquet"
    gpd.GeoDataFrame(geometry=gpd.GeoSeries.from_xy([0], [0], crs=4326)).to_parquet(path)
    reals = pa.list_(pa.float32())
    table = parquet.read_table(path).append_column("v", pa.array([[None, 2.5]], reals))
    struct = pa.array([{"w": [None, 3.5], "none": None}], pa.struct({"w": reals, "none": reals}))
    parquet.write_table(table.append_column("s", struct), path)
    frame = tpg.read_dataframe(path)
    _same(frame["v"], [[NAN, 2.5]], "float32")
    _same(frame["s.w"], [[NAN, 3.5]], "float32")
    _same(frame["s.none"], [None], "float32")


def test_an_embedding_column_becomes_one_matrix(tmp_path):
    pa = pytest.importorskip("pyarrow")
    from pyarrow import parquet

    embeddings = np.random.default_rng(0).normal(size=(50, 16)).astype(np.float32)
    path = tmp_path / "embeddings.parquet"
    gpd.GeoDataFrame(geometry=gpd.GeoSeries.from_xy(range(50), range(50), crs=4326)).to_parquet(
        path
    )
    column = pa.FixedSizeListArray.from_arrays(embeddings.ravel(), 16)
    parquet.write_table(parquet.read_table(path).append_column("embedding", column), path)
    matrix = np.stack(tpg.read_dataframe(path)["embedding"])
    assert matrix.dtype == np.float32
    np.testing.assert_array_equal(matrix, embeddings)


FILTERS = {
    "all": ({}, range(100)),
    "range": ({"skip_features": 25, "max_features": 40}, range(25, 65)),
    "where": ({"where": "n >= 28 AND n < 95"}, range(28, 95)),
    "where on a list": ({"where": "single IS NULL"}, range(5, 100, 9)),
    "where on a list with values": (
        {"where": "single IS NOT NULL AND price IS NOT NULL AND n < 9"},
        [0, 1, 2, 3, 4, 6, 7, 8],
    ),
    "where and range": ({"where": "n > 50", "skip_features": 5, "max_features": 9}, range(56, 65)),
    "nothing": ({"where": "n < 0"}, []),
    "bbox": ({"bbox": (28.5, -1, 71.5, 1)}, range(29, 72)),
    "columns": ({"columns": ["large", "n"], "where": "n > 90"}, range(91, 100)),
    "no geometry": ({"read_geometry": False}, range(100)),
}


@pytest.mark.parametrize("name", FILTERS)
def test_the_lists_of_the_features_kept_are_read(tmp_path, name):
    """With every way to leave features out, over several row groups: each feature has its lists."""
    pa = pytest.importorskip("pyarrow")
    from pyarrow import parquet

    def lists(item):
        return [None if i % 9 == 5 else [item(i)] * (i % 4) + [None] for i in range(100)]

    reals = lists(lambda i: i / 3)
    pairs = [None if i % 9 == 5 else [i / 3, float("-inf")] for i in range(100)]
    whole = [[i, -i] for i in range(100)]
    values = {
        "single": (reals, pa.list_(pa.float32()), "float32"),
        "large": (reals, pa.large_list(pa.float64()), "float64"),
        "pairs": (pairs, pa.list_(pa.float32(), 2), "float32"),
        "price": (whole, pa.list_(pa.decimal128(9, 2)), "float64"),
        "whole": (whole, pa.list_(pa.int32()), "int32"),
    }
    path = tmp_path / "lists.parquet"
    points = gpd.GeoSeries.from_xy(range(100), [0] * 100, crs=4326)
    gpd.GeoDataFrame({"n": range(100)}, geometry=points).to_parquet(path, write_covering_bbox=True)
    table = parquet.read_table(path)
    for column, (rows, kind, _) in values.items():
        table = table.append_column(column, pa.array(rows, kind))
    if int(pa.__version__.split(".")[0]) >= 26:
        parquet.write_table(table, path, row_group_size=30)
    else:
        # Before 26, pyarrow writes no nulls among fixed-size lists: terrio does, and its own bbox.
        terrio.write_vector(table.drop(["bbox"]), str(path), options={"ROW_GROUP_SIZE": "30"})
        assert parquet.ParquetFile(path).num_row_groups == 4

    kwargs, kept = FILTERS[name]
    fields = _fields(path, **kwargs)
    asked = kwargs.get("columns", ["n", *values])
    assert sorted(fields) == sorted(asked)
    assert fields["n"][3].tolist() == list(kept)
    for column in set(asked) - {"n"}:
        rows, _, dtype = values[column]
        # A missing real is a NaN.
        rows = [rows[i] and [NAN if v is None else v for v in rows[i]] for i in kept]
        assert fields[column][2] == f"list({dtype})"
        _same(fields[column][3], rows, dtype)


PROPERTIES = {
    # name: (values of three features, OGR type, subtype, what the arrays hold or None for text)
    "ints": ([[1, 2], None, [3]], "IntegerList", "None", "int32"),
    "big": ([[1, 2**40], [], [3]], "Integer64List", "None", "int64"),
    "reals": ([[1.5, 2], [3], None], "RealList", "None", "float64"),
    "texts": ([["a"], ["b", "cc"], None], "StringList", "None", "str"),
    "flags": ([[True, False], [True], None], "IntegerList", "Boolean", "int32"),
    "mixed": ([[1, "a"], [2], [3]], "String", "JSON", None),
    "nulls": ([[1.5, None], [2.5], [1]], "String", "JSON", None),
    "empty": ([[], [], []], "String", "JSON", None),
}


@pytest.mark.parametrize("extension", ["geojson", "geojsonl", "topojson"])
@pytest.mark.parametrize("skip", [0, 1, 2])
def test_json_lists_have_the_type_of_the_whole_layer(tmp_path, extension, skip):
    """A range has the type of the layer, not one guessed from the features read."""
    rows = [{name: case[0][i] for name, case in PROPERTIES.items()} for i in range(3)]
    point = {"type": "Point", "coordinates": [1.0, 2.0]}
    features = [{"type": "Feature", "properties": row, "geometry": point} for row in rows]
    if extension == "geojson":
        text = json.dumps({"type": "FeatureCollection", "features": features})
    elif extension == "geojsonl":
        text = "\n".join(map(json.dumps, features))
    else:
        layer = {
            "type": "GeometryCollection",
            "geometries": [{**point, "properties": r} for r in rows],
        }
        text = json.dumps({"type": "Topology", "objects": {"layer": layer}, "arcs": []})
    path = tmp_path / f"lists.{extension}"
    path.write_text(text)
    fields = _fields(path, skip_features=skip)
    for name, (values, ogr, subtype, dtype) in PROPERTIES.items():
        got = fields[name]
        assert got[:2] == (f"OFT{ogr}", f"OFST{subtype}"), name
        if dtype is None:
            assert [json.loads(v) for v in got[3]] == values[skip:]
        else:
            _same(got[3], values[skip:], dtype)


def test_a_json_column_that_holds_arrays_is_json(tmp_path):
    """GDAL types the column, not its values."""
    point = {"type": "Point", "coordinates": [1.0, 2.0]}
    features = [
        {"type": "Feature", "properties": {"v": v}, "geometry": point} for v in ([1, 2], [3])
    ]
    source, path = tmp_path / "lists.geojson", tmp_path / "lists.gpkg"
    source.write_text(json.dumps({"type": "FeatureCollection", "features": features}))
    terrio.convert(str(source), str(path))
    ogr, subtype, dtype, values = _fields(path)["v"]
    assert (ogr, subtype, dtype) == ("OFTString", "OFSTJSON", "object")
    assert [json.loads(v) for v in values] == [[1, 2], [3]]
    assert tpg.read_dataframe(path)["v"].tolist() == [[1, 2], [3]]


def test_columns_given_as_one_name_or_an_iterator(tmp_path):
    """`columns="name"` is the field `name`, as in pyogrio, not those its name contains."""
    path = tmp_path / "names.geojson"
    path.write_text(
        '{"type":"FeatureCollection","features":[{"type":"Feature","geometry":null,'
        '"properties":{"n":1,"a":2,"name":3}}]}'
    )
    for columns, names in (("name", ["name"]), ("n", ["n"]), ("missing", [])):
        assert list(tpg.read_dataframe(path, columns=columns)) == [*names, "geometry"]
    assert list(tpg.read_dataframe(path, columns=iter(["a", "name"]))) == ["a", "name", "geometry"]
