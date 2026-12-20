"""`open_rasterio` of a `terrio.rio.vrt.WarpedVRT`, against rioxarray's of rasterio's."""

import contextlib
import pickle

import numpy as np
import pytest
from affine import Affine

xr = pytest.importorskip("xarray")
pytest.importorskip("dask")
rioxarray = pytest.importorskip("rioxarray")
pytest.importorskip("rasterio")

import rasterio  # noqa: E402
import rasterio.enums  # noqa: E402
import rasterio.vrt  # noqa: E402

import terrio.rio as trio  # noqa: E402
import terrio.xarray as txr  # noqa: E402
from terrio.rio.vrt import WarpedVRT  # noqa: E402

pytestmark = pytest.mark.usefixtures("gdal_warp_grid")

UTM = Affine(30, 0, 500000, 0, -30, 5000000)
GRID = dict(
    crs="EPSG:4326", transform=Affine(0.0004, 0, 8.99, 0, -0.0004, 45.12), width=70, height=50
)

# The inputs that vary: output grid (crs only, or the grid given), resampling, nodata (none, the
# source's, or another for the output) and the bands (one or several).
CASES = {
    "crs-nearest": dict(crs="EPSG:4326"),
    "crs-bilinear": dict(crs="EPSG:4326", resampling="bilinear"),
    "grid-cubic": dict(**GRID, resampling="cubic"),
    "nodata-nearest": dict(crs="EPSG:3857", src_nodata=-9999.0, nodata=-1.0),
    "src-nodata-bilinear": dict(**GRID, resampling="bilinear", src_nodata=-9999.0),
}


@pytest.fixture(scope="module")
def paths(tmp_path_factory):
    out = {}
    rng = np.random.default_rng(1)
    for count in (1, 3):
        data = rng.uniform(1, 100, (count, 64, 48)).astype("float32")
        data[:, 10:14, 20:30] = -9999.0
        path = tmp_path_factory.mktemp("warped") / f"src{count}.tif"
        with trio.open(
            path,
            "w",
            driver="GTiff",
            width=48,
            height=64,
            count=count,
            dtype="float32",
            crs="EPSG:32632",
            transform=UTM,
            nodata=-9999.0,
            tiled=True,
            blockxsize=16,
            blockysize=16,
        ) as dst:
            dst.write(data)
        out[count] = str(path)
    return out


def _resampling(kwargs, module):
    kwargs = dict(kwargs)
    if "resampling" in kwargs:
        kwargs["resampling"] = module.Resampling[kwargs["resampling"]]
    return kwargs


@pytest.mark.parametrize("masked", [False, True])
@pytest.mark.parametrize("chunks", [None, {"x": 32, "y": 32}, True])
@pytest.mark.parametrize("count", [1, 3])
@pytest.mark.parametrize("case", CASES)
def test_open_rasterio_warped_vrt_matches_rioxarray(paths, case, count, chunks, masked):
    kwargs = CASES[case]
    with (
        rasterio.open(paths[count]) as src,
        rasterio.vrt.WarpedVRT(src, **_resampling(kwargs, rasterio.enums)) as ref_vrt,
    ):
        expected = rioxarray.open_rasterio(ref_vrt, chunks=chunks, masked=masked).load()
    with trio.open(paths[count]) as src, WarpedVRT(src, **_resampling(kwargs, trio.enums)) as vrt:
        got = txr.open_rasterio(vrt, chunks=chunks, masked=masked)
        assert (got.chunks is not None) == (chunks is not None)
        got = got.load()
    assert got.shape == expected.shape
    xr.testing.assert_allclose(got, expected, rtol=1e-6, atol=1e-4)
    assert got.terrio.transform().almost_equals(expected.rio.transform())
    assert got.terrio.crs == expected.rio.crs
    assert got.terrio.nodata == expected.rio.nodata or (
        np.isnan(got.terrio.nodata) and np.isnan(expected.rio.nodata)
    )
    assert got.dtype == expected.dtype


def test_open_rasterio_warped_vrt_windows_and_limits(paths):
    with contextlib.ExitStack() as enter, trio.open(paths[1]) as src, WarpedVRT(src, **GRID) as vrt:
        whole = vrt.read(1)
        da = txr.open_rasterio(vrt, chunks={"x": 32, "y": 32})
        # A window of the array reads that window of the VRT.
        np.testing.assert_array_equal(da[0, 5:20, 7:50].values, whole[5:20, 7:50])
        # Two VRTs of one source give arrays of their own, with names of their own.
        other = enter.enter_context(WarpedVRT(src, crs="EPSG:3857"))
        other_da = txr.open_rasterio(other, chunks={"x": 32, "y": 32})
        assert set(da.data.__dask_graph__().layers).isdisjoint(
            other_da.data.__dask_graph__().layers
        )
        assert other_da.shape != da.shape
        with pytest.raises(TypeError, match="cannot be pickled"):
            pickle.dumps(da.data)
        with pytest.raises(ValueError, match="overview_level"):
            txr.open_rasterio(vrt, overview_level=0)
        # Clipping does not reopen a file by the VRT's name.
        box = {
            "type": "Polygon",
            "coordinates": [[[8.995, 45.1], [9.005, 45.1], [9.005, 45.11], [8.995, 45.11]]],
        }
        clipped = da.terrio.clip([box], crs="EPSG:4326", drop=True, from_disk=True)
        assert clipped.shape[1:] != da.shape[1:]
    with pytest.raises(TypeError, match="not rasterio.vrt.WarpedVRT"):
        with rasterio.open(paths[1]) as src, rasterio.vrt.WarpedVRT(src, crs="EPSG:4326") as v:
            txr.open_rasterio(v)


def test_a_vrt_opened_where_a_freed_one_was_gets_names_of_its_own(paths):
    """CPython reuses a freed object's id: arrays of a new VRT must not take the old one's names."""
    import gc

    with trio.open(paths[1]) as src:
        seen = {}
        for i in range(40):
            crs = "EPSG:3857" if i % 2 else GRID.get("crs", "EPSG:4326")
            with WarpedVRT(src, crs=crs) as vrt:
                da = txr.open_rasterio(vrt, chunks={"x": 32, "y": 32})
                name = da.data.name
                assert seen.get(name, crs) == crs, f"{name} named arrays of two grids"
                seen[name] = crs
                del da
            gc.collect()


def test_arrays_read_through_one_vrt_share_its_lock(paths):
    """Its block cache is not thread-safe: two arrays of one VRT computed at once take turns."""
    from terrio.xarray import _io

    with contextlib.ExitStack() as enter, trio.open(paths[1]) as src, WarpedVRT(src, **GRID) as vrt:
        other = enter.enter_context(WarpedVRT(src, crs="EPSG:3857"))
        first, second = _io._WarpedPool(vrt), _io._WarpedPool(vrt)
        # Two VRTs of one source read its one Raster, and a VRT of a VRT the inner one's cache.
        outer = enter.enter_context(WarpedVRT(vrt, crs="EPSG:3857"))
        assert first._lock is second._lock is _io._WarpedPool(other)._lock
        assert _io._WarpedPool(outer)._lock is first._lock
        a = txr.open_rasterio(vrt, chunks={"x": 16, "y": 16})
        b = txr.open_rasterio(vrt, chunks={"x": 16, "y": 16})
        np.testing.assert_array_equal((a - b).compute(scheduler="threads").values, 0)
        # Arrays of two VRTs of one source computed at once, as one at a time.
        c = txr.open_rasterio(other, chunks={"x": 16, "y": 16})
        both = a.sum() + c.sum()
        assert both.compute(scheduler="threads") == both.compute(scheduler="synchronous")
