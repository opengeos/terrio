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

import contextlib
import itertools
import threading
import warnings
from collections.abc import Callable, Hashable
from concurrent.futures import FIRST_COMPLETED, Future, ThreadPoolExecutor, wait
from typing import Any

import numpy as np
import xarray
from xarray.conventions import encode_cf_variable

from terrio import _terrio
from terrio.rio import open as rio_open
from terrio.rio.io import _is_remote, driver_from_extension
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

    def __init__(self, writer: Any, ndim: int) -> None:
        """Creates the target.

        Args:
            writer: The `terrio._terrio.ZarrWriter` of the store.
            ndim: The array's number of dimensions (2 or 3).
        """
        self.writer = writer
        self.ndim = ndim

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
        self.writer.write_block(np.ascontiguousarray(item), band, yy.start or 0, xx.start or 0)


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
        bool: True for a new Zarr store of real samples.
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


def _store_dask_blocks(writer: Any, data: Any) -> None:
    """Computes a dask array into a Zarr store, its chunks rounded to whole blocks of the store.

    Args:
        writer: The `terrio._terrio.ZarrWriter` of the store.
        data: The dask array, in the order it is written.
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
    target: Any = _ZarrBlocksTarget(writer, data.ndim)
    dask.array.store(data, target, lock=False)


def _store_strips(
    writer: Any, shape: tuple[int, ...], row_bytes: int, read: Any, remote: bool
) -> None:
    """Writes an array that is not a dask one into a Zarr store, a strip of rows at a time.

    Args:
        writer: The `terrio._terrio.ZarrWriter` of the store.
        shape: The array's shape, 2-D or 3-D.
        row_bytes: The size of a row of every band.
        read: Gives the pixels of a `Window`, in the order they are written.
        remote: Whether the store is in an object store.
    """
    height, width = shape[-2:]
    unit = writer.block_shape[1]
    rows = unit * max(1, _STRIP_BYTES // max(1, unit * row_bytes))
    target = _ZarrBlocksTarget(writer, len(shape))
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
    # A copy: a delayed write run again (after a failure) starts from the caller's options,
    # not from a transform already made north-up.
    kwargs = dict(kwargs)
    transform = kwargs["transform"]
    # Rows and columns of an image georeferenced by GCPs or RPCs (its transform the identity)
    # are written as they are; a south-up or east-left grid is written north-up.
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
    yd, xd = da.terrio.y_dim, da.terrio.x_dim
    height, width = kwargs["height"], kwargs["width"]
    zarr_blocks = _writes_zarr_blocks(kwargs, numpy_dtype)
    open_options: dict[str, Any] = {**kwargs, "_zarr_blocks": True} if zarr_blocks else kwargs
    with rio_open(raster_path, "w", **open_options) as rds:
        _write_metadata(raster_handle=rds, xarray_dataset=da, tags=tags)
        # `da.data` would read a file's array whole: only a chunked one is asked for it.
        if da.chunks is not None and is_dask_collection(da.data):
            import dask.array

            data = encode_cf_variable(da.variable).data.astype(numpy_dtype)
            if flip_y:
                data = data[..., ::-1, :]
            if flip_x:
                data = data[..., :, ::-1]
            if zarr_blocks:
                _store_zarr_blocks(rds, lambda writer: _store_dask_blocks(writer, data))
                return
            target: Any = _StoreTarget(rds, data.ndim)
            dask.array.store(data, target, lock=threading.Lock())
            return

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


def write_raster(
    raster_path: str,
    *,
    xarray_dataarray: xarray.DataArray,
    tags: dict[str, Any] | None,
    windowed: bool,
    compute: bool,
    **kwargs: Any,
) -> Any:
    """Writes a DataArray to a raster file.

    Args:
        raster_path: The output path.
        xarray_dataarray: The array, with its spatial dimensions set.
        tags: Extra metadata items.
        windowed: Write block by block.
        compute: For dask arrays, write now (else return a delayed).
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
