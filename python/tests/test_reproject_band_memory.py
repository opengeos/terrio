"""Regression tests for bounded source-window memory in `WarpedVRT` and `reproject`.

Covers issue #1611:
- A reduced reprojected read of a large tiled GeoTIFF without overviews through both
  `WarpedVRT` and `terrio.rio.warp.reproject(rio.band(src, ...), ...)` reads bounded
  source windows respecting `warp_mem_limit` (64 MB default when 0) rather than holding
  the entire source window in memory.
- Peak RSS stays bounded and comparable to `terrio.warp` even at 65,536 x 65,536, with
  identical output pixels (matching SHA-256) across `terrio.warp`, `WarpedVRT`, and `reproject`.
- Exact pixel parity across resamplings, multi-band nodata, `init_dest_nodata=False`,
  alpha/masked destinations, dtype conversions, `Band` destinations, `WarpedVRT` sources,
  `MemoryFile` sources, `overview_level`, and `grid_invariant=False`.
"""

from __future__ import annotations

import gc
import json
import os
import struct
import subprocess
import sys
import textwrap
import weakref
from pathlib import Path

import numpy as np
import pytest
from affine import Affine

import terrio
import terrio.rio as trio
from terrio.rio.enums import Resampling
from terrio.rio.io import MemoryFile
from terrio.rio.transform import from_bounds, from_origin
from terrio.rio.vrt import WarpedVRT
from terrio.rio.warp import reproject

HALF = 20037508.342789244
TILE = 256
OUT_4326 = from_bounds(-170, -80, 170, 80, 256, 256)

needs_proc = pytest.mark.skipif(
    not os.path.exists("/proc/self/status"), reason="reads peak RSS from /proc/self/status"
)


def _bits(arr: np.ndarray) -> np.ndarray:
    arr = np.ascontiguousarray(arr)
    return arr.view(f"u{arr.dtype.itemsize}")


def _write_sparse_alias_tiff(path: Path, size: int) -> None:
    """Write a tiled uncompressed uint8 Web Mercator GeoTIFF of `size x size` (< 1 MB on disk).

    Every tile points at one of four stored 256 x 256 tiles, matching the reproducer from
    issue #1611 so tests can exercise 16,384^2 and 65,536^2 rasters quickly and cleanly.
    """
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
    for arr in arrays:
        at.append(at[-1] + len(arr))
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


def _write_raster(
    path: Path,
    data: np.ndarray,
    *,
    transform: Affine,
    crs: str = "EPSG:3857",
    nodata: float | None = None,
    overviews: list[int] | None = None,
) -> Path:
    bands, height, width = data.shape
    profile: dict[str, object] = {
        "driver": "GTiff",
        "width": width,
        "height": height,
        "count": bands,
        "dtype": data.dtype.name,
        "crs": crs,
        "transform": transform,
    }
    if nodata is not None:
        profile["nodata"] = nodata
    with trio.open(path, "w", **profile) as dst:
        dst.write(data)
        if overviews:
            dst.build_overviews(overviews, Resampling.average)
    return path


def _pattern(bands: int, height: int, width: int, dtype: str = "uint8") -> np.ndarray:
    yy, xx = np.mgrid[0:height, 0:width]
    out = np.empty((bands, height, width), dtype=dtype)
    for b in range(bands):
        if np.dtype(dtype).kind == "f":
            out[b] = ((xx * (b + 1) + yy * (b + 3)) % 251) * 0.5 + b * 10.0
        elif dtype == "int8":
            out[b] = (((xx * (b + 1) + yy * (b + 3) + b * 17) % 200) - 100).astype(dtype)
        else:
            out[b] = ((xx * (b + 1) + yy * (b + 3) + b * 19) % 250 + 1).astype(dtype)
    return out


@needs_proc
def test_large_reduced_read_bounded_rss_and_identical_pixels_at_65536(tmp_path: Path) -> None:
    """At 65,536^2 without overviews, WarpedVRT and reproject match terrio.warp."""
    src_path = tmp_path / "source65536.tif"
    _write_sparse_alias_tiff(src_path, 65536)

    child = textwrap.dedent(
        """
        import hashlib, json, sys
        import numpy as np
        import terrio
        import terrio.rio as rio
        from terrio.rio.enums import Resampling
        from terrio.rio.transform import from_bounds
        from terrio.rio.vrt import WarpedVRT
        from terrio.rio.warp import reproject

        OUT = from_bounds(-170, -80, 170, 80, 256, 256)

        def mem():
            with open("/proc/self/status") as f:
                fields = (line.partition(":") for line in f)
                return {
                    k: int(v.split()[0]) * 1024
                    for k, _, v in fields
                    if k in ("VmHWM", "VmRSS")
                }

        path, how = sys.argv[1], sys.argv[2]
        with rio.open(path) as src:
            # Reset VmHWM when permitted so the delta reflects the read rather than import peaks.
            try:
                with open("/proc/self/clear_refs", "w") as f:
                    f.write("5\\n")
            except OSError:
                pass
            before = mem()
            if how == "WarpedVRT":
                with WarpedVRT(
                    src, crs="EPSG:4326", transform=OUT, width=256, height=256,
                    resampling=Resampling.nearest,
                ) as vrt:
                    data = vrt.read(1)
            elif how == "reproject":
                data = np.zeros((256, 256), "uint8")
                reproject(
                    rio.band(src, 1), data, dst_transform=OUT, dst_crs="EPSG:4326",
                    resampling=Resampling.nearest,
                )
            else:
                data = np.asarray(
                    terrio.warp(
                        path, t_srs="EPSG:4326", te=(-170, -80, 170, 80),
                        ts=(256, 256), resampling="near",
                    ).read()
                )[0]
            peak_mib = (mem()["VmHWM"] - before["VmRSS"]) / 2**20
        digest = hashlib.sha256(np.ascontiguousarray(data).tobytes()).hexdigest()
        print(json.dumps({"peak_mib": peak_mib, "sha256": digest}))
        """
    )

    results: dict[str, dict[str, object]] = {}
    for how in ("terrio.warp", "WarpedVRT", "reproject"):
        proc = subprocess.run(
            [sys.executable, "-c", child, str(src_path), how],
            capture_output=True,
            text=True,
            check=True,
        )
        results[how] = json.loads(proc.stdout.splitlines()[-1])

    ref_hash = results["terrio.warp"]["sha256"]
    assert results["WarpedVRT"]["sha256"] == ref_hash
    assert results["reproject"]["sha256"] == ref_hash
    # Before the fix, WarpedVRT added ~1,626 MiB and reproject ~6,066 MiB at 65,536^2.
    assert float(results["WarpedVRT"]["peak_mib"]) < 512, results
    assert float(results["reproject"]["peak_mib"]) < 512, results


@pytest.mark.parametrize("limit_mb", [0, 8])
def test_warpedvrt_and_reproject_bound_source_windows_on_16384(
    tmp_path: Path, limit_mb: int
) -> None:
    """Both WarpedVRT and reproject split source windows to fit `warp_mem_limit`."""
    src_path = tmp_path / "source16384.tif"
    _write_sparse_alias_tiff(src_path, 16384)
    budget_bytes = (limit_mb if limit_mb > 0 else 64) * 1024 * 1024

    ref = np.asarray(
        terrio.warp(
            str(src_path),
            t_srs="EPSG:4326",
            te=(-170, -80, 170, 80),
            ts=(256, 256),
            resampling="near",
        ).read()
    )[0]

    # WarpedVRT (Rust fast path checked via `_window_hook`).
    with trio.open(src_path) as src:
        with WarpedVRT(
            src,
            crs="EPSG:4326",
            transform=OUT_4326,
            width=256,
            height=256,
            resampling=Resampling.nearest,
            warp_mem_limit=limit_mb,
        ) as vrt:
            vrt_windows: list[tuple[int, int, int, int]] = []
            vrt_rust: list[bool] = []
            vrt._window_hook = lambda _lvl, win, rust: (
                vrt_windows.append(win),
                vrt_rust.append(rust),
            )
            vrt_out = vrt.read(1)
    assert len(vrt_windows) > 1
    assert all(vrt_rust)
    assert max(w * h for _, _, w, h in vrt_windows) <= budget_bytes
    np.testing.assert_array_equal(vrt_out, ref)

    # reproject (native Rust fast path).
    with trio.open(src_path) as src:
        native_out = np.zeros((256, 256), "uint8")
        reproject(
            trio.band(src, 1),
            native_out,
            dst_transform=OUT_4326,
            dst_crs="EPSG:4326",
            resampling=Resampling.nearest,
            warp_mem_limit=limit_mb,
        )
    np.testing.assert_array_equal(native_out, ref)

    # reproject (Python chunked path spied via `src.read`).
    with trio.open(src_path) as src:
        seen_windows: list[tuple[int, int, int, int]] = []
        own_read = src.read

        def spy_read(*args, **kwargs):
            win = kwargs.get("window")
            assert win is not None, "whole band was read"
            seen_windows.append(
                (int(win.col_off), int(win.row_off), int(win.width), int(win.height))
            )
            return own_read(*args, **kwargs)

        src.read = spy_read  # type: ignore[method-assign]
        spied_out = np.zeros((256, 256), "uint8")
        reproject(
            trio.band(src, 1),
            spied_out,
            dst_transform=OUT_4326,
            dst_crs="EPSG:4326",
            resampling=Resampling.nearest,
            warp_mem_limit=limit_mb,
        )
    assert len(seen_windows) > 1
    assert max(w * h for _, _, w, h in seen_windows) <= budget_bytes
    np.testing.assert_array_equal(spied_out, ref)


@pytest.mark.parametrize(
    "resampling,warp_name",
    [
        (Resampling.nearest, "near"),
        (Resampling.bilinear, "bilinear"),
        (Resampling.cubic, "cubic"),
        (Resampling.lanczos, "lanczos"),
        (Resampling.average, "average"),
        (Resampling.mode, "mode"),
        (Resampling.sum, "sum"),
    ],
)
def test_reproject_warpedvrt_and_warp_match_across_resamplings(
    tmp_path: Path, resampling: Resampling, warp_name: str
) -> None:
    """`terrio.warp`, `WarpedVRT`, and chunked `reproject` produce identical pixels."""
    n = 1024
    yy, xx = np.mgrid[0:n, 0:n]
    data = ((np.sin(xx / 17.0) + np.cos(yy / 19.0) + 2.0) * 50.0).astype("float32")[None]
    gt = Affine(2 * HALF / n, 0, -HALF, 0, -2 * HALF / n, HALF)
    path = _write_raster(tmp_path / f"{warp_name}.tif", data, transform=gt, crs="EPSG:3857")
    dst_gt = from_bounds(-160, -70, 160, 70, 64, 64)

    ref = np.asarray(
        terrio.warp(
            str(path),
            t_srs="EPSG:4326",
            te=(-160, -70, 160, 70),
            ts=(64, 64),
            resampling=warp_name,
        ).read()
    )[0]

    with trio.open(path) as src:
        with WarpedVRT(
            src,
            crs="EPSG:4326",
            transform=dst_gt,
            width=64,
            height=64,
            resampling=resampling,
            warp_mem_limit=1,
        ) as vrt:
            vrt_out = vrt.read(1)

        rep_out = np.zeros((64, 64), "float32")
        reproject(
            trio.band(src, 1),
            rep_out,
            dst_transform=dst_gt,
            dst_crs="EPSG:4326",
            resampling=resampling,
            warp_mem_limit=1,
        )

    np.testing.assert_array_equal(_bits(vrt_out), _bits(ref), err_msg=warp_name)
    np.testing.assert_array_equal(_bits(rep_out), _bits(ref), err_msg=warp_name)


@pytest.mark.parametrize("nodata", [None, 255])
def test_reproject_multiband_splits_and_matches_array_reproject(
    tmp_path: Path, nodata: int | None
) -> None:
    """Multi-band `reproject` splits under `warp_mem_limit=1` and matches array `reproject`."""
    # 1024 x 1024 x 4 uint8 (~2.5 MiB source window) forces multiple splits under warp_mem_limit=1.
    data = _pattern(4, 1024, 1024, "uint8")
    if nodata is not None:
        # Place nodata pixels in the right half only to exercise chunk-independent nodata avoidance.
        data[:, 200:280, 700:800] = nodata
        data[0, :, :512] = 7
    gt = Affine(2 * HALF / 1024, 0, -HALF, 0, -2 * HALF / 1024, HALF)
    path = _write_raster(tmp_path / "mb.tif", data, transform=gt, crs="EPSG:3857", nodata=nodata)
    dst_gt = from_bounds(-170, -75, 170, 75, 128, 128)
    dst_nodata = 7 if nodata is not None else None

    for bidx in ([1, 2, 3, 4], [4, 2], [2, 2]):
        arr_expected = np.zeros((len(bidx), 128, 128), "uint8")
        reproject(
            data[[b - 1 for b in bidx]],
            arr_expected,
            src_transform=gt,
            src_crs="EPSG:3857",
            src_nodata=nodata,
            dst_transform=dst_gt,
            dst_crs="EPSG:4326",
            dst_nodata=dst_nodata,
            resampling=Resampling.nearest,
        )

        with trio.open(path) as src:
            # Native Rust fast path with tight memory limit.
            native_out = np.zeros((len(bidx), 128, 128), "uint8")
            reproject(
                trio.band(src, bidx),
                native_out,
                dst_transform=dst_gt,
                dst_crs="EPSG:4326",
                dst_nodata=dst_nodata,
                resampling=Resampling.nearest,
                warp_mem_limit=1,
            )
            np.testing.assert_array_equal(native_out, arr_expected)

            # Spied Python path verifying multiple bounded windows.
            seen: list[tuple[int, int]] = []
            own_read = src.read

            def spy_read(*args, own=own_read, log=seen, **kwargs):
                win = kwargs.get("window")
                assert win is not None
                log.append((int(win.width), int(win.height)))
                return own(*args, **kwargs)

            src.read = spy_read  # type: ignore[method-assign]
            spied_out = np.zeros((len(bidx), 128, 128), "uint8")
            reproject(
                trio.band(src, bidx),
                spied_out,
                dst_transform=dst_gt,
                dst_crs="EPSG:4326",
                dst_nodata=dst_nodata,
                resampling=Resampling.nearest,
                warp_mem_limit=1,
            )
            if len(bidx) >= 4:
                assert len(seen) > 1
            np.testing.assert_array_equal(spied_out, arr_expected)


@pytest.mark.parametrize("dst_nodata", [None, 0])
def test_reproject_band_init_dest_nodata_false_preserves_untouched_pixels(
    tmp_path: Path, dst_nodata: int | None
) -> None:
    """`init_dest_nodata=False` keeps existing values where nothing warps, across split parts."""
    data = _pattern(1, 512, 512, "uint8")
    gt = Affine(10.0, 0, 0.0, 0, -10.0, 5120.0)
    path = _write_raster(tmp_path / "init_false.tif", data, transform=gt, crs="EPSG:3857")
    # Destination extends beyond the source on all sides so some parts are partial or empty.
    dst_gt = Affine(40.0, 0, -1000.0, 0, -40.0, 6120.0)
    base = np.full((180, 180), 42, dtype="uint8")
    base[0, 0] = 0

    expected = base.copy()
    reproject(
        data[0],
        expected,
        src_transform=gt,
        src_crs="EPSG:3857",
        dst_transform=dst_gt,
        dst_crs="EPSG:3857",
        dst_nodata=dst_nodata,
        init_dest_nodata=False,
        resampling=Resampling.bilinear,
    )

    with trio.open(path) as src:
        got = base.copy()
        reproject(
            trio.band(src, 1),
            got,
            dst_transform=dst_gt,
            dst_crs="EPSG:3857",
            dst_nodata=dst_nodata,
            init_dest_nodata=False,
            resampling=Resampling.bilinear,
            warp_mem_limit=1,
        )
    np.testing.assert_array_equal(got, expected)
    assert int(got[0, 0]) == 0
    assert int(got[179, 179]) == 42

    # Also verify writable `Band` destination with `init_dest_nodata=False`.
    dst_path = _write_raster(
        tmp_path / "dst_band.tif", base[None], transform=dst_gt, crs="EPSG:3857", nodata=dst_nodata
    )
    with trio.open(path) as src, trio.open(dst_path, "r+") as dst:
        reproject(
            trio.band(src, 1),
            trio.band(dst, 1),
            init_dest_nodata=False,
            resampling=Resampling.bilinear,
            warp_mem_limit=1,
        )
    with trio.open(dst_path) as dst:
        np.testing.assert_array_equal(dst.read(1), expected)


def test_reproject_band_alpha_masked_and_partial_alpha_rejection(tmp_path: Path) -> None:
    """`src_alpha`, `dst_alpha`, `masked=True`, and partial-alpha rejection work on band sources."""
    data = _pattern(4, 256, 256, "float32")
    data[3] = 255.0
    data[3, 80:160, 60:140] = 0.0
    gt = Affine(10.0, 0, 500000.0, 0, -10.0, 4500000.0)
    path = _write_raster(tmp_path / "rgba.tif", data, transform=gt, crs="EPSG:32613")
    dst_gt = Affine(25.0, 0, 499500.0, 0, -25.0, 4500500.0)

    # 1) src_alpha=4, dst_alpha=5 into 5-band array.
    expected = np.zeros((5, 140, 140), "float32")
    reproject(
        data,
        expected,
        src_transform=gt,
        src_crs="EPSG:32613",
        dst_transform=dst_gt,
        dst_crs="EPSG:32613",
        src_alpha=4,
        dst_alpha=5,
        resampling=Resampling.bilinear,
    )
    with trio.open(path) as src:
        got = np.zeros((5, 140, 140), "float32")
        reproject(
            trio.band(src, [1, 2, 3, 4]),
            got,
            dst_transform=dst_gt,
            dst_crs="EPSG:32613",
            src_alpha=4,
            dst_alpha=5,
            resampling=Resampling.bilinear,
            warp_mem_limit=1,
        )
    np.testing.assert_array_equal(_bits(got), _bits(expected))

    # 2) destination=None with masked=True.
    expected_m, expected_t = reproject(
        data[:3],
        src_transform=gt,
        src_crs="EPSG:32613",
        dst_crs="EPSG:3857",
        masked=True,
        resampling=Resampling.nearest,
    )
    with trio.open(path) as src:
        got_m, got_t = reproject(
            trio.band(src, [1, 2, 3]),
            dst_crs="EPSG:3857",
            masked=True,
            resampling=Resampling.nearest,
            warp_mem_limit=1,
        )
    assert got_t == expected_t
    assert isinstance(got_m, np.ma.MaskedArray)
    np.testing.assert_array_equal(_bits(np.ma.getdata(got_m)), _bits(np.ma.getdata(expected_m)))
    np.testing.assert_array_equal(np.ma.getmaskarray(got_m), np.ma.getmaskarray(expected_m))

    # 3) Partial transparency is still rejected.
    bad = data.copy()
    bad[3, 10, 10] = 128.0
    bad_path = _write_raster(tmp_path / "partial.tif", bad, transform=gt, crs="EPSG:32613")
    with trio.open(bad_path) as src, pytest.raises(ValueError, match="binary alpha"):
        reproject(
            trio.band(src, [1, 2, 3, 4]),
            np.zeros((4, 64, 64), "float32"),
            dst_transform=dst_gt,
            dst_crs="EPSG:32613",
            src_alpha=4,
            dst_alpha=4,
        )


@pytest.mark.parametrize(
    "src_dtype,dst_dtype,dst_nodata",
    [
        ("uint8", "float32", -9999.0),
        ("float32", "uint8", 0),
        ("int16", "float32", -9999.0),
        ("int8", "int8", -128),
    ],
)
def test_reproject_band_dtype_conversions_match_array(
    tmp_path: Path, src_dtype: str, dst_dtype: str, dst_nodata: float
) -> None:
    """Band `reproject` matches array `reproject` across widening, narrowing, and int8 casts."""
    data = _pattern(1, 256, 256, src_dtype)
    gt = Affine(10.0, 0, 500000.0, 0, -10.0, 4500000.0)
    path = _write_raster(
        tmp_path / f"{src_dtype}_{dst_dtype}.tif", data, transform=gt, crs="EPSG:32613"
    )
    dst_gt = Affine(15.0, 0, 499900.0, 0, -15.0, 4500100.0)

    expected = np.zeros((180, 180), dst_dtype)
    reproject(
        data[0],
        expected,
        src_transform=gt,
        src_crs="EPSG:32613",
        dst_transform=dst_gt,
        dst_crs="EPSG:32613",
        dst_nodata=dst_nodata,
        resampling=Resampling.bilinear,
    )
    with trio.open(path) as src:
        got = np.zeros((180, 180), dst_dtype)
        reproject(
            trio.band(src, 1),
            got,
            dst_transform=dst_gt,
            dst_crs="EPSG:32613",
            dst_nodata=dst_nodata,
            resampling=Resampling.bilinear,
            warp_mem_limit=1,
        )
    np.testing.assert_array_equal(_bits(got), _bits(expected))


def test_reproject_from_warpedvrt_memoryfile_and_overview_level(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    """`WarpedVRT`, `MemoryFile`, and `overview_level` sources warp in bounded parts."""
    data = _pattern(1, 512, 512, "float32")
    gt = Affine(2 * HALF / 512, 0, -HALF, 0, -2 * HALF / 512, HALF)
    path = _write_raster(
        tmp_path / "ovr.tif", data, transform=gt, crs="EPSG:3857", overviews=[2, 4]
    )
    dst_gt = from_bounds(-160, -70, 160, 70, 64, 64)

    # 1) MemoryFile source.
    with MemoryFile(path.read_bytes()) as mem, mem.open() as src:
        mem_out = np.zeros((64, 64), "float32")
        reproject(
            trio.band(src, 1),
            mem_out,
            dst_transform=dst_gt,
            dst_crs="EPSG:4326",
            resampling=Resampling.bilinear,
            warp_mem_limit=1,
        )
    with trio.open(path) as src:
        file_out = np.zeros((64, 64), "float32")
        reproject(
            trio.band(src, 1),
            file_out,
            dst_transform=dst_gt,
            dst_crs="EPSG:4326",
            resampling=Resampling.bilinear,
            warp_mem_limit=1,
        )
    np.testing.assert_array_equal(_bits(mem_out), _bits(file_out))

    # 2) WarpedVRT as source to reproject (goes through Python chunked path).
    vrt_gt = from_bounds(-170, -80, 170, 80, 256, 256)
    with (
        trio.open(path) as src,
        WarpedVRT(
            src,
            crs="EPSG:4326",
            transform=vrt_gt,
            width=256,
            height=256,
            resampling=Resampling.bilinear,
        ) as vrt,
    ):
        vrt_whole = vrt.read(1)
        expected_from_vrt = np.zeros((64, 64), "float32")
        reproject(
            vrt_whole,
            expected_from_vrt,
            src_transform=vrt.transform,
            src_crs=vrt.crs,
            dst_transform=dst_gt,
            dst_crs="EPSG:4326",
            resampling=Resampling.nearest,
        )
        got_from_vrt = np.zeros((64, 64), "float32")
        reproject(
            trio.band(vrt, 1),
            got_from_vrt,
            dst_transform=dst_gt,
            dst_crs="EPSG:4326",
            resampling=Resampling.nearest,
            warp_mem_limit=1,
        )
    np.testing.assert_array_equal(_bits(got_from_vrt), _bits(expected_from_vrt))

    # 3) overview_level=0 with Resampling.sum scales pixels and respects per-part sum budget.
    ones = np.ones((1, 512, 512), "float32")
    ones_gt = from_origin(0, 512, 1, 1)
    ones_path = _write_raster(
        tmp_path / "ones.tif", ones, transform=ones_gt, crs="EPSG:3857", overviews=[4]
    )
    sum_gt = from_origin(0, 512, 16, 16)
    with trio.open(ones_path, overview_level=0) as ovr_src:
        out = np.zeros((32, 32), "float64")
        reproject(
            trio.band(ovr_src, 1),
            out,
            dst_transform=sum_gt,
            dst_crs="EPSG:3857",
            resampling=Resampling.sum,
            warp_mem_limit=1,
        )
    assert out.sum() == pytest.approx(512 * 512)

    # Under a tight sum budget smaller than the full raster (1 MiB) but larger than a split part,
    # chunked sum succeeds while a 1x1 unsplittable sum is refused before reading.
    monkeypatch.setenv("TERRIO_WARP_SUM_MAX_BYTES", "500000")
    with trio.open(ones_path) as src:
        split_sum = np.zeros((32, 32), "float64")
        reproject(
            trio.band(src, 1),
            split_sum,
            dst_transform=sum_gt,
            dst_crs="EPSG:3857",
            resampling=Resampling.sum,
            warp_mem_limit=1,
        )
        assert split_sum.sum() == pytest.approx(512 * 512)
        with pytest.raises(terrio.ResourceLimitError, match=r"TERRIO_WARP_SUM_MAX_BYTES=500000"):
            reproject(
                trio.band(src, 1),
                np.zeros((1, 1), "float64"),
                dst_transform=from_origin(0, 512, 512, 512),
                dst_crs="EPSG:3857",
                resampling=Resampling.sum,
                warp_mem_limit=1,
            )


def test_reproject_band_gdal_grid_policy_and_periodic_longitude(tmp_path: Path) -> None:
    """`grid_invariant=False` (GDAL policy) and `periodic_longitude` work on band sources."""
    data = _pattern(1, 180, 360, "float32")
    gt = Affine(1.0, 0, -180.0, 0, -1.0, 90.0)
    path = _write_raster(tmp_path / "global.tif", data, transform=gt, crs="EPSG:4326")
    dst_gt = Affine(0.25, 0, 175.0, 0, -0.25, 10.0)

    for grid_invariant in (True, False):
        for periodic in (True, False):
            expected = np.zeros((20, 40), "float32")
            reproject(
                data[0],
                expected,
                src_transform=gt,
                src_crs="EPSG:4326",
                dst_transform=dst_gt,
                dst_crs="EPSG:4326",
                resampling=Resampling.bilinear,
                grid_invariant=grid_invariant,
                periodic_longitude=periodic,
            )
            with trio.open(path) as src:
                got = np.zeros((20, 40), "float32")
                reproject(
                    trio.band(src, 1),
                    got,
                    dst_transform=dst_gt,
                    dst_crs="EPSG:4326",
                    resampling=Resampling.bilinear,
                    grid_invariant=grid_invariant,
                    periodic_longitude=periodic,
                )
            np.testing.assert_array_equal(_bits(got), _bits(expected))


def test_reproject_multiband_init_dest_nodata_false_matches_array(tmp_path: Path) -> None:
    """Multi-band `init_dest_nodata=False` with `dst_nodata=0` matches the array path."""
    data = np.full((3, 64, 64), 42, dtype="uint8")
    data[:, :16, :16] = 0
    gt = from_origin(0.0, 64.0, 1.0, 1.0)
    path = _write_raster(tmp_path / "rgb.tif", data, transform=gt, crs="EPSG:3857")
    dst_gt = from_origin(-10.0, 74.0, 1.0, 1.0)

    for prefill in (7, 0):
        expected = np.full((3, 84, 84), prefill, dtype="uint8")
        reproject(
            data,
            expected,
            src_transform=gt,
            src_crs="EPSG:3857",
            dst_transform=dst_gt,
            dst_crs="EPSG:3857",
            dst_nodata=0,
            init_dest_nodata=False,
            resampling=Resampling.bilinear,
        )
        with trio.open(path) as src:
            got = np.full((3, 84, 84), prefill, dtype="uint8")
            reproject(
                trio.band(src, [1, 2, 3]),
                got,
                dst_transform=dst_gt,
                dst_crs="EPSG:3857",
                dst_nodata=0,
                init_dest_nodata=False,
                resampling=Resampling.bilinear,
            )
        np.testing.assert_array_equal(got, expected)


def test_reproject_band_class_level_read_monkeypatch_uses_python_path(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    """Replacing `DatasetReader.read` on the class routes band `reproject` through Python read."""
    from terrio.rio.io import DatasetReader

    data = np.full((1, 32, 32), 10, dtype="uint8")
    gt = from_origin(0.0, 32.0, 1.0, 1.0)
    path = _write_raster(tmp_path / "cls_patch.tif", data, transform=gt, crs="EPSG:3857")

    calls: list[object] = []
    orig_read = DatasetReader.read

    def patched_read(self, *args, **kwargs):
        calls.append(kwargs.get("window"))
        arr = orig_read(self, *args, **kwargs)
        return arr + np.uint8(5)

    monkeypatch.setattr(DatasetReader, "read", patched_read)
    with trio.open(path) as src:
        out = np.zeros((32, 32), "uint8")
        reproject(
            trio.band(src, 1),
            out,
            dst_transform=gt,
            dst_crs="EPSG:3857",
            resampling=Resampling.nearest,
        )
    assert len(calls) >= 1
    np.testing.assert_array_equal(out, np.full((32, 32), 15, dtype="uint8"))


def test_reproject_band_accepts_numpy_integer_band_index(tmp_path: Path) -> None:
    """`band(src, np.int64(1))` and `band(dst, np.int64(1))` work as scalar band indexes."""
    data = _pattern(2, 32, 32, "uint8")
    gt = from_origin(0.0, 32.0, 1.0, 1.0)
    src_path = _write_raster(tmp_path / "np_bidx_src.tif", data, transform=gt, crs="EPSG:3857")
    dst_path = _write_raster(
        tmp_path / "np_bidx_dst.tif",
        np.zeros((2, 32, 32), "uint8"),
        transform=gt,
        crs="EPSG:3857",
    )

    with trio.open(src_path) as src:
        out = np.zeros((32, 32), "uint8")
        reproject(
            trio.band(src, np.int64(2)),
            out,
            dst_transform=gt,
            dst_crs="EPSG:3857",
            resampling=Resampling.nearest,
        )
    np.testing.assert_array_equal(out, data[1])

    with trio.open(src_path) as src, trio.open(dst_path, "r+") as dst:
        reproject(
            trio.band(src, np.int64(2)),
            trio.band(dst, np.int64(1)),
            resampling=Resampling.nearest,
        )
    with trio.open(dst_path) as dst:
        np.testing.assert_array_equal(dst.read(1), data[1])


def test_reproject_band_validates_band_indexes_before_empty_window_skip(tmp_path: Path) -> None:
    """Out-of-range band indexes raise `IndexError` even when destination is off-source."""
    data = _pattern(1, 32, 32, "uint8")
    gt = from_origin(0.0, 32.0, 1.0, 1.0)
    path = _write_raster(tmp_path / "one_band.tif", data, transform=gt, crs="EPSG:3857")
    # Completely disjoint from [0, 32] x [0, 32].
    off_gt = from_origin(500.0, 532.0, 1.0, 1.0)

    with trio.open(path) as src:
        with pytest.raises(IndexError):
            reproject(
                trio.band(src, 2),
                np.zeros((16, 16), "uint8"),
                dst_transform=off_gt,
                dst_crs="EPSG:3857",
                dst_nodata=99,
            )
        # Valid band outside source extent still returns an initialized destination.
        out = np.zeros((16, 16), "uint8")
        reproject(
            trio.band(src, 1),
            out,
            dst_transform=off_gt,
            dst_crs="EPSG:3857",
            dst_nodata=99,
        )
        np.testing.assert_array_equal(out, np.full((16, 16), 99, dtype="uint8"))


def test_reproject_band_half_up_nodata_rounding_matches_across_skipped_and_processed(
    tmp_path: Path,
) -> None:
    """Skipped and processed regions both round `dst_nodata=-1.5` half-up to `-1` for int16."""
    data = np.full((1, 1024, 1024), 5, dtype="int16")
    gt = from_origin(0.0, 1024.0, 1.0, 1.0)
    path = _write_raster(tmp_path / "int16_nd.tif", data, transform=gt, crs="EPSG:3857")
    # Destination covers [-512, 1024] in x so the left third is off-source (skipped) while
    # the right two-thirds overlap the source and include unwritten border rows.
    dst_gt = from_origin(-512.0, 1100.0, 1.0, 1.0)
    dst_shape = (1100, 1536)

    with trio.open(path) as src:
        got = np.full(dst_shape, 99, dtype="int16")
        reproject(
            trio.band(src, 1),
            got,
            dst_transform=dst_gt,
            dst_crs="EPSG:3857",
            dst_nodata=-1.5,
            resampling=Resampling.nearest,
            warp_mem_limit=1,
        )
    # Skipped off-source pixel (col 0) and unwritten pixel inside a processed part (row 0, col 600)
    # must both receive -1 (half-up), matching RegionWarp.
    assert int(got[500, 0]) == -1
    assert int(got[0, 600]) == -1
    assert int(got[500, 600]) == 5


def test_reproject_band_leaves_caller_array_unchanged_on_error(tmp_path: Path) -> None:
    """Failed reads or late-part partial-alpha errors do not mutate the caller's array."""
    data = _pattern(4, 256, 512, "float32")
    data[3] = 255.0
    # Partial alpha only in the right half so an earlier part succeeds before the later part fails.
    data[3, 100, 450] = 128.0
    gt = from_origin(0.0, 256.0, 1.0, 1.0)
    path = _write_raster(tmp_path / "late_partial.tif", data, transform=gt, crs="EPSG:3857")

    # 1) First read raises -> caller array untouched.
    with trio.open(path) as src:
        sentinel = np.full((4, 256, 512), 77.0, dtype="float32")
        before = sentinel.copy()

        def boom(*args, **kwargs):
            raise RuntimeError("simulated read failure")

        src.read = boom  # type: ignore[method-assign]
        with pytest.raises(RuntimeError, match="simulated read failure"):
            reproject(
                trio.band(src, [1, 2, 3, 4]),
                sentinel,
                dst_transform=gt,
                dst_crs="EPSG:3857",
                dst_nodata=-999.0,
                warp_mem_limit=1,
            )
        np.testing.assert_array_equal(sentinel, before)

    # 2) Late part fails on partial alpha -> caller array still untouched.
    with trio.open(path) as src:
        sentinel = np.full((4, 256, 512), 77.0, dtype="float32")
        before = sentinel.copy()
        with pytest.raises(ValueError, match="binary alpha"):
            reproject(
                trio.band(src, [1, 2, 3, 4]),
                sentinel,
                dst_transform=gt,
                dst_crs="EPSG:3857",
                dst_nodata=-999.0,
                src_alpha=4,
                dst_alpha=4,
                warp_mem_limit=1,
            )
        np.testing.assert_array_equal(sentinel, before)


def test_reproject_band_single_band_nodata_avoidance_independent_of_mem_limit(
    tmp_path: Path,
) -> None:
    """Single-band `init_dest_nodata=False` nodata avoidance does not change when split."""
    data = np.zeros((1, 448, 2048), dtype="uint8")
    gt = from_origin(0.0, 448.0, 1.0, 1.0)
    path = _write_raster(tmp_path / "zeros_2048x448.tif", data, transform=gt, crs="EPSG:3857")

    base = np.full((448, 2048), 7, dtype="uint8")
    # Single zero in the left half only.
    base[10, 10] = 0

    expected = base.copy()
    reproject(
        data[0],
        expected,
        src_transform=gt,
        src_crs="EPSG:3857",
        dst_transform=gt,
        dst_crs="EPSG:3857",
        dst_nodata=0,
        init_dest_nodata=False,
        resampling=Resampling.nearest,
    )

    with trio.open(path) as src:
        default_out = base.copy()
        reproject(
            trio.band(src, 1),
            default_out,
            dst_transform=gt,
            dst_crs="EPSG:3857",
            dst_nodata=0,
            init_dest_nodata=False,
            resampling=Resampling.nearest,
        )
        split_out = base.copy()
        reproject(
            trio.band(src, 1),
            split_out,
            dst_transform=gt,
            dst_crs="EPSG:3857",
            dst_nodata=0,
            init_dest_nodata=False,
            resampling=Resampling.nearest,
            warp_mem_limit=1,
        )

    np.testing.assert_array_equal(default_out, expected)
    np.testing.assert_array_equal(split_out, default_out)
    # Every written zero (including the right half) must be nudged to 1.
    assert int(split_out[200, 1800]) == 1


def test_reproject_band_releases_previous_source_window_before_next_read(tmp_path: Path) -> None:
    """The Python chunked path releases each part's source array before reading the next part."""
    data = _pattern(1, 1024, 1024, "float32")
    gt = from_origin(0.0, 1024.0, 1.0, 1.0)
    path = _write_raster(tmp_path / "release.tif", data, transform=gt, crs="EPSG:3857")

    with trio.open(path) as src:
        own_read = src.read
        prev_refs: list[weakref.ref[np.ndarray]] = []
        alive_during_next_read: list[bool] = []

        def spy_read(*args, **kwargs):
            gc.collect()
            if prev_refs:
                alive_during_next_read.append(prev_refs[-1]() is not None)
            arr = own_read(*args, **kwargs)
            prev_refs.append(weakref.ref(arr))
            return arr

        src.read = spy_read  # type: ignore[method-assign]
        out = np.zeros((1024, 1024), "float32")
        reproject(
            trio.band(src, 1),
            out,
            dst_transform=gt,
            dst_crs="EPSG:3857",
            resampling=Resampling.nearest,
            warp_mem_limit=1,
        )
    assert len(prev_refs) > 1
    assert alive_during_next_read == [False] * (len(prev_refs) - 1)


def test_reproject_band_sample_steps_all_single_pixel(tmp_path: Path) -> None:
    """A 1x1 destination with `SAMPLE_STEPS=ALL` and `grid_invariant=False` writes the pixel."""
    data = np.full((1, 16, 16), 42, dtype="uint8")
    gt = from_origin(0.0, 16.0, 1.0, 1.0)
    path = _write_raster(tmp_path / "one_px.tif", data, transform=gt, crs="EPSG:3857")

    with trio.open(path) as src:
        out = np.zeros((1, 1), "uint8")
        reproject(
            trio.band(src, 1),
            out,
            dst_transform=from_origin(5.0, 11.0, 1.0, 1.0),
            dst_crs="EPSG:3857",
            resampling=Resampling.nearest,
            grid_invariant=False,
            SAMPLE_STEPS="ALL",
        )
    assert int(out[0, 0]) == 42


def test_reproject_band_drops_unusable_src_nodata(tmp_path: Path) -> None:
    """Unusable `src_nodata=-9999` on UInt8 is dropped before working-type resolution."""
    zeros = np.zeros((1, 16, 16), dtype="uint8")
    gt = from_origin(0.0, 16.0, 1.0, 1.0)
    path = _write_raster(tmp_path / "u8_zeros.tif", zeros, transform=gt, crs="EPSG:3857")

    expected = np.zeros((16, 16), dtype="uint8")
    reproject(
        zeros[0],
        expected,
        src_transform=gt,
        src_crs="EPSG:3857",
        src_nodata=-9999,
        dst_transform=gt,
        dst_crs="EPSG:3857",
        dst_nodata=0,
        resampling=Resampling.nearest,
    )
    assert np.all(expected == 1)

    with trio.open(path) as src:
        got = np.zeros((16, 16), dtype="uint8")
        reproject(
            trio.band(src, 1),
            got,
            src_nodata=-9999,
            dst_transform=gt,
            dst_crs="EPSG:3857",
            dst_nodata=0,
            resampling=Resampling.nearest,
        )
    np.testing.assert_array_equal(got, expected)

    # Representable src_nodata=0 stays active (zeros remain masked as dst_nodata=9).
    expected_rep = np.zeros((16, 16), dtype="uint8")
    reproject(
        zeros[0],
        expected_rep,
        src_transform=gt,
        src_crs="EPSG:3857",
        src_nodata=0,
        dst_transform=gt,
        dst_crs="EPSG:3857",
        dst_nodata=9,
        resampling=Resampling.nearest,
    )
    with trio.open(path) as src:
        got_rep = np.zeros((16, 16), dtype="uint8")
        reproject(
            trio.band(src, 1),
            got_rep,
            src_nodata=0,
            dst_transform=gt,
            dst_crs="EPSG:3857",
            dst_nodata=9,
            resampling=Resampling.nearest,
        )
    np.testing.assert_array_equal(got_rep, expected_rep)
    assert np.all(got_rep == 9)


def test_reproject_band_subdivides_when_one_half_untransformable(tmp_path: Path) -> None:
    """An untransformable half does not abort subdivision of the transformable half."""
    # Destination covers (-170, 80, 170, 100) in EPSG:4326 (128x256): top half (90..100 N) cannot
    # transform into EPSG:3857, while the lower half overlaps the world source.
    dst_gt = from_bounds(-170.0, 80.0, 170.0, 100.0, 128, 256)

    # 1) 65,536^2 world source with default warp_mem_limit: reads stay bounded well below parent.
    big_path = tmp_path / "world_65536.tif"
    _write_sparse_alias_tiff(big_path, 65536)
    with trio.open(big_path) as src:
        orig_read = src.read
        windows: list[tuple[int, int]] = []

        def spy_read(*args, **kwargs):
            w = kwargs.get("window")
            if w is not None:
                windows.append((int(w.width), int(w.height)))
            return orig_read(*args, **kwargs)

        src.read = spy_read  # type: ignore[method-assign]
        out_big = np.full((256, 128), 255, dtype="uint8")
        reproject(
            trio.band(src, 1),
            out_big,
            dst_transform=dst_gt,
            dst_crs="EPSG:4326",
            dst_nodata=255,
            resampling=Resampling.nearest,
            grid_invariant=True,
        )
    assert len(windows) > 1
    assert max(w * h for w, h in windows) <= 64 * 1024 * 1024
    # Upper half (lat > 90) stays dst_nodata; lower half has valid source pixels.
    assert np.all(out_big[:128] == 255)
    assert np.any(out_big[128:] != 255)

    # 2) Pixel parity with the array path on a smaller world raster under tight warp_mem_limit=1.
    small = _pattern(1, 1024, 1024, "uint8")
    small[small == 255] = 254
    small_gt = from_bounds(-HALF, -HALF, HALF, HALF, 1024, 1024)
    small_path = _write_raster(
        tmp_path / "world_1024.tif", small, transform=small_gt, crs="EPSG:3857"
    )
    expected = np.full((256, 128), 255, dtype="uint8")
    reproject(
        small[0],
        expected,
        src_transform=small_gt,
        src_crs="EPSG:3857",
        dst_transform=dst_gt,
        dst_crs="EPSG:4326",
        dst_nodata=255,
        resampling=Resampling.nearest,
        grid_invariant=True,
    )
    with trio.open(small_path) as src:
        got = np.full((256, 128), 255, dtype="uint8")
        reproject(
            trio.band(src, 1),
            got,
            dst_transform=dst_gt,
            dst_crs="EPSG:4326",
            dst_nodata=255,
            resampling=Resampling.nearest,
            grid_invariant=True,
            warp_mem_limit=1,
        )
    np.testing.assert_array_equal(got, expected)


@pytest.mark.skipif(sys.platform != "linux", reason="uses the Linux usable-memory policy")
def test_reproject_band_native_preserves_resource_limit_error(tmp_path: Path) -> None:
    """Native `_warp_from` preserves `ResourceLimitError` instead of `RasterioIOError`."""
    path = tmp_path / "world_16384.tif"
    _write_sparse_alias_tiff(path, 16384)
    script = textwrap.dedent(
        """
        import resource
        import sys
        import numpy as np
        import terrio
        import terrio.rio as trio
        from terrio.rio.enums import Resampling
        from terrio.rio.transform import from_bounds
        from terrio.rio.warp import reproject

        HALF = 20037508.342789244
        resource.setrlimit(resource.RLIMIT_RSS, (32 << 20, 32 << 20))
        with trio.open(sys.argv[1]) as src:
            dst = np.zeros((1, 1), dtype="uint8")
            try:
                reproject(
                    trio.band(src, 1),
                    dst,
                    dst_transform=from_bounds(-HALF, -HALF, HALF, HALF, 1, 1),
                    dst_crs="EPSG:3857",
                    resampling=Resampling.average,
                )
            except terrio.ResourceLimitError as err:
                print("RESOURCE_LIMIT", err)
            else:
                raise AssertionError("expected ResourceLimitError")
        """
    )
    env = dict(os.environ, OPENBLAS_NUM_THREADS="1", RAYON_NUM_THREADS="2")
    for option in ("TERRIO_MAX_DECLARED_BYTES", "TERRIO_MAX_BANDS"):
        env.pop(option, None)
    result = subprocess.run(
        [sys.executable, "-c", script, str(path)],
        env=env,
        capture_output=True,
        text=True,
        timeout=20,
    )
    assert result.returncode == 0, result.stdout + result.stderr
    assert "RESOURCE_LIMIT" in result.stdout


def test_reproject_band_preserves_masked_array_from_read_override(tmp_path: Path) -> None:
    """Overridden `ds.read` returning a `MaskedArray` preserves its mask and combines with alpha."""
    data = np.full((1, 16, 16), 20, dtype="uint8")
    data[0, :4, :4] = 10
    data[0, 4:8, :4] = 5
    gt = from_origin(0.0, 16.0, 1.0, 1.0)
    path = _write_raster(tmp_path / "masked_src.tif", data, transform=gt, crs="EPSG:3857")

    # 1) MaskedArray override without src_nodata: masked 10s stay dst_nodata (0).
    with trio.open(path) as src:
        orig_read = src.read

        def read_masked(*args, **kwargs):
            arr = orig_read(*args, **kwargs)
            return np.ma.masked_array(arr, mask=(arr == 10))

        src.read = read_masked  # type: ignore[method-assign]
        out = np.full((16, 16), 99, dtype="uint8")
        reproject(
            trio.band(src, 1),
            out,
            dst_transform=gt,
            dst_crs="EPSG:3857",
            dst_nodata=0,
            resampling=Resampling.nearest,
        )
        assert np.all(out[:4, :4] == 0)
        assert np.all(out[4:8, :4] == 5)
        assert np.all(out[8:, :] == 20)

        # 2) MaskedArray override with representable src_nodata=5: both 5 and masked 10 stay 0.
        out_nd = np.full((16, 16), 99, dtype="uint8")
        reproject(
            trio.band(src, 1),
            out_nd,
            src_nodata=5,
            dst_transform=gt,
            dst_crs="EPSG:3857",
            dst_nodata=0,
            resampling=Resampling.nearest,
        )
        assert np.all(out_nd[:4, :4] == 0)
        assert np.all(out_nd[4:8, :4] == 0)
        assert np.all(out_nd[8:, :] == 20)

    # 3) MaskedArray override combined with src_alpha: both masked and alpha=0 pixels stay 0.
    rgba = np.full((4, 16, 16), 20, dtype="uint8")
    rgba[3] = 255
    rgba[0, :4, :4] = 10  # will be masked via MaskedArray (alpha remains 255)
    rgba[3, 4:8, :4] = 0  # transparent via alpha (unmasked in MaskedArray)
    rgba_path = _write_raster(tmp_path / "masked_rgba.tif", rgba, transform=gt, crs="EPSG:3857")
    with trio.open(rgba_path) as src:
        orig_rgba_read = src.read

        def read_masked_rgba(*args, **kwargs):
            arr = orig_rgba_read(*args, **kwargs)
            m = np.zeros_like(arr, dtype=bool)
            m[0] = arr[0] == 10
            return np.ma.masked_array(arr, mask=m)

        src.read = read_masked_rgba  # type: ignore[method-assign]
        out_rgba = np.full((4, 16, 16), 99, dtype="uint8")
        reproject(
            trio.band(src, [1, 2, 3, 4]),
            out_rgba,
            dst_transform=gt,
            dst_crs="EPSG:3857",
            dst_nodata=0,
            src_alpha=4,
            dst_alpha=4,
            resampling=Resampling.nearest,
        )
        assert np.all(out_rgba[:, :4, :4] == 0)
        assert np.all(out_rgba[:, 4:8, :4] == 0)
        assert np.all(out_rgba[:3, 8:, :] == 20)
        assert np.all(out_rgba[3, 8:, :] == 255)


def test_reproject_band_masked_16bit_read_override_rejection(tmp_path: Path) -> None:
    """Masked 16-bit read overrides reject unmasked destinations and allow mask/alpha."""
    gt = from_origin(0.0, 16.0, 1.0, 1.0)
    for dtype in ("uint16", "int16"):
        data = np.full((1, 16, 16), 300, dtype=dtype)
        data[0, :4, :4] = 100
        path = _write_raster(tmp_path / f"masked_{dtype}.tif", data, transform=gt, crs="EPSG:3857")

        with trio.open(path) as src:
            orig_read = src.read

            def read_masked(*args, own=orig_read, **kwargs):
                arr = own(*args, **kwargs)
                return np.ma.masked_array(arr, mask=(arr == 100))

            src.read = read_masked  # type: ignore[method-assign]

            # Ordinary ndarray destination without dst_alpha is rejected and left unchanged.
            out = np.full((16, 16), 77, dtype=dtype)
            with pytest.raises(ValueError, match="masked 16-bit"):
                reproject(
                    trio.band(src, 1),
                    out,
                    dst_transform=gt,
                    dst_crs="EPSG:3857",
                    dst_nodata=0,
                    resampling=Resampling.nearest,
                )
            assert np.all(out == 77)

            # Implicit unmasked destination (destination=None, masked=False) is also rejected.
            with pytest.raises(ValueError, match="masked 16-bit"):
                reproject(
                    trio.band(src, 1),
                    dst_crs="EPSG:3857",
                    dst_nodata=0,
                    resampling=Resampling.nearest,
                )

            # Masked destination (destination=None, masked=True) is allowed.
            got_m, _ = reproject(
                trio.band(src, 1),
                dst_crs="EPSG:3857",
                dst_nodata=0,
                masked=True,
                resampling=Resampling.nearest,
            )
            assert isinstance(got_m, np.ma.MaskedArray)
            assert np.all(np.ma.getmaskarray(got_m)[0, :4, :4])
            assert not np.any(np.ma.getmaskarray(got_m)[0, 4:, :])
            assert np.all(np.ma.getdata(got_m)[0, 4:, :] == 300)

            # Caller-supplied MaskedArray destination is allowed.
            dst_m = np.ma.masked_array(np.zeros((16, 16), dtype=dtype))
            got_dst_m, _ = reproject(
                trio.band(src, 1),
                dst_m,
                dst_transform=gt,
                dst_crs="EPSG:3857",
                dst_nodata=0,
                resampling=Resampling.nearest,
            )
            assert isinstance(got_dst_m, np.ma.MaskedArray)
            assert np.all(np.ma.getmaskarray(got_dst_m)[:4, :4])
            assert np.all(np.ma.getdata(got_dst_m)[4:, :] == 300)

            # Destination with dst_alpha is allowed.
            alpha_max = 65535 if dtype == "uint16" else 32767
            out_a = np.zeros((2, 16, 16), dtype=dtype)
            reproject(
                trio.band(src, 1),
                out_a,
                dst_transform=gt,
                dst_crs="EPSG:3857",
                dst_nodata=0,
                dst_alpha=2,
                resampling=Resampling.nearest,
            )
            assert np.all(out_a[1, :4, :4] == 0)
            assert np.all(out_a[1, 4:, :] == alpha_max)
            assert np.all(out_a[0, 4:, :] == 300)


@pytest.mark.parametrize("dst_nodata", [None, 0, 99])
def test_reproject_band_destination_none_init_dest_nodata_false(
    tmp_path: Path, dst_nodata: int | None
) -> None:
    """`destination=None, init_dest_nodata=False` initializes unwritten pixels deterministically."""
    data = _pattern(1, 64, 64, "uint8")
    # A rotated source grid leaves large unwritten corner triangles in the default destination grid.
    gt = Affine.translation(0.0, 64000.0) * Affine.rotation(30.0) * Affine.scale(1000.0, -1000.0)
    path = _write_raster(tmp_path / "rot.tif", data, transform=gt, crs="EPSG:3857")
    expected_fill = 0 if dst_nodata is None else dst_nodata

    with trio.open(path) as src:
        ref, ref_t = reproject(
            trio.band(src, 1),
            dst_crs="EPSG:3857",
            dst_nodata=dst_nodata,
            init_dest_nodata=True,
            resampling=Resampling.nearest,
        )
        # Verify the rotated output actually contains unwritten corner pixels.
        ref_masked, _ = reproject(
            trio.band(src, 1),
            dst_crs="EPSG:3857",
            dst_nodata=dst_nodata,
            masked=True,
            resampling=Resampling.nearest,
        )
        unwritten = np.ma.getmaskarray(ref_masked)
        assert bool(unwritten.any())

        # Allocate and free a non-zero buffer of the same shape to catch uninitialized `np.empty`.
        poison = np.full(ref.shape, 237, dtype=ref.dtype)
        del poison

        got, got_t = reproject(
            trio.band(src, 1),
            dst_crs="EPSG:3857",
            dst_nodata=dst_nodata,
            init_dest_nodata=False,
            resampling=Resampling.nearest,
        )
    assert got_t == ref_t
    assert np.all(got[unwritten] == expected_fill)
    np.testing.assert_array_equal(got, ref)
