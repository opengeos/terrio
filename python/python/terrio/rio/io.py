# SPDX-FileCopyrightText: Copyright (c) 2013-2021, Mapbox
# SPDX-FileCopyrightText: Copyright (c) 2003, Frank Warmerdam
# SPDX-FileCopyrightText: Copyright (c) 2007-2008, Even Rouault <even dot rouault at spatialys.com>
# SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
# SPDX-License-Identifier: MIT AND BSD-3-Clause
#
# Derived from (translated to Python and modified):
#   rasterio 1.5.2:
#     rasterio/_io.pyx
#     rasterio/_base.pyx
#   GDAL v3.12.2:
#     alg/gdalchecksum.cpp

"""Datasets: `DatasetReader`, `DatasetWriter` and `MemoryFile`, as rasterio defines them.

Readers read GeoTIFFs and JPEG 2000 files (local or remote) lazily, by window, through terrio;
other formats are read into memory when opened. Writers hold the pixels in memory and write the
file when closed. Above `TERRIO_RIO_IN_MEMORY_LIMIT` bytes, a GeoTIFF's rows of blocks are written
as soon as they are complete, or its pixels held in a temporary file mapped in memory.
"""

from __future__ import annotations

import contextlib
import ctypes
import logging
import math
import os
import re
import shutil
import sys
import tempfile
import threading
import uuid
import warnings
import weakref
from collections.abc import Callable, Iterator, Sequence
from contextlib import ExitStack
from functools import partial
from typing import Any

import numpy as np
from affine import Affine

from terrio import _terrio
from terrio._cancel import _check_cancelled
from terrio._terrio import _redact_diagnostic_location as _redact
from terrio.errors import CancelledError, ResourceLimitError, TerrioError, TerrioIOError
from terrio.rio import _tiff
from terrio.rio._resample import gdal_cast, is_nodata, raster_io
from terrio.rio.coords import BoundingBox
from terrio.rio.crs import CRS
from terrio.rio.dtypes import (
    _getnpdtype,
    _is_complex_int,
    check_dtype,
    dtype_fwd,
    in_dtype_range,
    typename_rev,
)
from terrio.rio.enums import (
    ColorInterp,
    Compression,
    Interleaving,
    MaskFlags,
    PhotometricInterp,
    Resampling,
)
from terrio.rio.errors import (
    CRSError,
    DatasetAttributeError,
    DriverCapabilityError,
    NotGeoreferencedWarning,
    OverviewCreationError,
    RasterBlockError,
    RasterioIOError,
    UnsupportedOperation,
)
from terrio.rio.profiles import Profile
from terrio.rio.transform import TransformMethodsMixin, guard_transform
from terrio.rio.windows import Window, WindowMethodsMixin, evaluate

# Drivers terrio writes, and the extensions rasterio maps to them.
_EXTENSIONS = {
    ".tif": "GTiff",
    ".tiff": "GTiff",
    ".asc": "AAIGrid",
    ".img": "HFA",
    ".png": "PNG",
    ".jpg": "JPEG",
    ".webp": "WEBP",
    ".jp2": "JP2OpenJPEG",
    ".nc": "netCDF",
    ".vrt": "VRT",
    ".gpkg": "GPKG",
    ".zarr": "Zarr",
    ".bil": "EHdr",
    ".envi": "ENVI",
    ".rst": "RST",
    ".sdat": "SAGA",
    ".grd": "GSBG",
    ".hgt": "SRTMHGT",
    ".xyz": "XYZ",
    ".mbtiles": "MBTiles",
    ".pmtiles": "PMTiles",
}

# Writers larger than this (in bytes; `TERRIO_RIO_IN_MEMORY_LIMIT` overrides it) keep their
# pixels in a temporary file next to the output, mapped in memory, and are written to GeoTIFF in
# rows of blocks, without holding the raster in RAM.
_IN_MEMORY_LIMIT = 512 * 1024 * 1024

# Held while a dataset's structure is filled in, at its first use.
_DESCRIBING = threading.Lock()


def _renew_describing() -> None:
    """Replaces the lock in a forked child, where no thread may be left to release it."""
    global _DESCRIBING
    _DESCRIBING = threading.Lock()


if hasattr(os, "register_at_fork"):
    os.register_at_fork(after_in_child=_renew_describing)

# The drivers of files that can hold subdatasets (several variables or arrays).
_SUBDATASET_DRIVERS = frozenset({"netCDF", "HDF5", "HDF4", "Zarr", "STACIT", "STACTA", "GPKG"})

# The drivers that read a `.hdr` beside the data: their header, read under
# `TERRIO_DISABLE_READDIR_ON_OPEN=EMPTY_DIR` too.
_HEADER_DRIVERS = frozenset({"ENVI", "EHdr"})


# The size of the rows of blocks a writer compresses together, one row of blocks at least.
_SLAB_BYTES = 16 << 20

# The creation options that shape the blocks of a GeoTIFF (with its compression).
_BLOCK_OPTIONS = frozenset(
    {
        "TILED",
        "BLOCKXSIZE",
        "BLOCKYSIZE",
        "INTERLEAVE",
        "PREDICTOR",
        "ZLEVEL",
        "ZSTD_LEVEL",
        # Read, and compared with the header's, whatever the compression.
        "MAX_Z_ERROR",
        "BIGTIFF",
    }
)


def _in_memory_limit() -> int:
    """The size above which writers keep their pixels on disk.

    Returns:
        int: Bytes.
    """
    try:
        return int(_terrio.config_get("TERRIO_RIO_IN_MEMORY_LIMIT") or _IN_MEMORY_LIMIT)
    except ValueError:
        return _IN_MEMORY_LIMIT


def _tile_rows_decoded_once(source: DatasetReader, rows: int, itemsize: int = 1) -> int:
    """The rows of a slab of a copy's source, so that a JPEG 2000 source decodes each tile once.

    A JPEG 2000 read decodes every tile its window crosses and keeps none of them for the next
    read, where the block cache keeps a GeoTIFF's decoded blocks: a slab ending inside a row of
    tiles leaves the next slab to decode those tiles again. For a JPEG 2000 read by window,
    `rows` is made a whole number of rows of its tiles: rounded down when it holds one, raised to
    one when that row's pixels hold no more bytes than the block cache (`TERRIO_CACHEMAX`), the
    decoded blocks a GeoTIFF source keeps between reads, counted in the source's type or the one
    the copy holds them in (`itemsize`), whichever is wider. A slab is raised to one row of tiles,
    never more, whatever the block cache's size, and need not be a multiple of the output's
    blocks: the writers take rows in any number. `rows` is kept otherwise, and when it holds the
    whole image already: one read decodes each tile once, whatever blocks are reported, and a
    JPEG 2000 of one tile larger than 1024 pixels reports 1024-row blocks, parts of that tile,
    which rounding down would read in two passes.

    Args:
        source: The dataset the slabs are read from.
        rows: The rows of a slab otherwise.
        itemsize: The bytes of a value of the type the copy holds the rows in: the output's.

    Returns:
        int: The rows of a slab.
    """
    raster = getattr(source, "_raster", None)
    if getattr(raster, "driver", None) != "JP2" or rows >= source.height:
        return rows
    whole = math.lcm(*(shape[0] for shape in source.block_shapes))
    if rows >= whole:
        return rows - rows % whole
    value_bytes = max(itemsize, *(np.dtype(t).itemsize for t in source.dtypes))
    row_bytes = source.width * source.count * value_bytes
    if min(whole, source.height) * row_bytes <= _terrio.block_cache_max():
        return whole
    return rows


def _copy_dataset_mask(source: DatasetReader, window: Window | None = None) -> np.ndarray:
    """A copy's source's dataset mask, in `window`.

    A mask that fails to read raises `RasterioIOError`, as pixels that fail to read do, wherever
    the copy reads it (whole, or in the rows of its pixels). terrio's reads of a mask raise it
    themselves: like `_read_level` for pixels, they wrap every error but `ResourceLimitError`.
    Here, only the core's I/O error (`TerrioIOError`), raised by any other read of the mask,
    becomes one; every other error is raised as `dataset_mask` raised it, since that call also
    checks its window and buffer, whose errors are not read failures.

    Args:
        source: The dataset copied.
        window: The window, or None for the whole raster.

    Returns:
        numpy.ndarray: The 2-D mask, uint8.

    Raises:
        RasterioIOError: If the mask cannot be read.
    """
    try:
        return source.dataset_mask(window=window)
    except TerrioIOError as err:
        raise RasterioIOError(f"Read failed: {err}") from err


# Resampling names for overviews.
_OVERVIEW_RESAMPLING = {
    Resampling.nearest: "nearest",
    Resampling.average: "average",
    Resampling.rms: "rms",
    Resampling.bilinear: "bilinear",
    Resampling.cubic: "cubic",
    Resampling.cubic_spline: "cubicspline",
    Resampling.lanczos: "lanczos",
    Resampling.mode: "mode",
    Resampling.min: "min",
    Resampling.max: "max",
    Resampling.gauss: "gauss",
}

# The methods the core's resampled read (`Raster.read_resampled`) reads, by `Resampling` value.
_CORE_RESAMPLING = {
    int(Resampling.nearest): "nearest",
    int(Resampling.bilinear): "bilinear",
    int(Resampling.cubic): "cubic",
    int(Resampling.cubic_spline): "cubicspline",
    int(Resampling.lanczos): "lanczos",
    int(Resampling.average): "average",
    int(Resampling.rms): "rms",
    int(Resampling.mode): "mode",
}


def _alpha_mask(a: np.ndarray) -> np.ndarray:
    """An alpha band's values as the mask band GDAL makes of it.

    A Byte alpha band is the mask band. A UInt16 one is read through `GDALRescaledAlphaBand`,
    which keeps a non-zero alpha non-zero (1 to 256 give 1) and scales the rest by 255 / 65535.

    Args:
        a: The alpha band's values, Byte or UInt16.

    Returns:
        numpy.ndarray: The mask, uint8.
    """
    if a.dtype == np.uint8:
        return a
    v = a.astype(np.int64)
    return np.where((v > 0) & (v < 257), 1, v * 255 // 65535).astype(np.uint8)


def _mask_nodata(out: np.ndarray, values: np.ndarray, nodata: float) -> None:
    """Sets a mask to 0 where a band's values are nodata.

    By strips of about 4 MiB of values: the comparison's temporaries, a boolean per pixel or more
    for floats, stay small however large the band.

    Args:
        out: The band's mask, `(rows, cols)` uint8, changed in place.
        values: The band's values, `(rows, cols)`.
        nodata: The nodata value.
    """
    step = max(1, (4 << 20) // max(1, values[:1].nbytes))
    for y in range(0, values.shape[0], step):
        out[y : y + step][is_nodata(values[y : y + step], nodata)] = 0


def _check_buffer(count: int, height: int, width: int, itemsize: int) -> None:
    """Refuses a buffer sized from a file that the process cannot hold, before it is allocated.

    As terrio's readers refuse such a window: past the memory the process can use, where a
    system that overcommits would grant it and then kill the process writing it.

    Args:
        count: The bands.
        height: The rows.
        width: The columns.
        itemsize: The bytes of a pixel.

    Raises:
        ResourceLimitError: If the buffer takes more bytes than the process can use.
    """
    nbytes = count * height * width * itemsize
    if nbytes <= 1 << 24:
        return
    most = _terrio.usable_memory()
    if most is not None and nbytes > most:
        raise ResourceLimitError(
            f"Read failed: a window of {width}x{height} pixels in {count} band(s) is too large: "
            f"{nbytes} bytes, more than the {most} bytes of memory the process can use"
        )


_SUPPORTED_DTYPES = {
    "uint8",
    "int8",
    "uint16",
    "int16",
    "uint32",
    "int32",
    "uint64",
    "int64",
    "float32",
    "float64",
    "complex64",
    "complex128",
}


def driver_from_extension(path: Any) -> str:
    """The driver rasterio picks for a file name's extension.

    Args:
        path: The path.

    Returns:
        str: The driver's short name.

    Raises:
        ValueError: If the extension is unknown.
    """
    ext = os.path.splitext(str(path))[1].lower()
    try:
        return _EXTENSIONS[ext]
    except KeyError:
        # Named from the redacted path, so that a query hiding the extension is not repeated.
        shown = os.path.splitext(_redact(str(path)))[1].lower()
        raise ValueError(f"Unable to detect driver. Extension {shown} is not known.") from None


def _to_error(err: Exception, path: str) -> RasterioIOError:
    """A `RasterioIOError` for a terrio error.

    Args:
        err: The error.
        path: The dataset path.

    Returns:
        RasterioIOError: The error to raise.
    """
    if isinstance(err, FileNotFoundError) or "No such file" in str(err):
        return RasterioIOError(f"{_redact(path)}: No such file or directory")
    return RasterioIOError(f"{_redact(path)}: {err}")


def _terrio_path(path: str) -> str:
    """A path terrio opens: GDAL `/vsicurl/` and `/vsis3/` prefixes become URLs.

    Args:
        path: The path.

    Returns:
        str: The path or URL.
    """
    if path.startswith("/vsicurl/"):
        return path[len("/vsicurl/") :]
    if path.startswith("/vsis3/"):
        return "s3://" + path[len("/vsis3/") :]
    if path.startswith("/vsigs/"):
        return "gs://" + path[len("/vsigs/") :]
    if path.startswith("/vsiaz/"):
        return "az://" + path[len("/vsiaz/") :]
    if path.startswith("zip://"):
        return path[len("zip://") :]
    if path.startswith("file://"):
        return path[len("file://") :]
    return path


def _option(key: str) -> str:
    """A configuration option for the calling thread (see `terrio.rio.Env`), upper case.

    Args:
        key: The option's name.

    Returns:
        str: Its value, or an empty string.
    """
    return (_terrio.config_get(key) or "").strip().upper()


def _sidecars_allowed(path: str) -> bool:
    """Whether to read sidecar files (`.aux.xml`, `_RPC.TXT`, `.RPB`) next to a dataset.

    Never for remote datasets, whose sidecars terrio does not request, and not when
    `TERRIO_DISABLE_READDIR_ON_OPEN`, or its other name `GDAL_DISABLE_READDIR_ON_OPEN`, is
    `EMPTY_DIR` for the calling thread: the decision the core takes for its own sidecars.
    (A true value only stops GDAL listing the directory; it still probes each sidecar.)

    Args:
        path: The dataset's path.

    Returns:
        bool: True when sidecars are read.
    """
    if _is_remote(path):
        return False
    return not _terrio.sidecars_disabled()


def _check_driver(path: str, name: str, driver: Any) -> None:
    """Refuses a dataset that `driver` (a name or a list of names) would not open.

    rasterio hands the drivers to `GDALOpenEx` as the only ones allowed to claim the file; terrio
    identifies the file by its name and its first bytes, without opening it, and refuses it
    unless every driver they point to is allowed: a VRT named `.tif` is refused with
    `driver="GTiff"`, as GDAL refuses it.

    Args:
        path: The path terrio opens.
        name: The dataset's name, for messages.
        driver: None, a driver name, or a sequence of names (terrio's or GDAL's).

    Raises:
        RasterioIOError: If the drivers would not open the dataset.
    """
    if driver is None:
        return
    drivers = [driver] if isinstance(driver, str) else [str(d) for d in driver]
    try:
        _terrio.check_drivers(path, drivers)
    except Exception as err:
        raise RasterioIOError(
            f"'{_redact(name)}' not recognized as being in a supported file format: {err}"
        ) from err


def _is_remote(path: str) -> bool:
    """Whether a path is a URL or cloud object.

    Args:
        path: The path.

    Returns:
        bool: True when remote.
    """
    return "://" in path and not path.startswith("file://")


class _OverviewRaster:
    """An overview of a raster as a raster of its own (`OVERVIEW_LEVEL`).

    As GDAL 3.12.1's `GDALCreateOverviewDataset` gives it: the level's size, the geotransform
    rescaled by the ratio of the sizes (`GDALGeoTransform::Rescale`), the levels after it as its
    overviews, and its pixels and masks read from the level.
    """

    def __init__(self, raster: Any, level: int) -> None:
        """Wraps a level of a raster.

        Args:
            raster: The `terrio.Raster`.
            level: The overview, from 0 (the largest).
        """
        self._base = raster
        self._level = level
        sizes = list(raster.overviews)
        self.width, self.height = sizes[level]
        self.overviews = sizes[level + 1 :]
        x0, xscale, xrot, y0, yrot, yscale = raster.transform
        rx, ry = raster.width / self.width, raster.height / self.height
        self.transform = (x0, xscale * rx, xrot * ry, y0, yrot * rx, yscale * ry)

    @classmethod
    def open(cls, raster: Any, level: Any, name: str) -> _OverviewRaster:
        """The overview `level` of a raster, as `GDALOpenEx` opens it.

        Args:
            raster: The `terrio.Raster`.
            level: The `overview_level` open option.
            name: The dataset's name, for messages.

        Returns:
            _OverviewRaster: The overview.

        Raises:
            RasterioIOError: If the raster has no such overview.
        """
        try:
            n = int(level)
        except (TypeError, ValueError):
            n = -1
        if not 0 <= n < len(raster.overviews):
            raise RasterioIOError(f"Cannot open overview level {level} of {_redact(name)}")
        return cls(raster, n)

    @property
    def has_mask(self) -> bool:
        """Whether the selected overview has its own native per-dataset mask."""
        return bool(self._base._overview_has_mask(self._level))

    def _ovr(self, overview: int | None) -> int:
        return self._level if overview is None else self._level + 1 + overview

    def _tiff_block_range(self, band: int, x: int, y: int, overview: int | None = None):
        """Read a block range from this overview's backing TIFF.

        Args:
            band: Band numbered from 1.
            x: Block column numbered from 0.
            y: Block row numbered from 0.
            overview: Relative overview index, or None for this image.

        Returns:
            tuple[int, int] | None: Offset and byte count in the backing file.
        """
        return self._base._tiff_block_range(band, x, y, self._ovr(overview))

    def read(self, bands: Any, window: Any = None, overview: int | None = None, **kw: Any) -> Any:
        """Reads pixels of this level, or of one of its overviews.

        Args:
            bands: The bands, from 1.
            window: `(x, y, w, h)` in the level's pixels.
            overview: None for this level, else one of its overviews.
            **kw: Passed on.

        Returns:
            numpy.ndarray: The pixels.
        """
        return self._base.read(bands, window=window, overview=self._ovr(overview), **kw)

    def read_mask(self, window: Any = None, overview: int | None = None, **kw: Any) -> Any:
        """Reads the per-dataset mask of this level, or of one of its overviews.

        Args:
            window: `(x, y, w, h)` in the level's pixels.
            overview: None for this level, else one of its overviews.
            **kw: Passed on.

        Returns:
            numpy.ndarray | None: The mask.
        """
        return self._base.read_mask(window=window, overview=self._ovr(overview), **kw)

    def __getattr__(self, name: str) -> Any:
        return getattr(self._base, name)


def _sum_scale(ds: Any, width: int, height: int) -> float:
    """The full-resolution pixels a pixel of a `width` x `height` level of a dataset stands for.

    A `sum` counts each pixel of an overview for them, `(W / width) * (H / height)` for a `W` x `H`
    raster, so that it estimates the raster's total. The full resolution is the raster's: a dataset
    opened at an overview level (`overview_level`) is one of its overviews.

    Args:
        ds: The dataset.
        width: The level's width.
        height: The level's height.

    Returns:
        float: The ratio of the areas of a pixel of the level and of the full resolution.
    """
    raster = getattr(ds, "_raster", None)
    full = raster._base if isinstance(raster, _OverviewRaster) else ds
    return (full.width / width) * (full.height / height)


def _file_crs(crs: str | None, crs_wkt: str | None, driver: str) -> CRS | None:
    """The CRS of a file.

    Args:
        crs: The CRS terrio reads, such as `EPSG:32631`.
        crs_wkt: Its WKT.
        driver: The file's driver.

    Returns:
        CRS | None: The CRS, or None without one that can be read.
    """
    if not (crs_wkt or crs):
        return None
    out = None
    if crs:
        with contextlib.suppress(CRSError):
            out = CRS._from_dataset(crs)
    if out is None and crs_wkt:
        with contextlib.suppress(CRSError):
            out = CRS.from_wkt(crs_wkt)
    if out is None or driver != "GTiff" or not str(crs).upper().startswith("ESRI:"):
        return out
    authority = f',AUTHORITY["ESRI","{str(crs)[5:]}"]]'
    if not str(crs_wkt or "").endswith(authority):
        # GeoKeys hold no ESRI code: GDAL 3.12.1 reads an ESRI CRS (from an ESRI PE citation)
        # without the authority node it writes for the code itself. A citation naming the ESRI CRS
        # is read as that code, with the node (the file's WKT has it).
        wkt = out.to_wkt()
        read = wkt.removesuffix(authority)
        if read != wkt:
            with contextlib.suppress(CRSError):
                out = CRS._from_dataset(read + "]")
    return out


class _FileCrs:
    """A file's CRS, looked up when it is first asked for."""

    __slots__ = ("_source", "_value")

    def __init__(self, crs: str | None, crs_wkt: str | None, driver: str) -> None:
        """Keeps what the lookup needs.

        Args:
            crs: The CRS the file was read with.
            crs_wkt: Its WKT.
            driver: The file's driver.
        """
        self._source: tuple[str | None, str | None, str] | None = (crs, crs_wkt, driver)
        self._value: CRS | None = None

    def get(self) -> CRS | None:
        """The CRS.

        Returns:
            CRS | None: The CRS, or None for a file without one.
        """
        source = self._source
        if source is not None:
            # The value first: another thread may be reading it.
            self._value = _file_crs(*source)
            self._source = None
        return self._value


class DatasetBase(WindowMethodsMixin, TransformMethodsMixin):
    """What every dataset has: its shape, georeferencing and metadata."""

    def __init__(self) -> None:
        """Creates an empty dataset; subclasses fill it."""
        self.name = ""
        self.mode = "r"
        self.driver = "GTiff"
        self.width = 0
        self.height = 0
        self._count = 0
        self._dtype = "uint8"
        # GDAL's CInt16 bands, which rasterio names `complex_int16` (read as complex64).
        self._complex_int = False
        self._nodata: float | None = None
        # Many reads never ask for a file's CRS, so it is looked up at the first use.
        self._crs_or_lookup: CRS | _FileCrs | None = None
        self._transform: Affine = Affine.identity()
        self._structure: _tiff.Structure | None = None
        # What fills in the rest of the structure at its first use (see `_tiff.open_structure`).
        self._describe: Callable[[], None] | None = None
        self._subdatasets: list[str] | None = None
        self._overview_sizes: list[tuple[int, int]] = []
        self._closed = False
        self._env = ExitStack()
        self._georeferenced = True
        self._nodatavals: list[float | None] | None = None
        self._gcps: list[Any] = []
        self._gcp_crs_or_lookup: CRS | _FileCrs | None = None
        self._rpcs: Any = None

    # Context manager and state.

    def __enter__(self) -> Any:
        """Enters a `with` block.

        Returns:
            The dataset.
        """
        return self

    def __exit__(self, *args: object) -> None:
        """Closes the dataset.

        Args:
            *args: Exception details.
        """
        self.close()

    def close(self) -> None:
        """Closes the dataset."""
        if not self._closed:
            self._closed = True
            self._env.close()

    def stop(self) -> None:
        """Closes the dataset (rasterio's name for it on some classes)."""
        self.close()

    @property
    def closed(self) -> bool:
        """Whether the dataset is closed.

        Returns:
            bool: True when closed.
        """
        return self._closed

    def _check_open(self) -> None:
        """Raises when the dataset is closed.

        Raises:
            RasterioIOError: If it is closed.
        """
        if self._closed:
            raise RasterioIOError("Dataset is closed")

    def __repr__(self) -> str:
        """The representation.

        Returns:
            str: `<open DatasetReader name='...' mode='r'>`.
        """
        state = "closed" if self._closed else "open"
        return f"<{state} {type(self).__name__} name='{_redact(self.name)}' mode='{self.mode}'>"

    # Shape.

    @property
    def count(self) -> int:
        """The number of bands.

        Returns:
            int: The count.
        """
        return self._count

    @property
    def shape(self) -> tuple[int, int]:
        """The raster's `(height, width)`.

        Returns:
            tuple: The shape.
        """
        return (self.height, self.width)

    @property
    def indexes(self) -> tuple[int, ...]:
        """The band numbers, from 1.

        Returns:
            tuple: The band numbers.
        """
        return tuple(range(1, self._count + 1))

    @property
    def dtypes(self) -> tuple[str, ...]:
        """The data type of each band.

        Returns:
            tuple: NumPy dtype names (`complex_int16` for GDAL's CInt16, as rasterio names it).
        """
        dtype = "complex_int16" if self._complex_int else self._dtype
        return tuple(dtype for _ in range(self._count))

    @property
    def structure(self) -> _tiff.Structure:
        """What GDAL reports about the dataset besides its pixels.

        Returns:
            Structure: The structure.
        """
        if self._describe is not None:
            with _DESCRIBING:
                # Another thread may have been filling it in.
                if self._describe is not None:
                    self._describe()
                    self._describe = None
        if self._structure is None:
            self._structure = _tiff.Structure(
                count=self._count,
                width=self.width,
                height=self.height,
                block_shape=(1, self.width),
                colorinterp=[ColorInterp.gray] + [ColorInterp.undefined] * (self._count - 1),
                band_tags=[{} for _ in range(self._count)],
                descriptions=[None] * self._count,
                scales=[1.0] * self._count,
                offsets=[0.0] * self._count,
                units=[None] * self._count,
            )
        return self._structure

    @property
    def _read_structure(self) -> _tiff.Structure:
        """The structure, as far as reads of pixels need it: its color table and its mask.

        The rest may not be there yet: it is left to those who ask for `structure`.
        """
        return self.structure if self._structure is None else self._structure

    @property
    def block_shapes(self) -> list[tuple[int, int]]:
        """The block shape `(rows, cols)` of each band.

        Returns:
            list: The block shapes.
        """
        return [self.structure.block_shape] * self._count

    def block_window(self, bidx: int, i: int, j: int) -> Window:
        """The window of a block.

        Args:
            bidx: The band, from 1.
            i: The block row.
            j: The block column.

        Returns:
            Window: The block's window, cropped to the raster.
        """
        h, w = self.block_shapes[bidx - 1]
        row, col = i * h, j * w
        return Window(col, row, min(w, self.width - col), min(h, self.height - row))

    def block_windows(self, bidx: int = 0) -> Iterator[tuple[tuple[int, int], Window]]:
        """Iterates over the blocks of a band, row by row.

        Args:
            bidx: The band, from 1 (0 for the first band when all bands have the same blocks).

        Yields:
            tuple: `((block_row, block_col), window)`.

        Raises:
            ValueError: If `bidx` is 0 and the bands' blocks differ.
        """
        shapes = self.block_shapes
        if bidx < 1:
            if len(set(shapes)) > 1:
                raise ValueError(
                    "A band index must be provided when band block shapes are inhomogeneous"
                )
            bidx = 1
        h, w = shapes[bidx - 1]
        rows = -(-self.height // h)
        cols = -(-self.width // w)
        for j in range(rows):
            row = j * h
            height = min(h, self.height - row)
            for i in range(cols):
                col = i * w
                yield (j, i), Window(col, row, min(w, self.width - col), height)

    def block_size(self, bidx: int, i: int, j: int) -> int:
        """The size in bytes of a block, uncompressed.

        Args:
            bidx: The band.
            i: The block row.
            j: The block column.

        Returns:
            int: The size.
        """
        h, w = self.block_shapes[bidx - 1]
        dtype = self.dtypes[bidx - 1]
        # GDAL's CInt16 is two 16-bit integers.
        return h * w * (4 if dtype == "complex_int16" else np.dtype(dtype).itemsize)

    # Georeferencing.

    @property
    def _crs(self) -> CRS | None:
        """The coordinate reference system, read from the file at the first use.

        Returns:
            CRS | None: The CRS.
        """
        # Nothing is stored here: another thread may be setting a CRS.
        crs = self._crs_or_lookup
        return crs.get() if isinstance(crs, _FileCrs) else crs

    @_crs.setter
    def _crs(self, value: CRS | None) -> None:
        """Sets the coordinate reference system in place of the file's.

        Args:
            value: The CRS.
        """
        self._crs_or_lookup = value

    @property
    def _gcp_crs(self) -> CRS | None:
        """The GCPs' coordinate reference system, read from the file at the first use.

        Returns:
            CRS | None: The CRS.
        """
        # Nothing is stored here: another thread may be setting a CRS.
        crs = self._gcp_crs_or_lookup
        return crs.get() if isinstance(crs, _FileCrs) else crs

    @_gcp_crs.setter
    def _gcp_crs(self, value: CRS | None) -> None:
        """Sets the GCPs' coordinate reference system in place of the file's.

        Args:
            value: The CRS.
        """
        self._gcp_crs_or_lookup = value

    @property
    def crs(self) -> CRS | None:
        """The coordinate reference system, or None.

        Returns:
            CRS | None: The CRS.
        """
        return self._crs

    @crs.setter
    def crs(self, value: Any) -> None:
        """Sets the CRS (write modes only).

        Args:
            value: Anything `CRS.from_user_input` accepts.
        """
        self._set_crs(value)

    def _set_crs(self, value: Any) -> None:
        """Sets the CRS.

        Args:
            value: The CRS.

        Raises:
            DatasetAttributeError: In read mode.
        """
        raise DatasetAttributeError("read-only attribute")

    @property
    def transform(self) -> Affine:
        """The affine transform from pixel to map coordinates.

        Returns:
            Affine: The transform.
        """
        return self._transform

    @transform.setter
    def transform(self, value: Affine) -> None:
        """Sets the transform (write modes only).

        Args:
            value: The transform.
        """
        self.write_transform(value)

    def write_transform(self, value: Any) -> None:
        """Sets the transform.

        Args:
            value: The transform.

        Raises:
            DatasetAttributeError: In read mode.
        """
        raise DatasetAttributeError("read-only attribute")

    def get_transform(self) -> list[float]:
        """The GDAL geotransform.

        Returns:
            list: Six numbers.
        """
        return list(self._transform.to_gdal())

    @property
    def bounds(self) -> BoundingBox:
        """The dataset's bounds.

        Returns:
            BoundingBox: `(left, bottom, right, top)`.
        """
        a, b, c, d, e, f, _, _, _ = self._transform
        if b == d == 0:
            return BoundingBox(c, f + e * self.height, c + a * self.width, f)
        from terrio.rio.transform import array_bounds

        return BoundingBox(*array_bounds(self.height, self.width, self._transform))

    @property
    def res(self) -> tuple[float, float]:
        """The pixel size.

        Returns:
            tuple: `(x_resolution, y_resolution)`, positive.
        """
        a, b, c, d, e, f, _, _, _ = self._transform
        return math.sqrt(a * a + d * d), math.sqrt(b * b + e * e)

    def lnglat(self) -> tuple[float, float]:
        """The longitude and latitude of the dataset's centre.

        Returns:
            tuple: `(longitude, latitude)`.
        """
        from terrio.rio.warp import transform

        w, s, e, n = self.bounds
        xs, ys = transform(self.crs, "EPSG:4326", [(w + e) / 2.0], [(s + n) / 2.0])
        return xs[0], ys[0]

    @property
    def gcps(self) -> tuple[list[Any], CRS | None]:
        """Ground control points, and their CRS (GeoTIFF tie points, as GDAL reads them).

        Returns:
            tuple: `([GroundControlPoint, ...], crs)`, `([], None)` without GCPs.
        """
        return (list(self._gcps), self._gcp_crs if self._gcps else None)

    @gcps.setter
    def gcps(self, value: Any) -> None:
        """Sets the ground control points (write modes only).

        Args:
            value: `(gcps, crs)`.
        """
        self._set_gcps(*value)

    def _set_gcps(self, gcps: Any, crs: Any = None) -> None:
        """Sets ground control points.

        Args:
            gcps: `GroundControlPoint`s.
            crs: Their CRS.

        Raises:
            DatasetAttributeError: In read mode.
        """
        raise DatasetAttributeError("read-only attribute")

    @property
    def rpcs(self) -> Any:
        """Rational polynomial coefficients, as GDAL reads them.

        From the GeoTIFF RPCCoefficientTag, or a `_RPC.TXT` or `.RPB` sidecar.

        Returns:
            RPC | None: The coefficients.
        """
        return self._rpcs

    @rpcs.setter
    def rpcs(self, value: Any) -> None:
        """Sets the rational polynomial coefficients (write modes only).

        Args:
            value: An `RPC` or GDAL's RPC items.
        """
        self._set_rpcs(value)

    def _set_rpcs(self, value: Any) -> None:
        """Sets RPCs.

        Args:
            value: The coefficients.

        Raises:
            DatasetAttributeError: In read mode.
        """
        raise DatasetAttributeError("read-only attribute")

    # Nodata and masks.

    @property
    def nodatavals(self) -> tuple[float | None, ...]:
        """The nodata value of each band (None when unset or outside the data type's range).

        Returns:
            tuple: The values.
        """
        vals = self._nodatavals if self._nodatavals is not None else [self._nodata] * self._count
        # Checked once per distinct value: a check builds the dtype's limits, and files with
        # hundreds of bands (GRIB) ask for every band's mask flags.
        in_range: dict[Any, bool] = {}

        def keep(nd: Any) -> bool:
            key = (type(nd), nd)
            if key not in in_range:
                in_range[key] = in_dtype_range(nd, self._dtype)
            return in_range[key]

        return tuple(None if nd is None or not keep(nd) else nd for nd in vals)

    def get_nodatavals(self) -> tuple[float | None, ...]:
        """The nodata value of each band.

        Returns:
            tuple: The values.
        """
        return self.nodatavals

    @property
    def nodata(self) -> float | None:
        """The nodata value of the first band.

        Returns:
            float | None: The value.
        """
        return self.nodatavals[0] if self._count else None

    @nodata.setter
    def nodata(self, value: float | None) -> None:
        """Sets the nodata value of every band (write modes only).

        Args:
            value: The value, or None to remove it.
        """
        self._set_nodatavals([value] * self._count)

    def _set_nodatavals(self, vals: Sequence[float | None]) -> None:
        """Sets nodata values.

        Args:
            vals: One value per band.

        Raises:
            DatasetAttributeError: In read mode.
        """
        raise DatasetAttributeError("read-only attribute")

    def _mask_flags(self) -> tuple[int, ...]:
        """The GDAL mask flags of each band.

        Returns:
            tuple: The flags.
        """
        s = self.structure
        alpha = self._mask_alpha()
        # Once, not per band: per band it was quadratic in the band count.
        nodatavals = self.nodatavals
        out = []
        for b in self.indexes:
            if s.has_mask:
                out.append(MaskFlags.per_dataset.value)
            elif nodatavals[b - 1] is not None:
                out.append(MaskFlags.nodata.value)
            elif alpha is not None and b != alpha:
                out.append(MaskFlags.per_dataset.value | MaskFlags.alpha.value)
            else:
                out.append(MaskFlags.all_valid.value)
        return tuple(out)

    def _mask_alpha(self) -> int | None:
        """The alpha band GDAL takes as the other bands' mask band (`GetMaskBand()`).

        Returns:
            int | None: Band 2 of two or band 4 of four, when its color interpretation is alpha
            and its type Byte or UInt16 (other types are not masks).
        """
        alpha = self.structure.alpha_band()
        if alpha is None or self.dtypes[alpha - 1] not in ("uint8", "uint16"):
            return None
        return alpha

    @property
    def mask_flag_enums(self) -> tuple[list[MaskFlags], ...]:
        """The sources of each band's mask.

        Returns:
            tuple: One list of `MaskFlags` per band.
        """
        return tuple([f for f in MaskFlags if x & f.value] for x in self._mask_flags())

    # Metadata.

    @property
    def descriptions(self) -> tuple[str | None, ...]:
        """Band descriptions.

        Returns:
            tuple: One description (or None) per band.
        """
        return tuple(self.structure.descriptions)

    @descriptions.setter
    def descriptions(self, value: Sequence[str | None]) -> None:
        """Sets every band description (write modes only).

        Args:
            value: One description per band.
        """
        self._set_all("descriptions", value, "description")

    @property
    def scales(self) -> tuple[float, ...]:
        """Band scales.

        Returns:
            tuple: One scale per band.
        """
        return tuple(self.structure.scales)

    @scales.setter
    def scales(self, value: Sequence[float]) -> None:
        """Sets every band scale (write modes only).

        Args:
            value: One scale per band.
        """
        self._set_all("scales", value, "scale")

    @property
    def offsets(self) -> tuple[float, ...]:
        """Band offsets.

        Returns:
            tuple: One offset per band.
        """
        return tuple(self.structure.offsets)

    @offsets.setter
    def offsets(self, value: Sequence[float]) -> None:
        """Sets every band offset (write modes only).

        Args:
            value: One offset per band.
        """
        self._set_all("offsets", value, "offset")

    @property
    def units(self) -> tuple[str | None, ...]:
        """Band units.

        Returns:
            tuple: One unit (or None) per band.
        """
        return tuple(self.structure.units)

    @units.setter
    def units(self, value: Sequence[str | None]) -> None:
        """Sets every band unit (write modes only).

        Args:
            value: One unit per band.
        """
        self._set_all("units", value, "unit")

    def _set_all(self, attr: str, value: Sequence[Any], what: str) -> None:
        """Sets a per-band attribute.

        Args:
            attr: The structure attribute.
            value: One value per band.
            what: The attribute's name in messages.

        Raises:
            DatasetAttributeError: In read mode.
        """
        raise DatasetAttributeError("read-only attribute")

    @property
    def colorinterp(self) -> tuple[ColorInterp, ...]:
        """The color interpretation of each band.

        Returns:
            tuple: The color interpretations.
        """
        return tuple(self.structure.colorinterp)

    @colorinterp.setter
    def colorinterp(self, value: Sequence[ColorInterp]) -> None:
        """Sets the color interpretations (write modes only).

        Args:
            value: One color interpretation per band.

        Raises:
            RasterioIOError: In read mode.
            ValueError: If the number of values is wrong.
        """
        if self.mode == "r":
            raise RasterioIOError(
                "Can only set color interpretation when dataset is opened in 'r+' or 'w' mode, "
                "not 'r'."
            )
        if len(value) != self._count:
            raise ValueError(
                f"Must set color interpretation for all bands.  Found {self._count} bands but "
                f"attempting to set color interpretation to: {value}"
            )
        self.structure.colorinterp = [ColorInterp(v) for v in value]
        self._colorinterp_set = True
        # Explicit roles select fresh channel associations; copy restores stored ones afterward.
        self._jp2_associations: list[int | None] = []
        self._dirty = True

    def colormap(self, bidx: int) -> dict[int, tuple[int, int, int, int]]:
        """The color table of a band.

        Args:
            bidx: The band, from 1.

        Returns:
            dict: Index to `(r, g, b, a)`.

        Raises:
            ValueError: If the band has no color table.
        """
        if bidx < 1 or bidx > self._count:
            raise IndexError("band index out of range")
        cmap = self.structure.colormap
        if bidx != 1 or cmap is None:
            raise ValueError("NULL color table")
        return dict(cmap)

    def tags(self, bidx: int = 0, ns: str | None = None) -> dict[str, str]:
        """Metadata items of the dataset or a band.

        Args:
            bidx: The band, from 1, or 0 for the dataset.
            ns: The metadata domain (namespace), such as `IMAGE_STRUCTURE`.

        Returns:
            dict: The items.
        """
        s = self.structure
        if bidx > 0:
            if bidx > self._count:
                raise IndexError("band index out of range")
            if ns:
                spaces = s.band_namespaces[bidx - 1] if bidx <= len(s.band_namespaces) else {}
                return dict(spaces.get(ns, {}))
            return dict(s.band_tags[bidx - 1])
        if ns:
            if ns == "IMAGE_STRUCTURE":
                _tiff.infer_layout(s)
            return dict(s.namespaces.get(ns, {}))
        return dict(s.tags)

    def tag_namespaces(self, bidx: int = 0) -> list[str]:
        """The metadata domains of the dataset or a band.

        Args:
            bidx: The band, or 0 for the dataset.

        Returns:
            list: The domain names.
        """
        return [] if bidx > 0 else [k for k, v in self.structure.namespaces.items() if v]

    def get_tag_item(
        self, ns: str, dm: str | None = None, bidx: int = 0, ovr: int | None = None
    ) -> str | None:
        """One metadata item.

        Args:
            ns: The item's name.
            dm: The domain.
            bidx: The band, or 0 for the dataset.
            ovr: Overview index from 0 for TIFF block items, or None for this image.

        Returns:
            str | None: The value, or None for an absent block or overview.
                Stored zero offsets and byte counts are returned as "0".

        Raises:
            terrio.TerrioError: If loading TIFF chunk tables fails due to corrupt
                metadata or an I/O error. The first block query may perform I/O.
        """
        if dm == "TIFF" and ns.startswith(("BLOCK_OFFSET_", "BLOCK_SIZE_")):
            self._check_open()
            if bidx > self._count:
                raise IndexError("band index out of range")
            match = re.fullmatch(r"BLOCK_(OFFSET|SIZE)_([0-9]+)_([0-9]+)", ns)
            raster = getattr(self, "_raster", None)
            if match is None or bidx <= 0 or raster is None or (ovr is not None and ovr < 0):
                return None
            try:
                block = raster._tiff_block_range(bidx, int(match[2]), int(match[3]), ovr)
            except TerrioError:
                raise
            except (OverflowError, ValueError):
                return None
            return None if block is None else str(block[0 if match[1] == "OFFSET" else 1])
        return self.tags(bidx, dm).get(ns)

    @property
    def compression(self) -> Compression | str | None:
        """The compression, from the `IMAGE_STRUCTURE` metadata.

        Returns:
            Compression | str | None: The compression.
        """
        val = self.tags(ns="IMAGE_STRUCTURE").get("COMPRESSION")
        if not val:
            return None
        val = val.split()[-1]
        try:
            return Compression(val)
        except ValueError:
            return val

    @property
    def interleaving(self) -> Interleaving | None:
        """How bands are interleaved.

        Returns:
            Interleaving | None: The interleaving.
        """
        val = self.tags(ns="IMAGE_STRUCTURE").get("INTERLEAVE")
        return Interleaving(val) if val else None

    @property
    def photometric(self) -> PhotometricInterp | None:
        """The source color space of JPEG-compressed YCbCr or CMYK images.

        Returns:
            PhotometricInterp | None: The color space.
        """
        val = self.tags(ns="IMAGE_STRUCTURE").get("SOURCE_COLOR_SPACE")
        return PhotometricInterp(val) if val else None

    @property
    def is_tiled(self) -> bool:
        """Whether the blocks are tiles rather than strips.

        Returns:
            bool: True when tiled.
        """
        return bool(self.block_shapes) and all(self.width != w for _, w in self.block_shapes)

    @property
    def meta(self) -> dict[str, Any]:
        """The basic metadata: driver, dtype, nodata, size, count, CRS and transform.

        Returns:
            dict: The metadata.
        """
        return {
            "driver": self.driver,
            "dtype": self.dtypes[0] if self._count else "float_",
            "nodata": self.nodata,
            "width": self.width,
            "height": self.height,
            "count": self.count,
            "crs": self.crs,
            "transform": self.transform,
        }

    @property
    def profile(self) -> Profile:
        """The metadata and creation options, to open a copy of the dataset with.

        Returns:
            Profile: The profile.
        """
        m = Profile(**self.meta)
        if self.block_shapes:
            m.update(blockxsize=self.block_shapes[0][1], blockysize=self.block_shapes[0][0])
        m.update(tiled=bool(self.block_shapes) and self.is_tiled)
        comp = self.compression
        if comp:
            m["compress"] = getattr(comp, "name", comp)
        inter = self.interleaving
        if inter:
            m["interleave"] = inter.name
        photo = self.photometric
        if photo:
            m["photometric"] = photo.name
        return m

    def overviews(self, bidx: int) -> list[int]:
        """The decimation factors of a band's overviews.

        Args:
            bidx: The band, from 1.

        Returns:
            list: The factors, such as `[2, 4, 8]`.
        """
        return [int(round(self.width / ow)) for ow, _ in self._overview_sizes]

    @property
    def files(self) -> list[str]:
        """The files of the dataset.

        Under `TERRIO_DISABLE_READDIR_ON_OPEN=EMPTY_DIR` (or `GDAL_DISABLE_READDIR_ON_OPEN`),
        which keeps them from being read, its `.aux.xml`, `.ovr`, `.msk`, world and RPC files are
        not listed, nor a `.hdr` other than an ENVI or EHdr raster's header.

        Returns:
            list: The paths.
        """
        if not (self.name and os.path.exists(self.name)):
            return []
        out = [self.name]
        stem, ext = os.path.splitext(self.name)
        world = "." + ext[1:2] + ext[-1:] + "w" if len(ext) > 2 else ".wld"
        allowed = _sidecars_allowed(self.name)
        sidecars = (
            [
                self.name + ".aux.xml",
                self.name + ".ovr",
                self.name + ".msk",
                stem + world,
                stem + ".wld",
                stem + "_rpc.txt",
                stem + "_RPC.TXT",
                stem + ".RPB",
                stem + ".rpb",
            ]
            if allowed
            else []
        )
        if allowed or self.driver in _HEADER_DRIVERS:
            sidecars.append(stem + ".hdr")
        for f in sidecars:
            if f not in out and os.path.isfile(f):
                out.append(f)
        return out

    @property
    def subdatasets(self) -> list[str]:
        """The names of the dataset's subdatasets, as GDAL lists them.

        Files of several variables or arrays (netCDF, HDF5, Zarr, STAC collections) have some,
        such as `NETCDF:"file.nc":/group/var`; a subdataset itself and other rasters have none.

        Returns:
            list: The subdatasets' names.
        """
        if self.driver not in _SUBDATASET_DRIVERS or not self.name:
            return []
        # Set by the readers that open a terrio raster (`_load`), not by every dataset.
        raster = getattr(self, "_raster", None)
        if self._subdatasets is None and self.driver != "GPKG" and raster is not None:
            # The open raster lists them, as `info` reads them: no second open of the file (a
            # remote store's metadata fetched again). A GeoPackage's raster tables are listed apart.
            self._subdatasets = raster.subdatasets
        if self._subdatasets is None:
            # A failure (a remote file unreachable) is not remembered: the next call tries again.
            try:
                info = _terrio.info(_terrio_path(self.name))
            except Exception:
                return []
            self._subdatasets = [s["name"] for s in info.get("subdatasets") or []]
        return list(self._subdatasets)

    def checksum(self, bidx: int, window: Any = None) -> int:
        """GDAL's checksum of a band (`GDALChecksumImage`).

        Args:
            bidx: The band.
            window: The window, or None for the whole band.

        Returns:
            int: The checksum.
        """
        arr = np.asarray(self.read(bidx, window=window))  # type: ignore[attr-defined]
        if arr.dtype.kind == "f":
            x = arr.astype(np.float64)
            with np.errstate(invalid="ignore"):
                v = np.clip(np.floor(x + 0.5), -2147483647, 2147483647)
            v = np.where(np.isfinite(x), v, -2147483648).astype(np.int64)
        else:
            v = arr.astype(np.int64)
        primes = np.array([7, 11, 13, 17, 19, 23, 29, 31, 37, 41, 43], dtype=np.int64)
        flat = v.ravel()
        total = int(np.fmod(flat, primes[np.arange(flat.size) % 11]).sum())
        return total % 65536


def _absolute_name(name: str) -> str:
    """A dataset's name with the relative path of a local file made absolute.

    Args:
        name: The name: a path, with or without `file://`, or a `zip://` archive member;
            other names are returned as they are.

    Returns:
        str: The name.
    """
    if name.startswith("zip://"):
        archive, bang, member = name[len("zip://") :].partition("!")
        return "zip://" + _absolute_name(archive) + bang + member
    scheme = "file://" if name.startswith("file://") else ""
    path = name.removeprefix(scheme)
    if "://" in path or not os.path.exists(path):
        return name
    return scheme + os.path.abspath(path)


def _reopen(path: str, driver: Any, overview_level: Any) -> DatasetReader:
    """Opens a dataset that was pickled (see `DatasetReader.__reduce__`).

    Args:
        path: The path.
        driver: The driver, or the drivers, it was opened with.
        overview_level: The `overview_level` it was opened with.

    Returns:
        DatasetReader: The dataset.
    """
    return DatasetReader(path, driver, overview_level=overview_level)


class DatasetReader(DatasetBase):
    """A dataset opened for reading."""

    _from_memory_file: bool = False
    _open_cwd: str | None = None

    def __init__(self, path: Any, driver: Any = None, **kwargs: Any) -> None:
        """Opens a dataset for reading.

        Args:
            path: A path, URL, `s3://` object or GDAL `/vsicurl/` path.
            driver: A driver name or a list of names: the only drivers allowed to open the
                dataset, as rasterio passes them to `GDALOpenEx`. terrio otherwise detects the
                format.
            **kwargs: Open options: `overview_level` (GDAL's `OVERVIEW_LEVEL`) opens an
                overview as the dataset; the others are unused.

        Raises:
            RasterioIOError: If the dataset cannot be opened, or the drivers would not open it.
        """
        super().__init__()
        self.name = os.fspath(path) if not isinstance(path, str) else path
        with contextlib.suppress(OSError):
            self._open_cwd = os.getcwd()
        absolute = _absolute_name(self.name)
        self.mode = "r"
        self._path = _terrio_path(self.name)
        saved_driver: str | tuple[str, ...] | None = (
            driver if driver is None or isinstance(driver, str) else tuple(str(d) for d in driver)
        )
        _check_driver(self._path, self.name, saved_driver)
        raster: _terrio.Raster | _OverviewRaster
        try:
            raster = _terrio.open_raster(self._path, lazy=True)
        except (ResourceLimitError, CancelledError):
            raise
        except Exception as err:
            raise _to_error(err, self.name) from err
        level = kwargs.get("overview_level")
        if level is not None:
            raster = _OverviewRaster.open(raster, level, self.name)
        self._load(raster)
        saved_level = raster._level if isinstance(raster, _OverviewRaster) else None
        self._reopen_args = (absolute, saved_driver, saved_level)

    def __reduce__(self) -> tuple[Any, ...]:
        """Pickles the dataset as its path and open options: unpickling opens it again.

        A process that gets the dataset, such as a worker of a PyTorch `DataLoader`, opens the file
        itself, with its own `Env`: the options and credentials of an `Env` are not pickled. The
        relative path of a local file (plain, `file://`, or a `zip://` archive) is pickled as its
        absolute path; relative paths inside other compound names (such as GDAL subdataset
        selectors or `/vsizip/` paths) stay as given.

        Returns:
            tuple[Any, ...]: The function that opens the dataset, and its arguments.

        Raises:
            TypeError: If the dataset is not a file opened for reading: a `WarpedVRT`, a dataset
                being written, or one opened from a `MemoryFile` or a file object.
            RasterioIOError: If the dataset is closed.
        """
        if type(self) is not DatasetReader or self._from_memory_file:
            kind = "a dataset in memory" if self._from_memory_file else f"a {type(self).__name__}"
            raise TypeError(f"{kind} cannot be pickled: open it in the process that uses it")
        self._check_open()
        return _reopen, self._reopen_args

    def _repr_png_(self) -> bytes | None:
        """The dataset as a PNG of up to 512 pixels a side, which notebooks display.

        Returns:
            bytes | None: The PNG, or None when the dataset is closed, cannot be drawn, or was
                opened at an overview level (`overview_level`), so that the notebook falls back
                to the text form.
        """
        raster = getattr(self, "_raster", None)
        if self.closed or not isinstance(raster, _terrio.Raster):
            return None
        try:
            return _terrio.render(raster, max_size=512)
        except Exception:
            # A notebook shows the text form instead; the reason is kept for whoever looks.
            logging.getLogger(__name__).debug("cannot draw %s", _redact(self.name), exc_info=True)
            return None

    def _load(self, raster: Any) -> None:
        """Takes the dataset's properties from a terrio raster.

        Args:
            raster: The `terrio.Raster`.
        """
        self._raster = raster
        self.driver = raster.driver
        self.width = raster.width
        self.height = raster.height
        self._count = raster.count
        self._dtype = raster.dtype
        sample_type = getattr(raster, "data_type", None)
        self._complex_sample = (
            sample_type if sample_type in {"CInt16", "CInt32", "CFloat32", "CFloat64"} else None
        )
        self._complex_int = sample_type == "CInt16"
        self._nodata = raster.nodata
        crs_wkt = raster.crs_wkt
        self._crs_or_lookup = _FileCrs(raster.crs, crs_wkt, self.driver)
        self._transform = Affine.from_gdal(*raster.transform)
        self._overview_sizes = list(raster.overviews)
        self._describe = None
        tiff = None
        if self.driver == "GTiff":
            tiff = _tiff.open_structure(self._path, raster, crs_wkt)
        if tiff is None:
            structure = _tiff.default_structure(raster)
        else:
            structure, self._describe = tiff
        if _sidecars_allowed(self._path) and os.path.isfile(self._path + ".aux.xml"):
            # Over what the file says.
            if self._describe is not None:
                self._describe()
                self._describe = None
            _tiff.apply_pam(structure, self._path)
        # A per-dataset mask, internal or in a `.msk` sidecar (read by the raster, when the file
        # has no internal one).
        structure.mask_in_sidecar = bool(raster.has_mask) and not structure.has_mask
        # Native discovery is authoritative for full-resolution TIFFs too: inferred tags
        # must not advertise a mask the native reader cannot actually read.
        structure.has_mask = bool(raster.has_mask)
        # Bands a PAM sidecar doesn't list keep the file's own nodata, not band 1's PAM value.
        file_nodata = self._nodata
        if structure.nodata_override is not None:
            self._nodata = structure.nodata_override
        if len(structure.band_nodata) > 0:
            vals = [structure.band_nodata.get(b, file_nodata) for b in range(self._count)]
            if len(set(map(repr, vals))) > 1:
                self._nodatavals = vals
        self._structure = structure
        self._load_gcps_rpcs(structure)
        # terrio's geotransform for rasters without georeferencing is (0, 1, 0, height, 0, -1),
        # which GDAL reports as the identity. `has_transform` reports whether the raster has a
        # geotransform of its own, so a real (1, 0, 0, 0, -1, height) is kept as GDAL keeps it.
        if not raster.has_transform:
            self._transform = Affine.identity()
            self._georeferenced = False

    def _load_gcps_rpcs(self, structure: _tiff.Structure) -> None:
        """Takes the GCPs and RPCs of a structure (or of RPC sidecars).

        Args:
            structure: The dataset's structure.
        """
        if structure.gcps:
            from terrio.rio.control import GroundControlPoint

            self._gcps = [
                GroundControlPoint(row=line, col=pixel, x=x, y=y, z=z, id=str(i + 1), info="")
                for i, (pixel, line, x, y, z) in enumerate(structure.gcps)
            ]
            # GDAL reports the CRS as the GCPs' and the dataset as not georeferenced.
            self._gcp_crs_or_lookup = self._crs_or_lookup
            self._crs_or_lookup = None
        if structure.rpc_tag is not None:
            from terrio.rio.rpc import RPC

            self._rpcs = RPC.from_tiff_tag(structure.rpc_tag)
        elif _sidecars_allowed(self._path) and os.path.isfile(self._path):
            stem = os.path.splitext(self._path)[0]
            for side in (stem + "_rpc.txt", stem + "_RPC.TXT", stem + ".RPB", stem + ".rpb"):
                if not os.path.isfile(side):
                    continue
                from terrio.rio.rpc import RPC, read_rpc_file

                items = read_rpc_file(side)
                if items:
                    self._rpcs = RPC.from_gdal(items)
                    break

    def close(self) -> None:
        """Closes the dataset, releasing the file."""
        if not self._closed:
            self._raster = None
        super().close()

    # Reading.

    def _read_level(
        self,
        bands: Sequence[int],
        window: tuple[int, int, int, int],
        level: int | None,
        *,
        out_dtype: Any = None,
    ) -> np.ndarray:
        """Reads an integer window of a level.

        Args:
            bands: The bands, from 1.
            window: `(x, y, w, h)`.
            level: None for full resolution, else an overview index.
            out_dtype: An optional core output type, before component precision is lost.

        Returns:
            numpy.ndarray: `(bands, h, w)`.

        Raises:
            RasterioIOError: If the read fails.
        """
        self._check_open()
        _check_cancelled()
        try:
            options = {"out_dtype": out_dtype} if out_dtype is not None else {}
            return np.asarray(
                self._raster.read(list(bands), window=window, overview=level, **options)
            )
        except (ResourceLimitError, CancelledError):
            raise
        except Exception as err:
            raise RasterioIOError(f"Read failed: {err}") from err

    def _exact_complex_read(self) -> bool:
        """Whether native reads can retain Int32 components before conversion to complex64.

        Inherited native readers qualify. VRTs compute pixels in their own working type,
        so overriding `_read_level` must not be bypassed to read the underlying raster.
        Writers use `_buffer_dtype` instead: their pixels already live in a typed buffer.
        Use the type cached at open so this check never borrows a native handle during
        another thread's read.
        """
        return (
            type(self)._read_level is DatasetReader._read_level
            and getattr(self, "_complex_sample", None) == "CInt32"
        )

    def _read_for_copy(self, window: Any = None) -> np.ndarray:
        """Read integer-complex copies before conversion to complex64 rounds Int32 values."""
        if self._exact_complex_read():
            self._check_open()
            region = (
                None
                if window is None
                else tuple(
                    int(v) for v in (window.col_off, window.row_off, window.width, window.height)
                )
            )
            height, width = (self.height, self.width) if region is None else (region[3], region[2])
            _check_buffer(self.count, height, width, 16)
            try:
                return np.asarray(self._raster.read(None, window=region, out_dtype="complex128"))
            except (ResourceLimitError, CancelledError):
                raise
            except Exception as err:
                raise RasterioIOError(f"Read failed: {err}") from err
        return self.read(window=window)

    def _sample_level(
        self, bands: Sequence[int], cols: np.ndarray, rows: np.ndarray, level: int | None
    ) -> np.ndarray | None:
        """Reads the pixels at `cols` of `rows` of a level from the blocks holding them alone.

        As GDAL's nearest-neighbour decimation reads them.

        Args:
            bands: The bands, from 1.
            cols: The column of each output column.
            rows: The row of each output row.
            level: None for full resolution, else an overview index.

        Returns:
            numpy.ndarray | None: `(bands, len(rows), len(cols))`, or None when the format reads
            the window spanning the pixels instead.

        Raises:
            RasterioIOError: If the read fails.
        """
        self._check_open()
        _check_cancelled()
        try:
            got = self._raster.read_sampled(
                list(bands), cols.tolist(), rows.tolist(), overview=level
            )
        except (ResourceLimitError, CancelledError):
            raise
        except Exception as err:
            raise RasterioIOError(f"Read failed: {err}") from err
        return None if got is None else np.asarray(got)

    def _readable(self) -> None:
        """Raises when the dataset cannot be read.

        Raises:
            UnsupportedOperation: In `w` mode.
        """
        self._check_open()
        if self.mode == "w":
            raise UnsupportedOperation("not readable")

    def _io(
        self,
        indexes: Sequence[int],
        window: Window | None,
        buf: tuple[int, int],
        resampling: Resampling,
        *,
        out_dtype: Any = None,
    ) -> np.ndarray:
        """Reads bands of a window (inside the raster) into a buffer.

        Args:
            indexes: The bands.
            window: The window, or None for the whole raster.
            buf: The output `(height, width)`.
            resampling: The resampling method.
            out_dtype: A wider core read type when exact integer-complex output is requested.

        Returns:
            numpy.ndarray: `(bands, height, width)` in the dataset's data type.
        """
        resampling = Resampling(resampling)
        if resampling != Resampling.rms and resampling > 7:
            from terrio.rio.errors import ResamplingAlgorithmError

            raise ResamplingAlgorithmError(
                f"{resampling!r} can be used for warp operations but not for reads and writes"
            )
        kernels = (
            Resampling.bilinear,
            Resampling.cubic,
            Resampling.cubic_spline,
            Resampling.lanczos,
        )
        if resampling in kernels and self._read_structure.colormap is not None:
            # GDAL falls back to nearest neighbour on paletted bands.
            resampling = Resampling.nearest
        if window is None:
            fw: tuple[float, float, float, float] = (0, 0, self.width, self.height)
        else:
            fw = (window.col_off, window.row_off, window.width, window.height)
        if buf[0] <= 0 or buf[1] <= 0:
            return np.zeros((len(indexes), max(buf[0], 0), max(buf[1], 0)), self._dtype)
        _check_buffer(len(indexes), buf[0], buf[1], np.dtype(self._dtype).itemsize)
        if fw[2] <= 0 or fw[3] <= 0:
            return np.zeros((len(indexes), buf[0], buf[1]), self._dtype)
        core = self._core_resampled(fw, buf, resampling)
        if core is not None:
            try:
                return np.asarray(self._raster.read_resampled(band=list(indexes), **core))
            except (ResourceLimitError, CancelledError):
                raise
            except Exception as err:
                raise RasterioIOError(f"Read failed: {err}") from err
        read_level = (
            partial(self._read_level, out_dtype=out_dtype)
            if out_dtype is not None
            else self._read_level
        )
        nodata = self.nodatavals[0] if self._count else None
        if resampling == Resampling.nearest:
            return raster_io(
                read_level,
                indexes,
                (self.width, self.height),
                self._overview_sizes,
                fw,
                buf,
                int(resampling),
                nodata,
                sample=self._sample_level
                if type(self)._read_level is DatasetReader._read_level
                else None,
            )
        # GDAL resamples the first bands that share a mask (or are all valid) at once, through
        # the dataset, and the others band by band.
        flags = self._mask_flags()
        shared = 0
        for i, b in enumerate(indexes):
            f = flags[b - 1]
            if f == MaskFlags.nodata.value or self._read_structure.colormap is not None:
                break
            first = flags[indexes[0] - 1]
            if i and not (
                (first == f == MaskFlags.all_valid.value)
                or (first == f and f != MaskFlags.all_valid.value)
            ):
                break
            shared += 1
        groups = [(list(indexes[:shared]), True), (list(indexes[shared:]), False)]
        parts = [
            raster_io(
                read_level,
                group,
                (self.width, self.height),
                self._overview_sizes,
                fw,
                buf,
                int(resampling),
                nodata,
                masks=self._mask_reader(),
                block_width=self.block_shapes[0][1] if self._count else None,
                dataset=whole,
            )
            for group, whole in groups
            if group
        ]
        return parts[0] if len(parts) == 1 else np.concatenate(parts)

    def _core_resampled(
        self,
        window: tuple[float, float, float, float],
        buf: tuple[int, int],
        resampling: Resampling,
    ) -> dict[str, Any] | None:
        """The arguments of the core's resampled read (`Raster.read_resampled`), when it reads.

        The core reads a window into a buffer of another size as GDAL's `RasterIO` does, from
        the overview it would choose, with GDAL's mask bands. Plain reads (a window of the
        buffer's size), datasets read otherwise (opened at an overview level, written in memory,
        or through subclasses), nodata values a PAM sidecar sets, complex bands, and Gaussian
        resampling are read by `raster_io`. Palette Average and RMS also use the core.

        Args:
            window: `(x_off, y_off, x_size, y_size)` in full-resolution pixels.
            buf: The output `(height, width)`.
            resampling: The resampling method.

        Returns:
            dict | None: The keyword arguments of the read but the bands, or None.
        """
        method = _CORE_RESAMPLING.get(int(resampling))
        _, _, w, h = window
        if (
            method is None
            # A window of the buffer's size at whole pixels is a plain read (`raster_io` reads it).
            or ((w, h) == (buf[1], buf[0]) and all(float(v).is_integer() for v in window))
            # A dataset opened at an overview level (`_OverviewRaster`) is read by `raster_io`.
            or not isinstance(getattr(self, "_raster", None), _terrio.Raster)
            # Subclasses overriding how levels, samples or masks are read keep their hooks.
            or type(self)._read_level is not DatasetReader._read_level
            or type(self)._sample_level is not DatasetReader._sample_level
            or type(self)._mask_reader is not DatasetReader._mask_reader
            or type(self)._mask_flags is not DatasetReader._mask_flags
            or (
                self._read_structure.colormap is not None
                and resampling not in (Resampling.average, Resampling.rms)
            )
            or np.dtype(self._dtype).kind == "c"
            # The core masks the raster's own nodata value: a PAM sidecar's is not its.
            or self._nodatavals is not None
            or repr(self._nodata) != repr(self._raster.nodata)
        ):
            return None
        return {
            "size": (buf[1], buf[0]),
            "window": tuple(float(v) for v in window),
            "resampling": method,
        }

    def _mask_reader(self) -> Any:
        """Reads the GDAL mask bands of bands over a window of a level, for resampled reads.

        Returns:
            Callable: `(bands, (x, y, w, h), level)` to uint8 `(bands, h, w)` (0 for invalid
            pixels, or the alpha band's values), or None when the masks are the bands' nodata
            masks or all valid.
        """
        flags = self._mask_flags()
        alpha = self._mask_alpha()
        raster = self._raster

        def read(bands: Sequence[int], w: tuple[int, int, int, int], level: int | None) -> Any:
            explicit = MaskFlags.per_dataset.value
            if not any(flags[b - 1] & explicit for b in bands):
                return None
            out = np.full((len(bands), w[3], w[2]), 255, np.uint8)
            for k, b in enumerate(bands):
                f = flags[b - 1]
                if f & MaskFlags.alpha.value and alpha is not None:
                    out[k] = _alpha_mask(self._read_level([alpha], w, level)[0])
                elif f & explicit:
                    m = raster.read_mask(window=w, overview=level)
                    if m is not None:
                        out[k] = np.asarray(m)
                elif f & MaskFlags.nodata.value:
                    vals = self._read_level([b], w, level)[0]
                    _mask_nodata(out[k], vals, self.nodatavals[b - 1])  # type: ignore[arg-type]
            return out

        return read

    def _masks_from(
        self,
        indexes: Sequence[int],
        data: np.ndarray | None,
        window: Window | None,
        buf: Any,
        resampling: Resampling = Resampling.nearest,
    ) -> np.ndarray:
        """The masks (0 or 255) of bands, from their pixels.

        Args:
            indexes: The bands.
            data: The bands' pixels, or None to read them.
            window: The window.
            buf: The output `(height, width)`.
            resampling: The resampling of the read, which GDAL reads mask bands with too.

        Returns:
            numpy.ndarray: The masks, uint8.
        """
        flags = self._mask_flags()
        _check_buffer(len(indexes), buf[0], buf[1], 1)
        out = np.full((len(indexes), buf[0], buf[1]), 255, np.uint8)
        alpha = self._mask_alpha()
        for k, b in enumerate(indexes):
            f = flags[b - 1]
            if f & MaskFlags.nodata.value:
                vals = data[k] if data is not None else self._io([b], window, buf, resampling)[0]
                nd = self.nodatavals[b - 1]
                assert nd is not None
                _mask_nodata(out[k], vals, nd)
            elif f & MaskFlags.alpha.value and alpha is not None:
                out[k] = _alpha_mask(self._io([alpha], window, buf, resampling)[0])
            elif f & MaskFlags.per_dataset.value and self._read_structure.has_mask:
                out[k] = self._internal_mask(window, buf, resampling)
        return out

    def _internal_mask(
        self, window: Window | None, buf: Any, resampling: Resampling = Resampling.nearest
    ) -> np.ndarray:
        """Reads the internal (per-dataset) mask of a GeoTIFF into a buffer.

        Args:
            window: The window, or None for the whole raster.
            buf: The output `(height, width)`.
            resampling: The resampling (GDAL resamples the mask band, which is all valid, as it
                resamples pixels: values between 0 and 255 count as valid).

        Returns:
            numpy.ndarray: The mask, 0 or 255 (or between, resampled).

        Raises:
            RasterioIOError: If the mask cannot be read.
        """
        raster = self._raster

        def read(bands: Sequence[int], w: tuple[int, int, int, int], level: int | None) -> Any:
            # A mask that fails to read raises as pixels that fail to read do (`_read_level`).
            try:
                m = raster.read_mask(window=w, overview=level)
            except (ResourceLimitError, CancelledError):
                raise
            except Exception as err:
                raise RasterioIOError(f"Read failed: {err}") from err
            if m is None:
                return np.full((1, w[3], w[2]), 255, np.uint8)
            return np.asarray(m)[np.newaxis]

        fw: tuple[float, float, float, float] = (
            (0, 0, self.width, self.height)
            if window is None
            else (window.col_off, window.row_off, window.width, window.height)
        )
        core = self._core_resampled(fw, buf, Resampling(resampling))
        if core is not None and buf[0] > 0 and buf[1] > 0 and fw[2] > 0 and fw[3] > 0:
            # The per-dataset mask is every band's mask band: band 1's, from its own overviews.
            try:
                return np.asarray(raster.read_resampled_masks(band=1, **core))
            except (ResourceLimitError, CancelledError):
                raise
            except Exception as err:
                raise RasterioIOError(f"Read failed: {err}") from err
        out: np.ndarray = np.asarray(
            raster_io(
                read,
                [1],
                (self.width, self.height),
                self._overview_sizes,
                fw,
                buf,
                int(resampling),
                None,
                block_width=self.block_shapes[0][1] if self._count else None,
            )
        )[0]
        return out

    def _prepare(
        self, indexes: Any, window: Any, boundless: bool
    ) -> tuple[list[int], bool, Window | None, tuple[int, int]]:
        """Normalizes the band and window arguments of a read.

        Args:
            indexes: None, an int or a sequence of ints.
            window: None, a `Window` or ranges.
            boundless: Whether the window may extend past the raster.

        Returns:
            tuple: The bands, whether to return 2-D arrays, the window and its shape.

        Raises:
            ValueError: If no band is asked for.
            IndexError: If a band does not exist.
        """
        return2d = False
        if indexes is None:
            idx = list(self.indexes)
        elif isinstance(indexes, (int, np.integer)):
            idx = [int(indexes)]
            return2d = True
        else:
            idx = [int(i) for i in indexes]
        if not idx:
            raise ValueError("No indexes to read")
        for b in idx:
            if b not in self.indexes:
                raise IndexError(f"band index {b} out of range (not in {self.indexes})")
        win: Window | None = None
        shape = (self.height, self.width)
        if window:
            if isinstance(window, tuple):
                window = Window.from_slices(
                    window[0], window[1], height=self.height, width=self.width, boundless=boundless
                )
            win = (
                window if isinstance(window, Window) else evaluate(window, self.height, self.width)
            )
            if not boundless:
                win = win.crop(self.height, self.width)
            r = win.round_lengths()
            shape = (int(r.height), int(r.width))
        return idx, return2d, win, shape

    def read(
        self,
        indexes: Any = None,
        out: np.ndarray | None = None,
        window: Any = None,
        masked: bool = False,
        out_shape: Any = None,
        boundless: bool = False,
        resampling: Resampling = Resampling.nearest,
        fill_value: Any = None,
        out_dtype: Any = None,
    ) -> Any:
        """Reads bands into an array.

        Args:
            indexes: A band (1-based int, giving a 2-D array), a sequence of bands, or None for
                all bands.
            out: An array to read into.
            window: The pixels to read: a `Window` (possibly fractional) or ranges.
            masked: Return a masked array, masking nodata (or alpha) pixels.
            out_shape: The output shape `(rows, cols)` or `(bands, rows, cols)`: pixels are
                resampled (through overviews when decimating, as GDAL does).
            boundless: Let the window extend past the raster; pixels outside are filled.
            resampling: The resampling method when the output shape differs.
            fill_value: The value of pixels outside the raster (boundless reads) or masked.
            out_dtype: Convert pixels to this data type, as GDAL converts them.

        Returns:
            numpy.ndarray | numpy.ma.MaskedArray: `(bands, rows, cols)`, or `(rows, cols)` for a
            single band index.

        Raises:
            ValueError: If `out` and `out_shape` are both given, or `out` has the wrong shape.
            ResourceLimitError: If the requested read exceeds a resource limit or the memory
                the process can use, before its output buffer is allocated.
            RasterioIOError: If the read otherwise fails.
        """
        self._readable()
        _check_cancelled()
        idx, return2d, win, win_shape = self._prepare(indexes, window, boundless)
        if return2d and out is not None and out.ndim == 2:
            out = out[np.newaxis]
        dtype = _getnpdtype(out_dtype if out_dtype is not None else self._dtype)
        if out is not None and out_shape is not None:
            raise ValueError("out and out_shape are exclusive")
        if out is not None:
            if out.shape[0] != len(idx):
                raise ValueError(
                    f"'out' shape {out.shape} does not match window shape {(len(idx),) + win_shape}"
                )
            buf = (out.shape[-2], out.shape[-1])
            dtype = out.dtype
        elif out_shape is not None:
            buf = (int(out_shape[-2]), int(out_shape[-1]))
        else:
            buf = win_shape
        # Preserve components for wide real/complex outputs before their final conversion.
        precise = self._exact_complex_read() and (
            (dtype.kind in "iu" and dtype.itemsize >= 4)
            or (dtype.kind == "f" and dtype.itemsize >= 8)
            or (dtype.kind == "c" and dtype.itemsize >= 16)
        )
        read_options = {"out_dtype": "complex128"} if precise else {}
        _check_buffer(
            len(idx),
            max(buf[0], 0),
            max(buf[1], 0),
            max(np.dtype(dtype).itemsize, 16 if precise else 0),
        )
        nodatavals = [self.nodatavals[b - 1] for b in idx]
        fill = None if not nodatavals else nodatavals[-1]
        if fill is not None and not np.isnan(fill):
            kind = np.dtype(self._dtype).kind
            lim: Any = np.iinfo(self._dtype) if kind in "iu" else np.finfo(self._dtype)
            fill = min(max(fill, lim.min), lim.max)
            nodatavals = [
                None if v is None else (v if np.isnan(v) else min(max(v, lim.min), lim.max))
                for v in nodatavals
            ]

        if not boundless or win is None:
            data = self._io(idx, win, buf, resampling, **read_options)
            arr = gdal_cast(data, dtype)
            if masked or fill_value is not None:
                if all(f == MaskFlags.all_valid.value for f in self._mask_flags()):
                    mask: Any = np.ma.nomask
                else:
                    mask = ~self._masks_from(idx, data, win, buf, resampling).astype(bool)
                kwds: dict[str, Any] = {"mask": mask}
                if fill_value is not None:
                    kwds["fill_value"] = fill_value
                elif len(set(nodatavals)) == 1 and nodatavals[0] is not None:
                    kwds["fill_value"] = nodatavals[0]
                result: Any = np.ma.array(arr, **kwds)
                if not masked:
                    result = result.filled(fill_value)
            else:
                result = arr
        elif (
            getattr(self, "_raster", None) is not None
            and type(self)._read_level is DatasetReader._read_level
        ):
            # rasterio's boundless read: a VRT read through GDAL (see `_boundless`).
            from terrio.rio._boundless import boundless_read

            data, invalid = boundless_read(
                self,
                idx,
                win,
                buf,
                int(Resampling(resampling)),
                fill_value,
                fill,
                masked,
                out_dtype="complex128" if precise else None,
            )
            result = gdal_cast(data, dtype)
            if masked:
                kwds = {"mask": invalid}
                if fill_value is not None:
                    kwds["fill_value"] = fill_value
                elif len(set(nodatavals)) == 1 and nodatavals[0] is not None:
                    kwds["fill_value"] = nodatavals[0]
                result = np.ma.array(result, **kwds)
        else:
            background = fill_value if fill_value is not None else fill
            data, inside = self._boundless(
                idx,
                win,
                buf,
                resampling,
                background,
                out_dtype="complex128"
                if dtype.name == "complex128"
                or getattr(self, "_buffer_dtype", None) == "complex128"
                else None,
            )
            arr = gdal_cast(data, dtype)
            result = arr
            if masked:
                valid = inside.copy()
                flags = self._mask_flags()
                if all(f & MaskFlags.nodata.value for f in flags) and background is not None:
                    # rasterio reads through a VRT whose nodata is the (clamped) fill value.
                    if np.isnan(background):
                        valid &= ~np.isnan(data)
                    else:
                        valid &= data != np.array(background).astype(data.dtype)
                elif not all(f == MaskFlags.all_valid.value for f in flags):
                    valid &= self._masks_from(idx, data, None, buf).astype(bool)
                kwds = {"mask": ~valid}
                if fill_value is not None:
                    kwds["fill_value"] = fill_value
                elif len(set(nodatavals)) == 1 and nodatavals[0] is not None:
                    kwds["fill_value"] = nodatavals[0]
                result = np.ma.array(arr, **kwds)
        self._before_publish_read()
        if out is not None and not isinstance(result, np.ma.MaskedArray):
            out[...] = result
            result = out
        if return2d:
            result = result[0]
        return result

    def _before_publish_read(self) -> None:
        """Checks cancellation right before copying into `out` or returning from `read`."""
        _check_cancelled()

    def _boundless(
        self,
        idx: list[int],
        win: Window,
        buf: tuple[int, int],
        resampling: Resampling,
        background: Any,
        *,
        out_dtype: Any = None,
    ) -> tuple[np.ndarray, np.ndarray]:
        """Reads a window that may extend past the raster.

        Args:
            idx: The bands.
            win: The window.
            buf: The output `(height, width)`.
            resampling: The resampling method.
            background: The value of pixels outside the raster (None for 0).
            out_dtype: A wider complex buffer type when requested.

        Returns:
            tuple: The pixels `(bands, h, w)` and where they are inside the raster.
        """
        bh, bw = buf
        _check_buffer(len(idx), bh, bw, np.dtype(self._dtype).itemsize)
        _check_buffer(1, 1, bw, 8)
        _check_buffer(1, 1, bh, 8)
        sx, sy = win.width / bw if bw else 1.0, win.height / bh if bh else 1.0
        # Output pixels whose centres fall inside the raster.
        cx = win.col_off + (np.arange(bw) + 0.5) * sx
        cy = win.row_off + (np.arange(bh) + 0.5) * sy
        inx = (cx >= 0) & (cx < self.width)
        iny = (cy >= 0) & (cy < self.height)
        out = np.full(
            (len(idx), bh, bw),
            background if background is not None else 0,
            out_dtype if out_dtype is not None else self._dtype,
        )
        inside = np.zeros((len(idx), bh, bw), bool)
        if inx.any() and iny.any():
            c0, c1 = int(np.argmax(inx)), int(len(inx) - np.argmax(inx[::-1]))
            r0, r1 = int(np.argmax(iny)), int(len(iny) - np.argmax(iny[::-1]))
            sub = Window(
                win.col_off + c0 * sx, win.row_off + r0 * sy, (c1 - c0) * sx, (r1 - r0) * sy
            ).crop(self.height, self.width)
            part = self._io(idx, sub, (r1 - r0, c1 - c0), resampling, out_dtype=out_dtype)
            out[:, r0:r1, c0:c1] = part
            inside[:, r0:r1, c0:c1] = True
        return out, inside

    def read_masks(
        self,
        indexes: Any = None,
        out: np.ndarray | None = None,
        out_shape: Any = None,
        window: Any = None,
        boundless: bool = False,
        resampling: Resampling = Resampling.nearest,
    ) -> np.ndarray:
        """Reads band masks: 0 where pixels are invalid, 255 where valid.

        Args:
            indexes: A band, a sequence of bands, or None for all.
            out: An array to read into (uint8).
            out_shape: The output shape.
            window: The window.
            boundless: Let the window extend past the raster (outside is invalid).
            resampling: The resampling method.

        Returns:
            numpy.ndarray: The masks, uint8.

        Raises:
            ValueError: If `out` and `out_shape` are both given or do not fit.
            RasterioIOError: If a mask, or the pixels it is computed from, cannot be read.
        """
        self._readable()
        _check_cancelled()
        idx, return2d, win, win_shape = self._prepare(indexes, window, boundless)
        if return2d and out is not None and out.ndim == 2:
            out = out[np.newaxis]
        if out is not None and out_shape is not None:
            raise ValueError("out and out_shape are exclusive")
        if out is not None:
            if out.dtype != np.uint8:
                raise ValueError(f"the out array's dtype '{out.dtype}' does not match 'uint8'")
            buf = (out.shape[-2], out.shape[-1])
        elif out_shape is not None:
            buf = (int(out_shape[-2]), int(out_shape[-1]))
        else:
            buf = win_shape
        if not boundless or win is None:
            masks = self._masks_from(idx, None, win, buf, resampling)
        else:
            data, inside = self._boundless(idx, win, buf, resampling, None)
            masks = self._masks_from(idx, data, None, buf)
            masks[~inside] = 0
        if out is not None:
            out[...] = masks
            masks = out
        return masks[0] if return2d else masks

    def dataset_mask(
        self,
        out: np.ndarray | None = None,
        out_shape: Any = None,
        window: Any = None,
        boundless: bool = False,
        resampling: Resampling = Resampling.nearest,
    ) -> np.ndarray:
        """The dataset's validity mask: 255 where any band is valid.

        Args:
            out: An array to read into.
            out_shape: The output shape.
            window: The window.
            boundless: Let the window extend past the raster.
            resampling: The resampling method.

        Returns:
            numpy.ndarray: The 2-D mask, uint8.

        Raises:
            RasterioIOError: If the mask, or the pixels it is computed from, cannot be read.
        """
        kwargs: dict[str, Any] = {
            "out": out,
            "out_shape": out_shape,
            "window": window,
            "boundless": boundless,
            "resampling": resampling,
        }
        if MaskFlags.per_dataset in self.mask_flag_enums[0]:
            return self.read_masks(1, **kwargs)
        if self.count == 4 and self.colorinterp[0] == ColorInterp.red:
            return self.read_masks(4, **kwargs)
        if out is not None:
            kwargs.pop("out")
            kwargs["out_shape"] = (self.count, out.shape[-2], out.shape[-1])
            out[...] = np.logical_or.reduce(self.read_masks(**kwargs)) * np.uint8(255)
            return out
        if out_shape is not None:
            kwargs["out_shape"] = (self.count, out_shape[-2], out_shape[-1])
        mask: np.ndarray = np.logical_or.reduce(self.read_masks(**kwargs)) * np.uint8(255)
        return mask

    def sample(self, xy: Any, indexes: Any = None, masked: bool = False) -> Iterator[np.ndarray]:
        """Samples the bands at points.

        Args:
            xy: An iterable of `(x, y)` points in the dataset's CRS.
            indexes: A band, a sequence of bands, or None for all.
            masked: Return masked arrays.

        Returns:
            iterator: One array of band values per point.
        """
        from terrio.rio.sample import sample_gen

        return sample_gen(self, xy, indexes=indexes, masked=masked)

    def statistics(self, bidx: int, approx: bool = False, clear_cache: bool = False) -> Any:
        """Statistics of a band's valid pixels.

        Args:
            bidx: The band.
            approx: Unused: statistics are exact.
            clear_cache: Unused.

        Returns:
            Statistics: `min`, `max`, `mean` and `std`.
        """
        return self.stats(indexes=[bidx])[0]

    def stats(self, *, indexes: Any = None, approx: bool = False) -> list[Any]:
        """Statistics of bands' valid pixels.

        Args:
            indexes: A band, a sequence of bands, or None for all.
            approx: Unused: statistics are exact.

        Returns:
            list: One `Statistics` per band.
        """
        if isinstance(indexes, int):
            indexes = [indexes]
        out = []
        for b in indexes or self.indexes:
            a = self.read(b, masked=True).astype("float64")
            vals = a.compressed()
            if vals.dtype.kind == "f":
                vals = vals[~np.isnan(vals)]
            out.append(
                Statistics(
                    float(vals.min()), float(vals.max()), float(vals.mean()), float(vals.std())
                )
            )
        return out


# The functions `DatasetReader` reads a window of a level and reads bands with, as defined above.
# `WarpedVRT` and `reproject` read and warp a dataset's window in Rust only when the dataset reads
# through these very functions, not through a replacement on a class or on the dataset.
_READER_READ_LEVEL = DatasetReader._read_level
_READER_READ = DatasetReader.read


class Statistics:
    """Band statistics: minimum, maximum, mean and standard deviation."""

    def __init__(self, min: float, max: float, mean: float, std: float) -> None:
        """Creates the statistics.

        Args:
            min: The minimum.
            max: The maximum.
            mean: The mean.
            std: The population standard deviation.
        """
        self.min, self.max, self.mean, self.std = min, max, mean, std

    def __repr__(self) -> str:
        """The representation.

        Returns:
            str: `Statistics(min=..., max=..., mean=..., std=...)`.
        """
        return f"Statistics(min={self.min}, max={self.max}, mean={self.mean}, std={self.std})"


def _runs(flags: np.ndarray) -> list[tuple[int, int]]:
    """The runs of True values of a 1-D boolean array.

    Args:
        flags: The array.

    Returns:
        list: `(start, stop)` of each run.
    """
    edges = np.flatnonzero(np.diff(np.concatenate(([0], flags.astype(np.int8), [0]))))
    return list(zip(edges[::2].tolist(), edges[1::2].tolist(), strict=True))


def _rectangles(grid: np.ndarray) -> list[tuple[int, int, int, int]]:
    """The True cells of a 2-D boolean array, as rectangles.

    Consecutive rows that are True throughout make one rectangle; any other row, one per run.

    Args:
        grid: The array.

    Returns:
        list: `(first row, row after, first column, column after)` of each rectangle.
    """
    full = grid.all(axis=1)
    rects = [(r0, r1, 0, grid.shape[1]) for r0, r1 in _runs(full)]
    for r in np.flatnonzero(grid.any(axis=1) & ~full).tolist():
        rects += [(r, r + 1, c0, c1) for c0, c1 in _runs(grid[r])]
    return rects


# Win32 constants for NTFS sparse spill files (`_size_sparse_file_windows`).
# CTL_CODE(FILE_DEVICE_FILE_SYSTEM, 49, METHOD_BUFFERED, FILE_ANY_ACCESS)
_FSCTL_SET_SPARSE = 0x000900C4
_FILE_BEGIN = 0


def _size_sparse_file_windows(fd: int, size: int) -> bool:
    """Marks a Windows file handle sparse and sets its logical size without zero-filling.

    Returns True when the file was marked sparse and sized via `SetFilePointerEx` +
    `SetEndOfFile`, or False when `FSCTL_SET_SPARSE` is rejected by the volume so the
    caller can fall back to `os.ftruncate`.
    """
    if sys.platform != "win32":
        return False
    import msvcrt
    from ctypes import wintypes

    handle = wintypes.HANDLE(msvcrt.get_osfhandle(fd))
    kernel32 = ctypes.WinDLL("kernel32", use_last_error=True)

    device_io_control = kernel32.DeviceIoControl
    device_io_control.argtypes = [
        wintypes.HANDLE,
        wintypes.DWORD,
        wintypes.LPVOID,
        wintypes.DWORD,
        wintypes.LPVOID,
        wintypes.DWORD,
        ctypes.POINTER(wintypes.DWORD),
        wintypes.LPVOID,
    ]
    device_io_control.restype = wintypes.BOOL

    returned = wintypes.DWORD(0)
    if not device_io_control(
        handle,
        _FSCTL_SET_SPARSE,
        None,
        0,
        None,
        0,
        ctypes.byref(returned),
        None,
    ):
        err = ctypes.get_last_error()
        logging.getLogger(__name__).debug(
            "cannot mark spill file sparse (Win32 error %d); falling back to os.ftruncate",
            err,
        )
        return False

    set_file_pointer_ex = kernel32.SetFilePointerEx
    set_file_pointer_ex.argtypes = [
        wintypes.HANDLE,
        ctypes.c_int64,
        ctypes.POINTER(ctypes.c_int64),
        wintypes.DWORD,
    ]
    set_file_pointer_ex.restype = wintypes.BOOL

    set_end_of_file = kernel32.SetEndOfFile
    set_end_of_file.argtypes = [wintypes.HANDLE]
    set_end_of_file.restype = wintypes.BOOL

    if not set_file_pointer_ex(handle, size, None, _FILE_BEGIN):
        raise ctypes.WinError(ctypes.get_last_error())
    if not set_end_of_file(handle):
        raise ctypes.WinError(ctypes.get_last_error())
    if not set_file_pointer_ex(handle, 0, None, _FILE_BEGIN):
        raise ctypes.WinError(ctypes.get_last_error())
    return True


def _size_sparse_file(fd: int, size: int) -> None:
    """Sizes a newly created spill file without allocating disk blocks for holes.

    On POSIX, `os.ftruncate` extends the file sparsely. On Windows, `os.ftruncate`
    calls the CRT `_chsize_s`, which physically writes zero bytes across the whole
    range (taking minutes or exhausting disk on multi-gigabyte sparse rasters);
    marking the handle sparse with `FSCTL_SET_SPARSE` and sizing it via
    `SetFilePointerEx` + `SetEndOfFile` creates a metadata-only sparse file.
    """
    if sys.platform == "win32" and _size_sparse_file_windows(fd, size):
        return
    os.ftruncate(fd, size)


class _Spill:
    """An array of a writer in a temporary file mapped in memory, and the blocks written to it.

    The file is created beside the output, or in the temporary directory for a remote one, without
    a name (or unlinked as soon as it is created, where the system cannot create it so; on
    Windows, opened to be deleted once closed), so that it goes with the process however that
    ends. It is created at the array's size without being written, its pages allocated as pixels
    are written to them. The pixels of a block (of the output's blocks, per band) never written
    are `fill`, neither written to the file nor read from it.
    """

    def __init__(
        self,
        path: str,
        shape: tuple[int, int, int],
        dtype: Any,
        fill: Any,
        block: tuple[int, int],
    ) -> None:
        """Creates the file.

        Args:
            path: The output's path, beside which the file is created.
            shape: The array's shape, `(bands, rows, columns)`.
            dtype: Its data type.
            fill: The value of the pixels never written.
            block: The output's block shape, `(rows, columns)`.
        """
        directory: str | None = os.path.dirname(path) or "."
        prefix = os.path.basename(path) + ".terrio-"
        if _is_remote(path):
            # Where the file sent is written too. A URL's name can hold a token.
            config = _terrio.config_get
            directory = config("TERRIO_TMPDIR") or config("CPL_TMPDIR") or None
            prefix = "terrio-"
        self._file = tempfile.TemporaryFile(dir=directory, prefix=prefix, suffix=".tmp")
        try:
            _size_sparse_file(self._file.fileno(), int(np.prod(shape)) * np.dtype(dtype).itemsize)
            self.array: np.ndarray = np.memmap(self._file, dtype=dtype, mode="r+", shape=shape)
        except BaseException:
            self._file.close()
            raise
        with np.errstate(invalid="ignore"):
            self.fill = np.full((), fill, dtype)
        # The file reads as zero bytes where it was never written.
        self._zero = not any(self.fill.tobytes())
        self.block = (max(1, block[0]), max(1, block[1]))
        rows, cols = -(-shape[1] // self.block[0]), -(-shape[2] // self.block[1])
        self.written = np.zeros((shape[0], rows, cols), bool)

    def _blocks(self, y: int, x: int, h: int, w: int) -> tuple[slice, slice]:
        """The rows and columns of blocks a window touches.

        Args:
            y: The window's first row.
            x: Its first column.
            h: Its height.
            w: Its width.

        Returns:
            tuple: Two slices of block indices.
        """
        bh, bw = self.block
        return slice(y // bh, -(-(y + h) // bh)), slice(x // bw, -(-(x + w) // bw))

    def _bands(self, bands: list[int] | slice) -> list[int]:
        """Band indices, from a list or a slice of them.

        Args:
            bands: The bands, from 0.

        Returns:
            list: The bands, from 0.
        """
        return list(range(self.array.shape[0])[bands]) if isinstance(bands, slice) else bands

    def window(self, bands: list[int] | slice, y: int, x: int, h: int, w: int) -> np.ndarray:
        """Reads a window, as `array[bands, y : y + h, x : x + w]`, `fill` where never written.

        Args:
            bands: The bands, from 0.
            y: The window's first row.
            x: Its first column.
            h: Its height.
            w: Its width.

        Returns:
            numpy.ndarray: That of the array when every block it touches was written (a view
            for a slice of bands), else a new array, read from the file in the blocks written.
        """
        height, width = self.array.shape[1:]
        if min(y, x, h, w) < 0:
            # NumPy's slicing for a negative offset or size, at the cost of completing the file.
            # No caller passes one: reads crop their windows to the raster.
            self.complete()
            return self.array[bands, y : y + h, x : x + w]
        h, w = max(0, min(h, height - y)), max(0, min(w, width - x))
        rows, cols = self._blocks(y, x, h, w)
        if not h or not w or self.written[bands, rows, cols].all():
            return self.array[bands, y : y + h, x : x + w]
        indices = self._bands(bands)
        out = np.full((len(indices), h, w), self.fill, self.array.dtype)
        bh, bw = self.block
        for i, band in enumerate(indices):
            for r0, r1, c0, c1 in _rectangles(self.written[band, rows, cols]):
                y0, y1 = max(y, (rows.start + r0) * bh), min(y + h, (rows.start + r1) * bh)
                x0, x1 = max(x, (cols.start + c0) * bw), min(x + w, (cols.start + c1) * bw)
                out[i, y0 - y : y1 - y, x0 - x : x1 - x] = self.array[band, y0:y1, x0:x1]
        return out

    def store(self, bands: list[int] | slice, y: int, x: int, h: int, w: int, values: Any) -> None:
        """Writes a window, as `array[bands, y : y + h, x : x + w] = values`.

        The blocks the window covers in part that were never written take `fill` first.

        Args:
            bands: The bands, from 0.
            y: The window's first row.
            x: Its first column.
            h: Its height.
            w: Its width.
            values: The pixels.
        """
        height, width = self.array.shape[1:]
        if min(y, x, h, w) < 0 or y + h > height or x + w > width:
            # NumPy's slicing for a window reaching outside the raster, at the cost of completing
            # the file. No caller passes one: `write` refuses it.
            self.complete()
            self.array[bands, y : y + h, x : x + w] = values
            return
        if not h or not w:
            self.array[bands, y : y + h, x : x + w] = values
            return
        rows, cols = self._blocks(y, x, h, w)
        bh, bw = self.block
        # The sides of the window that cut through blocks.
        top, bottom = y > rows.start * bh, y + h < min(rows.stop * bh, height)
        left, right = x > cols.start * bw, x + w < min(cols.stop * bw, width)
        if not self._zero and (top or bottom or left or right):
            part = np.zeros((rows.stop - rows.start, cols.stop - cols.start), bool)
            part[0] |= top
            part[-1] |= bottom
            part[:, 0] |= left
            part[:, -1] |= right
            for band in self._bands(bands):
                for r0, r1, c0, c1 in _rectangles(part & ~self.written[band, rows, cols]):
                    r0, r1 = (rows.start + r0) * bh, (rows.start + r1) * bh
                    c0, c1 = (cols.start + c0) * bw, (cols.start + c1) * bw
                    self.array[band, r0:r1, c0:c1] = self.fill
        self.array[bands, y : y + h, x : x + w] = values
        self.written[bands, rows, cols] = True

    def complete(self) -> None:
        """Writes `fill` to the blocks never written, so that the file holds every pixel."""
        if not self._zero:
            bh, bw = self.block
            for band in range(self.written.shape[0]):
                for r0, r1, c0, c1 in _rectangles(~self.written[band]):
                    self.array[band, r0 * bh : r1 * bh, c0 * bw : c1 * bw] = self.fill
        self.written[...] = True

    def close(self) -> None:
        """Unmaps and closes the file, which goes with it."""
        self.array._mmap.close()  # type: ignore[attr-defined]
        self._file.close()


class _RowStream:
    """The rows of blocks of a GeoTIFF written window by window, sent to its file once complete.

    Windows mostly come from the top of the raster down. The rows they cover are held here in
    slabs of whole rows of blocks, and a slab is sent once each of its pixels is written and a
    window starts below it (windows may overlap). Windows that come in another order are refused:
    those that change rows already sent, or that leave too many slabs incomplete.
    """

    def __init__(
        self, shape: tuple[int, int, int], dtype: Any, fill: Any, rows: int, limit: int, send: Any
    ) -> None:
        """Holds nothing yet.

        Args:
            shape: The raster's shape, `(bands, rows, columns)`.
            dtype: Its data type.
            fill: The value of the pixels never written.
            rows: The rows of a slab.
            limit: The most bytes to hold.
            send: Called with the pixels of each slab, from the top.
        """
        self.shape, self.dtype, self.fill, self.rows = shape, np.dtype(dtype), fill, rows
        # A slab's pixels, and which of them are written.
        self.most = limit // (shape[0] * rows * shape[2] * (self.dtype.itemsize + 1))
        self.sent = 0
        # By number: the pixels, whether each is written, and how many are not.
        self.slabs: dict[int, tuple[np.ndarray, np.ndarray, int]] = {}
        self._send = send
        self._spare: tuple[np.ndarray, np.ndarray] | None = None

    def span(self, slab: int) -> tuple[int, int]:
        """A slab's first row and the row after its last."""
        return min(slab * self.rows, self.shape[1]), min((slab + 1) * self.rows, self.shape[1])

    def store(self, bands: list[int], y: int, x: int, h: int, w: int, values: np.ndarray) -> bool:
        """Takes a window of pixels, and sends the slabs above it that are complete.

        Args:
            bands: The bands, from 0.
            y: The window's first row.
            x: Its first column.
            h: Its height.
            w: Its width.
            values: The pixels, `(bands, h, w)`.

        Returns:
            bool: False when the window is refused: part of it may be held or sent all the same.
        """
        if not (h and w and bands):
            return True
        first, last = y // self.rows, (y + h - 1) // self.rows
        whole = w == self.shape[2] and bands == list(range(self.shape[0]))
        if first < self.sent or (not whole and last - first >= self.most):
            return False
        # Far below the first rows that are not complete, for windows of this height, the windows
        # are not in order: no more is held for them.
        if y - self.sent * self.rows > 4 * max(h, self.rows):
            return False
        self._send_above(y)
        for n in range(first, last + 1):
            top, bottom = self.span(n)
            y0, y1 = max(y, top), min(y + h, bottom)
            part = values[:, y0 - y : y1 - y]
            if whole:
                # The window covers these rows down to this slab.
                self._send_above(top)
                if n == self.sent and (y0, y1) == (top, bottom):
                    # Sent from the array given, whatever was held of it.
                    self.slabs.pop(n, None)
                    self._send(part)
                    self.sent += 1
                    continue
            if n not in self.slabs:
                if len(self.slabs) >= self.most:
                    return False
                self.slabs[n] = self._new(bottom - top)
            pixels, written, left = self.slabs[n]
            rows, cols = slice(y0 - top, y1 - top), slice(x, x + w)
            for i, band in enumerate(bands):
                pixels[band, rows, cols] = part[i]
                seen = written[band, rows, cols]
                left -= seen.size - int(np.count_nonzero(seen))
                seen[...] = True
            self.slabs[n] = pixels, written, left
        return True

    def _new(self, rows: int) -> tuple[np.ndarray, np.ndarray, int]:
        """A slab of that many rows, none of its pixels written."""
        shape = (self.shape[0], rows, self.shape[2])
        spare, self._spare = self._spare, None
        if spare is not None and spare[0].shape == shape:
            spare[1][...] = False
            return *spare, spare[1].size
        return np.empty(shape, self.dtype), np.zeros(shape, bool), math.prod(shape)

    def _send_above(self, row: int) -> None:
        """Sends the next slabs that are complete and end at `row` or above."""
        while (
            (slab := self.slabs.get(self.sent)) and not slab[2] and self.span(self.sent)[1] <= row
        ):
            self._send(slab[0])
            del self.slabs[self.sent]
            self.sent += 1
            self._spare = slab[:2]

    def take(self, slab: int) -> np.ndarray | None:
        """A slab held, `fill` where it was not written; None for one no window touched."""
        if slab not in self.slabs:
            return None
        pixels, written, left = self.slabs.pop(slab)
        if left:
            pixels[~written] = self.fill
        return pixels


def _remove_partial(path: str, pid: int) -> None:
    """Removes the unfinished file of a writer never closed, not from a fork of its process."""
    if pid == os.getpid():
        with contextlib.suppress(OSError):
            os.remove(path)


class DatasetWriter(DatasetReader):
    """A dataset opened for writing (`w`, `w+`) or updating (`r+`).

    Pixels are held in memory or a mapped staging file; streamed copies read their source
    directly instead. The file is written when the dataset is closed, but the rows of a large
    GeoTIFF are written as they are completed (`_RowStream`), beside its path until then.
    """

    # Whether the mask written is another dataset's mask band, as a copy's is (GDAL's CreateCopy
    # regenerates the overviews of its source's mask), rather than a MEM dataset's.
    _mask_has_dataset = False
    # Whether a copy's mask is its source's dataset mask, read from the source (`_copy_of`) in
    # the rows of its pixels as the file is written: the dataset then holds no mask either.
    _copy_mask = False
    # A copy's source (`shutil.copy`), whose pixels the file is written from as it is written,
    # when it is written in rows: they are then not held (see `_streams_on_flush`).
    _copy_of: Any = None
    # A copy's overviews read from a source terrio cannot copy them from (`shutil.copy`), written
    # as they are (`Raster.write(overviews=[arrays])`), as GDAL's COG driver writes a source's.
    _overview_data: list[Any] = []
    # The temporary file that holds the pixels, above the in-memory limit.
    _data_spill: _Spill | None = None
    # The rows sent to the file as they are completed, before any goes to `_data_spill`: the
    # writer that takes them, and its path beside the dataset's.
    _stream: _RowStream | None = None
    _stream_lock: threading.Lock | None = None
    # What stopped a write of rows: some are lost, so closing the dataset raises it again.
    _write_error: BaseException | None = None
    _row_writer: Any = None
    _row_path: str | None = None
    # Whether a Zarr store is written block by block (`_start_zarr_blocks`) rather than from pixels
    # the dataset holds, which it then does not.
    _zarr_blocks = False

    def __init__(
        self,
        path: Any,
        mode: str = "w",
        driver: str | None = None,
        width: Any = None,
        height: Any = None,
        count: Any = None,
        crs: Any = None,
        transform: Any = None,
        dtype: Any = None,
        nodata: Any = None,
        **kwargs: Any,
    ) -> None:
        """Creates (or opens for update) a dataset.

        Args:
            path: The output path.
            mode: `w`, `w+` or `r+`.
            driver: The format's short name, such as `GTiff` or `COG`.
            width: The number of columns.
            height: The number of rows.
            count: The number of bands.
            crs: The CRS.
            transform: The affine transform.
            dtype: The data type.
            nodata: The nodata value.
            **kwargs: Creation options: `tiled`, `blockxsize`, `blockysize`, `compress`,
                `interleave`, `photometric`, `alpha`, `bigtiff`... (others are accepted and
                ignored when terrio has no use for them).

        Raises:
            TypeError: If the driver, size, count or dtype is missing or invalid.
            DriverCapabilityError: If terrio cannot write the format.
            ValueError: If the nodata value does not fit the data type.
            RasterBlockError: If tile sizes are not multiples of 16.
        """
        DatasetBase.__init__(self)
        self.name = os.fspath(path) if not isinstance(path, str) else path
        self.mode = mode
        self._path = _terrio_path(self.name)
        self._raster = None
        self._dirty = False
        self._colorinterp_set = False
        # PHOTOMETRIC=RGB was added as GDAL's default rather than given.
        self._default_rgb = False
        self._overview_factors: list[int] = []
        # Unset until build_overviews: COGs then resample as GDAL's COG driver does.
        self._overview_resampling: str | None = None
        self._mask: np.ndarray | None = None
        self._mask_in_sidecar = False
        self._spill: list[_Spill] = []
        self._sparse_only_spill = False
        kwargs = {k.lower(): v for k, v in kwargs.items()}
        kwargs.pop("sharing", None)
        kwargs.pop("thread_safe", None)
        gcps = kwargs.pop("gcps", None)
        rpcs = kwargs.pop("rpcs", None)
        copy_of = kwargs.pop("_copy_of", None)
        copy_mask = bool(kwargs.pop("_copy_mask", False))
        # A Zarr store written block by block (`_start_zarr_blocks`): no pixels are held.
        self._zarr_blocks = bool(kwargs.pop("_zarr_blocks", False))
        self._overview_data = list(kwargs.pop("_overview_data", None) or [])
        complex_sample = kwargs.pop("_complex_dtype", None)
        if mode in ("w", "w+"):
            if not isinstance(driver, str):
                raise TypeError("A driver name string is required.")
            driver = _canonical_writer_driver(driver)
            try:
                width, height = int(width), int(height)
            except (TypeError, ValueError):
                raise TypeError("Integer width and height are required.") from None
            try:
                count = int(count)
            except (TypeError, ValueError):
                raise TypeError("Integer band count is required.") from None
            if _is_complex_int(dtype) and dtype != "complex_int16":
                raise TypeError("unsupported complex integer dtype")
            if complex_sample not in (None, "CInt16", "CInt32", "CFloat32", "CFloat64"):
                raise TypeError(f"unsupported complex sample type: {complex_sample}")
            try:
                assert dtype is not None
                dt = _getnpdtype(dtype).name
            except Exception:
                raise TypeError("A valid dtype is required.") from None
            if dt not in _SUPPORTED_DTYPES:
                raise TypeError(f"terrio cannot write {dt} rasters")
            if dtype == "complex_int16" and complex_sample not in (None, "CInt16"):
                raise TypeError(f"complex_int16 is CInt16, not {complex_sample}")
            if complex_sample is not None:
                required_buffer = (
                    "complex128" if complex_sample in ("CInt32", "CFloat64") else "complex64"
                )
                if dt != required_buffer:
                    raise TypeError(f"{complex_sample} needs dtype {required_buffer}, not {dt}")
            if nodata is not None and not in_dtype_range(nodata, dt):
                raise ValueError(
                    f"Given nodata value, {nodata}, is beyond the valid range of its data type, "
                    f"{dt}."
                )
            self.driver = driver
            self._out_driver = driver
            self.width, self.height, self._count, self._dtype = width, height, count, dt
            self._nodata = None if nodata is None else float(nodata)
            self._complex_sample = complex_sample or (
                "CInt16" if dtype == "complex_int16" else None
            )
            self._complex_int = self._complex_sample == "CInt16"
            self._options = self._creation_options(kwargs)
            # Before the pixels: a temporary file holding them records the blocks written.
            self._structure = self._new_structure()
            shape = (count, height, width)
            storage_dtype = self._buffer_dtype
            # A copy's mask read from its source is written into the file: a mask for a `.msk`
            # sidecar is written from the dataset's, so that copy holds its pixels and mask.
            if (
                copy_of is not None
                and not (copy_mask and self._mask_to_sidecar())
                and self._streams_on_flush(self._streams(shape, storage_dtype))
            ):
                self._copy_of = copy_of
                self._copy_mask = copy_mask
                self._data = np.empty((0, 0, 0), storage_dtype)
            elif self._zarr_blocks:
                self._data = np.empty((0, 0, 0), storage_dtype)
            else:
                fill = self._nodata if self._nodata is not None else 0
                with np.errstate(invalid="ignore"):
                    self._data, self._data_spill = self._allocate(shape, storage_dtype, fill)
                self._start_stream()
            if transform is not None:
                self._transform = guard_transform(transform)
            if crs is not None:
                self._crs = CRS._from_dataset(crs)
            self._dirty = True
        elif mode == "r+":
            self._open_update(kwargs)
        else:
            raise ValueError(f"Invalid mode: '{mode}'")
        if gcps:
            self._set_gcps(gcps, crs)
        if rpcs:
            self._set_rpcs(rpcs)

    def _streams(self, shape: tuple[int, ...], dtype: Any) -> bool:
        """Whether pixels of this shape are kept on disk and written in rows of blocks.

        Args:
            shape: The array's shape.
            dtype: Its data type.

        Returns:
            bool: True for GeoTIFFs larger than the in-memory limit.
        """
        size = int(np.prod(shape)) * np.dtype(dtype).itemsize
        return self.driver in ("GTiff", "COG") and size > _in_memory_limit()

    def _needs_nodata_pam(self) -> bool:
        """Whether the whole GeoTIFF writer writes a PAM `.aux.xml` for raw Float32 nodata."""
        return (
            self._dtype == "float32"
            and self._nodata is not None
            and math.isfinite(self._nodata)
            and float(np.float32(self._nodata)) != self._nodata
        )

    def _sparse_spill(self, shape: tuple[int, ...], dtype: Any) -> bool:
        """Whether a sparse GeoTIFF uses `_Spill` even below the in-memory limit.

        Avoids allocating and scanning hundreds of megabytes of unwritten blocks for
        `sparse_ok=True` datasets up to `TERRIO_RIO_IN_MEMORY_LIMIT`, while keeping small
        datasets (<= 1 MiB), symlinks/hardlinks (which in-memory writes update in place),
        raw Float32 nodata needing a PAM override, and paths with an existing `.aux.xml` sidecar
        on the whole-writer path.
        """
        if len(shape) != 3 or self.mode not in ("w", "w+") or self.driver != "GTiff":
            return False
        if self._options.get("SPARSE_OK", "").upper() not in ("YES", "TRUE", "ON", "1"):
            return False
        size = int(np.prod(shape)) * np.dtype(dtype).itemsize
        if size <= (1 << 20):
            return False
        if self._needs_nodata_pam() or not self._streams_on_flush(True):
            return False
        if os.path.islink(self._path):
            return False
        try:
            if os.lstat(self._path).st_nlink > 1:
                return False
        except OSError:
            pass
        return os.path.isdir(os.path.dirname(self._path) or ".") and not os.path.exists(
            self._path + ".aux.xml"
        )

    def _allocate(
        self, shape: tuple[int, ...], dtype: Any, fill: Any
    ) -> tuple[np.ndarray, _Spill | None]:
        """An array for pixels, in memory or mapped from a temporary file.

        The file, beside the output, is used when the array is larger than the in-memory limit
        (see `_Spill`), or for larger `sparse_ok=True` GeoTIFFs: it is not filled, its blocks
        never written being read as `fill`.

        Args:
            shape: The shape: `(bands, rows, columns)`, or `(rows, columns)`.
            dtype: The data type.
            fill: The initial value.

        Returns:
            tuple: The array, and the `_Spill` it is mapped from (None in memory).
        """
        size_streams = self._streams(shape, dtype)
        sparse_only = not size_streams and self._sparse_spill(shape, dtype)
        if not (size_streams or sparse_only):
            return np.full(shape, fill, dtype=dtype), None
        bands, rows, cols = (1, *shape) if len(shape) == 2 else shape
        try:
            spill = _Spill(self._path, (bands, rows, cols), dtype, fill, self.structure.block_shape)
        except OSError:
            if not sparse_only:
                raise
            return np.full(shape, fill, dtype=dtype), None
        if sparse_only:
            self._sparse_only_spill = True
        self._spill.append(spill)
        return (spill.array if len(shape) == 3 else spill.array[0]), spill

    @property
    def _buffer_dtype(self) -> str:
        """Preserve integer components and round once when converting to their output type."""
        return (
            "complex128"
            if getattr(self, "_complex_sample", None) in ("CInt16", "CInt32")
            else self._dtype
        )

    def _slabs(self, source: DatasetReader | None = None) -> Iterator[tuple[int, int]]:
        """Rows of blocks of about 16 MB, or whole rows of a JPEG 2000 source's tiles.

        A copy from a JPEG 2000, which keeps none of the tiles it decodes, reads whole rows of its
        tiles instead: one row at least, when that row fits in the block cache
        (`_tile_rows_decoded_once`).

        Args:
            source: The dataset a copy reads the rows from; None otherwise.

        Yields:
            tuple: `(first row, number of rows)`.
        """
        itemsize = np.dtype(self._buffer_dtype).itemsize
        row = max(1, self.width * max(self._count, 1) * itemsize)
        n = max(1, (16 << 20) // row)
        block = self.structure.block_shape[0] if self._structure is not None else 1
        n = max(block, n - n % max(block, 1))
        if source is not None:
            n = _tile_rows_decoded_once(source, n, itemsize)
        for y in range(0, self.height, n):
            yield y, min(n, self.height - y)

    def _rows(self, y: int, n: int) -> np.ndarray:
        """Rows of every band, as `_data[:, y : y + n, :]`.

        Args:
            y: The first row.
            n: The number of rows.

        Returns:
            numpy.ndarray: The rows, read from a temporary file in the blocks written to it.
        """
        if self._data_spill is None:
            return self._data[:, y : y + n, :]
        return self._data_spill.window(slice(None), y, 0, n, self.width)

    def _start_stream(self) -> None:
        """Sends the rows of blocks to the file as they are completed, where that can be done.

        It is for a new local GeoTIFF above the in-memory limit, of real samples as wide as their
        type, none of its blocks left out.
        """
        spill = self._data_spill
        if (
            spill is None
            or self.mode != "w"
            or self._sparse_only_spill
            or self._out_driver != "GTiff"
            or _is_remote(self._path)
            or np.dtype(self._buffer_dtype).kind == "c"
            or not {"NBITS", "SPARSE_OK"}.isdisjoint(self._options)
            or not self._streams_on_flush(True)
        ):
            return
        if (
            self._options.get("COMPRESS", "NONE").upper() == "NONE"
            and self._options.get("BIGTIFF", "IF_NEEDED").upper() == "IF_NEEDED"
        ):
            # Near 4 GiB, with its blocks whole, a mask or the metadata, known at the end only,
            # decide whether the file is a BigTIFF.
            bh, bw = spill.block
            pixels = -(-self.height // bh) * bh * -(-self.width // bw) * bw
            if 3 << 30 < self._count * pixels * spill.array.itemsize <= 4 << 30:
                return
        block = spill.block[0]
        row = self._count * self.width * spill.array.itemsize
        limit = _in_memory_limit()
        rows = max(1, min(_SLAB_BYTES, limit // 8) // (row * block)) * block
        stream = _RowStream(
            spill.array.shape,
            spill.array.dtype,
            spill.fill,
            rows,
            limit,
            self._send_rows,
        )
        if stream.most >= 2:
            self._stream = stream
            self._stream_lock = threading.Lock()

    def _send_rows(self, rows: np.ndarray) -> None:
        """Appends complete rows to the file, created for the first ones.

        Its header is replaced once the dataset is closed (`_write_streaming`): only what shapes
        the blocks is given now.
        """
        try:
            if self._row_writer is None:
                self._row_path = self._path + f".tmp-{uuid.uuid4().hex}"
                weakref.finalize(self, _remove_partial, self._row_path, os.getpid())
                self._row_writer = _terrio.GeoTiffWriter(
                    self._row_path,
                    self.width,
                    self.height,
                    self._count,
                    self._dtype,
                    (0.0, 1.0, 0.0, 0.0, 0.0, 1.0),
                    compress=self._options.get("COMPRESS"),
                    options={k: v for k, v in self._options.items() if k in _BLOCK_OPTIONS},
                )
            self._row_writer.write(np.ascontiguousarray(rows))
        except (ResourceLimitError, CancelledError):
            raise
        except Exception as err:
            raise RasterioIOError(f"Write failed: {err}") from err

    def _send_rest(self, w: Any, masked: bool, fast: bool) -> None:
        """Appends the rows not sent yet to the writer of the file.

        Args:
            w: The writer.
            masked: Whether it takes the rows of the dataset's mask too.
            fast: Whether its own fill value is that of the rows never written.
        """
        stream = self._stream
        assert stream is not None
        while (n := stream.sent) * stream.rows < self.height:
            top, bottom = stream.span(n)
            mask = None
            if masked:
                assert self._mask is not None
                mask = np.ascontiguousarray(self._mask[top:bottom])
            rows = stream.take(n)
            if rows is None and fast:
                w.write_fill(bottom - top, mask)
            else:
                if rows is None:
                    shape = (self._count, bottom - top, self.width)
                    rows = np.full(shape, stream.fill, stream.dtype)
                w.write(rows, mask)
            stream.sent += 1

    def _stop_stream(self) -> None:
        """Moves the pixels written so far, sent or held, to the temporary file (`_data_spill`)."""
        stream, spill = self._stream, self._data_spill
        assert stream is not None and spill is not None
        self._stream = None
        if self._row_writer is not None and self._row_path is not None:
            try:
                self._row_writer._finish_incomplete()
                raster = _terrio.open_raster(self._row_path, lazy=True)
                for n in range(stream.sent):
                    top, bottom = stream.span(n)
                    window = (0, top, self.width, bottom - top)
                    rows = np.asarray(raster.read(window=window))
                    spill.store(slice(None), top, 0, bottom - top, self.width, rows)
                del raster
            except (ResourceLimitError, CancelledError):
                raise
            except Exception as err:
                raise RasterioIOError(f"Write failed: {err}") from err
            finally:
                self._discard_rows()
        for n in sorted(stream.slabs):
            top, bottom = stream.span(n)
            spill.store(slice(None), top, 0, bottom - top, self.width, stream.take(n))

    def _discard_rows(self) -> None:
        """Closes and removes the file of the rows sent, if it is still there."""
        writer, path = self._row_writer, self._row_path
        self._row_writer = self._row_path = None
        if writer is not None:
            writer._discard()
        if path is not None:
            _remove_partial(path, os.getpid())

    def _release_spill(self) -> None:
        """Closes the temporary files of file-backed arrays, which go with them."""
        self._stream = None
        self._discard_rows()
        self._data = np.empty((0, 0, 0), self._dtype)
        self._mask = None
        self._data_spill = None
        self._sparse_only_spill = False
        for spill in self._spill:
            spill.close()
        self._spill = []

    def _creation_options(self, kwargs: dict[str, Any]) -> dict[str, str]:
        """Checks creation options and fills in GDAL's defaults for the GeoTIFF layout.

        Args:
            kwargs: Creation options, lower case.

        Returns:
            dict: The options terrio's writer takes, upper case.

        Raises:
            RasterBlockError: If tile sizes are not multiples of 16.
        """
        opts = {k.upper(): v for k, v in kwargs.items() if v is not None}
        tiled = opts.pop("TILED", False)
        if isinstance(tiled, str):
            tiled = tiled.lower() in ("true", "yes", "on", "1")
        if self._out_driver.upper() == "COG":
            tiled = True
        out: dict[str, str] = {}
        for k, v in opts.items():
            if isinstance(v, bool):
                v = "YES" if v else "NO"
            out[k] = str(v.value if hasattr(v, "value") else v)
        if self._out_driver.upper() == "COG":
            # GDAL's COG driver has no PHOTOMETRIC creation option and ignores it (rasterio
            # writes COGs through a MEM dataset): the colour interpretation decides, as in
            # `shutil.copy`.
            out.pop("PHOTOMETRIC", None)
        if (
            self._out_driver.upper() == "COG"
            and self._count > 1
            and "INTERLEAVE" not in out
            and out.get("COMPRESS", "NONE").upper() == "NONE"
        ):
            # rasterio copies that MEM dataset, band-interleaved, and GDALDriver::CreateCopy
            # (gcore/gdaldriver.cpp) keeps a source's interleaving when neither INTERLEAVE nor a
            # COMPRESS other than NONE is given; `shutil.copy` gives its source's.
            out["INTERLEAVE"] = "BAND"
        if self._out_driver.upper() == "GTIFF":
            if tiled:
                bx = int(out.get("BLOCKXSIZE", 256)) if "BLOCKYSIZE" in out else 256
                by = int(out.get("BLOCKYSIZE", 256)) if "BLOCKXSIZE" in out else 256
                if bx % 16 or by % 16:
                    raise RasterBlockError(
                        "The height and width of TIFF dataset blocks must be multiples of 16"
                    )
                out.update(TILED="YES", BLOCKXSIZE=str(bx), BLOCKYSIZE=str(by))
            else:
                out.pop("BLOCKXSIZE", None)
                interleave = out.get("INTERLEAVE", "PIXEL").upper()
                spp = 1 if interleave == "BAND" else self._count
                if "BLOCKYSIZE" in out:
                    rows = int(out["BLOCKYSIZE"])
                else:
                    line = self.width * np.dtype(self._dtype).itemsize * spp
                    rows = max(1, 8192 // max(line, 1))
                out["BLOCKYSIZE"] = str(max(1, min(rows, self.height)))
            # GDAL's defaults: RGB for three or four Byte bands, the fourth as alpha.
            if "PHOTOMETRIC" not in out and self._dtype == "uint8" and self._count in (3, 4):
                out["PHOTOMETRIC"] = "RGB"
                self._default_rgb = True
                if self._count == 4:
                    out.setdefault("ALPHA", "YES")
        return out

    def _new_structure(self) -> _tiff.Structure:
        """The structure of the dataset being created, as GDAL would report it.

        Returns:
            Structure: The structure.
        """
        n = self._count
        o = self._options
        tiled = o.get("TILED") == "YES" or self._out_driver.upper() == "COG"
        if self._out_driver.upper() == "COG":
            b = int(o.get("BLOCKSIZE", 512))
            block = (b, b)
        elif tiled:
            block = (int(o["BLOCKYSIZE"]), int(o["BLOCKXSIZE"]))
        elif "BLOCKYSIZE" in o:
            block = (int(o["BLOCKYSIZE"]), self.width)
        else:
            block = (1, self.width)
        s = _tiff.Structure(count=n, width=self.width, height=self.height, block_shape=block)
        s.tiled = tiled
        s.colorinterp = self._new_structure_defaults()
        s.band_tags = [{} for _ in range(n)]
        s.descriptions = [None] * n
        s.scales = [1.0] * n
        s.offsets = [0.0] * n
        s.units = [None] * n
        comp = (o.get("COMPRESS") or ("LZW" if self._out_driver.upper() == "COG" else "")).upper()
        if comp == "ZIP":
            comp = "DEFLATE"
        s.compression = comp if comp and comp != "NONE" else None
        if self._out_driver.upper() in ("GTIFF", "COG"):
            s.interleave = (
                "BAND" if n == 1 or o.get("INTERLEAVE", "").upper() == "BAND" else "PIXEL"
            )
            ns = {"INTERLEAVE": s.interleave}
            if s.compression:
                ns["COMPRESSION"] = s.compression
                cog = self._out_driver.upper() == "COG"
                predictor = o.get("PREDICTOR", "1").upper()
                # As the writer: only LZW, DEFLATE and ZSTD take a predictor, and complex
                # samples none, so the others are written (and reported) without one.
                takes_predictor = (
                    s.compression in ("LZW", "DEFLATE", "ZSTD")
                    and np.dtype(self._dtype).kind != "c"
                )
                if (
                    takes_predictor
                    and predictor not in ("1", "NO", "NONE")
                    and not (cog and predictor in ("FALSE", "OFF"))
                ):
                    if cog and predictor in ("YES", "ON", "TRUE"):
                        # GDAL's COG driver: 3 for floating-point data, 2 otherwise.
                        predictor = "3" if np.dtype(self._dtype).kind == "f" else "2"
                    elif cog:
                        predictor = {"STANDARD": "2", "FLOATING_POINT": "3"}.get(
                            predictor, predictor
                        )
                    else:
                        predictor = {"YES": "2"}.get(predictor, predictor)
                    ns["PREDICTOR"] = predictor
            s.namespaces["IMAGE_STRUCTURE"] = ns
            s.tags = {"AREA_OR_POINT": "Area"}
        return s

    def _open_update(self, kwargs: dict[str, Any]) -> None:
        """Opens an existing dataset for update: reads it whole into memory.

        Args:
            kwargs: Unused open options.
        """
        DatasetReader.__init__(self, self.name)
        try:
            _canonical_writer_driver(self.driver)
        except Exception:
            self.close()
            raise
        self.mode = "r+"
        # GDAL infers a COG's layout for read-only datasets only.
        if self._structure is not None:
            structure = self.structure
            structure.layout_path = None
            if structure.layout_inferred:
                structure.namespaces.get("IMAGE_STRUCTURE", {}).pop("LAYOUT", None)
                structure.layout_inferred = False
        raster = self._raster
        assert raster is not None
        try:
            shape = (self._count, self.height, self.width)
            storage_dtype = self._buffer_dtype
            read_options = (
                {"out_dtype": "complex128"} if self._complex_sample in ("CInt16", "CInt32") else {}
            )
            if self._streams(shape, storage_dtype):
                # Copied into a file-backed array, block row by block row.
                self._data, self._data_spill = self._allocate(shape, storage_dtype, 0)
                assert self._data_spill is not None
                for y, n in self._slabs():
                    self._data_spill.store(
                        slice(None),
                        y,
                        0,
                        n,
                        self.width,
                        np.asarray(raster.read(window=(0, y, self.width, n), **read_options)),
                    )
            else:
                self._data = np.asarray(raster.read(**read_options))
        except (ResourceLimitError, CancelledError):
            self._release_spill()
            raise
        except Exception as err:
            self._release_spill()
            raise RasterioIOError(f"Read failed: {err}") from err
        self._out_driver = self.driver
        # GDAL reports every non-alpha band of a two-band gray JP2 as Gray. Keep its
        # actual Y association separately so an update does not choose another component.
        self._jp2_associations = (
            [m.get("color_association") for m in raster.band_metadata]
            if _terrio.canonical_driver_name(self.driver) == "JP2"
            else []
        )
        s = self.structure
        opts: dict[str, str] = {}
        if s.compression:
            opts["COMPRESS"] = s.compression
            predictor = s.namespaces.get("IMAGE_STRUCTURE", {}).get("PREDICTOR")
            if predictor:
                opts["PREDICTOR"] = predictor
        if s.tiled:
            opts.update(
                TILED="YES", BLOCKXSIZE=str(s.block_shape[1]), BLOCKYSIZE=str(s.block_shape[0])
            )
        else:
            opts["BLOCKYSIZE"] = str(s.block_shape[0])
        if s.interleave == "BAND" and self._count > 1:
            opts["INTERLEAVE"] = "BAND"
        if s.colorinterp[:3] == [ColorInterp.red, ColorInterp.green, ColorInterp.blue]:
            opts["PHOTOMETRIC"] = "RGB"
            self._default_rgb = True
        if self.structure.alpha_band() is not None:
            opts["ALPHA"] = "YES"
        self._options = opts
        self._overview_factors = DatasetBase.overviews(self, 1)
        if s.has_mask:
            m = raster.read_mask()
            if m is not None:
                self._mask = np.asarray(m)
                # A mask read from a `.msk` sidecar stays there, as GDAL keeps it.
                self._mask_in_sidecar = s.mask_in_sidecar
        self._raster = None
        self._overview_sizes = []

    # Reading back what was written.

    def _read_for_copy(self, window: Any = None) -> np.ndarray:
        """Copy a readable writer using its component-preserving buffer type."""
        if getattr(self, "_complex_sample", None) in ("CInt16", "CInt32"):
            return self.read(window=window, out_dtype="complex128")
        return self.read(window=window)

    def _read_level(
        self,
        bands: Sequence[int],
        window: tuple[int, int, int, int],
        level: int | None,
        *,
        out_dtype: Any = None,
    ) -> np.ndarray:
        """Reads an integer window of the pixels in memory.

        Args:
            bands: The bands, from 1.
            window: `(x, y, w, h)`.
            level: Unused: the dataset in memory has no overviews.
            out_dtype: Unused: the writer buffer already retains its component precision.

        Returns:
            numpy.ndarray: `(bands, h, w)`.
        """
        self._check_open()
        x, y, w, h = window
        if self._data_spill is not None:
            return self._data_spill.window([b - 1 for b in bands], y, x, h, w)
        return self._data[[b - 1 for b in bands], y : y + h, x : x + w]

    def _masks_from(
        self,
        indexes: Sequence[int],
        data: np.ndarray | None,
        window: Window | None,
        buf: Any,
        resampling: Resampling = Resampling.nearest,
    ) -> np.ndarray:
        """Band masks, including a mask written with `write_mask`.

        Args:
            indexes: The bands.
            data: The bands' pixels, or None.
            window: The window.
            buf: The output shape.
            resampling: The resampling of the read.

        Returns:
            numpy.ndarray: The masks.
        """
        mask = self._mask
        if mask is not None:
            from terrio.rio._resample import raster_io as rio_

            m = rio_(
                lambda b, w, lv: mask[np.newaxis, w[1] : w[1] + w[3], w[0] : w[0] + w[2]],
                [1],
                (self.width, self.height),
                [],
                (0, 0, self.width, self.height)
                if window is None
                else (window.col_off, window.row_off, window.width, window.height),
                buf,
                0,
                None,
            )
            return np.repeat(m, len(indexes), axis=0)
        return super()._masks_from(indexes, data, window, buf, resampling)

    def _mask_flags(self) -> tuple[int, ...]:
        """Mask flags, per-dataset once a mask is written.

        Returns:
            tuple: The flags.
        """
        if self._mask is not None:
            return tuple(MaskFlags.per_dataset.value for _ in self.indexes)
        return super()._mask_flags()

    # Setting properties.

    def _set_crs(self, value: Any) -> None:
        """Sets the CRS.

        Args:
            value: The CRS.
        """
        self._crs = CRS.from_user_input(value)
        self._dirty = True

    def write_transform(self, value: Any) -> None:
        """Sets the transform.

        Args:
            value: An `Affine` or affine coefficients.
        """
        t = value if isinstance(value, Affine) else Affine(*value[:6])
        if [abs(v) for v in t[:6]] == [0, 1, 0, 0, 0, 1]:
            warnings.warn(
                "The given matrix is equal to Affine.identity or its flipped counterpart. GDAL "
                "may ignore this matrix and save no geotransform without raising an error. This "
                "behavior is somewhat driver-specific.",
                NotGeoreferencedWarning,
                stacklevel=2,
            )
        self._transform = t
        self._dirty = True

    def _set_nodatavals(self, vals: Sequence[float | None]) -> None:
        """Sets the nodata values of the bands.

        GeoTIFFs hold one nodata value for all bands (GDAL's `GDAL_NODATA` tag): when the bands'
        values differ, the last band's is written, as GDAL does, with GDAL's warning.

        Args:
            vals: One value per band.
        """
        vals = [None if v is None else float(v) for v in vals]
        if len(set(map(repr, vals))) > 1:
            self._nodatavals = list(vals)
            self._nodata = vals[-1]
        else:
            self._nodatavals = None
            self._nodata = vals[0] if vals else None
        self._dirty = True

    def _set_gcps(self, gcps: Any, crs: Any = None) -> None:
        """Sets ground control points, written as GeoTIFF tie points instead of a transform.

        Args:
            gcps: `GroundControlPoint`s.
            crs: Their CRS (by default, the dataset's).
        """
        self._gcps = list(gcps)
        self._gcp_crs = CRS.from_user_input(crs) if crs is not None else self._crs
        self._dirty = True

    def _set_rpcs(self, value: Any) -> None:
        """Sets rational polynomial coefficients, written to the GeoTIFF RPCCoefficientTag.

        Args:
            value: An `RPC`, or GDAL's RPC items.
        """
        from terrio.rio.rpc import RPC

        self._rpcs = value if isinstance(value, RPC) else RPC.from_gdal(dict(value))
        self._dirty = True

    def _set_all(self, attr: str, value: Sequence[Any], what: str) -> None:
        """Sets a per-band attribute.

        Args:
            attr: The structure attribute.
            value: One value per band.
            what: The attribute's name in messages.

        Raises:
            ValueError: If the number of values is wrong.
        """
        if len(value) != self._count:
            raise ValueError(f"One {what} for each band is required")
        if attr in ("descriptions", "units"):
            value = [v or None for v in value]
        setattr(self.structure, attr, list(value))
        self._dirty = True

    def set_band_description(self, bidx: int, value: str | None) -> None:
        """Sets a band's description.

        Args:
            bidx: The band, from 1.
            value: The description.
        """
        self.structure.descriptions[bidx - 1] = value or None
        self._dirty = True

    def set_band_unit(self, bidx: int, value: str | None) -> None:
        """Sets a band's unit.

        Args:
            bidx: The band, from 1.
            value: The unit.
        """
        self.structure.units[bidx - 1] = value or None
        self._dirty = True

    def update_tags(self, bidx: int = 0, ns: str | None = None, **kwargs: Any) -> None:
        """Adds or replaces metadata items of the dataset or a band.

        Args:
            bidx: The band, from 1, or 0 for the dataset.
            ns: The domain; the default domain when not given. A GeoTIFF keeps the domains
                GDAL's GTiff driver writes (all but IMAGE_STRUCTURE, RPC...); a COG, as GDAL's
                `CreateCopy`, only those `COPY_SRC_MDD` or `SRC_MDD` ask for.
            **kwargs: Items.
        """
        import json

        items = {str(k): str(v) for k, v in kwargs.items()}
        s = self.structure
        band_domains: dict[int, dict[str, dict[str, str]]] = self.__dict__.setdefault(
            "_band_domains", {}
        )
        if bidx > self._count:
            raise IndexError("band index out of range")
        if ns and bidx > 0:
            band_domains.setdefault(bidx, {}).setdefault(ns, {}).update(items)
        elif ns:
            s.namespaces.setdefault(ns, {}).update(items)
        elif bidx > 0:
            s.band_tags[bidx - 1].update(items)
        else:
            s.tags.update(items)
        # The GeoTIFF writer gets the other domains as a private creation option.
        domains = [[0, d, v] for d, v in s.namespaces.items() if v and d != "IMAGE_STRUCTURE"]
        domains += [[b, d, v] for b, bd in sorted(band_domains.items()) for d, v in bd.items()]
        if domains and self._out_driver in ("GTiff", "COG"):
            self._options["@METADATA_DOMAINS"] = json.dumps(domains)
        self._dirty = True

    def write_colormap(self, bidx: int, colormap: dict[int, Sequence[int]]) -> None:
        """Sets a band's color table.

        Args:
            bidx: The band (1).
            colormap: Index to `(r, g, b)` or `(r, g, b, a)`.

        Raises:
            ValueError: If the band is not the first one.
        """
        if bidx != 1:
            raise ValueError("terrio writes color tables of the first band only")
        table = {}
        for i, rgba in colormap.items():
            c = [int(v) for v in rgba] + [255]
            table[int(i)] = (c[0], c[1], c[2], c[3])
        self.structure.colormap = table
        self.structure.colorinterp[0] = ColorInterp.palette
        self._dirty = True

    def write_mask(self, mask_array: Any, window: Any = None) -> None:
        """Sets the dataset's validity mask, a per-dataset mask.

        GeoTIFFs save it as GDAL's internal mask (a 1-bit mask image).

        Args:
            mask_array: True/False, or a 2-D array (bool, or uint8 with 0 for invalid).
            window: The window to write.
        """
        if self._mask is None:
            self._mask, spill = self._allocate((self.height, self.width), np.uint8, 255)
            if spill is not None:
                # Filled now: the mask is read whole when the dataset is written.
                spill.complete()
        if mask_array is True or mask_array is np.True_:
            vals: Any = 255
        elif mask_array is False or mask_array is np.False_:
            vals = 0
        else:
            arr = np.asarray(mask_array)
            vals = arr.astype(np.uint8) * 255 if arr.dtype == bool else arr
        if window:
            if isinstance(window, tuple):
                window = Window.from_slices(window[0], window[1], self.height, self.width)
            r, c = int(window.row_off), int(window.col_off)
            self._mask[r : r + int(window.height), c : c + int(window.width)] = vals
        else:
            self._mask[...] = vals
        self._dirty = True

    def write(
        self, arr: Any, indexes: Any = None, window: Any = None, masked: bool = False
    ) -> None:
        """Writes an array to bands.

        Args:
            arr: A 3-D array `(bands, rows, cols)`, or 2-D for a single band index.
            indexes: A band, a sequence of bands, or None for all.
            window: Where to write: a `Window` or ranges; the whole raster by default.
            masked: For masked arrays, write the mask (else masked pixels are filled with
                nodata).

        Raises:
            ValueError: If the shape does not match the bands or the window.
            IndexError: If a band does not exist.
        """
        self._check_open()
        if not hasattr(arr, "__array__") and not isinstance(arr, np.ndarray):
            from terrio.rio.errors import InvalidArrayError

            raise InvalidArrayError("Positional argument arr must be an array-like object")
        if isinstance(arr, np.ma.MaskedArray):
            if masked:
                self.write_mask(~np.ma.getmaskarray(arr), window=window)
                arr = arr.data
            else:
                nd = self.nodatavals
                fill = nd[0] if len(set(nd)) == 1 and nd[0] is not None else None
                arr = arr.filled(fill)
        else:
            arr = np.asanyarray(arr)
        if indexes is None:
            idx = list(self.indexes)
        elif isinstance(indexes, (int, np.integer)):
            idx = [int(indexes)]
            arr = arr[np.newaxis]
        else:
            idx = [int(i) for i in indexes]
        if arr.ndim != 3 or arr.shape[0] != len(idx):
            raise ValueError(
                f"Source shape {arr.shape} is inconsistent with given indexes {len(idx)}"
            )
        for b in idx:
            if b not in self.indexes:
                raise IndexError(f"band index {b} out of range (not in {self.indexes})")
        arr = np.require(arr, dtype=self._buffer_dtype)
        if window:
            if isinstance(window, tuple):
                window = Window.from_slices(window[0], window[1], self.height, self.width)
            x, y = int(window.col_off), int(window.row_off)
            w, h = int(window.width), int(window.height)
        else:
            x, y, w, h = 0, 0, self.width, self.height
        if x < 0 or y < 0 or x + w > self.width or y + h > self.height:
            raise RasterioIOError("Write failed: the window is outside the raster")
        if arr.shape[1:] != (h, w):
            if arr.shape[1] < h or arr.shape[2] < w:
                raise ValueError(f"Source shape {arr.shape} does not match the window {h}x{w}")
            arr = arr[:, :h, :w]
        if self._stream_lock is not None:
            # Taken to look at the stream too: a thread that stops it copies its rows meanwhile.
            with self._stream_lock:
                if self._stream is not None:
                    try:
                        if self._stream.store([b - 1 for b in idx], y, x, h, w, arr):
                            self._dirty = True
                            return
                        self._stop_stream()
                    except BaseException as err:
                        self._write_error = err
                        raise
        if self._data_spill is not None:
            self._data_spill.store([b - 1 for b in idx], y, x, h, w, arr)
        else:
            self._data[[b - 1 for b in idx], y : y + h, x : x + w] = arr
        self._dirty = True

    def write_band(self, bidx: int, src: Any, window: Any = None) -> None:
        """Writes a 2-D array to a band.

        Args:
            bidx: The band.
            src: The array.
            window: Where to write.
        """
        self.write(src, bidx, window=window)

    def build_overviews(
        self, factors: Sequence[int], resampling: Resampling = Resampling.nearest
    ) -> None:
        """Builds overviews, written with the file.

        Args:
            factors: Decimation factors, such as `[2, 4, 8]`.
            resampling: `nearest`, `average`, `rms`, `bilinear`, `cubic`, `cubic_spline`,
                `lanczos`, `mode`, `min` or `max`.

        Raises:
            ValueError: If the resampling method is not supported.
            OverviewCreationError: If more than one overview would be 1x1.
        """
        try:
            name = _OVERVIEW_RESAMPLING[Resampling(resampling)]
        except (KeyError, ValueError):
            raise ValueError(
                "resampling must be one of: "
                + ", ".join(f"Resampling.{r.name}" for r in _OVERVIEW_RESAMPLING)
            ) from None
        shapes = [(-(-self.height // f), -(-self.width // f)) for f in factors]
        if shapes.count((1, 1)) > 1:
            raise OverviewCreationError("Too many overviews levels of 1x1 dimension were requested")
        self._overview_factors = sorted(set(int(f) for f in factors))
        self._overview_resampling = name
        self._overview_sizes = [
            (-(-self.width // f), -(-self.height // f)) for f in self._overview_factors
        ]
        self._dirty = True

    def overviews(self, bidx: int) -> list[int]:
        """The decimation factors of the overviews.

        Args:
            bidx: The band.

        Returns:
            list: The factors.
        """
        if self.mode in ("w", "w+", "r+") and hasattr(self, "_data"):
            return list(self._overview_factors)
        return super().overviews(bidx)

    def update_stats(self, *, stats: Any = None, indexes: Any = None, approx: bool = False) -> None:
        """Accepted for compatibility: terrio does not store statistics.

        Args:
            stats: Unused.
            indexes: Unused.
            approx: Unused.
        """

    def clear_stats(self) -> None:
        """Accepted for compatibility: terrio does not store statistics."""

    # Closing.

    def close(self) -> None:
        """Writes the file (when anything changed) and closes the dataset."""
        if self._closed:
            return
        try:
            if self._dirty and self.mode in ("w", "w+", "r+"):
                self._flush()
        finally:
            self._copy_of = None
            self._release_spill()
            DatasetBase.close(self)

    def _streams_on_flush(self, file_backed: bool | None = None) -> bool:
        """Whether the file is written in rows of blocks (`_write_streaming`) rather than whole.

        A GeoTIFF is, when its pixels are held in a file (larger than the in-memory limit); a
        COG is, without a mask written to the dataset, the source's overviews to copy, or
        overviews built, and with a compression the row writers take. A copy's mask read from
        its source (`_copy_mask`) is written in rows with its pixels.

        Args:
            file_backed: Whether the pixels are held in a file: by default, whether they are
                (a copy written from its source is so only when they would be).

        Returns:
            bool: True when the file is written in rows.
        """
        if file_backed is None:
            file_backed = isinstance(self._data, np.memmap) or self._copy_of is not None
            # A dataset that only spilled because of the below-limit sparse rule falls back to
            # the whole writer if an `.aux.xml` sidecar appeared before close or its nodata now
            # needs a PAM override (such as raw Float32 nodata), preserving whole-writer semantics.
            if (
                file_backed
                and self._copy_of is None
                and self._sparse_only_spill
                and (os.path.exists(self._path + ".aux.xml") or self._needs_nodata_pam())
            ):
                file_backed = False
        cog = self._out_driver == "COG"
        overview_method = str(
            self._options.get("OVERVIEW_RESAMPLING", self._options.get("RESAMPLING", ""))
        ).lower()
        return (
            (file_backed or cog)
            and overview_method not in ("area_matched", "area_matched_mode")
            and (
                self._out_driver == "GTiff"
                or (cog and self._mask is None and "@COPY_SRC_OVERVIEWS" not in self._options)
            )
            and not self._overview_factors
            and not self._overview_data
            and str(self._options.get("COMPRESS", "NONE")).upper()
            in ("NONE", "LZW", "DEFLATE", "ZIP", "ZSTD", "PACKBITS")
        )

    def _mask_to_sidecar(self) -> bool:
        """Whether the dataset's mask goes to a `.msk` sidecar rather than into its file.

        It does in a format without internal masks, in a dataset opened in mode `w` with
        `GDAL_TIFF_INTERNAL_MASK` off, and on update of a dataset whose mask was read from one.

        Returns:
            bool: True for a sidecar.
        """
        return (
            self._mask_in_sidecar
            or self._out_driver not in ("GTiff", "COG")
            or (
                self.mode == "w"
                and os.environ.get("GDAL_TIFF_INTERNAL_MASK", "YES").strip().upper()
                in ("NO", "FALSE", "OFF", "0")
            )
        )

    def _flush(self) -> None:
        """Writes the dataset to its file.

        Raises:
            ResourceLimitError: If a resource policy refuses the write.
            RasterioIOError: If the file cannot otherwise be written.
        """
        if self._write_error is not None:
            raise self._write_error
        if self._zarr_blocks:
            # The store's pixels were written block by block: overviews, resampled from the
            # whole array, would be lost without notice.
            if self._overview_factors or self._overview_data:
                raise RasterioIOError("Zarr overviews are not written block by block")
            if self.structure.colormap or self._mask is not None:
                raise RasterioIOError("a colormap or mask is not written block by block")
            return
        if self.mode == "r+" and _is_remote(self._path):
            # An update is written beside the dataset, then renamed over it, which is local.
            raise RasterioIOError("Write failed: a remote dataset is not updated")
        s = self.structure
        georef, gt, crs = self._georeferencing()
        # The GeoTIFF writer writes `AREA_OR_POINT=Point` as the key RasterPixelIsPoint; other
        # formats have no raster type to write it to. The key needs a CRS (of the dataset or of its
        # GCPs): alone, it would stand for a local CRS, so without one the raster stays PixelIsArea.
        geotiff = self._out_driver.upper() in ("GTIFF", "COG")
        tags = {k: v for k, v in s.tags.items() if geotiff or k != "AREA_OR_POINT"}
        if not crs and str(tags.get("AREA_OR_POINT", "")).lower() == "point":
            del tags["AREA_OR_POINT"]
            warnings.warn(
                "AREA_OR_POINT=Point is not kept: a GeoTIFF's raster type needs a CRS, and the "
                "dataset has none, so it is written as PixelIsArea. Give the dataset a CRS to "
                "keep it.",
                UserWarning,
                stacklevel=3,
            )
        if self._nodatavals is not None and len(set(map(repr, self._nodatavals))) > 1:
            warnings.warn(
                f"The TIFFTAG_GDAL_NODATA only support one value per dataset. This value of "
                f"{self._nodata} will be used for all bands on re-opening",
                stacklevel=3,
            )
        streaming = self._streams_on_flush()
        if self._copy_of is not None and not streaming:
            # A copy given its source to write from no longer writes in rows (unreachable from
            # `shutil.copy`, which writes nothing more to it): its pixels, then, whole, and its
            # source's mask unless one was written to it.
            self._data = np.require(self._copy_of._read_for_copy(), dtype=self._buffer_dtype)
            if self._copy_mask and self._mask is None:
                self._mask = _copy_dataset_mask(self._copy_of)
            self._copy_of = None
        raster: Any = None
        encoded: str | None = None
        if not streaming:
            if self._row_writer is not None:
                encoded = self._complete_rows_sent()
            elif self._stream is not None:
                self._stop_stream()
            if self._data_spill is not None:
                self._data_spill.complete()
            try:
                if encoded is not None:
                    raster = _terrio.Raster._from_pixels_of(
                        encoded, gt, crs or None, self._nodata, tags
                    )
                else:
                    raster = _terrio.Raster.from_array(
                        np.asarray(self._data),
                        gt,
                        crs or None,
                        self._nodata,
                        tags,
                        complex_dtype=getattr(self, "_complex_sample", None),
                        _keep_nodata=True,
                    )
            except (ResourceLimitError, CancelledError):
                raise
            except Exception as err:
                raise RasterioIOError(f"Write failed: {err}") from err
        driver = self._out_driver
        if self._default_rgb and s.colorinterp[:3] != [
            ColorInterp.red,
            ColorInterp.green,
            ColorInterp.blue,
        ]:
            # GDAL makes three or four Byte bands RGB unless PHOTOMETRIC is given, and MINISBLACK
            # once their first three are set otherwise (`GTiffRasterBand::SetColorInterpretation`);
            # the writer keeps those then, where it ignores them under a PHOTOMETRIC=RGB given.
            self._options.pop("PHOTOMETRIC", None)
        opts = dict(self._options)
        if encoded is not None:
            opts["@ENCODED_BLOCKS"] = encoded
        compress = opts.pop("COMPRESS", None)
        band_md = self._band_metadata()
        colormap: list[tuple[int, int, int, int]] | None = None
        if s.colormap:
            n = 65536 if self._dtype == "uint16" else 256
            colormap = [
                s.colormap.get(i, (0, 0, 0, 255)) for i in range(min(n, max(s.colormap) + 1))
            ]
        if not georef:
            opts["GEOREFERENCED"] = "NO"
        extra: dict[str, Any] = {}
        if self._gcps:
            extra["gcps"] = [
                (float(g.col), float(g.row), float(g.x), float(g.y), float(g.z or 0.0))
                for g in self._gcps
            ]
        if self._rpcs is not None:
            extra["rpc"] = self._rpcs.to_tiff_tag()
        # GDAL writes a mask into the GeoTIFF, unless GDAL_TIFF_INTERNAL_MASK says no or the
        # format has no internal masks: then into a `.msk` sidecar.
        # On update, a mask stays where it was (GDAL keeps an internal mask internal).
        sidecar_mask = self._mask is not None and self._mask_to_sidecar()
        if self._mask is not None and not streaming and not sidecar_mask:
            extra["mask"] = np.ascontiguousarray(self._mask, dtype=np.uint8)
            if driver == "COG" and self.mode in ("w", "w+") and not self._mask_has_dataset:
                # rasterio writes a COG through a MEM dataset, whose mask band GDAL creates
                # without a dataset (`MEMRasterBand::CreateMaskBand`): the mask's overviews are
                # then regenerated otherwise than a file's (`mask_levels` in gtiff_write.rs).
                opts["@MASK_WITHOUT_DATASET"] = "YES"
        tmp = self._path + f".tmp-{uuid.uuid4().hex}"
        if streaming and self._row_path is not None:
            tmp = self._row_path
        # An object is replaced by a complete file only, as the writers send it.
        remote = _is_remote(self._path)
        if sidecar_mask and remote:
            raise RasterioIOError("Write failed: a mask in a .msk file is written locally only")
        target = tmp if self.mode == "r+" or (streaming and not remote) else self._path
        # The sidecar mask is written first beside its place, then both files are put in place
        # once the dataset is written: a failure while writing leaves the dataset and its mask as
        # they were (only between the two renames could the dataset be new and its mask old).
        msk_tmp: str | None = None
        existed = not remote and os.path.exists(self._path)
        if streaming:
            try:
                msk_tmp = self._write_mask_sidecar() if sidecar_mask else None
                self._write_streaming(
                    target, gt, crs, tags, compress, opts, band_md, colormap, extra, sidecar_mask
                )
                self._put_in_place(target, msk_tmp, existed, streamed=True)
            except BaseException as err:
                # An interruption (a source's mask or pixels read in a later row) leaves no
                # temporary file either, and is raised as it is.
                for leftover in (tmp, msk_tmp):
                    if leftover and os.path.exists(leftover):
                        os.remove(leftover)
                if not isinstance(err, Exception) or isinstance(
                    err, (ResourceLimitError, CancelledError)
                ):
                    raise
                raise RasterioIOError(f"Write failed: {err}") from err
            self._dirty = False
            return
        try:
            msk_tmp = self._write_mask_sidecar() if sidecar_mask else None
            raster.write(
                target,
                driver=driver,
                compress=compress,
                options=opts,
                band_metadata=band_md if any(band_md) else None,
                colormap=colormap,
                overviews=self._overview_data or self._overview_factors or None,
                overview_resampling=self._overview_resampling,
                **extra,
            )
            self._put_in_place(target, msk_tmp, existed)
        except Exception as err:
            for leftover in (tmp, msk_tmp):
                if leftover and os.path.exists(leftover):
                    os.remove(leftover)
            if isinstance(err, (ResourceLimitError, CancelledError)):
                raise
            raise RasterioIOError(f"Write failed: {err}") from err
        self._dirty = False

    def _complete_rows_sent(self) -> str:
        """Completes the file of the rows sent, whose pixels are read back to write overviews.

        Returns:
            str: The file, whose blocks are those the dataset's file is written with.
        """
        path = self._row_path
        assert path is not None
        try:
            # The writer was created without the nodata value.
            self._send_rest(self._row_writer, False, fast=False)
            self._stream = None
            self._row_writer.close()
            self._data_spill = None
            self._data = np.empty((0, 0, 0), self._dtype)
        except (ResourceLimitError, CancelledError):
            raise
        except Exception as err:
            raise RasterioIOError(f"Write failed: {err}") from err
        return path

    def _georeferencing(self) -> tuple[bool, Sequence[float], str | None]:
        """The geotransform and CRS the file is written with.

        Returns:
            tuple: Whether the dataset is georeferenced, its GDAL geotransform (north-up pixels
            of one unit when it is not) and its CRS as WKT.
        """
        t = self._transform
        georef = not (t == Affine.identity() or [abs(v) for v in t[:6]] == [0, 1, 0, 0, 0, 1])
        gt = t.to_gdal() if georef else (0.0, 1.0, 0.0, float(self.height), 0.0, -1.0)
        crs_obj = self._crs if self._crs is not None else (self._gcp_crs if self._gcps else None)
        return georef, gt, (crs_obj.to_wkt() if crs_obj else None)

    def _band_metadata(self) -> list[dict[str, Any]]:
        """The bands' metadata the writers are given: those that differ from the defaults.

        Returns:
            list: One dictionary per band.
        """
        s = self.structure
        driver = self._out_driver
        opts = self._options
        band_md: list[dict[str, Any]] = []
        defaults = self._new_structure_defaults()
        # JP2 needs the whole role vector: once any role is written, omitted entries mean
        # Undefined rather than the band-count default, so every role is sent explicitly.
        inherited_associations = getattr(self, "_jp2_associations", [])
        explicit_jp2_roles = (
            self._colorinterp_set or bool(inherited_associations)
        ) and _terrio.canonical_driver_name(driver) == "JP2"
        # GDAL 3.13.3 ignores the interpretations set on the first three bands of a YCbCr
        # GeoTIFF it creates: they read red, green and blue, where the writer, as GDAL's
        # CreateCopy, keeps those other than Undefined.
        ycbcr = (
            _terrio.canonical_driver_name(driver) == "GTIFF"
            and opts.get("PHOTOMETRIC", "").upper() == "YCBCR"
        )
        for b in range(self._count):
            md: dict[str, Any] = {}
            if s.descriptions[b]:
                md["description"] = s.descriptions[b]
            if s.scales[b] != 1.0:
                md["scale"] = float(s.scales[b])
            if s.offsets[b] != 0.0:
                md["offset"] = float(s.offsets[b])
            if s.units[b]:
                md["unit"] = s.units[b]
            if s.band_tags[b]:
                md["items"] = dict(s.band_tags[b])
            ci = s.colorinterp[b]
            if (ci != defaults[b] or explicit_jp2_roles) and not (
                (ci == ColorInterp.palette and s.colormap) or (ycbcr and b < 3)
            ):
                md["color_interp"] = _tiff.COLOR_INTERP_NAMES.get(ci, "Undefined")
            if b < len(inherited_associations) and inherited_associations[b] is not None:
                md["color_association"] = inherited_associations[b]
            band_md.append(md)
        return band_md

    def _start_zarr_blocks(self) -> Any:
        """Creates the Zarr store that `_zarr_blocks` datasets write: all of it but the pixels.

        The caller then writes the pixels with the writer's `write_block`, block by block: the
        files are those `_flush` would write from the whole array, as the same options and
        metadata are used.

        Returns:
            terrio._terrio.ZarrWriter: The writer of the store's chunks.

        Raises:
            RasterioIOError: If the store exists or cannot be created, or a colormap or mask is set.
        """
        if self.structure.colormap or self._mask is not None:
            # The whole-array write gives them to the writer; the block writer takes neither.
            raise RasterioIOError("a colormap or mask is not written block by block")
        georef, gt, crs = self._georeferencing()
        opts = dict(self._options)
        compress = opts.pop("COMPRESS", None)
        if not georef:
            opts["GEOREFERENCED"] = "NO"
        band_md = self._band_metadata()
        try:
            return _terrio.ZarrWriter(
                self._path,
                self.width,
                self.height,
                self._count,
                self._dtype,
                gt,
                crs or None,
                self._nodata,
                compress=compress,
                options=opts,
                band_metadata=band_md if any(band_md) else None,
            )
        except (ResourceLimitError, CancelledError):
            raise
        except Exception as err:
            raise RasterioIOError(f"Write failed: {err}") from err

    def _put_in_place(
        self, target: str, msk_tmp: str | None, existed: bool, streamed: bool = False
    ) -> None:
        """Moves a written dataset, and its sidecar mask, to their paths.

        Args:
            target: Where the dataset was written (its path, or a temporary file beside it).
            msk_tmp: The sidecar mask written beside its path, or None (a sidecar left by an
                earlier dataset is then removed, when one is created).
            existed: Whether a file was at the path before the write; the external overviews
                of an earlier file are removed with it, those beside no file are kept.
            streamed: Whether the dataset was written in rows to a temporary file: the `.aux.xml`
                beside its path, over a file, is then the old file's (a whole write replaces it in
                its writer, and may have just written a new one), and goes with the old file too.
        """
        if target != self._path:
            os.replace(target, self._path)
        if msk_tmp is not None:
            os.replace(msk_tmp, self._path + ".msk")
        else:
            self._remove_stale_mask_sidecar()
        # After the mask, so that a removal that fails leaves no new file with an old mask.
        if (
            existed
            and not _is_remote(self._path)
            and self.mode in ("w", "w+")
            and self._out_driver in ("GTiff", "COG")
        ):
            # The old overviews would stand for the new pixels; GDAL 3.13.3 removes them too.
            for ext in (".ovr", ".msk.ovr") + ((".aux.xml",) if streamed else ()):
                if os.path.isfile(self._path + ext):
                    os.remove(self._path + ext)

    def _write_mask_sidecar(self) -> str:
        """Writes the mask as GDAL's `.msk` sidecar of the dataset, beside its path.

        The sidecar is a tiled, Deflate-compressed GeoTIFF without georeferencing, its band the
        per-dataset mask (0 or 255) flagged for every band by `INTERNAL_MASK_FLAGS_<n>=2`, with
        the dataset's overviews, as GDAL writes it; a mask held in a file-backed array is written
        in slabs of rows. The caller moves it into place.

        Returns:
            str: The temporary file written.
        """
        assert self._mask is not None
        target = self._path + ".msk"
        tmp = target + f".tmp-{uuid.uuid4().hex}"
        flags = {f"INTERNAL_MASK_FLAGS_{b}": "2" for b in range(1, self._count + 1)}
        opts = {"TILED": "YES", "GEOREFERENCED": "NO"}
        gt = (0.0, 1.0, 0.0, 0.0, 0.0, 1.0)
        try:
            if isinstance(self._mask, np.memmap) and not self._overview_factors:
                w = _terrio.GeoTiffWriter(
                    tmp,
                    self.width,
                    self.height,
                    1,
                    "uint8",
                    gt,
                    None,
                    None,
                    flags,
                    compress="DEFLATE",
                    options=opts,
                )
                try:
                    n = max(1, (16 << 20) // max(1, self.width))
                    for y in range(0, self.height, n):
                        part = np.asarray(self._mask[y : y + n])
                        w.write(np.where(part != 0, np.uint8(255), np.uint8(0))[np.newaxis])
                except BaseException:
                    with contextlib.suppress(Exception):
                        w.close()
                    raise
                w.close()
            else:
                mask = np.where(np.asarray(self._mask) != 0, np.uint8(255), np.uint8(0))
                m = _terrio.Raster.from_array(mask[np.newaxis], gt, None, None, flags)
                m.write(
                    tmp,
                    driver="GTiff",
                    compress="DEFLATE",
                    options=opts,
                    overviews=self._overview_factors or None,
                    overview_resampling="nearest",
                )
        except BaseException:
            if os.path.exists(tmp):
                os.remove(tmp)
            raise
        return tmp

    def _remove_stale_mask_sidecar(self) -> None:
        """Removes the `.msk` sidecar of an earlier dataset at the path, when one is created.

        Only a dataset created (mode `w`) replaces what was there; an `r+` update leaves a sidecar
        it did not load (per-band masks, another size) as it is.
        """
        stale = self._path + ".msk"
        if self.mode == "w" and os.path.isfile(stale):
            os.remove(stale)

    def _write_streaming(
        self,
        target: str,
        gt: Sequence[float],
        crs: str | None,
        tags: dict[str, str],
        compress: str | None,
        opts: dict[str, str],
        band_md: list[dict[str, Any]],
        colormap: list[tuple[int, int, int, int]] | None,
        extra: dict[str, Any],
        sidecar_mask: bool = False,
    ) -> None:
        """Writes a GeoTIFF, or a COG (overviews computed as rows come), in rows of blocks.

        Args:
            target: The output path.
            gt: The geotransform.
            crs: The CRS as WKT.
            tags: Dataset metadata.
            compress: The compression.
            opts: Creation options.
            band_md: Band metadata.
            colormap: The color table.
            extra: GCPs and RPCs (the mask is the dataset's, or a copy's source's).
            sidecar_mask: Whether the mask goes to a `.msk` sidecar rather than the file.
        """
        cog = self._out_driver == "COG"
        writer = _terrio.CogWriter if cog else _terrio.GeoTiffWriter
        # A copy's mask is its source's, whose rows are read with the pixels'. A mask the dataset
        # was given replaces it, as in a copy written whole: into the file, or to a `.msk`
        # sidecar, with no mask given to the writer.
        copy_mask = self._copy_of is not None and self._copy_mask and self._mask is None
        kw: dict[str, Any] = {"overview_resampling": self._overview_resampling} if cog else {}
        masked = (self._mask is not None or copy_mask) and not sidecar_mask
        header: dict[str, Any] = {
            "compress": compress,
            # The `.aux.xml` the file is read with is beside its path, not beside `target`.
            "options": {**opts, "@FINAL_PATH": self._path},
            "band_metadata": band_md if any(band_md) else None,
            "colormap": colormap,
            "gcps": extra.get("gcps"),
            "rpc": extra.get("rpc"),
            "mask": masked,
        }
        w = self._row_writer
        if w is None:
            w = writer(
                target,
                self.width,
                self.height,
                self._count,
                getattr(self, "_complex_sample", None) or self._dtype,
                tuple(gt),
                crs or None,
                self._nodata,
                tags,
                **header,
                **kw,
            )
        try:
            source = self._copy_of
            if w is self._row_writer:
                # The rows sent are in the file, without their mask.
                assert self._stream is not None
                w._replace_header(tuple(gt), crs or None, self._nodata, tags, **header)
                if masked:
                    assert self._mask is not None
                    for n in range(self._stream.sent):
                        top, bottom = self._stream.span(n)
                        w._write_late_mask(np.ascontiguousarray(self._mask[top:bottom]))
            if self._stream is not None:
                self._send_rest(w, masked, self._can_use_fill_fast_path(w))
            elif (
                source is None
                and not cog
                and self._data_spill is not None
                and self._can_use_fill_fast_path(w)
            ):
                self._write_streaming_spill(w, sidecar_mask)
            else:
                # Read taller source blocks together within a 16 MiB slab budget (or one output
                # tile row), then feed the COG writer a tile row at a time. A whole-image strip
                # taller than a tile row is split in half or smaller; small images can fit in one
                # slab. A JPEG 2000, which keeps none of the tiles it decodes, is read in whole
                # rows of its tiles instead: one row at least, when that row fits in the block
                # cache (`_tile_rows_decoded_once`).
                write_step = self.structure.block_shape[0] if cog and source is not None else 0
                step = write_step
                if step and source is not None:
                    block_rows = max(shape[0] for shape in source.block_shapes)
                    if block_rows > step:
                        row_bytes = self.width * self.count * np.dtype(self._buffer_dtype).itemsize
                        budget_rows = max(step, ((16 * 1024 * 1024 // row_bytes) // step) * step)
                        wanted = math.lcm(step, *(shape[0] for shape in source.block_shapes))
                        if block_rows >= self.height:
                            wanted = max(step, (self.height // 2 // step) * step)
                        step = min(wanted, budget_rows)
                    itemsize = np.dtype(self._buffer_dtype).itemsize
                    step = _tile_rows_decoded_once(source, step, itemsize)
                slabs = (
                    ((y, min(step, self.height - y)) for y in range(0, self.height, step))
                    if step
                    else self._slabs(source)
                )
                for y, n in slabs:
                    if source is None:
                        rows = np.ascontiguousarray(self._rows(y, n))
                    else:
                        part = source._read_for_copy(window=Window(0, y, self.width, n))
                        rows = np.ascontiguousarray(np.require(part, dtype=self._buffer_dtype))
                    m = (
                        None
                        if self._mask is None or sidecar_mask
                        else np.ascontiguousarray(self._mask[y : y + n])
                    )
                    if m is None and copy_mask:
                        m = _copy_dataset_mask(source, Window(0, y, self.width, n))
                    if write_step:
                        # A COG copy, a row of tiles at a time, with its mask's rows. Each tile row
                        # as a view of the slab: the writer copies it (a band-strided view through a
                        # contiguous copy it frees before writing the rows).
                        for start in range(0, n, write_step):
                            stop = start + write_step
                            w.write(rows[:, start:stop, :], None if m is None else m[start:stop])
                    else:
                        w.write(rows, m)
                    del rows
                    if source is not None:
                        del part
        except BaseException:
            # Not closed, which would send an object whose rows were all written before an
            # interruption, nor left to the garbage collector: the traceback keeps the writer.
            w._discard()
            raise
        w.close()

    def _can_use_fill_fast_path(self, writer: Any) -> bool:
        """Whether unwritten `_data_spill` blocks match the row writer's fill value bit for bit."""
        spill = self._data_spill
        if spill is None or writer.block_shape != spill.block:
            return False
        fill = self._nodata if self._nodata is not None else 0.0
        dt = np.dtype(self._buffer_dtype)
        if dt.kind == "c":
            if math.isnan(fill) or fill != 0.0 or math.copysign(1.0, fill) < 0:
                return False
            return spill.fill.tobytes() == np.full((), 0, dt).tobytes()
        if dt.kind in ("i", "u"):
            info = np.iinfo(dt)
            if (
                not math.isfinite(fill)
                or fill != int(fill)
                or not (info.min <= int(fill) <= info.max)
            ):
                return False
            expected = np.full((), int(fill), dt)
        else:
            expected = np.full((), fill, dt)
        return spill.fill.tobytes() == expected.tobytes()

    def _write_streaming_spill(self, w: Any, sidecar_mask: bool) -> None:
        """Streams a `_Spill`-backed GeoTIFF without materializing unwritten blocks."""
        spill = self._data_spill
        assert spill is not None
        bh, bw = spill.block
        written = spill.written
        n_br = written.shape[1]
        planes = w.planes
        has_mask = self._mask is not None and not sidecar_mask
        itemsize = np.dtype(self._buffer_dtype).itemsize
        slab_brs = max(1, (16 << 20) // max(1, self.width * max(self._count, 1) * itemsize * bh))
        row_any = written.any(axis=(0, 2))
        # For pixel-interleaved outputs (`planes == 1`), a block row only needs at least one
        # written band in every block column to take the whole-row `write` path; any unwritten
        # bands in those columns still read as fill from `_Spill`.
        row_covered = written.any(axis=0).all(axis=1) if planes == 1 else written.all(axis=(0, 2))
        br = 0
        while br < n_br:
            if not row_any[br]:
                end = br + 1
                while end < n_br and not row_any[end]:
                    end += 1
                y0 = br * bh
                y1 = min(end * bh, self.height)
                if has_mask:
                    assert self._mask is not None
                    mask_step = max(bh, ((16 << 20) // max(1, self.width) // bh) * bh)
                    for yy in range(y0, y1, mask_step):
                        nn = min(mask_step, y1 - yy)
                        w.write_fill(nn, np.ascontiguousarray(self._mask[yy : yy + nn]))
                else:
                    w.write_fill(y1 - y0)
                br = end
                continue
            if row_covered[br]:
                end = br + 1
                while end < n_br and end - br < slab_brs and row_covered[end]:
                    end += 1
                y0 = br * bh
                n = min(end * bh, self.height) - y0
                rows = np.ascontiguousarray(self._rows(y0, n))
                m = (
                    np.ascontiguousarray(self._mask[y0 : y0 + n])
                    if has_mask and self._mask is not None
                    else None
                )
                w.write(rows, m)
                del rows
                br = end
                continue
            y0 = br * bh
            vh = min(bh, self.height - y0)
            m = (
                np.ascontiguousarray(self._mask[y0 : y0 + vh])
                if has_mask and self._mask is not None
                else None
            )
            blocks: list[tuple[int, int, np.ndarray]] = []
            if planes == 1:
                for bc in np.flatnonzero(written[:, br, :].any(axis=0)):
                    col = int(bc)
                    x0 = col * bw
                    vw = min(bw, self.width - x0)
                    tile = np.ascontiguousarray(spill.window(slice(None), y0, x0, vh, vw))
                    blocks.append((0, col, tile))
            else:
                ps, bcs = np.nonzero(written[:, br, :])
                for p, bc in zip(ps, bcs, strict=True):
                    plane, col = int(p), int(bc)
                    x0 = col * bw
                    vw = min(bw, self.width - x0)
                    tile = np.ascontiguousarray(spill.window([plane], y0, x0, vh, vw))
                    blocks.append((plane, col, tile))
            w.write_block_row(blocks, m)
            del blocks
            br += 1

    def _new_structure_defaults(self) -> list[ColorInterp]:
        """The color interpretations the writer gives the bands when it is not told otherwise.

        A new dataset reports them, and a file written without any set reads them back unless it
        has another number of bands: a WebP leaves out an alpha band that is opaque everywhere,
        an MBTiles archive reads back as four bands, and a PMTiles archive as the bands of its
        tiles, which carry an alpha band. For a
        GeoTIFF or a COG they are the GeoTIFF writer's. `PHOTOMETRIC=RGB` or `YCBCR` makes the
        first three bands red, green and blue. Without `PHOTOMETRIC`, so do three Byte bands,
        or four compressed with WebP: a COG takes none (`_creation_options` drops it), and an
        update passes one only for an RGB file. `ALPHA` makes the last band alpha. The other
        writers take neither option. A JPEG 2000 file is sRGB for three or four bands (red,
        green and blue, then undefined) and grayscale otherwise, which reads back gray for one
        or two bands and undefined for more. A JPEG is gray or RGB, a PNG gray, gray and alpha,
        RGB or RGBA, and a WebP RGB or RGBA. Zarr bands are undefined but a single one, gray;
        GRIB bands are undefined; other formats' are gray, then undefined. `_flush` sends the
        writer each band's interpretation that differs from these (a JPEG 2000 writer every
        band's, once any is set).

        Returns:
            list: One per band.
        """
        n = self._count
        ci = [ColorInterp.gray] + [ColorInterp.undefined] * (n - 1)
        o = self._options
        driver = _terrio.canonical_driver_name(self._out_driver)
        rgb = alpha = False
        if driver in ("GTIFF", "COG"):
            photometric = o.get("PHOTOMETRIC", "").upper()
            if photometric:
                rgb = photometric in ("RGB", "YCBCR")
            else:
                webp = o.get("COMPRESS", "").upper() == "WEBP"
                rgb = self._dtype == "uint8" and (n == 3 or (n == 4 and webp))
            alpha = o.get("ALPHA", "").upper() in ("YES", "NON-PREMULTIPLIED", "PREMULTIPLIED")
        elif driver == "JP2":
            rgb = n in (3, 4)
            if n == 2:
                ci = [ColorInterp.gray] * n
            elif n > 4:
                ci = [ColorInterp.undefined] * n
        elif driver in ("PNG", "WEBP"):
            rgb, alpha = n >= 3, n in (2, 4)
        elif driver == "JPEG":
            rgb = n == 3
        elif driver == "GRIB" or (driver == "ZARR" and n > 1):
            ci = [ColorInterp.undefined] * n
        if rgb and n >= 3:
            ci[:3] = [ColorInterp.red, ColorInterp.green, ColorInterp.blue]
        if alpha and n > 1:
            ci[-1] = ColorInterp.alpha
        return ci


class BufferedDatasetWriter(DatasetWriter):
    """A writer for formats written in one go: the same as `DatasetWriter` in terrio."""


def is_mem_pointer_name(name: Any) -> bool:
    """Whether a name is GDAL's `MEM:::DATAPOINTER=...` syntax for pixels at a memory address.

    Args:
        name: A dataset name.

    Returns:
        bool: True for `MEM:::` names.
    """
    return isinstance(name, str) and name[:6].upper() == "MEM:::"


class MemPointerDataset(DatasetWriter):
    """GDAL's `MEM:::DATAPOINTER=...` dataset: pixels at an address in this process's memory.

    The pixels stay where they are: reads and (in `r+` mode) writes go to that memory, and closing
    writes nothing. As in GDAL 3.10 and later, the `GDAL_MEM_ENABLE_OPEN` option must allow it,
    since such a name makes the process read, and write, whatever memory it points to.
    """

    def __init__(self, name: str, mode: str = "r") -> None:
        """Wraps the memory a `MEM:::` name describes.

        Args:
            name: `MEM:::DATAPOINTER=address,PIXELS=n,LINES=n` and optionally `BANDS`,
                `DATATYPE` (a GDAL name or number), `PIXELOFFSET`, `LINEOFFSET` and `BANDOFFSET`
                (in bytes, as NumPy strides).
            mode: `r`, or `r+` to write to the memory.

        Raises:
            RasterioIOError: If `GDAL_MEM_ENABLE_OPEN` does not allow it, or the name is invalid.
        """
        DatasetBase.__init__(self)
        if _option("GDAL_MEM_ENABLE_OPEN") in ("", "NO", "FALSE", "OFF", "0"):
            raise RasterioIOError(
                "Opening a MEM dataset with the MEM:::DATAPOINTER= syntax is no longer supported "
                "by default for security reasons. If you want to allow it, define the "
                "GDAL_MEM_ENABLE_OPEN configuration option to YES"
            )
        options = {}
        for item in name[6:].split(","):
            key, _, value = item.partition("=")
            options[key.strip().upper()] = value.strip()
        try:
            if not all(options.get(k) for k in ("DATAPOINTER", "PIXELS", "LINES")):
                raise RasterioIOError(
                    "Missing required field (one of DATAPOINTER, PIXELS or LINES). Unable to "
                    "access in-memory array."
                )
            pointer = options["DATAPOINTER"]
            address = int(pointer, 16) if pointer.lower().startswith("0x") else int(pointer)
            width, height = int(options["PIXELS"]), int(options["LINES"])
            count = int(options.get("BANDS") or 1)
            typename = options.get("DATATYPE") or "Byte"
            code = (
                int(typename)
                if typename.isdigit()
                else {k.upper(): v for k, v in typename_rev.items()}.get(typename.upper())
            )
            if not code:
                raise ValueError(typename)
            dtype = np.dtype(dtype_fwd[code])
            pixel = int(options.get("PIXELOFFSET") or dtype.itemsize)
            line = int(options.get("LINEOFFSET") or pixel * width)
            band = int(options.get("BANDOFFSET") or line * height)
            if min(width, height, count) <= 0:
                raise ValueError("empty")
        except (KeyError, TypeError, ValueError):
            raise RasterioIOError(f"Invalid MEM dataset: {name}") from None
        strides = (band, line, pixel)
        # The bytes the strides reach, from the lowest address (offsets may be negative).
        reach = [(n - 1) * s for n, s in zip((count, height, width), strides, strict=True)]
        low = sum(r for r in reach if r < 0)
        size = sum(r for r in reach if r > 0) + dtype.itemsize - low
        buffer = (ctypes.c_char * size).from_address(address + low)
        data: np.ndarray = np.ndarray(
            (count, height, width), dtype, buffer=buffer, offset=-low, strides=strides
        )
        if mode != "r+":
            data.flags.writeable = False
        self.name = self._path = name
        self.mode = mode
        self.driver = self._out_driver = "MEM"
        self.width, self.height, self._count, self._dtype = width, height, count, dtype.name
        self._raster = None
        self._dirty = False
        self._colorinterp_set = False
        self._default_rgb = False
        self._overview_factors = []
        self._overview_resampling = "nearest"
        self._mask = None
        self._spill = []
        self._options = {}
        self._data = data
        self._structure = self._new_structure()
        self._georeferenced = False

    def close(self) -> None:
        """Closes the dataset, dropping its view of the memory: nothing is written."""
        if not self._closed:
            self._data = np.empty((0, 0, 0), self._dtype)
            DatasetBase.close(self)


def _canonical_writer_driver(driver: str) -> str:
    """Resolve writable raster aliases once, before writer policy branches use the name."""
    name = _terrio.canonical_driver_name(driver)
    if name == "VRT":
        raise DriverCapabilityError(
            "VRT datasets reference other files and cannot be opened for pixel writing; "
            "use terrio.rio.shutil.copy() or terrio.mosaic() to build a VRT."
        )
    if name == "COG":
        return "COG"
    for info in _terrio.drivers():
        if (
            info.get("kind") == "raster"
            and info.get("write", True)
            and _terrio.canonical_driver_name(info["name"]) == name
        ):
            return str(info["name"])
    raise DriverCapabilityError(f"Writer does not exist for driver: {driver}")


_BUFFERED_WRITER_DRIVERS = frozenset(
    {"COG", "PNG", "JPEG", "JP2", "AAIGRID", "WEBP", "JXL", "JPEGXL"}
)


def get_writer_for_driver(driver: str) -> type[DatasetWriter]:
    """The writer class for a driver.

    Names are compared as the driver allow-list compares them (`canonical_driver_name`): in any
    case, and with the names of JPEG 2000 drivers, such as the `JP2OpenJPEG` that
    `driver_from_extension` gives `.jp2` paths, as terrio's `JP2`. Surrounding whitespace
    and letter case are ignored, as in the driver allow-list.

    Args:
        driver: The driver's short name.

    Returns:
        type: `BufferedDatasetWriter` for GDAL create-copy-only buffered formats (such as PNG,
            JPEG, COG, JP2, AAIGrid, WebP, JXL), or `DatasetWriter` otherwise.

    Raises:
        DriverCapabilityError: If terrio cannot write the format.
    """
    canonical = _canonical_writer_driver(driver)
    if canonical.upper() in _BUFFERED_WRITER_DRIVERS:
        return BufferedDatasetWriter
    return DatasetWriter


def get_writer_for_path(path: Any, driver: str | None = None) -> type[DatasetWriter]:
    """The writer class for a path.

    Args:
        path: The path.
        driver: The driver's short name.

    Returns:
        type: The writer class.
    """
    resolved = driver or driver_from_extension(
        os.fspath(path) if not isinstance(path, str) else path
    )
    return get_writer_for_driver(resolved)


def _remove_memory_file_dir(path: str, pid: int) -> None:
    """Removes the directory of a `MemoryFile`, in the process that created it only.

    A process forked from the creator holds a copy of the `MemoryFile`: when that copy is
    collected, or the child exits, the directory stays for the creator, which still uses it
    (`multiprocessing`'s finalizers ignore the other processes in the same way).

    Args:
        path: The directory, as `tempfile.mkdtemp` created it.
        pid: The ID of the process that created it.
    """
    if os.getpid() == pid:
        shutil.rmtree(path, ignore_errors=True)


def _extension_from_signature(data: bytes) -> str:
    """The extension of a `MemoryFile` given bytes without a file name or an extension.

    Bytes starting with the signature of PNG, JPEG, WebP, JPEG 2000 or GRIB (including a GRIB
    message after a WMO bulletin header in the first 1,024 bytes) are named for their format so
    readers do not treat them as TIFF; any others default to `.tif`.

    Args:
        data: The bytes.

    Returns:
        str: `.png`, `.jpg`, `.webp`, `.jp2`, `.grib2` or `.tif`.
    """
    if data.startswith(b"\x89PNG\r\n\x1a\n"):
        return ".png"
    if data.startswith(b"\xff\xd8\xff"):
        return ".jpg"
    if data.startswith(b"RIFF") and data[8:12] == b"WEBP":
        return ".webp"
    if data.startswith(b"\x00\x00\x00\x0cjP  \r\n\x87\n") or data.startswith(b"\xff\x4f\xff\x51"):
        return ".jp2"
    if data.startswith((b"II*\x00", b"MM\x00*", b"II+\x00", b"MM\x00+")):
        return ".tif"
    if data.startswith(b"GRIB"):
        return ".grib2"
    head = data[:1024]
    pos = head.find(b"GRIB")
    while pos != -1 and pos + 8 <= len(head):
        edition = head[pos + 7]
        if edition == 2 and pos + 16 <= len(head):
            msg_len = int.from_bytes(head[pos + 8 : pos + 16], "big")
            if 16 <= msg_len <= len(data) - pos:
                return ".grib2"
        elif edition == 1:
            msg_len = int.from_bytes(head[pos + 4 : pos + 7], "big")
            if 8 <= msg_len <= len(data) - pos:
                return ".grib2"
        pos = head.find(b"GRIB", pos + 1)
    return ".tif"


class MemoryFile:
    """A file in memory: bytes to open as a dataset, or a dataset to write into bytes.

    The bytes are kept in a directory of their own under the temporary directory (`TMPDIR`),
    removed when the file is closed or, if it never is, when it is garbage-collected or the
    interpreter exits: rasterio's `MemoryFile` (GDAL's `/vsimem/`) leaves nothing on disk. A
    dataset opened from the file keeps it until the dataset is closed or dropped too, as
    rasterio's datasets read on when their `MemoryFile` is dropped.

    Example::

        with MemoryFile(data) as memfile:
            with memfile.open() as src:
                array = src.read()
    """

    def __init__(
        self,
        file_or_bytes: Any = None,
        dirname: str | None = None,
        filename: str | None = None,
        ext: str | None = None,
    ) -> None:
        """Creates the file.

        Args:
            file_or_bytes: Initial contents: bytes, or a file object to read them from.
            dirname: Unused.
            filename: The file's name (its extension tells the format).
            ext: The extension when no file name is given. By default, the extension of the
                format the bytes start with: `.png`, `.jpg`, `.webp`, `.jp2` or `.grib2` for PNG,
                JPEG, WebP, JPEG 2000 or GRIB bytes, and `.tif` for any other bytes or none.
        """
        if file_or_bytes is not None and hasattr(file_or_bytes, "read"):
            file_or_bytes = file_or_bytes.read()
        self._dir = tempfile.mkdtemp(prefix="terrio-memfile-")
        # Removes this directory, captured here, and nothing else (a `filename` may name a path
        # outside it). Registered before anything is written, so that a constructor failing past
        # this point leaves nothing either; called once: by `close()`, by the collection of the
        # file, or at exit (the finalizers still alive then are called).
        self._finalizer = weakref.finalize(self, _remove_memory_file_dir, self._dir, os.getpid())
        data = None if file_or_bytes is None else bytes(file_or_bytes)
        if ext is None:
            ext = ".tif" if data is None else _extension_from_signature(data)
        filename_str = os.fsdecode(filename) if filename is not None else None
        name = (
            filename_str
            or f"{uuid.uuid4().hex}{ext if ext.startswith('.') or not ext else '.' + ext}"
        )
        if filename_str is not None:
            normalized = filename_str.replace("\\", "/")
            if (
                os.path.isabs(filename_str)
                or os.path.isabs(normalized)
                or os.path.splitdrive(filename_str)[0]
                or ".." in normalized.split("/")
            ):
                raise ValueError(
                    f"MemoryFile filename must stay inside the memory file directory: {filename!r}"
                )
        candidate = os.path.join(self._dir, name)
        root_real = os.path.realpath(self._dir)
        cand_real = os.path.realpath(candidate)
        if os.path.commonpath([root_real, cand_real]) != root_real or cand_real == root_real:
            raise ValueError(
                f"MemoryFile filename must stay inside the memory file directory: {filename!r}"
            )
        parent = os.path.dirname(candidate)
        if parent != self._dir:
            os.makedirs(parent, exist_ok=True)
        self.name = candidate
        self._pos = 0
        self.closed = False
        if data is not None:
            with open(self.name, "wb") as f:
                f.write(data)

    def exists(self) -> bool:
        """Whether the file has contents.

        Returns:
            bool: True when written.
        """
        return os.path.exists(self.name)

    def __len__(self) -> int:
        """The size in bytes.

        Returns:
            int: The size.
        """
        return os.path.getsize(self.name) if self.exists() else 0

    def getbuffer(self) -> memoryview:
        """The contents.

        Returns:
            memoryview: The bytes.
        """
        with open(self.name, "rb") as f:
            return memoryview(f.read())

    def read(self, size: int = -1) -> bytes:
        """Reads bytes from the current position.

        Args:
            size: The number of bytes, or -1 for the rest.

        Returns:
            bytes: The bytes.
        """
        if not self.exists():
            return b""
        with open(self.name, "rb") as f:
            f.seek(self._pos)
            data = f.read(size)
        self._pos += len(data)
        return data

    def write(self, data: bytes) -> int:
        """Writes bytes at the current position.

        Args:
            data: The bytes.

        Returns:
            int: The number of bytes written.
        """
        mode = "r+b" if self.exists() else "wb"
        with open(self.name, mode) as f:
            f.seek(self._pos)
            f.write(data)
        self._pos += len(data)
        return len(data)

    def seek(self, offset: int, whence: int = 0) -> int:
        """Moves the position.

        Args:
            offset: The offset.
            whence: 0 (start), 1 (current) or 2 (end).

        Returns:
            int: The new position.
        """
        base = {0: 0, 1: self._pos, 2: len(self)}[whence]
        self._pos = base + offset
        return self._pos

    def tell(self) -> int:
        """The current position.

        Returns:
            int: The position.
        """
        return self._pos

    def open(
        self,
        driver: str | None = None,
        width: Any = None,
        height: Any = None,
        count: Any = None,
        crs: Any = None,
        transform: Any = None,
        dtype: Any = None,
        nodata: Any = None,
        sharing: bool = False,
        **kwargs: Any,
    ) -> DatasetReader:
        """Opens the file as a dataset: for reading when it has contents, else for writing.

        Args:
            driver: The format, for writing.
            width: The number of columns, for writing.
            height: The number of rows.
            count: The number of bands.
            crs: The CRS.
            transform: The transform.
            dtype: The data type.
            nodata: The nodata value.
            sharing: Unused.
            **kwargs: Creation options.

        Returns:
            DatasetReader: The dataset (a `DatasetWriter` when writing).

        Raises:
            OSError: If the file is closed.
        """
        if self.closed:
            raise OSError("I/O operation on closed file.")
        if self.exists() and len(self) > 0:
            return self._held_by(DatasetReader(self.name, driver=driver))
        resolved_driver = driver or driver_from_extension(self.name)
        writer_cls = get_writer_for_driver(resolved_driver)
        return self._held_by(
            writer_cls(
                self.name,
                "w+",
                driver=resolved_driver,
                width=width,
                height=height,
                count=count,
                crs=crs,
                transform=transform,
                dtype=dtype,
                nodata=nodata,
                **kwargs,
            )
        )

    def _held_by(self, dataset: DatasetReader) -> DatasetReader:
        """Makes a dataset opened from this file hold it until the dataset is closed.

        The file is in the dataset's exit stack, which closing the dataset empties: a file dropped
        without being closed keeps its directory while the dataset is open and referenced (a
        writer writes its file there when closed), and loses it once the dataset is closed or
        dropped too.

        Args:
            dataset: The dataset.

        Returns:
            DatasetReader: The dataset.
        """
        dataset._from_memory_file = True
        dataset._env.enter_context(contextlib.nullcontext(self))
        return dataset

    def close(self) -> None:
        """Deletes the file and its directory (closing again does nothing)."""
        self.closed = True
        self._finalizer()

    def __enter__(self) -> MemoryFile:
        """Enters a `with` block.

        Returns:
            MemoryFile: The file.
        """
        return self

    def __exit__(self, *args: object) -> None:
        """Deletes the file.

        Args:
            *args: Exception details.
        """
        self.close()


class ZipMemoryFile(MemoryFile):
    """A zip archive in memory, whose members open as datasets."""

    def __init__(self, file_or_bytes: Any = None) -> None:
        """Creates the archive.

        Args:
            file_or_bytes: The archive's bytes.
        """
        super().__init__(file_or_bytes, ext=".zip")

    def open(  # type: ignore[override]
        self, path: str, driver: str | None = None, sharing: bool = False, **kwargs: Any
    ) -> DatasetReader:
        """Opens a member of the archive.

        Args:
            path: The member's path in the archive.
            driver: Unused.
            sharing: Unused.
            **kwargs: Unused.

        Returns:
            DatasetReader: The dataset.
        """
        return self._held_by(DatasetReader(f"{self.name}!{path.lstrip('/')}"))


# rasterio defines Cython base classes in `rasterio._io` and re-exports them from `rasterio.io`
# for `isinstance` checks (`DatasetReaderBase` covers readers, writers and `WarpedVRT`;
# `DatasetWriterBase` covers writers; `BufferedDatasetWriterBase` covers buffered writers;
# `MemoryFileBase` covers `MemoryFile` and `ZipMemoryFile`). Terrio's classes already form that
# inheritance hierarchy, so alias the base names to them.
DatasetReaderBase = DatasetReader
DatasetWriterBase = DatasetWriter
BufferedDatasetWriterBase = BufferedDatasetWriter
MemoryFileBase = MemoryFile

__all__ = [
    "BufferedDatasetWriter",
    "BufferedDatasetWriterBase",
    "DatasetReader",
    "DatasetReaderBase",
    "DatasetWriter",
    "DatasetWriterBase",
    "MemoryFile",
    "MemoryFileBase",
    "Statistics",
    "ZipMemoryFile",
    "check_dtype",
    "driver_from_extension",
    "get_writer_for_driver",
    "get_writer_for_path",
]
