"""`interpolate_na` with terrio's engine, without SciPy and against `scipy.interpolate.griddata`."""

import sys

import numpy as np
import pytest

xr = pytest.importorskip("xarray")
pytest.importorskip("dask")

import terrio  # noqa: E402
import terrio.xarray  # noqa: E402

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


@pytest.mark.parametrize("method", METHODS)
def test_coordinates_in_any_order(method):
    """Reversed, stepped (not contiguous in memory), shuffled and repeated coordinates."""
    values, x, y = surface()
    da = array(np.where(holes(), values, -1), x, y, -1)
    filled = da.terrio.interpolate_na(method).values
    order = np.random.default_rng(2).permutation(W)
    np.testing.assert_allclose(
        da.isel(x=order).terrio.interpolate_na(method).values, filled[:, order], atol=1e-6
    )
    twice = np.r_[order, order[:5]]
    np.testing.assert_allclose(
        da.isel(x=twice).terrio.interpolate_na(method).values, filled[:, twice], atol=1e-6
    )
    step = da.isel(x=slice(None, None, 2), y=slice(None, None, -1))
    assert not step.x.values.flags.contiguous
    copied = step.assign_coords(x=step.x.values.copy(), y=step.y.values.copy())
    np.testing.assert_array_equal(
        step.terrio.interpolate_na(method).values, copied.terrio.interpolate_na(method).values
    )
    if method == "nearest":  # as with SciPy, which takes them too
        pytest.importorskip("scipy")
        scipys = da.isel(x=order).terrio.interpolate_na(method, engine="scipy")
        assert scipys.shape == da.shape


def test_valid_pixels_on_a_line():
    interpolate = pytest.importorskip("scipy.interpolate")
    known = np.array([0, 1, 3, 4, 7])
    row = np.full((3, 9), np.nan)
    row[1, known] = [1.0, 2.0, 0.0, 5.0, 3.0]
    da = array(row, 100 + 30.0 * np.arange(9), -30.0 * np.arange(3), np.nan)
    at = np.arange(8)
    spline = interpolate.CubicSpline(known, row[1, known], bc_type="natural")(at)
    for method, expected in [("linear", np.interp(at, known, row[1, known])), ("cubic", spline)]:
        out = da.terrio.interpolate_na(method).values
        np.testing.assert_allclose(out[1, :8], expected, atol=1e-12)
        assert np.isnan(out[[0, 2]]).all() and np.isnan(out[1, 8])


def test_holes_of_a_long_line():
    """Only the points near the holes are used, which must not show."""
    interpolate = pytest.importorskip("scipy.interpolate")
    row = np.full((3, 300), np.nan)
    row[1] = np.random.default_rng(3).random(300) * 100
    known = np.setdiff1d(np.arange(300), [20, 21, 22, 150, 260])
    spline = interpolate.CubicSpline(known, row[1, known], bc_type="natural")(np.arange(300))
    row[1, np.setdiff1d(np.arange(300), known)] = np.nan
    da = array(row, 100 + 30.0 * np.arange(300), -30.0 * np.arange(3), np.nan)
    out = da.terrio.interpolate_na("cubic").values
    np.testing.assert_allclose(out[1], spline, atol=1e-6)


@pytest.mark.parametrize("method", METHODS)
def test_function_agrees_with_the_accessor(method, tmp_path):
    values, x, y = surface(dy=-20.0)
    da = array(np.where(holes(), values, -9999).astype("float32"), x, y, -9999)
    path, filled = str(tmp_path / "holes.tif"), str(tmp_path / "filled.tif")
    da.terrio.to_raster(path)
    expected = da.terrio.interpolate_na(method)
    out = terrio.interpolate_na(path, filled, method=method)
    np.testing.assert_array_equal(out.read(1), expected.values)
    assert out.read(1).dtype == expected.dtype and out.nodata == -9999
    assert out.transform == terrio.open_raster(path).transform
    np.testing.assert_array_equal(terrio.open_raster(filled).read(1), out.read(1))
    # The mask overrides nodata.
    mask = terrio.Raster.from_array(np.ones((H, W), dtype="uint8"), out.transform)
    same = terrio.interpolate_na(path, mask=mask, method=method)
    np.testing.assert_array_equal(same.read(1), da.values)
    with pytest.raises(terrio.errors.InvalidArgumentError, match="nearest, linear, cubic"):
        terrio.interpolate_na(path, method="quintic")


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
    with pytest.raises(ValueError, match="finite"):
        full.assign_coords(x=np.where(x == x[3], np.nan, x)).terrio.interpolate_na()


@pytest.mark.parametrize("dtype", ["float32", "complex64"])
@pytest.mark.parametrize("method", METHODS)
def test_nan_pixels(method, dtype):
    """NaN pixels beside a numeric nodata value are data by default, and filled on request."""
    values, x, y = surface()
    valid = holes()
    nan = np.zeros_like(valid)
    nan[5, 40:44] = nan[20:32, 24] = True  # alone, and in the block of nodata pixels
    data = np.where(valid, values, -9999).astype(dtype)
    expected = array(np.where(nan, -9999, data), x, y, -9999.0).terrio.interpolate_na(method)
    data[nan] = np.nan
    da = array(data, x, y, -9999.0)
    out = da.terrio.interpolate_na(method, nan_missing=True)
    assert out.dtype == expected.dtype
    np.testing.assert_array_equal(out.values, expected.values)
    assert np.isnan(da.terrio.interpolate_na(method).values).sum() >= nan.sum()
    # The same without NaN pixels, and when the nodata value is NaN itself.
    masked = array(np.where(valid, data, np.nan), x, y, np.nan)
    np.testing.assert_array_equal(
        masked.terrio.interpolate_na(method, nan_missing=True).values,
        masked.terrio.interpolate_na(method).values,
    )
    both = xr.Dataset({"a": da, "b": da}).terrio.interpolate_na(method, nan_missing=True)
    np.testing.assert_array_equal(both["b"].values, expected.values)


@pytest.mark.parametrize("method", METHODS)
def test_nan_pixels_of_rasters_and_scipy(method, tmp_path):
    values, x, y = surface()
    data = np.where(holes(), values, -9999).astype("float32")
    data[5, 40:44] = np.nan
    da = array(data, x, y, -9999.0)
    expected = da.terrio.interpolate_na(method, nan_missing=True).values
    path = str(tmp_path / "nan.tif")
    da.terrio.to_raster(path)
    out = terrio.interpolate_na(path, method=method, nan_missing=True)
    np.testing.assert_allclose(out.read(1), expected, rtol=1e-6)
    pytest.importorskip("scipy.interpolate")
    scipys = da.terrio.interpolate_na(method, engine="scipy", nan_missing=True).values
    assert not np.isnan(scipys).any()
