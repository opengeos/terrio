"""Cooperative cancellation and progress tests for terrio.rio reads and warps."""

from __future__ import annotations

import asyncio
import concurrent.futures
import contextvars
import inspect
import struct
import threading
import time
from pathlib import Path

import numpy as np
import pytest

import terrio
import terrio.rio as rio
from terrio.errors import CancelledError, InvalidArgumentError
from terrio.rio.enums import Resampling
from terrio.rio.transform import from_bounds
from terrio.rio.vrt import WarpedVRT
from terrio.rio.warp import reproject
from terrio.rio.windows import Window

HALF = 20037508.342789244
TILE = 256
BOUNDS = (-170.0, -80.0, 170.0, 80.0)


def write_synthetic_mercator_tiff(path: Path, size: int) -> None:
    """Writes a compact tiled uncompressed uint8 Web Mercator GeoTIFF reusing 4 stored tiles."""
    n = (size // TILE) ** 2
    tiles = b"".join(
        ((np.add.outer(np.arange(TILE), np.arange(TILE)) * (k + 1)) % 251).astype("uint8").tobytes()
        for k in range(4)
    )
    arrays = [
        np.array([8 + (i % 4) * TILE * TILE for i in range(n)], "<u4").tobytes(),
        np.full(n, TILE * TILE, "<u4").tobytes(),
        struct.pack("<3d", 2 * HALF / size, 2 * HALF / size, 0),
        struct.pack("<6d", 0, 0, 0, -HALF, HALF, 0),
        struct.pack("<16H", 1, 1, 0, 3, 1024, 0, 1, 1, 1025, 0, 1, 1, 3072, 0, 1, 3857),
    ]
    at = [8 + len(tiles)]
    for a in arrays:
        at.append(at[-1] + len(a))
    entries = [
        (256, 4, 1, size),
        (257, 4, 1, size),
        (258, 3, 1, 8),
        (259, 3, 1, 1),
        (262, 3, 1, 1),
        (277, 3, 1, 1),
        (284, 3, 1, 1),
        (322, 3, 1, TILE),
        (323, 3, 1, TILE),
        (324, 4, n, at[0]),
        (325, 4, n, at[1]),
        (339, 3, 1, 1),
        (33550, 12, 3, at[2]),
        (33922, 12, 6, at[3]),
        (34735, 3, 16, at[4]),
    ]
    ifd = (
        struct.pack("<H", len(entries))
        + b"".join(
            struct.pack("<HHII", tag, kind, count, value)
            if kind != 3 or count > 1
            else struct.pack("<HHIHH", tag, kind, count, value, 0)
            for tag, kind, count, value in entries
        )
        + struct.pack("<I", 0)
    )
    path.write_bytes(b"II*\x00" + struct.pack("<I", at[5]) + tiles + b"".join(arrays) + ifd)


@pytest.fixture
def small_tiff(tmp_path: Path) -> Path:
    """Creates a small 2-band uint8 Web Mercator GeoTIFF for fast functional tests."""
    path = tmp_path / "small.tif"
    data = np.stack(
        [
            (np.arange(64 * 64, dtype=np.uint8).reshape(64, 64) % 250) + 1,
            ((np.arange(64 * 64, dtype=np.uint8).reshape(64, 64) * 3) % 250) + 1,
        ]
    )
    transform = from_bounds(-1_000_000, -1_000_000, 1_000_000, 1_000_000, 64, 64)
    with rio.open(
        path,
        "w",
        driver="GTiff",
        width=64,
        height=64,
        count=2,
        dtype="uint8",
        crs="EPSG:3857",
        transform=transform,
    ) as dst:
        dst.write(data)
    return path


@pytest.fixture
def large_tiff(tmp_path: Path) -> Path:
    """Creates a 8192x8192 tiled Mercator GeoTIFF whose cubic warp takes >1s on 1 thread."""
    path = tmp_path / "large.tif"
    write_synthetic_mercator_tiff(path, 8192)
    return path


def test_public_exports_and_signatures() -> None:
    """Checks CancelToken, cancel_scope, and progress parameters are exposed where expected."""
    assert terrio.CancelToken is rio.CancelToken
    assert terrio.cancel_scope is rio.cancel_scope
    for fn in (terrio.warp, reproject, WarpedVRT, WarpedVRT.read):
        assert "progress" in inspect.signature(fn).parameters

    token = terrio.CancelToken()
    assert not token.cancelled
    assert "active" in repr(token)
    token.cancel()
    assert token.cancelled
    assert "cancelled" in repr(token)
    token.cancel()
    assert token.cancelled


def test_cancel_scope_validation() -> None:
    """Checks cancel_scope rejects invalid arguments cleanly."""
    with pytest.raises(TypeError):
        with terrio.cancel_scope("not-a-token"):  # type: ignore[arg-type]
            pass
    with pytest.raises(InvalidArgumentError):
        with terrio.cancel_scope(timeout=1.0, deadline=time.monotonic() + 1.0):
            pass
    with pytest.raises(InvalidArgumentError):
        with terrio.cancel_scope(timeout=-0.5):
            pass
    with pytest.raises(InvalidArgumentError):
        with terrio.cancel_scope(timeout=float("nan")):
            pass
    with pytest.raises(InvalidArgumentError):
        with terrio.cancel_scope(timeout=float("inf")):
            pass
    with pytest.raises(InvalidArgumentError):
        with terrio.cancel_scope(deadline=float("nan")):
            pass
    with pytest.raises(TypeError):
        with terrio.cancel_scope(timeout=True):  # type: ignore[arg-type]
            pass
    with pytest.raises(TypeError):
        with terrio.cancel_scope(deadline=False):  # type: ignore[arg-type]
            pass


def test_pre_cancelled_fails_before_reading_pixels(small_tiff: Path) -> None:
    """A pre-cancelled token or expired deadline fails before touching source windows."""
    token = terrio.CancelToken()
    token.cancel()

    with rio.open(small_tiff) as src:
        seen_windows: list[tuple[int, int, int, int]] = []
        with WarpedVRT(
            src,
            crs="EPSG:4326",
            width=32,
            height=32,
            transform=from_bounds(-10, -10, 10, 10, 32, 32),
            resampling=Resampling.bilinear,
        ) as vrt:
            vrt._window_hook = lambda _lvl, win, _rust: seen_windows.append(win)
            with terrio.cancel_scope(token):
                with pytest.raises(CancelledError):
                    vrt.read(1)
                with pytest.raises(CancelledError):
                    vrt.read_masks(1)
            with terrio.cancel_scope(timeout=0.0):
                with pytest.raises(CancelledError):
                    vrt.read(1)
            with terrio.cancel_scope(deadline=time.monotonic() - 1.0):
                with pytest.raises(CancelledError):
                    vrt.read(1)
        assert seen_windows == []

        # DatasetReader resampled read and plain read fail before reading.
        with terrio.cancel_scope(token):
            with pytest.raises(CancelledError):
                src.read(1, out_shape=(16, 16), resampling=Resampling.cubic)
            with pytest.raises(CancelledError):
                src.read(1)

        # reproject leaves destination untouched when pre-cancelled.
        dst = np.full((32, 32), 77, dtype=np.uint8)
        with terrio.cancel_scope(token):
            with pytest.raises(CancelledError):
                reproject(
                    rio.band(src, 1),
                    dst,
                    dst_transform=from_bounds(-10, -10, 10, 10, 32, 32),
                    dst_crs="EPSG:4326",
                )
        assert np.all(dst == 77)

        # Array reproject also leaves destination untouched.
        arr = src.read(1)
        with terrio.cancel_scope(token):
            with pytest.raises(CancelledError):
                reproject(
                    arr,
                    dst,
                    src_transform=src.transform,
                    src_crs=src.crs,
                    dst_transform=from_bounds(-10, -10, 10, 10, 32, 32),
                    dst_crs="EPSG:4326",
                )
        assert np.all(dst == 77)

        # terrio.warp also respects cancel_scope.
        with terrio.cancel_scope(token):
            with pytest.raises(CancelledError):
                terrio.warp(str(small_tiff), t_srs="EPSG:4326", ts=(32, 32))


def test_nested_cancel_scopes(small_tiff: Path) -> None:
    """Nested scopes combine tokens and deadlines and restore outer scopes on exit."""
    outer = terrio.CancelToken()
    inner = terrio.CancelToken()

    with rio.open(small_tiff) as src:
        # Inner cancel does not affect outer once exited.
        with terrio.cancel_scope(outer, timeout=30.0):
            with terrio.cancel_scope(inner, timeout=30.0):
                inner.cancel()
                with pytest.raises(CancelledError):
                    src.read(1, out_shape=(16, 16), resampling=Resampling.bilinear)
            # Outer is still active and succeeds.
            out = src.read(1, out_shape=(16, 16), resampling=Resampling.bilinear)
            assert out.shape == (16, 16)

        # Inner tighter timeout expires while outer stays valid.
        with terrio.cancel_scope(timeout=30.0):
            with terrio.cancel_scope(timeout=0.0):
                with pytest.raises(CancelledError):
                    src.read(1, out_shape=(16, 16), resampling=Resampling.bilinear)
            out = src.read(1, out_shape=(16, 16), resampling=Resampling.bilinear)
            assert out.shape == (16, 16)

        # Outer cancellation propagates into inner scope.
        with terrio.cancel_scope(outer):
            outer.cancel()
            with terrio.cancel_scope(timeout=30.0):
                with pytest.raises(CancelledError):
                    src.read(1, out_shape=(16, 16), resampling=Resampling.bilinear)

        # Outer tighter deadline overrides looser inner timeout.
        with terrio.cancel_scope(deadline=time.monotonic() - 1.0):
            with terrio.cancel_scope(timeout=60.0):
                with pytest.raises(CancelledError):
                    src.read(1, out_shape=(16, 16), resampling=Resampling.bilinear)


def test_copied_context_retains_cancel_scope(small_tiff: Path) -> None:
    """A context copied inside cancel_scope remains active even after exiting the with-block."""
    token = terrio.CancelToken()
    with terrio.cancel_scope(token):
        ctx = contextvars.copy_context()

    # Outer with-block has exited, but ctx still references the scope.
    token.cancel()
    with rio.open(small_tiff) as src:
        with pytest.raises(CancelledError):
            ctx.run(src.read, 1, out_shape=(16, 16), resampling=Resampling.bilinear)


def test_warped_vrt_cancel_from_other_thread_and_recovery(large_tiff: Path) -> None:
    """Cancelling a WarpedVRT read from another thread stops promptly and leaves the VRT usable."""
    token = terrio.CancelToken()
    started = threading.Event()
    transform = from_bounds(*BOUNDS, 512, 512)

    def worker(vrt: WarpedVRT) -> None:
        with terrio.thread_limit(1), terrio.cancel_scope(token):
            started.set()
            vrt.read(1)

    with rio.open(large_tiff) as src:
        with WarpedVRT(
            src,
            crs="EPSG:4326",
            width=512,
            height=512,
            transform=transform,
            resampling=Resampling.cubic,
        ) as vrt:
            with concurrent.futures.ThreadPoolExecutor(1) as pool:
                t0 = time.perf_counter()
                future = pool.submit(worker, vrt)
                assert started.wait(timeout=5.0)
                time.sleep(0.15)
                token.cancel()
                with pytest.raises(CancelledError):
                    future.result(timeout=5.0)
                elapsed = time.perf_counter() - t0
            assert elapsed < 2.0, f"cancellation took too long: {elapsed:.2f}s"
            # No half-written block was cached for this direct single-band read.
            assert len(vrt._blocks) == 0

            # Subsequent read on the same open VRT succeeds cleanly with exact pixels.
            small_win = Window(0, 0, 32, 32)
            got = vrt.read(1, window=small_win)
            with WarpedVRT(
                src,
                crs="EPSG:4326",
                width=512,
                height=512,
                transform=transform,
                resampling=Resampling.cubic,
            ) as fresh:
                expected = fresh.read(1, window=small_win)
            np.testing.assert_array_equal(got, expected)


def test_warped_vrt_block_path_no_partial_block_cached(large_tiff: Path) -> None:
    """A cancelled block-path WarpedVRT read never caches a half-written block."""
    token = terrio.CancelToken()
    transform = from_bounds(*BOUNDS, 512, 512)
    win = Window(0, 0, 512, 256)

    with rio.open(large_tiff) as src:
        with WarpedVRT(
            src,
            crs="EPSG:4326",
            width=512,
            height=512,
            transform=transform,
            resampling=Resampling.cubic,
        ) as vrt:
            with terrio.thread_limit(1), terrio.cancel_scope(token, timeout=0.15):
                with pytest.raises(CancelledError):
                    vrt.read(1, window=win)
            # Any block completed before cancel is valid; subsequent full read must match fresh VRT.
            got = vrt.read(1, window=Window(0, 0, 64, 64))
            with WarpedVRT(
                src,
                crs="EPSG:4326",
                width=512,
                height=512,
                transform=transform,
                resampling=Resampling.cubic,
            ) as fresh:
                expected = fresh.read(1, window=Window(0, 0, 64, 64))
            np.testing.assert_array_equal(got, expected)


def test_warped_vrt_python_source_path_cancels_from_other_thread(large_tiff: Path) -> None:
    """RegionWarp.warp releases the GIL under cancel_scope so cross-thread cancel works."""
    token = terrio.CancelToken()
    started = threading.Event()
    transform = from_bounds(*BOUNDS, 512, 512)

    with rio.open(large_tiff) as src:
        # Wrapping _read_level forces WarpedVRT onto _source_window + RegionWarp.warp.
        orig = src._read_level
        src._read_level = lambda bands, window, level, **kw: orig(bands, window, level, **kw)  # type: ignore[method-assign]

        def worker() -> None:
            with (
                terrio.thread_limit(1),
                terrio.cancel_scope(token),
                WarpedVRT(
                    src,
                    crs="EPSG:4326",
                    width=512,
                    height=512,
                    transform=transform,
                    resampling=Resampling.cubic,
                ) as vrt,
            ):
                started.set()
                vrt.read(1)

        with concurrent.futures.ThreadPoolExecutor(1) as pool:
            t0 = time.perf_counter()
            future = pool.submit(worker)
            assert started.wait(timeout=5.0)
            time.sleep(0.15)
            token.cancel()
            with pytest.raises(CancelledError):
                future.result(timeout=5.0)
            elapsed = time.perf_counter() - t0
        assert elapsed < 2.5, f"RegionWarp.warp cancellation took too long: {elapsed:.2f}s"


def test_asyncio_to_thread_propagates_cancel_scope(large_tiff: Path) -> None:
    """asyncio.to_thread automatically carries cancel_scope into unmodified rasterio code."""
    transform = from_bounds(*BOUNDS, 512, 512)

    def unmodified_rasterio_read(path: Path) -> np.ndarray:
        with terrio.thread_limit(1):
            with (
                rio.open(path) as src,
                WarpedVRT(
                    src,
                    crs="EPSG:4326",
                    width=512,
                    height=512,
                    transform=transform,
                    resampling=Resampling.cubic,
                ) as vrt,
            ):
                return vrt.read(1)

    async def run() -> float:
        t0 = time.perf_counter()
        with terrio.cancel_scope(timeout=0.2):
            with pytest.raises(CancelledError):
                await asyncio.to_thread(unmodified_rasterio_read, large_tiff)
        return time.perf_counter() - t0

    elapsed = asyncio.run(run())
    assert elapsed < 2.0, f"asyncio.to_thread timeout took too long: {elapsed:.2f}s"


def test_reproject_and_terrio_warp_cancel_promptly(large_tiff: Path) -> None:
    """reproject and terrio.warp stop promptly under timeout/token and progress callbacks."""
    transform = from_bounds(*BOUNDS, 512, 512)

    # 1. reproject with cancel_scope(timeout=...) leaves destination untouched.
    dst = np.full((512, 512), 42, dtype=np.uint8)
    with rio.open(large_tiff) as src:
        t0 = time.perf_counter()
        with terrio.thread_limit(1), terrio.cancel_scope(timeout=0.2):
            with pytest.raises(CancelledError):
                reproject(
                    rio.band(src, 1),
                    dst,
                    dst_transform=transform,
                    dst_crs="EPSG:4326",
                    resampling=Resampling.cubic,
                )
        elapsed = time.perf_counter() - t0
    assert elapsed < 2.0, f"reproject timeout took too long: {elapsed:.2f}s"
    assert np.all(dst == 42)

    # 2. terrio.warp with progress callback cancels inside a slow chunk (not waiting 7+s!).
    t0 = time.perf_counter()
    reports: list[float] = []

    def progress(frac: float) -> bool:
        reports.append(frac)
        return time.perf_counter() - t0 < 0.2

    with terrio.thread_limit(1):
        with pytest.raises(CancelledError):
            terrio.warp(
                str(large_tiff),
                t_srs="EPSG:4326",
                te=BOUNDS,
                ts=(512, 512),
                resampling="cubic",
                progress=progress,
            )
    elapsed = time.perf_counter() - t0
    assert elapsed < 2.0, f"terrio.warp progress cancel took too long: {elapsed:.2f}s"
    assert reports[0] == 0.0
    assert reports == sorted(reports)
    assert len(reports) >= 2


def test_resampled_reader_read_cancels_and_recovers(large_tiff: Path) -> None:
    """DatasetReader resampled read cancels promptly and subsequent reads succeed."""
    with rio.open(large_tiff) as src:
        t0 = time.perf_counter()
        with terrio.thread_limit(1), terrio.cancel_scope(timeout=0.15):
            with pytest.raises(CancelledError):
                src.read(1, out_shape=(512, 512), resampling=Resampling.cubic)
        elapsed = time.perf_counter() - t0
        assert elapsed < 2.0, f"resampled read timeout took too long: {elapsed:.2f}s"

        # Dataset remains usable after cancellation.
        tile = src.read(1, window=Window(0, 0, 64, 64))
        assert tile.shape == (64, 64)


def test_warped_vrt_progress_callbacks(small_tiff: Path) -> None:
    """Tests progress on WarpedVRT, WarpedVRT.read override, cancellation, and exceptions."""
    transform = from_bounds(-10, -10, 10, 10, 32, 32)
    with rio.open(small_tiff) as src:
        with pytest.raises(TypeError):
            WarpedVRT(src, crs="EPSG:4326", progress=123)  # type: ignore[arg-type]

        default_seen: list[float] = []
        with WarpedVRT(
            src,
            crs="EPSG:4326",
            width=32,
            height=32,
            transform=transform,
            resampling=Resampling.bilinear,
            progress=default_seen.append,
        ) as vrt:
            assert "progress" not in vrt.warp_extras
            out = vrt.read(1)
            assert out.shape == (32, 32)
            assert default_seen[0] == 0.0
            assert default_seen[-1] == 1.0
            assert default_seen == sorted(default_seen)
            assert all(0.0 <= f <= 1.0 for f in default_seen)

            # Per-read override replaces VRT default.
            override_seen: list[float] = []
            prev_len = len(default_seen)
            vrt.read(1, progress=override_seen.append)
            assert len(default_seen) == prev_len
            assert override_seen[0] == 0.0 and override_seen[-1] == 1.0

            # progress=None suppresses VRT default for that read.
            vrt.read(1, progress=None)
            assert len(default_seen) == prev_len

            # Returning False cancels at 0.0 and at 1.0.
            with pytest.raises(CancelledError):
                vrt.read(1, progress=lambda f: False)
            with pytest.raises(CancelledError):
                vrt.read(1, progress=lambda f: f < 1.0)

            # Callback exceptions propagate unchanged.
            boom = RuntimeError("callback error")

            def failing(f: float) -> bool:
                if f >= 1.0:
                    raise boom
                return True

            with pytest.raises(RuntimeError) as exc_info:
                vrt.read(1, progress=failing)
            assert exc_info.value is boom


def test_reproject_progress_callbacks(small_tiff: Path) -> None:
    """Tests progress on reproject across Band, array, masked, and dst_alpha paths."""
    transform = from_bounds(-10, -10, 10, 10, 32, 32)
    with rio.open(small_tiff) as src:
        with pytest.raises(TypeError):
            reproject(
                rio.band(src, 1),
                np.empty((32, 32), dtype=np.uint8),
                dst_transform=transform,
                dst_crs="EPSG:4326",
                progress="bad",  # type: ignore[arg-type]
            )

        # Band path.
        seen_band: list[float] = []
        dst = np.zeros((32, 32), dtype=np.uint8)
        reproject(
            rio.band(src, 1),
            dst,
            dst_transform=transform,
            dst_crs="EPSG:4326",
            resampling=Resampling.bilinear,
            progress=seen_band.append,
        )
        assert seen_band[0] == 0.0 and seen_band[-1] == 1.0
        assert seen_band == sorted(seen_band)

        # Cancelling at 1.0 leaves destination untouched.
        untouched = np.full((32, 32), 99, dtype=np.uint8)
        with pytest.raises(CancelledError):
            reproject(
                rio.band(src, 1),
                untouched,
                dst_transform=transform,
                dst_crs="EPSG:4326",
                progress=lambda f: f < 1.0,
            )
        assert np.all(untouched == 99)

        # Array path (plain and masked).
        arr = src.read(1)
        for masked in (False, True):
            seen_arr: list[float] = []
            reproject(
                arr,
                src_transform=src.transform,
                src_crs=src.crs,
                dst_crs="EPSG:4326",
                masked=masked,
                progress=seen_arr.append,
            )
            assert seen_arr[0] == 0.0 and seen_arr[-1] == 1.0
            assert seen_arr == sorted(seen_arr)
            assert all(0.0 <= f <= 1.0 for f in seen_arr)

        # Callback exception propagates unchanged on both paths.
        err = ValueError("reproject callback failure")

        def fail_at_end(f: float) -> bool:
            if f >= 1.0:
                raise err
            return True

        with pytest.raises(ValueError) as exc1:
            reproject(
                rio.band(src, 1),
                np.zeros((32, 32), dtype=np.uint8),
                dst_transform=transform,
                dst_crs="EPSG:4326",
                progress=fail_at_end,
            )
        assert exc1.value is err

        with pytest.raises(ValueError) as exc2:
            reproject(
                arr,
                src_transform=src.transform,
                src_crs=src.crs,
                dst_crs="EPSG:4326",
                progress=fail_at_end,
            )
        assert exc2.value is err
