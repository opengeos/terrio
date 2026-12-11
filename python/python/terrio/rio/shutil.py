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
import math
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
    "complex64": "CFloat32",
    "complex128": "CFloat64",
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
    if isinstance(src, DatasetReader):
        if _same(src.name, dst_path):
            raise RasterioIOError(
                f"{_redact(src.name)} and {_redact(dst_path)} identify the same dataset."
            )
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
    with rio_open(src_path) as ds:
        if driver == "VRT":
            _copy_to_vrt(ds, dst_path)
        else:
            _copy_dataset(ds, dst_path, driver, creation_options)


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


def _escape_xml(text: str) -> str:
    """Escapes text for XML element bodies and double-quoted attributes."""
    return (
        text.replace("&", "&amp;").replace("<", "&lt;").replace(">", "&gt;").replace('"', "&quot;")
    )


def _escape_xml_filename(path: str) -> str:
    """Escapes a VRT source filename, preserving leading whitespace for GDAL's MiniXML parser."""
    trimmed = path.lstrip(" \t\r\n")
    prefix = path[: len(path) - len(trimmed)]
    lead = "".join(f"&#{ord(ch)};" for ch in prefix)
    return lead + _escape_xml(trimmed)


def _fmt_vrt_number(value: float) -> str:
    """Formats a numeric VRT value as GDAL does."""
    if math.isnan(value):
        return "nan"
    if math.isinf(value):
        return "inf" if value > 0 else "-inf"
    if value == math.trunc(value) and abs(value) < 1e15:
        return str(int(value))
    return f"{value:.17g}"


def _is_subdataset_name(name: str) -> bool:
    """Whether `name` uses GDAL's `DRIVER:path:var` subdataset selector syntax."""
    if "://" in name or ":" not in name:
        return False
    prefix = name.split(":", 1)[0]
    return len(prefix) > 1 and all(c.isupper() or c.isdigit() or c == "_" for c in prefix)


def _vrt_source_reference(src: Any, dst_path: str) -> tuple[str, bool]:
    """Resolves `(SourceFilename, relativeToVRT)` for a VRT referencing `src`.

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
    if (
        ("://" in raw and not raw.startswith("file://"))
        or raw.startswith("/vsi")
        or _is_subdataset_name(raw)
    ):
        return raw, False
    local_src = raw[len("file://") :] if raw.startswith("file://") else raw
    src_abs = os.path.abspath(local_src)
    dst_dir = os.path.dirname(os.path.abspath(dst_path))
    try:
        if dst_dir and os.path.commonpath([dst_dir, src_abs]) == dst_dir:
            rel = os.path.relpath(src_abs, dst_dir).replace("\\", "/")
            return rel, True
    except ValueError:
        pass
    return src_abs, False


def _vrt_data_type(src: Any, band_index: int) -> str:
    """GDAL VRT dataType name for a band of `src`."""
    sample = getattr(src, "_complex_sample", None)
    if sample:
        return str(sample)
    dtype = src.dtypes[band_index]
    try:
        return _VRT_DATA_TYPES[dtype]
    except KeyError as err:
        raise RasterioIOError(f"Unsupported VRT data type: {dtype}") from err


def _append_metadata_xml(
    lines: list[str], indent: str, items: dict[str, str], domain: str | None = None
) -> None:
    """Appends a GDAL `<Metadata>` element when `items` is non-empty."""
    if not items:
        return
    if domain:
        lines.append(f'{indent}<Metadata domain="{_escape_xml(domain)}">')
    else:
        lines.append(f"{indent}<Metadata>")
    for key, value in items.items():
        escaped_key = _escape_xml(str(key))
        escaped_val = _escape_xml(str(value))
        lines.append(f'{indent}  <MDI key="{escaped_key}">{escaped_val}</MDI>')
    lines.append(f"{indent}</Metadata>")


def _copy_to_vrt(src: Any, dst_path: str) -> None:
    """Writes a GDAL-compatible VRT XML file referencing `src` without copying its pixels."""
    from terrio.rio._tiff import COLOR_INTERP_NAMES
    from terrio.rio.enums import ColorInterp

    src._check_open()
    ref, relative = _vrt_source_reference(src, dst_path)
    rel_flag = 1 if relative else 0
    escaped_ref = _escape_xml_filename(ref)
    width, height = src.width, src.height

    lines = [f'<VRTDataset rasterXSize="{width}" rasterYSize="{height}">']
    if src.crs is not None:
        srs_text = src.crs.to_wkt() or src.crs.to_string()
        if srs_text:
            lines.append(f"  <SRS>{_escape_xml(srs_text)}</SRS>")
    if getattr(src, "_georeferenced", True):
        gt = src.transform.to_gdal()
        lines.append(f"  <GeoTransform>{', '.join(f'{v:.16e}' for v in gt)}</GeoTransform>")

    _append_metadata_xml(lines, "  ", src.tags())
    img_struct = src.tags(ns="IMAGE_STRUCTURE")
    if "INTERLEAVE" in img_struct:
        _append_metadata_xml(
            lines, "  ", {"INTERLEAVE": img_struct["INTERLEAVE"]}, domain="IMAGE_STRUCTURE"
        )
    emitted_rpc = False
    for domain in src.tag_namespaces():
        if domain in _VRT_SKIP_DATASET_DOMAINS:
            continue
        domain_items = src.tags(ns=domain)
        if domain_items:
            _append_metadata_xml(lines, "  ", domain_items, domain=domain)
            if domain == "RPC":
                emitted_rpc = True
    if not emitted_rpc and getattr(src, "rpcs", None) is not None:
        _append_metadata_xml(lines, "  ", src.rpcs.to_gdal(), domain="RPC")

    gcps, gcp_crs = src.gcps
    if gcps and not getattr(src, "_georeferenced", True):
        proj = (gcp_crs.to_wkt() or gcp_crs.to_string()) if gcp_crs is not None else ""
        if proj:
            lines.append(f'  <GCPList Projection="{_escape_xml(proj)}">')
        else:
            lines.append("  <GCPList>")
        for i, gcp in enumerate(gcps, start=1):
            gcp_id = _escape_xml(str(gcp.id or i))
            attrs = (
                f'Id="{gcp_id}" Pixel="{_fmt_vrt_number(float(gcp.col))}" '
                f'Line="{_fmt_vrt_number(float(gcp.row))}" '
                f'X="{_fmt_vrt_number(float(gcp.x))}" '
                f'Y="{_fmt_vrt_number(float(gcp.y))}"'
            )
            if gcp.z:
                attrs += f' Z="{_fmt_vrt_number(float(gcp.z))}"'
            if getattr(gcp, "info", None):
                attrs += f' Info="{_escape_xml(str(gcp.info))}"'
            lines.append(f"    <GCP {attrs} />")
        lines.append("  </GCPList>")

    nodatavals = src.nodatavals
    descriptions = src.descriptions
    units = src.units
    scales = src.scales
    offsets = src.offsets
    colorinterp = src.colorinterp
    block_shapes = src.block_shapes
    band_namespaces = getattr(src.structure, "band_namespaces", [])

    for idx, b in enumerate(src.indexes):
        dt = _vrt_data_type(src, idx)
        bh, bw = block_shapes[idx] if idx < len(block_shapes) else (height, width)
        lines.append(f'  <VRTRasterBand dataType="{dt}" band="{b}">')
        _append_metadata_xml(lines, "    ", src.tags(b))
        if idx < len(band_namespaces):
            for domain, items in band_namespaces[idx].items():
                if domain != "IMAGE_STRUCTURE" and items:
                    _append_metadata_xml(lines, "    ", items, domain=domain)
        if descriptions[idx]:
            lines.append(f"    <Description>{_escape_xml(descriptions[idx])}</Description>")
        if nodatavals[idx] is not None:
            nd = _fmt_vrt_number(float(nodatavals[idx]))
            lines.append(f"    <NoDataValue>{nd}</NoDataValue>")
        if units[idx]:
            lines.append(f"    <UnitType>{_escape_xml(units[idx])}</UnitType>")
        if offsets[idx] != 0.0:
            lines.append(f"    <Offset>{_fmt_vrt_number(float(offsets[idx]))}</Offset>")
        if scales[idx] != 1.0:
            lines.append(f"    <Scale>{_fmt_vrt_number(float(scales[idx]))}</Scale>")
        ci = colorinterp[idx]
        if ci != ColorInterp.undefined:
            ci_name = COLOR_INTERP_NAMES.get(ci, "Undefined")
            lines.append(f"    <ColorInterp>{ci_name}</ColorInterp>")
        try:
            cmap = src.colormap(b)
        except ValueError:
            cmap = None
        if cmap:
            lines.append("    <ColorTable>")
            for i in range(max(cmap) + 1):
                r, g, bl, a = cmap.get(i, (0, 0, 0, 255))
                lines.append(f'      <Entry c1="{r}" c2="{g}" c3="{bl}" c4="{a}" />')
            lines.append("    </ColorTable>")
        lines.append("    <SimpleSource>")
        lines.append(
            f'      <SourceFilename relativeToVRT="{rel_flag}">{escaped_ref}</SourceFilename>'
        )
        lines.append(f"      <SourceBand>{b}</SourceBand>")
        lines.append(
            f'      <SourceProperties RasterXSize="{width}" RasterYSize="{height}" '
            f'DataType="{dt}" BlockXSize="{bw}" BlockYSize="{bh}" />'
        )
        lines.append(f'      <SrcRect xOff="0" yOff="0" xSize="{width}" ySize="{height}" />')
        lines.append(f'      <DstRect xOff="0" yOff="0" xSize="{width}" ySize="{height}" />')
        lines.append("    </SimpleSource>")
        lines.append("  </VRTRasterBand>")

    per_dataset_mask = bool(src.structure.has_mask) and all(
        "per_dataset" in [f.name for f in flags] and "alpha" not in [f.name for f in flags]
        for flags in src.mask_flag_enums
    )
    if per_dataset_mask:
        bh, bw = block_shapes[0] if block_shapes else (height, width)
        lines.append("  <MaskBand>")
        lines.append('    <VRTRasterBand dataType="Byte">')
        lines.append("      <SimpleSource>")
        lines.append(
            f'        <SourceFilename relativeToVRT="{rel_flag}">{escaped_ref}</SourceFilename>'
        )
        lines.append("        <SourceBand>mask,1</SourceBand>")
        lines.append(
            f'        <SourceProperties RasterXSize="{width}" RasterYSize="{height}" '
            f'DataType="Byte" BlockXSize="{bw}" BlockYSize="{bh}" />'
        )
        lines.append(f'        <SrcRect xOff="0" yOff="0" xSize="{width}" ySize="{height}" />')
        lines.append(f'        <DstRect xOff="0" yOff="0" xSize="{width}" ySize="{height}" />')
        lines.append("      </SimpleSource>")
        lines.append("    </VRTRasterBand>")
        lines.append("  </MaskBand>")

    lines.append("</VRTDataset>")
    xml = "\n".join(lines) + "\n"
    try:
        with open(dst_path, "w", encoding="utf-8") as fh:
            fh.write(xml)
    except OSError as err:
        raise RasterioIOError(f"Write failed: {err}") from err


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
