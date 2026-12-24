"""The type of integer fields through `terrio.pyogrio`: the one the file declares. The types
expected are those pyogrio 0.13 gives with GDAL 3.12.4 for the GeoPackage and the FlatGeobuf."""

import numpy as np
import pytest

gpd = pytest.importorskip("geopandas")
pd = pytest.importorskip("pandas")
pytest.importorskip("pyarrow")

import shapely  # noqa: E402

import terrio  # noqa: E402
import terrio.pyogrio as tpg  # noqa: E402

N = 5


@pytest.fixture(scope="module", params=["parquet", "gpkg", "fgb"])
def path(request, tmp_path_factory):
    folder = tmp_path_factory.mktemp("integers")
    frame = gpd.GeoDataFrame(
        {
            "small": np.arange(N, dtype="int64"),
            "large": np.array([1, 2, 3, 4, 2**40]),
            "narrow": np.arange(N, dtype="int32"),
            "missing": pd.array([1, 2, None, 4, 5], dtype="Int64"),
        },
        geometry=[shapely.Point(i, i) for i in range(N)],
        crs=4326,
    )
    frame.to_parquet(folder / "all.parquet")
    out = folder / f"all.{request.param}"
    if request.param != "parquet":
        terrio.convert(str(folder / "all.parquet"), str(out))
    return out


@pytest.mark.parametrize(
    "kwargs,count",
    [
        ({}, 5),
        ({"max_features": 2}, 2),
        ({"skip_features": 3}, 2),
        ({"where": "small < 2"}, 2),
        ({"where": "small > 100"}, 0),
    ],
)
def test_a_64_bit_field_is_int64_whatever_its_values(path, kwargs, count):
    read = tpg.read_dataframe(path, **kwargs)
    types = {name: str(read[name].dtype) for name in read.columns[:-1]}
    # NumPy has no missing integer: reals stand for a field with one, as in pyogrio.
    missing = "float64" if 2 in set(read["small"]) else "int64"
    assert types == {"small": "int64", "large": "int64", "narrow": "int32", "missing": missing}
    assert len(read) == count
    assert list(read["small"] * 2**31) == [int(i) * 2**31 for i in read["small"]]


def test_read_info_gives_the_same_types(path):
    info = tpg.read_info(path)
    types = dict(zip(info["fields"], info["ogr_types"], strict=True))
    assert types == {
        "small": "OFTInteger64",
        "large": "OFTInteger64",
        "narrow": "OFTInteger",
        "missing": "OFTInteger64",
    }
