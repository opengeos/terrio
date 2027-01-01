"""Check terrio's raster drivers against GDAL, pixel by pixel, in both directions.

Usage: python scripts/raster_roundtrip.py [--keep DIR] [FORMAT ...]

For every format (GDAL short names, such as ``GTiff``, ``AAIGrid`` or ``JP2OpenJPEG``), and for
every test raster the format can hold:

- read: GDAL writes the raster in the format, terrio reads it (``terrio convert`` to a GeoTIFF),
  and the pixels, data type, geotransform, CRS and nodata must match what GDAL reads; the WKT
  terrio reports for the file (``terrio info --json``, the WKT its APIs export) must describe the
  CRS GDAL reads;
- write: terrio writes the raster in the format (``terrio convert`` from a GeoTIFF written by
  GDAL), GDAL reads it back, and the same properties must match the source.

The test rasters are synthetic (every data type, several bands, NaN and finite nodata, geographic,
projected and user-defined CRSs). Needs GDAL's Python bindings with NumPy, and a built ``terrio``
binary (``target/release/terrio``, or the path in ``TERRIO_BIN``). Prints a table and exits
non-zero when any check fails.
"""

import argparse
import json
import math
import os
import shutil
import subprocess
import sys
import tempfile

import numpy as np
from osgeo import gdal, osr

import gdal_oracle

gdal.UseExceptions()

TERRIO = os.environ.get("TERRIO_BIN", os.path.join(os.path.dirname(__file__), "..", "target", "release", "terrio"))

# A custom Lambert Conformal Conic CRS with no EPSG code (WKT1).
CUSTOM_WKT = (
    'PROJCS["custom_lcc",GEOGCS["WGS 84",DATUM["WGS_1984",SPHEROID["WGS 84",6378137,298.257223563]],'
    'PRIMEM["Greenwich",0],UNIT["degree",0.0174532925199433]],PROJECTION["Lambert_Conformal_Conic_2SP"],'
    'PARAMETER["standard_parallel_1",33],PARAMETER["standard_parallel_2",45],PARAMETER["latitude_of_origin",39],'
    'PARAMETER["central_meridian",-96],PARAMETER["false_easting",0],PARAMETER["false_northing",0],UNIT["metre",1]]'
)

# A custom Lambert Azimuthal Equal Area CRS with no EPSG code (WKT2, named GRS 1980 ellipsoid).
CUSTOM_WKT2 = (
    'PROJCRS["custom_laea_grs80",'
    'BASEGEOGCRS["unknown",DATUM["Unknown based on GRS 1980 ellipsoid",'
    'ELLIPSOID["GRS 1980",6378137,298.257222101,LENGTHUNIT["metre",1]]],'
    'PRIMEM["Greenwich",0,ANGLEUNIT["degree",0.0174532925199433]]],'
    'CONVERSION["Lambert Azimuthal Equal Area",'
    'METHOD["Lambert Azimuthal Equal Area",ID["EPSG",9820]],'
    'PARAMETER["Latitude of natural origin",45,ANGLEUNIT["degree",0.0174532925199433],ID["EPSG",8801]],'
    'PARAMETER["Longitude of natural origin",-100,ANGLEUNIT["degree",0.0174532925199433],ID["EPSG",8802]],'
    'PARAMETER["False easting",0,LENGTHUNIT["metre",1],ID["EPSG",8806]],'
    'PARAMETER["False northing",0,LENGTHUNIT["metre",1],ID["EPSG",8807]]],'
    'CS[Cartesian,2],'
    'AXIS["(E)",east,ORDER[1],LENGTHUNIT["metre",1]],'
    'AXIS["(N)",north,ORDER[2],LENGTHUNIT["metre",1]]]'
)

# Formats that support specific extended raster semantics.
PALETTE_FORMATS = {"GTiff", "COG", "PNG", "HFA"}
MASK_FORMATS = {"GTiff", "COG"}
AFFINE_ROTATED_FORMATS = {"GTiff", "COG"}
NONSQUARE_EXCLUDED_FORMATS = {"AAIGrid", "SAGA", "XYZ", "GPKG"}
METADATA_STATS_FORMATS = {"GTiff", "COG"}

# Format: (extension, GDAL creation options, data types it holds, max bands, lossy, terrio writes).
FORMATS = {
    "GTiff": (".tif", [], None, 8, False, True),
    "COG": (".tif", [], None, 8, False, True),
    "AAIGrid": (".asc", [], {"Byte", "Int16", "UInt16", "Int32", "Float32"}, 1, False, True),
    "EHdr": (".bil", [], {"Byte", "Int8", "Int16", "UInt16", "Int32", "UInt32", "Float32"}, 8, False, True),
    "ENVI": (".envi", [], {"Byte", "Int16", "UInt16", "Int32", "UInt32", "Float32", "Float64", "Int64", "UInt64"}, 8, False, True),
    "GSBG": (".grd", [], {"Float32"}, 1, False, True),
    "SAGA": (".sdat", [], {"Byte", "Int16", "UInt16", "Int32", "UInt32", "Float32", "Float64"}, 1, False, True),
    "RST": (".rst", [], {"Byte", "Int16", "Float32"}, 1, False, True),
    "ERS": (".ers", [], {"Byte", "Int8", "Int16", "UInt16", "Int32", "UInt32", "Float32", "Float64"}, 8, False, True),
    "HFA": (".img", [], {"Byte", "Int8", "Int16", "UInt16", "Int32", "UInt32", "Float32", "Float64"}, 8, False, False),
    "PNG": (".png", ["WORLDFILE=YES"], {"Byte", "UInt16"}, 4, False, True),
    "JPEG": (".jpg", ["WORLDFILE=YES", "QUALITY=95"], {"Byte"}, 3, True, True),
    "JP2OpenJPEG": (".jp2", ["REVERSIBLE=YES", "QUALITY=100"], {"Byte", "Int16", "UInt16"}, 4, False, True),
    "XYZ": (".xyz", [], {"Byte", "Int16", "UInt16", "Int32", "Float32"}, 1, False, True),
    "Zarr": (".zarr", [], None, 8, False, True),
    "netCDF": (".nc", ["FORMAT=NC4"], {"Byte", "Int8", "Int16", "UInt16", "Int32", "UInt32", "Int64", "UInt64", "Float32", "Float64"}, 8, False, True),
    "GPKG": (".gpkg", [], {"Byte", "Int16", "UInt16", "Float32"}, 4, False, True),
}

# What a format cannot hold, so GDAL's read-back of a file differs from the source whoever
# writes it: the data type (types inferred from the values), or the nodata value.
NO_TYPE = {"AAIGrid", "XYZ"}
NO_NODATA = {"XYZ", "GSBG", "SAGA", "PNG", "JPEG"}

# Types a format stores as another one (GDAL does the same): source type -> type read back.
TYPE_CHANGES = {"netCDF": {"UInt32": "Float64", "Int64": "Float64", "UInt64": "Float64"}}

# Without a nodata value, GDAL's netCDF driver reports the type's default fill value, whoever wrote
# the file.
NETCDF_DEFAULT_FILL = {"Byte": None, "Int8": -127.0, "Int16": -32767.0, "UInt16": 65535.0, "Int32": -2147483647.0, "Float32": 9.969209968386869e36, "Float64": 9.969209968386869e36}
# netCDF-4 has unsigned and 64-bit types, with default fill values of their own.
NETCDF4_DEFAULT_FILL = NETCDF_DEFAULT_FILL | {"Byte": 255.0, "UInt32": 4294967295.0, "Int64": -9223372036854775806, "UInt64": 18446744073709551614}

# Zarr v3 needs a fill value, which GDAL reads as nodata: terrio writes 0 for integers and NaN
# for floats when the source has no nodata (GDAL writes an invalid null fill value).
ZARR_V3_DEFAULT_FILL = {t: 0.0 for t in ("Byte", "Int8", "Int16", "UInt16", "Int32", "UInt32", "Int64", "UInt64")} | {"Float32": math.nan, "Float64": math.nan}

# The types LERC encodes.
LERC_TYPES = {"Byte", "Int8", "Int16", "UInt16", "Int32", "UInt32", "Float32", "Float64"}

# Extra ``terrio convert`` options to try when writing, per format.
WRITE_VARIANTS = {
    "GTiff": [
        [],
        ["--compress", "LZW"],
        ["--compress", "DEFLATE", "--tile-size", "256"],
        ["--compress", "ZSTD", "--bigtiff"],
        ["--compress", "PACKBITS"],
        # Compressions for some types only: (options, types, max bands, lossy).
        (["--compress", "LERC"], LERC_TYPES, 8, False),
        (["--compress", "LERC_DEFLATE", "--tile-size", "256"], LERC_TYPES, 8, False),
        (["--compress", "LERC_ZSTD", "--co", "INTERLEAVE=BAND"], LERC_TYPES, 8, False),
        (["--compress", "JXL"], {"Byte", "UInt16"}, 8, False),
        (["--compress", "JXL", "--tile-size", "256", "--co", "INTERLEAVE=BAND"], {"Byte", "UInt16"}, 8, False),
        (["--compress", "JPEG"], {"Byte"}, 4, True),
        (["--compress", "JPEG", "--tile-size", "256", "--co", "JPEG_QUALITY=90"], {"Byte"}, 4, True),
    ],
    "COG": [[], ["--compress", "DEFLATE"], ["--compress", "ZSTD", "--tile-size", "256", "--bigtiff"], ["--compress", "NONE"]],
    "Zarr": [[], ["--compress", "ZLIB"], ["--co", "FORMAT=ZARR_V3"], ["--co", "FORMAT=ZARR_V3", "--compress", "ZSTD"], ["--co", "FORMAT=ZARR_V3", "--compress", "GZIP"]],
    "netCDF": [
        [],
        ["--co", "FORMAT=NC2"],
        ["--co", "FORMAT=NC4"],
        ["--co", "FORMAT=NC4", "--co", "COMPRESS=DEFLATE"],
        ["--co", "FORMAT=NC4C", "--co", "COMPRESS=DEFLATE", "--co", "ZLEVEL=6"],
    ],
}

# More GDAL creation options to read files written with, per format (besides those in FORMATS).
READ_VARIANTS = {
    "netCDF": [["FORMAT=NC"], ["FORMAT=NC4C", "COMPRESS=DEFLATE"]],
    "Zarr": [["FORMAT=ZARR_V3"], ["FORMAT=ZARR_V3", "CHUNK_MEMORY_LAYOUT=F", "BLOCKSIZE=1,16,16"], ["CHUNK_MEMORY_LAYOUT=F"], ["COMPRESS=BLOSC", "BLOSC_SHUFFLE=BIT"]],
}

# Read-side test rasters whose CRS a format's GDAL round trip does not keep, so GDAL is no
# reference for the CRS (their other properties are still compared): GDAL reads an ENVI header's US
# survey feet (`units=Feet`) as international feet, an RST State Plane system (`SPC83NY4`, in feet)
# back in metres (EPSG:32118), and an ERS MGA zone (`MGA55`) as a UTM CRS without its datum. terrio
# reads no CRS from these RST and ERS systems.
READ_CRS_NOT_KEPT = {("ENVI", "int16_ftus"), ("RST", "int16_ftus"), ("ERS", "float32_mga55")}

# GDAL driver name -> terrio format name for writing.
TERRIO_NAMES = {"JP2OpenJPEG": "JP2", "netCDF": "netCDF"}


def make_sources(tmp):
    """Write the synthetic test rasters as GeoTIFFs with GDAL.

    Args:
        tmp: A directory for the files.

    Returns:
        A list of ``(name, path, data type name, band count)`` tuples.
    """
    rng = np.random.default_rng(42)
    specs = [
        # name, data type, bands, nodata, crs, size
        ("byte_rgb_utm", gdal.GDT_Byte, 3, None, "EPSG:32611", (67, 45)),
        ("byte_nd0_geo", gdal.GDT_Byte, 1, 0, "EPSG:4326", (60, 40)),
        ("int8", gdal.GDT_Int8, 1, -128, "EPSG:4326", (33, 21)),
        ("uint16", gdal.GDT_UInt16, 2, 65535, "EPSG:3857", (50, 30)),
        ("int16_nd", gdal.GDT_Int16, 1, -32768, "EPSG:4326", (64, 48)),
        ("int16_plain", gdal.GDT_Int16, 1, None, "EPSG:4269", (41, 37)),
        ("uint32", gdal.GDT_UInt32, 1, None, "EPSG:32633", (30, 20)),
        ("int32_nd", gdal.GDT_Int32, 1, -9999, "EPSG:3857", (52, 31)),
        ("uint64", gdal.GDT_UInt64, 1, None, "EPSG:4326", (20, 10)),
        ("int64", gdal.GDT_Int64, 1, None, "EPSG:4326", (20, 10)),
        ("float32_nd", gdal.GDT_Float32, 1, -9999.0, "EPSG:26915", (71, 53)),
        # A false northing and US survey feet, which WKT generated from the EPSG code lost.
        ("float32_mga55", gdal.GDT_Float32, 1, -9999.0, "EPSG:28355", (23, 17)),
        ("int16_ftus", gdal.GDT_Int16, 1, None, "EPSG:2263", (19, 13)),
        ("float32_nan", gdal.GDT_Float32, 2, float("nan"), "EPSG:4326", (45, 35)),
        ("float64_custom", gdal.GDT_Float64, 1, -3.4e38, CUSTOM_WKT, (40, 30)),
        ("float64_custom_laea", gdal.GDT_Float64, 1, -9999.0, CUSTOM_WKT2, (36, 28)),
        ("float32_big", gdal.GDT_Float32, 1, -9999.0, "EPSG:32610", (1100, 700)),
        ("byte_palette", gdal.GDT_Byte, 1, None, "EPSG:4326", (48, 36)),
        ("byte_masked", gdal.GDT_Byte, 3, None, "EPSG:32611", (48, 36)),
        ("byte_msk_sidecar", gdal.GDT_Byte, 3, None, "EPSG:32611", (48, 36)),
        ("byte_rgba", gdal.GDT_Byte, 4, None, "EPSG:32611", (48, 36)),
        ("f32_nonsquare", gdal.GDT_Float32, 1, -9999.0, "EPSG:32611", (44, 32)),
        ("f32_rotated", gdal.GDT_Float32, 1, -9999.0, "EPSG:32611", (40, 30)),
        ("f32_southup", gdal.GDT_Float32, 1, -9999.0, "EPSG:32611", (40, 30)),
        ("f32_stats_meta", gdal.GDT_Float32, 1, -9999.0, "EPSG:32611", (48, 36)),
    ]
    out = []
    for name, dt, bands, nodata, crs, (w, h) in specs:
        path = os.path.join(tmp, f"src_{name}.tif")
        ds = gdal.GetDriverByName("GTiff").Create(path, w, h, bands, dt)
        srs = osr.SpatialReference()
        srs.SetFromUserInput(crs)
        ds.SetSpatialRef(srs)
        if name == "f32_nonsquare":
            ds.SetGeoTransform([500000.0, 30.0, 0.0, 4100000.0, 0.0, -15.0])
        elif name == "f32_rotated":
            ds.SetGeoTransform([500000.0, 28.0, 4.0, 4100000.0, 3.0, -29.0])
        elif name == "f32_southup":
            ds.SetGeoTransform([500000.0, 30.0, 0.0, 4100000.0, 0.0, 30.0])
        elif srs.IsGeographic():
            ds.SetGeoTransform([-110.5, 0.01, 0, 40.25, 0, -0.01])
        else:
            ds.SetGeoTransform([500000.0, 30.0, 0, 4100000.0, 0, -30.0])
        if name == "byte_palette":
            ct = gdal.ColorTable()
            for idx, rgba in enumerate([(0, 0, 0, 255), (34, 139, 34, 255), (70, 130, 180, 255), (210, 180, 140, 255)]):
                ct.SetColorEntry(idx, rgba)
            b1 = ds.GetRasterBand(1)
            b1.SetColorTable(ct)
            b1.SetColorInterpretation(gdal.GCI_PaletteIndex)
        elif name == "byte_rgba":
            for idx, ci in enumerate((gdal.GCI_RedBand, gdal.GCI_GreenBand, gdal.GCI_BlueBand, gdal.GCI_AlphaBand), start=1):
                ds.GetRasterBand(idx).SetColorInterpretation(ci)
        elif name in ("byte_masked", "byte_msk_sidecar"):
            for idx, ci in enumerate((gdal.GCI_RedBand, gdal.GCI_GreenBand, gdal.GCI_BlueBand), start=1):
                ds.GetRasterBand(idx).SetColorInterpretation(ci)
        np_type = gdal.GetDataTypeName(dt)
        for b in range(bands):
            if name == "byte_palette":
                a = rng.integers(0, 4, (h, w), dtype=np.uint8)
            elif np_type == "Byte":
                a = rng.integers(1, 256, (h, w))
            elif np_type == "Int8":
                a = rng.integers(-127, 128, (h, w))
            elif np_type.startswith("Float"):
                a = rng.normal(500, 200, (h, w))
                if np_type == "Float32":
                    a = a.astype(np.float32)
            elif np_type == "UInt16":
                a = rng.integers(0, 65535, (h, w))
            elif np_type == "Int16":
                a = rng.integers(-32767, 32767, (h, w))
            elif np_type.startswith("UInt"):
                a = rng.integers(0, 4_000_000_000, (h, w))
            else:
                a = rng.integers(-2_000_000_000, 2_000_000_000, (h, w))
            if nodata is not None:
                a = a.astype(np.float64 if np_type == "Float64" else a.dtype)
                a[: h // 5, : w // 6] = nodata
            band = ds.GetRasterBand(b + 1)
            band.WriteArray(a)
            if nodata is not None:
                band.SetNoDataValue(nodata)
        if name in ("byte_masked", "byte_msk_sidecar"):
            mask = np.full((h, w), 255, dtype=np.uint8)
            mask[: h // 4, : w // 4] = 0
            opt = "YES" if name == "byte_masked" else "NO"
            prev = gdal.GetConfigOption("GDAL_TIFF_INTERNAL_MASK")
            gdal.SetConfigOption("GDAL_TIFF_INTERNAL_MASK", opt)
            try:
                ds.CreateMaskBand(gdal.GMF_PER_DATASET)
                ds.GetRasterBand(1).GetMaskBand().WriteArray(mask)
            finally:
                gdal.SetConfigOption("GDAL_TIFF_INTERNAL_MASK", prev)
        elif name == "f32_stats_meta":
            ds.SetMetadataItem("AREA_OR_POINT", "Area")
            ds.SetMetadataItem("SENSOR", "TERRIO_TEST")
            b1 = ds.GetRasterBand(1)
            b1.SetMetadataItem("UNIT", "meters")
            b1.ComputeStatistics(False)
        ds = None
        out.append((name, path, np_type, bands))
    return out


def gdal_open(path):
    """Open a raster with GDAL, or its first subdataset when it has several (netCDF).

    Args:
        path: The dataset path.

    Returns:
        The GDAL dataset.
    """
    ds = gdal.Open(path)
    subdatasets = ds.GetSubDatasets()
    if ds.RasterCount == 0 and subdatasets:
        ds = gdal.Open(subdatasets[0][0])
    return ds


def same_srs(a, b):
    """Whether two GDAL spatial references are the same CRS, ignoring axis order of geographic CRSs.

    Args:
        a: An osr.SpatialReference.
        b: Another osr.SpatialReference.

    Returns:
        True when the CRSs match.
    """
    return bool(a.IsSame(b, ["CRITERION=EQUIVALENT_EXCEPT_AXIS_ORDER_GEOGCRS"]))


def compare(
    expected,
    actual,
    lossy=0,
    check_crs=True,
    check_crs_details=False,
    check_nodata=True,
    check_type=True,
    check_masks=False,
    check_mask_flags=False,
    check_color_table=False,
    check_color_interp=False,
    check_metadata=False,
    check_image_structure=False,
    check_statistics=False,
    check_overviews=False,
    type_changes=None,
    default_fill=None,
):
    """Compare two GDAL datasets via :mod:`gdal_oracle`."""
    return gdal_oracle.compare_raster_datasets(
        expected,
        actual,
        lossy=lossy,
        check_crs=check_crs,
        check_crs_details=check_crs_details,
        check_nodata=check_nodata,
        check_type=check_type,
        check_masks=check_masks,
        check_mask_flags=check_mask_flags,
        check_color_table=check_color_table,
        check_color_interp=check_color_interp,
        check_metadata=check_metadata,
        check_image_structure=check_image_structure,
        check_statistics=check_statistics,
        check_overviews=check_overviews,
        type_changes=type_changes,
        default_fill=default_fill,
    )


def exported_crs_differs(path, *, check_identifiers=False):
    """Whether the WKT terrio reports for a file differs from the CRS GDAL reads from it.

    The WKT is ``terrio info --json``'s, which the Rust, Python and JavaScript APIs export
    (``SpatialRef::to_wkt``); GDAL must read it as the same CRS (``IsSame``).

    Args:
        path: The file GDAL wrote.
        check_identifiers: Check code-only GeoTIFF authority/datum identity too; explicit WKT
            in other formats is checked for equivalence without requiring rewritten identifiers.

    Returns:
        The difference, or None when they match (or GDAL reads no CRS).
    """
    expected = gdal_open(path).GetProjection()
    if not expected:
        return None
    p = subprocess.run([TERRIO, "info", "--json", path], capture_output=True, text=True)
    if p.returncode != 0:
        return f"terrio info: {(p.stderr.strip() or 'failed')[-300:]}"
    try:
        wkt = (json.loads(p.stdout).get("crs") or {}).get("wkt")
    except (ValueError, AttributeError):
        return "exported JSON unreadable"
    if not wkt:
        return "exported WKT missing"
    reported = osr.SpatialReference()
    if reported.ImportFromWkt(wkt) != 0:
        return "exported WKT unreadable"
    reference = osr.SpatialReference(wkt=expected)
    if not same_srs(reported, reference):
        return f"exported WKT differs: {reported.ExportToProj4()}"
    # Code-only EPSG exports must retain identifiers as well as equivalent coordinates.
    if check_identifiers and reference.GetAuthorityName(None) == "EPSG":
        if (reported.GetAuthorityName(None), reported.GetAuthorityCode(None)) != ("EPSG", reference.GetAuthorityCode(None)):
            return "exported WKT EPSG authority differs"
        if reported.GetAttrValue("DATUM") != reference.GetAttrValue("DATUM"):
            return "exported WKT datum identity differs"
    return None


def terrio(*args):
    """Run terrio.

    Args:
        *args: Command-line arguments.

    Returns:
        None on success, or the error message.
    """
    p = subprocess.run([TERRIO, *args], capture_output=True, text=True)
    return None if p.returncode == 0 else (p.stderr.strip() or "failed")[-300:]


def fits(fmt, dtype, bands):
    """Whether a format can hold a raster of this type and band count.

    Args:
        fmt: The GDAL driver name.
        dtype: The GDAL data type name.
        bands: The band count.

    Returns:
        True when it can.
    """
    _, _, types, max_bands, _, _ = FORMATS[fmt]
    # GeoPackage gridded coverages (all but Byte) hold one band.
    if fmt == "GPKG" and dtype != "Byte":
        max_bands = 1
    return (types is None or dtype in types) and bands <= max_bands


def check_format(fmt, sources, tmp):
    """Run the read and write checks of one format.

    Args:
        fmt: The GDAL driver name.
        sources: The test rasters from :func:`make_sources`.
        tmp: A directory for the files.

    Returns:
        A dict with lists of results under ``read`` and ``write``.
    """
    ext, co, _, _, lossy, writable = FORMATS[fmt]
    results = {"read": [], "write": []}
    for name, src, dtype, bands in sources:
        if not fits(fmt, dtype, bands) or (fmt not in ("GTiff", "COG") and name == "float32_big"):
            continue
        if name == "byte_palette" and fmt not in PALETTE_FORMATS:
            continue
        if name in ("byte_masked", "byte_msk_sidecar") and fmt not in MASK_FORMATS:
            continue
        if name in ("f32_rotated", "f32_southup") and fmt not in AFFINE_ROTATED_FORMATS:
            continue
        if name == "f32_nonsquare" and fmt in NONSQUARE_EXCLUDED_FORMATS:
            continue
        if name == "f32_stats_meta" and fmt not in METADATA_STATS_FORMATS:
            continue
        if name == "byte_rgba" and fmt not in ("GTiff", "COG", "PNG", "JP2OpenJPEG"):
            continue
        check_crs = (fmt, name) not in READ_CRS_NOT_KEPT
        rich_tiff = fmt in ("GTiff", "COG")
        src_ds = gdal.Open(src)
        # GDAL writes, terrio reads.
        for r, read_co in enumerate([co] + READ_VARIANTS.get(fmt, [])):
            label = name if r == 0 else f"{name} {' '.join(read_co)}"
            g_path = os.path.join(tmp, f"gdal_{fmt}_{name}_{r}{ext}")
            if "BLOCKSIZE=1,16,16" in read_co and bands == 1:
                read_co = [c for c in read_co if not c.startswith("BLOCKSIZE")] + ["BLOCKSIZE=16,16"]
            try:
                gdal.Translate(g_path, src_ds, format=fmt, creationOptions=read_co)
                t_tif = os.path.join(tmp, f"terrio_read_{fmt}_{name}_{r}.tif")
                err = terrio("convert", g_path, t_tif)
                if err:
                    results["read"].append((label, [f"terrio: {err}"]))
                else:
                    diffs = compare(
                        gdal_open(g_path),
                        gdal.Open(t_tif),
                        lossy=3 if lossy else 0,
                        check_crs=check_crs,
                        check_crs_details=rich_tiff,
                        check_masks=(fmt in MASK_FORMATS or (fmt in ("PNG", "JP2OpenJPEG") and name == "byte_rgba"))
                        and not lossy,
                        check_color_table=fmt in PALETTE_FORMATS,
                        check_color_interp=(rich_tiff or (fmt == "PNG" and name in ("byte_rgba", "byte_palette"))) and not lossy,
                        check_metadata=rich_tiff,
                        check_image_structure=rich_tiff and not lossy,
                        check_statistics=rich_tiff,
                    )
                    exported = exported_crs_differs(g_path, check_identifiers=rich_tiff) if check_crs else None
                    results["read"].append((label, diffs + [exported] if exported else diffs))
            except RuntimeError as e:
                results["read"].append((label, [f"GDAL cannot write it: {e}"]))
        # terrio writes, GDAL reads.
        if not writable:
            continue
        for v, variant in enumerate(WRITE_VARIANTS.get(fmt, [[]])):
            variant_lossy = lossy
            if isinstance(variant, tuple):
                variant, types, max_bands, variant_lossy = variant
                # Interleaved JPEG holds 1 to 4 bands (libjpeg's limit).
                if dtype not in types or bands > max_bands:
                    continue
            if name == "byte_palette" and variant_lossy:
                continue
            if name in ("byte_masked", "byte_msk_sidecar") and variant_lossy:
                continue
            t_path = os.path.join(tmp, f"terrio_{fmt}_{name}_{v}{ext}")
            extra_args = list(variant)
            if fmt == "COG" and name == "f32_stats_meta":
                extra_args += ["--co", "STATISTICS=YES"]
            err = terrio("convert", src, t_path, "-f", TERRIO_NAMES.get(fmt, fmt), *extra_args)
            label = f"{name} {' '.join(variant)}".strip()
            if err:
                results["write"].append((label, [f"terrio: {err}"]))
                continue
            try:
                diffs = compare(
                    src_ds,
                    gdal.Open(t_path),
                    lossy=64 if variant_lossy else 0,
                    check_nodata=fmt not in NO_NODATA,
                    check_type=fmt not in NO_TYPE,
                    check_crs_details=rich_tiff,
                    check_masks=(fmt in MASK_FORMATS or (fmt in ("PNG", "JP2OpenJPEG") and name == "byte_rgba"))
                    and not variant_lossy,
                    check_color_table=fmt in PALETTE_FORMATS and not variant_lossy,
                    check_color_interp=(rich_tiff or (fmt == "PNG" and name in ("byte_rgba", "byte_palette"))) and not variant_lossy,
                    check_metadata=rich_tiff,
                    check_image_structure=rich_tiff and not variant_lossy,
                    check_statistics=rich_tiff,
                    type_changes=None if "FORMAT=NC4" in variant else TYPE_CHANGES.get(fmt),
                    default_fill=(NETCDF4_DEFAULT_FILL if "FORMAT=NC4" in variant else NETCDF_DEFAULT_FILL)
                    if fmt == "netCDF"
                    else ZARR_V3_DEFAULT_FILL
                    if "FORMAT=ZARR_V3" in variant
                    else None,
                )
            except RuntimeError as e:
                diffs = [f"GDAL cannot read it: {e}"]
            if fmt == "COG":
                from osgeo_utils.samples import validate_cloud_optimized_geotiff as cog

                _, errors, _ = cog.validate(t_path, full_check=True)
                diffs += [f"COG: {e}" for e in errors]
            results["write"].append((label, diffs))
    return results


def main():
    """Run the checks and print a summary table."""
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("formats", nargs="*", help="GDAL driver names (default: all)")
    parser.add_argument("--keep", help="keep the files in this directory")
    parser.add_argument("-v", "--verbose", action="store_true", help="print every difference")
    args = parser.parse_args()
    formats = args.formats or list(FORMATS)
    tmp = args.keep or tempfile.mkdtemp(prefix="terrio_rt_")
    os.makedirs(tmp, exist_ok=True)
    gdal.PushErrorHandler("CPLQuietErrorHandler")
    sources = make_sources(tmp)
    failed = False
    print(f"{'format':<12} {'read':>12} {'write':>12}")
    for fmt in formats:
        res = check_format(fmt, sources, tmp)
        cells = []
        for kind in ("read", "write"):
            items = res[kind]
            ok = sum(1 for _, d in items if not d)
            cells.append(f"{ok}/{len(items)}" if items else "-")
            for name, diffs in items:
                if diffs:
                    failed = True
                    if args.verbose:
                        print(f"  {fmt} {kind} {name}: " + "; ".join(diffs))
        print(f"{fmt:<12} {cells[0]:>12} {cells[1]:>12}")
    if not args.keep:
        shutil.rmtree(tmp, ignore_errors=True)
    sys.exit(1 if failed else 0)


if __name__ == "__main__":
    main()
