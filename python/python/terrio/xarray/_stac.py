# SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
# SPDX-License-Identifier: MIT

"""`open_stac`: STAC items as a lazy xarray Dataset, one variable per asset along (time, y, x)."""

from __future__ import annotations

import contextlib
import math
import os
import re
import warnings
from collections.abc import Iterable, Mapping, Sequence
from concurrent.futures import ThreadPoolExecutor
from dataclasses import dataclass
from datetime import datetime, timezone
from functools import partial
from typing import Any

import numpy as np
import xarray
from affine import Affine

from terrio import _terrio
from terrio._terrio import _redact_diagnostic_location as _redact
from terrio.rio import warp
from terrio.rio.crs import CRS
from terrio.rio.env import Env
from terrio.rio.env import _stack as _env_stack
from terrio.rio.io import _terrio_path
from terrio.xarray._crs import crs_from_user_input
from terrio.xarray._io import _open_source, _RasterPool, _Source, maybe_promote
from terrio.xarray._ops import geometry_input
from terrio.xarray._spatial import generate_spatial_coords
from terrio.xarray.exceptions import NoDataInBounds

# The relative tolerance of pixel sizes, and the tolerance (in pixels) of origins off the lattice.
_SIZE_TOLERANCE = 1e-9
_ORIGIN_TOLERANCE = 1e-3
_OPEN_THREADS = 16


@dataclass
class _Entry:
    """One asset of one item: where it is, and the grid its `proj:*` metadata gives."""

    item: str
    asset: str
    href: str
    crs: CRS | None
    transform: Affine | None
    shape: tuple[int, int] | None  # (rows, cols)
    # The asset's `raster:bands` nodata, scale and offset, when it gives them.
    nodata: float | None = None
    scale: float | None = None
    offset: float | None = None
    source: _Source | None = None  # when the file was opened to read them

    @property
    def known(self) -> bool:
        """Whether the grid is known without opening the file."""
        return self.crs is not None and self.transform is not None and self.shape is not None


@dataclass
class _Item:
    """The parts of a STAC item `open_stac` reads."""

    id: str
    time: np.datetime64
    entries: dict[str, _Entry]


def _holds(dtype: np.dtype[Any], value: float) -> bool:
    """Whether a data type holds a value exactly (NaN in floats only)."""
    if dtype.kind not in "iu":
        return dtype.kind == "f" or not math.isnan(value)
    return float(value).is_integer() and np.iinfo(dtype).min <= value <= np.iinfo(dtype).max


def _nodata(entry: _Entry, dtype: np.dtype[Any], file_nodata: float | None) -> float | None:
    """An item's nodata: its `raster:bands` one if the data type holds it, else `file_nodata`."""
    if entry.nodata is not None and _holds(dtype, entry.nodata):
        return entry.nodata
    if file_nodata is not None and _holds(dtype, file_nodata):
        return file_nodata
    return None


class _AssetReader:
    """The pixels of one asset: a dask block function reading the windows a block covers.

    Pickles as paths, not file handles.
    """

    def __init__(
        self,
        parts: list[tuple[_RasterPool, int, int, int, int]],
        dtype: np.dtype[Any],
        fill: Any,
        native: np.dtype[Any] | None = None,
        decode: list[tuple[Any, float, float]] | None = None,
    ) -> None:
        """Creates the reader.

        Args:
            parts: Per time step: the raster's pool, the (row, col) of its first pixel in the
                cube, and its (rows, cols).
            dtype: The data type of the variable.
            fill: The value of pixels no item covers.
            native: The data type of the files, when it is not the variable's (masked).
            decode: Per time step, when masked: the nodata value masked with NaN, and the scale
                and offset applied then (1 and 0 when not scaled).
        """
        self.parts = parts
        self.dtype = dtype
        self.fill = fill
        self.native = dtype if native is None else native
        self.decode = decode

    def _decoded(self, data: np.ndarray[Any, Any], k: int) -> np.ndarray[Any, Any]:
        """A time step's pixels with nodata masked and the scale and offset applied.

        Args:
            data: The pixels as read.
            k: The time step.

        Returns:
            numpy.ndarray: The pixels in the variable's data type.
        """
        if self.decode is None:
            return data
        nodata, scale, offset = self.decode[k]
        out = data.astype(self.dtype)
        if nodata is not None:
            if np.isnan(nodata):
                invalid = np.isnan(data) if data.dtype.kind == "f" else None
            elif not _holds(data.dtype, nodata):
                invalid = None  # a value the file's type cannot hold masks nothing
            else:
                invalid = data == np.array(nodata).astype(data.dtype)
            if invalid is not None:
                np.copyto(out, self.fill, where=invalid)
        # In place, and not at all when it changes nothing, as `open_rasterio` does.
        if scale != 1:
            np.multiply(out, scale, out=out)
        if offset != 0:
            np.add(out, offset, out=out)
        return out

    def __call__(self, block_info: Any = None) -> np.ndarray[Any, Any]:
        """Reads a block.

        Args:
            block_info: dask's description of the block.

        Returns:
            numpy.ndarray: The block, `(time, y, x)`.
        """
        (t0, t1), (r0, r1), (c0, c1) = block_info[None]["array-location"]
        out: np.ndarray[Any, Any] | None = None
        for k, (pool, row, col, rows, cols) in enumerate(self.parts[t0:t1]):
            step = t0 + k
            top, bottom = max(r0, row), min(r1, row + rows)
            left, right = max(c0, col), min(c1, col + cols)
            covered = top < bottom and left < right
            whole = covered and (top, bottom, left, right) == (r0, r1, c0, c1)
            if not covered:
                if out is None:
                    out = np.full((t1 - t0, r1 - r0, c1 - c0), self.fill, dtype=self.dtype)
                out[k] = self.fill
                continue
            with _read_options(), pool.acquire() as raster:
                if raster.count != 1:
                    raise ValueError(
                        f"{_redact(pool.path)} has {raster.count} bands: open_stac reads "
                        "single-band assets"
                    )
                data = raster.read(
                    [1], window=(left - col, top - row, right - left, bottom - top), overview=None
                )
            del raster  # its cached bytes go now, not after the next item's read
            data = np.asarray(data)
            if data.dtype != self.native:
                raise ValueError(
                    f"{_redact(pool.path)} has data type {data.dtype}, but the cube's variable is "
                    f"{self.native} (that of the first item's file)"
                )
            data = self._decoded(data, step)
            if whole and t1 - t0 == 1:
                return data  # the block is the item's window: no block to allocate and fill
            if out is None:
                out = np.empty((t1 - t0, r1 - r0, c1 - c0), dtype=self.dtype)
            if not whole:
                out[k] = self.fill
            out[k, top - r0 : bottom - r0, left - c0 : right - c0] = data[0]
        assert out is not None
        return out


def _read_options() -> contextlib.AbstractContextManager[Any]:
    """The options a cube's files are opened and read with.

    A window read is one dask task, and tasks already run in parallel: splitting each run of
    tiles into pieces of at least 1 MiB fetched at once by threads of their own (the default)
    costs requests and threads, and with them memory, so the runs are requested one after
    another. And each item's window is read once, so the HTTP cache is held to 16 MiB (from
    64 MiB, which only re-reads use): measured on Sentinel-2, it takes 46 MB off the peak with
    the same requests. A choice made in the environment (`TERRIO_HTTP_MULTIRANGE`,
    `GDAL_HTTP_MULTIRANGE`, `TERRIO_HTTP_CACHE_SIZE`, `CPL_VSIL_CURL_CACHE_SIZE`) is kept.
    """
    # The `Env`s of this thread count too (a read in the caller's thread: dask's sync scheduler).
    active: dict[str, Any] = {}
    for env in _env_stack():
        active.update(env.options)

    def chosen(*names: str) -> bool:
        return any(os.environ.get(n) or active.get(n) is not None for n in names)

    options: dict[str, Any] = {}
    if not chosen("TERRIO_HTTP_MULTIRANGE", "GDAL_HTTP_MULTIRANGE"):
        options["TERRIO_HTTP_MULTIRANGE"] = "SERIAL"
    if not chosen("TERRIO_HTTP_CACHE_SIZE", "CPL_VSIL_CURL_CACHE_SIZE"):
        options["TERRIO_HTTP_CACHE_SIZE"] = str(16 << 20)
    return Env(**options) if options else contextlib.nullcontext()


def _close_all(pools: list[_RasterPool]) -> None:
    """Closes the pools of a cube's rasters."""
    for pool in pools:
        pool.close()


def _item_dicts(items: Any) -> list[Mapping[str, Any]]:
    """STAC item dicts from pystac Items, an ItemCollection, a FeatureCollection or dicts.

    Args:
        items: The items.

    Returns:
        list: The item dicts.

    Raises:
        TypeError: If `items` is a string (a search URL is not supported) or holds other
            objects.
    """
    if isinstance(items, str):
        raise TypeError("open_stac takes items, not a URL or path (a search URL is not supported)")
    if isinstance(items, Mapping):
        if items.get("type") == "FeatureCollection":
            return _item_dicts(items["features"])
        return [items]
    if hasattr(items, "to_dict"):  # a pystac Item or ItemCollection
        return _item_dicts(items.to_dict())
    if not isinstance(items, Iterable):
        raise TypeError(f"items must be STAC items, not {type(items).__name__}")
    out: list[Mapping[str, Any]] = []
    for item in items:
        if isinstance(item, Mapping):
            out.append(item)
        elif hasattr(item, "to_dict"):
            out.append(item.to_dict())
        else:
            raise TypeError(f"items must be STAC items, not {type(item).__name__}")
    return out


def _datetime(item: Mapping[str, Any]) -> np.datetime64:
    """The datetime of an item (`datetime`, else `start_datetime`), in UTC.

    Args:
        item: The item dict.

    Returns:
        numpy.datetime64: The time, in nanoseconds.

    Raises:
        ValueError: If the item has no datetime.
    """
    props = item.get("properties") or {}
    text = props.get("datetime") or props.get("start_datetime")
    if not text:
        raise ValueError(f"item {item.get('id')!r} has no datetime")
    text = str(text)
    # The fraction is added in nanoseconds: Python 3.10's fromisoformat takes 3 or 6 digits only.
    fraction = re.search(r"\.(\d+)", text)
    nanoseconds = int(fraction.group(1)[:9].ljust(9, "0")) if fraction else 0
    whole = re.sub(r"\.\d+", "", text, count=1)
    whole = whole[:-1] + "+00:00" if whole[-1:] in "Zz" else whole
    try:
        parsed = datetime.fromisoformat(whole)
    except ValueError:
        raise ValueError(f"item {item.get('id')!r} has an invalid datetime {text!r}") from None
    try:
        if parsed.tzinfo is not None:
            parsed = parsed.astimezone(timezone.utc).replace(tzinfo=None)
    except OverflowError:
        parsed = datetime.min  # out of range, as the next check says
    if not 1678 <= parsed.year <= 2261:  # datetime64[ns] would wrap
        raise ValueError(f"item {item.get('id')!r}: datetime {text!r} is out of range")
    return np.datetime64(parsed, "ns") + np.timedelta64(nanoseconds, "ns")


def _href(item: Mapping[str, Any], name: str, asset: Mapping[str, Any]) -> str:
    """An asset's href, or an error naming the item."""
    if "href" not in asset:
        raise ValueError(f"item {item.get('id')!r}, asset {name!r} has no href")
    return str(asset["href"])


def _entry(item: Mapping[str, Any], name: str, asset: Mapping[str, Any]) -> _Entry:
    """An asset's href and its `proj:*` grid (the asset's own fields override the item's).

    Args:
        item: The item dict.
        name: The asset's key.
        asset: The asset dict.

    Returns:
        _Entry: The asset.
    """
    props = item.get("properties") or {}

    bands = asset.get("raster:bands") or [{}]
    band = bands[0] if isinstance(bands[0], Mapping) else {}

    def number(key: str) -> float | None:
        value = band.get(key)
        return None if value is None else float(value)

    # An asset with any CRS key of its own (even null: no CRS) takes none of its item's grid,
    # whose transform and shape are in the item's CRS.
    keys = ("proj:code", "proj:epsg", "proj:wkt2")
    owner = asset if any(k in asset for k in keys) else props
    code = next((owner[k] for k in keys if owner.get(k)), None)
    grid = {} if owner is asset else props
    transform = asset.get("proj:transform") or grid.get("proj:transform")
    shape = asset.get("proj:shape") or grid.get("proj:shape")
    return _Entry(
        item=str(item.get("id")),
        asset=name,
        href=_href(item, name, asset),
        crs=crs_from_user_input(code) if code else None,
        transform=Affine(*[float(v) for v in transform[:6]]) if transform else None,
        shape=(int(shape[0]), int(shape[1])) if shape else None,
        nodata=number("nodata"),
        scale=number("scale"),
        offset=number("offset"),
    )


def _asset_names(
    items: Sequence[Mapping[str, Any]], assets: Sequence[str] | str | None
) -> list[str]:
    """The assets to read: those given, else the GeoTIFF assets with the `data` role.

    Args:
        items: The item dicts.
        assets: The asset keys, or None.

    Returns:
        list[str]: The keys.

    Raises:
        ValueError: If an item lacks an asset, or no asset is a data GeoTIFF.
    """
    if isinstance(assets, str):
        assets = [assets]
    if assets is None:

        def is_data(a: Mapping[str, Any]) -> bool:
            return "tiff" in str(a.get("type", "")).lower() and "data" in (a.get("roles") or [])

        common = [k for k, a in (items[0].get("assets") or {}).items() if is_data(a)]
        names = [k for k in common if all(k in (i.get("assets") or {}) for i in items)]
        if not names:
            raise ValueError(
                "no GeoTIFF asset with the `data` role is in every item: pass `assets`"
            )
        return names
    if not assets:
        raise ValueError("assets is empty")
    for item in items:
        for name in assets:
            if name not in (item.get("assets") or {}):
                raise ValueError(f"item {item.get('id')!r} has no asset {name!r}")
    return list(assets)


def _region(geometry: Any, crs: Any) -> Any:
    """The area as a terrio Layer with a CRS (EPSG:4326 when it has none and `crs` is None).

    Args:
        geometry: Any input of `clip`.
        crs: The CRS of a geometry that has none.

    Returns:
        terrio.Layer: The area.
    """
    wkt = crs_from_user_input(crs if crs is not None else "EPSG:4326").to_wkt()
    layer = geometry_input(geometry, wkt)
    if not isinstance(layer, _terrio.Layer):
        layer = _terrio.Layer.from_geojson(
            {
                "type": "FeatureCollection",
                "features": [
                    {
                        "type": "Feature",
                        "properties": {},
                        "geometry": getattr(g, "__geo_interface__", g),
                    }
                    for g in layer
                ],
            },
            crs=wkt,
        )
    elif layer.crs_wkt is None:
        layer = _terrio.Layer.from_geojson(layer.to_geojson(), crs=wkt)
    if layer.bounds is None:
        raise ValueError("geometry has no coordinates")
    return layer


def _footprint_hits(bbox: Sequence[float] | None, area: tuple[float, float, float, float]) -> bool:
    """Whether an item's footprint (`bbox`, EPSG:4326) can touch an area (EPSG:4326).

    Footprints without a usable bbox, or across the antimeridian, are kept.
    """
    if bbox is None or len(bbox) not in (4, 6):
        return True
    west, south, east, north = (bbox[0], bbox[1], bbox[-3], bbox[-2]) if len(bbox) == 6 else bbox
    if west > east or area[0] > area[2]:
        return True
    return not (east < area[0] or west > area[2] or north < area[1] or south > area[3])


def _open_all(entries: list[_Entry]) -> None:
    """Opens the files of entries without a known grid, in parallel, and reads their grids."""
    if not entries:
        return
    with ThreadPoolExecutor(min(_OPEN_THREADS, len(entries))) as pool:
        # The options are those of the reads: a raster keeps the ones it was opened with.
        callers = [dict(env.options) for env in _env_stack()]

        def open_one(entry: _Entry) -> _Source:
            with contextlib.ExitStack() as scope:
                for options in callers:  # the caller's Envs, in this pool thread too
                    scope.enter_context(Env(**options))
                scope.enter_context(_read_options())
                src = _open_source(entry.href, None)
            # Lazily read files keep no raster (nor its cached bytes, nor a file handle while the
            # others open) between chunks, nor until the first: the file is opened again when read.
            src.pool.retain = False
            if src.pool._shared is None:
                src.pool.close()
            return src

        sources = list(pool.map(open_one, entries))
    for entry, src in zip(entries, sources, strict=True):
        if src.crs is None:
            raise ValueError(f"item {entry.item!r}, asset {entry.asset!r} has no CRS")
        entry.source = src
        entry.crs, entry.transform, entry.shape = src.crs, src.transform, (src.height, src.width)


def _open_all_for_metadata(entries: Mapping[str, _Entry]) -> None:
    """Opens the files of entries not yet opened, and checks them against their `proj:*` grid.

    Raises:
        ValueError: If a file's grid differs from the item's `proj:*` metadata.
    """
    todo = [e for e in entries.values() if e.source is None]
    known = [(e, e.crs, e.transform, e.shape) for e in todo]
    _open_all(todo)
    for entry, crs, transform, shape in known:
        src = entry.source
        assert src is not None and transform is not None
        if (crs, shape) != (src.crs, (src.height, src.width)) or any(
            not math.isclose(a, b, rel_tol=1e-9, abs_tol=1e-9)
            for a, b in zip(transform[:6], src.transform[:6], strict=True)
        ):
            raise ValueError(
                f"item {entry.item!r}, asset {entry.asset!r}: the file's grid ({src.crs}, "
                f"{src.height} x {src.width}, {tuple(src.transform)[:6]}) differs from its "
                f"proj:* metadata ({crs}, {shape}, {tuple(transform)[:6]})"
            )


def _lattice(ref: _Entry, entry: _Entry) -> tuple[int, int]:
    """The (row, col) of an entry's first pixel on the reference entry's pixel lattice.

    Args:
        ref: The first entry, whose grid is the cube's.
        entry: The entry.

    Returns:
        tuple[int, int]: The offsets, in pixels.

    Raises:
        ValueError: If the entry is in another CRS, has another pixel size or is off the lattice.
    """
    assert ref.crs is not None and ref.transform is not None and entry.crs is not None
    assert entry.transform is not None
    where = f"item {entry.item!r}, asset {entry.asset!r}"
    limit = "items must share one CRS and pixel lattice (reprojection is not supported)"
    if entry.crs != ref.crs:
        raise ValueError(
            f"{where} is in {entry.crs.to_string()}, but item {ref.item!r} is in "
            f"{ref.crs.to_string()}: {limit}"
        )
    r, t = ref.transform, entry.transform
    same_size = all(
        math.isclose(x, y, rel_tol=_SIZE_TOLERANCE, abs_tol=0.0)
        for x, y in ((r.a, t.a), (r.e, t.e))
    )
    if not same_size or t.b != 0 or t.d != 0 or r.b != 0 or r.d != 0:
        raise ValueError(
            f"{where} has pixels of {t.a} x {t.e} (rotation {t.b}, {t.d}), but {ref.asset!r} "
            f"of item {ref.item!r} has {r.a} x {r.e}: items on other pixel grids "
            "(another resolution, a rotation or another orientation) need resampling, which is "
            "not supported: open assets of one resolution together"
        )
    col, row = (t.c - r.c) / r.a, (t.f - r.f) / r.e
    if abs(col - round(col)) > _ORIGIN_TOLERANCE or abs(row - round(row)) > _ORIGIN_TOLERANCE:
        raise ValueError(
            f"{where} is off the pixel lattice of item {ref.item!r} by "
            f"{col - round(col):.3f} x {row - round(row):.3f} pixels: {limit}"
        )
    return round(row), round(col)


def _shifted(sizes: tuple[int, ...], origin: int, tile: int) -> tuple[int, ...]:
    """Chunk sizes with boundaries on tile boundaries, for a cube `origin` pixels into the tiles.

    A short first chunk, then the chunk size of `sizes`.
    """
    first = (-origin) % tile
    total = sum(sizes)
    if first == 0 or first >= total:
        return sizes
    full, rest = divmod(total - first, sizes[0])
    return (first, *([sizes[0]] * full), *([rest] if rest else []))


def _normalized_chunks(
    chunks: Any,
    shape: tuple[int, int, int],
    dtype: np.dtype[Any],
    block: tuple[int, int],
    origin: tuple[int, int],
) -> tuple[tuple[int, ...], ...]:
    """Dask chunks of a (time, y, x) variable.

    For `True`, whole multiples of the source tiles, with boundaries on the tiles of an item at
    the lattice's origin (a short first chunk when the cube starts inside a tile).

    Args:
        chunks: `True`, `"auto"`, an int, a tuple or a dict of dimensions.
        shape: The variable's shape.
        dtype: Its data type.
        block: The source's tile (rows, cols).
        origin: The (row, col) of the cube's first pixel from the first pixel of the item whose
            tiles the chunks follow.

    Returns:
        tuple: The chunk sizes per dimension.
    """
    from dask.array.core import normalize_chunks

    if isinstance(chunks, Mapping):
        chunks = tuple(chunks.get(d, -1) for d in ("time", "y", "x"))
    if chunks is True or chunks == "auto":
        norm = normalize_chunks(  # type: ignore[no-untyped-call]
            (1, "auto", "auto"), shape, dtype=dtype, previous_chunks=(1, *block)
        )
        norm = (
            norm[0],
            _shifted(norm[1], origin[0], block[0]),
            _shifted(norm[2], origin[1], block[1]),
        )
    else:
        norm = normalize_chunks(chunks, shape, dtype=dtype)  # type: ignore[no-untyped-call]
        if norm[1][0] < min(block[0], shape[1]) or norm[2][0] < min(block[1], shape[2]):
            warnings.warn(
                f"chunks of {norm[1][0]} x {norm[2][0]} pixels are smaller than the source's "
                f"tiles of {block[0]} x {block[1]}: each chunk decodes whole tiles, so tiles "
                "shared by chunks are decoded again",
                stacklevel=3,
            )
    return tuple(norm)


def _check_resolution(resolution: Any, ref: Affine) -> None:
    """Accepts a resolution equal to the items' pixel size.

    Raises:
        ValueError: For another resolution (overviews and resampling are not supported).
    """
    try:
        flat = np.atleast_1d(np.asarray(resolution, dtype=float))
    except (TypeError, ValueError):
        flat = np.array([np.nan])
    values = tuple(flat) * 2 if flat.size == 1 else tuple(flat)
    if flat.ndim != 1 or len(values) != 2 or not all(v > 0 for v in values):
        raise ValueError(f"resolution {resolution} is not a positive pixel size, or two")
    if not all(
        math.isclose(abs(v), abs(s), rel_tol=_SIZE_TOLERANCE)
        for v, s in zip(values, (ref.a, ref.e), strict=True)
    ):
        raise ValueError(
            f"resolution {resolution} is not the pixel size of the items ({abs(ref.a)} x "
            f"{abs(ref.e)}): reading overviews or resampling is not supported"
        )


def open_stac(
    items: Any,
    assets: Sequence[str] | str | None = None,
    *,
    geometry: Any = None,
    crs: Any = None,
    resolution: float | Sequence[float] | None = None,
    chunks: Any = True,
    masked: bool = False,
    mask_and_scale: bool = False,
) -> xarray.Dataset:
    """Opens STAC items as a lazy Dataset, one variable per asset along (time, y, x).

    The items' assets must share one CRS and one pixel lattice (the same pixel size, origins a
    whole number of pixels apart), as the tiles of a Sentinel-2 UTM zone do. Each item is one
    time step (tiles of one acquisition are separate steps). Pixels are read when computed: one
    dask task per variable and chunk reads the windows of the items covering the chunk, with the
    tiles it needs only, from local files or remote COGs.

    The earliest item kept (the first item, below) sets each asset's data type, nodata value
    and chunk alignment. The data type is that of its file (an item with another data type
    raises an error when read); the nodata value (`_FillValue`) is its `raster:bands` nodata,
    else its file's (another value in a later item is not detected); pixels no item covers are
    filled with it (0 without nodata). Only the first item's file is checked against its
    `proj:*` metadata: the others are trusted. The items' hrefs are opened as given (local paths
    and any URL; a relative href is relative to the current directory), so items should come
    from a trusted catalog. Files are read in dask's threads,
    so their credentials and options come from the process environment, or from a
    `terrio.rio.Env` around `open_stac`, which reaches the opens only, not the threaded reads.

    Args:
        items: pystac Items or an ItemCollection (pystac is not needed otherwise), a STAC
            FeatureCollection dict, or item dicts.
        assets: The asset keys to read (one variable each), else the GeoTIFF assets with the
            `data` role that every item has. Assets must have a single band.
        geometry: The area, as `clip` takes it (bounds, GeoJSON, WKT, a Shapely geometry, a
            GeoDataFrame, a vector file...). Items whose footprint (`bbox`) misses it are dropped
            before any file is opened, and the cube covers its bounds, aligned to the pixel
            lattice (without it: the union of the items). Pixels outside the geometry itself are
            not masked: use `clip` for that.
        crs: The CRS of a geometry that has none (default: EPSG:4326).
        resolution: The pixel size, which must be the items' (overviews and resampling are not
            supported).
        chunks: `True` or `"auto"` for whole multiples of the source tiles, aligned with the
            first item's tiles, one time step per chunk; or an int, a tuple or a dict of `time`,
            `y` and `x` as dask takes them.
        masked: Mask nodata pixels, and pixels no item covers, with NaN: integers of up to 16
            bits become float32, larger ones float64, as with `open_rasterio`. Only nodata values
            are masked (not alpha bands or internal masks). An item's nodata is its asset's
            `raster:bands` one, else the first item's file's; the nodata value goes to the
            encoding.
        mask_and_scale: Mask, and apply each item's scale and offset: its asset's
            `raster:bands` ones, else those of the first item's file (items of one collection
            can differ, as Sentinel-2's offsets do since 2022).

    Returns:
        xarray.Dataset: The cube, with the coordinates `time` (the items' datetimes, UTC, sorted),
        `id` (the item ids along `time`), `y`, `x` and the CRS as `spatial_ref`.

    Raises:
        ValueError: If an item is in another CRS or off the pixel lattice of the first one, an
            asset has several bands, or an item lacks an asset or a datetime.
        NoDataInBounds: If no item touches `geometry`.
        TypeError: If `items` is not STAC items.
    """
    if chunks in (None, 0):  # False too
        raise ValueError("open_stac is lazy and needs chunks (dask)")
    import dask.array  # before any file is opened
    from dask.base import tokenize

    masked = masked or mask_and_scale
    dicts = _item_dicts(items)
    if not dicts:
        raise ValueError("no items")
    area = None
    if geometry is not None:
        area = _region(geometry, crs)
        lonlat = warp.transform_bounds(area.crs_wkt, "EPSG:4326", *area.bounds)
        dicts = [d for d in dicts if _footprint_hits(d.get("bbox"), lonlat)]
        if not dicts:
            raise NoDataInBounds("no item's footprint touches the geometry")
    # Of the items kept: a dropped item needs no asset.
    names = _asset_names(dicts, assets)
    records = [
        _Item(
            id=str(d.get("id")),
            time=_datetime(d),
            entries={n: _entry(d, n, d["assets"][n]) for n in names},
        )
        for d in dicts
    ]
    _open_all([e for r in records for e in r.entries.values() if not e.known])
    ref = records[0].entries[names[0]]
    lattice = {  # (item index, asset) -> (row, col) of its first pixel on the reference's lattice
        (i, name): _lattice(ref, entry)
        for i, rec in enumerate(records)
        for name, entry in rec.entries.items()
    }
    assert ref.transform is not None and ref.crs is not None
    if resolution is not None:
        _check_resolution(resolution, ref.transform)

    ref_wkt = ref.crs.to_wkt()
    t0 = ref.transform

    def pixel_box(i: int, name: str) -> tuple[int, int, int, int]:
        """(row0, row1, col0, col1) of an item's asset on the lattice."""
        row, col = lattice[i, name]
        shape = records[i].entries[name].shape
        assert shape is not None
        return row, row + shape[0], col, col + shape[1]

    if area is not None:
        xmin, ymin, xmax, ymax = warp.transform_bounds(area.crs_wkt, ref_wkt, *area.bounds)
        # Outward to whole pixels (rounded first, so an edge on a pixel boundary adds none).
        cols = sorted(((x - t0.c) / t0.a) for x in (xmin, xmax))
        rows = sorted(((y - t0.f) / t0.e) for y in (ymin, ymax))
        row0, row1 = math.floor(round(rows[0], 6)), math.ceil(round(rows[1], 6))
        col0, col1 = math.floor(round(cols[0], 6)), math.ceil(round(cols[1], 6))
        row1, col1 = max(row1, row0 + 1), max(col1, col0 + 1)
        keep = [
            i
            for i in range(len(records))
            if any(
                b[0] < row1 and b[1] > row0 and b[2] < col1 and b[3] > col0
                for b in (pixel_box(i, n) for n in names)
            )
        ]
        if not keep:
            raise NoDataInBounds("no item's pixels are in the geometry's bounds")
    else:
        keep = list(range(len(records)))
        boxes = [pixel_box(i, n) for i in keep for n in names]
        row0, row1 = min(b[0] for b in boxes), max(b[1] for b in boxes)
        col0, col1 = min(b[2] for b in boxes), max(b[3] for b in boxes)
    keep.sort(key=lambda i: (records[i].time, records[i].id))
    shape = (len(keep), row1 - row0, col1 - col0)
    transform = Affine(t0.a, 0.0, t0.c + col0 * t0.a, 0.0, t0.e, t0.f + row0 * t0.e)

    # One file per asset is opened for its type, nodata and tiles (a header read).
    first = {n: records[keep[0]].entries[n] for n in names}
    _open_all_for_metadata(first)

    pools: list[_RasterPool] = []
    data_vars: dict[str, Any] = {}
    for name in names:
        src = first[name].source
        assert src is not None
        if src.count != 1:
            raise ValueError(
                f"asset {name!r} of item {first[name].item!r} has {src.count} bands: open_stac "
                "reads single-band assets"
            )
        dtype = np.dtype(src.dtypes[0])
        parts = []
        for i in keep:
            entry = records[i].entries[name]
            pool = (
                entry.source.pool
                if entry.source is not None
                else _RasterPool(_terrio_path(entry.href), retain=False)
            )
            pools.append(pool)
            row, col = lattice[i, name]
            assert entry.shape is not None
            parts.append((pool, row - row0, col - col0, entry.shape[0], entry.shape[1]))

        nodata0 = _nodata(first[name], dtype, src.nodata)
        fill = nodata0 if nodata0 is not None else 0
        # On the tiles of the first item (the earliest kept), whose block size this is.
        first_row, first_col = lattice[keep[0], name]
        native, decode, out_dtype = dtype, None, dtype
        if masked:
            out_dtype, fill = maybe_promote(dtype)
        # Sized for the blocks computed: a masked uint8 asset's are float32, 4 times larger.
        norm = _normalized_chunks(
            chunks, shape, out_dtype, src.block_shapes[0], (row0 - first_row, col0 - first_col)
        )
        encoding: dict[str, Any] = {}
        if masked:
            decode = []
            for i in keep:
                e = records[i].entries[name]
                nodata = _nodata(e, dtype, src.nodata)
                scale = e.scale if e.scale is not None else float(src.scales[0])
                offset = e.offset if e.offset is not None else float(src.offsets[0])
                decode.append((nodata, scale, offset) if mask_and_scale else (nodata, 1.0, 0.0))
            # Packed back into the native type only when one nodata, scale and offset fit every
            # item; otherwise (or without nodata for the NaNs) the floats are written.
            if nodata0 is not None and len(set(decode)) == 1:
                encoding["dtype"] = dtype
                encoding["_FillValue"] = dtype.type(nodata0)
                scale, offset = decode[0][1:]
                if scale != 1:
                    encoding["scale_factor"] = scale
                if offset != 0:
                    encoding["add_offset"] = offset
        token = tokenize(
            [p[0].path for p in parts],
            [p[1:] for p in parts],
            norm,
            decode,
            str(out_dtype),
            fill,
            str(dtype),
        )
        array = dask.array.map_blocks(  # type: ignore[no-untyped-call]
            _AssetReader(parts, out_dtype, fill, native, decode),
            chunks=norm,
            dtype=out_dtype,
            meta=np.empty((0, 0, 0), out_dtype),
            name=f"open_stac-{name}-{token}",
        )
        attrs: dict[str, Any] = {}
        if nodata0 is not None and not masked:
            attrs["_FillValue"] = dtype.type(nodata0)
        title = (dicts[keep[0]]["assets"][name]).get("title")
        if title:
            attrs["long_name"] = title
        data_vars[name] = xarray.Variable(("time", "y", "x"), array, attrs, encoding)
    coords: dict[Any, Any] = {
        "time": ("time", np.array([records[i].time for i in keep], dtype="datetime64[ns]")),
        "id": ("time", [records[i].id for i in keep]),
        **generate_spatial_coords(affine=transform, width=shape[2], height=shape[1]),
    }
    ds = xarray.Dataset(data_vars, coords)
    ds.terrio.write_crs(ref.crs, inplace=True)
    ds.terrio.write_transform(transform, inplace=True)
    ds.set_close(partial(_close_all, pools))
    return ds
