"""Reprojection of dask arrays, one destination chunk at a time."""

from __future__ import annotations

import contextvars
import os
import sys
from collections.abc import Mapping
from concurrent.futures import ThreadPoolExecutor
from itertools import accumulate
from typing import Any

import numpy as np
from affine import Affine

from terrio import _terrio
from terrio.rio.enums import Resampling
from terrio.rio.warp import (
    _WARP_NAMES,
    _WINDOW_TYPES,
    _crs_text,
    _gdal_typename,
    _warp_fill_scalar,
)
from terrio.xarray._writer import is_dask_collection

# The options of `terrio.rio.warp.reproject` a chunk is warped with (the last two have no effect
# on arrays). Any other option needs the whole array.
_CHUNK_OPTIONS = {
    "tolerance",
    "grid_invariant",
    "periodic_longitude",
    "num_threads",
    "warp_mem_limit",
}


def can_stay_lazy(data: Any, resampling: Any, options: dict[str, Any]) -> bool:
    """Whether `reproject_dask` gives the pixels `terrio.rio.warp.reproject` gives.

    Args:
        data: The source pixels.
        resampling: The resampling method.
        options: The options of `terrio.rio.warp.reproject`.

    Returns:
        bool: False for an array that is not a dask array, and for what only the whole array
        can be warped with: GCPs, RPCs, alpha bands, GDAL's chunk-dependent sampling...
    """
    grid_invariant = options.get("grid_invariant")
    if grid_invariant is None:
        grid = _terrio.config_get("TERRIO_WARP_GRID") or ""
        grid_invariant = grid.strip().upper() != "GDAL"
    return (
        is_dask_collection(data)
        and data.dtype.name in _WINDOW_TYPES
        and resampling in _WARP_NAMES
        and bool(grid_invariant)
        and set(options) <= _CHUNK_OPTIONS
    )


def _warp_chunk(
    block: np.ndarray,
    grid: dict[str, Any],
    nodata: float | None,
    region: tuple[int, int, int, int],
    window: tuple[int, int, int, int],
    init: float,
) -> np.ndarray:
    """Warps one destination chunk from its source window.

    Args:
        block: The window's pixels, `(y, x)` or `(band, y, x)`.
        grid: The arguments of `RegionWarp`, without the source nodata values.
        nodata: The source nodata value.
        region: The chunk, `(x, y, width, height)` in destination pixels.
        window: Its source window, in source pixels.
        init: The value of the pixels that no source pixel reaches.

    Returns:
        np.ndarray: The chunk's pixels.
    """
    # `warp` holds the GIL while it warps a read-only array, which it does not copy.
    bands = np.require(block, requirements=["E", "W"]).reshape(-1, *block.shape[-2:])
    warper = _terrio.RegionWarp(src_nodata=[nodata] * len(bands), **grid)
    warped, _ = warper.warp(region, window, bands, None, init)
    return np.asarray(warped).reshape(*block.shape[:-2], region[3], region[2])


def _source_windows(warper, regions):
    """Each region's source window, found in parallel: `source_window` transforms without the GIL.

    As many threads as terrio may use: one, or Pyodide, which cannot start any, takes none.
    """
    limits = (_terrio._scoped_thread_limit(), _terrio.max_threads(), os.cpu_count() or 1)
    workers = min(n for n in limits if n is not None)
    if workers == 1 or sys.platform == "emscripten":
        return {region: warper.source_window(region) for region in regions}
    pool = ThreadPoolExecutor(workers)
    try:
        # Each call runs in a copy of this context: a `terrio.cancel_scope` in effect applies.
        found = {
            region: pool.submit(contextvars.copy_context().run, warper.source_window, region)
            for region in regions
        }
        return {region: window.result() for region, window in found.items()}
    finally:
        # After an error or an interrupt, the calls not started yet are dropped.
        pool.shutdown(cancel_futures=True)


def reproject_dask(
    data: Any,
    *,
    src_transform: Affine,
    src_crs: Any,
    src_nodata: Any,
    dst_transform: Affine,
    dst_crs: Any,
    dst_nodata: Any,
    dst_shape: tuple[int, int],
    resampling: Resampling,
    chunks: Any = None,
    tolerance: float = 0.125,
    periodic_longitude: bool | None = None,
    **_: Any,
) -> Any:
    """Reprojects a dask array lazily: each destination chunk reads its own source window.

    The pixels are those of the whole array reprojected at once, whatever the chunks.

    Args:
        data: The dask array, `(y, x)` or `(band, y, x)`.
        src_transform: Its transform.
        src_crs: Its CRS.
        src_nodata: Its nodata value, or None.
        dst_transform: The destination's transform.
        dst_crs: The destination CRS.
        dst_nodata: The destination nodata value, or None.
        dst_shape: The destination's `(height, width)`.
        resampling: The resampling method.
        chunks: The destination's chunks along y and x, or a dict of them (default: the size of
            the source's).
        tolerance: The approximate transformer's maximum error, in pixels.
        periodic_longitude: See `terrio.rio.warp.reproject`.

    Returns:
        dask.array.Array: The reprojected array.
    """
    import dask.array as da

    if chunks is None or isinstance(chunks, Mapping):
        named = dict(chunks or {})
        if set(named) - {"y", "x"}:
            raise ValueError(f"chunks are along the target's y and x, not {tuple(named)}")
        chunks = (named.get("y", data.chunksize[-2]), named.get("x", data.chunksize[-1]))
    rows, cols = da.core.normalize_chunks(chunks, dst_shape, dtype=data.dtype)
    nodata = None if src_nodata is None else float(src_nodata)
    init = 0.0 if dst_nodata is None else float(dst_nodata)
    grid: dict[str, Any] = dict(
        src_size=(data.shape[-1], data.shape[-2]),
        src_transform=src_transform.to_gdal(),
        src_crs=_crs_text(src_crs),
        dst_crs=_crs_text(dst_crs),
        dst_transform=dst_transform.to_gdal(),
        resampling=_WARP_NAMES[resampling],
        error_threshold=float(tolerance),
        dtype=_gdal_typename(data.dtype.name),
        dst_nodata=None if dst_nodata is None else init,
        # Set here, not where the chunks are computed: an option in effect now holds for them.
        kernel_version=_terrio.gdal_compat(),
        grid_invariant=True,
        periodic_longitude=periodic_longitude,
        resolve_working_type=True,
    )
    if data.ndim == 3 and not (nodata is None and np.isnan(init)):
        # A source pixel is nodata when all its bands are, and a result is moved off the target's
        # nodata value when all its bands are at it: the bands are warped together.
        data = data.rechunk({0: -1})
    warper = _terrio.RegionWarp(src_nodata=[nodata], **grid)
    fill = _warp_fill_scalar(init, data.dtype)
    lead = data.chunks[:-2]
    regions = [
        (x, y, width, height)
        for y, height in zip(accumulate(rows, initial=0), rows, strict=False)
        for x, width in zip(accumulate(cols, initial=0), cols, strict=False)
    ]
    windows = _source_windows(warper, regions)
    blocks: list[list[Any]] = []
    for y, height in zip(accumulate(rows, initial=0), rows, strict=False):
        blocks.append([])
        for x, width in zip(accumulate(cols, initial=0), cols, strict=False):
            region = (x, y, width, height)
            window = windows[region]
            out_chunks = (*lead, (height,), (width,))
            if window is None or not (window[2] and window[3]):
                shape = (*data.shape[:-2], height, width)
                blocks[-1].append(da.full(shape, fill, dtype=data.dtype, chunks=out_chunks))
                continue
            left, top, w, h = window
            source = data[..., top : top + h, left : left + w]
            blocks[-1].append(
                source.rechunk({data.ndim - 2: -1, data.ndim - 1: -1}).map_blocks(
                    _warp_chunk,
                    grid,
                    nodata,
                    region,
                    window,
                    init,
                    chunks=out_chunks,
                    dtype=data.dtype,
                    meta=np.empty((0,) * data.ndim, data.dtype),
                )
            )
    return da.block(blocks)
