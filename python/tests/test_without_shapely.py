"""What works without Shapely: all but the calls that return its geometries."""

import sys

import numpy as np
import pytest

import terrio.pyogrio as tpg


@pytest.fixture(autouse=True)
def no_shapely(monkeypatch):
    for name in [n for n in sys.modules if n == "shapely" or n.startswith("shapely.")]:
        monkeypatch.delitem(sys.modules, name)
    monkeypatch.setitem(sys.modules, "shapely", None)


def layer(tmp_path, name, *wkts):
    path = tmp_path / f"{name}.csv"
    path.write_text("id,WKT\n" + "".join(f'{i},"{wkt}"\n' for i, wkt in enumerate(wkts)))
    return str(path)


@pytest.mark.parametrize(
    ("wkts", "geometry_type", "bounds"),
    [
        (["POINT (1 2)", "POINT (3 0)"], "Point", (1, 0, 3, 2)),
        (["POINT (1 2)", "POINT Z (3 4 5)"], "Point Z", (1, 2, 3, 4)),
        (["POINT (1 2)", "LINESTRING (0 0, 5 6)"], "Unknown", (0, 0, 5, 6)),
        (["POLYGON ((0 0, 4 0, 4 4, 0 0))", ""], "Polygon", (0, 0, 4, 4)),
        (["CIRCULARSTRING (0 0, 1 1, 2 0)"], "LineString", (0, 0, 2, 1)),
        (["CURVEPOLYGON (CIRCULARSTRING (0 0, 2 2, 4 0, 2 -2, 0 0))"], "Polygon", (0, -2, 4, 2)),
        (["GEOMETRYCOLLECTION (POINT (1 2), POINT (9 1))"], "GeometryCollection", (1, 1, 9, 2)),
        # Shapely cannot represent this line: GDAL counts it.
        (["LINESTRING (7 8)", "POINT (1 2)"], "Unknown", (1, 2, 7, 8)),
        (["", ""], None, None),
        ([], None, None),
    ],
)
def test_layer_type_and_bounds(tmp_path, wkts, geometry_type, bounds):
    path = layer(tmp_path, "layer", *wkts)
    info = tpg.read_info(path)
    assert info["geometry_type"] == geometry_type
    assert info["features"] == len(wkts)
    if bounds is None:
        assert info["total_bounds"] is None
    else:
        assert info["total_bounds"] == pytest.approx(bounds)
    assert tpg.list_layers(path).tolist() == [["layer", geometry_type]]


def test_zonal_statistics():
    xr = pytest.importorskip("xarray")
    pytest.importorskip("dask")
    import terrio.xarray

    zone = "POLYGON ((0 0, 2 0, 2 2, 0 2, 0 0))"
    coords = {"y": [3.5, 2.5, 1.5, 0.5], "x": [0.5, 1.5, 2.5, 3.5]}
    da = xr.DataArray(np.ones((4, 4), "float32"), coords=coords, dims=("y", "x"))
    da = da.terrio.write_crs("EPSG:32611")
    stats = da.terrio.zonal_stats(zone, stats=["count"])
    assert [v for k, v in stats.columns().items() if k.endswith("count")] == [[4]]
    cube = xr.concat([da, da], "time")
    with pytest.raises(ImportError, match=r"terrio\[zonal\]"):
        cube.terrio.zonal_stats(zone, stats=["count"])
    stats = cube.chunk().terrio.zonal_stats(zone, stats=["count"], geometry_format="wkb")
    assert stats.values.ravel().tolist() == [4, 4]
    assert stats.geometry.values.tolist() == [terrio.Geometry.from_wkt(zone).to_wkb()]
    encoded = stats.rename("n").terrio.encode_geometry()
    with pytest.raises(ImportError, match="geometry_format='wkb'"):
        encoded.terrio.decode_geometry()
    xr.testing.assert_equal(encoded.terrio.decode_geometry("wkb")["n"], stats)
    for gap in (None, np.nan, np.float64("nan"), np.float32("nan")):
        geometry = np.array([*stats.geometry.values, gap], dtype=object)
        gaps = xr.DataArray(np.ones(2), coords={"geometry": geometry}, dims="geometry", name="n")
        with pytest.raises(ValueError, match="geometry 1 is missing"):
            gaps.terrio.encode_geometry()
