# SPDX-FileCopyrightText: Copyright (c) 1998, Frank Warmerdam
# SPDX-FileCopyrightText: Copyright (c) 2007-2014, Even Rouault <even dot rouault at spatialys.com>
# SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
# SPDX-License-Identifier: MIT
#
# Derived from (translated to Python and modified):
#   GDAL v3.12.2:
#     gcore/rasterio.cpp

"""Reading pixels as GDAL's `RasterIO` does.

Windows may be fractional, buffers of another size (decimation through overviews, then
resampling), and pixels are converted to the requested data type as GDAL converts them.
"""

from __future__ import annotations

import math
from collections.abc import Callable, Sequence
from typing import Any

import numpy as np

from terrio import _terrio
from terrio._cancel import _check_cancelled

# Resampling method names terrio's operations take, by `Resampling` value.
RESAMPLING_NAMES = {
    0: "nearest",
    1: "bilinear",
    2: "cubic",
    3: "cubicspline",
    4: "lanczos",
    5: "average",
    6: "mode",
    7: "gauss",
    8: "max",
    9: "min",
    10: "med",
    11: "q1",
    12: "q3",
    13: "sum",
    14: "rms",
}

# A function reading `bands` (1-based) of a window `(x, y, w, h)` of a level (None for full
# resolution, else an overview index): an array `(bands, h, w)`.
LevelReader = Callable[[Sequence[int], tuple[int, int, int, int], "int | None"], np.ndarray]

# A function reading the GDAL mask bands of `bands` over a window of a level, as a `LevelReader`
# reads pixels: uint8 `(bands, h, w)` (0 for invalid pixels, or alpha values), or None when the
# bands' masks are their nodata masks (or all valid).
MaskReader = Callable[[Sequence[int], tuple[int, int, int, int], "int | None"], "np.ndarray | None"]

# A function reading `bands` at columns `cols` of rows `rows` of a level from the blocks holding
# them alone, as GDAL's nearest-neighbour decimation reads them: `(bands, len(rows), len(cols))`,
# or None when the format reads the window spanning them instead.
SampleReader = Callable[[Sequence[int], np.ndarray, np.ndarray, "int | None"], "np.ndarray | None"]

# The methods resampled as GDAL's `RasterIOResampled` does (`terrio.ops.rasterio`).
GDAL_KERNELS = {"bilinear", "cubic", "cubicspline", "lanczos", "average", "rms", "mode", "gauss"}
# The methods `GDALDataset::IRasterIO` resamples all bands at once.
DATASET_KERNELS = {"bilinear", "cubic", "cubicspline", "lanczos"}


def gdal_cast(arr: np.ndarray, dtype: Any) -> np.ndarray:
    """Converts pixel values as GDAL does.

    Floats become integers rounded half away from zero and saturated (NaN becomes 0); integers
    are saturated.

    Args:
        arr: The values.
        dtype: The target data type.

    Returns:
        numpy.ndarray: The converted values.
    """
    dt = np.dtype(dtype)
    if arr.dtype == dt:
        return arr
    if dt.kind in "fc" or dt == np.bool_:
        return arr.astype(dt)
    info = np.iinfo(dt)
    if arr.dtype.kind == "f":
        x = arr
        half = x.dtype.type(0.5)
        with np.errstate(invalid="ignore"):
            y = np.where(x >= 0, x + half, x - half)
            y = np.clip(y, info.min, info.max)
            y = np.where(np.isnan(y), 0, y)
        out: np.ndarray = np.trunc(y).astype(dt)
        return out
    if arr.dtype.kind in "iu":
        src = np.iinfo(arr.dtype)
        if src.min < info.min or src.max > info.max:
            clipped: np.ndarray = np.clip(
                arr, max(info.min, src.min), min(info.max, src.max)
            ).astype(dt)
            return clipped
        return arr.astype(dt)
    return arr.astype(dt)


def is_nodata(values: np.ndarray, nodata: float) -> np.ndarray:
    """Which values a band's nodata mask band masks, as GDAL's `GDALNoDataMaskBand` decides.

    Floating-point values are compared as GDAL 3.12's `ARE_REAL_EQUAL` compares them
    (`gcore/gdal_cpp_functions.h`): equal, or `|v - nodata| < FLT_EPSILON * |v + nodata| * 2`,
    in single precision for Float32 (and Float16) bands, the nodata value cast to float, and in
    double precision for Float64 bands, still with FLT_EPSILON. A value a warp moved just off
    the nodata value (9999.000000000002 for 9999) is therefore masked. A NaN nodata value masks
    NaNs. Integers are compared with the nodata value cast to their type. A nodata value outside
    the type's range masks nothing (`GDALNoDataMaskBand::IsNoDataInRange`).

    Args:
        values: The band's values.
        nodata: The nodata value.

    Returns:
        numpy.ndarray: True where the mask band is 0.
    """
    if values.dtype.kind == "c":
        # A complex band's mask compares its real parts, which GDAL reads it as.
        return is_nodata(values.real, nodata)
    if values.dtype.kind == "f":
        if np.isnan(nodata):
            return np.isnan(values)
        t = np.float32 if values.dtype.itemsize <= 4 else np.float64
        if np.isfinite(nodata) and abs(nodata) > np.finfo(t).max:
            return np.zeros(values.shape, bool)
        # numpy's stubs cannot type arithmetic on `astype` to one of two types (a generic dtype).
        v: Any = values.astype(t, copy=False)
        nd = t(nodata)
        tolerance = t(np.finfo(np.float32).eps)
        with np.errstate(over="ignore", invalid="ignore"):
            near: np.ndarray = (v == nd) | (np.abs(v - nd) < tolerance * np.abs(v + nd) * t(2))
        return near
    if values.dtype.kind in "iu":
        info = np.iinfo(values.dtype)
        if np.isnan(nodata) or not info.min <= nodata <= info.max:
            return np.zeros(values.shape, bool)
        same: np.ndarray = values == values.dtype.type(int(nodata))
        return same
    return np.asarray(values == nodata)


def best_overview(
    overviews: Sequence[tuple[int, int]],
    width: int,
    height: int,
    x_size: int,
    y_size: int,
    buf_w: int,
    buf_h: int,
    nearest: bool,
) -> int | None:
    """The overview GDAL reads a decimated request from (`GDALBandGetBestOverviewLevel2`).

    Args:
        overviews: Overview sizes `(width, height)`, largest first.
        width: The full-resolution width.
        height: The full-resolution height.
        x_size: The request's width in full-resolution pixels.
        y_size: The request's height.
        buf_w: The output width.
        buf_h: The output height.
        nearest: Whether the resampling is nearest neighbour.

    Returns:
        int | None: The overview index, or None for the full resolution.
    """
    xr, yr = x_size / buf_w, y_size / buf_h
    desired = xr if (xr < yr or buf_h == 1) else yr
    threshold = 1.2 if nearest else 1.0
    eps = 0.1
    best, best_ratio = None, 0.0
    for i, (ow, oh) in enumerate(overviews):
        if ow > width or oh > height:
            continue
        ratio = min(width / ow, height / oh)
        if ratio >= desired * threshold + eps or ratio <= best_ratio:
            continue
        best, best_ratio = i, ratio
        if abs(desired - ratio) < eps:
            break
    return best


def raster_io(
    read: LevelReader,
    bands: Sequence[int],
    size: tuple[int, int],
    overviews: Sequence[tuple[int, int]],
    window: tuple[float, float, float, float],
    buf: tuple[int, int],
    resampling: int,
    nodata: float | None,
    iwin: tuple[int, int, int, int] | None = None,
    masks: MaskReader | None = None,
    block_width: int | None = None,
    dataset: bool = False,
    sample: SampleReader | None = None,
) -> np.ndarray:
    """Reads a window of bands into a buffer, as GDAL's `RasterIO` with a floating-point window.

    Args:
        read: Reads integer windows of a level.
        bands: The bands, numbered from 1.
        size: The full-resolution `(width, height)`.
        overviews: The overview sizes, largest first.
        window: `(x_off, y_off, x_size, y_size)` in full-resolution pixels, inside the raster.
        buf: The output `(height, width)`.
        resampling: The `Resampling` value.
        nodata: The nodata value, which resampling other than nearest ignores.
        iwin: The integer window GDAL is given with the floating-point one, when it is not the
            floating-point one truncated (a VRT source rounds its size).
        masks: Reads the bands' mask bands, for methods other than nearest neighbour.
        block_width: The bands' block width (by default, the level's width).
        dataset: Whether GDAL reads the bands through its dataset (several bands with a shared
            mask, or none, and no nodata value), which resamples them all at once.
        sample: Reads the pixels nearest-neighbour resampling picks from the blocks holding them,
            where the format can, rather than the window spanning them.

    Returns:
        numpy.ndarray: The pixels, `(bands, buf_h, buf_w)`, in the raster's data type.
    """
    width, height = size
    _check_cancelled()
    fx, fy, fxs, fys = window
    bh, bw = buf
    if iwin is None:
        nx, ny = int(fx), int(fy)
        nxs, nys = int(max(1, fxs)), int(max(1, fys))
    else:
        nx, ny, nxs, nys = iwin
    integer = nx == fx and ny == fy and nxs == fxs and nys == fys
    if (bw, bh) == (nxs, nys) and integer:
        return read(bands, (nx, ny, nxs, nys), None)

    level: int | None = None
    lw, lh = width, height
    if (bw < nxs or bh < nys) and overviews:
        level = best_overview(overviews, width, height, nxs, nys, bw, bh, resampling == 0)
        if level is not None:
            lw, lh = overviews[level]
            xf, yf = width / lw, height / lh
            ox = min(lw - 1, int(nx / xf + 0.5))
            oy = min(lh - 1, int(ny / yf + 0.5))
            oxs = max(1, int(nxs / xf + 0.5))
            oys = max(1, int(nys / yf + 0.5))
            oxs = min(oxs, lw - ox)
            oys = min(oys, lh - oy)
            fx, fy, fxs, fys = fx / xf, fy / yf, fxs / xf, fys / yf
            nx, ny, nxs, nys = ox, oy, oxs, oys
            integer = nx == fx and ny == fy and nxs == fxs and nys == fys
            if (bw, bh) == (nxs, nys) and integer:
                return read(bands, (nx, ny, nxs, nys), level)

    if resampling == 0:
        return _nearest(read, bands, (lw, lh), level, (fx, fy, fxs, fys), (bh, bw), sample)
    name = RESAMPLING_NAMES.get(resampling, "nearest")
    if name in GDAL_KERNELS:
        # `GDALDataset::IRasterIO` resamples the bands at once only for kernels, a buffer of
        # another size, and bands without overviews left to decimate through.
        decimating_full = (bw < nxs or bh < nys) and bool(overviews) and level is None
        whole = (
            dataset
            and len(bands) > 1
            and name in DATASET_KERNELS
            and (bw, bh) != (nxs, nys)
            and not decimating_full
        )
        geometry = (
            name,
            (lw, lh),
            (nx, ny, nxs, nys),
            (fx, fy, fxs, fys),
            (bw, bh),
            int(block_width or lw),
        )
        region = _terrio.resampled_region(*geometry, dataset=whole)
        x0, y0, w, h = region
        _check_cancelled()
        block = np.ascontiguousarray(read(bands, (x0, y0, w, h), level))
        _check_cancelled()
        mask = masks(bands, (x0, y0, w, h), level) if masks is not None else None
        if mask is not None:
            mask = np.ascontiguousarray(mask, dtype=np.uint8)
        out: np.ndarray = _terrio.resampled_read(
            block,
            region,
            *geometry,
            nodata=nodata,
            masks=mask,
            dataset=whole,
        )
        return out
    return _resampled(
        read, bands, (lw, lh), level, (fx, fy, fxs, fys), (bh, bw), resampling, nodata
    )


def _nearest(
    read: LevelReader,
    bands: Sequence[int],
    size: tuple[int, int],
    level: int | None,
    window: tuple[float, float, float, float],
    buf: tuple[int, int],
    sample: SampleReader | None = None,
) -> np.ndarray:
    """Nearest-neighbour decimation or replication, with GDAL's pixel centre formula.

    Args:
        read: Reads integer windows of a level.
        bands: The bands.
        size: The level's `(width, height)`.
        level: The level.
        window: The floating-point window in the level's pixels.
        buf: The output `(height, width)`.
        sample: Reads the picked pixels from the blocks holding them, where the format can.

    Returns:
        numpy.ndarray: The pixels.
    """
    lw, lh = size
    fx, fy, fxs, fys = window
    bh, bw = buf
    eps = 1e-10
    xs = ((np.arange(bw) + 0.5) * (fxs / bw) + fx + eps).clip(0, lw - 1).astype(np.int64)
    ys = ((np.arange(bh) + 0.5) * (fys / bh) + fy + eps).clip(0, lh - 1).astype(np.int64)
    if sample is not None:
        # As GDAL reads them: the blocks holding the pixels, not the window spanning them.
        picked = sample(bands, xs, ys, level)
        if picked is not None:
            return picked
    x0, x1 = int(xs.min()), int(xs.max()) + 1
    y0, y1 = int(ys.min()), int(ys.max()) + 1
    block = read(bands, (x0, y0, x1 - x0, y1 - y0), level)
    return np.ascontiguousarray(block[:, (ys - y0)[:, None], (xs - x0)[None, :]])


def _resampled(
    read: LevelReader,
    bands: Sequence[int],
    size: tuple[int, int],
    level: int | None,
    window: tuple[float, float, float, float],
    buf: tuple[int, int],
    resampling: int,
    nodata: float | None,
) -> np.ndarray:
    """Resamples with another method than nearest neighbour.

    The kernels are terrio's implementation of GDAL's (the arithmetic of
    `gdal_translate -outsize -r`).

    Args:
        read: Reads integer windows of a level.
        bands: The bands.
        size: The level's `(width, height)`.
        level: The level.
        window: The floating-point window in the level's pixels.
        buf: The output `(height, width)`.
        resampling: The `Resampling` value.
        nodata: The nodata value.

    Returns:
        numpy.ndarray: The pixels.
    """
    lw, lh = size
    fx, fy, fxs, fys = window
    bh, bw = buf
    # Source pixels around the window that the kernels reach.
    margin_x = int(math.ceil(4 * max(1.0, fxs / bw))) + 2
    margin_y = int(math.ceil(4 * max(1.0, fys / bh))) + 2
    x0 = max(0, int(math.floor(fx)) - margin_x)
    y0 = max(0, int(math.floor(fy)) - margin_y)
    x1 = min(lw, int(math.ceil(fx + fxs)) + margin_x)
    y1 = min(lh, int(math.ceil(fy + fys)) + margin_y)
    _check_cancelled()
    block = read(bands, (x0, y0, x1 - x0, y1 - y0), level)
    _check_cancelled()
    name = RESAMPLING_NAMES.get(resampling, "nearest")
    srcwin = (fx - x0, fy - y0, fxs, fys)
    src = _terrio.Raster.from_array(
        block, (0.0, 1.0, 0.0, 0.0, 0.0, -1.0), None, nodata, _keep_nodata=True
    )
    out = _terrio.translate(src, srcwin=srcwin, outsize=(bw, bh), resampling=name)
    _check_cancelled()
    res: np.ndarray = np.asarray(out.read()).astype(block.dtype, copy=False)
    return res
