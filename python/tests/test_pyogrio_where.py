"""`terrio.pyogrio.read_dataframe(where=...)`: GDAL's attribute filter, before the feature range."""

import json

import pytest

gpd = pytest.importorskip("geopandas")
shapely = pytest.importorskip("shapely")

import terrio  # noqa: E402
import terrio.pyogrio as tpg  # noqa: E402

N = [1, 2, 3, 4, 5, 6, 7]
NAMES = ["alpha", "Apple", "beta", None, "b", "gamma", None]
FORMATS = ["gpkg", "shp", "geojson", "fgb"]

# (where, the Python test of a row (n, name), read_dataframe's other arguments)
CASES = [
    ("n > 4", lambda n, s: n > 4, {}),
    ("name IS NULL", lambda n, s: s is None, {}),
    ("name = 'b' OR n = 1", lambda n, s: s == "b" or n == 1, {}),
    ("n IN (1, 3, 5)", lambda n, s: n in (1, 3, 5), {}),
    ("n >= 2 AND n < 6", lambda n, s: 2 <= n < 6, {"skip_features": 1, "max_features": 2}),
    ("n > 2", lambda n, s: n > 2, {"skip_features": 10}),
    ("n > 100", lambda n, s: False, {}),
    ("n > 2", lambda n, s: n > 2, {"columns": ["name"]}),
    ("n > 2", lambda n, s: n > 2, {"read_geometry": False}),
    ("n > 2", lambda n, s: n > 2, {"fid_as_index": True}),
    # The points are at (n - 1, n - 1): the box holds n = 2 to 5.
    ("n > 2", lambda n, s: 2 < n <= 5, {"bbox": (0.5, 0.5, 4.5, 4.5), "max_features": 2}),
]


@pytest.fixture(scope="module")
def files(tmp_path_factory):
    d = tmp_path_factory.mktemp("where")
    features = [
        {
            "type": "Feature",
            "properties": {"n": n, "name": s},
            "geometry": {"type": "Point", "coordinates": [i, i]},
        }
        for i, (n, s) in enumerate(zip(N, NAMES, strict=True))
    ]
    out = {"geojson": str(d / "t.geojson")}
    with open(out["geojson"], "w") as f:
        json.dump({"type": "FeatureCollection", "features": features}, f)
    for ext in ("gpkg", "shp", "fgb"):
        out[ext] = str(d / f"t.{ext}")
        terrio.convert(out["geojson"], out[ext])
    return out


def _names(df):
    return [None if v is None or v != v else v for v in df["name"]]


def _rows(df):
    return list(zip(df["n"], _names(df), strict=True))


@pytest.mark.filterwarnings("ignore")
@pytest.mark.parametrize("ext", FORMATS)
@pytest.mark.parametrize(("where", "test", "kwargs"), CASES)
def test_where_keeps_matching_features_before_the_range(files, ext, where, test, kwargs):
    """The rows are those of the whole layer that match, then skipped and limited, as GDAL does."""
    full = tpg.read_dataframe(files[ext])
    keep = [i for i, (n, s) in enumerate(_rows(full)) if test(n, s)]
    skip, limit = kwargs.get("skip_features", 0), kwargs.get("max_features")
    keep = keep[skip:][:limit] if limit else keep[skip:]
    df = tpg.read_dataframe(files[ext], where=where, **kwargs)
    columns = kwargs.get("columns")
    expected = full.iloc[keep]
    if columns is not None:
        assert [c for c in df.columns if c != "geometry"] == columns
        assert _names(df) == _names(expected)
    else:
        assert _rows(df) == _rows(expected)
    assert isinstance(df, gpd.GeoDataFrame) == kwargs.get("read_geometry", True)
    if kwargs.get("fid_as_index"):
        assert list(df.index) == list(tpg.read_dataframe(files[ext], fid_as_index=True).index[keep])


@pytest.mark.parametrize("ext", FORMATS)
def test_an_empty_where_keeps_every_feature(files, ext):
    assert len(tpg.read_dataframe(files[ext], where="")) == len(N)


@pytest.mark.parametrize("where", [False, 0])
def test_a_falsy_non_string_where_is_rejected(files, where):
    with pytest.raises(TypeError):
        tpg.read_dataframe(files["geojson"], where=where)


@pytest.mark.parametrize("ext", FORMATS)
@pytest.mark.parametrize("where", ["nosuch > 1", "n >>> 1"])
def test_a_where_that_does_not_parse_or_names_no_field_is_a_value_error(files, ext, where):
    with pytest.raises(ValueError, match="Invalid SQL query"):
        tpg.read_dataframe(files[ext], where=where)


def test_where_on_geoparquet_takes_the_general_reader(tmp_path):
    pytest.importorskip("pyarrow")
    path = str(tmp_path / "t.parquet")
    gpd.GeoDataFrame(
        {"n": N, "name": NAMES}, geometry=[shapely.Point(i, i) for i in range(len(N))], crs=4326
    ).to_parquet(path)
    expected = tpg.read_dataframe(path).iloc[4:].reset_index(drop=True)
    for use_arrow in (False, True):
        df = tpg.read_dataframe(path, where="n > 4", use_arrow=use_arrow)
        assert _rows(df) == _rows(expected)
        assert df.crs == expected.crs
        assert df.geometry.equals(expected.geometry)


@pytest.fixture(scope="module")
def pyogrio():
    import importlib

    mod = pytest.importorskip("pyogrio")
    if mod is tpg or getattr(mod, "__terrio_version__", None):
        pytest.skip("pyogrio is terrio.pyogrio here")
    return importlib.import_module("pyogrio")


@pytest.mark.filterwarnings("ignore")
@pytest.mark.parametrize("ext", ["gpkg", "shp", "geojson"])
@pytest.mark.parametrize(
    "where",
    [c[0] for c in CASES] + ["name LIKE 'a%'", "name <> 'beta'", "NOT (n > 3)", "n % 2 = 0"],
)
def test_where_parity(pyogrio, files, ext, where):
    """Same rows as pyogrio over GDAL, which filters with SQLite for GeoPackage, OGR SQL else."""
    if ext == "gpkg" and "LIKE" in where:
        pytest.skip("SQLite's LIKE ignores case; OGR SQL's, which terrio follows, does not")
    ours = tpg.read_dataframe(files[ext], where=where)
    theirs = pyogrio.read_dataframe(files[ext], where=where)
    assert _rows(ours) == _rows(theirs)
