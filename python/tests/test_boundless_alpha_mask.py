"""Regression tests for boundless reads of alpha-masked rasters omitting the alpha band."""

import numpy as np
import pytest

import terrio.rio as rio
from terrio.rio import _boundless
from terrio.rio.enums import ColorInterp, MaskFlags, Resampling
from terrio.rio.transform import from_origin
from terrio.rio.windows import Window


def _write_rgba(tmp_path, name="rgba.tif", dtype="uint8"):
    path = tmp_path / name
    pixels = np.zeros((4, 4, 4), dtype)
    scale = 257 if dtype == "uint16" else 1
    pixels[:3] = (np.arange(16, dtype=dtype).reshape(4, 4) * 10 + 5) * scale
    pixels[3] = 65535 if dtype == "uint16" else 255
    pixels[3, 0, 0] = 0
    with rio.open(
        path,
        "w",
        driver="GTiff",
        width=4,
        height=4,
        count=4,
        dtype=dtype,
        crs="EPSG:4326",
        transform=from_origin(0, 4, 1, 1),
        photometric="RGB",
        alpha="YES",
    ) as dst:
        dst.write(pixels)
    return path, pixels


def _write_gray_alpha(tmp_path, name="ga.tif", dtype="uint8"):
    path = tmp_path / name
    pixels = np.zeros((2, 4, 4), dtype)
    scale = 257 if dtype == "uint16" else 1
    pixels[0] = (np.arange(16, dtype=dtype).reshape(4, 4) * 10 + 5) * scale
    pixels[1] = 65535 if dtype == "uint16" else 255
    pixels[1, 0, 0] = 0
    pixels[1, 3, 3] = 128
    with rio.open(
        path,
        "w",
        driver="GTiff",
        width=4,
        height=4,
        count=2,
        dtype=dtype,
        crs="EPSG:4326",
        transform=from_origin(0, 4, 1, 1),
        photometric="MINISBLACK",
        alpha="YES",
    ) as dst:
        dst.write(pixels)
    return path, pixels


@pytest.mark.parametrize("dtype", ["uint8", "uint16"])
def test_boundless_masked_colour_bands_of_rgba(tmp_path, dtype):
    """Reading colour bands of an RGBA raster with boundless=True, masked=True masks by alpha."""
    path, pixels = _write_rgba(tmp_path, f"rgba_{dtype}.tif", dtype=dtype)
    with rio.open(path) as src:
        assert [c for c in src.colorinterp] == [
            ColorInterp.red,
            ColorInterp.green,
            ColorInterp.blue,
            ColorInterp.alpha,
        ]
        assert set(src.mask_flag_enums[0]) == {MaskFlags.per_dataset, MaskFlags.alpha}

        all_four = src.read([1, 2, 3, 4], window=Window(-2, -2, 8, 8), boundless=True, masked=True)
        rgb_pad = src.read([1, 2, 3], window=Window(-2, -2, 8, 8), boundless=True, masked=True)
        assert rgb_pad.shape == (3, 8, 8)
        assert int(np.ma.count_masked(rgb_pad)) == 3 * 49
        assert np.array_equal(np.ma.getdata(rgb_pad), np.ma.getdata(all_four[:3]))
        assert np.array_equal(np.ma.getmaskarray(rgb_pad), np.ma.getmaskarray(all_four[:3]))

        rgb_in = src.read([1, 2, 3], window=Window(0, 0, 4, 4), boundless=True, masked=True)
        assert rgb_in.shape == (3, 4, 4)
        assert int(np.ma.count_masked(rgb_in)) == 3
        assert np.array_equal(np.ma.getdata(rgb_in), pixels[:3])
        expected_in_mask = np.zeros((3, 4, 4), bool)
        expected_in_mask[:, 0, 0] = True
        assert np.array_equal(np.ma.getmaskarray(rgb_in), expected_in_mask)

        single = src.read(1, window=Window(-2, -2, 8, 8), boundless=True, masked=True)
        assert single.shape == (8, 8)
        assert int(np.ma.count_masked(single)) == 49
        assert np.array_equal(np.ma.getdata(single), np.ma.getdata(all_four[0]))
        assert np.array_equal(np.ma.getmaskarray(single), np.ma.getmaskarray(all_four[0]))

        dup = src.read([2, 2], window=Window(-2, -2, 8, 8), boundless=True, masked=True)
        assert dup.shape == (2, 8, 8)
        assert np.array_equal(np.ma.getdata(dup[0]), np.ma.getdata(all_four[1]))
        assert np.array_equal(np.ma.getdata(dup[1]), np.ma.getdata(all_four[1]))
        assert np.array_equal(np.ma.getmaskarray(dup[0]), np.ma.getmaskarray(all_four[1]))
        assert np.array_equal(np.ma.getmaskarray(dup[1]), np.ma.getmaskarray(all_four[1]))


@pytest.mark.parametrize("dtype", ["uint8", "uint16"])
def test_boundless_masked_gray_band_of_gray_alpha(tmp_path, dtype):
    """Reading band 1 of a 2-band Gray+Alpha raster masks by band 2 without raising."""
    path, _ = _write_gray_alpha(tmp_path, f"ga_{dtype}.tif", dtype=dtype)
    with rio.open(path) as src:
        both = src.read([1, 2], window=Window(-1, -1, 6, 6), boundless=True, masked=True)
        band1 = src.read(1, window=Window(-1, -1, 6, 6), boundless=True, masked=True)
        assert band1.shape == (6, 6)
        assert int(np.ma.count_masked(band1)) == 21
        assert np.array_equal(np.ma.getdata(band1), np.ma.getdata(both[0]))
        assert np.array_equal(np.ma.getmaskarray(band1), np.ma.getmaskarray(both[0]))


@pytest.mark.parametrize("resampling", [Resampling.bilinear, Resampling.cubic])
@pytest.mark.parametrize("masked", [False, True])
def test_boundless_resampled_colour_bands_match_alpha_masked_read(tmp_path, resampling, masked):
    """Resampled boundless reads of colour bands use the alpha mask without cache key collision."""
    path, _ = _write_rgba(tmp_path, "rgba_rs.tif")
    with rio.open(path) as src:
        all_four = src.read(
            [1, 2, 3, 4],
            window=Window(-2, -2, 8, 8),
            out_shape=(4, 12, 12),
            boundless=True,
            masked=masked,
            resampling=resampling,
        )
        rgb = src.read(
            [1, 2, 3],
            window=Window(-2, -2, 8, 8),
            out_shape=(3, 12, 12),
            boundless=True,
            masked=masked,
            resampling=resampling,
        )
        assert rgb.shape == (3, 12, 12)
        if masked:
            assert np.array_equal(np.ma.getdata(rgb), np.ma.getdata(all_four[:3]))
            assert np.array_equal(np.ma.getmaskarray(rgb), np.ma.getmaskarray(all_four[:3]))
        else:
            assert np.array_equal(rgb, all_four[:3])


def test_boundless_source_reads_are_batched_and_alpha_read_once_per_call(tmp_path, monkeypatch):
    """`_source_read` batches requested bands and reads an unrequested alpha band once per call."""
    path, _ = _write_rgba(tmp_path, "rgba_cache.tif")
    calls: list[list[int]] = []
    orig_raster_io = _boundless.raster_io

    def recording_raster_io(read, bands, *args, **kwargs):
        calls.append(list(bands))
        return orig_raster_io(read, bands, *args, **kwargs)

    monkeypatch.setattr(_boundless, "raster_io", recording_raster_io)

    with rio.open(path) as src:
        calls.clear()
        src.read([1, 2, 3], window=Window(-2, -2, 8, 8), boundless=True, masked=True)
        assert calls == [[1, 2, 3], [4]]

        calls.clear()
        src.read([1, 2, 3, 4], window=Window(-2, -2, 8, 8), boundless=True, masked=True)
        assert calls == [[1, 2, 3, 4]]

        calls.clear()
        src.read([2, 2], window=Window(-2, -2, 8, 8), boundless=True, masked=True)
        assert calls == [[2], [4]]
