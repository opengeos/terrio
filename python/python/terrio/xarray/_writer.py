# SPDX-FileCopyrightText: Copyright (c) 2019-2025, Corteva Agriscience™
# SPDX-FileCopyrightText: Copyright (c) 2018, Dymaxion Labs
# SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
# SPDX-License-Identifier: MIT AND Apache-2.0 AND BSD-2-Clause
#
# Derived from (adapted and modified):
#   rioxarray 0.23.0:
#     rioxarray/raster_writer.py
#   dask-rasterio 8dd7fdece7ad094a41908c0ae6b4fe6ca49cf5e1:
#     dask_rasterio/write.py

"""Writing DataArrays to raster files with terrio, as rioxarray's `to_raster` writes them.

Metadata handling follows rioxarray's `raster_writer` (Apache-2.0, Copyright (c) 2019-2023
rioxarray Contributors). terrio's writers hold the pixels in memory and write the file when it is
closed: dask arrays are computed chunk by chunk into that buffer. A new Zarr store is the
exception: each dask block, or each strip of rows of another array, is written to its chunks as it
is computed.
"""

from __future__ import annotations

import base64
import contextlib
import itertools
import json
import math
import os
import threading
import unicodedata
import warnings
from collections.abc import Callable, Hashable, Mapping
from concurrent.futures import FIRST_COMPLETED, Future, ThreadPoolExecutor, wait
from typing import Any

import numpy as np
import xarray
from affine import Affine
from xarray.conventions import encode_cf_variable

from terrio import _terrio
from terrio.rio import open as rio_open
from terrio.rio.io import _is_remote, driver_from_extension
from terrio.rio.transform import compose
from terrio.rio.windows import Window
from terrio.xarray._io import _get_unsigned_dtype
from terrio.xarray._spatial import FILL_VALUE_NAMES, UNWANTED_RIO_ATTRS
from terrio.xarray.exceptions import RioXarrayError

# About how many bytes of an array that is not a dask one are written to a Zarr store at a time.
_STRIP_BYTES = 64 << 20

# To an object store, each strip is sent in pieces of at most this many bytes and objects, a few at
# a time: the next ones are compressed while the server answers for the last ones.
_PIECE_BYTES = 16 << 20
_PIECE_OBJECTS = 16
_PIECES_AT_ONCE = 3


def is_dask_collection(x: Any) -> bool:
    """Whether an object is a dask collection.

    Args:
        x: The object.

    Returns:
        bool: True for dask arrays (False when dask is not installed).
    """
    try:
        from dask.base import is_dask_collection as is_collection
    except ImportError:  # pragma: no cover
        return False
    return bool(is_collection(x))


def _write_tags(*, raster_handle: Any, tags: dict[Hashable, Any]) -> None:
    """Writes attributes as metadata items, skipping the ones rioxarray skips.

    Args:
        raster_handle: The open writer.
        tags: The attributes (and tags).
    """
    skip_tags: tuple[str, ...] = (
        UNWANTED_RIO_ATTRS
        + FILL_VALUE_NAMES
        + ("crs", "transform", "scales", "scale_factor", "add_offset", "offsets", "grid_mapping")
    )
    if not isinstance(tags.get("long_name"), str):
        skip_tags += ("long_name",)
    band_tags = tags.pop("band_tags", [])
    items = {str(k): v for k, v in tags.items() if k not in skip_tags}
    raster_handle.update_tags(**items)
    if isinstance(band_tags, list):
        for i, band_tag in enumerate(band_tags):
            raster_handle.update_tags(i + 1, **{str(k): v for k, v in band_tag.items()})


def _write_band_description(*, raster_handle: Any, xarray_dataset: xarray.DataArray) -> None:
    """Writes `long_name` (or the array's name) as the band descriptions.

    Args:
        raster_handle: The open writer.
        xarray_dataset: The array.

    Raises:
        RioXarrayError: If `long_name` lists a different number of names than bands.
    """
    long_name = xarray_dataset.attrs.get("long_name")
    if isinstance(long_name, (tuple, list)):
        if len(long_name) != raster_handle.count:
            raise RioXarrayError(
                "Number of names in the 'long_name' attribute does not equal the number of bands."
            )
        for i, description in enumerate(long_name):
            raster_handle.set_band_description(i + 1, description)
    else:
        description = long_name or xarray_dataset.name
        if description:
            for i in range(raster_handle.count):
                raster_handle.set_band_description(i + 1, str(description))


def _write_metadata(
    *, raster_handle: Any, xarray_dataset: xarray.DataArray, tags: dict[str, Any] | None
) -> None:
    """Writes scales, offsets, metadata items and band descriptions.

    Args:
        raster_handle: The open writer.
        xarray_dataset: The array.
        tags: Extra metadata items.
    """
    all_tags: dict[Hashable, Any] = dict(xarray_dataset.attrs)
    if tags is not None:
        all_tags.update(tags)
    scales = all_tags.get("scales", xarray_dataset.encoding.get("scales"))
    if scales is None:
        scale_factor = all_tags.get("scale_factor", xarray_dataset.encoding.get("scale_factor"))
        if scale_factor is not None:
            scales = (scale_factor,) * raster_handle.count
    if scales is not None:
        raster_handle.scales = [float(s) for s in scales]
    offsets = all_tags.get("offsets", xarray_dataset.encoding.get("offsets"))
    if offsets is None:
        add_offset = all_tags.get("add_offset", xarray_dataset.encoding.get("add_offset"))
        if add_offset is not None:
            offsets = (add_offset,) * raster_handle.count
    if offsets is not None:
        raster_handle.offsets = [float(o) for o in offsets]
    lossy = any(float(v) != 1.0 for v in scales or ()) or any(float(v) for v in offsets or ())
    if lossy and str(raster_handle.driver).upper() not in ("GTIFF", "COG"):
        warnings.warn(
            f"terrio's {raster_handle.driver} writer does not store band scales and offsets: "
            "the file holds the encoded values without them. Write a GeoTIFF "
            "or use xarray's to_zarr / to_netcdf.",
            UserWarning,
            stacklevel=4,
        )
    _write_tags(raster_handle=raster_handle, tags=all_tags)
    _write_band_description(raster_handle=raster_handle, xarray_dataset=xarray_dataset)


def _ensure_nodata_dtype(original_nodata: Any, new_dtype: Any) -> Any:
    """A nodata value in a data type.

    Args:
        original_nodata: The value.
        new_dtype: The data type.

    Returns:
        Any: The value.
    """
    from terrio.xarray._accessor import _ensure_nodata_dtype as ensure

    return ensure(original_nodata, new_dtype)


def _to_raster_dtypes(
    xarray_dataarray: xarray.DataArray, dtype: Any
) -> tuple[xarray.DataArray, np.dtype[Any], Any]:
    """The data type to write, from the argument, the encoding or the array.

    Args:
        xarray_dataarray: The array (its encoding may be updated).
        dtype: The requested data type, or None.

    Returns:
        tuple: The array, the NumPy data type and the raster data type.
    """
    if dtype is None:
        dtype = xarray_dataarray.encoding.get("dtype", str(xarray_dataarray.dtype))
        # A masked integer source may have no on-disk nodata. Warping introduces NaN
        # borders, which its old integer encoding cannot represent. Keep those pixels
        # and the floating values instead of inventing an integer sentinel.
        nodata = xarray_dataarray.terrio.nodata
        if (
            np.issubdtype(np.dtype(dtype), np.integer)
            and np.issubdtype(xarray_dataarray.dtype, np.floating)
            and xarray_dataarray.encoding.get("_FillValue") is None
            and nodata is not None
            and np.isnan(nodata)
        ):
            dtype = xarray_dataarray.dtype
    numpy_dtype = np.dtype(dtype)
    if "_Unsigned" in xarray_dataarray.encoding:
        unsigned = _get_unsigned_dtype(xarray_dataarray.encoding["_Unsigned"] == "true", dtype)
        if unsigned is not None:
            numpy_dtype = unsigned
            dtype = unsigned
            xarray_dataarray.encoding["rasterio_dtype"] = str(unsigned)
    # CF encoding must use the selected output type too, including explicit overrides.
    # Otherwise it can cast floating values through the stale source integer type.
    xarray_dataarray.encoding["dtype"] = str(numpy_dtype)
    return xarray_dataarray, numpy_dtype, str(np.dtype(dtype))


class _StoreTarget:
    """A `dask.array.store` target writing chunks into an open terrio writer."""

    def __init__(self, raster_handle: Any, ndim: int) -> None:
        """Creates the target.

        Args:
            raster_handle: The open writer.
            ndim: The array's number of dimensions (2 or 3).
        """
        self.rds = raster_handle
        self.ndim = ndim

    def __setitem__(self, key: tuple[slice, ...], item: np.ndarray) -> None:
        """Writes a chunk.

        Args:
            key: The chunk's slices.
            item: Its pixels.
        """
        if self.ndim == 3:
            bands, yy, xx = key
            start = bands.start or 0
            stop = bands.stop if bands.stop is not None else self.rds.count
            indexes: Any = list(range(start + 1, stop + 1, bands.step or 1))
        else:
            indexes = 1
            yy, xx = key
        y0 = yy.start or 0
        x0 = xx.start or 0
        h = item.shape[-2]
        w = item.shape[-1]
        self.rds.write(np.asarray(item), indexes, window=Window(x0, y0, w, h))


class _ZarrBlocksTarget:
    """A `dask.array.store` target writing blocks of whole chunks into a Zarr store."""

    def __init__(self, writer: Any, ndim: int, offset: tuple[int, int, int] = (0, 0, 0)) -> None:
        """Creates the target.

        Args:
            writer: The `terrio._terrio.ZarrWriter` of the store.
            ndim: The array's number of dimensions (2 or 3).
            offset: Where the array starts in the store, `(band, row, column)`.
        """
        self.writer = writer
        self.ndim = ndim
        self.offset = offset

    def __setitem__(self, key: tuple[slice, ...], item: np.ndarray) -> None:
        """Writes a block (blocks may be written from several threads at once, unserialized).

        Args:
            key: The block's slices.
            item: Its pixels.
        """
        if self.ndim == 3:
            bands, yy, xx = key
            band = bands.start or 0
        else:
            yy, xx = key
            band = 0
            item = item[np.newaxis]
        b0, y0, x0 = self.offset
        self.writer.write_block(
            np.ascontiguousarray(item), b0 + band, y0 + (yy.start or 0), x0 + (xx.start or 0)
        )


def _writes_zarr_blocks(kwargs: dict[str, Any], numpy_dtype: np.dtype[Any]) -> bool:
    """Whether an array is written to its Zarr store block by block.

    Not with GCPs, RPCs, complex samples or a rotated transform: the whole array is then
    written when it is complete, and refused as ever if the store cannot hold it. A sharded
    store (`SHARD_SIZE`) is written a block of whole shards at a time. Overviews are written
    once the blocks are, each from the level above it.

    Args:
        kwargs: The `terrio.rio.open` options.
        numpy_dtype: The data type of the pixels written.

    Returns:
        bool: True for a Zarr store of real samples, new or (with `region`) existing.
    """
    transform = kwargs["transform"]
    return (
        _terrio.canonical_driver_name(kwargs["driver"]) == "ZARR"
        and not kwargs.get("gcps")
        and not kwargs.get("rpcs")
        and numpy_dtype.kind != "c"
        and transform.b == 0
        and transform.d == 0
    )


def _store_dask_blocks(writer: Any, data: Any, offset: tuple[int, int, int] = (0, 0, 0)) -> None:
    """Computes a dask array into a Zarr store, its chunks rounded to whole blocks of the store.

    Args:
        writer: The `terrio._terrio.ZarrWriter` of the store.
        data: The dask array, in the order it is written.
        offset: Where the array starts in the store, `(band, row, column)`, on a block boundary.
    """
    import dask.array

    block_shape = writer.block_shape[-data.ndim :]
    # A flipped array's chunks start with the ragged one: they are cut again from the start.
    data = data.rechunk(
        tuple(
            unit * max(1, round(max(dask_chunks) / unit))
            for unit, dask_chunks in zip(block_shape, data.chunks, strict=True)
        )
    )
    target: Any = _ZarrBlocksTarget(writer, data.ndim, offset)
    try:
        dask.array.store(data, target, lock=False)
    except BaseException:
        # dask raises while its other threads still compute blocks: none is written after this.
        writer.stop()
        raise


def _store_strips(
    writer: Any,
    shape: tuple[int, ...],
    row_bytes: int,
    read: Any,
    remote: bool,
    offset: tuple[int, int, int] = (0, 0, 0),
) -> None:
    """Writes an array that is not a dask one into a Zarr store, a strip of rows at a time.

    Args:
        writer: The `terrio._terrio.ZarrWriter` of the store.
        shape: The array's shape, 2-D or 3-D.
        row_bytes: The size of a row of every band.
        read: Gives the pixels of a `Window`, in the order they are written.
        remote: Whether the store is in an object store.
        offset: Where the array starts in the store, `(band, row, column)`, on a block boundary.
    """
    height, width = shape[-2:]
    unit = writer.block_shape[1]
    rows = unit * max(1, _STRIP_BYTES // max(1, unit * row_bytes))
    target = _ZarrBlocksTarget(writer, len(shape), offset)
    bands = (slice(0, None),) * (len(shape) - 2)
    if not remote:
        for y in range(0, height, rows):
            n = min(rows, height - y)
            target[(*bands, slice(y, y + n), slice(0, width))] = read(Window(0, y, width, n))
        return
    down, across = _piece_shape(writer.block_shape, shape, row_bytes)
    # No more than a strip at a time, when the blocks of many bands are large.
    piece_bytes = max(1, down * across * row_bytes // width)
    at_once = max(1, min(_PIECES_AT_ONCE, rows * row_bytes // piece_bytes))
    with ThreadPoolExecutor(at_once) as pool:
        running: set[Future[None]] = set()

        def wait_for(most: int) -> None:
            """Waits until `most` pieces are being sent, raising the error of one that failed."""
            nonlocal running
            while len(running) > most:
                done, running = wait(running, return_when=FIRST_COMPLETED)
                for piece in done:
                    piece.result()

        for top in range(0, height, rows):
            bottom = min(top + rows, height)
            wait_for(at_once - 1)
            strip = read(Window(0, top, width, bottom - top))
            for y, x in itertools.product(range(top, bottom, down), range(0, width, across)):
                wait_for(at_once - 1)
                yy, xx = slice(y, min(y + down, bottom)), slice(x, min(x + across, width))
                part = strip[..., yy.start - top : yy.stop - top, xx]
                if at_once > 1:
                    # The strip is freed before the next one is read.
                    part = part.copy()
                running.add(pool.submit(target.__setitem__, (*bands, yy, xx), part))
            del strip, part
        wait_for(0)


def _piece_shape(
    block_shape: tuple[int, int, int], shape: tuple[int, ...], row_bytes: int
) -> tuple[int, int]:
    """The rows and columns of the pieces a strip is sent in, each of whole blocks of every band.

    Args:
        block_shape: The shape of the blocks, one object each, `(bands, rows, columns)`.
        shape: The array's shape, 2-D or 3-D.
        row_bytes: The size of a row of every band.

    Returns:
        tuple[int, int]: The numbers of rows and columns.
    """
    bands, down, across = block_shape
    width = shape[-1]
    objects = -(-(shape[0] if len(shape) == 3 else 1) // bands)
    block_bytes = max(1, down * across * row_bytes // width)
    blocks = max(1, min(_PIECE_BYTES // block_bytes, _PIECE_OBJECTS // objects))
    per_row = -(-width // across)
    return down * max(1, blocks // per_row), across * min(blocks, per_row)


def _store_zarr_blocks(rds: Any, store: Callable[[Any], None]) -> None:
    """Writes an array into the Zarr store of an open writer, block by block.

    The store is created first, so that a path that exists is refused before anything is
    computed, and removed if the computation fails. The blocks are made of whole chunks, or of
    whole shards in a sharded store (`SHARD_SIZE`).

    Args:
        rds: The writer, opened with `_zarr_blocks`.
        store: Writes every block with the `terrio._terrio.ZarrWriter` it is given.
    """
    writer = rds._start_zarr_blocks()
    try:
        store(writer)
        writer.finish()
    except BaseException:
        try:
            writer.remove()
        except OSError as err:
            # The computation's error is the one raised, warnings as errors included.
            with contextlib.suppress(Warning):
                warnings.warn(f"the incomplete Zarr store was not removed: {err}", stacklevel=2)
        raise


def _flip_index(start: int, stop: int, size: int, flipped: bool) -> slice:
    """The source rows (or columns) of an output range.

    Args:
        start: The first output row.
        stop: The output row after the last.
        size: The number of rows.
        flipped: Whether the source runs the other way.

    Returns:
        slice: The source slice, in output order.
    """
    if not flipped:
        return slice(start, stop)
    hi = size - 1 - start
    lo = size - stop
    return slice(hi, lo - 1 if lo > 0 else None, -1)


def _north_up(kwargs: dict[str, Any]) -> tuple[dict[str, Any], bool, bool]:
    """The options of a north-up write, and whether its rows and columns are flipped.

    Rows and columns of an image georeferenced by GCPs or RPCs (its transform the identity) are
    written as they are; a south-up or east-left grid is written north-up.

    Args:
        kwargs: The `terrio.rio.open` options (left as they are: a copy is returned).

    Returns:
        tuple: The options, whether the rows are flipped and whether the columns are.
    """
    # A copy: a delayed write run again (after a failure) starts from the caller's options,
    # not from a transform already made north-up.
    kwargs = dict(kwargs)
    transform = kwargs["transform"]
    georeferenced_otherwise = bool(kwargs.get("gcps") or kwargs.get("rpcs"))
    flip_y = transform.e > 0 and not georeferenced_otherwise
    flip_x = transform.a < 0 and not georeferenced_otherwise
    if flip_y or flip_x:
        h, w = kwargs["height"], kwargs["width"]
        a, b, c, d, e, f = transform[:6]
        if flip_y:
            f, e = f + e * h, -e
        if flip_x:
            c, a = c + a * w, -a
        kwargs["transform"] = type(transform)(a, b, c, d, e, f)
    return kwargs, flip_y, flip_x


def _dask_pixels(
    da: xarray.DataArray, numpy_dtype: np.dtype[Any], flip_y: bool, flip_x: bool
) -> Any:
    """The dask array to write: CF-encoded, in the output's data type and orientation.

    Args:
        da: The array, chunked.
        numpy_dtype: The data type of the pixels written.
        flip_y: Whether the rows are written in the other order.
        flip_x: Whether the columns are.

    Returns:
        dask.array.Array: The pixels.
    """
    data = encode_cf_variable(da.variable).data.astype(numpy_dtype)
    if flip_y:
        data = data[..., ::-1, :]
    if flip_x:
        data = data[..., :, ::-1]
    return data


def _window_reader(
    da: xarray.DataArray,
    numpy_dtype: np.dtype[Any],
    flip_y: bool,
    flip_x: bool,
    height: int,
    width: int,
) -> Callable[[Window], np.ndarray]:
    """A function giving the pixels of a window of the output, from an array that is not a dask one.

    Args:
        da: The array.
        numpy_dtype: The data type of the pixels written.
        flip_y: Whether the rows are written in the other order.
        flip_x: Whether the columns are.
        height: The output's number of rows.
        width: Its number of columns.

    Returns:
        Callable: Gives the pixels of a `Window`, in the data type written.
    """
    yd, xd = da.terrio.y_dim, da.terrio.x_dim

    def read(win: Window) -> np.ndarray:
        """The pixels of a window of the output, in its data type."""
        r0, c0 = int(win.row_off), int(win.col_off)
        r1, c1 = r0 + int(win.height), c0 + int(win.width)
        part = da.isel(
            {
                yd: _flip_index(r0, r1, height, flip_y),
                xd: _flip_index(c0, c1, width, flip_x),
            }
        )
        values = np.asarray(encode_cf_variable(part.variable).values)
        return values.astype(numpy_dtype, copy=False)

    return read


def _write(
    raster_path: str,
    da: xarray.DataArray,
    numpy_dtype: np.dtype[Any],
    tags: dict[str, Any] | None,
    windowed: bool,
    kwargs: dict[str, Any],
) -> None:
    """Writes the raster.

    Args:
        raster_path: The output path.
        da: The array.
        numpy_dtype: The data type of the pixels written.
        tags: Extra metadata items.
        windowed: Write block by block.
        kwargs: Options of `terrio.rio.open` in `w` mode.
    """
    kwargs, flip_y, flip_x = _north_up(kwargs)
    height, width = kwargs["height"], kwargs["width"]
    zarr_blocks = _writes_zarr_blocks(kwargs, numpy_dtype)
    open_options: dict[str, Any] = {**kwargs, "_zarr_blocks": True} if zarr_blocks else kwargs
    with rio_open(raster_path, "w", **open_options) as rds:
        _write_metadata(raster_handle=rds, xarray_dataset=da, tags=tags)
        # `da.data` would read a file's array whole: only a chunked one is asked for it.
        if da.chunks is not None and is_dask_collection(da.data):
            import dask.array

            data = _dask_pixels(da, numpy_dtype, flip_y, flip_x)
            if zarr_blocks:
                _store_zarr_blocks(rds, lambda writer: _store_dask_blocks(writer, data))
                return
            target: Any = _StoreTarget(rds, data.ndim)
            dask.array.store(data, target, lock=threading.Lock())
            return

        read = _window_reader(da, numpy_dtype, flip_y, flip_x, height, width)
        if zarr_blocks:
            row_bytes = kwargs["count"] * width * numpy_dtype.itemsize
            remote = _is_remote(rds._path)
            _store_zarr_blocks(
                rds, lambda writer: _store_strips(writer, da.shape, row_bytes, read, remote)
            )
            return
        if windowed:
            blocks = [w for _, w in rds.block_windows(1)]
        else:
            blocks = [Window(0, 0, width, height)]
        for win in blocks:
            values = read(win)
            if values.ndim == 2:
                rds.write(values, 1, window=win)
            else:
                rds.write(values, window=win)


def _same_nodata(array: Any, store: Any, zarr_format: int) -> bool:
    """Whether an array's nodata value is the store's (either may be None or NaN).

    A Zarr v3 store always records a fill value, 0 or NaN without a nodata value: an array without
    nodata fits a v3 store whose nodata is such a default (its pixels are written as they are, and
    nothing is read back otherwise). A v2 store records one only when it has nodata, so the array
    must have it too.
    """
    if array is None or store is None:
        return array is None and (
            store is None or (zarr_format == 3 and (store == 0 or bool(np.isnan(store))))
        )
    return bool(array == store) or (bool(np.isnan(array)) and bool(np.isnan(store)))


def _text_fill(text: str) -> float:
    """The number a store's `_FillValue` attribute gives as text.

    Args:
        text: "NaN", "Infinity", "-Infinity", or a float's bytes in base64, as xarray writes them.

    Returns:
        float: The value.

    Raises:
        ValueError: If the text is none of these.
    """
    names = {"NaN": np.nan, "Infinity": np.inf, "-Infinity": -np.inf}
    if text in names:
        return names[text]
    try:
        raw = base64.b64decode(text, validate=True)
        return float(np.frombuffer(raw, dtype={4: "<f4", 8: "<f8"}[len(raw)])[0])
    except (ValueError, KeyError):
        raise ValueError(f"the store's _FillValue {text!r} cannot be read") from None


def _region_offset(
    raster_path: str,
    da: xarray.DataArray,
    numpy_dtype: np.dtype[Any],
    region: Any,
    kwargs: dict[str, Any],
    append: bool = False,
) -> tuple[int, int, int]:
    """Where an array goes in an existing store, after checking that it fits there.

    Args:
        raster_path: The store's path.
        da: The array, 2-D or 3-D with its bands first.
        numpy_dtype: The data type of the pixels written.
        region: As xarray's `to_zarr`: a mapping from dimension names to slices of the store, or
            "auto" (for the spatial dimensions, from the transform). A dimension left out is
            written whole.
        kwargs: The options of a north-up write (`_north_up`).
        append: Whether the array's bands follow the store's (`region` is then `{}`): the store
            is taken as grown by them, and they may start inside a chunk.

    Returns:
        tuple[int, int, int]: The first band, row and column of the array in the store.

    Raises:
        ValueError: If the region is not a slice of whole chunks of the store that the array fills,
            or the array's data type, nodata, CRS or grid is not the store's.
    """
    if append and da.ndim != 3:
        raise ValueError(
            "append_dim= needs an array with bands (or time) before its rows and columns"
        )
    with rio_open(raster_path) as store:
        shape = (store.count, store.height, store.width)
        dtype, nodata, crs, store_transform = (
            store.dtypes[0],
            store.nodata,
            store.crs,
            store.transform,
        )
    writer = (
        _terrio.ZarrWriter.append(raster_path, da.shape[0])
        if append
        else _terrio.ZarrWriter.open(raster_path)
    )
    leading = (writer.dimension_names or [""])[0]
    # `Band` is the name terrio and GDAL give any leading dimension (bands or time): it names
    # none. Others are compared case aside, as terrio's reader matches names.
    if append and leading not in ("", "Band") and leading.lower() != str(da.dims[0]).lower():
        raise ValueError(
            f"append_dim={da.dims[0]!r} is not the store's leading dimension {leading!r}"
        )
    attrs = json.loads(writer.attributes)
    fill = attrs.get("_FillValue")
    if fill is not None:
        # xarray keeps the fill value in an attribute (a float's may be encoded as text).
        nodata = _text_fill(fill) if isinstance(fill, str) else fill
    yd, xd = da.terrio.y_dim, da.terrio.x_dim
    # The array's dimensions, as (band, row, column) of the store; a 2-D array is one band.
    names = (None if da.ndim == 2 else da.dims[0], yd, xd)
    sizes = (1 if da.ndim == 2 else da.shape[0], da.shape[-2], da.shape[-1])
    if region != "auto" and not (isinstance(region, Mapping) and all(k in da.dims for k in region)):
        raise ValueError(
            f"region must be 'auto' or a dict of dimensions of the array {da.dims} to slices"
        )
    t = kwargs["transform"]
    # The rows and columns of the array's grid in the store's.
    auto = {
        1: round((t.f - store_transform.f) / store_transform.e),
        2: round((t.c - store_transform.c) / store_transform.a),
    }
    offset = []
    if append:
        shape = (shape[0] + sizes[0], *shape[1:])
    for axis, (name, size, full) in enumerate(zip(names, sizes, shape, strict=True)):
        label = "band" if name is None else name
        # A dimension left out of the region is the store's whole dimension.
        part = region if region == "auto" else region.get(name, slice(0, full))
        if append and axis == 0:
            part = slice(full - size, full)
        if part == "auto":
            part = slice(auto.get(axis, 0), auto[axis] + size) if axis else slice(0, full)
        if not (isinstance(part, slice) and part.step in (None, 1)):
            raise ValueError(f"region {label}: {part!r} is not a slice with a step of 1 or 'auto'")
        start, stop = part.start or 0, full if part.stop is None else part.stop
        if start < 0 or stop > full or stop - start != size:
            raise ValueError(
                f"region {label}: {start}:{stop} is not the array's {size} "
                f"within the store's {full}"
            )
        offset.append(start)
    if str(numpy_dtype) != dtype:
        raise ValueError(
            f"the store holds {dtype}, the array {numpy_dtype}: cast it, or pass dtype={dtype!r}"
        )
    if not _same_nodata(kwargs.get("nodata"), nodata, writer.zarr_format):
        raise ValueError(
            f"the store's nodata ({nodata}) is not the array's ({kwargs.get('nodata')}): "
            "set it with write_nodata(value, encoded=True)"
        )
    if kwargs.get("crs") != crs:
        raise ValueError(f"the store's CRS ({crs}) is not the array's ({kwargs.get('crs')})")
    want = compose(store_transform, Affine.translation(offset[2], offset[1]))
    if not (
        math.isclose(t.a, want.a, rel_tol=1e-6)
        and math.isclose(t.e, want.e, rel_tol=1e-6)
        and abs(t.c - want.c) <= 1e-3 * abs(want.a)
        and abs(t.f - want.f) <= 1e-3 * abs(want.e)
        and abs(t.b - want.b) <= 1e-6 * abs(want.a)
        and abs(t.d - want.d) <= 1e-6 * abs(want.e)
    ):
        raise ValueError(
            f"the array's grid {tuple(t)[:6]} is not the store's at rows {offset[1]}, "
            f"columns {offset[2]} ({tuple(want)[:6]})"
        )
    # The coordinates are evenly spaced, as the transform (made from their ends) says.
    for dim, step in ((yd, t.e), (xd, t.a)):
        if dim in da.coords and da[dim].ndim == 1 and da[dim].size > 2:
            values = da[dim].values.astype("float64")
            if not np.allclose(
                values,
                np.linspace(values[0], values[-1], values.size),
                rtol=0,
                atol=1e-3 * abs(step),
            ):
                raise ValueError(f"the coordinates of {dim} are not evenly spaced")
    # The values are written as the array's encoding makes them: with the store's scale and offset.
    for key, default in (("scale_factor", 1.0), ("add_offset", 0.0)):
        if key in da.attrs and key not in da.encoding:
            # The pixels are encoded by the encoding alone: an attribute would be written unscaled.
            raise ValueError(
                f"the array has {key} in its attributes but not in its encoding, so its values "
                "would be written as they are, not scaled: put it in the encoding, or remove it"
            )
        mine = float(da.encoding.get(key, default))
        if not math.isclose(mine, float(attrs.get(key, default)), rel_tol=1e-9):
            raise ValueError(
                f"the store's {key} ({attrs.get(key, default)}) is not the array's ({mine}): "
                "its values would be written encoded otherwise than the store's"
            )
    # Whole chunks (or shards): the block unit of the store, as xarray's to_zarr(region=) requires.
    units = writer.block_shape
    for axis, (unit, start, n, full) in enumerate(zip(units, offset, sizes, shape, strict=True)):
        if (start % unit and not (append and axis == 0)) or (
            (start + n) % unit and start + n != full
        ):
            raise ValueError(
                f"the region of {('band', 'row', 'column')[axis]} {start}:{start + n} is not made "
                f"of whole chunks of {unit} of the store's {full}: it must start on a multiple of "
                f"{unit} and end on one or at {full} (as xarray's to_zarr(region=) requires)"
            )
    return offset[0], offset[1], offset[2]


def _write_region(
    raster_path: str,
    da: xarray.DataArray,
    numpy_dtype: np.dtype[Any],
    offset: tuple[int, int, int],
    kwargs: dict[str, Any],
) -> None:
    """Writes an array into the chunks of an existing Zarr store at `offset`, block by block.

    Only the chunks are written: the store's metadata, coordinates and other arrays are left as
    they are. A failed computation leaves the chunks written so far.

    Args:
        raster_path: The store's path.
        da: The array.
        numpy_dtype: The data type of the pixels written.
        offset: The first band, row and column of the array in the store (`_region_offset`).
        kwargs: Options of `terrio.rio.open` in `w` mode.

    """
    kwargs, flip_y, flip_x = _north_up(kwargs)
    writer = _terrio.ZarrWriter.open(raster_path)
    if da.chunks is not None and is_dask_collection(da.data):
        data = _dask_pixels(da, numpy_dtype, flip_y, flip_x)
        _store_dask_blocks(writer, data, offset)
        return
    read = _window_reader(da, numpy_dtype, flip_y, flip_x, kwargs["height"], kwargs["width"])
    row_bytes = kwargs["count"] * kwargs["width"] * numpy_dtype.itemsize
    _store_strips(writer, da.shape, row_bytes, read, False, offset)


class _StoredBands:
    """Bands of an existing store, as an array dask can cut (`dask.array.from_array`)."""

    def __init__(self, path: str, first: int, shape: tuple[int, int, int], dtype: Any) -> None:
        """Creates the view.

        Args:
            path: The store's path.
            first: The store's first band shown (from 0).
            shape: The bands, rows and columns shown.
            dtype: The store's data type.
        """
        self.path, self.first = path, first
        self.shape, self.ndim, self.dtype = shape, 3, np.dtype(dtype)

    def __getitem__(self, key: tuple[slice, slice, slice]) -> np.ndarray:
        """The pixels of slices with a start and a stop, as the store holds them."""
        (b0, b1), (y0, y1), (x0, x1) = ((s.start, s.stop) for s in key)
        with rio_open(self.path) as store:
            return store.read(
                list(range(self.first + b0 + 1, self.first + b1 + 1)),
                window=Window(x0, y0, x1 - x0, y1 - y0),
            )


def _write_append(
    raster_path: str,
    da: xarray.DataArray,
    numpy_dtype: np.dtype[Any],
    old: int,
    kwargs: dict[str, Any],
) -> None:
    """Appends an array to the bands of an existing Zarr store, block by block.

    The bands of the store's last block (chunk, or shard) that precede the new ones are read back
    and written again with them. The store's new shape is written last (`ZarrWriter.finish`).

    Args:
        raster_path: The store's path.
        da: The array, bands first.
        numpy_dtype: The data type of the pixels written.
        old: The store's number of bands (`_region_offset`).
        kwargs: Options of `terrio.rio.open` in `w` mode.
    """
    kwargs, flip_y, flip_x = _north_up(kwargs)
    height, width = kwargs["height"], kwargs["width"]
    writer = _terrio.ZarrWriter.append(raster_path, da.shape[0])
    start = old - old % writer.block_shape[0]
    carried = old - start
    offset = (start, 0, 0)
    if da.chunks is not None and is_dask_collection(da.data):
        import dask.array

        data = _dask_pixels(da, numpy_dtype, flip_y, flip_x)
        if carried:
            unit = writer.block_shape
            kept = dask.array.from_array(
                _StoredBands(raster_path, start, (carried, height, width), numpy_dtype),
                chunks=(carried, unit[1], unit[2]),
                name=False,
            )
            data = dask.array.concatenate([kept, data])
        _store_dask_blocks(writer, data, offset)
    else:
        new = _window_reader(da, numpy_dtype, flip_y, flip_x, height, width)

        def read(win: Window) -> np.ndarray:
            """The pixels of a window: the bands that are kept, then the new ones."""
            part = new(win)
            if not carried:
                return part
            kept = _StoredBands(raster_path, start, (carried, height, width), numpy_dtype)[
                0:carried,
                int(win.row_off) : int(win.row_off + win.height),
                int(win.col_off) : int(win.col_off + win.width),
            ]
            return np.concatenate([kept, part])

        row_bytes = (carried + da.shape[0]) * width * numpy_dtype.itemsize
        _store_strips(
            writer, (carried + da.shape[0], height, width), row_bytes, read, False, offset
        )
    writer.finish()


_DEVICE_NAMES = {
    *("CON", "PRN", "AUX", "NUL", "CONIN$", "CONOUT$", "CLOCK$"),
    *(f"{p}{d}" for p in ("COM", "LPT") for d in "123456789\u00b9\u00b2\u00b3"),
}
# The names the Zarr reader takes for columns and for rows (`X_NAMES`, `Y_NAMES` in Rust).
_X_NAMES = ("x", "lon", "longitude", "easting")
_Y_NAMES = ("y", "lat", "latitude", "northing")


def _plain_names(stem: str, names: list[str]) -> bool:
    """Whether the Zarr writer takes `names` beside the array `stem`, as its `DIMENSION_NAMES` does.

    Args:
        stem: The array's name (the store's, without its extension).
        names: The bands' name, if any, then the rows' and the columns'.

    Returns:
        Whether the rows' and columns' names can name a directory beside the array's on any volume,
        none is the writer's own (`spatial_ref`, `ovr_*`), none repeats another (case aside), and
        none would be read as another axis.
    """
    *band, rows, columns = names
    as_given = all(n and n == n.strip() and "," not in n for n in names)

    def directory(n: str) -> bool:
        lower = n.lower()
        device = n.split(".")[0].rstrip().upper()
        return not (
            any(c in '/\\<>:"|?*#%' or unicodedata.category(c) == "Cc" for c in n)
            or n.startswith(".")
            or n.endswith(".")
            or lower in ("zarr.json", "spatial_ref")
            or lower.startswith("ovr_")
            or device in _DEVICE_NAMES
        )

    # The array's name too: xarray opens no array with a dimension of its own name.
    distinct = len({n.casefold() for n in [stem, *band, rows, columns]}) == len(names) + 1
    # The reader finds the rows and columns by name: no other dimension may take theirs.
    axes = (
        rows.lower() not in _X_NAMES
        and columns.lower() not in _Y_NAMES
        and not any(b.lower() in _X_NAMES + _Y_NAMES for b in band)
        and not any(b.lower() == "spatial_ref" or b.lower().startswith("ovr_") for b in band)
    )
    return as_given and directory(rows) and directory(columns) and distinct and axes


def _zarr_dimension_names(da: xarray.DataArray, count: int) -> list[str]:
    """The array's dimension names, for a new Zarr store, as xarray's `to_zarr` keeps them.

    Well-known stores (EOPF, ERA5, CMIP6) and rioxarray name them in lower case (`band`, `time`,
    `y`, `x`), where terrio's Rust writer and GDAL give `Band`, `Y`, `X`.

    Args:
        da: The array.
        count: Its number of bands: one is stored as rows and columns only.

    Returns:
        The names: bands, rows, columns, or rows and columns for one band.
    """
    spatial = [str(da.terrio.y_dim), str(da.terrio.x_dim)]
    return spatial if count == 1 or da.ndim == 2 else [str(da.dims[0]), *spatial]


def write_raster(
    raster_path: str,
    *,
    xarray_dataarray: xarray.DataArray,
    tags: dict[str, Any] | None,
    windowed: bool,
    compute: bool,
    region: Any = None,
    append_dim: Any = None,
    **kwargs: Any,
) -> Any:
    """Writes a DataArray to a raster file.

    Args:
        raster_path: The output path.
        xarray_dataarray: The array, with its spatial dimensions set.
        tags: Extra metadata items.
        windowed: Write block by block.
        compute: For dask arrays, write now (else return a delayed).
        region: Write into this region of an existing Zarr store (see `_region_offset`).
        append_dim: Append to the bands of an existing Zarr store (see `_write_append`).
        **kwargs: `terrio.rio.open` options: driver, height, width, count, dtype, crs, transform,
            nodata and creation options.

    Returns:
        None, or a `dask.delayed.Delayed` writing the file.
    """
    acc = xarray_dataarray.terrio
    x_dim, y_dim = acc.x_dim, acc.y_dim
    # Shallow, as the pixels are only read: the caller's attributes and encoding stay as they are.
    da = xarray_dataarray.copy(deep=False)
    da.terrio.set_spatial_dims(x_dim=x_dim, y_dim=y_dim, inplace=True)
    da, numpy_dtype, kwargs["dtype"] = _to_raster_dtypes(da, kwargs.get("dtype"))
    if kwargs.get("nodata") is not None:
        try:
            kwargs["nodata"] = _ensure_nodata_dtype(kwargs["nodata"], numpy_dtype)
        except (OverflowError, ValueError) as error:
            raise type(error)(
                f"{error} Choose a floating output dtype (for example dtype='float32'), "
                "or set a representable fill value with "
                "write_nodata(value, encoded=True) before to_raster()."
            ) from error
    if kwargs.get("crs") is None:
        kwargs.pop("crs", None)
    # Ground control points and RPCs, written as the file's georeferencing.
    for key in ("gcps", "rpcs"):
        if not kwargs.get(key):
            kwargs.pop(key, None)
    if not kwargs.get("driver"):
        kwargs["driver"] = driver_from_extension(raster_path)
    if region is not None or append_dim is not None:
        what = "region=" if region is not None else "append_dim="
        if region is not None and append_dim is not None:
            raise ValueError("region= and append_dim= cannot be used together")
        if not _writes_zarr_blocks(kwargs, numpy_dtype):
            raise ValueError(
                f"{what} writes into an existing Zarr store of real samples, with a north-up or "
                "south-up grid: not other formats, ground control points, RPCs or complex data"
            )
        if _is_remote(raster_path) or "://" in raster_path or raster_path.startswith("/vsi"):
            raise ValueError(
                f"{what} writes into a store on this machine, given as a plain path "
                "(not a URL or a /vsi path)"
            )
        if append_dim is not None and (da.ndim != 3 or append_dim != da.dims[0]):
            raise ValueError(
                f"append_dim must be the leading dimension of an array of bands (or time) "
                f"before its rows and columns, {da.dims[0]!r} here, not {append_dim!r}: "
                "rows and columns are not appended"
            )
        # The path as it is now: a delayed write may run elsewhere.
        raster_path = os.path.abspath(raster_path)
        appended = append_dim is not None
        where = {} if appended else region

        def write_region() -> None:
            """Checks the store, as it is when this runs, and writes the array into it."""
            offset = _region_offset(
                raster_path, da, numpy_dtype, where, _north_up(kwargs)[0], appended
            )
            if appended:
                _write_append(raster_path, da, numpy_dtype, offset[0], kwargs)
            else:
                _write_region(raster_path, da, numpy_dtype, offset, kwargs)

        # Checked now too, so that a region that does not fit is refused before any work.
        _region_offset(raster_path, da, numpy_dtype, where, _north_up(kwargs)[0], appended)

        if not compute and da.chunks is not None and is_dask_collection(da.data):
            from dask.delayed import delayed

            return delayed(write_region)()
        write_region()
        return None
    if _terrio.canonical_driver_name(kwargs["driver"]) == "ZARR" and not any(
        key.upper() == "DIMENSION_NAMES" for key in kwargs
    ):
        names = _zarr_dimension_names(da, kwargs["count"])
        # The array is named after the store (`x.zarr` holds `x`), and each coordinate array after
        # its dimension: names that cannot sit beside it in any volume keep GDAL's.
        stem = os.path.splitext(os.path.basename(raster_path.rstrip("/")))[0]
        if _plain_names(stem, names):
            kwargs["DIMENSION_NAMES"] = ",".join(names)
    if not compute and da.chunks is not None and is_dask_collection(da.data):
        from dask.delayed import delayed

        def write_later() -> None:
            """Writes the file (the array, in the closure, stays a dask array)."""
            _write(raster_path, da, numpy_dtype, tags, windowed, kwargs)

        # A function without arguments: dask computes a DataArray passed as an argument before
        # the call, which would hold the whole array in memory twice.
        return delayed(write_later)()
    _write(raster_path, da, numpy_dtype, tags, windowed, kwargs)
    return None
