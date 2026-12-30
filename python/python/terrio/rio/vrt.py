# SPDX-FileCopyrightText: Copyright (c) 2004, Frank Warmerdam <warmerdam@pobox.com>
# SPDX-FileCopyrightText: Copyright (c) 2008-2013, Even Rouault <even dot rouault at spatialys.com>
# SPDX-FileCopyrightText: Copyright (c) 2003, Frank Warmerdam <warmerdam@pobox.com>
# SPDX-FileCopyrightText: Copyright (c) 2007-2012, Even Rouault <even dot rouault at spatialys.com>
# SPDX-FileCopyrightText: Copyright (c) 1998, Frank Warmerdam
# SPDX-FileCopyrightText: Copyright (c) 2007-2014, Even Rouault <even dot rouault at spatialys.com>
# SPDX-FileCopyrightText: Copyright (c) 1998, 2003, Frank Warmerdam
# SPDX-FileCopyrightText: Copyright (c) 1999, Frank Warmerdam
# SPDX-FileCopyrightText: Copyright (c) 2007-2013, Even Rouault <even dot rouault at spatialys.com>
# SPDX-FileCopyrightText: Copyright (c) 2007, Frank Warmerdam
# SPDX-FileCopyrightText: Copyright (c) 2008-2012, Even Rouault <even dot rouault at spatialys.com>
# SPDX-FileCopyrightText: Copyright (c) 2013-2021, Mapbox
# SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
# SPDX-License-Identifier: MIT AND BSD-3-Clause
#
# Derived from (translated to Python and modified):
#   GDAL v3.12.1:
#     frmts/vrt/vrtwarped.cpp
#     alg/gdalwarpoperation.cpp
#     gcore/rasterio.cpp
#     gcore/gdaldataset.cpp
#     gcore/gdal_misc.cpp
#     gcore/gdalnodatamaskband.cpp
#   rasterio 1.5.2:
#     rasterio/_warp.pyx

"""`WarpedVRT`: a dataset reprojected on the fly, as rasterio's (GDAL's `VRTWarpedDataset`).

Reads follow GDAL 3.12's code paths so that pixels are GDAL's:

- the grid is the one rasterio asks GDAL for (`WarpedVRTReaderBase.__init__`): given, scaled, or
  `GDALSuggestedWarpOutput()`'s;
- implicit overviews are built from the source's as `VRTWarpedDataset::CreateImplicitOverview()`
  builds them, and chosen as `GDALBandGetBestOverviewLevel2()` (dataset reads) and
  `VRTWarpedRasterBand::GetBestOverviewLevel()` (band reads) choose them;
- a read is dispatched as `VRTWarpedDataset::IRasterIO()` dispatches it: a whole-image read of all
  the warped bands is warped straight into the buffer's grid, other reads are assembled from
  warped blocks (`VRTWarpedDataset::ProcessBlock()`, 512 x 128) and resampled as
  `GDALRasterBand::IRasterIO()` does;
- each region (block or read) is one `GDALWarpOperation::WarpRegionToBuffer()`: the source window
  `ComputeSourceWindow()` gives, read from the source level with the source dataset's own window
  reads, warped through GDAL's approximate transformer (`terrio._terrio.RegionWarp`).

The source is never read whole; warped blocks are kept in a bounded cache.
"""

from __future__ import annotations

from collections import OrderedDict
from collections.abc import Callable
from contextvars import ContextVar
from typing import Any

import numpy as np
from affine import Affine

from terrio import _terrio
from terrio._cancel import _check_cancelled, _ProgressTracker, _validate_progress
from terrio.rio._resample import best_overview, gdal_cast, raster_io
from terrio.rio._tiff import Structure
from terrio.rio.crs import CRS
from terrio.rio.dtypes import dtype_fwd, typename_rev
from terrio.rio.enums import ColorInterp, MaskFlags, Resampling
from terrio.rio.errors import CRSError, RasterioIOError, WarpedVRTError, WarpOptionsError
from terrio.rio.io import _READER_READ_LEVEL, DatasetReader, _sum_scale
from terrio.rio.transform import compose
from terrio.rio.warp import (
    _WARP_NAMES,
    _crs_text,
    _gcp_args,
    _operation_args,
    _rpc_args,
    calculate_default_transform,
)

# rasterio's `DEFAULT_NODATA_FLAG`: "the source dataset's nodata value".
_DEFAULT: Any = object()

# Active progress tracker for the current `WarpedVRT.read()` call.
_VRT_PROGRESS: ContextVar[_ProgressTracker | None] = ContextVar(
    "_terrio_vrt_progress", default=None
)

# Warped blocks kept per VRT, in bytes (GDAL keeps them in its block cache).
_BLOCK_CACHE_BYTES = 64 * 1024 * 1024

# `GDALWarpOptions::dfWarpMemoryLimit` when rasterio passes 0: GDAL's default, 64 MB.
_WARP_MEMORY = 64.0 * 1024 * 1024

# Resampling methods `GDALDataset::IRasterIO()` resamples at the dataset level.
_KERNELS = (Resampling.bilinear, Resampling.cubic, Resampling.cubic_spline, Resampling.lanczos)

# The source types whose warped VRT type `_terrio.warped_vrt_type` resolves, by GDAL name.
_WORKING_TYPES = frozenset(
    ("Byte", "Int8", "UInt16", "Int16", "UInt32", "Int32", "UInt64", "Int64", "Float32", "Float64")
)


class _Grid:
    """A warped grid: the VRT, one of its implicit overviews, or a grid at a read's buffer size.

    Attributes:
        level: The source level it is warped from: None (full resolution) or an overview index.
        gt: The grid's geotransform, in GDAL's order.
        width: The width.
        height: The height.
        ovr: The implicit overview it is (an index), None for the VRT itself or a rescaled grid.
        full: Whether it is the VRT itself (the only grid with overviews).
        scale: With `sum`, the full-resolution pixels each source pixel warped counts for.
    """

    __slots__ = ("level", "gt", "width", "height", "ovr", "full", "scale", "bx", "by")

    def __init__(
        self,
        level: int | None,
        gt: tuple[float, ...],
        width: int,
        height: int,
        ovr: int | None = None,
        full: bool = False,
        scale: float = 1.0,
    ) -> None:
        self.level, self.gt, self.width, self.height = level, tuple(gt), width, height
        self.ovr, self.full, self.scale = ovr, full, scale
        # The VRTWarpedDataset constructor's default block size.
        self.bx, self.by = min(width, 512), min(height, 128)

    def key(self) -> tuple[Any, ...]:
        """What identifies the grid's warped pixels.

        Returns:
            tuple: The source level, geotransform, size and scale.
        """
        return (self.level, self.gt, self.width, self.height, self.scale)

    def rescaled(self, width: int, height: int) -> _Grid:
        """The same warp at another size (`RescaleDstGeoTransform()`).

        Args:
            width: The new width.
            height: The new height.

        Returns:
            _Grid: The grid.
        """
        g = list(self.gt)
        fx = float(self.width) / width
        fy = float(self.height) / height
        g[1] *= fx
        g[2] *= fy
        g[4] *= fx
        g[5] *= fy
        return _Grid(self.level, tuple(g), width, height, scale=self.scale)


class WarpedVRT(DatasetReader):
    """A read-only view of a dataset reprojected into another CRS or grid, as rasterio's.

    rasterio's `WarpedVRT` is GDAL's warped VRT, whose reads this one follows.
    Reduced reads with `sum` resampling are an exception, described below.
    Pixels are warped when they are read, region by region, from the windows of the source (or
    of its overviews) each region needs. With `sum` resampling, a reduced read of the whole VRT,
    of any of its bands, is warped straight into a grid of the buffer's size from the source's
    overview that the read's implicit overview is warped from (or from the full resolution when it
    takes none), each of whose pixels counts for the source pixels it stands for, so that the sum
    estimates the source's total. A source opened at an overview level (`overview_level`) counts
    its pixels the same way. A reduced read of a window can take an implicit overview, whose
    pixels are comparable with the VRT's, or resample the VRT's pixels, so its sum is not the
    source's: read the window at full size for its total. For every resampling method, a region
    whose source window's working memory exceeds `warp_mem_limit` (64 MB by default) is warped
    a part at a time, each part from its own window, halved until each fits, so that a reduced
    read of a large source without overviews holds one part's window at a time (and with
    grid-invariant sampling, the default, produces the same pixels bit for bit). Several bands
    with source and output nodata values are warped whole, as are a single-pixel region (which
    cannot be subdivided further) and a region one of whose halves cannot be transformed. These
    exceptions can exceed `warp_mem_limit` or be refused by the sum budget. A `sum` read one of
    whose windows would hold more than `TERRIO_WARP_SUM_MAX_BYTES` (4 GiB by default) raises
    `ResourceLimitError` before that region's windows are read. A `sum` warps a window in the
    source's type when `dtype` holds every value of it (uint16 or float32 in float64); otherwise
    the window is converted first and counts in both types.
    """

    # A private hook for tests: called with the level, the source window and whether the window
    # is read and warped without leaving Rust (`_raster_window`), for each window a region reads.
    # It stays in the class because nothing else shows which path a window takes (replacing
    # `_read_level` to watch the windows would send them down the Python path); unset, it costs
    # one attribute check per window.
    _window_hook: Any = None

    def __init__(
        self,
        src_dataset: Any,
        src_crs: Any = None,
        crs: Any = None,
        resampling: Resampling = Resampling.nearest,
        tolerance: float = 0.125,
        src_nodata: Any = _DEFAULT,
        nodata: Any = _DEFAULT,
        width: int | None = None,
        height: int | None = None,
        src_transform: Affine | None = None,
        transform: Affine | None = None,
        init_dest_nodata: bool = True,
        src_alpha: int = 0,
        dst_alpha: int = 0,
        add_alpha: bool = False,
        warp_mem_limit: int = 0,
        dtype: Any = None,
        grid_invariant: bool | None = None,
        periodic_longitude: bool | None = None,
        progress: Callable[[float], Any] | None = None,
        **warp_extras: Any,
    ) -> None:
        """Creates the view.

        Args:
            src_dataset: The source dataset (opened for reading).
            src_crs: The source CRS, overriding the dataset's.
            crs: The output CRS; by default, the source's.
            resampling: The warp's resampling method.
            tolerance: The approximate transformer's maximum error, in source pixels (0: exact).
            src_nodata: The source nodata value, overriding the dataset's (None: none).
            nodata: The output nodata value; by default, the source nodata value.
            width: The output width (with `height`).
            height: The output height.
            src_transform: The source transform, overriding the dataset's.
            transform: The output transform (with `width` and `height`).
            init_dest_nodata: Initialize the output to the nodata value (else 0).
            src_alpha: A source band to use as alpha (by default, the source's alpha band).
            dst_alpha: An output band to write the alpha to.
            add_alpha: Add an alpha band to the output (and drop the output nodata value).
            warp_mem_limit: The warp's memory limit, in MB (0: GDAL's default, 64 MB).
            dtype: The working and output data type; by default, the source's.
            grid_invariant: Keep values independent of windows (default); False reproduces
                GDAL's chunk-dependent sampling. None follows TERRIO_WARP_GRID.
            periodic_longitude: Wrap interpolation across the stored edge of a geographic source
                covering one turn of longitude (default); False keeps it inside the stored
                columns, for fields that are not continuous across that edge.
            progress: Optional default progress callback for `read()` calls on this VRT, called
                synchronously with a nondecreasing fraction in `[0, 1]`. Returning `None` or a
                truthy value continues; returning a falsy value other than `None` cancels the
                read with `terrio.errors.CancelledError`.
            **warp_extras: GDAL warp options; `init_dest` is honoured, others are ignored.
                GDAL's transformer options too: a source with neither a geotransform nor GCPs
                is warped by its RPCs (`SRC_METHOD="RPC"` forces them), with the `RPC_*`
                options (`RPC_HEIGHT`, `RPC_DEM`...); `MAX_GCP_ORDER` and `SRC_METHOD` with GCPs;
                `ALLOW_BALLPARK`, `ONLY_BEST` and `PROMOTE_TO_3D`.

        Raises:
            ValueError: If the resampling method is not supported.
            WarpOptionsError: If an alpha band is added to a source that has one, or if
                `src_alpha` is not one of the source's bands.
            WarpedVRTError: If RPC positions are said to be in a CRS other than WGS 84.
        """
        super(DatasetReader, self).__init__()
        try:
            rs = Resampling(resampling)
            if rs == Resampling.gauss:
                raise ValueError
            self._warp_name = _WARP_NAMES[rs]
        except (ValueError, KeyError):
            raise ValueError(
                "resampling must be one of: "
                + ", ".join(f"Resampling.{r.name}" for r in Resampling if r in _WARP_NAMES)
            ) from None
        self.src_dataset = src_dataset
        self.name = f"WarpedVRT({src_dataset.name})"
        self.mode = "r"
        self.driver = "VRT"
        self.resampling = rs
        self.tolerance = tolerance
        self.grid_invariant = grid_invariant
        # Read-only (see the property): the warpers cached by grid are built with it.
        self._periodic_longitude = periodic_longitude
        self._progress = _validate_progress(progress)
        self.src_crs = CRS.from_user_input(src_crs) if src_crs is not None else src_dataset.crs
        self.src_transform = src_transform or src_dataset.transform
        # A source georeferenced by GCPs alone: rasterio takes their CRS when none is given.
        src_gcps, gcp_crs = src_dataset.gcps
        gcp_only = bool(src_gcps) and src_dataset.transform.almost_equals(Affine.identity())
        if (
            self.src_crs is None
            and gcp_only
            and self.src_transform.almost_equals(Affine.identity())
        ):
            self.src_crs = gcp_crs
        self.src_nodata = src_dataset.nodata if src_nodata is _DEFAULT else src_nodata
        self.dst_nodata = self.src_nodata if nodata is _DEFAULT else nodata
        self.dst_width, self.dst_height, self.dst_transform = width, height, transform
        self.warp_extras = dict(warp_extras)
        if init_dest_nodata is True and "init_dest" not in warp_extras:
            self.warp_extras["init_dest"] = "NO_DATA" if self.dst_nodata is not None else "0"
        self.working_dtype = dtype
        self.dst_crs = CRS.from_user_input(crs) if crs is not None else self.src_crs

        # A source georeferenced by RPCs: GDALCreateGenImgProjTransformer2() takes them when the
        # dataset has neither a geotransform nor GCPs (or with SRC_METHOD=RPC), their positions in
        # WGS 84 unless the source CRS is given (SRC_SRS).
        extras = {str(k).upper(): v for k, v in self.warp_extras.items()}
        method = str(extras.get("SRC_METHOD", "")).upper()
        src_rpcs = getattr(src_dataset, "rpcs", None)
        no_geotransform = src_dataset.transform.almost_equals(Affine.identity())
        rpc_georef = bool(src_rpcs) and (
            method == "RPC" or (method == "" and not gcp_only and no_geotransform)
        )
        self._warp_rpc: dict[str, Any] | None = None
        self._rpc_crs: CRS | None = None
        if rpc_georef:
            self._rpc_crs = CRS.from_epsg(4326)
        # A source with no CRS is warped by its geotransform, read in the destination CRS; with
        # no geotransform either (and no RPCs), there is nothing to place it by. A `src_transform`
        # places it only on a grid given in full: the other grids come from the dataset's own
        # geotransform, as rasterio's (GDALAutoCreateWarpedVRTEx() does not see the override).
        if (
            self.src_crs is None
            and not rpc_georef
            and (
                self.src_transform.almost_equals(Affine.identity())
                or (no_geotransform and not (transform is not None and width and height))
            )
        ):
            raise CRSError("A CRS is required")

        # Alpha bands, as rasterio sets them up.
        src_count = src_dataset.count
        src_alpha_band = dst_alpha_band = 0
        for b in src_dataset.indexes:
            if src_dataset.colorinterp[b - 1] == ColorInterp.alpha:
                src_alpha_band = dst_alpha_band = b
        if add_alpha:
            if src_alpha_band:
                raise WarpOptionsError(
                    "The VRT already has an alpha band, adding a new one is not supported"
                )
            dst_alpha_band = src_count + 1
            self.dst_nodata = None
        if dst_alpha:
            dst_alpha_band = dst_alpha
        if src_alpha:
            # One check for every read, whichever path it takes (`_raster_window`).
            if not 0 < src_alpha <= src_count:
                raise WarpOptionsError(
                    f"src_alpha {src_alpha} is not a source band (1-{src_count})"
                )
            src_alpha_band = src_alpha
        self._src_alpha = src_alpha_band
        self._dst_alpha = dst_alpha_band
        self._src_count = src_count

        # The grid: rasterio's four cases.
        src_gt = self.src_transform
        self._warp_gcps: dict[str, Any] | None = None
        # The RPC transformer's options, as rasterio passes the warp extras: names upper-cased.
        # (rasterio 1.5.0 upper-cases their values too, the path of RPC_DEM included, which a
        # case-sensitive file system then fails to open: the path is kept as given here.)
        rpc_options = {k: v for k, v in extras.items() if k.startswith("RPC_")}
        self._operation = _operation_args(extras)
        if transform is None and (not width or not height) and rpc_georef:
            # GDALAutoCreateWarpedVRTEx() on a dataset with RPCs: its transformer, and so the grid
            # (GDALSuggestedWarpOutput(), WGS 84 when no CRS is given), uses them.
            if self.src_crs is not None and self.src_crs.to_epsg() != 4326:
                raise WarpedVRTError("terrio.rio warps RPCs to WGS 84 longitudes and latitudes")
            self._warp_rpc = _rpc_args(src_rpcs, rpc_options)
            t, w, h = calculate_default_transform(
                self._rpc_crs,
                self.dst_crs if self.dst_crs is not None else self._rpc_crs,
                src_dataset.width,
                src_dataset.height,
                rpcs=src_rpcs,
                **rpc_options,
                **self._operation,
            )
        elif transform is None and (not width or not height) and gcp_only:
            # GDALAutoCreateWarpedVRTEx() on a dataset with GCPs and no geotransform: its
            # transformer, and so the grid, uses the GCPs (src_transform plays no part).
            options = {
                k: v
                for k, v in self.warp_extras.items()
                if k.upper() in ("MAX_GCP_ORDER", "SRC_METHOD")
            }
            self._warp_gcps = _gcp_args(src_gcps, options)
            t, w, h = calculate_default_transform(
                self.src_crs,
                self.dst_crs,
                src_dataset.width,
                src_dataset.height,
                gcps=src_gcps,
                **options,
                **self._operation,
            )
        elif transform is None and (not width or not height):
            # GDALAutoCreateWarpedVRTEx(): GDALSuggestedWarpOutput() around the source, whose
            # own geotransform (rotation included, unlike its bounds) the transformer uses.
            gt, w, h = _terrio.suggested_grid(
                src_dataset.width,
                src_dataset.height,
                src_dataset.transform.to_gdal(),
                _crs_text(self.src_crs if self.src_crs is not None else self.dst_crs),
                _crs_text(self.dst_crs),
                transform_options=self._operation,
            )
            t = Affine.from_gdal(*gt)
            src_gt = src_dataset.transform
        elif transform is not None and width and height:
            t, w, h = transform, int(width), int(height)
        elif transform is None and self.src_crs == self.dst_crs:
            t = compose(
                self.src_transform,
                Affine.scale(
                    src_dataset.width / width,
                    src_dataset.height / height,  # type: ignore[operator]
                ),
            )
            w, h = int(width), int(height)  # type: ignore[arg-type]
        elif transform is None and rpc_georef:
            # rasterio's case 3 with RPCs: the grid from them (with every warp extra as a
            # transformer option), scaled to the size; the warp then uses the source transform.
            t, dw, dh = calculate_default_transform(
                self._rpc_crs,
                self.dst_crs if self.dst_crs is not None else self._rpc_crs,
                src_dataset.width,
                src_dataset.height,
                rpcs=src_rpcs,
                **rpc_options,
                **self._operation,
            )
            t = compose(t, Affine.scale(dw / width, dh / height))  # type: ignore[operator]
            w, h = int(width), int(height)  # type: ignore[arg-type]
        elif transform is None:
            left, bottom, right, top = src_dataset.bounds
            t, dw, dh = calculate_default_transform(
                self.src_crs,
                self.dst_crs,
                src_dataset.width,
                src_dataset.height,
                left,
                bottom,
                right,
                top,
                **self._operation,
            )
            t = compose(t, Affine.scale(dw / width, dh / height))  # type: ignore[operator]
            w, h = int(width), int(height)  # type: ignore[arg-type]
        else:
            # A transform without a size (rasterio raises): the suggested size, on that transform.
            left, bottom, right, top = src_dataset.bounds
            _, w, h = calculate_default_transform(
                self.src_crs,
                self.dst_crs,
                src_dataset.width,
                src_dataset.height,
                left,
                bottom,
                right,
                top,
                **self._operation,
            )
            t = transform
        self._transform = t
        self.width, self.height = int(w), int(h)
        self._crs = self.dst_crs
        self._warp_src_gt = tuple(src_gt.to_gdal())

        # Bands: the source's (`CopyCommonInfoFrom()`), then the alpha band.
        n = max(src_count, dst_alpha_band)
        self._count = n
        self._nodata = None if self.dst_nodata is None else float(self.dst_nodata)
        src_nd = None if self.src_nodata is None else float(self.src_nodata)
        # The nodata values the warp uses (GDAL's `padfSrcNoDataReal` and `padfDstNoDataReal`) and
        # its `INIT_DEST`: rasterio's, but `GDALAutoCreateWarpedVRTEx()` (rasterio's grid from
        # GDAL, its case 4) gives a warp without either and without a source alpha band the source
        # bands' own nodata values, when not every band's type misses its value; and then
        # `INIT_DEST=NO_DATA` unless set. The VRT's bands still get rasterio's nodata value.
        self._warp_src_nodata: list[float | None] = [src_nd] * src_count
        warp_dst: list[float | None] = [self._nodata] * src_count
        self._init_dest = self.warp_extras.get("init_dest")
        auto = transform is None and (not width or not height)
        if auto and src_nd is None and self._nodata is None and not src_alpha_band:
            own = [
                None if v is None else float(v) for v in list(src_dataset.nodatavals)[:src_count]
            ]
            src_type = src_dataset.dtypes[0]
            inexact = sum(1 for v in own if v is not None and not _exact(v, src_type))
            if inexact != src_count and any(v is not None for v in own):
                self._warp_src_nodata = [-1e10 if v is None else v for v in own]
                warp_dst = list(self._warp_src_nodata)
                if self._init_dest is None:
                    self._init_dest = "NO_DATA"
        if dtype is not None:
            self._dtype = np.dtype(dtype).name
        else:
            self._dtype = src_dataset.dtypes[0]
            gdal_type = _gdal(self._dtype)
            if gdal_type in _WORKING_TYPES:
                # rasterio leaves the type to GDAL: `GDALCreateWarpedVRT()` creates the bands in
                # the warp's working type (`GDALWarpResolveWorkingDataType()`), the source's
                # widened to hold the nodata values (Byte with -1: Int16), and the warp drops
                # source nodata values the source's type cannot hold.
                name, self._warp_src_nodata = _terrio.warped_vrt_type(
                    gdal_type, self._warp_src_nodata, warp_dst
                )
                self._dtype = dtype_fwd[typename_rev[name]] or self._dtype
        # One output nodata value for the warp of every band (band 1's).
        self._warp_dst_nodata = warp_dst[0] if warp_dst else self._nodata
        self._has_src_nodata = any(v is not None for v in self._warp_src_nodata)
        # rasterio reports the nodata value it gave each band (its `_nodatavals`), whether or not
        # the band's type holds it, with its own quirk for three-band VRTs with an alpha band.
        self._nodatavals = [self.dst_nodata] * n
        if dst_alpha and n == 3:
            self._nodatavals[dst_alpha - 1] = None

        def per_band(values: Any, default: Any) -> list[Any]:
            values = list(values)
            return [values[i] if i < len(values) else default for i in range(n)]

        s = Structure(
            count=n,
            width=self.width,
            height=self.height,
            block_shape=(min(128, self.height), min(512, self.width)),
        )
        s.tiled = True
        s.colorinterp = per_band(src_dataset.colorinterp, ColorInterp.undefined)
        if dst_alpha_band:
            s.colorinterp[dst_alpha_band - 1] = ColorInterp.alpha
        s.band_tags = [dict(src_dataset.tags(b + 1)) if b < src_count else {} for b in range(n)]
        s.descriptions = per_band(src_dataset.descriptions, None)
        s.scales = per_band(src_dataset.scales, 1.0)
        s.offsets = per_band(src_dataset.offsets, 0.0)
        s.units = per_band(src_dataset.units, None)
        if n > 1:
            s.namespaces = {"IMAGE_STRUCTURE": {"INTERLEAVE": "PIXEL"}}
        self._structure = s

        # Implicit overviews (VRTWarpedDataset::GetOverviewCount(), GetOverviewSize()).
        src_ovr = list(getattr(src_dataset, "_overview_sizes", []) or [])
        sizes: list[tuple[int, int]] = []
        ratios: list[tuple[float, float]] = []
        for ow, oh in src_ovr:
            target = float(src_dataset.width) / ow
            ovw = int(self.width / target + 0.5)
            ovh = int(self.height / target + 0.5)
            if ovw < 1 or ovh < 1:
                break
            sizes.append((ovw, ovh))
            ratios.append((float(src_dataset.width) / ow, float(src_dataset.height) / oh))
        self._overview_sizes = sizes
        self._src_ratios = ratios
        self._src_levels = src_ovr
        # A source opened at an overview level: with `sum`, each of its pixels counts for the
        # pixels of the full resolution it stands for.
        scale = _sum_scale(src_dataset, src_dataset.width, src_dataset.height)
        self._grid = _Grid(
            None, tuple(t.to_gdal()), self.width, self.height, full=True, scale=scale
        )
        self._ovr_grids: dict[int, _Grid] = {}
        self._warpers: dict[tuple[Any, ...], Any] = {}
        self._blocks: OrderedDict[tuple[Any, ...], np.ndarray] = OrderedDict()
        self._block_bytes = 0
        mem = float(warp_mem_limit) * 1024 * 1024 if warp_mem_limit > 0 else _WARP_MEMORY
        self._warp_memory = mem
        self._init = self._init_values()
        # The value the warp starts each region from (band 1's when bands differ).
        self._init_value = float(self._init[0]) if self._init else 0.0

    # Warp setup.

    def _init_values(self) -> list[Any]:
        """The initial value of each warped band (`InitializeDestinationBuffer()`).

        Returns:
            list: One value per warped band, in the working data type.
        """
        spec = str(self._init_dest if self._init_dest is not None else "0").split(",")
        out = []
        for i in range(self._src_count):
            item = spec[min(i, len(spec) - 1)].strip()
            if item.upper() == "NO_DATA":
                v = 0.0 if self._warp_dst_nodata is None else self._warp_dst_nodata
            else:
                try:
                    v = float(item)
                except ValueError:
                    v = 0.0
            if self._dtype == "uint8":
                out.append(np.uint8(max(0, min(255, int(v)))) if np.isfinite(v) else np.uint8(0))
            else:
                out.append(gdal_cast(np.array([v]), self._dtype)[0])
        return out

    def _ovr_grid(self, i: int) -> _Grid:
        """Implicit overview `i` (`VRTWarpedDataset::CreateImplicitOverview()`).

        Args:
            i: The overview index.

        Returns:
            _Grid: Its grid, warped from source overview `i`.
        """
        g = self._ovr_grids.get(i)
        if g is None:
            ow, oh = self._overview_sizes[i]
            r = self._grid.rescaled(ow, oh)
            # An overview of the VRT: its pixels are comparable with the VRT's, unscaled by the
            # level's ratios.
            g = _Grid(i, r.gt, ow, oh, ovr=i, scale=r.scale)
            self._ovr_grids[i] = g
        return g

    def _level_grid(self, ovr: int | None) -> _Grid:
        """The VRT's grid or one of its implicit overviews.

        Args:
            ovr: None for the VRT, else an overview index.

        Returns:
            _Grid: The grid.
        """
        return self._grid if ovr is None else self._ovr_grid(ovr)

    def _warper(self, grid: _Grid) -> Any:
        """The region warper of a grid (one per source level and grid).

        Args:
            grid: The grid.

        Returns:
            terrio.RegionWarp: The warper.
        """
        key = grid.key()
        rw = self._warpers.get(key)
        if rw is None and self._warp_rpc is not None:
            rw = self._rpc_warper(grid)
        if rw is None:
            sgt = list(self._warp_src_gt)
            gcps = self._warp_gcps
            if grid.level is None:
                size = (self.src_dataset.width, self.src_dataset.height)
            elif gcps is not None:
                # GDALCreateSimilarGCPTransformer(): the GCPs' pixels and lines scaled.
                rx, ry = self._src_ratios[grid.level]
                points = [(p / rx, li / ry, x, y, z) for p, li, x, y, z in gcps["gcps"]]
                gcps = dict(gcps, gcps=points)
                size = self._src_levels[grid.level]
            else:
                # GDALCreateSimilarGenImgProjTransformer(): the source geotransform scaled.
                rx, ry = self._src_ratios[grid.level]
                if sgt[2] == 0.0 and sgt[4] == 0.0:
                    sgt[1] *= rx
                    sgt[5] *= ry
                else:
                    sgt[1] *= rx
                    sgt[2] *= rx
                    sgt[4] *= rx
                    sgt[5] *= rx
                size = self._src_levels[grid.level]
            # rasterio's cases 1 to 3 warp with GDALCreateGenImgProjTransformer3(), which does not
            # reproject when the source has no CRS: the source transform maps straight into the
            # grid's CRS.
            src_crs = self.src_crs
            if src_crs is None:
                src_crs = self.dst_crs if self.dst_crs is not None else self._rpc_crs
            rw = _terrio.RegionWarp(
                (int(size[0]), int(size[1])),
                tuple(sgt),
                _crs_text(src_crs),
                _crs_text(self.dst_crs if self.dst_crs is not None else self._rpc_crs),
                grid.gt,
                self._warp_name,
                # rasterio passes the tolerance to GDAL as a C float.
                float(np.float32(self.tolerance)),
                _gdal(self._dtype),
                list(self._warp_src_nodata),
                self._warp_dst_nodata,
                sum_scale=grid.scale,
                grid_invariant=self.grid_invariant,
                periodic_longitude=self._periodic_longitude,
                transform_options=self._operation or None,
                **(
                    {}
                    if gcps is None
                    else {
                        "gcps": gcps["gcps"],
                        "gcp_order": gcps["order"],
                        "gcp_method": gcps["gcp_method"],
                    }
                ),
            )
            if len(self._warpers) > 32:
                self._warpers.clear()
            self._warpers[key] = rw
        return rw

    def _rpc_warper(self, grid: _Grid) -> Any:
        """The region warper of a grid of a source georeferenced by RPCs.

        An implicit overview's is GDALCreateSimilarRPCTransformer()'s: the RPCs' line and sample
        offsets and scales divided by the level's ratios, the options kept but `RPC_DEM_SRS`.

        Args:
            grid: The grid.

        Returns:
            terrio.RegionWarp: The warper.
        """
        assert self._warp_rpc is not None and self._rpc_crs is not None
        rpc = dict(self._warp_rpc["rpc"])
        options = dict(self._warp_rpc["to"])
        if grid.level is None:
            size = (self.src_dataset.width, self.src_dataset.height)
        else:
            rx, ry = self._src_ratios[grid.level]
            if rx != 1.0 or ry != 1.0:
                for name, ratio in (
                    ("LINE_OFF", ry),
                    ("LINE_SCALE", ry),
                    ("SAMP_OFF", rx),
                    ("SAMP_SCALE", rx),
                ):
                    rpc[name] = repr(float(rpc[name]) / ratio)
            options.pop("RPC_DEM_SRS", None)
            size = self._src_levels[grid.level]
        rw = _terrio.RegionWarp(
            (int(size[0]), int(size[1])),
            (0.0, 1.0, 0.0, 0.0, 0.0, 1.0),
            _crs_text(self._rpc_crs),
            _crs_text(self.dst_crs if self.dst_crs is not None else self._rpc_crs),
            grid.gt,
            self._warp_name,
            # rasterio passes the tolerance to GDAL as a C float.
            float(np.float32(self.tolerance)),
            _gdal(self._dtype),
            list(self._warp_src_nodata),
            self._warp_dst_nodata,
            rpc=rpc,
            rpc_options=options,
            sum_scale=grid.scale,
            grid_invariant=self.grid_invariant,
            periodic_longitude=self._periodic_longitude,
            transform_options=self._operation or None,
        )
        if len(self._warpers) > 32:
            self._warpers.clear()
        self._warpers[grid.key()] = rw
        return rw

    def _resolve_read_bands(
        self, bands: list[int] | None, alpha_pos: int | None
    ) -> tuple[list[int], int | None]:
        """Normalizes source read bands and the 1-based alpha position within them."""
        if bands is None:
            resolved = list(range(1, self._src_count + 1))
            if not self._has_src_nodata and self._src_alpha:
                alpha_pos = self._src_alpha
            return resolved, alpha_pos
        return list(bands), alpha_pos

    def _source_window(
        self,
        level: int | None,
        window: tuple[int, int, int, int],
        bands: list[int] | None = None,
        alpha_pos: int | None = None,
        *,
        uses_dataset_mask: bool | None = None,
    ) -> tuple[np.ndarray, np.ndarray | None]:
        """Reads a window of a source level and the validity GDAL's warper gives it.

        Args:
            level: The source level (None or an overview index).
            window: `(x, y, w, h)`.
            bands: Source bands to read, from 1 (defaults to all source bands).
            alpha_pos: 1-based position of the source alpha band within `bands`, or None.
            uses_dataset_mask: Precomputed `_uses_dataset_mask()` value, when available.

        Returns:
            tuple: The source bands `(count, h, w)` in the working data type (in their own for a
            `sum` whose working type holds them, see `_sum_holds`), and the per-dataset mask (or
            alpha) the warper uses without nodata values, or None.
        """
        ds = self.src_dataset
        bands, alpha_pos = self._resolve_read_bands(bands, alpha_pos)
        data = np.asarray(ds._read_level(bands, window, level))
        mask = None
        if not self._has_src_nodata:
            if alpha_pos is not None:
                # GDALWarpSrcAlphaMasker(): pixels of zero density are left out.
                mask = data[alpha_pos - 1] != 0
            elif self._uses_dataset_mask() if uses_dataset_mask is None else uses_dataset_mask:
                # GDALWarpSrcMaskMasker(): the source's per-dataset mask.
                mask = self._source_mask(level, window)
        if self._converts_window(data.dtype):
            # The source is read in the working data type, unless a `sum` takes it as it is.
            data = gdal_cast(data, self._dtype)
        data = np.ascontiguousarray(data).view()
        # On this path, for a source `_raster_window` does not read in Rust, the warp reads a
        # read-only window where it is, with the GIL held, and copies a writeable one first
        # (`RegionWarp.warp`). _read_level returns fresh pixels (list band indexing for in-memory
        # datasets); use a view so this flag never changes the source's array.
        data.flags.writeable = False
        return data, mask

    def _source_sample_dtype(self) -> np.dtype:
        """NumPy dtype of samples returned when reading the source dataset."""
        if not self.src_dataset.count:
            return np.dtype(self._dtype)
        name = self.src_dataset.dtypes[0]
        if name == "complex_int16":
            # GDAL CInt16 is read as complex64 in Python (`io.py`).
            return np.dtype("complex64")
        return np.dtype(name)

    def _sum_holds(self, dtype: Any) -> bool:
        """Whether a `sum` warps a source window of a data type as it is, without converting it.

        The `sum` kernel reads each source value as a float64 and adds it in float64, so that a
        working type holding every value of the window's type would change none of them: such
        a window is warped in its own type, and not held in both. A window whose values the
        working type does not all hold (float64 into float32, floats into an integer type) is
        converted first, as for the other resamplings.

        Args:
            dtype: The source window's data type.

        Returns:
            bool: Whether the window is warped as it is.
        """
        return self.resampling == Resampling.sum and _dtype_holds_values(
            np.dtype(dtype), np.dtype(self._dtype)
        )

    def _converts_window(self, dtype: np.dtype) -> bool:
        """Whether a source window of a data type is converted to the working type before the warp.

        Both paths decide so: `_source_window` for the window it reads, and `_raster_window` for
        the windows `RegionWarp._warp_from` reads.

        Args:
            dtype: The source window's data type.

        Returns:
            bool: True unless the window is in the working type, or a `sum` warps it as it is
            (`_sum_holds`).
        """
        return dtype != np.dtype(self._dtype) and not self._sum_holds(dtype)

    def _uses_dataset_mask(self) -> bool:
        """Whether the source's per-dataset mask marks a window's valid pixels.

        Both paths decide so (`_source_window` and `_raster_window`) for a source with neither
        nodata values nor an alpha band, which take precedence.

        Returns:
            bool: Whether the first band's mask is per-dataset and not an alpha band.
        """
        ds = self.src_dataset
        flags = ds._mask_flags()[0] if ds.count else MaskFlags.all_valid.value
        return bool(flags & MaskFlags.per_dataset.value and not flags & MaskFlags.alpha.value)

    def _has_per_dataset_mask(self) -> bool:
        """Whether the source's first band reports a per-dataset mask flag."""
        ds = self.src_dataset
        return bool(ds.count and ds._mask_flags()[0] & MaskFlags.per_dataset.value)

    def _bands_coupled(self, *, uses_dataset_mask: bool | None = None) -> bool:
        """Whether warping a source band depends on other source bands' pixels.

        With several source bands, GDAL 3.12 couples bands through `UNIFIED_SRC_NODATA=YES`
        when any band has a source nodata value, and through `avoid_all_nodata` when an output
        nodata value is combined with a source alpha band or per-dataset mask.

        Args:
            uses_dataset_mask: Precomputed `_uses_dataset_mask()` value, when available.

        Returns:
            bool: True when every source band must be warped together.
        """
        if self._src_count <= 1:
            return False
        if self._has_src_nodata:
            return True
        if self._warp_dst_nodata is None:
            return False
        if self._src_alpha:
            return True
        return self._uses_dataset_mask() if uses_dataset_mask is None else uses_dataset_mask

    def _raster_window(
        self,
        bands: list[int] | None = None,
        alpha_pos: int | None = None,
        *,
        uses_dataset_mask: bool | None = None,
    ) -> dict[str, Any] | None:
        """How `RegionWarp._warp_from` reads and warps a region's window from the source's Raster.

        A window read so stays in Rust: no Python object refers to it, so the warp runs without
        the GIL. Only for a source terrio reads itself, through `DatasetReader._read_level` as
        `terrio.rio.io` defines it, replaced neither on a class nor on the dataset (by another
        function or another dataset's method), in a type a window is read in (not complex),
        whose window `_source_window` would take through steps `_warp_from` takes too: the
        bands, an alpha band or the raster's own mask, and a `gdal_cast` conversion but floats
        into an integer type whose limits the float type does not hold exactly.

        Args:
            bands: Source bands to read, from 1 (defaults to all source bands).
            alpha_pos: 1-based position of the source alpha band within `bands`, or None.
            uses_dataset_mask: Precomputed `_uses_dataset_mask()` value, when available.

        Returns:
            dict | None: The keyword arguments of `_warp_from` besides the window's, or None to
            read the window into Python (`_source_window`) and warp it there (`RegionWarp.warp`).
        """
        ds = self.src_dataset
        raster = getattr(ds, "_raster", None)
        if not isinstance(raster, _terrio.Raster) or not ds.count:
            return None
        if ds.dtypes[0] not in _WINDOW_TYPES:
            # Complex bands, which a read gives each from two of the raster's bands.
            return None
        if not _reads_its_raster(ds):
            return None
        src, work = np.dtype(ds.dtypes[0]), np.dtype(self._dtype)
        convert = self._converts_window(src)
        if convert and not _terrio._window_converts(src.name, work.name):
            return None
        bands, alpha_pos = self._resolve_read_bands(bands, alpha_pos)
        alpha, dataset_mask = None, False
        if not self._has_src_nodata:
            if alpha_pos is not None:
                alpha = alpha_pos
            elif self._uses_dataset_mask() if uses_dataset_mask is None else uses_dataset_mask:
                # The flag the dataset took from the Raster at open: the Raster itself may be
                # held by a read on another thread.
                if not ds.structure.has_mask:
                    # `_source_mask` reads this mask through `read_masks`.
                    return None
                dataset_mask = True
        return {
            "bands": bands,
            "dtype": work.name if convert else None,
            "alpha": alpha,
            "dataset_mask": dataset_mask,
        }

    def _source_raster(self) -> Any:
        """The source's Raster to read a window from in Rust, looked up for each window.

        A read of the dataset (`_read_level`) looks it up for each window too.

        Returns:
            Raster: The source's Raster.

        Raises:
            RasterioIOError: If the source is closed ("Dataset is closed"), or being closed on
                another thread, its Raster already released ("Read failed: ..."), as a read of
                the dataset raises then.
        """
        ds = self.src_dataset
        ds._check_open()
        raster = ds._raster
        if not isinstance(raster, _terrio.Raster):
            raise RasterioIOError("Read failed: the dataset is being closed")
        return raster

    def _source_mask(self, level: int | None, window: tuple[int, int, int, int]) -> Any:
        """The source's per-dataset mask in a window of a level.

        Args:
            level: The source level.
            window: `(x, y, w, h)`.

        Returns:
            numpy.ndarray | None: Non-zero where valid.
        """
        ds = self.src_dataset
        raster = getattr(ds, "_raster", None)
        if raster is not None and getattr(raster, "has_mask", False):
            m = raster.read_mask(window=window, overview=level)
            return None if m is None else np.asarray(m)
        from terrio.rio.windows import Window

        x, y, w, h = window
        if level is None:
            return np.asarray(ds.read_masks(1, window=Window(x, y, w, h)))
        return None

    def _warp_region(
        self,
        grid: _Grid,
        region: tuple[int, int, int, int],
        win: tuple[int, int, int, int] | None = None,
        direct: bool = False,
        bands: list[int] | None = None,
        *,
        uses_dataset_mask: bool | None = None,
        per_dataset_mask: bool | None = None,
        progress_span: tuple[float, float] = (0.0, 1.0),
    ) -> np.ndarray:
        """Warps a region of a grid (`GDALWarpOperation::WarpRegionToBuffer()`).

        When bands are independent (`not self._bands_coupled()`), only the requested source bands
        are read and warped, batched to fit `warp_mem_limit` before falling back to spatial
        subdivision (`_sum_parts` for `sum`, `_warp_parts` otherwise).

        Args:
            grid: The grid.
            region: `(x, y, w, h)` in the grid.
            win: The region's source window, when already computed.
            direct: Whether the read is warped straight into its buffer
                (`VRTWarpedDataset::IRasterIO()`), whose warp gets no extra source size: its
                kernel scale is the padded window's.
            bands: Requested VRT bands, from 1 (defaults to all VRT bands).
            uses_dataset_mask: Precomputed `_uses_dataset_mask()` value, when available.
            per_dataset_mask: Precomputed `_has_per_dataset_mask()` value, when available.
            progress_span: Outer `(start, end)` progress range for this region.

        Returns:
            numpy.ndarray: `(len(bands), h, w)` in the working data type.
        """
        x, y, w, h = region
        _check_cancelled()
        req = list(range(1, self._count + 1)) if bands is None else list(bands)
        dtype = np.dtype(self._dtype)
        out = np.empty((len(req), h, w), dtype)
        if not req or w == 0 or h == 0:
            return out
        positions: dict[int, list[int]] = {}
        for out_i, b in enumerate(req):
            out[out_i] = self._init[b - 1] if b <= self._src_count else 0
            positions.setdefault(b, []).append(out_i)
        if uses_dataset_mask is None:
            uses_dataset_mask = self._uses_dataset_mask()
        if per_dataset_mask is None:
            per_dataset_mask = self._has_per_dataset_mask()
        need_dst_alpha = self._dst_alpha != 0 and self._dst_alpha in positions
        coupled = self._bands_coupled(uses_dataset_mask=uses_dataset_mask)
        if coupled:
            src_bands = list(range(1, self._src_count + 1))
        else:
            src_bands = sorted(
                b for b in positions if b <= self._src_count and b != self._dst_alpha
            )
            if not src_bands and need_dst_alpha and self._src_count > 0:
                src_bands = [self._src_alpha if self._src_alpha else 1]
        rw = self._warper(grid)
        if win is None:
            win = rw.source_window(region)
        if win is None or win[2] <= 0 or win[3] <= 0 or not src_bands:
            if need_dst_alpha:
                for slot in positions[self._dst_alpha]:
                    out[slot] = 0
            return out
        if coupled:
            batches = [src_bands]
        else:
            batch_size = self._band_batch_size(
                win[2], win[3], w, h, len(src_bands), per_dataset_mask=per_dataset_mask
            )
            batches = [src_bands[i : i + batch_size] for i in range(0, len(src_bands), batch_size)]
        written = np.zeros((h, w), bool) if need_dst_alpha else None
        use_alpha = bool(self._src_alpha) and not self._has_src_nodata
        tracker = _VRT_PROGRESS.get()
        span_start, span_end = progress_span
        span_len = max(0.0, span_end - span_start)
        n_batches = max(1, len(batches))
        for batch_i, batch in enumerate(batches):
            _check_cancelled()
            read_bands = list(batch)
            alpha_pos: int | None = None
            if use_alpha:
                if self._src_alpha in read_bands:
                    alpha_pos = read_bands.index(self._src_alpha) + 1
                else:
                    read_bands.append(self._src_alpha)
                    alpha_pos = len(read_bands)
            full_all = len(read_bands) == self._src_count and read_bands == list(
                range(1, self._src_count + 1)
            )
            src_nd = None if full_all else [self._warp_src_nodata[b - 1] for b in read_bands]
            if self.resampling == Resampling.sum:
                parts = self._sum_parts(
                    rw, region, win, len(read_bands), per_dataset_mask=per_dataset_mask
                )
                # Refused before this region reads any window when one exceeds the budget. Converted
                # to the working type (see `_sum_holds`), a window is held in both types at once.
                src_dt = self._source_sample_dtype()
                itemsize = src_dt.itemsize + (0 if self._sum_holds(src_dt) else dtype.itemsize)
                largest = max((part_win[2] * part_win[3] for _, part_win in parts), default=0)
                _terrio._check_sum_window(largest, itemsize * len(read_bands))
            else:
                parts = self._warp_parts(
                    rw, region, win, len(read_bands), per_dataset_mask=per_dataset_mask
                )
            batch_start = span_start + span_len * (batch_i / n_batches)
            batch_len = span_len / n_batches
            total_area = sum(p[2] * p[3] for p, _ in parts) or 1
            done_area = 0
            for part, part_win in parts:
                _check_cancelled()
                part_area = part[2] * part[3]
                part_start = batch_start + batch_len * (done_area / total_area)
                part_end = batch_start + batch_len * ((done_area + part_area) / total_area)
                part_progress = (
                    tracker.sub_callback(part_start, part_end) if tracker is not None else None
                )
                # Decided as each part starts: a `_read_level` replaced during the read (by another
                # thread, or by the hook) sends the parts after down the Python path.
                raster_kwargs = self._raster_window(
                    read_bands, alpha_pos, uses_dataset_mask=uses_dataset_mask
                )
                if self._window_hook is not None:
                    self._window_hook(grid.level, part_win, raster_kwargs is not None)
                if raster_kwargs is not None:
                    warped, done = rw._warp_from(
                        self._source_raster(),
                        grid.level,
                        part,
                        part_win,
                        init=self._init_value,
                        padded_scale=direct,
                        src_nodata=src_nd,
                        progress=part_progress,
                        **raster_kwargs,
                    )
                else:
                    data, mask = self._source_window(
                        grid.level,
                        part_win,
                        read_bands,
                        alpha_pos,
                        uses_dataset_mask=uses_dataset_mask,
                    )
                    warped, done = rw.warp(
                        part,
                        part_win,
                        data,
                        mask,
                        self._init_value,
                        direct,
                        src_nd,
                        progress=part_progress,
                    )
                warped, done = np.asarray(warped), np.asarray(done)
                px, py, pw, ph = part
                rows, cols = slice(py - y, py - y + ph), slice(px - x, px - x + pw)
                if written is not None and batch_i == 0:
                    written[rows, cols] = done
                all_done = bool(done.all())
                for local_i, b in enumerate(batch):
                    slots = positions.get(b)
                    if not slots:
                        continue
                    if all_done:
                        for slot in slots:
                            out[slot, rows, cols] = warped[local_i]
                    else:
                        for slot in slots:
                            out[slot, rows, cols] = np.where(
                                done, warped[local_i], out[slot, rows, cols]
                            )
                done_area += part_area
                if tracker is not None and (done_area < total_area or batch_i + 1 < n_batches):
                    tracker.report_intermediate(part_end)
        if written is not None:
            # GDALWarpDstAlphaMasker(): the density of warped pixels, scaled to DST_ALPHA_MAX.
            amax = {"int16": 32767, "uint16": 65535}.get(dtype.name, 255)
            alpha_arr = np.where(written, amax, 0).astype(dtype)
            for slot in positions[self._dst_alpha]:
                out[slot] = alpha_arr
        return out

    def _warp_parts(
        self,
        rw: Any,
        region: tuple[int, int, int, int],
        win: tuple[int, int, int, int],
        bands: int,
        *,
        per_dataset_mask: bool | None = None,
    ) -> list[tuple[tuple[int, int, int, int], tuple[int, int, int, int]]]:
        """Splits a non-`sum` region whose working memory exceeds `warp_mem_limit`.

        Halves along the longer side until each part fits, down to single pixels. Multi-band
        regions combining source and destination nodata stay whole (as in `_sum_parts`) so
        child windows cannot drop a parent window's unified validity mask and change output
        nodata avoidance.

        Args:
            rw: The region's warper.
            region: `(x, y, w, h)` in the grid.
            win: The region's source window, not empty.
            bands: Number of source bands warped in this pass.
            per_dataset_mask: Precomputed `_has_per_dataset_mask()` value, when available.

        Returns:
            list: `(part, window)` pairs covering the region, skipping empty source windows.
        """
        x, y, w, h = region
        if (
            self._working_memory(win[2], win[3], w, h, bands, per_dataset_mask=per_dataset_mask)
            <= self._warp_memory
            or w * h <= 1
            or (bands > 1 and self._warp_dst_nodata is not None and self._has_src_nodata)
        ):
            return [(region, win)]
        if w >= h:
            half = w // 2
            halves = [(x, y, half, h), (x + half, y, w - half, h)]
        else:
            half = h // 2
            halves = [(x, y, w, half), (x, y + half, w, h - half)]
        wins = [rw.source_window(p) for p in halves]
        if any(v is None for v in wins):
            return [(region, win)]
        return [
            part
            for p, v in zip(halves, wins, strict=True)
            if v[2] > 0 and v[3] > 0
            for part in self._warp_parts(rw, p, v, bands, per_dataset_mask=per_dataset_mask)
        ]

    def _sum_parts(
        self,
        rw: Any,
        region: tuple[int, int, int, int],
        win: tuple[int, int, int, int],
        bands: int | None = None,
        *,
        per_dataset_mask: bool | None = None,
    ) -> list[tuple[tuple[int, int, int, int], tuple[int, int, int, int]]]:
        """The parts of a `sum` region to warp one at a time, each with its source window.

        The working-memory estimate follows GDAL 3.13.3.

        A `sum` holds the whole source window it warps from, which grows with the region's
        footprint: a reduced read of a large source without overviews would hold most of it at
        once. A region whose window's working memory exceeds `warp_mem_limit` is halved along
        its longer side until each part's fits, down to single pixels, and each part is warped
        from its own window. A `sum` pixel does not depend on the window it is warped from, so
        the parts give the region's pixels, bit for bit. Two kinds of region are kept whole:
        with several bands that have source and output nodata values, whether a sum stored on
        the output nodata value is moved off it depends on whether the window holds a nodata
        pixel; and a region one of whose halves cannot be transformed may reach pixels there
        that the half would not.

        Args:
            rw: The region's warper.
            region: `(x, y, w, h)` in the grid.
            win: The region's source window, not empty.
            bands: Number of source bands warped in this pass (defaults to all source bands).
            per_dataset_mask: Precomputed `_has_per_dataset_mask()` value, when available.

        Returns:
            list: `(part, window)` pairs covering the region, except for parts whose window is
            empty (no source pixel reaches them).
        """
        x, y, w, h = region
        n = self._src_count if bands is None else bands
        # Splitting follows GDAL 3.13.3's working-type estimate, even when _sum_holds preserves a
        # narrower source type. The refusal budget below instead counts actual stored types.
        if (
            self._working_memory(win[2], win[3], w, h, n, per_dataset_mask=per_dataset_mask)
            <= self._warp_memory
            or w * h == 1
            or (n > 1 and self._warp_dst_nodata is not None and self._has_src_nodata)
        ):
            return [(region, win)]
        if w >= h:
            half = w // 2
            halves = [(x, y, half, h), (x + half, y, w - half, h)]
        else:
            half = h // 2
            halves = [(x, y, w, half), (x, y + half, w, h - half)]
        wins = [rw.source_window(p) for p in halves]
        if any(v is None for v in wins):
            return [(region, win)]
        return [
            part
            for p, v in zip(halves, wins, strict=True)
            if v[2] > 0 and v[3] > 0
            for part in self._sum_parts(rw, p, v, n, per_dataset_mask=per_dataset_mask)
        ]

    def _working_memory(
        self,
        sw: int,
        sh: int,
        dw: int,
        dh: int,
        bands: int | None = None,
        *,
        per_dataset_mask: bool | None = None,
    ) -> float:
        """`GDALWarpOperation::GetWorkingMemoryForWindow()`, accounting for conversion buffers.

        When the source window is converted to the working data type before warping, both the
        source buffer and the converted buffer are live at once and both are counted.

        Args:
            sw: The source window's width.
            sh: Its height.
            dw: The destination window's width.
            dh: Its height.
            bands: Number of source bands in the warp (defaults to all source bands).
            per_dataset_mask: Precomputed `_has_per_dataset_mask()` value, when available.

        Returns:
            float: Bytes.
        """
        n = self._src_count if bands is None else bands
        work_bytes = np.dtype(self._dtype).itemsize
        src_dt = self._source_sample_dtype()
        src_sample_bytes = (
            src_dt.itemsize + work_bytes
            if self._converts_window(src_dt)
            else max(src_dt.itemsize, work_bytes)
        )
        src_bits = src_sample_bytes * 8 * n
        if self._src_alpha:
            src_bits += 32
        elif self._has_per_dataset_mask() if per_dataset_mask is None else per_dataset_mask:
            src_bits += 1
        if self._has_src_nodata:
            src_bits += n
        dst_bits = work_bytes * 8 * n
        if self._warp_dst_nodata is not None:
            dst_bits += n
        if self._dst_alpha:
            dst_bits += 32
        return (float(src_bits) * sw * sh + float(dst_bits) * dw * dh) / 8.0

    def _band_batch_size(
        self,
        sw: int,
        sh: int,
        dw: int,
        dh: int,
        count: int,
        *,
        per_dataset_mask: bool | None = None,
    ) -> int:
        """Maximum independent source bands fitting `self._warp_memory` for a region.

        Args:
            sw: The source window's width.
            sh: Its height.
            dw: The destination window's width.
            dh: Its height.
            count: Total source bands to warp.
            per_dataset_mask: Precomputed `_has_per_dataset_mask()` value, when available.

        Returns:
            int: Batch size in `[1, count]`.
        """
        extra = 1 if self._src_alpha and not self._has_src_nodata else 0
        if (
            count <= 1
            or self._working_memory(
                sw, sh, dw, dh, count + extra, per_dataset_mask=per_dataset_mask
            )
            <= self._warp_memory
        ):
            return count
        fixed = self._working_memory(sw, sh, dw, dh, 0, per_dataset_mask=per_dataset_mask)
        per_band = (
            self._working_memory(sw, sh, dw, dh, 1, per_dataset_mask=per_dataset_mask) - fixed
        )
        if per_band <= 0.0:
            return count
        budget = self._warp_memory - fixed
        fit = int(budget // per_band) - extra
        return max(1, min(count, fit))

    # Blocks.

    def _cache_put(self, key: tuple[Any, ...], band_arr: np.ndarray) -> None:
        """Stores one band of a warped block in the bounded LRU cache when it fits.

        Args:
            key: `(*grid.key(), bx, by, band)`.
            band_arr: 2D array `(bh, bw)` whose underlying buffer holds only this band.
        """
        nbytes = band_arr.nbytes
        if nbytes > _BLOCK_CACHE_BYTES:
            return
        old = self._blocks.pop(key, None)
        if old is not None:
            self._block_bytes -= old.nbytes
        while self._block_bytes + nbytes > _BLOCK_CACHE_BYTES and self._blocks:
            _, evicted = self._blocks.popitem(last=False)
            self._block_bytes -= evicted.nbytes
        self._blocks[key] = band_arr
        self._block_bytes += nbytes

    def _grid_window(
        self, grid: _Grid, bands: Any, window: tuple[int, int, int, int]
    ) -> np.ndarray:
        """An integer window of a grid, assembled from its warped blocks.

        Blocks are cached per band (`(*grid.key(), bx, by, band)`), keeping total cached bytes
        at or below `_BLOCK_CACHE_BYTES`. When bands are independent, only missing requested
        bands are warped, batched by `warp_mem_limit`.

        Args:
            grid: The grid.
            bands: The bands, from 1.
            window: `(x, y, w, h)`.

        Returns:
            numpy.ndarray: `(bands, h, w)`.
        """
        x, y, w, h = window
        req = list(bands)
        dtype = np.dtype(self._dtype)
        out = np.empty((len(req), h, w), dtype)
        if not req or w == 0 or h == 0:
            return out
        positions: dict[int, list[int]] = {}
        for out_i, b in enumerate(req):
            positions.setdefault(b, []).append(out_i)
        unique = list(positions)
        gkey = grid.key()
        uses_dataset_mask = self._uses_dataset_mask()
        per_dataset_mask = self._has_per_dataset_mask()
        coupled = self._bands_coupled(uses_dataset_mask=uses_dataset_mask)
        tracker = _VRT_PROGRESS.get()
        by0, by1 = y // grid.by, (y + h - 1) // grid.by + 1
        bx0, bx1 = x // grid.bx, (x + w - 1) // grid.bx + 1
        total_blocks = max(1, (by1 - by0) * (bx1 - bx0))
        block_i = 0
        for by in range(by0, by1):
            for bx in range(bx0, bx1):
                _check_cancelled()
                b_start = block_i / total_blocks
                b_end = (block_i + 1) / total_blocks
                x0, y0 = bx * grid.bx, by * grid.by
                bw = min(grid.bx, grid.width - x0)
                bh = min(grid.by, grid.height - y0)
                cx0, cy0 = max(x, x0), max(y, y0)
                cx1 = min(x + w, x0 + bw)
                cy1 = min(y + h, y0 + bh)
                dst_rows, dst_cols = slice(cy0 - y, cy1 - y), slice(cx0 - x, cx1 - x)
                blk_rows, blk_cols = slice(cy0 - y0, cy1 - y0), slice(cx0 - x0, cx1 - x0)
                missing: list[int] = []
                for b in unique:
                    key = (*gkey, bx, by, b)
                    cached = self._blocks.get(key)
                    if cached is not None:
                        self._blocks.move_to_end(key)
                        piece = cached[blk_rows, blk_cols]
                        for slot in positions[b]:
                            out[slot, dst_rows, dst_cols] = piece
                    else:
                        missing.append(b)
                if not missing:
                    block_i += 1
                    if tracker is not None and block_i < total_blocks:
                        tracker.report_intermediate(b_end)
                    continue
                region = (x0, y0, bw, bh)
                band_bytes = bh * bw * dtype.itemsize
                if coupled:
                    cache_all = self._count * band_bytes <= _BLOCK_CACHE_BYTES
                    req_coupled = list(range(1, self._count + 1)) if cache_all else missing
                    blk = self._warp_region(
                        grid,
                        region,
                        bands=req_coupled,
                        uses_dataset_mask=uses_dataset_mask,
                        per_dataset_mask=per_dataset_mask,
                        progress_span=(b_start, b_end),
                    )
                    single = blk.shape[0] == 1
                    for local_i, b in enumerate(req_coupled):
                        slots = positions.get(b)
                        if slots:
                            piece = blk[local_i, blk_rows, blk_cols]
                            for slot in slots:
                                out[slot, dst_rows, dst_cols] = piece
                        if band_bytes <= _BLOCK_CACHE_BYTES:
                            arr = blk[local_i] if single else blk[local_i].copy()
                            self._cache_put((*gkey, bx, by, b), arr)
                else:
                    rw = self._warper(grid)
                    win = rw.source_window(region)
                    if win is None or win[2] <= 0 or win[3] <= 0:
                        for b in missing:
                            val = (
                                0
                                if (b > self._src_count or b == self._dst_alpha)
                                else self._init[b - 1]
                            )
                            for slot in positions[b]:
                                out[slot, dst_rows, dst_cols] = val
                            if band_bytes <= _BLOCK_CACHE_BYTES:
                                self._cache_put((*gkey, bx, by, b), np.full((bh, bw), val, dtype))
                        block_i += 1
                        if tracker is not None and block_i < total_blocks:
                            tracker.report_intermediate(b_end)
                        continue
                    has_dst_alpha = self._dst_alpha != 0 and self._dst_alpha in missing
                    ordered = sorted(b for b in missing if b != self._dst_alpha)
                    batch_size = self._band_batch_size(
                        win[2],
                        win[3],
                        bw,
                        bh,
                        max(1, len(ordered)),
                        per_dataset_mask=per_dataset_mask,
                    )
                    batches: list[list[int]] = []
                    if ordered:
                        for i in range(0, len(ordered), batch_size):
                            batches.append(ordered[i : i + batch_size])
                        if has_dst_alpha:
                            batches[0].append(self._dst_alpha)
                    elif has_dst_alpha:
                        batches.append([self._dst_alpha])
                    cache_dst_alpha = (
                        self._dst_alpha != 0
                        and not has_dst_alpha
                        and (*gkey, bx, by, self._dst_alpha) not in self._blocks
                        and band_bytes <= _BLOCK_CACHE_BYTES
                    )
                    n_batches = max(1, len(batches))
                    b_len = b_end - b_start
                    for batch_i, batch in enumerate(batches):
                        req_batch = (
                            [*batch, self._dst_alpha] if batch_i == 0 and cache_dst_alpha else batch
                        )
                        sub_start = b_start + b_len * (batch_i / n_batches)
                        sub_end = b_start + b_len * ((batch_i + 1) / n_batches)
                        blk = self._warp_region(
                            grid,
                            region,
                            win=win,
                            bands=req_batch,
                            uses_dataset_mask=uses_dataset_mask,
                            per_dataset_mask=per_dataset_mask,
                            progress_span=(sub_start, sub_end),
                        )
                        single = blk.shape[0] == 1
                        for local_i, b in enumerate(req_batch):
                            slots = positions.get(b)
                            if slots:
                                piece = blk[local_i, blk_rows, blk_cols]
                                for slot in slots:
                                    out[slot, dst_rows, dst_cols] = piece
                            if band_bytes <= _BLOCK_CACHE_BYTES:
                                arr = blk[local_i] if single else blk[local_i].copy()
                                self._cache_put((*gkey, bx, by, b), arr)
                block_i += 1
                if tracker is not None and block_i < total_blocks:
                    tracker.report_intermediate(b_end)
        return out

    def _read_level(
        self,
        bands: Any,
        window: tuple[int, int, int, int],
        level: int | None,
        *,
        out_dtype: Any = None,
    ) -> np.ndarray:
        """Reads an integer window of the VRT or of one of its implicit overviews.

        Args:
            bands: The bands, from 1.
            window: `(x, y, w, h)`.
            level: None for the VRT, else an overview index.
            out_dtype: Unused: VRT pixels use their own working type before conversion.

        Returns:
            numpy.ndarray: `(bands, h, w)`.
        """
        self._check_open()
        return self._grid_window(self._level_grid(level), bands, window)

    # RasterIO.

    def _io(
        self,
        indexes: Any,
        window: Any,
        buf: tuple[int, int],
        resampling: Resampling,
        *,
        out_dtype: Any = None,
    ) -> np.ndarray:
        """Reads bands of a window into a buffer, as rasterio's read through GDAL's `RasterIO`.

        Args:
            indexes: The bands.
            window: The window, or None for the whole raster.
            buf: The output `(height, width)`.
            resampling: The resampling method.
            out_dtype: Unused: VRT pixels use their own working type before conversion.

        Returns:
            numpy.ndarray: `(bands, height, width)` in the VRT's data type.
        """
        resampling = Resampling(resampling)
        if resampling != Resampling.rms and resampling > 7:
            from terrio.rio.errors import ResamplingAlgorithmError

            raise ResamplingAlgorithmError(
                f"{resampling!r} can be used for warp operations but not for reads and writes"
            )
        if window is None:
            fw: tuple[float, float, float, float] = (0, 0, self.width, self.height)
        else:
            fw = (window.col_off, window.row_off, window.width, window.height)
        if buf[0] <= 0 or buf[1] <= 0:
            return np.zeros((len(indexes), max(buf[0], 0), max(buf[1], 0)), self._dtype)
        if fw[2] <= 0 or fw[3] <= 0:
            return np.zeros((len(indexes), buf[0], buf[1]), self._dtype)
        # rasterio's io_multi_band(): the integer window GDAL gets, with the floating-point one.
        iw = (int(fw[0]), int(fw[1]), int(max(1, fw[2])), int(max(1, fw[3])))
        return self._dataset_io(self._grid, list(indexes), iw, fw, buf, resampling, False)

    def _dataset_io(
        self,
        grid: _Grid,
        idx: list[int],
        iw: tuple[int, int, int, int],
        fw: tuple[float, float, float, float],
        buf: tuple[int, int],
        rs: Resampling,
        routed: bool,
    ) -> np.ndarray:
        """`VRTWarpedDataset::IRasterIO()` on a grid.

        Args:
            grid: The grid (the VRT, an implicit overview or a rescaled grid).
            idx: The bands.
            iw: The integer window `(x, y, w, h)`.
            fw: The floating-point window.
            buf: The buffer `(height, width)`.
            rs: The resampling method.
            routed: Whether a band of a one-band VRT routed the read here.

        Returns:
            numpy.ndarray: `(bands, height, width)`.

        Raises:
            RasterioIOError: If the window's corners cannot be transformed.
        """
        _, _, nxs, nys = iw
        bh, bw = buf
        whole = iw == (0, 0, grid.width, grid.height)
        if self.resampling == Resampling.sum and whole and grid.full and (bw < nxs or bh < nys):
            # A reduced read of the whole `sum` VRT, of any of its bands, is warped into a grid of
            # the buffer's size, as below, from the source level of the implicit overview the read
            # takes (`_terrio._SUM_AUTO_OVERVIEW` says whether a `sum` takes one), each of whose
            # pixels counts for the source pixels it stands for: an overview has one pixel per
            # block of the source's pixels.
            level = None
            if _terrio._SUM_AUTO_OVERVIEW and self._overview_sizes:
                moved = self._to_overview(grid, iw, fw, buf, rs, True)
                level = None if moved is None else moved[0]
            ds = self.src_dataset
            size = (ds.width, ds.height) if level is None else self._src_levels[level]
            gt = grid.rescaled(bw, bh).gt
            target = _Grid(level, gt, bw, bh, scale=_sum_scale(ds, size[0], size[1]))
            full = (0, 0, bw, bh)
            return self._dataset_io(target, idx, full, full, buf, rs, False)
        if (not whole and (bw <= grid.bx or bh <= grid.by)) or len(idx) < self._count:
            # Small requests and band subsets go through the cached blocks.
            return self._fallback_io(grid, idx, iw, fw, buf, rs, routed)
        if (bw < nxs or bh < nys) and grid.full and self._overview_sizes:
            # GDALDataset::TryOverviewRasterIO(), choosing with GDALBandGetBestOverviewLevel2().
            moved = self._to_overview(grid, iw, fw, buf, rs, True)
            if moved is not None:
                ovr, iw2, fw2 = moved
                return self._dataset_io(self._ovr_grid(ovr), idx, iw2, fw2, buf, rs, False)
        if (bw, bh) != (nxs, nys):
            if not whole or self._warp_gcps is not None:
                # GDALTransformHasFastClone() is false for GCP transformers: the read goes to the
                # bands (warped blocks, resampled) instead of a warp into the buffer.
                return self._fallback_io(grid, idx, iw, fw, buf, rs, routed)
            # A temporary warped VRT of the buffer's size, read whole.
            full = (0, 0, bw, bh)
            return self._dataset_io(grid.rescaled(bw, bh), idx, full, full, buf, rs, False)
        if any(b > self._src_count for b in idx):
            # A band the warp does not write (an added alpha band): read block by block.
            return self._fallback_io(grid, idx, iw, fw, buf, rs, routed)
        win = self._warper(grid).source_window(iw)
        if win is None:
            from terrio.rio.errors import RasterioIOError

            raise RasterioIOError("Too many points failed to transform")
        return self._warp_region(grid, iw, win=win, direct=True, bands=idx)

    def _fallback_io(
        self,
        grid: _Grid,
        idx: list[int],
        iw: tuple[int, int, int, int],
        fw: tuple[float, float, float, float],
        buf: tuple[int, int],
        rs: Resampling,
        routed: bool,
    ) -> np.ndarray:
        """`GDALDataset::IRasterIO()`: the request handed to the bands.

        Args:
            grid: The grid.
            idx: The bands.
            iw: The integer window.
            fw: The floating-point window.
            buf: The buffer `(height, width)`.
            rs: The resampling method.
            routed: See `_dataset_io`.

        Returns:
            numpy.ndarray: `(bands, height, width)`.
        """
        nx, ny, nxs, nys = iw
        bh, bw = buf
        if (
            rs in _KERNELS
            and len(idx) > 1
            and bw < nxs
            and bh < nys
            and grid.full
            and self._overview_sizes
        ):
            moved = self._to_overview(grid, iw, fw, buf, rs, True)
            if moved is not None:
                ovr, iw2, fw2 = moved
                return self._dataset_io(self._ovr_grid(ovr), idx, iw2, fw2, buf, rs, False)
        return self._band_io(grid, idx, iw, fw, buf, rs, routed)

    def _band_io(
        self,
        grid: _Grid,
        idx: list[int],
        iw: tuple[int, int, int, int],
        fw: tuple[float, float, float, float],
        buf: tuple[int, int],
        rs: Resampling,
        routed: bool,
    ) -> np.ndarray:
        """`VRTWarpedRasterBand::IRasterIO()`, then `GDALRasterBand::IRasterIO()`.

        Args:
            grid: The grid.
            idx: The bands.
            iw: The integer window.
            fw: The floating-point window.
            buf: The buffer `(height, width)`.
            rs: The resampling method.
            routed: See `_dataset_io`.

        Returns:
            numpy.ndarray: `(bands, height, width)`.
        """
        if self._count == 1 and not routed:
            # A one-band VRT's band hands the read to the dataset.
            return self._dataset_io(grid, idx, iw, fw, buf, rs, True)
        nx, ny, nxs, nys = iw
        bh, bw = buf
        if (bw < nxs or bh < nys) and grid.full and self._overview_sizes:
            moved = self._to_overview(grid, iw, fw, buf, rs, False)
            if moved is not None:
                ovr, iw2, fw2 = moved
                return self._band_io(self._ovr_grid(ovr), idx, iw2, fw2, buf, rs, False)

        def read(bands: Any, window: tuple[int, int, int, int], level: int | None) -> Any:
            return self._grid_window(
                grid if level is None else self._ovr_grid(level), bands, window
            )

        nodata = self.nodatavals[idx[0] - 1] if self._count else None
        overviews = self._overview_sizes if grid.full else []
        return raster_io(read, idx, (grid.width, grid.height), overviews, fw, buf, int(rs), nodata)

    def _to_overview(
        self,
        grid: _Grid,
        iw: tuple[int, int, int, int],
        fw: tuple[float, float, float, float],
        buf: tuple[int, int],
        rs: Resampling,
        dataset: bool,
    ) -> tuple[int, tuple[int, int, int, int], tuple[float, float, float, float]] | None:
        """The implicit overview a decimating read uses, and the window in its pixels.

        Dataset reads choose with `GDALBandGetBestOverviewLevel2()`; band reads with
        `VRTWarpedRasterBand::GetBestOverviewLevel()` (a threshold of 1.01 rather than 1.0, no
        epsilon, the last fitting overview).

        Args:
            grid: The VRT's grid.
            iw: The integer window.
            fw: The floating-point window.
            buf: The buffer `(height, width)`.
            rs: The resampling method.
            dataset: Whether the dataset (else a band) chooses.

        Returns:
            tuple | None: The overview and the integer and floating-point windows in its pixels.
        """
        nx, ny, nxs, nys = iw
        bh, bw = buf
        nearest = rs == Resampling.nearest
        if dataset:
            ovr = best_overview(
                self._overview_sizes, grid.width, grid.height, nxs, nys, bw, bh, nearest
            )
        else:
            xr, yr = nxs / bw, nys / bh
            desired = xr if (xr < yr or bh == 1) else yr
            threshold = 1.2 if nearest else 1.0
            if threshold == 1.0:
                threshold += 1e-2
            ovr, best = None, 0.0
            for i, (ow, oh) in enumerate(self._overview_sizes):
                factor = min(grid.width / ow, grid.height / oh)
                if factor >= desired * threshold or factor <= best:
                    continue
                ovr, best = i, factor
        if ovr is None:
            return None
        ow, oh = self._overview_sizes[ovr]
        xf, yf = grid.width / ow, grid.height / oh
        ox = min(ow - 1, int(nx / xf + 0.5))
        oy = min(oh - 1, int(ny / yf + 0.5))
        oxs = max(1, int(nxs / xf + 0.5))
        oys = max(1, int(nys / yf + 0.5))
        oxs = min(oxs, ow - ox)
        oys = min(oys, oh - oy)
        # rasterio always passes a floating-point window: it is scaled to the overview.
        return ovr, (ox, oy, oxs, oys), (fw[0] / xf, fw[1] / yf, fw[2] / xf, fw[3] / yf)

    # Reading API.

    def read(  # type: ignore[override]
        self,
        indexes: Any = None,
        *args: Any,
        progress: Any = _DEFAULT,
        **kwargs: Any,
    ) -> Any:
        """Reads bands into an array, as `DatasetReader.read`.

        Boundless reads are refused, as rasterio refuses them.

        Args:
            indexes: The bands.
            *args: `DatasetReader.read`'s arguments.
            progress: Optional progress callback overriding the VRT's default (pass `None` to
                disable it for this read). Called synchronously with a nondecreasing fraction in
                `[0, 1]`; returning a falsy value other than `None` cancels with
                `terrio.errors.CancelledError`.
            **kwargs: `DatasetReader.read`'s keyword arguments.

        Returns:
            numpy.ndarray | numpy.ma.MaskedArray: The pixels.

        Raises:
            ValueError: For a boundless read.
            CancelledError: If cancelled by `progress` or an active `cancel_scope`.
        """
        if kwargs.get("boundless", False):
            raise ValueError("WarpedVRT does not permit boundless reads")
        callback = self._progress if progress is _DEFAULT else _validate_progress(progress)
        _check_cancelled()
        if callback is None:
            reset = _VRT_PROGRESS.set(None)
            try:
                return super().read(indexes, *args, **kwargs)
            finally:
                _VRT_PROGRESS.reset(reset)
        tracker = _ProgressTracker(callback)
        tracker.report(0.0)
        reset = _VRT_PROGRESS.set(tracker)
        try:
            return super().read(indexes, *args, **kwargs)
        finally:
            _VRT_PROGRESS.reset(reset)

    def _before_publish_read(self) -> None:
        """Reports completion at 1.0 and checks cancellation before writing `out` or returning."""
        _check_cancelled()
        tracker = _VRT_PROGRESS.get()
        if tracker is not None:
            tracker.report(1.0)

    def read_masks(self, indexes: Any = None, *args: Any, **kwargs: Any) -> Any:  # type: ignore[override]
        """Reads band masks, as `DatasetReader.read_masks`; boundless reads are refused.

        Args:
            indexes: The bands.
            *args: `DatasetReader.read_masks`'s arguments.
            **kwargs: `DatasetReader.read_masks`'s keyword arguments.

        Returns:
            numpy.ndarray: The masks.

        Raises:
            ValueError: For a boundless read.
        """
        if kwargs.get("boundless", False):
            raise ValueError("WarpedVRT does not permit boundless reads")
        _check_cancelled()
        reset = _VRT_PROGRESS.set(None)
        try:
            return super().read_masks(indexes, *args, **kwargs)
        finally:
            _VRT_PROGRESS.reset(reset)

    # Read-only: DatasetBase's crs has a setter, the warped VRT's output CRS has none.
    @property  # type: ignore[misc]
    def crs(self) -> Any:
        """The output CRS.

        Returns:
            CRS: The CRS.
        """
        return self.dst_crs

    @property
    def periodic_longitude(self) -> bool | None:
        """Whether a source covering one turn of longitude is read as periodic (read-only).

        Returns:
            bool | None: The value given at construction; None is the default, periodic.
        """
        return self._periodic_longitude

    @property
    def nodatavals(self) -> tuple[Any, ...]:
        """The nodata value of each band, as rasterio reports a warped VRT's: the value it set.

        Returns:
            tuple: The values (None where unset).
        """
        return tuple(self._nodatavals or [])

    def _mask_flags(self) -> tuple[int, ...]:
        """The mask flags of each band, as GDAL's `GetMaskBand()` gives a warped VRT's.

        rasterio sets each band's nodata value as a double: a band masks by it when the value is
        in its type's range (`GDALNoDataMaskBand::IsNoDataInRange()`); an Int64 or UInt64 band,
        whose mask reads only a nodata value set as an integer, has none.

        Returns:
            tuple: The flags.
        """
        alpha = self._mask_alpha()
        out = []
        for b in self.indexes:
            nd = self.nodatavals[b - 1]
            if nd is not None and _masks_by_nodata(float(nd), self._dtype):
                out.append(MaskFlags.nodata.value)
            elif alpha is not None and b != alpha:
                out.append(MaskFlags.per_dataset.value | MaskFlags.alpha.value)
            else:
                out.append(MaskFlags.all_valid.value)
        return tuple(out)

    def close(self) -> None:
        """Closes the view (not the source dataset)."""
        self._blocks.clear()
        self._block_bytes = 0
        self._warpers.clear()
        super(DatasetReader, self).close()

    def start(self) -> None:
        """Opens the view (it is open once created)."""


def _exact(value: float, dtype: str) -> bool:
    """Whether a value converts to a type and back unchanged (`GDALIsValueExactAs()`).

    Args:
        value: The value.
        dtype: A NumPy dtype name.

    Returns:
        bool: NaN is exact in the float types only.
    """
    t = np.dtype(dtype)
    if t.kind == "f":
        if t.itemsize >= 8 or np.isnan(value):
            return True
        with np.errstate(over="ignore"):
            return bool(float(t.type(value)) == value)
    if t.kind in "iu":
        info = np.iinfo(t)
        return bool(info.min <= value <= info.max and float(int(value)) == value)
    return True


def _masks_by_nodata(value: float, dtype: str) -> bool:
    """Whether a band of a type masks by a nodata value set as a double, as GDAL's do.

    Args:
        value: The nodata value.
        dtype: The band's NumPy dtype name.

    Returns:
        bool: False for Int64 and UInt64 bands; else whether the value is in the type's range
        (NaN and infinities in the float types').
    """
    if dtype in ("int64", "uint64"):
        return False
    t = np.dtype(dtype)
    if t.kind == "f":
        if t.itemsize == 8 or np.isnan(value) or np.isinf(value):
            return True
        return bool(-np.finfo(t).max <= value <= np.finfo(t).max)
    if t.kind in "iu":
        return bool(np.iinfo(t).min <= value <= np.iinfo(t).max)
    return True


def _gdal(dtype: str) -> str:
    """The GDAL name of a data type.

    Args:
        dtype: A NumPy dtype name.

    Returns:
        str: The GDAL name.
    """
    from terrio.rio.dtypes import _gdal_typename

    return _gdal_typename(dtype)


# The data types a source window is read in, which a warp takes as they are.
_WINDOW_TYPES = frozenset(
    ("uint8", "int8", "uint16", "int16", "uint32", "int32", "uint64", "int64", "float32", "float64")
)


def _reads_its_raster(ds: Any) -> bool:
    """Whether a dataset reads its windows through `DatasetReader._read_level` as defined.

    Not through a replacement: a subclass's, one set on `DatasetReader` itself, a function set on
    the dataset or another dataset's method. A replacement on a class shows as the function of
    the dataset's bound method, so that function and its dataset are all there is to check.

    Args:
        ds: A source dataset.

    Returns:
        bool: Whether `ds._read_level` is the function `terrio.rio.io` defines, bound to `ds`.
    """
    read = ds._read_level
    return (
        getattr(read, "__func__", None) is _READER_READ_LEVEL
        and getattr(read, "__self__", None) is ds
    )


def _dtype_holds_values(src: np.dtype, work: np.dtype) -> bool:
    """Whether every value of one data type is a value of another.

    Args:
        src: A source window's data type.
        work: A working data type.

    Returns:
        bool: True for the same type, an integer type into one holding its range, an integer
        type of at most 24 bits into float32 or of at most 53 into float64, and float32 into
        float64; False for anything else, and for types a window is not read in.
    """
    if src.name not in _WINDOW_TYPES or work.name not in _WINDOW_TYPES:
        return False
    if src == work:
        return True
    if work.kind == "f":
        if src.kind == "f":
            return work.itemsize > src.itemsize
        return np.iinfo(src).bits <= np.finfo(work).nmant + 1
    return src.kind != "f" and bool(np.can_cast(src, work, "safe"))


__all__ = ["WarpedVRT"]
