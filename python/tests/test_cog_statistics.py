# SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
# SPDX-License-Identifier: MIT
"""COG `STATISTICS` creation option (`AUTO`, `YES`, `NO`) and unknown creation-option warnings.

Reference: GDAL 3.12.1 COG and GTiff drivers (`STATISTICS=YES/NO/AUTO` writes, strips or keeps
`STATISTICS_*` band items in `GDAL_METADATA`; unknown creation options warn).
"""

import warnings

import numpy as np
import pytest
from affine import Affine

import terrio
import terrio.rio as rio
import terrio.rio.shutil

rasterio = pytest.importorskip("rasterio")
rasterio_shutil = pytest.importorskip("rasterio.shutil")

TRANSFORM = Affine(10, 0, 0, 0, -10, 0)


def _stats_tags(path, band=1):
    with rasterio.open(path) as ds:
        return {k: v for k, v in ds.tags(band).items() if k.startswith("STATISTICS_")}


def _stats_floats(path, band=1):
    return {k: float(v) for k, v in _stats_tags(path, band).items()}


def test_cog_statistics_yes_matches_gdal_across_writers(tmp_path):
    """COGs written with STATISTICS=YES match GDAL's STATISTICS_* band items on every surface."""
    src = tmp_path / "src.tif"
    arr = np.arange(64 * 64, dtype="uint16").reshape(1, 64, 64)
    with rasterio.open(
        src,
        "w",
        driver="GTiff",
        height=64,
        width=64,
        count=1,
        dtype="uint16",
        crs="EPSG:32629",
        transform=TRANSFORM,
    ) as dst:
        dst.write(arr)

    gdal_out = tmp_path / "gdal.tif"
    rasterio_shutil.copy(src, gdal_out, driver="COG", statistics="YES")
    want = _stats_tags(gdal_out)
    assert want == {
        "STATISTICS_MAXIMUM": "4095",
        "STATISTICS_MEAN": "2047.5",
        "STATISTICS_MINIMUM": "0",
        "STATISTICS_STDDEV": "1182.4133160617",
        "STATISTICS_VALID_PERCENT": "100",
    }

    def write_rio_open(out):
        with rio.open(
            out,
            "w",
            driver="COG",
            height=64,
            width=64,
            count=1,
            dtype="uint16",
            crs="EPSG:32629",
            transform=TRANSFORM,
            statistics="YES",
        ) as dst:
            dst.write(arr)

    writers = {
        "terrio.rio.shutil.copy": lambda out: terrio.rio.shutil.copy(
            src, out, driver="COG", statistics="YES"
        ),
        "terrio.Raster.write": lambda out: terrio.open_raster(str(src)).write(
            str(out), driver="COG", options={"STATISTICS": "YES"}
        ),
        "terrio.rio.open": write_rio_open,
        "terrio.convert": lambda out: terrio.convert(
            str(src), str(out), format="COG", options={"STATISTICS": "YES"}
        ),
    }
    for name, write in writers.items():
        out = tmp_path / f"{name}.tif"
        with warnings.catch_warnings(record=True) as caught:
            warnings.simplefilter("always")
            write(out)
        assert caught == [], (
            f"{name} emitted unexpected warnings: {[str(w.message) for w in caught]}"
        )
        assert _stats_tags(out) == want, f"{name} mismatch"
        assert _stats_floats(out) == {k: float(v) for k, v in want.items()}


def test_cog_statistics_yes_nodata_nan_all_nodata_and_multiband(tmp_path):
    """Band statistics respect nodata, NaN, all-nodata bands, and multiple bands."""
    src = tmp_path / "multi.tif"
    arr = np.zeros((3, 10, 10), dtype="float32")
    arr[0] = np.arange(100, dtype="float32").reshape(10, 10)
    arr[0, :3, :] = -9999.0  # 30% nodata -> 70% valid
    arr[1] = np.arange(100, dtype="float32").reshape(10, 10) * 0.123456789
    arr[1, 0, :5] = np.nan
    arr[1, 1, 0] = -9999.0  # 5 NaNs + 1 nodata -> 94% valid
    arr[2] = -9999.0  # all nodata -> 0% valid

    with rasterio.open(
        src,
        "w",
        driver="GTiff",
        height=10,
        width=10,
        count=3,
        dtype="float32",
        nodata=-9999.0,
        crs="EPSG:32629",
        transform=TRANSFORM,
    ) as dst:
        dst.write(arr)

    gdal_out = tmp_path / "gdal_multi.tif"
    rasterio_shutil.copy(src, gdal_out, driver="COG", statistics="YES")

    for name, write in [
        (
            "shutil_copy",
            lambda out: terrio.rio.shutil.copy(src, out, driver="COG", statistics="YES"),
        ),
        (
            "raster_write",
            lambda out: terrio.open_raster(str(src)).write(
                str(out), driver="COG", options={"STATISTICS": "YES"}
            ),
        ),
    ]:
        out = tmp_path / f"{name}.tif"
        write(out)
        for band in (1, 2, 3):
            want = _stats_floats(gdal_out, band)
            got = _stats_floats(out, band)
            assert set(got) == set(want), f"{name} band {band} keys mismatch"
            for key in want:
                assert got[key] == pytest.approx(want[key], rel=1e-12), (
                    f"{name} band {band} {key}: {got[key]} != {want[key]}"
                )

    # Float32 without declared nodata, containing NaN: NaNs are excluded and valid percent < 100.
    nan_src = tmp_path / "nan.tif"
    nan_arr = np.array([[[1.0, 2.0, np.nan, 4.0], [5.0, np.nan, 7.0, 8.0]]], dtype="float32")
    with rasterio.open(
        nan_src,
        "w",
        driver="GTiff",
        height=2,
        width=4,
        count=1,
        dtype="float32",
        crs="EPSG:32629",
        transform=TRANSFORM,
    ) as dst:
        dst.write(nan_arr)
    nan_out = tmp_path / "nan_cog.tif"
    terrio.rio.shutil.copy(nan_src, nan_out, driver="COG", statistics="YES")
    assert _stats_tags(nan_out) == {
        "STATISTICS_MAXIMUM": "8",
        "STATISTICS_MEAN": "4.5",
        "STATISTICS_MINIMUM": "1",
        "STATISTICS_STDDEV": "2.5",
        "STATISTICS_VALID_PERCENT": "75",
    }


def test_cog_statistics_no_and_default_auto_with_existing_statistics(tmp_path):
    """Default/AUTO keeps source statistics, NO strips them, and YES recomputes them."""
    src = tmp_path / "with_stats.tif"
    arr = np.arange(256, dtype="uint8").reshape(1, 16, 16)
    with rasterio.open(
        src,
        "w",
        driver="GTiff",
        height=16,
        width=16,
        count=1,
        dtype="uint8",
        crs="EPSG:32629",
        transform=TRANSFORM,
    ) as dst:
        dst.write(arr)
        dst.update_tags(
            1,
            OTHER_TAG="keep",
            STATISTICS_MINIMUM="10",
            STATISTICS_MAXIMUM="20",
            STATISTICS_MEAN="15",
            STATISTICS_STDDEV="1",
            STATISTICS_VALID_PERCENT="50",
            STATISTICS_APPROXIMATE="YES",
        )

    for mode in (None, "AUTO", "NO", "YES"):
        kw = {} if mode is None else {"statistics": mode}
        gdal_out = tmp_path / f"gdal_{mode}.tif"
        rasterio_shutil.copy(src, gdal_out, driver="COG", **kw)
        with rasterio.open(gdal_out) as ds:
            want_tags = ds.tags(1)

        copy_out = tmp_path / f"copy_{mode}.tif"
        terrio.rio.shutil.copy(src, copy_out, driver="COG", **kw)
        with rasterio.open(copy_out) as ds:
            assert ds.tags(1) == want_tags, f"shutil.copy mode={mode}"

        write_out = tmp_path / f"write_{mode}.tif"
        opts = {} if mode is None else {"STATISTICS": mode}
        terrio.open_raster(str(src)).write(str(write_out), driver="COG", options=opts)
        with rasterio.open(write_out) as ds:
            assert ds.tags(1) == want_tags, f"Raster.write mode={mode}"


def test_cog_statistics_invalid_value_raises(tmp_path):
    """An invalid STATISTICS value on COG is refused."""
    src = tmp_path / "src.tif"
    with rasterio.open(
        src,
        "w",
        driver="GTiff",
        height=8,
        width=8,
        count=1,
        dtype="uint8",
        crs="EPSG:32629",
        transform=TRANSFORM,
    ) as dst:
        dst.write(np.arange(64, dtype="uint8").reshape(1, 8, 8))

    with pytest.raises(terrio.TerrioError, match="STATISTICS"):
        terrio.open_raster(str(src)).write(
            str(tmp_path / "bad.tif"), driver="COG", options={"STATISTICS": "INVALID"}
        )


def test_unknown_creation_option_warns_on_cog_and_gtiff(tmp_path):
    """Unknown creation options emit a GDAL-style warning on both COG and GTiff."""
    src = tmp_path / "src.tif"
    arr = np.arange(64, dtype="uint8").reshape(1, 8, 8)
    with rasterio.open(
        src,
        "w",
        driver="GTiff",
        height=8,
        width=8,
        count=1,
        dtype="uint8",
        crs="EPSG:32629",
        transform=TRANSFORM,
    ) as dst:
        dst.write(arr)

    # Unknown option on COG via Raster.write and rio.shutil.copy.
    with pytest.warns(UserWarning, match="driver COG does not support creation option FOO"):
        terrio.open_raster(str(src)).write(
            str(tmp_path / "cog_write_unk.tif"), driver="COG", options={"FOO": "BAR"}
        )
    with pytest.warns(UserWarning, match="driver COG does not support creation option FOO"):
        terrio.rio.shutil.copy(src, tmp_path / "cog_copy_unk.tif", driver="COG", foo="BAR")

    # Unknown option and COG-only STATISTICS on plain GTiff warn and write no statistics.
    gtiff_out = tmp_path / "gtiff_stats.tif"
    with warnings.catch_warnings(record=True) as caught:
        warnings.simplefilter("always")
        terrio.open_raster(str(src)).write(
            str(gtiff_out), driver="GTiff", options={"STATISTICS": "YES", "FOO": "BAR"}
        )
    messages = [str(w.message) for w in caught]
    assert any("driver GTiff does not support creation option STATISTICS" in m for m in messages)
    assert any("driver GTiff does not support creation option FOO" in m for m in messages)
    assert _stats_tags(gtiff_out) == {}
