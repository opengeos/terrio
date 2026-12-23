"""Zonal statistics of every 2-D slice of a cube, streamed with `terrio.ZonalReducer`.

The result is a vector data cube: a `geometry` dimension indexed by the zones' geometries
(Shapely or WKB, in their own CRS, recorded as the grid mapping), the array's other dimensions, and
`statistic`. The zones' attributes are coordinates along `geometry`.
"""

from __future__ import annotations

import contextlib
import itertools
import math
import os
import sys
import warnings
from collections.abc import Hashable, Sequence
from concurrent.futures import ThreadPoolExecutor
from types import FrameType
from typing import Any

import numpy as np
import xarray
from affine import Affine

from terrio import _terrio
from terrio.rio.crs import CRS
from terrio.xarray import _ops

# Pixels per strip: a zone's values are dropped once its last strip is reduced.
_STRIP_PIXELS = 2**20
# Bytes held by default: the pixels read, the batch read ahead and the values sorted
# statistics keep.
BATCH_BYTES = 512 * 2**20


def _outside_level() -> int:
    """The `stacklevel` of the first caller outside terrio, for a warning about its call."""
    here = os.path.dirname(os.path.dirname(__file__))
    frame: FrameType | None = sys._getframe(1)
    level = 1
    while frame is not None and frame.f_code.co_filename.startswith(here + os.sep):
        frame, level = frame.f_back, level + 1
    return level


def zones_layer(zones: Any, crs: Any, layer: str | None = None) -> _terrio.Layer:
    """`zones` as one `Layer` with its attributes; plain geometries are in `crs`."""
    if layer is not None:
        if _ops._is_path(zones):
            return _terrio.open_vector(os.fspath(zones))[layer]
        if isinstance(zones, _terrio.VectorDataset):
            return zones[layer]
        if isinstance(zones, _terrio.Layer):
            if zones.name != layer:
                raise ValueError(f"no layer named '{layer}': the zones are layer '{zones.name}'")
        else:
            raise ValueError("layer= applies to a vector file, a VectorDataset or a Layer")
    src = _ops.in_crs(zones, crs)
    if isinstance(src, _terrio.Layer):
        return src
    if getattr(src, "crs", None) is not None and hasattr(src, "geometry"):
        # GeoPandas, with its columns
        frame = src if hasattr(src, "columns") else src.to_frame(name="geometry")
        # Arrow selects the first geometry field. Preserve attributes, with the active
        # geometry first when a GeoDataFrame has several geometry columns.
        active = frame.geometry.name
        frame = frame[[active, *(name for name in frame.columns if name != active)]]
        try:
            return _terrio.Layer.from_arrow(frame)
        except ImportError:  # no pyarrow
            return _terrio.Layer.from_geojson(frame.__geo_interface__, crs=frame.crs.to_wkt())
    if (
        _ops._is_path(src)
        or isinstance(src, _terrio.VectorDataset)
        or hasattr(src, "__arrow_c_stream__")
        or hasattr(src, "__arrow_c_array__")
    ):
        return _ops.geometry_input(src)
    return _terrio.Layer.from_geojson(src)  # no CRS on either side: EPSG:4326


def _prepared(da: xarray.DataArray) -> tuple:
    """`da` as terrio reads it: other dims, then y and x, north-up.

    Also its other dims, their coords, its nodata (None for NaN) and its grid (width, height,
    transform, CRS, strip rows).
    """
    g = _ops._grid(da)
    other = [d for d in da.dims if d not in (g.y, g.x)]
    coords = {
        name: c
        for name, c in da.coords.items()
        if set(c.dims) <= set(other)
        and not {"crs_wkt", "spatial_ref"} & set(c.attrs)  # not the grid mapping
    }
    conflicts = {"geometry", "statistic"} & (set(other) | set(coords))
    if conflicts:
        raise ValueError(
            f"zonal_stats reserves result names {sorted(conflicts)}; "
            "rename the input dimensions or coordinates first"
        )
    da = da.transpose(*other, g.y, g.x)
    if g.ascending:
        da = da.isel({g.y: slice(None, None, -1)})
    if g.reversed_x:
        da = da.isel({g.x: slice(None, None, -1)})
    nodata = g.nodata
    if nodata is not None and np.isnan(nodata):
        nodata = None  # NaN: terrio leaves non-finite pixels out
    rows = max(1, _STRIP_PIXELS // max(da.sizes[g.x], 1))
    y_chunks = da.chunksizes.get(g.y) if da.chunks is not None else None
    if y_chunks and len(y_chunks) > 1:
        rows = _strip_rows(rows, y_chunks)
    grid = (
        da.sizes[g.x],
        da.sizes[g.y],
        tuple(g.transform.to_gdal()),
        g.crs.to_wkt() if g.crs is not None else None,
        rows,
    )
    return da, other, coords, None if nodata is None else float(nodata), grid


def _weights(weights: Any) -> tuple:
    """`weights` as terrio reads it (north-up y, x), its nodata and grid (without strip rows)."""
    if not isinstance(weights, xarray.DataArray):
        raise TypeError(
            "weights of a cube must be a 2-D DataArray on the arrays' grid, not "
            f"{type(weights).__name__} (open a raster with terrio.open_rasterio)"
        )
    da, other, _, nodata, grid = _prepared(weights)
    if other:
        raise ValueError(f"weights must be 2-D (y, x); they also have dims {other}")
    return da, nodata, grid[:4]


def _strip_rows(rows: int, y_chunks: Sequence[int]) -> int:
    """Rows per strip, about `rows`, so that no strip crosses a dask chunk edge.

    A strip across an edge would compute the next chunk once for itself and once more for that
    chunk's own strips. Strips are then whole chunks (equal chunks, `rows` at least one chunk
    high) or divide every chunk (the largest divisor of the chunks' common height).
    """
    y_chunks = tuple(height for height in y_chunks if height > 0)
    if len(y_chunks) < 2:
        return rows
    inner = y_chunks[:-1]  # the last chunk ends at the array's edge
    if len(set(inner)) == 1 and rows >= inner[0]:
        return rows - rows % inner[0]
    common = math.gcd(*inner)
    return max(d for d in range(1, min(rows, common) + 1) if common % d == 0)


def zonal_cube(
    arrays: Sequence[xarray.DataArray],
    zones: _terrio.Layer,
    *,
    stats: Sequence[str] | None = None,
    all_touched: bool = False,
    fractional: bool = False,
    batch_bytes: int | None = None,
    weights: xarray.DataArray | None = None,
    geometry_format: str = "shapely",
) -> list[xarray.DataArray]:
    """The zonal statistics of every 2-D slice of each of `arrays`.

    Each has dims `(geometry, ..., statistic)`. Weighted statistics take `weights`, a 2-D array
    on the grid of every array, read with each strip and shared by every slice.
    The zones are rasterized once per grid and strip height, then the strips holding zone
    pixels are reduced in order, for a batch of slices at a time (whole chunks of the first
    non-spatial dim, about `batch_bytes` held). A lazy array reads only those strips; a dask
    array computes each chunk near a zone once, and no other. Arrays on the same grid, dims and
    chunks are read in one dask computation, so what they share (a mask...) is computed once.
    `geometry_format` is that of `_geometries`.
    """
    if batch_bytes is not None and batch_bytes < 1:
        raise ValueError(f"batch_bytes must be at least 1 byte, not {batch_bytes}")
    _geometries([], geometry_format)  # an unknown format or no Shapely, before a long computation
    prepared = [_prepared(da) for da in arrays]
    weight: tuple | None = None  # read only for weighted statistics, as a 2-D array's are
    groups: dict = {}
    for i, (da, other, _, _, grid) in enumerate(prepared):
        chunks = tuple(da.chunks) if da.chunks is not None else None
        groups.setdefault((grid, tuple(other), da.shape[:-2], chunks), []).append(i)
    reducers: dict = {}
    values: list = [None] * len(arrays)
    for (grid, other, shape, _), members in groups.items():
        if grid not in reducers:
            *shape_crs, strip_rows = grid
            reducers[grid] = _terrio.ZonalReducer(
                zones,
                *shape_crs,
                stats=None if stats is None else list(stats),
                all_touched=all_touched,
                fractional=fractional,
                strip_rows=strip_rows,
            )
        reducer = reducers[grid]
        weighted = None
        if any(name.startswith("weighted_") for name in reducer.stats):
            if weights is None:
                raise ValueError(
                    "weighted statistics need weights=, a 2-D DataArray on the arrays' grid"
                )
            if weight is None:
                weight = _weights(weights)
            if weight[2] != grid[:4]:
                raise ValueError(
                    "weights must be on the grid of every array (same size, transform and "
                    "CRS); reproject or align them first"
                )
            weighted = weight[:2]
        lazy = prepared[members[0]][0].chunks is not None
        outs = _reduce(
            [prepared[i][0] for i in members],
            list(other),
            shape,
            [prepared[i][3] for i in members],
            reducer,
            _zone_boxes(zones, grid[2], grid[3]) if lazy else None,
            BATCH_BYTES if batch_bytes is None else batch_bytes,
            weighted,
        )
        for i, out in zip(members, outs, strict=True):
            values[i] = out
    names = next(iter(reducers.values())).stats if reducers else []
    geometry = _geometries(zones.to_wkb(), geometry_format)
    columns = zones.columns()
    # One naming of the attributes for every array, so the variables of a Dataset agree on it.
    reserved = {"geometry", "statistic", "spatial_ref"}  # the grid mapping coordinate
    for da, other, coords, _, _ in prepared:
        reserved |= {da.name, *other, *coords}
    attributes = _attributes(columns, reserved)
    results = []
    for (da, other, coords, _, _), out in zip(prepared, values, strict=True):
        result = xarray.DataArray(
            out,
            dims=(*other, "geometry", "statistic"),
            coords=coords | attributes | {"geometry": geometry, "statistic": names},
            name=da.name,
        ).transpose("geometry", *other, "statistic")
        if zones.crs_wkt is not None:
            result = result.terrio.write_crs(zones.crs_wkt, inplace=True)
        results.append(result)
    return results


def _attributes(columns: dict, taken: set) -> dict:
    """The zones' attributes as coords along `geometry`.

    A name already taken by a coordinate gets `_2`, `_3`... (as the Zarr writer of zonal cubes
    does).
    """
    out = {}
    for name, values in columns.items():
        unique, n = name, 1
        while unique in taken:
            n += 1
            unique = f"{name}_{n}"
        taken.add(unique)
        out[unique] = ("geometry", np.asarray(values))
    return out


def _shapely() -> Any:
    try:
        import shapely  # type: ignore[import-untyped, unused-ignore]
    except ImportError as e:
        raise ImportError(
            "the geometries of zonal cubes are Shapely geometries by default: pip install "
            "'terrio[zonal]' (or pip install shapely), or use WKB ones, as zonal_stats and "
            "decode_geometry give with geometry_format='wkb'"
        ) from e
    return shapely


def _geometries(wkb: Sequence[bytes | None], geometry_format: str) -> np.ndarray:
    """An object array of the geometries, `shapely` ones or `wkb` bytes."""
    if geometry_format not in ("shapely", "wkb"):
        raise ValueError(f"geometry_format is 'shapely' or 'wkb', not {geometry_format!r}")
    if geometry_format == "shapely":
        return np.asarray(_shapely().from_wkb(wkb), dtype=object)
    # Never a bytes dtype, which drops trailing zeros.
    return np.array(wkb, dtype=object)


# The variables and dimensions of the zones' CF encoding, as the Zarr writer of zonal cubes
# (`terrio zonal-stats zones.gpkg cube.zarr`) names them.
_CONTAINER = "geometry_container"
_CF_ARRAYS = {
    "geometry_x": "geometry_node",
    "geometry_y": "geometry_node",
    "geometry_node_count": "geometry",
    "geometry_part_node_count": "geometry_part",
    "geometry_interior_ring": "geometry_part",
}


def encode_geometry(ds: xarray.Dataset) -> xarray.Dataset:
    """`ds` with its `geometry` coordinate as the arrays of a CF-1.8 polygon container."""
    if "geometry" not in ds.coords or ds["geometry"].dims != ("geometry",):
        raise ValueError(
            "no geometry coordinate along a geometry dimension, as zonal_stats gives a cube"
        )
    clash = {_CONTAINER, *_CF_ARRAYS, *_CF_ARRAYS.values()} - {"geometry"}
    clash &= {*ds.variables, *ds.dims}
    if clash:
        raise ValueError(f"the encoded geometries need the names {sorted(clash)}: rename them")
    geometries = ds["geometry"].values.astype(object)
    buffers = (bytes, bytearray, memoryview)  # WKB, as databases return it
    kinds = set(map(type, geometries))
    # xarray fills gaps with NaN (Python float or NumPy floating scalar).
    if all(issubclass(kind, (*buffers, type(None), float, np.floating)) for kind in kinds):
        missing = np.flatnonzero([not isinstance(g, buffers) for g in geometries])
        wkb = [] if missing.size else [bytes(g) for g in geometries]
    else:
        shapely = _shapely()
        if any(issubclass(kind, buffers) for kind in kinds):
            at = np.array([isinstance(g, buffers) for g in geometries])
            geometries[at] = shapely.from_wkb([bytes(g) for g in geometries[at]])
        missing = np.flatnonzero(~shapely.is_geometry(geometries))
        wkb = (
            []
            if missing.size
            else shapely.to_wkb(geometries, output_dimension=2, include_srid=False).tolist()
        )
    if missing.size:
        raise ValueError(f"geometry {missing[0]} is missing: CF geometries cannot store it")
    arrays = _terrio._polygons_to_cf(wkb)

    out = ds.drop_vars("geometry").copy()
    along = [v for v in out.data_vars if "geometry" in out[v].dims]
    # `write_crs` records the name on a Dataset, but not on its variables without y and x.
    named = [_field(out[v], "grid_mapping") for v in along]
    named += [_field(out, "grid_mapping"), "spatial_ref"]
    mapping = next((name for name in named if name in out.coords), None)
    container: dict[str, Any] = {
        "geometry_type": "polygon",
        "node_count": "geometry_node_count",
        "node_coordinates": "geometry_x geometry_y",
        "part_node_count": "geometry_part_node_count",
        "interior_ring": "geometry_interior_ring",
        "variable_name": "geometry",
    }
    if mapping is not None:
        container["grid_mapping"] = mapping
    for v in along:
        out[v].attrs["geometry"] = _CONTAINER
        if mapping is not None and _field(out[v], "grid_mapping") not in out.coords:
            out[v].encoding.pop("grid_mapping", None)
            out[v].attrs["grid_mapping"] = mapping
    crs = ds.terrio.crs
    attrs: dict[str, dict] = {"geometry_x": {"axis": "X"}, "geometry_y": {"axis": "Y"}}
    if crs is not None and crs.is_geographic:
        attrs["geometry_x"] |= {"standard_name": "longitude", "units": "degrees_east"}
        attrs["geometry_y"] |= {"standard_name": "latitude", "units": "degrees_north"}
    elif crs is not None:
        attrs["geometry_x"]["standard_name"] = "projection_x_coordinate"
        attrs["geometry_y"]["standard_name"] = "projection_y_coordinate"
    for (name, dim), values in zip(_CF_ARRAYS.items(), arrays, strict=True):
        out[name] = (dim, values, attrs.get(name, {}))
    out[_CONTAINER] = ((), np.int32(0), container)
    out.attrs.setdefault("Conventions", "CF-1.8")
    return out


def decode_geometry(ds: xarray.Dataset, geometry_format: str = "shapely") -> xarray.Dataset:
    """`ds` with the CF polygons `encode_geometry` or the Zarr writer stored, as `_geometries`."""
    _geometries([], geometry_format)  # an unknown format or no Shapely, before the arrays are read
    containers = [v for v in ds.variables if _field(ds[v], "geometry_type") == "polygon"]
    if len(containers) != 1:
        raise ValueError(f"expected one CF polygon geometry container, found {len(containers)}")
    container = ds[containers[0]]
    fields = {}
    for key in ("node_coordinates", "node_count", "part_node_count", "interior_ring"):
        value = _field(container, key)
        if value is None:
            raise ValueError(f"the geometry container '{container.name}' has no {key}")
        for name in value.split():
            if name not in ds.variables:
                raise ValueError(f"no variable '{name}', the {key} of '{container.name}'")
        fields[key] = value
    # CF gives the node coordinates in any order: their axis tells x from y.
    node_coords = fields.pop("node_coordinates").split()
    axes = {ds[name].attrs.get("axis"): name for name in node_coords}
    if len(node_coords) != 2 or set(axes) != {"X", "Y"}:
        raise ValueError("the node coordinates must be one of axis 'X' and one of axis 'Y'")
    x, y = axes["X"], axes["Y"]
    counts = [_cf_int32(ds[name].values, name) for name in fields.values()]
    wkb = _terrio._polygons_from_cf(
        *(ds[name].values.astype(np.float64) for name in (x, y)),
        *counts,
    )
    dim = ds[fields["node_count"]].dims[0]
    mapping = _field(container, "grid_mapping")
    out = ds.drop_vars([container.name, x, y, *fields.values()]).copy()
    for v in out.variables:
        for holder in (out[v].attrs, out[v].encoding):
            if holder.get("geometry") == container.name:
                del holder["geometry"]
    if mapping in out.variables:
        out = out.set_coords(mapping)
    return out.assign_coords({dim: _geometries(wkb, geometry_format)})


def _cf_int32(values: np.ndarray, name: str) -> np.ndarray:
    """`values` as int32, refusing non-integers, non-finite values and values outside int32."""
    arr = np.asarray(values)
    if arr.dtype == np.int32:
        return arr
    info = np.iinfo(np.int32)
    if np.issubdtype(arr.dtype, np.integer):
        if arr.size and (int(arr.min()) < info.min or int(arr.max()) > info.max):
            raise ValueError(f"'{name}' has values outside int32 range")
        return arr.astype(np.int32)
    if np.issubdtype(arr.dtype, np.floating):
        f64 = arr.astype(np.float64, copy=False)
        if not np.isfinite(f64).all() or not np.equal(f64, np.trunc(f64)).all():
            raise ValueError(f"'{name}' must contain finite integers")
        if f64.size and (f64.min() < info.min or f64.max() > info.max):
            raise ValueError(f"'{name}' has values outside int32 range")
        return f64.astype(np.int32)
    raise ValueError(f"'{name}' must be an integer array, got {arr.dtype}")


def _field(da: xarray.DataArray | xarray.Dataset, name: str) -> Any:
    """The CF attribute `name`, which xarray moves to the encoding with `decode_coords="all"`."""
    return da.attrs.get(name, da.encoding.get(name))


def _batches(
    da: xarray.DataArray, dim: Hashable, per_index: int, budget: int
) -> list[tuple[int, int]]:
    """(start, stop) runs along `dim` of about `budget` bytes.

    Made of whole dask chunks (each computed once), at least one chunk each.
    """
    sizes = da.chunksizes.get(dim) or (1,) * da.sizes[dim]
    want = max(1, budget // max(per_index, 1))
    out, start, stop = [], 0, 0
    for size in sizes:
        if stop > start and stop + size - start > want:
            out.append((start, stop))
            start = stop
        stop += size
    if stop > start:
        out.append((start, stop))
    return out


def _blocks(array: xarray.DataArray, windows: list) -> list[tuple]:
    """The reads covering `windows`, in order: (rows, cols, [window numbers]).

    A dask array reads each y chunk once, whole across x; a lazy one reads each window.
    """
    if array.chunks is None:
        return [(slice(y, y + h), slice(x, x + w), [i]) for i, (x, y, w, h) in enumerate(windows)]
    ends = np.cumsum(array.chunks[-2])
    groups: dict = {}
    for i, (_, y, _, _) in enumerate(windows):
        groups.setdefault(int(np.searchsorted(ends, y, side="right")), []).append(i)
    out = []
    for block in groups.values():
        y0 = min(windows[i][1] for i in block)
        y1 = max(windows[i][1] + windows[i][3] for i in block)
        out.append((slice(y0, y1), slice(None), block))
    return out


def _zone_boxes(zones: _terrio.Layer, transform: Sequence[float], crs: str | None) -> np.ndarray:
    """The (col0, row0, col1, row1) box of every zone on a grid, a pixel larger on each side.

    One of everything in a geocentric CRS.
    """
    if crs is not None:
        both = (CRS.from_user_input(zones.crs_wkt), CRS.from_user_input(crs))
        if not all(c.is_projected or c.is_geographic for c in both):
            # Geocentric: `to_crs` takes the heights of the vertices, the reducer none.
            return np.array([[-np.inf, -np.inf, np.inf, np.inf]])
        zones = zones.to_crs(crs)  # its vertices, as the reducer does
    boxes = _terrio.wkb_bounds(zones.to_wkb(), warn_unclosed_ring=False)
    bounds = np.array([b for b in boxes if b is not None], dtype="float64").reshape(-1, 4)
    bounds = bounds[np.isfinite(bounds).all(axis=1)]
    inverse = ~Affine.from_gdal(*transform)
    xs, ys = bounds[:, [0, 0, 2, 2]], bounds[:, [1, 3, 1, 3]]  # corners: the grid may be rotated
    cols = inverse.a * xs + inverse.b * ys + inverse.c
    rows = inverse.d * xs + inverse.e * ys + inverse.f
    first = [np.floor(v.min(axis=1)) - 1 for v in (cols, rows)]
    last = [np.ceil(v.max(axis=1)) + 1 for v in (cols, rows)]
    return np.stack([*first, *last], axis=1)


def _parts(
    boxes: np.ndarray, rows: slice, chunks: Sequence[Any]
) -> list[tuple[slice, list[tuple[slice, bool]]]]:
    """The parts of `rows`, one per y chunk, each with its columns and whether a zone is near.

    The columns are whole x chunks; those next to each other with the same answer are together.
    """
    y_edges, x_edges = (np.concatenate([[0], np.cumsum(c)]) for c in chunks)
    col0, row0, col1, row1 = boxes[(boxes[:, 0] < x_edges[-1]) & (boxes[:, 2] > 0)].T
    # The first and last x chunk of each zone.
    first = np.searchsorted(x_edges[1:], np.maximum(col0, 0), side="right")
    last = np.searchsorted(x_edges[1:], np.minimum(col1, x_edges[-1]) - 1, side="right")
    out = []
    start = np.searchsorted(y_edges, rows.start, side="right") - 1
    stop = np.searchsorted(y_edges, rows.stop, side="left")
    for top, bottom in itertools.pairwise(y_edges[start : stop + 1]):
        top, bottom = max(int(top), rows.start), min(int(bottom), rows.stop)
        if top >= bottom:
            continue
        here = (row0 < bottom) & (row1 > top)
        # Zones opening at each chunk, less those closed before it: above 0 where there is one.
        opened = np.zeros(len(x_edges), int)
        np.add.at(opened, first[here], 1)
        np.add.at(opened, last[here] + 1, -1)
        near = np.cumsum(opened)[:-1] > 0
        starts = [0, *(np.flatnonzero(near[1:] != near[:-1]) + 1), len(near)]
        runs = [
            (slice(int(x_edges[a]), int(x_edges[b])), bool(near[a]))
            for a, b in itertools.pairwise(starts)
        ]
        out.append((slice(top, bottom), runs))
    return out


def _reduce(arrays, other, shape, fills, reducer, boxes, budget, weight=None) -> list[np.ndarray]:
    """The (..., zone, statistic) values of `arrays`, holding about `budget` bytes at once.

    The arrays share a grid, dims and chunks. `boxes` are those of the zones (`_zone_boxes`), by
    which a dask array computes only the chunks near them; None for other arrays. `weight` is
    the 2-D weights and their nodata, read with each block for every slice.
    """
    stats = reducer.stats
    n = reducer.feature_count
    windows = reducer.windows()
    blocks = _blocks(arrays[0], windows)
    # Preserve float32 reductions when possible; integer statistics need float64 to
    # preserve counts above 2**24 in the shared statistic axis.
    outs = [
        np.full(
            (*shape, n, len(stats)),
            np.nan,
            np.float32
            if a.dtype == np.float32 and not {"count", "variety"} & set(stats)
            else np.float64,
        )
        for a in arrays
    ]
    everything = list(range(len(arrays)))
    # Rust counts complete zones simultaneously open across strips, including overlaps.
    kept = reducer.retained_bytes

    ends: dict[int, np.ndarray] = {}  # the y chunk ends of each array read, computed once

    def read_pixels(rows: slice, cols: slice, array: xarray.DataArray = arrays[0]) -> int:
        """Count decoded pixels of `array`, including whole spatial chunks for Dask reads.

        Args:
            rows: Rows requested by the block.
            cols: Columns requested by the block.
            array: The array read.

        Returns:
            The number of decoded pixels per spatial slice.
        """
        if array.chunks is not None:
            bounds = ends.get(id(array))
            if bounds is None:
                bounds = ends[id(array)] = np.cumsum(array.chunks[-2])
            first = int(np.searchsorted(bounds, rows.start, side="right"))
            last = int(np.searchsorted(bounds, rows.stop - 1, side="right"))
            return int(bounds[last] - (bounds[first - 1] if first else 0)) * array.shape[-1]
        start, stop, _ = cols.indices(array.shape[-1])  # a dask block's are all of them
        return (rows.stop - rows.start) * (stop - start)

    largest = max((read_pixels(r, c) for r, c, _ in blocks), default=0)
    if weight is not None:
        # The weights of a block, and of the one read ahead, shared by every slice; of their
        # own chunks, which may be taller than the data's.
        held = max((read_pixels(r, c, weight[0]) for r, c, _ in blocks), default=0)
        held *= weight[0].dtype.itemsize
        budget = max(budget - 2 * held, 1)
    per = math.prod(shape[1:]) if other else 1
    pixels = [per * largest * a.dtype.itemsize for a in arrays]
    size = [p + per * kept for p in pixels]
    chunk = max(arrays[0].chunksizes.get(other[0]) or (1,)) if other and arrays[0].chunks else 1
    # The next batch is read while one is reduced when two fit the budget.
    ahead = bool(other) and 2 * max(size) * chunk <= budget
    budget = budget // 2 if ahead else budget
    if max(size) * chunk > budget:
        v = size.index(max(size))
        mib = 2**20
        warnings.warn(
            f"zonal_stats holds about {size[v] * chunk / mib:.0f} MiB for one chunk of "
            f"{arrays[v].name!r}, more than batch_bytes ({budget / mib:.0f} MiB), "
            f"{pixels[v] * chunk / mib:.0f} MiB of it pixels: smaller chunks hold fewer",
            RuntimeWarning,
            stacklevel=_outside_level(),
        )
    # Pack 2-D variables as well as cubes; a single variable/chunk always runs.
    sets: list[list[int]] = [[]]
    used = 0
    for v in everything:
        if sets[-1] and used + size[v] * chunk > budget:
            sets, used = [*sets, []], 0
        sets[-1].append(v)
        used += size[v] * chunk
    batches: list[tuple[list[int], tuple[int, int] | None]] = [
        (vs, batch)
        for vs in sets
        for batch in (
            _batches(arrays[0], other[0], sum(size[v] for v in vs), budget) if other else [None]
        )
    ]

    def lazy(k: int) -> list:
        """A job's block of each of its variables, then (with `weight`) the block's weights."""
        vs, batch, b = jobs[k]
        rows, cols, _ = blocks[b]
        subs = [arrays[v] for v in vs]
        subs = [a if batch is None else a.isel({other[0]: slice(*batch)}) for a in subs]
        if weight is not None:
            subs.append(weight[0])
        if boxes is None:
            return [s[..., rows, cols].data for s in subs]
        import dask.array

        parts = _parts(boxes, rows, arrays[0].chunks[-2:])
        if all(near for _, runs in parts for _, near in runs):
            arrays_read = [s[..., rows, cols].data for s in subs]
        else:
            arrays_read = [
                dask.array.block(
                    [
                        [
                            s[..., y, x].data  # sliced first: a lazy array reads only this
                            if near
                            # No zone reads these.
                            else dask.array.zeros(
                                (*s.shape[:-2], y.stop - y.start, x.stop - x.start), dtype=s.dtype
                            )
                            for x, near in runs
                        ]
                        for y, runs in parts
                    ]
                )
                for s in subs
            ]
        return arrays_read

    planned: dict[int, list] = {}  # what `_plan_reads` gave for the active jobs
    plan_owner = object()
    lazies: dict[int, list] = {}
    # Many files are fetched at once: not when the caller limits the threads.
    limit = _terrio._scoped_thread_limit()
    limited = limit is not None or _terrio.max_threads() is not None

    def plan(k: int, lazy_arrays: list) -> None:
        """Has the remote files that these arrays read fetched ahead, if any."""
        from terrio.xarray._ahead import _plan_reads

        # It rests on how dask orders a graph. Failing that, the reads are only slower.
        with contextlib.suppress(Exception):
            keys = _plan_reads(lazy_arrays, owner=(plan_owner, k))
            if keys:
                planned[k] = keys

    def read(k: int) -> list:
        """The pixels of a job; the remote files of the next one are fetched meanwhile."""
        now = lazies.pop(k) if k in lazies else lazy(k)
        if boxes is None:
            return [np.asarray(a) for a in now]
        import dask

        if "terrio.xarray._stac" in sys.modules and not limited:  # else no cube is remote
            if k == 0:
                plan(0, now)
            if k + 1 < len(jobs):
                lazies[k + 1] = lazy(k + 1)
                plan(k + 1, lazies[k + 1])
        # One computation: shared inputs computed once.
        result = [np.asarray(a) for a in dask.compute(*now)]
        done = planned.pop(k, None)
        if done:
            from terrio.xarray._ahead import _AHEAD

            _AHEAD.forget(done, owner=(plan_owner, k))
        return result

    def put(start: int, streams: list) -> None:
        for v, idx, stream in streams:
            columns = stream.finish()
            at = (start + idx[0], *idx[1:]) if idx else ()
            for j, stat in enumerate(stats):
                outs[v][(*at, slice(None), j)] = columns[stat]

    if not windows:  # no zone pixel on the grid: every slice reduces nothing
        for out, fill in zip(outs, fills, strict=True):
            columns = reducer.stream(fill).finish()
            for j, stat in enumerate(stats):
                out[..., j] = columns[stat]
        return outs
    # Reads in order, batch after batch, each reduced strip by strip; with `ahead`, the reader
    # computes the next one meanwhile.
    jobs = [(vs, batch, b) for vs, batch in batches for b in range(len(blocks))]
    weight_nodata = None if weight is None else weight[1]
    if not jobs:  # an empty first dim
        return outs

    def follow_limit() -> None:
        """Has the reader's thread read under the limit of the calling one."""
        if limit is not None:
            _terrio._enter_thread_limit(limit)

    def forget() -> None:
        if planned:
            from terrio.xarray._ahead import _AHEAD

            for k, keys in list(planned.items()):
                _AHEAD.forget(keys, owner=(plan_owner, k))
            planned.clear()

    with (
        contextlib.ExitStack() as after,
        ThreadPoolExecutor() as pool,
        ThreadPoolExecutor(1, initializer=follow_limit) as reader,
    ):
        after.callback(forget)  # what a computation that failed left
        future = reader.submit(read, 0)
        for k, (vs, batch, b) in enumerate(jobs):
            values = future.result()
            weights = values.pop() if weight is not None else None
            data = dict(zip(vs, values, strict=True))
            following = jobs[k + 1] if k + 1 < len(jobs) else None
            if following and ahead:
                future = reader.submit(read, k + 1)
            if b == 0:
                streams = [
                    (v, idx, reducer.stream(fills[v]))
                    for v, block in data.items()
                    for idx in np.ndindex(block.shape[:-2])
                ]
            rows, cols, numbers = blocks[b]
            for i in numbers:
                x, y, w, h = windows[i]
                x0 = x - (cols.start or 0)
                cut = (slice(y - rows.start, y - rows.start + h), slice(x0, x0 + w))
                window_weights = None if weights is None else weights[cut]
                list(
                    pool.map(
                        lambda j, i=i, data=data, cut=cut, ww=window_weights: j[2].add(
                            i, data[j[0]][j[1]][cut], ww, weight_nodata
                        ),
                        streams,
                    )
                )
            if b == len(blocks) - 1:
                put(0 if batch is None else batch[0], streams)
            # Not held while the next one is read.
            data, weights, window_weights = {}, None, None
            del values
            if following and not ahead:
                del future  # its result is the block just reduced
                future = reader.submit(read, k + 1)
    return outs
