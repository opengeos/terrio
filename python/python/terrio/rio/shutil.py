# Written to match the behavior of:
#   rasterio 1.5.2:
#     rasterio/
# No code is translated from these sources.

"""Raster file management, as `rasterio.shutil`.

Whether a dataset exists, copying a dataset to another format or its files to another place, and
deleting a dataset's files.

A dataset's files are its main file and the sidecars GDAL keeps beside it (`.aux.xml`, `.ovr`,
`.msk`, world files, RPC files), as `DatasetBase.files` lists them.
"""

from __future__ import annotations

import contextlib
import os
import shutil as _shutil
from collections.abc import Iterator
from typing import Any

from terrio import _terrio
from terrio._terrio import _redact_diagnostic_location as _redact
from terrio.rio.errors import DriverRegistrationError, RasterioIOError

_VRT_DATA_TYPES = {
    "uint8": "Byte",
    "int8": "Int8",
    "uint16": "UInt16",
    "int16": "Int16",
    "uint32": "UInt32",
    "int32": "Int32",
    "uint64": "UInt64",
    "int64": "Int64",
    "float32": "Float32",
    "float64": "Float64",
}

_VRT_SKIP_DATASET_DOMAINS = frozenset(
    {"IMAGE_STRUCTURE", "DERIVED_SUBDATASETS", "SUBDATASETS", "GEOLOCATION"}
)


def _fspath(path: Any) -> str:
    """A path as a string.

    Args:
        path: A string or path-like object.

    Returns:
        str: The path.
    """
    return os.fspath(path) if isinstance(path, os.PathLike) else str(path)


def _same(a: str, b: str) -> bool:
    """Whether two paths name the same dataset.

    Args:
        a: A path.
        b: Another path.

    Returns:
        bool: True when they are the same file.
    """
    if "://" in a or "://" in b:
        return a == b
    if os.path.abspath(a) == os.path.abspath(b):
        return True
    try:
        return os.path.samefile(a, b)
    except OSError:
        # A new destination has no file identity yet.
        return False


def exists(path: Any) -> bool:
    """Whether a dataset exists, by trying to open it.

    Args:
        path: A path or URL.

    Returns:
        bool: True when terrio opens it.
    """
    from terrio.rio import open as rio_open

    try:
        with rio_open(path):
            return True
    except Exception:
        return False


def copy(
    src: Any, dst: Any, driver: str | None = None, strict: bool = True, **creation_options: Any
) -> None:
    """Copies a raster to a new file, with GDAL's `CreateCopy` semantics.

    The copy keeps the pixels, georeferencing, nodata values, tags, band descriptions, color
    interpretation and color table, and the dataset mask. A COG is written a row of its tiles at
    a time from the source, its overviews computed as the rows come, so that the source's pixels
    are not held. Taller source blocks are read in bounded slabs, then written one tile row
    at a time. A source's dataset mask is read with its pixels, in the same rows. A source with
    overviews the COG copies, or compression written whole (JPEG, WebP, LERC, JPEG XL), is held
    until it is written, and so is a dataset mask written to a `.msk` sidecar
    (`GDAL_TIFF_INTERNAL_MASK=NO`). A GeoTIFF larger than the in-memory limit
    (`TERRIO_RIO_IN_MEMORY_LIMIT`) is also copied directly from its source, in rows of blocks; a
    smaller one is held and written whole. When the output driver is `VRT` (or the destination ends
    in `.vrt`), a GDAL-compatible VRT XML referencing the source file is written without copying its
    pixels; the source must be backed by a file or URL. A copy whose source fails to read leaves its
    destination as it was: an existing file keeps its content, and no file is left where there
    was none.

    Args:
        src: A path, or a dataset opened for reading.
        dst: The output path.
        driver: The output format, by default from the extension (GeoTIFF otherwise).
        strict: Accepted for compatibility (terrio fails rather than adapting the copy).
        **creation_options: Creation options, such as `compress="deflate"`, `tiled=True`.

    Raises:
        RasterioIOError: If `src` and `dst` are the same dataset, or the source cannot be read.
        DriverRegistrationError: If the driver is not one terrio writes.
    """
    from terrio.rio import open as rio_open
    from terrio.rio.io import DatasetReader, _canonical_writer_driver, driver_from_extension

    explicit_driver = driver is not None
    dst_path = _fspath(dst)
    if driver is None:
        try:
            driver = driver_from_extension(dst_path)
        except ValueError:
            driver = "GTiff"
    if _terrio.canonical_driver_name(driver) == "VRT":
        driver = "VRT"
    else:
        try:
            driver = _canonical_writer_driver(driver)
        except Exception as err:
            raise DriverRegistrationError(f"Unrecognized driver: {driver}") from err
    check_vrt_dst = driver == "VRT" or (
        not explicit_driver and dst_path.split("?", 1)[0].split("#", 1)[0].lower().endswith(".vrt")
    )
    if isinstance(src, DatasetReader):
        if _same(src.name, dst_path):
            raise RasterioIOError(
                f"{_redact(src.name)} and {_redact(dst_path)} identify the same dataset."
            )
        if check_vrt_dst:
            _check_local_vrt_output(dst_path)
        if driver == "VRT":
            _copy_to_vrt(src, dst_path)
        else:
            _copy_dataset(src, dst_path, driver, creation_options)
        return
    src_path = _fspath(src)
    if _same(src_path, dst_path):
        raise RasterioIOError(
            f"{_redact(src_path)} and {_redact(dst_path)} identify the same dataset."
        )
    if check_vrt_dst:
        _check_local_vrt_output(dst_path)
    with rio_open(src_path) as ds:
        if driver == "VRT":
            _copy_to_vrt(ds, dst_path)
        else:
            _copy_dataset(ds, dst_path, driver, creation_options)


def _check_local_vrt_output(dst_path: str) -> None:
    """Refuses a non-local VRT destination before opening or inspecting the source."""
    try:
        _terrio._ensure_local_output(dst_path)
    except Exception as err:
        raise RasterioIOError(f"Write failed: {err}") from err


@contextlib.contextmanager
def _unwritten_on_error(dst: Any) -> Iterator[None]:
    """Leaves a copy's dataset unwritten when the copy raises.

    When its source fails to read, or it is interrupted, the copy's dataset is not written with
    the rows read until then and the rest the nodata value or 0: the destination stays as it was,
    or absent.

    Args:
        dst: The dataset the copy writes.

    Yields:
        None, for the copy.
    """
    try:
        yield
    except BaseException:
        dst._dirty = False
        raise


def _inherited_nbits(src: Any, requested: dict[str, Any], driver: str) -> int | None:
    """Normalize metadata and options for the shared Rust TIFF policy.

    Args:
        src: Source raster reader.
        requested: Explicit output creation options.
        driver: Output raster driver name.

    Returns:
        Inherited packed width, or None when inheritance is incompatible.
    """
    from terrio import _terrio
    from terrio.rio.dtypes import _getnpdtype

    if driver.upper() not in ("GTIFF", "COG") or "nbits" in requested:
        return None
    compression = requested.get("compress")
    compression = None if compression is None else str(getattr(compression, "value", compression))
    predictor = requested.get("predictor")
    if isinstance(predictor, bool):
        predictor = "YES" if predictor else "NO"
    predictor = "1" if predictor is None else str(getattr(predictor, "value", predictor))
    widths = [src.tags(band, ns="IMAGE_STRUCTURE").get("NBITS") for band in src.indexes]
    nodata = [requested["nodata"]] * src.count if "nodata" in requested else list(src.nodatavals)
    return _terrio.Raster._inherited_sample_bits(
        _getnpdtype(requested.get("dtype", src.dtypes[0])).name,
        widths,
        nodata,
        compression,
        predictor,
        driver,
    )


def _vrt_source_path(src: Any) -> str:
    """Validates that `src` is backed by a persistent file, URL, or subdataset selector.

    Raises:
        RasterioIOError: If `src` is not backed by a persistent file or URL.
    """
    from terrio.rio.io import DatasetWriter, MemPointerDataset, _OverviewRaster, is_mem_pointer_name
    from terrio.rio.vrt import WarpedVRT

    if getattr(src, "_from_memory_file", False):
        raise RasterioIOError(
            "Cannot write a VRT referencing a MemoryFile; write the source to a file first."
        )
    if isinstance(src, MemPointerDataset) or is_mem_pointer_name(src.name):
        raise RasterioIOError(
            "Cannot write a VRT referencing an in-memory MEM dataset; "
            "write the source to a file first."
        )
    if isinstance(src, WarpedVRT):
        raise RasterioIOError(
            "Cannot write a VRT from a WarpedVRT with shutil.copy(); "
            "write to a raster format or use terrio.warp() to build a warped VRT."
        )
    if isinstance(src, DatasetWriter):
        raise RasterioIOError(
            "Cannot write a VRT referencing an open DatasetWriter; "
            "close it and pass its path or reopen it for reading."
        )
    if isinstance(getattr(src, "_raster", None), _OverviewRaster):
        raise RasterioIOError(
            "Cannot write a VRT referencing a dataset opened at an overview_level."
        )
    raw = src.name
    if not raw:
        raise RasterioIOError("Cannot write a VRT referencing a dataset without a path.")
    return str(raw)


def _vrt_data_type(src: Any, band_index: int) -> str:
    """GDAL VRT dataType name for a band of `src`."""
    sample = getattr(src, "_complex_sample", None)
    dtype = src.dtypes[band_index]
    if sample or dtype in ("complex64", "complex128", "complex_int16"):
        raise RasterioIOError(
            "Cannot write a VRT for complex bands: terrio's VRT reader does not yet support "
            "complex data types."
        )
    try:
        return _VRT_DATA_TYPES[dtype]
    except KeyError as err:
        raise RasterioIOError(f"Unsupported VRT data type: {dtype}") from err


def _copy_to_vrt(src: Any, dst_path: str) -> None:
    """Writes a GDAL-compatible VRT XML file referencing `src` without copying its pixels."""
    from terrio.rio._tiff import COLOR_INTERP_NAMES
    from terrio.rio.enums import ColorInterp

    src._check_open()
    source = _vrt_source_path(src)
    width, height = src.width, src.height

    metadata_domains: list[tuple[str, list[tuple[str, str]]]] = []
    img_struct = src.tags(ns="IMAGE_STRUCTURE")
    if "INTERLEAVE" in img_struct:
        metadata_domains.append(("IMAGE_STRUCTURE", [("INTERLEAVE", img_struct["INTERLEAVE"])]))
    emitted_rpc = False
    for domain in src.tag_namespaces():
        if domain in _VRT_SKIP_DATASET_DOMAINS:
            continue
        domain_items = src.tags(ns=domain)
        if domain_items:
            metadata_domains.append((domain, [(str(k), str(v)) for k, v in domain_items.items()]))
            if domain == "RPC":
                emitted_rpc = True
    if not emitted_rpc and getattr(src, "rpcs", None) is not None:
        rpc_items = src.rpcs.to_gdal()
        if rpc_items:
            metadata_domains.append(("RPC", [(str(k), str(v)) for k, v in rpc_items.items()]))

    georeferenced = bool(getattr(src, "_georeferenced", True))
    gcps, gcp_crs = src.gcps
    gcp_dicts: list[dict[str, Any]] = []
    if gcps and not georeferenced:
        for i, gcp in enumerate(gcps, start=1):
            gcp_dicts.append(
                {
                    "id": str(gcp.id or i),
                    "pixel": float(gcp.col),
                    "line": float(gcp.row),
                    "x": float(gcp.x),
                    "y": float(gcp.y),
                    "z": float(gcp.z) if gcp.z else None,
                    "info": str(gcp.info) if getattr(gcp, "info", None) else None,
                }
            )

    nodatavals = src.nodatavals
    descriptions = src.descriptions
    units = src.units
    scales = src.scales
    offsets = src.offsets
    colorinterp = src.colorinterp
    block_shapes = src.block_shapes
    band_namespaces = getattr(src.structure, "band_namespaces", [])

    bands: list[dict[str, Any]] = []
    for idx, b in enumerate(src.indexes):
        bh, bw = block_shapes[idx] if idx < len(block_shapes) else (height, width)
        b_domains: list[tuple[str, list[tuple[str, str]]]] = []
        if idx < len(band_namespaces):
            for domain, items in band_namespaces[idx].items():
                if domain != "IMAGE_STRUCTURE" and items:
                    b_domains.append((domain, [(str(k), str(v)) for k, v in items.items()]))
        try:
            cmap = src.colormap(b)
        except ValueError:
            cmap = None
        color_table = [cmap.get(i, (0, 0, 0, 255)) for i in range(max(cmap) + 1)] if cmap else []
        ci = colorinterp[idx]
        bands.append(
            {
                "data_type": _vrt_data_type(src, idx),
                "block_size": (int(bw), int(bh)),
                "description": descriptions[idx],
                "nodata": None if nodatavals[idx] is None else float(nodatavals[idx]),
                "unit": units[idx],
                "offset": float(offsets[idx]),
                "scale": float(scales[idx]),
                "color_interp": (
                    COLOR_INTERP_NAMES.get(ci, "Undefined") if ci != ColorInterp.undefined else None
                ),
                "color_table": color_table,
                "metadata": [(str(k), str(v)) for k, v in src.tags(b).items()],
                "metadata_domains": b_domains,
            }
        )

    per_dataset_mask = bool(src.structure.has_mask)
    mask_bh, mask_bw = block_shapes[0] if block_shapes else (height, width)
    spec = {
        "source": source,
        "source_base_dir": getattr(src, "_open_cwd", None),
        "width": int(width),
        "height": int(height),
        "srs": (src.crs.to_wkt() or src.crs.to_string()) if src.crs is not None else None,
        "geo_transform": list(src.transform.to_gdal()) if georeferenced else None,
        "metadata": [(str(k), str(v)) for k, v in src.tags().items()],
        "metadata_domains": metadata_domains,
        "gcps": gcp_dicts,
        "gcp_srs": (gcp_crs.to_wkt() or gcp_crs.to_string()) if gcp_crs is not None else None,
        "bands": bands,
        "has_mask": per_dataset_mask,
        "mask_block_size": (int(mask_bw), int(mask_bh)),
    }
    try:
        _terrio.write_copy_vrt(dst_path, spec)
    except Exception as err:
        raise RasterioIOError(f"Write failed: {err}") from err
    # Retire any stale PAM sidecar from a previous dataset at `dst_path` so old metadata
    # cannot override the newly written VRT on reopen.
    with contextlib.suppress(FileNotFoundError):
        os.remove(dst_path + ".aux.xml")


def _copy_dataset(
    src: Any,
    dst_path: str,
    driver: str,
    creation_options: dict[str, Any],
    from_source: bool = True,
) -> None:
    """Writes an open dataset to a new file.

    A file written in rows (`DatasetWriter._streams_on_flush`) is written from the source as it is
    written, the source's dataset mask with it; another is written block row by block row into
    the dataset, written when it closes, unless the copy raised (`_unwritten_on_error`).

    Args:
        src: The dataset.
        dst_path: The output path.
        driver: The output format.
        creation_options: Creation options.
        from_source: Whether a file written in rows is written from the source; otherwise the
            copy holds the source's pixels and mask until it is written, whatever its format.
    """
    import numpy as np

    from terrio import _terrio
    from terrio.rio import open as rio_open
    from terrio.rio.dtypes import _getnpdtype
    from terrio.rio.io import _copy_dataset_mask, _tile_rows_decoded_once
    from terrio.rio.windows import Window

    src._check_open()
    profile = dict(src.profile)
    for k in ("blockxsize", "blockysize", "tiled", "compress", "interleave", "photometric"):
        profile.pop(k, None)
    profile["driver"] = driver
    requested = {k.lower(): v for k, v in creation_options.items()}
    bits = _inherited_nbits(src, requested, driver)
    if bits is not None:
        profile["nbits"] = bits
    sample = getattr(src, "_complex_sample", None)
    if sample in ("CInt16", "CInt32") and not any(k.lower() == "dtype" for k in creation_options):
        profile["dtype"] = "complex64" if sample == "CInt16" else "complex128"
        profile["_complex_dtype"] = sample
    profile.update({k.lower(): v for k, v in creation_options.items()})
    if driver.upper() in ("GTIFF", "COG") and src.count > 1 and "interleave" not in profile:
        # GDALDriver::CreateCopy (gcore/gdaldriver.cpp): without INTERLEAVE, and without a
        # COMPRESS other than NONE, the copy keeps its source's pixel or band interleaving;
        # otherwise it is the drivers' default, PIXEL.
        src_interleave = src.tags(ns="IMAGE_STRUCTURE").get("INTERLEAVE", "").upper()
        compress = profile.get("compress", "NONE")
        keep = str(getattr(compress, "value", compress)).upper() == "NONE"
        profile["interleave"] = (
            src_interleave.lower() if keep and src_interleave in ("PIXEL", "BAND") else "pixel"
        )
    if driver.upper() == "COG":
        # GDAL's COG driver has no PHOTOMETRIC creation option and ignores the one a source's
        # profile carries (YCbCr, say): GTiff's CreateCopy derives it from the source's color
        # interpretation instead, RGB for red, green and blue.
        profile.pop("photometric", None)
        if [c.name for c in src.colorinterp[:3]] == ["red", "green", "blue"]:
            profile["photometric"] = "rgb"
        # A source with overviews of its own: GDAL's COG driver copies them (OVERVIEWS=AUTO).
        overviews_option = str(profile.get("overviews", "AUTO")).upper()
        if (
            overviews_option in ("AUTO", "FORCE_USE_EXISTING")
            and src.driver in ("GTiff", "COG")
            and src.overviews(1)
        ):
            profile["@copy_src_overviews"] = src.name
            base = getattr(src._raster, "_base", src._raster)
            source_level = getattr(src._raster, "_level", None)
            if source_level is not None:
                profile["@copy_src_overview_level"] = source_level
            if "nbits" not in requested and "nbits" in profile:
                width = base._copy_sample_bits_for_output(
                    source_level, _getnpdtype(profile["dtype"]).name, int(profile["nbits"])
                )
                if width is not None:
                    profile["nbits"] = width
                else:
                    profile.pop("nbits")
        elif overviews_option == "FORCE_USE_EXISTING" and src.overviews(1):
            # Overviews only GeoTIFF sources have copied: those of another source (a VRT's, say)
            # are read level by level and written as they are, as GDAL 3.13.3's COG driver writes
            # them, rather than none. (OVERVIEWS=AUTO still generates its own for such a source.)
            dtype = _getnpdtype(profile["dtype"])
            profile["_overview_data"] = [
                np.asarray(src.read(out_shape=(src.count, h, w)), dtype=dtype)
                for w, h in src._overview_sizes
            ]
    gcps, gcp_crs = src.gcps
    per_dataset_mask = all(
        "per_dataset" in [f.name for f in flags] for flags in src.mask_flag_enums
    )
    if from_source:
        # When the copy is written in rows (a COG without the source's overviews to copy, or a
        # GeoTIFF larger than the in-memory limit), it reads them from the source as it writes
        # them, with the rows of its dataset mask, rather than holding the source's pixels and
        # mask until it is closed.
        profile["_copy_of"] = src
        profile["_copy_mask"] = per_dataset_mask
    with rio_open(dst_path, "w", **profile) as dst, _unwritten_on_error(dst):
        dst._mask_has_dataset = True
        dst.update_tags(**src.tags())
        for b in src.indexes:
            band_tags = src.tags(b)
            if band_tags:
                dst.update_tags(b, **band_tags)
        if any(src.descriptions):
            dst.descriptions = src.descriptions
        if any(u for u in src.units):
            dst.units = src.units
        if any(s != 1.0 for s in src.scales):
            dst.scales = src.scales
        if any(o != 0.0 for o in src.offsets):
            dst.offsets = src.offsets
        dst.colorinterp = src.colorinterp
        if (
            _terrio.canonical_driver_name(src.driver) == "JP2"
            and _terrio.canonical_driver_name(driver) == "JP2"
        ):
            # Two Gray roles do not identify which stored component supplies luminance.
            dst._jp2_associations = (
                [m.get("color_association") for m in src._raster.band_metadata]
                if src._raster is not None
                else list(getattr(src, "_jp2_associations", []))
            )
        if gcps and not src._georeferenced:
            dst.gcps = (gcps, gcp_crs)
        try:
            cmap = src.colormap(1)
        except ValueError:
            cmap = None
        if cmap:
            dst.write_colormap(1, cmap)
        if dst._copy_of is not None:
            return
        itemsize = 16 if sample in ("CInt16", "CInt32", "CFloat64") else 8
        rows = max(1, min(src.height, (64 << 20) // max(1, src.width * src.count * itemsize)))
        # A JPEG 2000 is read a whole row of its tiles at a time, each tile decoded once; `write`
        # holds each read in the dataset's type.
        rows = _tile_rows_decoded_once(src, rows, itemsize=np.dtype(dst._buffer_dtype).itemsize)
        for y in range(0, src.height, rows):
            w = Window(0, y, src.width, min(rows, src.height - y))
            dst.write(src._read_for_copy(window=w), window=w)
            if per_dataset_mask:
                dst.write_mask(_copy_dataset_mask(src, w), window=w)


def copyfiles(src: Any, dst: Any) -> None:
    """Copies the files of a dataset to another name: the main file and its sidecars.

    Args:
        src: The dataset's path.
        dst: The new path of the main file; the sidecars take its name.

    Raises:
        RasterioIOError: If `src` and `dst` are the same dataset, or `src` cannot be opened.
    """
    from terrio.rio import open as rio_open

    src_path, dst_path = _fspath(src), _fspath(dst)
    if _same(src_path, dst_path):
        raise RasterioIOError(
            f"{_redact(src_path)} and {_redact(dst_path)} identify the same dataset."
        )
    try:
        with rio_open(src_path) as ds:
            files = ds.files
    except RasterioIOError:
        raise
    except Exception as err:
        raise RasterioIOError(str(err)) from err
    base = os.path.basename(src_path)
    for f in files:
        name = os.path.basename(f)
        if name == base:
            target = dst_path
        elif name.startswith(base):
            target = dst_path + name[len(base) :]
        else:
            stem = os.path.splitext(base)[0]
            target = os.path.join(
                os.path.dirname(dst_path),
                os.path.splitext(os.path.basename(dst_path))[0] + name[len(stem) :],
            )
        _shutil.copyfile(f, target)


def delete(path: Any, driver: str | None = None) -> None:
    """Deletes a dataset's files.

    Args:
        path: The dataset's path.
        driver: Accepted for compatibility.

    Raises:
        RasterioIOError: If the dataset does not exist.
    """
    from terrio.rio import open as rio_open

    p = _fspath(path)
    try:
        with rio_open(p) as ds:
            files = ds.files
    except Exception as err:
        raise RasterioIOError(f"Invalid dataset: {_redact(p)}") from err
    for f in files:
        if os.path.isdir(f):
            _shutil.rmtree(f)
        elif os.path.exists(f):
            os.remove(f)


__all__ = ["copy", "copyfiles", "delete", "exists"]
