"""Regression tests for WarpedVRT band-subset warping, per-band block caching, and warp_mem_limit.

Covers issue #1610:
- Reading a band subset reads and warps only the requested source bands (not all source bands).
- Per-band block caching reuses previously warped bands while warping additional bands on demand.
- Block cache strictly enforces `_BLOCK_CACHE_BYTES`, never keeping a single oversized block.
- `warp_mem_limit` bounds working memory for multi-band reads (via band batching) and for
  large single-band / coupled regions (via spatial subdivision).
- Bit-for-bit parity with full-band warps (and rasterio when available) across resamplings,
  duplicate/reordered bands, windows, out_shape, out, masks, src_alpha, add_alpha, and dst_nodata.
"""

from __future__ import annotations

import json
import os
import subprocess
import sys
import textwrap
from pathlib import Path

import numpy as np
import pytest
from affine import Affine

import terrio.rio as trio
from terrio.rio import vrt as vrt_mod
from terrio.rio.enums import ColorInterp, Resampling
from terrio.rio.vrt import WarpedVRT
from terrio.rio.windows import Window

WORLD = Affine(360 / 64, 0, -180, 0, -180 / 64, 90)
HALF = 20037508.342789244
TILE_64 = Affine(2 * HALF / 64, 0, -HALF, 0, -2 * HALF / 64, HALF)
TILE_256 = Affine(2 * HALF / 256, 0, -HALF, 0, -2 * HALF / 256, HALF)

needs_proc = pytest.mark.skipif(
    not os.path.exists("/proc/self/status"), reason="reads peak RSS from /proc/self/status"
)


def _bits(a: np.ndarray) -> np.ndarray:
    a = np.ascontiguousarray(a)
    return a.view(f"u{a.dtype.itemsize}")


def _write_multiband(
    path: Path,
    data: np.ndarray,
    *,
    transform: Affine = WORLD,
    crs: str = "EPSG:4326",
    nodata: float | None = None,
    mask: np.ndarray | None = None,
    colorinterp: list[ColorInterp] | None = None,
    interleave: str = "band",
    compress: str | None = "deflate",
) -> str:
    bands, height, width = data.shape
    profile = {
        "driver": "GTiff",
        "width": width,
        "height": height,
        "count": bands,
        "dtype": data.dtype.name,
        "crs": crs,
        "transform": transform,
        "interleave": interleave,
    }
    if compress is not None:
        profile["compress"] = compress
    if nodata is not None:
        profile["nodata"] = nodata
    with trio.open(path, "w", **profile) as dst:
        dst.write(data)
        if mask is not None:
            dst.write_mask(mask)
        if colorinterp is not None:
            dst.colorinterp = tuple(colorinterp)
    return str(path)


def _pattern(bands: int, height: int = 64, width: int = 64, dtype: str = "uint8") -> np.ndarray:
    yy, xx = np.mgrid[0:height, 0:width]
    out = np.empty((bands, height, width), dtype=dtype)
    for b in range(bands):
        if np.dtype(dtype).kind == "f":
            out[b] = ((xx * (b + 1) + yy * (b + 3)) % 251) * 0.5 + b * 10.0
        else:
            out[b] = ((xx * (b + 1) + yy * (b + 3) + b * 19) % 256).astype(dtype)
    return out


def test_band_subset_reads_only_requested_source_bands(tmp_path: Path) -> None:
    """Reading band 3 of a 12-band raster reads only band 3 from the source."""
    path = _write_multiband(tmp_path / "bands12.tif", _pattern(12))
    with trio.open(path) as src:
        seen_bands: list[list[int]] = []
        own = src._read_level

        def spy(bands, window, level):
            seen_bands.append(list(bands))
            return own(bands, window, level)

        src._read_level = spy
        with WarpedVRT(src, crs="EPSG:3857", transform=TILE_64, width=64, height=64) as vrt:
            got = vrt.read(3)
            assert seen_bands == [[3]], seen_bands
            assert got.shape == (64, 64)

            # A second read of band 3 hits the per-band block cache without reading the source.
            got_again = vrt.read(3)
            assert seen_bands == [[3]], seen_bands
            np.testing.assert_array_equal(got, got_again)

            # Reading [3, 7, 3] hits band 3 in cache and reads only band 7 from the source.
            combo = vrt.read([3, 7, 3])
            assert seen_bands == [[3], [7]], seen_bands
            np.testing.assert_array_equal(combo[0], got)
            np.testing.assert_array_equal(combo[2], got)

            # Reading [7, 3] is now a full cache hit.
            reordered = vrt.read([7, 3])
            assert seen_bands == [[3], [7]], seen_bands
            np.testing.assert_array_equal(reordered[0], combo[1])
            np.testing.assert_array_equal(reordered[1], got)


def test_band_subset_rust_path_reads_only_requested_bands_and_matches_full(tmp_path: Path) -> None:
    """Both Rust and Python paths warp only the requested subset and match full-band results."""
    data = _pattern(8, dtype="float32")
    path = _write_multiband(tmp_path / "f32_8.tif", data)
    grid = {"crs": "EPSG:3857", "transform": TILE_64, "width": 64, "height": 64}

    with trio.open(path) as src, WarpedVRT(src, **grid) as vrt:
        full = vrt.read()

    for resampling in (
        Resampling.nearest,
        Resampling.bilinear,
        Resampling.cubic,
        Resampling.average,
        Resampling.sum,
    ):
        with trio.open(path) as src, WarpedVRT(src, resampling=resampling, **grid) as vrt:
            ref_all = vrt.read()

        with trio.open(path) as src, WarpedVRT(src, resampling=resampling, **grid) as vrt:
            flags: list[bool] = []
            vrt._window_hook = lambda level, window, rust, seen=flags: seen.append(rust)
            # Duplicate and out-of-order subset.
            got = vrt.read([6, 2, 6])
            assert flags and all(flags), (resampling, flags)
            expected = np.stack([ref_all[5], ref_all[1], ref_all[5]])
            np.testing.assert_array_equal(_bits(got), _bits(expected), err_msg=str(resampling))

            # Windowed read and out_shape / out buffer.
            win = Window(8, 12, 32, 24)
            got_win = vrt.read([4, 1], window=win)
            expected_win = np.stack([ref_all[3, 12:36, 8:40], ref_all[0, 12:36, 8:40]])
            np.testing.assert_array_equal(
                _bits(got_win), _bits(expected_win), err_msg=f"{resampling} window"
            )

            out_buf = np.empty((2, 24, 32), dtype="float32")
            ret = vrt.read([4, 1], window=win, out=out_buf)
            assert ret is out_buf
            np.testing.assert_array_equal(_bits(out_buf), _bits(expected_win))

    assert full.shape == (8, 64, 64)


def test_band_subset_with_out_shape_and_sum(tmp_path: Path) -> None:
    """Reduced `out_shape` reads of a band subset touch only requested bands and match reference."""
    data = _pattern(6, height=64, width=64, dtype="uint16")
    path = _write_multiband(tmp_path / "u16_6.tif", data)
    grid = {"crs": "EPSG:3857", "transform": TILE_64, "width": 64, "height": 64}

    # For `sum`, reduced reads of any band subset warp straight into the buffer grid (same as all).
    with trio.open(path) as src, WarpedVRT(src, resampling=Resampling.sum, **grid) as vrt:
        full_sum = vrt.read(out_shape=(6, 16, 16))
    with trio.open(path) as src:
        seen: list[list[int]] = []
        own = src._read_level

        def spy(bands, window, level):
            seen.append(list(bands))
            return own(bands, window, level)

        src._read_level = spy
        with WarpedVRT(src, resampling=Resampling.sum, **grid) as vrt:
            sub_sum = vrt.read([5, 2], out_shape=(2, 16, 16))
        assert seen == [[2, 5]], seen
        np.testing.assert_array_equal(sub_sum[0], full_sum[4])
        np.testing.assert_array_equal(sub_sum[1], full_sum[1])

    # For nearest/bilinear, band subsets resample from warped blocks (same as reading each band
    # individually), reading only the requested bands from the source.
    for resampling in (Resampling.nearest, Resampling.bilinear):
        with trio.open(path) as src, WarpedVRT(src, resampling=resampling, **grid) as vrt:
            b5 = vrt.read(5, out_shape=(16, 16))
            b2 = vrt.read(2, out_shape=(16, 16))
        with trio.open(path) as src:
            seen_rb: list[list[int]] = []
            own = src._read_level

            def spy_rb(bands, window, level, own=own, seen_rb=seen_rb):
                seen_rb.append(list(bands))
                return own(bands, window, level)

            src._read_level = spy_rb
            with WarpedVRT(src, resampling=resampling, **grid) as vrt:
                sub = vrt.read([5, 2], out_shape=(2, 16, 16))
            assert seen_rb and all(b == [2, 5] for b in seen_rb), (resampling, seen_rb)
            np.testing.assert_array_equal(sub[0], b5)
            np.testing.assert_array_equal(sub[1], b2)


def test_band_subset_with_add_alpha_and_masks(tmp_path: Path) -> None:
    """`add_alpha=True`, `masked=True`, `read_masks`, and reading only the alpha band work."""
    data = _pattern(8, height=64, width=64, dtype="uint8")
    mask = np.full((64, 64), 255, dtype="uint8")
    mask[:, :20] = 0
    path = _write_multiband(tmp_path / "masked8.tif", data, mask=mask)
    grid = {"crs": "EPSG:3857", "transform": TILE_64, "width": 64, "height": 64}

    with trio.open(path) as src, WarpedVRT(src, add_alpha=True, **grid) as vrt:
        ref = vrt.read()
        ref_masks = vrt.read_masks()
        assert ref.shape == (9, 64, 64)

    # Reading band 3 + masked=True reads only band 3 (and reuses its cached alpha band).
    with trio.open(path) as src:
        seen: list[list[int]] = []
        own = src._read_level

        def spy(bands, window, level):
            seen.append(list(bands))
            return own(bands, window, level)

        src._read_level = spy
        with WarpedVRT(src, add_alpha=True, **grid) as vrt:
            masked_b3 = vrt.read(3, masked=True)
            assert seen == [[3]], seen
            np.testing.assert_array_equal(masked_b3.data, ref[2])
            np.testing.assert_array_equal(masked_b3.mask, ref_masks[2] == 0)

            alpha_only = vrt.read(9)
            # Band 9 was cached when band 3 was warped.
            assert seen == [[3]], seen
            np.testing.assert_array_equal(alpha_only, ref[8])

    # Reading ONLY the added alpha band on a fresh VRT reads only 1 source band.
    with trio.open(path) as src:
        seen_alpha: list[list[int]] = []
        own = src._read_level

        def spy_alpha(bands, window, level):
            seen_alpha.append(list(bands))
            return own(bands, window, level)

        src._read_level = spy_alpha
        with WarpedVRT(src, add_alpha=True, **grid) as vrt:
            alpha_fresh = vrt.read(9)
            assert seen_alpha == [[1]], seen_alpha
            np.testing.assert_array_equal(alpha_fresh, ref[8])
            m1 = vrt.read_masks(1)
            assert seen_alpha == [[1]], seen_alpha
            np.testing.assert_array_equal(m1, ref_masks[0])


def test_band_subset_with_src_alpha_reads_only_requested_and_alpha(tmp_path: Path) -> None:
    """With a source alpha band, reading band 2 reads only bands [2, alpha], not all bands."""
    data = _pattern(8, height=64, width=64, dtype="uint8")
    data[7, :, :20] = 0
    data[7, :, 20:] = 255
    ci = [ColorInterp.undefined] * 7 + [ColorInterp.alpha]
    path = _write_multiband(tmp_path / "alpha8.tif", data, colorinterp=ci)
    grid = {"crs": "EPSG:3857", "transform": TILE_64, "width": 64, "height": 64}

    with trio.open(path) as src, WarpedVRT(src, **grid) as vrt:
        ref = vrt.read()

    with trio.open(path) as src:
        seen: list[list[int]] = []
        own = src._read_level

        def spy(bands, window, level):
            seen.append(list(bands))
            return own(bands, window, level)

        src._read_level = spy
        with WarpedVRT(src, **grid) as vrt:
            b2 = vrt.read(2)
            assert seen == [[2, 8]], seen
            np.testing.assert_array_equal(b2, ref[1])
            a = vrt.read(8)
            assert seen == [[2, 8]], seen
            np.testing.assert_array_equal(a, ref[7])


@pytest.mark.parametrize("init_dest_nodata", [True, False])
def test_band_subset_with_dst_nodata_without_src_nodata(
    tmp_path: Path, init_dest_nodata: bool
) -> None:
    """Output nodata without source nodata preserves multi-band nodata avoidance on subsets."""
    # Use 5 bands so GeoTIFF does not mark band 4 as an implicit alpha band.
    data = _pattern(5, height=64, width=64, dtype="uint8")
    data[0, 10:20, 10:20] = 255
    path = _write_multiband(tmp_path / "u8_5.tif", data)
    grid = {
        "crs": "EPSG:3857",
        "transform": TILE_64,
        "width": 64,
        "height": 64,
        "nodata": 255,
        "init_dest_nodata": init_dest_nodata,
    }
    with trio.open(path) as src, WarpedVRT(src, **grid) as vrt:
        full = vrt.read()
    with trio.open(path) as src:
        seen: list[list[int]] = []
        own = src._read_level

        def spy(bands, window, level):
            seen.append(list(bands))
            return own(bands, window, level)

        src._read_level = spy
        with WarpedVRT(src, **grid) as vrt:
            b1 = vrt.read(1)
            assert seen == [[1]], seen
            np.testing.assert_array_equal(b1, full[0])


def test_block_cache_never_exceeds_limit_even_for_oversized_block(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    """A single block exceeding `_BLOCK_CACHE_BYTES` is never retained in `_blocks`."""
    data = _pattern(4, height=64, width=64, dtype="uint8")
    path = _write_multiband(tmp_path / "cache.tif", data)
    grid = {"crs": "EPSG:3857", "transform": TILE_64, "width": 64, "height": 64}

    # Limit smaller than one 64x64 uint8 band (4096 bytes): cache must stay empty.
    monkeypatch.setattr(vrt_mod, "_BLOCK_CACHE_BYTES", 2048)
    with trio.open(path) as src, WarpedVRT(src, **grid) as vrt:
        b1 = vrt.read(1)
        assert b1.shape == (64, 64)
        assert vrt._block_bytes == 0
        assert len(vrt._blocks) == 0

    # Limit holding exactly two bands (8192 bytes): reading 4 bands keeps at most 2 cached.
    monkeypatch.setattr(vrt_mod, "_BLOCK_CACHE_BYTES", 8192)
    with trio.open(path) as src, WarpedVRT(src, **grid) as vrt:
        for b in (1, 2, 3, 4):
            vrt.read(b)
            assert vrt._block_bytes <= 8192
        assert len(vrt._blocks) == 2
        assert vrt._block_bytes == 8192


@pytest.mark.parametrize(
    "resampling",
    [Resampling.nearest, Resampling.bilinear, Resampling.cubic, Resampling.average],
)
def test_warp_mem_limit_batches_multiband_reads_and_matches_full(
    tmp_path: Path, resampling: Resampling
) -> None:
    """`warp_mem_limit=1` batches a many-band read and produces bit-for-bit identical pixels."""
    bands = 64
    data = _pattern(bands, height=128, width=128, dtype="uint8")
    world_128 = Affine(360 / 128, 0, -180, 0, -180 / 128, 90)
    tile_128 = Affine(2 * HALF / 128, 0, -HALF, 0, -2 * HALF / 128, HALF)
    path = _write_multiband(tmp_path / "b64.tif", data, transform=world_128)
    grid = {
        "crs": "EPSG:3857",
        "transform": tile_128,
        "width": 128,
        "height": 128,
        "resampling": resampling,
    }

    with trio.open(path) as src, WarpedVRT(src, warp_mem_limit=0, **grid) as vrt:
        hooks_default: list[tuple] = []
        vrt._window_hook = lambda level, win, rust: hooks_default.append((win, rust))
        full_default = vrt.read()

    with trio.open(path) as src, WarpedVRT(src, warp_mem_limit=1, **grid) as vrt:
        hooks_limited: list[tuple] = []
        vrt._window_hook = lambda level, win, rust: hooks_limited.append((win, rust))
        full_limited = vrt.read()

    assert len(hooks_default) == 1
    # 64 bands * 2 * 16 KiB = 2 MiB > 1 MiB, so warp_mem_limit=1 splits into band batches.
    assert len(hooks_limited) >= 2
    assert all(rust for _, rust in hooks_limited)
    np.testing.assert_array_equal(full_limited, full_default)

    # Also verify a partial multi-band read through the block path with warp_mem_limit=1.
    subset = list(range(1, 50))
    with trio.open(path) as src, WarpedVRT(src, warp_mem_limit=1, **grid) as vrt:
        hooks_sub: list[tuple] = []
        vrt._window_hook = lambda level, win, rust: hooks_sub.append((win, rust))
        sub_limited = vrt.read(subset)
    assert len(hooks_sub) >= 2
    np.testing.assert_array_equal(sub_limited, full_default[:49])


@pytest.mark.parametrize(
    "resampling",
    [Resampling.nearest, Resampling.bilinear, Resampling.cubic, Resampling.average],
)
def test_warp_mem_limit_splits_large_single_band_non_sum_read(
    tmp_path: Path, resampling: Resampling
) -> None:
    """When even 1 band exceeds `warp_mem_limit`, non-sum resamplings split spatially and match."""
    # 1024 x 1024 float32 downsampled to 512 x 512 tests both direct and cached block splits.
    yy, xx = np.mgrid[0:1024, 0:1024]
    data = (np.sin(xx / 7.0) * 100 + np.cos(yy / 11.0) * 100 + 200).astype("float32")[None]
    world = Affine(360 / 1024, 0, -180, 0, -180 / 1024, 90)
    tile = Affine(2 * HALF / 512, 0, -HALF, 0, -2 * HALF / 512, HALF)
    path = _write_multiband(tmp_path / "f32_1024.tif", data, transform=world, compress=None)
    grid = {
        "crs": "EPSG:3857",
        "transform": tile,
        "width": 512,
        "height": 512,
        "resampling": resampling,
    }

    with trio.open(path) as src, WarpedVRT(src, warp_mem_limit=0, **grid) as vrt:
        hooks_whole: list[tuple] = []
        vrt._window_hook = lambda level, win, rust: hooks_whole.append(win)
        ref_direct = vrt.read(1)
        ref_block = vrt.read(1, window=Window(0, 128, 400, 100))

    with trio.open(path) as src, WarpedVRT(src, warp_mem_limit=1, **grid) as vrt:
        hooks_direct: list[tuple] = []
        vrt._window_hook = lambda level, win, rust: hooks_direct.append(win)
        got_direct = vrt.read(1)
        hooks_block: list[tuple] = []
        vrt._window_hook = lambda level, win, rust: hooks_block.append(win)
        got_block = vrt.read(1, window=Window(0, 128, 400, 100))

    assert len(hooks_whole) >= 1
    assert len(hooks_direct) > 1
    assert len(hooks_block) > 1
    np.testing.assert_array_equal(_bits(got_direct), _bits(ref_direct), err_msg=str(resampling))
    np.testing.assert_array_equal(_bits(got_block), _bits(ref_block), err_msg=str(resampling))


def test_coupled_nodata_block_stays_unsplit_for_consistent_nodata_avoidance(
    tmp_path: Path,
) -> None:
    """Multi-band src_nodata + dst_nodata blocks are not split across child windows."""
    # Band 1 holds 7 everywhere except one src_nodata=255 pixel in the right half; other bands
    # hold 9. Keeping the block whole keeps unified validity active so left-side 7s stay 7.
    data = np.full((32, 128, 256), 9, dtype="uint8")
    data[0] = 7
    data[0, 64, 200] = 255
    gt = Affine(1.0, 0, 0.0, 0, -1.0, 128.0)
    path = _write_multiband(
        tmp_path / "coupled.tif", data, transform=gt, crs="EPSG:3857", compress=None
    )
    grid = {
        "crs": "EPSG:3857",
        "transform": gt,
        "width": 256,
        "height": 128,
        "src_nodata": 255,
        "nodata": 7,
    }
    with trio.open(path) as src, WarpedVRT(src, warp_mem_limit=0, **grid) as v0:
        ref = v0.read(1)
    with trio.open(path) as src, WarpedVRT(src, warp_mem_limit=1, **grid) as v1:
        hooks: list[tuple] = []
        v1._window_hook = lambda level, win, rust: hooks.append(win)
        got = v1.read(1)
    assert len(hooks) == 1
    np.testing.assert_array_equal(got, ref)
    assert int(got[64, 10]) == 7


def test_working_memory_counts_source_and_converted_buffers(tmp_path: Path) -> None:
    """Float64 -> uint8 conversion counts source and converted buffers in warp_mem_limit."""
    data = _pattern(1, height=512, width=512, dtype="float64")
    gt = Affine(1.0, 0, 0.0, 0, -1.0, 512.0)
    path = _write_multiband(
        tmp_path / "f64_512.tif", data, transform=gt, crs="EPSG:3857", compress=None
    )
    grid = {"crs": "EPSG:3857", "transform": gt, "width": 512, "height": 512, "dtype": "uint8"}
    with trio.open(path) as src, WarpedVRT(src, warp_mem_limit=0, **grid) as v0:
        ref = v0.read(1)
    with trio.open(path) as src, WarpedVRT(src, warp_mem_limit=1, **grid) as v1:
        # 512x512 Float64 source (2 MiB) + uint8 converted (0.25 MiB) + dst (0.25 MiB) > 1 MiB.
        assert v1._working_memory(512, 512, 512, 512, 1) > 1 << 20
        hooks: list[tuple] = []
        v1._window_hook = lambda level, win, rust: hooks.append(win)
        got = v1.read(1)
    assert len(hooks) > 1
    np.testing.assert_array_equal(got, ref)


def test_band_batch_size_fast_path_accounts_for_appended_alpha(tmp_path: Path) -> None:
    """Fast-path batch check reserves room for the appended `src_alpha` band."""
    # 7 data bands + 1 alpha band on 256 x 256 uint8:
    # 7 bands alone fit 1 MiB (7 * 128 KiB = 896 KiB + alpha mask), but 7 + 1 appended alpha band
    # exceeds 1 MiB, so `_band_batch_size` for 7 bands must reduce the batch below 7.
    data = _pattern(8, height=256, width=256, dtype="uint8")
    data[7] = 255
    ci = [ColorInterp.undefined] * 7 + [ColorInterp.alpha]
    gt = Affine(1.0, 0, 0.0, 0, -1.0, 256.0)
    path = _write_multiband(
        tmp_path / "alpha8_256.tif",
        data,
        transform=gt,
        crs="EPSG:3857",
        colorinterp=ci,
        compress=None,
    )
    with trio.open(path) as src, WarpedVRT(src, warp_mem_limit=1) as vrt:
        batch = vrt._band_batch_size(256, 256, 256, 256, 7)
        assert batch < 7, batch
        assert vrt._working_memory(256, 256, 256, 256, batch + 1) <= vrt._warp_memory


def test_warp_from_rejects_empty_src_nodata_before_reading_source(tmp_path: Path) -> None:
    """`RegionWarp._warp_from(..., bands=[], src_nodata=[])` raises before reading the raster."""
    from terrio import _terrio

    data = _pattern(4, height=32, width=32, dtype="uint8")
    gt = Affine(1.0, 0, 0.0, 0, -1.0, 32.0)
    path = _write_multiband(
        tmp_path / "empty_nd.tif", data, transform=gt, crs="EPSG:3857", compress=None
    )
    rw = _terrio.RegionWarp(
        (32, 32),
        gt.to_gdal(),
        "EPSG:3857",
        "EPSG:3857",
        gt.to_gdal(),
        "nearest",
        0.125,
        "Byte",
        [None] * 4,
    )
    with trio.open(path) as src:
        with pytest.raises(ValueError, match="no bands to warp"):
            rw._warp_from(
                src._raster,
                None,
                (0, 0, 32, 32),
                (0, 0, 32, 32),
                [],
                src_nodata=[],
            )


def test_band_subset_parity_against_rasterio(tmp_path: Path, gdal_warp_grid) -> None:
    """Band subsets match full WarpedVRT reads bit-for-bit and agree with rasterio.vrt.WarpedVRT."""
    rasterio = pytest.importorskip("rasterio")
    from rasterio.enums import Resampling as RR
    from rasterio.vrt import WarpedVRT as RasterioVRT

    # UTM -> Web Mercator 5-band float64 raster (no integer fixed-point kernel differences).
    utm_gt = Affine(10.0, 0, 400000.0, 0, -10.0, 4500000.0)
    yy, xx = np.mgrid[0:64, 0:64]
    rng = np.random.default_rng(7)
    base = (np.sin(xx / 11.0) + np.cos(yy / 13.0)) * 2000 + 5000
    data = np.stack(
        [np.clip(base + rng.normal(0, 200, base.shape) + 300 * b, 1, 65000) for b in range(5)]
    ).astype("float64")
    path = _write_multiband(tmp_path / "rio5.tif", data, transform=utm_gt, crs="EPSG:32613")
    grid = {"crs": "EPSG:3857"}

    for name in ("nearest", "bilinear", "cubic", "average"):
        with rasterio.open(path) as rsrc, RasterioVRT(rsrc, resampling=RR[name], **grid) as rvrt:
            exact_grid = {
                "crs": "EPSG:3857",
                "transform": rvrt.transform,
                "width": rvrt.width,
                "height": rvrt.height,
            }
            with (
                trio.open(path) as tsrc,
                WarpedVRT(tsrc, resampling=Resampling[name], **exact_grid) as tvrt,
            ):
                full_terrio = tvrt.read(None)
                for indexes in ([1], [5, 2], [3, 1, 3], None):
                    want = rvrt.read(indexes)
                    got = tvrt.read(indexes)
                    if indexes is not None:
                        expected_subset = full_terrio[[i - 1 for i in indexes]]
                        np.testing.assert_array_equal(
                            _bits(got), _bits(expected_subset), err_msg=f"{name} {indexes} vs full"
                        )
                    if name == "nearest":
                        np.testing.assert_array_equal(
                            _bits(got), _bits(want), err_msg=f"{name} {indexes}"
                        )
                    else:
                        # Platform libm / FMA differences in PROJ/GDAL on macOS arm64 can shift
                        # float64 bilinear/cubic/average outputs by ~1e-14 relative.
                        np.testing.assert_allclose(
                            got, want, rtol=1e-12, atol=1e-10, err_msg=f"{name} {indexes}"
                        )
                # Reduced out_shape band subset parity.
                want_sub = rvrt.read([5, 2], out_shape=(2, 16, 16))
                got_sub = tvrt.read([5, 2], out_shape=(2, 16, 16))
                if name == "nearest":
                    np.testing.assert_array_equal(
                        _bits(got_sub), _bits(want_sub), err_msg=f"{name} out_shape"
                    )
                else:
                    np.testing.assert_allclose(
                        got_sub, want_sub, rtol=1e-12, atol=1e-10, err_msg=f"{name} out_shape"
                    )


@needs_proc
def test_reading_one_band_of_many_bands_uses_constant_memory(tmp_path: Path) -> None:
    """Peak RSS delta for reading band 1 of 1024 bands stays bounded and far below all-band size."""
    bands = 1024
    path = tmp_path / f"bands{bands}.tif"
    world_256 = Affine(360 / 256, 0, -180, 0, -180 / 256, 90)
    with trio.open(
        path,
        "w",
        driver="GTiff",
        width=256,
        height=256,
        count=bands,
        dtype="uint8",
        crs="EPSG:4326",
        transform=world_256,
        compress="deflate",
        interleave="band",
    ) as dst:
        for b in range(1, bands + 1):
            dst.write(np.full((256, 256), b % 256, dtype="uint8"), b)

    code = textwrap.dedent(
        """
        import json, sys
        import terrio.rio as rio
        from affine import Affine
        from terrio.rio.vrt import WarpedVRT

        HALF = 20037508.342789244
        TILE = Affine(2 * HALF / 256, 0, -HALF, 0, -2 * HALF / 256, HALF)

        def mem():
            with open("/proc/self/status") as f:
                fields = (line.partition(":") for line in f)
                return {
                    k: int(v.split()[0]) * 1024
                    for k, _, v in fields
                    if k in ("VmHWM", "VmRSS")
                }

        with rio.open(sys.argv[1]) as src, WarpedVRT(
            src, crs="EPSG:3857", transform=TILE, width=256, height=256
        ) as vrt:
            before = mem()
            data = vrt.read([1])
            after = mem()
            peak_mib = (after["VmHWM"] - before["VmRSS"]) / 2**20
            payload = {
                "peak_mib": peak_mib,
                "centre": int(data[0, 128, 128]),
                "cache": vrt._block_bytes,
            }
            print(json.dumps(payload))
        """
    )
    out = subprocess.run(
        [sys.executable, "-c", code, str(path)],
        capture_output=True,
        text=True,
        check=True,
        env={**os.environ, "RAYON_NUM_THREADS": "1"},
    )
    result = json.loads(out.stdout.splitlines()[-1])
    assert result["centre"] == 1
    # Before the fix, 1024 bands added ~203 MiB; with band-subset warping, peak stays tiny.
    assert result["peak_mib"] < 32, result
    assert result["cache"] == 256 * 256, result
