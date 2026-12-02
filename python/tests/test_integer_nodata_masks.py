"""Exact TIFF integer nodata masks, compared with GDAL 3.10.3 and 3.12.1."""

import numpy as np
import pytest

import terrio


def write_integer_tiff(gdal, path, values, nodata):
    """Write a 64-bit integer TIFF with an exact native nodata tag."""
    signed = values.dtype == np.dtype("int64")
    height, width = values.shape
    dataset = gdal.GetDriverByName("GTiff").Create(
        str(path), width, height, 1, gdal.GDT_Int64 if signed else gdal.GDT_UInt64
    )
    band = dataset.GetRasterBand(1)
    band.WriteArray(values)
    if signed:
        band.SetNoDataValueAsInt64(nodata)
    else:
        band.SetNoDataValueAsUInt64(nodata)


def assert_read_matches_mask_band(
    source, band, window, size, overview="NONE", resampling="nearest", algorithm=0
):
    """Compare masks from both Terrio entry points and samples from the combined read."""
    cols, rows = size
    kwargs = dict(buf_xsize=cols, buf_ysize=rows, resample_alg=algorithm)
    expected = band.GetMaskBand().ReadAsArray(*(window or ()), **kwargs)
    options = dict(size=size, band=1, window=window, overview=overview, resampling=resampling)
    samples, masks = source.read_resampled_with_masks(**options)
    expected_samples = band.ReadAsArray(*(window or ()), **kwargs)
    assert samples.dtype == expected_samples.dtype
    assert masks.dtype == expected.dtype
    np.testing.assert_array_equal(source.read_resampled_masks(**options), expected)
    np.testing.assert_array_equal(masks, expected)
    np.testing.assert_array_equal(samples, expected_samples)
    return masks


@pytest.mark.parametrize(
    "dtype,nodata,adjacent",
    [
        ("uint64", 2**64 - 2, 2**64 - 1),
        ("uint64", 2**53 + 1, 2**53),
        ("int64", 2**53 + 1, 2**53),
        ("int64", -(2**53 + 1), -(2**53)),
    ],
)
def test_native_integer_nodata_masks_match_gdal(tmp_path, gdal, dtype, nodata, adjacent):
    path = tmp_path / "integer.tif"
    row = np.array([nodata, adjacent, adjacent, nodata, nodata, 10, 10, nodata], dtype=dtype)
    values = np.tile(row, (4, 1))
    write_integer_tiff(gdal, path, values, nodata)
    reference = gdal.Open(str(path))
    band = reference.GetRasterBand(1)
    source = terrio.open_raster(str(path), lazy=True)
    expected_base = np.where(values == nodata, 0, 255).astype("uint8")
    np.testing.assert_array_equal(
        assert_read_matches_mask_band(source, band, (0, 0, 8, 4), (8, 4)), expected_base
    )
    assert_read_matches_mask_band(source, band, (2, 1, 2, 2), (2, 2))
    assert_read_matches_mask_band(source, band, (2, 1, 2, 2), (4, 4))

    average_mask = assert_read_matches_mask_band(
        source, band, (4, 0, 4, 4), (2, 2), resampling="average", algorithm=gdal.GRIORA_Average
    )
    assert np.all(average_mask == 255)
    source = band = reference = None

    dataset = gdal.Open(str(path), gdal.GA_Update)
    dataset.BuildOverviews("NEAREST", [2])
    dataset = None
    reference = gdal.Open(str(path))
    band = reference.GetRasterBand(1)
    source = terrio.open_raster(str(path), lazy=True)
    assert_read_matches_mask_band(source, band, None, (4, 2), overview="AUTO")
    overview = band.GetOverview(0)
    overview_mask = assert_read_matches_mask_band(source, overview, None, (4, 2), overview=0)
    assert np.unique(overview_mask).tolist() == [0, 255]


def test_native_integer_nodata_masks_on_landsat_samples(tmp_path, data_dir, gdal):
    landsat = data_dir / "landsat7.tif"
    if not landsat.is_file():
        pytest.skip("landsat7.tif is required")
    dataset = gdal.Open(str(landsat))
    band = dataset.GetRasterBand(1)
    source = terrio.open_raster(str(landsat), lazy=True)
    assert_read_matches_mask_band(source, band, (500, 500, 128, 96), (128, 96))

    raw = band.ReadAsArray(100, 100, 128, 96)
    values = raw.astype(np.uint64) + 2**53
    nodata = int(values[0, 0])
    path = tmp_path / "landsat-u64.tif"
    write_integer_tiff(gdal, path, values, nodata)
    reference = gdal.Open(str(path))
    source = terrio.open_raster(str(path), lazy=True)
    mask = assert_read_matches_mask_band(
        source, reference.GetRasterBand(1), (0, 0, 128, 96), (128, 96)
    )
    assert np.unique(mask).tolist() == [0, 255]
