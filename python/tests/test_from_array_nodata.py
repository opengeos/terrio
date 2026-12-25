# SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
# SPDX-License-Identifier: MIT
"""Nodata of `Raster.from_array`: declared only when given, and only when the dtype holds it."""

import warnings

import numpy as np
import pytest

import terrio
from terrio.rio._resample import _resampled
from terrio.rio.enums import Resampling
from terrio.rio.warp import reproject

GT = (0.0, 1.0, 0.0, 2.0, 0.0, -1.0)
INEXACT = (
    "nodata value {} cannot be held exactly by a 64-bit float, as nodata is stored; "
    "the raster has no nodata value"
)


def build(array, nodata=None, **kwargs):
    return terrio.Raster.from_array(array, GT, nodata=nodata, **kwargs)


def dropped(array, nodata):
    """The message of the one warning that building with `nodata` gives, none being declared."""
    with warnings.catch_warnings(record=True) as caught:
        warnings.simplefilter("always")
        raster = build(array, nodata)
    assert [w.category for w in caught] == [UserWarning]
    assert caught[0].filename == __file__
    assert raster.nodata is None
    return str(caught[0].message)


@pytest.fixture
def no_warnings():
    with warnings.catch_warnings():
        warnings.simplefilter("error")
        yield


def test_unset_nodata_is_not_declared_and_pixels_are_kept(no_warnings):
    array = np.array([[np.nan, -9999.0]], dtype="float32")
    raster = build(array)
    assert raster.nodata is None
    np.testing.assert_array_equal(raster.read(1), array)


@pytest.mark.parametrize(
    "dtype, value",
    [
        ("uint8", -9999),
        ("uint8", 256),
        ("uint8", 1.5),
        ("uint8", np.nan),
        ("uint8", 2**53 + 1),
        ("uint64", 2**64),
        ("int64", 2**63),
        ("float32", 1e40),
    ],
)
def test_unholdable_nodata_is_dropped_with_a_warning(dtype, value):
    message = dropped(np.zeros((2, 2), dtype), value)
    assert "cannot be held by" in message and "no nodata value" in message


def test_a_dropped_nodata_masks_nothing():
    with pytest.warns(UserWarning):
        raster = build(np.array([[0, 1], [2, 3]], "uint8"), 1.5)
    np.testing.assert_array_equal(raster.read_resampled_masks((2, 2)), np.full((1, 2, 2), 255))


@pytest.mark.parametrize("wrap", [int, "scalar", "array"])
@pytest.mark.parametrize("dtype, value", [("int64", 2**53 + 1), ("uint64", 2**64 - 2)])
def test_an_integer_nodata_that_f64_cannot_hold_is_dropped(dtype, value, wrap):
    given = value
    if wrap == "scalar":
        given = np.dtype(dtype).type(value)
    elif wrap == "array":
        given = np.array(value, dtype)
    # The dtype may hold it, so the message names the float, with the integer's own digits.
    assert dropped(np.zeros((2, 2), dtype), given) == INEXACT.format(value)


@pytest.mark.parametrize("dtype", ["int64", "uint64"])
def test_the_largest_integer_is_a_nodata_value(dtype, tmp_path, no_warnings):
    top = int(np.iinfo(dtype).max)
    raster = build(np.array([[top, top - 1], [2, 3]], dtype), top)
    path = str(tmp_path / "a.tif")
    terrio.write_raster(raster, path)
    for r in (raster, terrio.open_raster(path)):
        masks = r.read_resampled_masks((2, 2))
        np.testing.assert_array_equal(masks, [[[0, 255], [255, 255]]])


@pytest.mark.parametrize("dtype", ["int64", "uint64"])
def test_an_integer_nodata_that_f64_holds_is_kept(dtype, no_warnings):
    assert build(np.zeros((2, 2), dtype), 2**53).nodata == 2**53


# The last is the lowest float32 as gdalinfo prints it.
@pytest.mark.parametrize("nodata", [0.1, -9999.9, -3.4028235e38])
def test_float32_nodata_is_the_nearest_float32(nodata, tmp_path, no_warnings):
    raster = build(np.array([[nodata, 1], [2, 3]], "float32"), nodata)
    assert raster.nodata == float(np.float32(nodata))
    path = str(tmp_path / "a.map")
    terrio.write_raster(raster, path)
    for r in (raster, terrio.open_raster(path)):
        masks = r.read_resampled_masks((2, 2))
        np.testing.assert_array_equal(masks, [[[0, 255], [255, 255]]])


def test_float64_nodata_is_declared_as_given(no_warnings):
    assert build(np.zeros((2, 2), "float64"), 0.1).nodata == 0.1


def test_complex_nodata_is_checked_against_the_part_type():
    with pytest.warns(UserWarning, match="pixels"):
        raster = build(np.zeros((2, 2), "complex64"), 1.5, complex_dtype="CInt16")
    assert raster.nodata is None


def test_metadata_and_complex_samples_are_kept(no_warnings):
    raster = build(np.full((2, 2), 1 + 2j, "complex64"), -1, metadata={"k": "v"})
    assert dict(raster.metadata)["k"] == "v"
    assert raster.nodata == -1
    np.testing.assert_array_equal(raster.read(1), np.full((2, 2), 1 + 2j))


def test_a_string_nodata_is_a_type_error():
    with pytest.raises(TypeError, match="must be real number"):
        build(np.zeros((2, 2)), "5")


def test_rio_keeps_a_nodata_the_dtype_cannot_hold(tmp_path, no_warnings):
    path = tmp_path / "half.tif"
    profile = dict(driver="GTiff", width=2, height=2, count=1, dtype="uint16", nodata=0.5)
    with terrio.rio.open(
        path, "w", crs="EPSG:32610", transform=(1, 0, 0, 0, -1, 2), **profile
    ) as d:
        d.write(np.ones((1, 2, 2), "uint16"))
    with terrio.rio.open(path) as d:
        assert d.nodata == 0.5


def test_rio_resamples_an_array_with_a_nodata_the_dtype_cannot_hold(no_warnings):
    def read(bands, window, level):
        x, y, w, h = window
        return np.ones((len(bands), h, w), "uint16")

    out = _resampled(read, [1], (4, 4), None, (0, 0, 4, 4), (2, 2), Resampling.average, 0.5)
    np.testing.assert_array_equal(out, np.ones((1, 2, 2)))


def test_rio_reproject_takes_a_nodata_the_dtype_cannot_hold(no_warnings):
    source = np.ones((4, 4), "uint8")
    out = np.zeros((4, 4), "uint8")
    transform = terrio.rio.Affine(1, 0, 500000, 0, -1, 4100000)
    reproject(
        source,
        out,
        src_transform=transform,
        src_crs="EPSG:32610",
        src_nodata=-9999,
        dst_transform=transform,
        dst_crs="EPSG:32610",
    )
    np.testing.assert_array_equal(out, source)


def test_xarray_keeps_a_nodata_that_f64_cannot_hold(no_warnings):
    xr = pytest.importorskip("xarray")
    from terrio.xarray._ops import to_raster

    top = 2**64 - 1
    da = xr.DataArray(
        np.array([[top, 1], [1, 1]], "uint64"),
        dims=("y", "x"),
        coords={"y": [1.5, 0.5], "x": [0.5, 1.5]},
        attrs={"_FillValue": np.uint64(top)},
    )
    masks = to_raster(da).read_resampled_masks((2, 2))
    np.testing.assert_array_equal(masks, [[[0, 255], [255, 255]]])
