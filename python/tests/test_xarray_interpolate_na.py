"""`interpolate_na` with terrio's engine, without SciPy and against `scipy.interpolate.griddata`."""

import sys

import numpy as np
import pytest

xr = pytest.importorskip("xarray")
pytest.importorskip("dask")

import terrio.xarray  # noqa: E402, F401

H, W = 50, 60
METHODS = ["nearest", "linear", "cubic"]


def holes():
    """Valid pixels: scattered holes, a block, and a missing corner."""
    valid = np.random.default_rng(1).random((H, W)) > 0.03
    valid[[0, -1]] = valid[:, [0, -1]] = True  # the border, so the hull lacks only the corner
    valid[20:32, 10:25] = False
    valid[:3, :3] = False
    return valid


def surface(dx=30.0, dy=-30.0):
    """A smooth surface, with its coordinates."""
    x, y = 500_015.0 + np.arange(W) * dx, 4_099_985.0 + np.arange(H) * dy
    col, row = np.meshgrid(np.arange(W), np.arange(H))
    return 300.0 * np.sin(col / 23.0) * np.cos(row / 17.0) + 1500.0, x, y


def array(values, x, y, nodata):
    da = xr.DataArray(values, coords={"y": y, "x": x}, dims=("y", "x"), attrs={"units": "m"})
    return da.terrio.write_crs("EPSG:32611").terrio.write_nodata(nodata)


@pytest.mark.parametrize("nodata", [-9999.0, np.nan])
@pytest.mark.parametrize("method", METHODS)
def test_fills_without_scipy(method, nodata, monkeypatch):
    monkeypatch.setitem(sys.modules, "scipy", None)
    monkeypatch.setitem(sys.modules, "scipy.interpolate", None)
    values, x, y = surface()
    valid = holes()
    da = array(np.where(valid, values, nodata).astype("float32"), x, y, nodata)
    out = da.terrio.interpolate_na(method)
    assert out.dtype == ("float32" if method == "nearest" else "float64")
    assert out.dims == da.dims and out.attrs["units"] == "m"
    assert out.terrio.crs == da.terrio.crs
    np.testing.assert_array_equal(out.values[valid], da.values[valid])
    inside = np.ones_like(valid)
    inside[:3, :3] = method == "nearest"  # outside the convex hull
    error = np.abs(out.values - values)[inside]
    assert error.max() < {"nearest": 100, "linear": 10, "cubic": 1.5}[method]
    if method != "nearest":
        corner = out.values[0, 0]
        assert np.isnan(corner) if np.isnan(nodata) else corner == nodata
    with pytest.raises(ModuleNotFoundError, match="scipy"):
        da.terrio.interpolate_na(method, engine="scipy")


@pytest.mark.parametrize("step", [(30.0, -30.0), (0.1, 0.25)])
def test_nearest_is_as_near_as_scipy(step):
    pytest.importorskip("scipy")
    _, x, y = surface(*step)
    valid = holes()
    # Each pixel's value is its index, which tells which one was taken.
    da = array(np.where(valid, np.arange(H * W).reshape(H, W), -1), x, y, -1)
    distances = []
    for engine in ("terrio", "scipy"):
        # SciPy returns integers as float64.
        rows, cols = np.divmod(da.terrio.interpolate_na(engine=engine).values.astype("int64"), W)
        assert valid[rows, cols].all()
        distances.append(np.hypot(x[cols] - x[None, :], y[rows] - y[:, None]))
    np.testing.assert_allclose(distances[0], distances[1], rtol=0, atol=1e-6 * abs(step[0]))


@pytest.mark.parametrize("step", [(30.0, -30.0), (0.1, 0.25)])
@pytest.mark.parametrize("method", ["linear", "cubic"])
def test_smooth_surface_is_as_accurate_as_scipy(method, step):
    """The engines' triangulations of a grid differ, so their results do, but not their accuracy."""
    pytest.importorskip("scipy")
    values, x, y = surface(*step)
    da = array(np.where(holes(), values, np.nan), x, y, np.nan)
    ours, scipys = (da.terrio.interpolate_na(method, engine=e).values for e in ("terrio", "scipy"))
    # SciPy's rounding can leave out pixels on the hull's edge.
    assert not (np.isnan(ours) & ~np.isnan(scipys)).any()
    assert (np.isnan(ours) != np.isnan(scipys)).sum() <= 2
    for norm in (np.nanmax, np.nanmean):
        assert norm(np.abs(ours - values)) < 1.25 * norm(np.abs(scipys - values))


def test_types_bands_and_datasets():
    values, x, y = surface()
    valid = holes()
    big = np.where(valid, 2**60 + np.arange(H * W).reshape(H, W), 0)
    filled = array(big, x, y, 0).terrio.interpolate_na()
    assert filled.dtype == "int64" and np.isin(filled.values, big[valid]).all()
    # The real and the imaginary parts are interpolated alike.
    data = np.where(valid, values + 2j * values, -1 + 0j)
    out = array(data, x, y, -1).terrio.interpolate_na("linear").values
    np.testing.assert_allclose(out.imag[5:], 2 * out.real[5:])
    one = array(np.where(valid, values, -1), x, y, -1)
    cube = xr.concat([one, one + 0], "band").assign_coords(band=[1, 2]).terrio.write_nodata(-1)
    expected = one.terrio.interpolate_na("linear").values
    np.testing.assert_array_equal(cube.terrio.interpolate_na("linear").values, [expected] * 2)
    ds = one.to_dataset(name="dem").terrio.interpolate_na("linear")
    np.testing.assert_array_equal(ds["dem"].values, expected)


@pytest.mark.parametrize("dtype", ["uint8", "float32", "complex64"])
@pytest.mark.parametrize("method", METHODS)
def test_dtype_does_not_depend_on_the_valid_pixels(method, dtype):
    _, x, y = surface()
    some = np.where(holes(), 7, 0).astype(dtype)
    wide = "complex128" if dtype == "complex64" else "float64"
    for values in (some, np.zeros_like(some)):
        out = array(values, x, y, 0).terrio.interpolate_na(method)
        assert out.dtype == (dtype if method == "nearest" else wide)


def test_nothing_to_use_and_bad_arguments():
    values, x, y = surface()
    empty = array(np.full((H, W), -1.0), x, y, -1)
    full = array(values, x, y, -1)
    for method in METHODS:
        assert (empty.terrio.interpolate_na(method).values == -1).all()
        np.testing.assert_array_equal(full.terrio.interpolate_na(method).values, values)
    with pytest.raises(ValueError, match="method"):
        full.terrio.interpolate_na("quintic")
    with pytest.raises(ValueError, match="engine"):
        full.terrio.interpolate_na(engine="gdal")
