# SPDX-FileCopyrightText: Copyright (c) 2013-2021, Mapbox
# SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
# SPDX-License-Identifier: MIT AND BSD-3-Clause
#
# Derived from (adapted and modified):
#   rasterio 1.5.2:
#     rasterio/warp.py
#     rasterio/_features.pyx

"""Reprojection: coordinates, geometries, bounds and rasters, with rasterio's functions.

Rasters are warped by terrio's `warp`, which follows GDAL's warper (the default output grid of
`GDALSuggestedWarpOutput2()`, the approximate transformer and GDAL's resampling kernels).
"""

from __future__ import annotations

import numbers
import re
import warnings
from collections.abc import Callable, Mapping
from math import ceil, floor, isfinite, isnan
from typing import Any

import numpy as np
from affine import Affine

from terrio import _terrio
from terrio._cancel import _check_cancelled, _ProgressTracker, _validate_progress
from terrio.errors import CRSError as TerrioCRSError
from terrio.rio.crs import CRS
from terrio.rio.dtypes import _gdal_typename
from terrio.rio.enums import Resampling
from terrio.rio.errors import CRSError, RasterioDeprecationWarning, RPCError, TransformError
from terrio.rio.transform import array_bounds, from_bounds
from terrio.rio.windows import Window

SUPPORTED_RESAMPLING = [
    Resampling.nearest,
    Resampling.bilinear,
    Resampling.cubic,
    Resampling.cubic_spline,
    Resampling.lanczos,
    Resampling.average,
    Resampling.mode,
    Resampling.max,
    Resampling.min,
    Resampling.med,
    Resampling.q1,
    Resampling.q3,
    Resampling.sum,
    Resampling.rms,
]

_WARP_NAMES = {
    Resampling.nearest: "near",
    Resampling.bilinear: "bilinear",
    Resampling.cubic: "cubic",
    Resampling.cubic_spline: "cubicspline",
    Resampling.lanczos: "lanczos",
    Resampling.average: "average",
    Resampling.mode: "mode",
    Resampling.max: "max",
    Resampling.min: "min",
    Resampling.med: "med",
    Resampling.q1: "q1",
    Resampling.q3: "q3",
    Resampling.sum: "sum",
    Resampling.rms: "rms",
}


def _crs_text(crs: Any) -> str:
    """A CRS definition terrio parses.

    Args:
        crs: Anything `CRS.from_user_input` accepts.

    Returns:
        str: `EPSG:n` or WKT.

    Raises:
        CRSError: If the CRS is missing or invalid.
    """
    if crs is None:
        raise CRSError("A CRS is required")
    c = CRS.from_user_input(crs)
    if c._database is not None:
        return c._database
    # Keep authority-based operation selection for ordinary WKT and dataset CRSs.
    # Explicit WKT1/2 bound transformations belong to the caller's definition.
    explicit = re.search(
        r"\b(?:TOWGS84|BOUNDCRS|ABRIDGEDTRANSFORMATION)\s*[\[(]",
        c.wkt,
        re.IGNORECASE,
    )
    code = c.to_epsg()
    return f"EPSG:{code}" if code is not None and not explicit else c.to_wkt()


_DOMAIN_ERROR_MSG = "Point outside of projection domain"


def _transform_arrays(
    src: str, dst: str, xs: np.ndarray, ys: np.ndarray
) -> tuple[np.ndarray, np.ndarray]:
    """Transforms coordinate arrays, raising if the operation or any point fails.

    Args:
        src: The source CRS.
        dst: The target CRS.
        xs: The x coordinates.
        ys: The y coordinates.

    Returns:
        tuple: The transformed coordinates.

    Raises:
        TransformError: If the operation cannot be built or any point cannot be transformed.
    """
    try:
        ox, oy = _terrio.transform_points(xs, ys, src, dst, errcheck=True)
    except TerrioCRSError as exc:
        message = str(exc)
        if "cannot transform (" in message:
            raise TransformError(_DOMAIN_ERROR_MSG) from exc
        raise TransformError(message) from exc
    if not (np.isfinite(ox).all() and np.isfinite(oy).all()):
        raise TransformError(_DOMAIN_ERROR_MSG)
    return ox, oy


def transform(src_crs: Any, dst_crs: Any, xs: Any, ys: Any, zs: Any = None) -> Any:
    """Transforms coordinates from one CRS to another.

    Args:
        src_crs: The source CRS.
        dst_crs: The target CRS.
        xs: The x coordinates (longitudes for geographic CRSs).
        ys: The y coordinates.
        zs: Heights, kept unchanged.

    Returns:
        tuple: Lists `(xs, ys)`, or `(xs, ys, zs)` with heights.

    Raises:
        TransformError: If the arrays differ in length or any point fails to transform.
    """
    if len(xs) != len(ys):
        raise TransformError("xs and ys arrays must be the same length")
    if zs is not None and len(xs) != len(zs):
        raise TransformError("zs, xs, and ys arrays must be the same length")
    if len(xs) == 0:
        return ([], [], []) if zs is not None else ([], [])
    ox, oy = _transform_arrays(
        _crs_text(src_crs), _crs_text(dst_crs), np.asarray(xs, float), np.asarray(ys, float)
    )
    if zs is not None:
        oz = [float(z) for z in zs]
        if not all(isfinite(z) for z in oz):
            raise TransformError(_DOMAIN_ERROR_MSG)
        return ox.tolist(), oy.tolist(), oz
    return ox.tolist(), oy.tolist()


def transform_geom(
    src_crs: Any,
    dst_crs: Any,
    geom: Any,
    antimeridian_cutting: Any = None,
    antimeridian_offset: Any = None,
    precision: int = -1,
) -> Any:
    """Transforms GeoJSON geometries from one CRS to another.

    Args:
        src_crs: The source CRS.
        dst_crs: The target CRS.
        geom: A GeoJSON geometry (or an object with `__geo_interface__`), or a sequence of them.
        antimeridian_cutting: Unused, deprecated.
        antimeridian_offset: Unused, deprecated.
        precision: Round coordinates to this many decimal places (-1 to keep them).

    Returns:
        dict | list: The transformed geometry, or geometries, built as rasterio builds them
        from GDAL's (`GeomBuilder`): a new dict of `type` and `coordinates` (or `geometries`),
        positions as tuples in lists (a Point's coordinates a tuple), every position of a
        geometry with a height when one has it (0 where it had none), rings closed. With a
        precision, rasterio's `recursive_round` makes every sequence a list.

    Raises:
        TransformError: If any point of a geometry fails to transform.
        ValueError: For a geometry without coordinates (or members), or of an unsupported type.
    """
    if antimeridian_cutting is not None or antimeridian_offset is not None:
        warnings.warn(
            "The antimeridian_cutting and antimeridian_offset parameters are "
            "deprecated and no longer have any effect.",
            RasterioDeprecationWarning,
            stacklevel=2,
        )
    src, dst = _crs_text(src_crs), _crs_text(dst_crs)
    if isinstance(geom, Mapping) or hasattr(geom, "__geo_interface__"):
        return _transform_one_geom(src, dst, geom, precision)
    return [_transform_one_geom(src, dst, g, precision) for g in geom]


# GeoJSON geometry types with coordinates, and how deep each nests them down to a position.
_GEOM_DEPTH = {
    "Point": 0,
    "MultiPoint": 1,
    "LineString": 1,
    "LinearRing": 1,
    "MultiLineString": 2,
    "Polygon": 2,
    "MultiPolygon": 3,
}


def _ogr_geometry(geom: Any) -> tuple[dict[str, Any], bool]:
    """A geometry as rasterio's `OGRGeomBuilder` builds it for GDAL, as plain GeoJSON.

    Positions become lists `[x, y, z]`, `z` None where none was given; rings are closed as
    `OGR_G_CloseRings()` closes them (a missing height compares as 0).

    Args:
        geom: A GeoJSON geometry or an object with `__geo_interface__`.

    Returns:
        tuple: The geometry (`type` and `coordinates`, or `geometries`), and whether a position
        anywhere in it has a height, which makes the whole geometry 3-D in GDAL
        (`HomogenizeDimensionalityWith()`).

    Raises:
        ValueError: As `OGRGeomBuilder.build()`: no coordinates or members, or another type.
    """
    has_z = False

    def pos(c: Any) -> list[Any]:
        nonlocal has_z
        if len(c) == 2:
            x, y = c
            return [x, y, None]
        x, y, z = c[:3]
        has_z = True
        return [x, y, z]

    def ring(c: Any) -> list[Any]:
        pts = [pos(p) for p in c]
        if len(pts) >= 2:
            (x0, y0, z0), (x1, y1, z1) = pts[0], pts[-1]
            if x0 != x1 or y0 != y1 or (z0 or 0.0) != (z1 or 0.0):
                pts.append(list(pts[0]))
        return pts

    def build(g: Any) -> dict[str, Any]:
        g = getattr(g, "__geo_interface__", g)
        kind = g["type"]
        if kind in _GEOM_DEPTH:
            c = g.get("coordinates")
            if not (c and len(c) > 0):
                raise ValueError("Input is not a valid geometry object")
            if kind == "Point":
                coords: Any = pos(c)
            elif kind in ("MultiPoint", "LineString"):
                coords = [pos(p) for p in c]
            elif kind == "LinearRing":
                coords = ring(c)
            elif kind == "MultiLineString":
                coords = [[pos(p) for p in line] for line in c]
            elif kind == "Polygon":
                coords = [ring(r) for r in c]
            else:
                coords = [[ring(r) for r in poly] for poly in c]
            return {"type": kind, "coordinates": coords}
        if kind == "GeometryCollection":
            members = g.get("geometries")
            if not (members and len(members) > 0):
                raise ValueError("Input is not a valid geometry object")
            return {"type": kind, "geometries": [build(m) for m in members]}
        raise ValueError(f"Unsupported geometry type {kind}")

    out = build(geom)
    return out, has_z


def _geom_positions(g: dict[str, Any]) -> list[list[Any]]:
    """The positions of a geometry `_ogr_geometry` built, in order.

    Args:
        g: The geometry.

    Returns:
        list: The position lists themselves (not copies).
    """
    if "geometries" in g:
        return [p for m in g["geometries"] for p in _geom_positions(m)]
    out: list[list[Any]] = []

    def walk(c: Any, depth: int) -> None:
        if depth == 0:
            out.append(c)
        else:
            for p in c:
                walk(p, depth - 1)

    walk(g["coordinates"], _GEOM_DEPTH[g["type"]])
    return out


def _transform_one_geom(src: str, dst: str, geom: Any, precision: int) -> dict[str, Any]:
    """Transforms one geometry and builds it as rasterio's `GeomBuilder` does.

    Args:
        src: The source CRS.
        dst: The target CRS.
        geom: A GeoJSON geometry or an object with `__geo_interface__`.
        precision: Round to this many decimal places when not negative, as rasterio's
            `recursive_round` (lists, heights rounded too).

    Returns:
        dict: The transformed geometry.
    """
    g, has_z = _ogr_geometry(geom)
    pts = _geom_positions(g)
    if pts:
        xs = np.array([p[0] for p in pts], float)
        ys = np.array([p[1] for p in pts], float)
        ox, oy = _transform_arrays(src, dst, xs, ys)
        if has_z:
            oz = np.array([0.0 if p[2] is None else float(p[2]) for p in pts], float)
            if not np.isfinite(oz).all():
                raise TransformError(_DOMAIN_ERROR_MSG)
            for p, x, y, z in zip(pts, ox.tolist(), oy.tolist(), oz.tolist(), strict=True):
                p[0], p[1], p[2] = x, y, z
        else:
            for p, x, y in zip(pts, ox.tolist(), oy.tolist(), strict=True):
                p[0], p[1] = x, y
                del p[2]

    def leaf(p: list[Any]) -> Any:
        return [round(v, precision) for v in p] if precision >= 0 else tuple(p)

    def finish(m: dict[str, Any]) -> dict[str, Any]:
        if "geometries" in m:
            return {"type": m["type"], "geometries": [finish(x) for x in m["geometries"]]}

        def walk(c: Any, depth: int) -> Any:
            return leaf(c) if depth == 0 else [walk(p, depth - 1) for p in c]

        # A ring comes back from GDAL as a line string (`OGRLinearRing::getGeometryType()`).
        kind = "LineString" if m["type"] == "LinearRing" else m["type"]
        return {"type": kind, "coordinates": walk(m["coordinates"], _GEOM_DEPTH[m["type"]])}

    return finish(g)


def transform_bounds(
    src_crs: Any,
    dst_crs: Any,
    left: float,
    bottom: float,
    right: float,
    top: float,
    densify_pts: int = 21,
) -> tuple[float, float, float, float]:
    """Transforms bounds, densifying their edges.

    Args:
        src_crs: The source CRS.
        dst_crs: The target CRS.
        left: The left bound.
        bottom: The bottom bound.
        right: The right bound.
        top: The top bound.
        densify_pts: Points added along each edge, at most 65,536.

    Returns:
        tuple: `(left, bottom, right, top)` in the target CRS.

    Raises:
        CRSError: If no point can be transformed.
    """
    src, dst = _crs_text(src_crs), _crs_text(dst_crs)
    try:
        return _terrio.transform_bounds(src, dst, (left, bottom, right, top), max(densify_pts, 0))
    except TerrioCRSError as exc:
        raise CRSError(str(exc)) from exc


def _gcp_args(gcps: Any, kwargs: dict[str, Any]) -> dict[str, Any]:
    """The GCP arguments of terrio's warp: the points and the transformer GDAL's options ask for.

    Args:
        gcps: `GroundControlPoint`s.
        kwargs: Transformer options: `MAX_GCP_ORDER` (the polynomial order; 0, the default, picks
            GDAL's; -1 for thin plate splines) and `SRC_METHOD` (`GCP_POLYNOMIAL`, `GCP_TPS` or
            `GCP_HOMOGRAPHY`; by default, GDAL's choice).

    Returns:
        dict: `gcps`, `order` and `gcp_method` keyword arguments.

    Raises:
        ValueError: If the method is not a GCP one.
    """
    opts = {str(k).upper(): v for k, v in kwargs.items()}
    method = str(opts.get("SRC_METHOD", "AUTO")).upper()
    if method not in ("AUTO", "GCP_POLYNOMIAL", "GCP_TPS", "GCP_HOMOGRAPHY"):
        raise ValueError(
            f"terrio.rio warps GCPs with GCP_POLYNOMIAL, GCP_TPS or GCP_HOMOGRAPHY, not {method}"
        )
    order = int(opts.get("MAX_GCP_ORDER", 0))
    if method == "AUTO" and order < 0:
        method = "GCP_TPS"
    return {
        "gcps": [
            (float(g.col), float(g.row), float(g.x), float(g.y), float(g.z or 0.0)) for g in gcps
        ],
        "order": max(order, 0),
        "gcp_method": method.lower(),
    }


# The RPC options terrio's warp takes. GDAL, and so rasterio, ignores the others.
_RPC_OPTION_NAMES = frozenset(
    "RPC_" + name
    for name in (
        "HEIGHT",
        "HEIGHT_SCALE",
        "DEM",
        "DEMINTERPOLATION",
        "DEM_MISSING_VALUE",
        "DEM_SRS",
        "DEM_APPLY_VDATUM_SHIFT",
        "PIXEL_ERROR_THRESHOLD",
        "MAX_ITERATIONS",
        "FOOTPRINT",
    )
)


def _rpc_args(rpcs: Any, kwargs: dict[str, Any]) -> dict[str, Any]:
    """The RPC arguments of terrio's warp: GDAL's RPC items and the RPC transformer options.

    Args:
        rpcs: A `terrio.rio.rpc.RPC` (or rasterio's), or a dict of GDAL's RPC items.
        kwargs: GDAL transformer (and warp) options; the `RPC_*` ones are kept, upper-cased as
            rasterio passes them (but the `RPC_DEM` path).

    Returns:
        dict: `rpc` and `to` keyword arguments.
    """
    from terrio.rio.transform import _rpc_items, _rpc_options

    opts = {k: v for k, v in kwargs.items() if str(k).upper() in _RPC_OPTION_NAMES}
    return {"rpc": _rpc_items(rpcs), "to": _rpc_options(opts)}


def _operation_args(kwargs: dict[str, Any]) -> dict[str, str]:
    """The coordinate operation options (`ALLOW_BALLPARK`, `ONLY_BEST`, `PROMOTE_TO_3D`).

    They are read as GDAL reads a boolean: any value but NO, FALSE, OFF and 0 is true.

    Args:
        kwargs: GDAL transformer and warp options.

    Returns:
        dict: The options, their values `YES` or `NO`.

    Raises:
        ValueError: For `COORDINATE_OPERATION`, which GDAL applies and terrio has no equivalent of.
    """
    out = {}
    for k, v in kwargs.items():
        key, value = str(k).upper(), str(v).strip().upper()
        if key == "COORDINATE_OPERATION":
            raise ValueError("terrio.rio does not support COORDINATE_OPERATION")
        # ONLY_BEST=AUTO is GDAL's default.
        if key in ("ALLOW_BALLPARK", "ONLY_BEST", "PROMOTE_TO_3D") and (key, value) != (
            "ONLY_BEST",
            "AUTO",
        ):
            out[key] = "NO" if value in ("NO", "FALSE", "OFF", "0") else "YES"
    return out


def _warp_extras(kwargs: dict[str, Any]) -> dict[str, str]:
    """The GDAL warp options terrio's warp takes (`SOURCE_EXTRA`, `SAMPLE_STEPS=ALL`).

    The others are ignored, as rasterio passes on any option without checking it.

    Args:
        kwargs: GDAL transformer and warp options.

    Returns:
        dict: The warp options terrio uses.
    """
    out = {}
    for k, v in kwargs.items():
        key = str(k).upper()
        if key in ("SOURCE_EXTRA", "SAMPLE_STEPS"):
            value = str(v).strip().upper()
            if key == "SOURCE_EXTRA" or value == "ALL":
                out[key] = value
    return out


def calculate_default_transform(
    src_crs: Any,
    dst_crs: Any,
    width: int,
    height: int,
    left: float | None = None,
    bottom: float | None = None,
    right: float | None = None,
    top: float | None = None,
    gcps: Any = None,
    rpcs: Any = None,
    resolution: Any = None,
    dst_width: int | None = None,
    dst_height: int | None = None,
    src_geoloc_array: Any = None,
    **kwargs: Any,
) -> tuple[Affine, int, int]:
    """The output grid GDAL suggests for reprojecting a raster.

    Args:
        src_crs: The source CRS. `None` with georeferenced bounds: the bounds are in the target
            CRS, and the source is not reprojected.
        dst_crs: The target CRS.
        width: The source width.
        height: The source height.
        left: The source's left bound.
        bottom: The source's bottom bound.
        right: The source's right bound.
        top: The source's top bound.
        gcps: Ground control points georeferencing the source instead of bounds.
        rpcs: Rational polynomial coefficients georeferencing the source instead of bounds (an
            `RPC` or GDAL's RPC items); the source CRS is then WGS 84.
        resolution: The output resolution (a number or `(x, y)`).
        dst_width: The output width (with `dst_height`).
        dst_height: The output height.
        src_geoloc_array: Unsupported.
        **kwargs: Transformer options: `MAX_GCP_ORDER`, `SRC_METHOD` (`GCP_POLYNOMIAL`, `GCP_TPS` or
            `GCP_HOMOGRAPHY`) with GCPs; GDAL's `RPC_*` options (`RPC_HEIGHT`, `RPC_DEM`...)
            with RPCs; `ALLOW_BALLPARK`, `ONLY_BEST` and `PROMOTE_TO_3D`.

    Returns:
        tuple: `(transform, width, height)`.

    Raises:
        ValueError: If the bounds are missing or the options conflict.
    """
    if src_geoloc_array is not None:
        raise ValueError("terrio.rio supports bounds, GCPs and RPCs, not geolocation arrays")
    if sum(p is not None for p in (left, gcps, rpcs)) > 1:
        raise ValueError(
            "Bounds, gcps, rpcs, and src_geoloc_array are mutually exclusive parameters and may "
            "not be used together."
        )
    if rpcs is not None:
        left, bottom, right, top = 0.0, -float(height), float(width), 0.0
    if gcps is not None:
        if any(v is not None for v in (left, bottom, right, top)):
            raise ValueError("Bounding box parameters and gcps are mutually exclusive.")
        left, bottom, right, top = 0.0, -float(height), float(width), 0.0
    if left is None or bottom is None or right is None or top is None:
        if any(v is not None for v in (left, bottom, right, top)):
            raise ValueError("Some, but not all, bounding box parameters were provided.")
        raise ValueError("Bounds, gcps, rpcs, or src_geoloc_array are required.")
    if (dst_width is None) != (dst_height is None):
        raise ValueError("Either dst_width and dst_height must be specified or none of them.")
    dims = (dst_width, dst_height) if dst_width is not None else None
    if resolution and dims:
        raise ValueError("Resolution cannot be used with dst_width and dst_height.")
    t = from_bounds(left, bottom, right, top, width, height)
    gcp_kw = _gcp_args(gcps, kwargs) if gcps is not None else {}
    if src_crs is None and gcps is None and rpcs is None and not t.almost_equals(Affine.identity()):
        # GDAL does not reproject a source with no CRS: its geotransform is in the target CRS.
        # Bounds of pixels and lines (no geotransform) place nothing, and a CRS stays required.
        src_crs = dst_crs
    operation = _operation_args(kwargs)
    if rpcs is not None:
        rpc_kw = _rpc_args(rpcs, kwargs)
        gt, w, h = _terrio.suggested_grid(
            int(width),
            int(height),
            t.to_gdal(),
            "EPSG:4326",
            _crs_text(dst_crs),
            rpc=rpc_kw["rpc"],
            rpc_options=rpc_kw["to"],
            transform_options=operation,
        )
    else:
        gt, w, h = _terrio.suggested_grid(
            int(width),
            int(height),
            t.to_gdal(),
            _crs_text(src_crs),
            _crs_text(dst_crs),
            transform_options=operation,
            **gcp_kw,
        )
    aff = Affine.from_gdal(*gt)
    out_w, out_h = int(w), int(h)
    if resolution:
        try:
            res = (float(resolution), float(resolution))
        except TypeError:
            res = (resolution[0], resolution[0]) if len(resolution) == 1 else tuple(resolution[:2])
        xres, yres = res[0], -res[1]
        xratio, yratio = aff.a / xres, aff.e / yres
        aff = Affine(xres, aff.b, aff.c, aff.d, yres, aff.f)
        out_w = ceil(out_w * xratio)
        out_h = ceil(out_h * yratio)
    if dims:
        assert dst_width is not None and dst_height is not None
        xratio, yratio = out_w / dst_width, out_h / dst_height
        out_w, out_h = int(dst_width), int(dst_height)
        aff = Affine(aff.a * xratio, aff.b, aff.c, aff.d, aff.e * yratio, aff.f)
    return aff, out_w, out_h


def aligned_target(
    transform: Affine, width: int, height: int, resolution: Any
) -> tuple[Affine, int, int]:
    """A grid aligned on multiples of a resolution, covering a raster.

    Args:
        transform: The raster's transform.
        width: Its width.
        height: Its height.
        resolution: The resolution (a number or `(x, y)`).

    Returns:
        tuple: `(transform, width, height)`.
    """
    res = (
        (float(resolution), float(resolution))
        if isinstance(resolution, (int, float))
        else resolution
    )
    xmin = transform.xoff
    ymin = transform.yoff + height * transform.e
    xmax = transform.xoff + width * transform.a
    ymax = transform.yoff
    xmin = floor(xmin / res[0]) * res[0]
    xmax = ceil(xmax / res[0]) * res[0]
    ymin = floor(ymin / res[1]) * res[1]
    ymax = ceil(ymax / res[1]) * res[1]
    t = Affine(res[0], 0, xmin, 0, -res[1], ymax)
    return t, max(int(ceil((xmax - xmin) / res[0])), 1), max(int(ceil((ymax - ymin) / res[1])), 1)


def _nodata_arg(v: Any) -> Any:
    """A nodata value as terrio's warp takes it.

    Args:
        v: The value or None.

    Returns:
        str | float | None: The value (`"nan"` for NaN).
    """
    if v is None:
        return None
    return "nan" if isinstance(v, float) and np.isnan(v) else float(v)


def _alpha_max(dtype: Any) -> float:
    """GDAL's default `SRC_ALPHA_MAX`/`DST_ALPHA_MAX` for an alpha band of this type.

    Args:
        dtype: The alpha band's data type.

    Returns:
        float: 32767 for Int16, 65535 for UInt16, else 255.
    """
    dt = np.dtype(dtype)
    if dt == np.int16:
        return 32767.0
    if dt == np.uint16:
        return 65535.0
    return 255.0


def _transparent(alpha: np.ndarray) -> np.ndarray:
    """The source pixels GDAL's warper treats as transparent, from a binary alpha band.

    GDAL scales alpha to a density (`alpha / SRC_ALPHA_MAX` in float32, clamped at 1) and
    skips densities below 1e-9. A binary alpha band (0 or at least its maximum) is a validity
    mask: GDAL warps it exactly as a unified nodata mask. Partial transparency blends values
    by density, which terrio's warp kernel does not do, so it is refused rather than
    approximated.

    Args:
        alpha: The source alpha band.

    Returns:
        np.ndarray: True where the source pixel is transparent.

    Raises:
        ValueError: If the alpha band holds partial transparency.
    """
    density = alpha.astype(np.float32) * np.float32(1.0 / _alpha_max(alpha.dtype))
    opaque = density >= np.float32(1.0)
    transparent = density.astype(np.float64) < 1e-9
    if not np.all(opaque | transparent):
        raise ValueError(
            "terrio.rio reprojects binary alpha bands only (0 or the alpha maximum); "
            "partial transparency is not supported"
        )
    return transparent


def _sentinel(src3: np.ndarray, valid: np.ndarray) -> Any:
    """A value no valid source pixel holds in every band, to mark invalid pixels as nodata.

    With unified source nodata a pixel is invalid only when all its bands equal the nodata
    value, so the value only has to differ from every valid pixel whose bands are all equal.

    Args:
        src3: The source bands.
        valid: True where the source pixel is valid.

    Returns:
        The value (NaN for floating-point data when no valid pixel is NaN in every band).

    Raises:
        ValueError: If every value of the data type is taken.
    """
    v = src3[:, valid]
    if src3.dtype.kind == "f":
        if not np.all(np.isnan(v), axis=0).any():
            return float("nan")
        info = np.finfo(src3.dtype)
        used = set(np.unique(v[0][np.all(v == v[0], axis=0)]).tolist())
        for c in (float("-inf"), float("inf"), float(info.min), float(info.max)):
            if c not in used:
                return c
    else:
        iinfo = np.iinfo(src3.dtype)
        used_arr = np.unique(v[0][np.all(v == v[0], axis=0)]).astype(np.int64)
        used = set(used_arr.tolist())
        for c in (int(iinfo.min), int(iinfo.max)):
            if c not in used:
                return c
        for a, b in zip(used_arr[:-1].tolist(), used_arr[1:].tolist(), strict=True):
            if b - a > 1:
                return a + 1
    raise ValueError("no value is free to mark transparent source pixels")


# `GDALWarpOptions::dfWarpMemoryLimit` when `warp_mem_limit` is 0: GDAL's default, 64 MB.
_WARP_MEMORY = 64.0 * 1024 * 1024

# The data types `RegionWarp` warps directly.
_WINDOW_TYPES = frozenset(
    ("uint8", "int8", "uint16", "int16", "uint32", "int32", "uint64", "int64", "float32", "float64")
)


def _reproject_working_memory(
    sw: int,
    sh: int,
    dw: int,
    dh: int,
    bands: int,
    src_dtype: np.dtype,
    out_dtype: np.dtype,
    has_src_nodata: bool,
    has_dst_nodata: bool,
    has_src_alpha: bool,
    has_dst_alpha: bool,
) -> float:
    """`GDALWarpOperation::GetWorkingMemoryForWindow()` for a band-sourced `reproject` part.

    Follows GDAL 3.13.3's working-memory estimate.

    Args:
        sw: Source window width.
        sh: Source window height.
        dw: Destination region width.
        dh: Destination region height.
        bands: Number of bands being warped.
        src_dtype: Source sample dtype.
        out_dtype: Destination sample dtype.
        has_src_nodata: Whether source nodata is active.
        has_dst_nodata: Whether destination nodata is active.
        has_src_alpha: Whether source alpha is active.
        has_dst_alpha: Whether destination alpha or mask is active.

    Returns:
        float: Estimated working memory in bytes.
    """
    sample_bytes = max(src_dtype.itemsize, out_dtype.itemsize)
    src_bits = sample_bytes * 8 * bands
    if has_src_alpha:
        src_bits += 32
    if has_src_nodata:
        src_bits += bands
    dst_bits = out_dtype.itemsize * 8 * bands
    if has_dst_nodata:
        dst_bits += bands
    if has_dst_alpha:
        dst_bits += 32
    return (float(src_bits) * sw * sh + float(dst_bits) * dw * dh) / 8.0


def _reproject_parts(
    rw: Any,
    region: tuple[int, int, int, int],
    win: tuple[int, int, int, int],
    bands: int,
    src_dtype: np.dtype,
    out_dtype: np.dtype,
    has_src_nodata: bool,
    has_dst_nodata: bool,
    has_src_alpha: bool,
    has_dst_alpha: bool,
    mem_limit: float,
) -> list[tuple[tuple[int, int, int, int], tuple[int, int, int, int]]]:
    """Splits a destination region whose working memory exceeds `mem_limit`.

    Halves along the longer side until each part's source window fits `mem_limit`, down to
    single pixels, skipping halves whose source window is empty or cannot be transformed so an
    untransformable half never forces reading an oversized parent region.

    Args:
        rw: The region warper.
        region: `(x, y, w, h)` in destination pixels.
        win: Non-empty source window `(sx, sy, sw, sh)` for `region`.
        bands: Number of warped bands.
        src_dtype: Source sample dtype.
        out_dtype: Destination sample dtype.
        has_src_nodata: Whether source nodata is active.
        has_dst_nodata: Whether destination nodata is active.
        has_src_alpha: Whether source alpha is active.
        has_dst_alpha: Whether destination alpha or mask is active.
        mem_limit: Memory budget in bytes.

    Returns:
        list: `(part, part_window)` pairs covering `region`.
    """
    x, y, w, h = region
    if (
        _reproject_working_memory(
            win[2],
            win[3],
            w,
            h,
            bands,
            src_dtype,
            out_dtype,
            has_src_nodata,
            has_dst_nodata,
            has_src_alpha,
            has_dst_alpha,
        )
        <= mem_limit
        or w * h <= 1
    ):
        return [(region, win)]
    if w >= h:
        half = w // 2
        halves = [(x, y, half, h), (x + half, y, w - half, h)]
    else:
        half = h // 2
        halves = [(x, y, w, half), (x, y + half, w, h - half)]
    wins = [rw.source_window(p) for p in halves]
    return [
        part
        for p, v in zip(halves, wins, strict=True)
        if v is not None and v[2] > 0 and v[3] > 0
        for part in _reproject_parts(
            rw,
            p,
            v,
            bands,
            src_dtype,
            out_dtype,
            has_src_nodata,
            has_dst_nodata,
            has_src_alpha,
            has_dst_alpha,
            mem_limit,
        )
    ]


def _warp_fill_scalar(val: float, dt: np.dtype) -> Any:
    """Converts a fill/nodata scalar to `dt` using warp's half-up rounding and saturation.

    Matches Rust's `ops::warp_round` so skipped regions receive the same fill value as unwritten
    pixels initialized inside `RegionWarp`.
    """
    if dt.kind == "f":
        return dt.type(val)
    if isnan(val):
        return dt.type(0)
    info = np.iinfo(dt)
    if val <= info.min:
        return dt.type(info.min)
    if val >= info.max:
        return dt.type(info.max)
    return dt.type(max(info.min, min(info.max, floor(val + 0.5))))


def _warp_band_part(
    rw: Any,
    ds: Any,
    native: tuple[Any, int | None] | None,
    part: tuple[int, int, int, int],
    part_win: tuple[int, int, int, int],
    bidx_list: list[int],
    src_alpha: int,
    part_init: float,
    *,
    allow_masked_16bit: bool = False,
    init_dest_nodata: bool = True,
    progress: Callable[[float], Any] | None = None,
) -> tuple[np.ndarray, np.ndarray]:
    """Reads and warps one destination part, releasing the source buffer before returning."""
    _check_cancelled()
    if native is not None:
        raster, level = native
        warped, done = rw._warp_from(
            raster,
            level,
            part,
            part_win,
            bidx_list,
            init=part_init,
            padded_scale=False,
            progress=progress,
        )
    else:
        raw = ds.read(bidx_list, window=Window(*part_win))
        invalid: np.ndarray | None = None
        if isinstance(raw, np.ma.MaskedArray):
            if not init_dest_nodata:
                raise ValueError(
                    "terrio.rio does not support alpha bands or masked arrays with "
                    "init_dest_nodata=False"
                )
            if not src_alpha and _alpha_max(raw.dtype) != 255.0 and not allow_masked_16bit:
                # The mask becomes a 16-bit alpha band of 255s, a 1/257 or 1/128 density, which
                # GDAL blends into an unmasked destination's initial values.
                raise ValueError(
                    "terrio.rio does not reproject a masked 16-bit array into an unmasked "
                    "destination"
                )
            m = np.ma.getmaskarray(raw)
            invalid = np.logical_or.reduce(m[np.newaxis] if m.ndim == 2 else m, axis=0)
            raw = np.ma.getdata(raw)
        part_arr = np.asarray(raw)
        if part_arr.ndim == 2:
            part_arr = part_arr[np.newaxis]
        if src_alpha:
            transparent = _transparent(part_arr[src_alpha - 1])
            invalid = transparent if invalid is None else (invalid | transparent)
        part_mask = ~invalid if invalid is not None and bool(invalid.any()) else None
        part_arr = np.ascontiguousarray(part_arr).view()
        part_arr.flags.writeable = False
        warped, done = rw.warp(
            part, part_win, part_arr, part_mask, part_init, False, progress=progress
        )
    return np.asarray(warped), np.asarray(done)


def _native_band_source(
    ds: Any, src_dtype: np.dtype, src_alpha: int
) -> tuple[Any, int | None] | None:
    """Returns `(raster, level)` when `RegionWarp._warp_from` can read `ds` directly in Rust.

    Returns None when `src_alpha` needs Python binary-alpha validation, when `ds.read` or
    `ds._read_level` has been overridden or monkeypatched (including `WarpedVRT` and
    `DatasetWriter`), or when the source dtype is outside `_WINDOW_TYPES`.
    """
    from terrio.rio.io import _READER_READ, _READER_READ_LEVEL, DatasetReader, _OverviewRaster

    if (
        src_alpha
        or not isinstance(ds, DatasetReader)
        or not ds.count
        or src_dtype.name not in _WINDOW_TYPES
    ):
        return None
    read_level = ds._read_level
    read = ds.read
    if (
        getattr(read_level, "__func__", None) is not _READER_READ_LEVEL
        or getattr(read_level, "__self__", None) is not ds
        or getattr(read, "__func__", None) is not _READER_READ
        or getattr(read, "__self__", None) is not ds
    ):
        return None
    raster = getattr(ds, "_raster", None)
    if isinstance(raster, _terrio.Raster):
        return raster, None
    if isinstance(raster, _OverviewRaster) and isinstance(raster._base, _terrio.Raster):
        return raster._base, raster._level
    return None


def _reproject_band(
    source: Any,
    destination: Any,
    gcps: Any,
    rpcs: Any,
    src_crs: Any,
    src_nodata: Any,
    dst_transform: Affine | None,
    dst_crs: Any,
    dst_nodata: Any,
    dst_resolution: Any,
    src_alpha: int,
    dst_alpha: int,
    masked: bool,
    rs: Resampling,
    name: str,
    init_dest_nodata: bool,
    tolerance: float,
    warp_mem_limit: int,
    grid_invariant: bool | None,
    periodic_longitude: bool | None,
    progress: Callable[[float], Any] | None,
    kwargs: dict[str, Any],
) -> tuple[Any, Affine] | None:
    """Reprojects a `Band` source in bounded memory, one output part at a time.

    Mirrors the grid/CRS/alpha/nodata setup in `reproject`'s array/fallback path below — keep both
    paths in sync when changing destination-grid or warp-option handling.

    Returns None only when the source or destination dtype is outside `_WINDOW_TYPES` (for
    example complex bands), letting the caller fall back to the array path.
    """
    from terrio.rio import Band
    from terrio.rio.io import _sum_scale

    ds, bidx = source.ds, source.bidx
    ds._check_open()
    bidx_list = (
        [int(bidx)]
        if isinstance(bidx, (int, np.integer, numbers.Integral))
        else [int(b) for b in bidx]
    )
    src_count = len(bidx_list)
    for b in bidx_list:
        if b not in ds.indexes:
            raise IndexError(f"band index {b} out of range (not in {ds.indexes})")
    src_w, src_h = int(ds.width), int(ds.height)
    src_dtype = np.dtype("complex64" if source.dtype == "complex_int16" else source.dtype)
    georeferenced = not ds.transform.almost_equals(Affine.identity())
    src_transform: Affine = ds.transform
    src_crs = src_crs or ds.crs
    if rpcs:
        # The dataset's own RPCs, as GDAL warps a dataset with SRC_METHOD=RPC.
        rpcs = ds.rpcs or rpcs
        # As rasterio, which checks the CRS where it computes the destination grid.
        computes_grid = dst_transform is None and not isinstance(destination, Band)
        if computes_grid and src_crs is not None and CRS.from_user_input(src_crs).to_epsg() != 4326:
            raise RPCError(
                "Reprojecting with rational polynomial coefficients using source CRS other "
                "than EPSG:4326"
            )
    else:
        rpcs = None
        ds_gcps, ds_gcp_crs = ds.gcps
        if ds_gcps and not ds._georeferenced:
            gcps = ds_gcps
            src_crs = src_crs or ds_gcp_crs
    if src_nodata is None:
        src_nodata = ds.nodata
    if src_crs is None and rpcs is not None:
        src_crs = "EPSG:4326"
    if src_crs is None and georeferenced:
        # A dataset with no CRS is not reprojected: its geotransform is in the destination CRS
        # (the destination dataset's when none is given).
        src_crs = dst_crs
        if src_crs is None and isinstance(destination, Band):
            src_crs = destination.ds.crs
    if src_crs is None:
        raise CRSError("A source CRS is required")
    if dst_crs is None and isinstance(destination, Band):
        # As rasterio: a dataset's band is warped into that dataset's CRS.
        dst_crs = destination.ds.crs or None
    if dst_crs is None:
        dst_crs = src_crs

    dest_band = None
    if isinstance(destination, Band):
        dest_band = destination
        dst_h, dst_w = destination.shape
        if dst_transform is None:
            dst_transform = destination.ds.transform
        dst_crs = dst_crs if dst_crs is not None else destination.ds.crs
        if dst_nodata is None:
            dst_nodata = destination.ds.nodata
        dest_arr = None
    elif destination is not None:
        dest_arr = destination
        d3 = destination.shape
        dst_h, dst_w = d3[-2], d3[-1]
    else:
        dest_arr = None

    gcp_kw = _gcp_args(gcps, kwargs) if gcps is not None else {}
    rpc_kw = _rpc_args(rpcs, kwargs) if rpcs is not None else {}
    if gcps is not None or rpcs is not None:
        src_transform = Affine.identity()
    if dst_transform is None:
        kw: dict[str, Any] = {"resolution": dst_resolution}
        if dest_arr is not None:
            kw = {"dst_width": dst_w, "dst_height": dst_h}
        if rpcs is not None:
            # As rasterio: without the transformer options.
            dst_transform, dst_w, dst_h = calculate_default_transform(
                src_crs, dst_crs, src_w, src_h, rpcs=rpcs, **kw
            )
        elif gcps is not None:
            dst_transform, dst_w, dst_h = calculate_default_transform(
                src_crs, dst_crs, src_w, src_h, gcps=gcps, **kw, **kwargs
            )
        else:
            left, bottom, right, top = array_bounds(src_h, src_w, src_transform)
            dst_transform, dst_w, dst_h = calculate_default_transform(
                src_crs, dst_crs, src_w, src_h, left, bottom, right, top, **kw
            )
    created_dest = dest_arr is None and dest_band is None
    if dst_nodata is None and src_nodata is not None:
        dst_nodata = src_nodata
    dst_masked = masked if created_dest else isinstance(dest_arr, np.ma.MaskedArray)
    if (src_alpha or dst_alpha or dst_masked) and not init_dest_nodata:
        raise ValueError(
            "terrio.rio does not support alpha bands or masked arrays with init_dest_nodata=False"
        )
    out_dtype = (
        src_dtype
        if created_dest
        else (dest_arr.dtype if dest_arr is not None else np.dtype(dest_band.dtype))  # type: ignore[union-attr]
    )
    if src_alpha and not 1 <= src_alpha <= src_count:
        raise ValueError(f"src_alpha {src_alpha} is not a source band (1-{src_count})")
    if src_count == 0 or src_dtype.name not in _WINDOW_TYPES or out_dtype.name not in _WINDOW_TYPES:
        return None
    if dest_arr is not None:
        data = np.ma.getdata(dest_arr) if dst_masked else dest_arr
        if dst_alpha and (data.ndim != 3 or not 1 <= dst_alpha <= data.shape[0]):
            raise ValueError(f"dst_alpha {dst_alpha} is not a destination band")
        if data.ndim == 3 and data.shape[0] < src_count:
            raise ValueError(
                f"could not broadcast input array from shape ({src_count},{dst_h},{dst_w}) "
                f"into shape {data.shape}"
            )
    else:
        if created_dest and dst_alpha and not 1 <= dst_alpha <= src_count:
            raise ValueError(f"dst_alpha {dst_alpha} is not a destination band")
        data = None

    wo = _warp_extras(kwargs)
    source_extra: int | None = None
    if "SOURCE_EXTRA" in wo:
        try:
            source_extra = int(wo["SOURCE_EXTRA"].strip())
        except ValueError:
            raise ValueError("SOURCE_EXTRA must be an integer") from None
        if source_extra < 0:
            raise ValueError("SOURCE_EXTRA must be a non-negative integer")
    sample_steps_all = wo.get("SAMPLE_STEPS", "").upper() == "ALL"

    sum_scale = _sum_scale(ds, src_w, src_h) if rs == Resampling.sum else 1.0
    et = 0.0 if "to" in rpc_kw and "RPC_DEM" in rpc_kw["to"] else float(tolerance)
    src_nd_list = [None if src_nodata is None else float(src_nodata)] * src_count
    dst_nd_val = None if dst_nodata is None else float(dst_nodata)
    dst_aff = Affine(*dst_transform[:6])
    rw_extra: dict[str, Any] = {}
    if gcp_kw:
        rw_extra.update(
            gcps=gcp_kw["gcps"], gcp_order=gcp_kw["order"], gcp_method=gcp_kw["gcp_method"]
        )
    if rpc_kw:
        rw_extra.update(rpc=rpc_kw["rpc"], rpc_options=rpc_kw["to"])
    if operation := _operation_args(kwargs):
        rw_extra["transform_options"] = operation
    rw = _terrio.RegionWarp(
        (src_w, src_h),
        src_transform.to_gdal(),
        _crs_text(src_crs),
        _crs_text(dst_crs),
        dst_aff.to_gdal(),
        name,
        et,
        _gdal_typename(out_dtype.name),
        src_nd_list,
        dst_nd_val,
        sum_scale=sum_scale,
        grid_invariant=grid_invariant,
        periodic_longitude=periodic_longitude,
        source_extra=source_extra,
        sample_steps_all=sample_steps_all,
        resolve_working_type=True,
        **rw_extra,
    )

    mem_limit = float(warp_mem_limit) * 1024 * 1024 if warp_mem_limit > 0 else _WARP_MEMORY
    full_region = (0, 0, int(dst_w), int(dst_h))
    if dst_w == 0 or dst_h == 0:
        parts: list[tuple[tuple[int, int, int, int], tuple[int, int, int, int]]] = []
    else:
        win = rw.source_window(full_region)
        if win is None or win[2] <= 0 or win[3] <= 0:
            parts = []
        else:
            parts = _reproject_parts(
                rw,
                full_region,
                win,
                src_count,
                src_dtype,
                out_dtype,
                src_nodata is not None,
                dst_nodata is not None,
                bool(src_alpha),
                bool(dst_alpha or dst_masked),
                mem_limit,
            )
    if rs == Resampling.sum:
        # Refused before any window is read when the largest part exceeds the sum budget.
        largest = max((pw[2] * pw[3] for _, pw in parts), default=0)
        _terrio._check_sum_window(largest, src_dtype.itemsize * src_count)

    fill_val = 0.0 if dst_nodata is None else float(dst_nodata)
    fill_scalar = _warp_fill_scalar(fill_val, out_dtype)
    # Stage into `out_buf` so caller-supplied arrays (and Band destinations) are left unchanged
    # if any source read or alpha check raises partway through.
    if init_dest_nodata or created_dest:
        out_buf = np.full((src_count, dst_h, dst_w), fill_scalar, out_dtype)
    elif dest_band is not None:
        base = np.asarray(dest_band.ds.read(dest_band.bidx))
        base3 = base[np.newaxis] if base.ndim == 2 else base[:src_count]
        out_buf = np.array(base3, dtype=out_dtype, copy=True)
    else:
        assert data is not None
        base3 = (
            np.broadcast_to(data[np.newaxis], (src_count, dst_h, dst_w))
            if data.ndim == 2
            else data[:src_count]
        )
        out_buf = np.array(base3, dtype=out_dtype, copy=True)

    # Keep the output-validity (nodata avoidance) decision tied to the logical destination rather
    # than individual memory-subdivided parts.
    if init_dest_nodata or created_dest:
        part_init = fill_val
    elif dst_nodata is not None:
        nd_f = float(dst_nodata)
        existing = out_buf[0]
        has_nd = bool(np.isnan(existing).any()) if isnan(nd_f) else bool((existing == nd_f).any())
        part_init = nd_f if has_nd else (0.0 if nd_f != 0.0 else 1.0)
    else:
        part_init = 0.0

    written = np.zeros((dst_h, dst_w), bool) if (dst_alpha or dst_masked) else None
    native = _native_band_source(ds, src_dtype, src_alpha)
    allow_masked_16bit = bool(dst_masked or dst_alpha)
    tracker = _ProgressTracker(progress) if progress is not None else None
    if tracker is not None:
        tracker.report(0.0)
    total_area = sum(p[2] * p[3] for p, _ in parts) or 1
    done_area = 0
    for part, part_win in parts:
        _check_cancelled()
        px, py, pw, ph = part
        part_area = pw * ph
        part_start = done_area / total_area
        part_end = (done_area + part_area) / total_area
        part_progress = tracker.sub_callback(part_start, part_end) if tracker is not None else None
        rows, cols = slice(py, py + ph), slice(px, px + pw)
        warped, done = _warp_band_part(
            rw,
            ds,
            native,
            part,
            part_win,
            bidx_list,
            src_alpha,
            part_init,
            allow_masked_16bit=allow_masked_16bit,
            init_dest_nodata=init_dest_nodata,
            progress=part_progress,
        )
        if written is not None:
            written[rows, cols] = done
        if init_dest_nodata or created_dest or bool(done.all()):
            out_buf[:, rows, cols] = warped
        else:
            out_buf[:, rows, cols] = np.where(done, warped, out_buf[:, rows, cols])
        done_area += part_area
        if tracker is not None and done_area < total_area:
            tracker.report_intermediate(part_end)

    if tracker is not None:
        tracker.report(1.0)
    else:
        _check_cancelled()
    alpha_out = None
    if dst_alpha:
        assert written is not None
        alpha_out = (written * _alpha_max(out_dtype)).astype(out_dtype)
    if dest_band is not None:
        # GDAL writes the destination alpha before the warped bands.
        if alpha_out is not None:
            dest_band.ds.write(alpha_out, dst_alpha)
        dest_is_scalar = isinstance(dest_band.bidx, (int, np.integer, numbers.Integral))
        dest_band.ds.write(out_buf[0] if dest_is_scalar else out_buf, dest_band.bidx)
        return dest_band, dst_transform
    if created_dest:
        if dst_masked:
            assert written is not None
            mask = np.repeat(~written[np.newaxis], src_count, 0)
            return np.ma.masked_array(out_buf, mask=mask), dst_transform
        return out_buf, dst_transform
    assert dest_arr is not None and data is not None
    # GDAL writes destination alpha before warped bands; only bands past `src_count` survive.
    if alpha_out is not None and dst_alpha > src_count:
        data[dst_alpha - 1] = alpha_out
    if data.ndim == 2:
        data[...] = out_buf[0]
    else:
        data[:src_count] = out_buf
    if dst_masked:
        assert written is not None
        data_mask: Any = (
            ~written if data.ndim == 2 else np.repeat(~written[np.newaxis], data.shape[0], 0)
        )
        return np.ma.masked_array(data, mask=data_mask), dst_transform
    return dest_arr, dst_transform


def reproject(
    source: Any,
    destination: Any = None,
    src_transform: Affine | None = None,
    gcps: Any = None,
    rpcs: Any = None,
    src_crs: Any = None,
    src_nodata: Any = None,
    dst_transform: Affine | None = None,
    dst_crs: Any = None,
    dst_nodata: Any = None,
    dst_resolution: Any = None,
    src_alpha: int = 0,
    dst_alpha: int = 0,
    masked: bool = False,
    resampling: Resampling = Resampling.nearest,
    num_threads: int = 1,
    init_dest_nodata: bool = True,
    tolerance: float = 0.125,
    warp_mem_limit: int = 0,
    src_geoloc_array: Any = None,
    grid_invariant: bool | None = None,
    periodic_longitude: bool | None = None,
    progress: Callable[[float], Any] | None = None,
    **kwargs: Any,
) -> tuple[Any, Affine]:
    """Reprojects a raster array (or band) into another grid.

    Args:
        source: A 2-D or 3-D array, a `Band` (`terrio.rio.band(dataset, bidx)`) or a dataset.
            A masked array is warped with its mask as an alpha band, as rasterio does.
            With `sum`, each pixel of a dataset opened at an overview level (`overview_level`)
            counts for the full-resolution pixels it stands for.
        destination: A 2-D or 3-D array (or a `Band` of a writer) to fill; created when None.
            For a masked array, a new masked array over its data is returned, masked where
            nothing was warped, as rasterio does.
        src_transform: The source's transform (arrays only).
        gcps: Ground control points georeferencing the source (arrays; datasets with GCPs give
            theirs), warped with a GCP polynomial or thin plate splines (see `**kwargs`).
        rpcs: Rational polynomial coefficients georeferencing the source (an `RPC` or GDAL's RPC
            items; a dataset source is warped by its own RPCs), warped with GDAL's RPC
            transformer, in WGS 84 (see `**kwargs`).
        src_crs: The source CRS (arrays only; datasets give theirs). A dataset with a geotransform
            and no CRS is not reprojected: its geotransform is in the destination CRS.
        src_nodata: The source nodata value (by default, the dataset's).
        dst_transform: The destination's transform; computed when None.
        dst_crs: The destination CRS (by default, the source's).
        dst_nodata: The destination nodata value (by default, the source's).
        dst_resolution: The destination resolution, when its grid is computed.
        src_alpha: The 1-based index of the source alpha band (binary alpha only: 0 is
            transparent, the alpha maximum opaque). It is warped as a data band too, as
            rasterio does.
        dst_alpha: The 1-based index of the destination band to receive alpha: the alpha
            maximum where a pixel was warped, else 0.
        masked: Return a masked array (see `destination`) when the destination is created.
        resampling: The resampling method.
        num_threads: Unused.
        init_dest_nodata: Fill the destination with nodata first (else keep its values where
            nothing is warped).
        tolerance: The approximate transformer's maximum error, in pixels.
        warp_mem_limit: The warp's working-memory limit in MB for band and dataset sources
            (0: GDAL's default, 64 MB). Destination regions whose source window exceeds this
            budget are subdivided and warped a part at a time, reading only each part's source
            window; pixels are identical to a single-pass warp under grid-invariant sampling
            (the default), whereas `grid_invariant=False` uses chunk-dependent sampling whose
            chunk boundaries shift when subdivided.
        src_geoloc_array: Unsupported.
        grid_invariant: Keep values independent of tiles (default); False selects GDAL's
            chunk-dependent sampling. None follows TERRIO_WARP_GRID.
        periodic_longitude: Wrap interpolation across the stored edge of a geographic source
            covering one turn of longitude (default); False keeps it inside the stored columns,
            for fields that are not continuous across that edge.
        progress: Called synchronously with a nondecreasing fraction in `[0, 1]`. Returning `None`
            or a truthy value continues; returning a falsy value other than `None` cancels the
            reprojection with `terrio.errors.CancelledError` without modifying `destination`.
        **kwargs: GDAL transformer options: `MAX_GCP_ORDER` and `SRC_METHOD` (`GCP_POLYNOMIAL`,
            `GCP_TPS` or `GCP_HOMOGRAPHY`) with GCPs; `RPC_HEIGHT`, `RPC_HEIGHT_SCALE`, `RPC_DEM`
            (warped with exact transformations, as rasterio), `RPC_DEMINTERPOLATION`,
            `RPC_DEM_MISSING_VALUE` and the other `RPC_*` options with RPCs; `ALLOW_BALLPARK`,
            `ONLY_BEST` and `PROMOTE_TO_3D`; the warp options
            `SOURCE_EXTRA` and `SAMPLE_STEPS`. Other options are unused.

    Returns:
        tuple: `(destination, dst_transform)`.

    Raises:
        ValueError: If the arguments conflict or are not supported.
        ResourceLimitError: If a `sum` of a band or dataset would hold more than
            `TERRIO_WARP_SUM_MAX_BYTES` (4 GiB by default) in its largest warped part; it is
            raised before any pixels are read.
    """
    from terrio.rio import Band
    from terrio.rio.io import DatasetBase, _sum_scale

    progress = _validate_progress(progress)
    _check_cancelled()
    if sum(p is not None for p in (src_transform, gcps, rpcs, src_geoloc_array)) > 1:
        raise ValueError(
            "src_transform, gcps, rpcs, and src_geoloc_array are mutually exclusive parameters "
            "and may not be used together."
        )
    if src_geoloc_array is not None:
        raise ValueError("terrio.rio reprojects with affine transforms, GCPs and RPCs only")
    try:
        if resampling == 7:
            raise ValueError("Gauss resampling is not supported")
        rs = Resampling(resampling)
        name = _WARP_NAMES[rs]
    except (ValueError, KeyError):
        raise ValueError(
            "resampling must be one of: "
            + ", ".join(f"Resampling.{r.name}" for r in SUPPORTED_RESAMPLING)
        ) from None
    if destination is None and dst_transform is not None:
        raise ValueError("Must provide destination if dst_transform is provided.")

    # The source pixels and grid. With `sum`, the full-resolution pixels each pixel stands for.
    sum_scale = 1.0
    if isinstance(source, DatasetBase):
        source = Band(source, list(source.indexes), source.dtypes[0], source.shape)
    if isinstance(source, Band):
        result = _reproject_band(
            source,
            destination,
            gcps,
            rpcs,
            src_crs,
            src_nodata,
            dst_transform,
            dst_crs,
            dst_nodata,
            dst_resolution,
            src_alpha,
            dst_alpha,
            masked,
            rs,
            name,
            init_dest_nodata,
            tolerance,
            warp_mem_limit,
            grid_invariant,
            periodic_longitude,
            progress,
            kwargs,
        )
        if result is not None:
            return result
    # Array and fallback path (mirrors `_reproject_band` above — keep setup rules in sync).
    # A dataset with a geotransform, which stands in for a missing CRS below.
    georeferenced = isinstance(source, Band) and not source.ds.transform.almost_equals(
        Affine.identity()
    )
    if isinstance(source, Band):
        ds, bidx = source.ds, source.bidx
        if rs == Resampling.sum:
            # Refused before the bands are read when their memory would exceed the budget.
            count = len(bidx) if isinstance(bidx, (list, tuple)) else 1
            _terrio._check_sum_window(ds.width * ds.height, np.dtype(source.dtype).itemsize * count)
            sum_scale = _sum_scale(ds, ds.width, ds.height)
        src_transform = ds.transform
        src_crs = src_crs or ds.crs
        arr = ds.read(bidx)
        if rpcs:
            # The dataset's own RPCs, as GDAL warps a dataset with SRC_METHOD=RPC.
            rpcs = ds.rpcs or rpcs
            # As rasterio, which checks the CRS where it computes the destination grid.
            computes_grid = dst_transform is None and not isinstance(destination, Band)
            if (
                computes_grid
                and src_crs is not None
                and CRS.from_user_input(src_crs).to_epsg() != 4326
            ):
                raise RPCError(
                    "Reprojecting with rational polynomial coefficients using source CRS other "
                    "than EPSG:4326"
                )
        else:
            rpcs = None
            ds_gcps, ds_gcp_crs = ds.gcps
            if ds_gcps and not ds._georeferenced:
                gcps = ds_gcps
                src_crs = src_crs or ds_gcp_crs
        if src_nodata is None:
            src_nodata = ds.nodata
    else:
        arr = source
        if src_transform is None and gcps is None and rpcs is None:
            raise ValueError("src_transform is required for arrays")
    src_valid = None
    if isinstance(arr, np.ma.MaskedArray):
        # rasterio warps a masked array with its mask as an alpha band: a pixel masked in any
        # band is transparent, and the fill value is not a nodata value.
        m = np.ma.getmaskarray(arr)
        src_valid = ~np.logical_or.reduce(m[np.newaxis] if m.ndim == 2 else m, axis=0)
        arr = np.ma.getdata(arr)
    arr = np.asarray(arr)
    src_2d = arr.ndim == 2
    src3 = arr[np.newaxis] if src_2d else arr
    src_count, src_h, src_w = src3.shape
    if src_crs is None and rpcs is not None:
        src_crs = "EPSG:4326"
    if src_crs is None and georeferenced:
        # A dataset with no CRS is not reprojected: its geotransform is in the destination CRS
        # (the destination dataset's when none is given).
        src_crs = dst_crs
        if src_crs is None and isinstance(destination, Band):
            src_crs = destination.ds.crs
    if src_crs is None:
        raise CRSError("A source CRS is required")
    if dst_crs is None and isinstance(destination, Band):
        # As rasterio: a dataset's band is warped into that dataset's CRS.
        dst_crs = destination.ds.crs or None
    if dst_crs is None:
        dst_crs = src_crs

    # The destination grid.
    dest_band = None
    if isinstance(destination, Band):
        dest_band = destination
        dst_h, dst_w = destination.shape
        if dst_transform is None:
            dst_transform = destination.ds.transform
        dst_crs = dst_crs if dst_crs is not None else destination.ds.crs
        if dst_nodata is None:
            dst_nodata = destination.ds.nodata
        dest_arr = None
    elif destination is not None:
        dest_arr = destination
        d3 = destination.shape
        dst_h, dst_w = d3[-2], d3[-1]
    else:
        dest_arr = None
    gcp_kw = _gcp_args(gcps, kwargs) if gcps is not None else {}
    rpc_kw = _rpc_args(rpcs, kwargs) if rpcs is not None else {}
    if gcps is not None or rpcs is not None:
        src_transform = Affine.identity()
    assert src_transform is not None
    if dst_transform is None:
        kw: dict[str, Any] = {"resolution": dst_resolution}
        if dest_arr is not None:
            kw = {"dst_width": dst_w, "dst_height": dst_h}
        if rpcs is not None:
            # As rasterio: without the transformer options.
            dst_transform, dst_w, dst_h = calculate_default_transform(
                src_crs, dst_crs, src_w, src_h, rpcs=rpcs, **kw
            )
        elif gcps is not None:
            dst_transform, dst_w, dst_h = calculate_default_transform(
                src_crs, dst_crs, src_w, src_h, gcps=gcps, **kw, **kwargs
            )
        else:
            left, bottom, right, top = array_bounds(src_h, src_w, src_transform)
            dst_transform, dst_w, dst_h = calculate_default_transform(
                src_crs, dst_crs, src_w, src_h, left, bottom, right, top, **kw
            )
    if dest_arr is None and dest_band is None:
        dest_arr = np.empty((src_count, dst_h, dst_w), dtype=arr.dtype)
        if masked:
            dest_arr = np.ma.masked_array(dest_arr)
    if dst_nodata is None and src_nodata is not None:
        dst_nodata = src_nodata
    # rasterio gives a masked destination an alpha band, and its mask from that alpha.
    dst_masked = isinstance(dest_arr, np.ma.MaskedArray)
    if (src_alpha or dst_alpha or src_valid is not None or dst_masked) and not init_dest_nodata:
        raise ValueError(
            "terrio.rio does not support alpha bands or masked arrays with init_dest_nodata=False"
        )

    out_dtype = dest_arr.dtype if dest_arr is not None else np.dtype(dest_band.dtype)  # type: ignore[union-attr]
    if src_alpha and not 1 <= src_alpha <= src_count:
        raise ValueError(f"src_alpha {src_alpha} is not a source band (1-{src_count})")
    # A binary source alpha (or a masked array's mask) is a unified validity mask: transparent
    # pixels become nodata in every band, under the given nodata value or a free sentinel.
    transparent = None
    if src_alpha:
        transparent = _transparent(src3[src_alpha - 1])
    elif src_valid is not None:
        if _alpha_max(src3.dtype) != 255.0 and not (dst_masked or dst_alpha):
            # The mask becomes a 16-bit alpha band of 255s, a 1/257 or 1/128 density, which
            # GDAL blends into an unmasked destination's initial values.
            raise ValueError(
                "terrio.rio does not reproject a masked 16-bit array into an unmasked destination"
            )
        transparent = ~src_valid
    invalid = None
    warp_nodata = src_nodata
    if transparent is not None and transparent.any():
        invalid = transparent
        if src_nodata is not None:
            nd = float(src_nodata)
            same = np.isnan(src3) if np.isnan(nd) else src3 == nd
            invalid = invalid | np.all(same, axis=0)
            fill = src_nodata
        else:
            fill = _sentinel(src3, ~transparent)
        src3 = src3.copy()
        src3[:, transparent] = fill
        warp_nodata = fill
    src_raster = _terrio.Raster.from_array(
        np.ascontiguousarray(src3),
        src_transform.to_gdal(),
        _crs_text(src_crs),
        None if warp_nodata is None else float(warp_nodata),
        _keep_nodata=True,
    )
    ot = _gdal_typename(np.dtype(out_dtype).name)
    dstnd: Any = _nodata_arg(dst_nodata) if dst_nodata is not None else "none"
    initial = None
    if not init_dest_nodata:
        # As GDAL without INIT_DEST: the warp starts from the destination's values, which pixels
        # nothing is warped to keep, and from which GDAL makes each chunk's validity mask.
        base = dest_arr if dest_arr is not None else dest_band.ds.read(dest_band.bidx)  # type: ignore[union-attr]
        base3 = np.asarray(base)
        base3 = base3[np.newaxis] if base3.ndim == 2 else base3[: src3.shape[0]]
        initial = _terrio.Raster.from_array(
            np.ascontiguousarray(base3),
            Affine(*dst_transform[:6]).to_gdal(),
            _crs_text(dst_crs),
            None,
        )
    common = dict(
        t_srs=_crs_text(dst_crs),
        dst_transform=Affine(*dst_transform[:6]).to_gdal(),
        ts=(int(dst_w), int(dst_h)),
        resampling=name,
        # As rasterio: exact transformations with an RPC DEM.
        et=0.0 if "to" in rpc_kw and "RPC_DEM" in rpc_kw["to"] else tolerance,
        wo=_warp_extras(kwargs),
        grid_invariant=grid_invariant,
        periodic_longitude=periodic_longitude,
        **gcp_kw,
        **rpc_kw,
    )
    common["to"] = {**_operation_args(kwargs), **rpc_kw.get("to", {})}
    tracker = (
        _ProgressTracker(progress) if (progress is not None and (dst_alpha or dst_masked)) else None
    )
    if tracker is not None:
        tracker.report(0.0)
    data_progress = tracker.sub_callback(0.0, 0.8) if tracker is not None else progress
    out = _terrio.warp(
        src_raster,
        # An explicit source nodata is unified across bands, as rasterio's warps
        # (UNIFIED_SRC_NODATA=YES).
        srcnodata=_nodata_arg(warp_nodata) if warp_nodata is not None else "none",
        dstnodata=dstnd,
        ot=ot,
        init=initial,
        _sum_scale=sum_scale,
        progress=data_progress,
        **common,
    )
    res = np.asarray(out.read())
    written = None
    if dst_alpha or dst_masked:
        _check_cancelled()
        # The pixels the warp wrote, from a one-band warp with the same validity: GDAL sets
        # the destination alpha to its maximum there and to 0 elsewhere.
        if invalid is None and src_nodata is not None:
            nd = float(src_nodata)
            same = np.isnan(src3) if np.isnan(nd) else src3 == nd
            invalid = np.all(same, axis=0)
        ones = np.ones((1, src_h, src_w), np.float32)
        if invalid is not None:
            ones[0][invalid] = 0
        has_invalid = invalid is not None and bool(invalid.any())
        mask_progress = tracker.sub_callback(0.8, 1.0) if tracker is not None else None
        written = ~np.isnan(
            np.asarray(
                _terrio.warp(
                    _terrio.Raster.from_array(
                        ones,
                        src_transform.to_gdal(),
                        _crs_text(src_crs),
                        0.0 if has_invalid else None,
                    ),
                    srcnodata=0.0 if has_invalid else "none",
                    dstnodata="nan",
                    ot="Float32",
                    progress=mask_progress,
                    **common,
                ).read()
            )[0]
        )
    if tracker is not None:
        tracker.report(1.0)
    else:
        _check_cancelled()
    alpha_out = None
    if dst_alpha:
        assert written is not None
        alpha_out = (written * _alpha_max(out_dtype)).astype(out_dtype)
    if dest_band is not None:
        # GDAL writes the destination alpha before the warped bands.
        if alpha_out is not None:
            dest_band.ds.write(alpha_out, dst_alpha)
        dest_is_scalar = isinstance(dest_band.bidx, (int, np.integer, numbers.Integral))
        dest_band.ds.write(res[0] if dest_is_scalar else res, dest_band.bidx)
        return dest_band, dst_transform
    assert dest_arr is not None
    data = np.ma.getdata(dest_arr) if dst_masked else dest_arr
    if alpha_out is not None:
        if data.ndim != 3 or not 1 <= dst_alpha <= data.shape[0]:
            raise ValueError(f"dst_alpha {dst_alpha} is not a destination band")
        data[dst_alpha - 1] = alpha_out
    if data.ndim == 2:
        data[...] = res[0]
    elif data.shape[0] != res.shape[0] and data.shape[0] > res.shape[0]:
        # rasterio warps source band i to destination band i when the counts differ.
        data[: res.shape[0]] = res
    else:
        data[...] = res
    if dst_masked:
        # As rasterio: a new masked array over the destination's data, masked where nothing
        # was warped.
        assert written is not None
        mask = ~written if data.ndim == 2 else np.repeat(~written[np.newaxis], data.shape[0], 0)
        return np.ma.masked_array(data, mask=mask), dst_transform
    return dest_arr, dst_transform


__all__ = [
    "SUPPORTED_RESAMPLING",
    "aligned_target",
    "calculate_default_transform",
    "reproject",
    "transform",
    "transform_bounds",
    "transform_geom",
]
