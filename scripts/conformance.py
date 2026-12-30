"""Run every comparison of terrio with GDAL (and laspy and PDAL) and write a conformance report.

This is the single entry point of terrio's conformance suite. It runs the comparison scripts of
this directory, each on the real-world files of ``scripts/fetch_test_data.sh`` (or on synthetic
rasters for the driver round trips), parses what they print, and writes a Markdown report: for
each suite and each format or operation, how many cases were compared, how many came out
identical to the reference, how many within the suite's tolerance, and how many differ, with the
details of every case that is not identical.

Suites:

    summaries         ``terrio info`` and the pixels of every file vs GDAL (compare_with_gdal.py)
    subdatasets       netCDF groups, HDF5 and HDF4 datasets, one subdataset at a time (compare_with_gdal.py)
    histograms        ``terrio info --hist`` vs ``gdalinfo -hist`` (compare_hist_with_gdal.py)
    vector-cursor     byte-bounded feature scans and named-layer rereads against OGR
    vector-roundtrip  vector files converted by terrio, read back by GDAL (compare_with_gdal.py)
    raster-roundtrip  raster drivers, GDAL writing and terrio reading and back (raster_roundtrip.py)
    windows           windowed and overview reads of GeoTIFFs, JPEG 2000 and raw-layout rasters
                      (compare_windows_with_gdal.py)
    ops               translate, warp, mosaic vs GDAL's tools (compare_ops_with_gdal.py)
    raster-masks      per-dataset masks in convert/warp, including COG overviews
    integer-nodata-masks  exact signed and unsigned 64-bit TIFF nodata masks
    exact-integer-nodata  exact signed and unsigned 64-bit integer nodata round trips across
                      GeoTIFF, COG, and Zarr v2/v3 (compare_exact_integer_nodata_with_gdal.py)
    parquet-zstd      Zstandard GeoParquet pages read without the zstd C library vs GDAL
    catalogs          indexed real DEM mosaics and HTTP window I/O vs GDAL GTI
                      (compare_catalogs_with_gdal.py)
    stac-metadata     local STAC mosaic band fields vs GDAL and declared raster metadata
    vrt               serialized warped/derived/kernel VRTs, masks and lazy windows
    jp2-colors        JPEG 2000 component roles and masks on real Landsat data
    pam-metadata      band descriptions, metadata, scales, offsets and units from .aux.xml
                      sidecars vs gdalinfo -json (compare_pam_metadata_with_gdal.py)
    overviews         source overview selection and HTTP COG bytes vs gdalwarp -ovr
    bigtiff           BIGTIFF=YES/NO/IF_NEEDED/IF_SAFER at GDAL's thresholds (compare_bigtiff_with_gdal.py)
    supplied-overviews  COG overviews supplied as arrays vs GDAL's OVERVIEWS=FORCE_USE_EXISTING copy
                      (compare_supplied_overviews_with_gdal.py)
    cog-copy-overviews  COG written from a GeoTIFF with overviews vs gdal_translate -of COG, which
                      copies them (compare_cog_copy_overviews_with_gdal.py)
    warp-grid         aligned warp tiles and windows on real terrain
    warp-matrix       every resampler over synthetic geotransforms, nodata, masks, overviews and grids
                      vs gdalwarp and gdal_translate (compare_warp_matrix_with_gdal.py)
    sum-overviews     extensive sum estimates and exact NONE controls vs GDAL
    cog-area-matched  area-matched COG overviews read and validated by GDAL, beside GDAL's
                      average and nearest (compare_cog_area_matched_with_gdal.py)
    translate-overviews  resized reads from overviews and HTTP COG bytes vs gdal_translate
                      -outsize/-ovr (compare_translate_overviews_with_gdal.py)
    dem-calc          dem, calc, proximity, sieve vs GDAL's tools (compare_dem_calc_with_gdal.py)
    raster-query      compare, pixel-info and xyz vs gdal raster compare, gdal raster pixel-info,
                      gdallocationinfo and gdal2xyz.py (compare_raster_query_with_gdal.py)
    grouped-spatial-sql
                      grouped and spatial SQL vs GDAL SQLite on Natural Earth
    xlsx-workbook     workbook authoring and preserved edits vs openpyxl
    vector-ops        ogr2ogr options, rasterize, polygonize (compare_vector_ops_with_gdal.py)
    analysis-output   zonal/point-sampling output reprojection and decimal rounding
    footprint         raster footprints, source/custom fields and singleparts vs GDAL
    vsi               terrio vsi list/copy/sync/move/delete vs gdal vsi, locally, in archives and on S3
                      (compare_vsi_with_gdal.py)
    vector-clip       points/lines/polygons against bbox, geometry and template clips vs GDAL
    raster-clip       raster bbox, polygon mask and template clips, cross-CRS, alpha and outside extents vs GDAL
    topology          buffer, polygon overlay/dissolve, validity, repair and cleanup vs GEOS
    pipeline          composed raster/vector operations and saved GDALG definitions
    layer-algebra     seven polygon/line/point operations with schema and GDAL comparisons

    coverage-clean    polygon coverage cleaning: snapping, overlaps and enclosed narrow gaps
    coverage          polygon coverage validity: shared nodes, overlaps and narrow gaps
    coverage-simplify shared-edge topology-preserving coverage simplification
    vector-dataset    concat, partition, set-field-type, make-point, create, export-schema, rename-layer, edit, update
    schema-dimensions declared Z and M of generated empty FlatGeobuf layers, export-schema vs GDAL (osgeo)
    flatgeobuf-output fixed-schema writes, unindexed order and spatial filters vs GDAL (osgeo)
    vector-geom       simplify, segmentize, hulls, swap-xy, set-geom-type, combine and sort vs
                      gdal vector and GEOS (compare_vector_geom_with_gdal.py)
    curves            RFC 49 circular-arc curves in GML/XPlanGML, GeoPackage, GeoParquet,
                      INTERLIS, reprojection and set-geom-type vs GDAL 3.13.3
                      (compare_curves_with_gdal.py)
    arrow             Arrow and GeoArrow export and import (compare_arrow_with_gdal.py)
    gpkg              GeoPackage updates and R-tree filters (compare_gpkg_with_gdal.py)
    gpkg-tiles        GeoPackage PNG, JPEG and WebP tile pyramids by window and overview
                      (compare_gpkg_tiles_with_gdal.py)
    png-jpeg-reads    lazy PNG and JPEG reads by window, band and DCT-scaled overview, progressive
                      smoothing and .ovr/.msk sidecars (compare_png_jpeg_with_gdal.py)
    streams           streamed vector conversions vs whole ones and ogr2ogr
                      (compare_streams_with_gdal.py)
    tiles             PMTiles, MBTiles and MVT read and written vs GDAL (compare_tiles_with_gdal.py)
    grib              GRIB1 and GRIB2 files band by band vs GDAL's GRIB driver (compare_grib_with_gdal.py)
    pointclouds       LAS, LAZ and COPC vs laspy and PDAL (compare_pointclouds.py)
    hecras            HEC-RAS 7.0.1 geometry and plan HDF files vs an h5py reading
                      (compare_hecras_with_h5py.py, on --hecras-data)
    crs               every EPSG CRS's transformations vs GDAL's (tests/epsg_accuracy.rs)
    crs-grids         the same with datum shift grids, then grids, geoid models and coordinate
                      epochs (tests/epsg_accuracy_grids.rs, compare_crs_grids_with_gdal.py)
    compound-crs      compound EPSG URNs and GML XYZ against GDAL/OGR
    crs-list          ``terrio list-crs`` vs GDAL's GetCRSInfoListFromDatabase, field by field, for
                      the EPSG, ESRI and IAU_2015 CRSs (compare_crs_list_with_gdal.py)
    transform-bounds  polar and regional bounding boxes vs GDAL via rasterio
    geojson-crs       named GeoJSON CRS and real projected boundaries read by GDAL
    wkt1-strict-export  ``terrio crs --wkt1-strict`` of custom CRSs read by PROJ (compare_wkt1_strict_with_proj.py)
    transform-batches  mixed-validity Python batches and Natural Earth points vs GDAL

Usage:
    python scripts/conformance.py ../terrio-data [--output target/conformance-current.md] [--json FILE]
        [--only SUITE,...] [--skip SUITE,...] [--terrio target/release/terrio] [--jobs N]
        [--remote] [--strict] [--hecras-data DIR]

Needs a release build of the command-line tool (``cargo build --release``), GDAL's command-line
tools and Python bindings (``osgeo``) with NumPy; the point cloud suite needs the terrio Python
package, laspy (with lazrs) and PDAL; the Arrow suite pyarrow, GeoPandas and Shapely; the CRS
suite needs cargo. The XLSX workbook, shapefile and FlatGeobuf suites need
``cargo build --release -p terrio --example xlsx_workbook --example shapefile_rows --example flatgeobuf_output``
(with openpyxl for XLSX). Missing Python dependencies
are reported as skipped; a missing workbook example is an error. Exits non-zero when a suite
cannot run, and with ``--strict`` when any case differs.
"""

from __future__ import annotations

import argparse
import concurrent.futures
import dataclasses
import datetime
import functools
import importlib.util
import json
import math
import os
import re
import shutil
import struct
import subprocess
import sys
import tempfile
import xml.etree.ElementTree as ET
from collections import OrderedDict
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
SCRIPTS = ROOT / "scripts"

IDENTICAL = "identical"
EXPECTED_REJECTION = "expected rejection"
TOLERANCE = "within tolerance"
DIFFERS = "differs"
# A case whose reference values could not be computed (no coordinates to compare), reported apart.
NOT_COMPARED = "not compared"

# These suites do not need osgeo; some use rasterio's independently bundled GDAL instead.
GDAL_FREE_SUITES = frozenset(
    (
        "citygml",
        "citygml-write",
        "cityjson",
        "cityjson-write",
        "crs",
        "crs-parameters",
        "grib",
        "hecras",
        "jp2-writer",
        "lerc-writer",
        "longitude-period",
        "netcdf-incremental",
        "pointclouds",
        "pyogrio-buffers",
        "vsi",
        "webp-writer",
        "wkt1-strict-export",
        "xlsx-workbook",
    )
)

# Suites whose GDAL comparisons write or rewrite .aux.xml PAM sidecars inside ctx.data.
# Run them one at a time, and before suites that recursively list or parse sidecars in ctx.data.
DATA_WRITING_SUITES = frozenset(("summaries", "subdatasets"))
DATA_SCANNING_SUITES = frozenset(("vsi", "pam-metadata"))


@dataclasses.dataclass
class Case:
    """One compared case.

    Attributes:
        group: The format or operation the case belongs to, as the report groups them.
        name: The case's name.
        status: ``identical``, ``within tolerance``, ``not compared`` or ``differs``.
        detail: What differs, or how close the case is, when it is not identical.
    """

    group: str
    name: str
    status: str
    detail: str = ""


@dataclasses.dataclass
class Suite:
    """A comparison suite and how it went.

    Attributes:
        key: The suite's command-line name.
        title: The suite's title in the report.
        reference: What terrio is compared with.
        criteria: How the cases are judged, for the report.
        cases: The compared cases.
        error: Why the suite could not run (or its last lines of output when it crashed).
        skipped: Why the suite was skipped, when it was.
        seconds: How long it ran.
    """

    key: str
    title: str
    reference: str
    criteria: str
    cases: list = dataclasses.field(default_factory=list)
    error: str = ""
    skipped: str = ""
    seconds: float = 0.0


@functools.cache
def default_gdal_compat():
    """The compatibility mode matching the installed ``osgeo.gdal``, or None without one."""
    try:
        from osgeo import gdal

        parts = [int(p) for p in re.findall(r"\d+", gdal.__version__)[:2]]
        if len(parts) == 2:
            return "3.13" if tuple(parts) >= (3, 13) else "3.12"
    except Exception:  # noqa: BLE001 - optional reference binding
        return None
    return None


def run(cmd, env=None, timeout=7200):
    """Runs a command and returns its exit code and output.

    Args:
        cmd: The command line.
        env: Extra environment variables.
        timeout: Seconds before the command is abandoned.

    Returns:
        A ``(returncode, stdout, stderr)`` tuple.
    """
    full_env = dict(os.environ)
    if not full_env.get("TERRIO_GDAL_COMPAT", "").strip():
        compat = default_gdal_compat()
        if compat is not None:
            full_env["TERRIO_GDAL_COMPAT"] = compat
    full_env.update(env or {})
    p = subprocess.run(cmd, check=False, capture_output=True, text=True, env=full_env, timeout=timeout, cwd=ROOT)
    return p.returncode, p.stdout, p.stderr


def tail(text, n=15):
    """The last lines of some output.

    Args:
        text: The output.
        n: How many lines to keep.

    Returns:
        The last ``n`` non-empty lines, joined.
    """
    lines = [line for line in text.splitlines() if line.strip() and not line.startswith("Warning 1:")]
    return "\n".join(lines[-n:])


def missing_modules(*names):
    """The Python modules among ``names`` that cannot be imported.

    Args:
        *names: Module names.

    Returns:
        The missing ones.
    """
    return [n for n in names if importlib.util.find_spec(n) is None]


def format_names(terrio):
    """Maps file extensions to terrio's driver names, from ``terrio formats --json``.

    Args:
        terrio: The terrio executable.

    Returns:
        A dict from lowercase extensions (without the dot) to driver names.
    """
    code, out, _ = run([terrio, "formats", "--json"])
    names = {}
    if code == 0:
        for d in json.loads(out):
            for ext in d["extensions"]:
                names.setdefault(ext, d["name"])
    names.update({"tif": "GTiff", "tiff": "GTiff", "zip": "zip archives", "pbf": "OSM", "img": "HFA", "grd": "GSBG"})
    return names


def group_of_file(name, names):
    """The format a test file belongs to, by its extension.

    Args:
        name: The file name.
        names: Extension-to-driver names, from ``format_names``.

    Returns:
        The driver name.
    """
    ext = name.rsplit(".", 1)[-1].lower() if "." in name else ""
    return names.get(ext, ext or "other")


# Suites: each runs its script and turns its output into cases.


def suite_summaries(ctx):
    """``terrio info`` and the pixels of every file of the test data, against GDAL."""
    s = Suite(
        "summaries",
        "Dataset summaries and pixels",
        "GDAL (`gdalinfo`, `ogrinfo`, Python bindings)",
        "Every raster and vector file of the test data: size, type, CRS, geotransform, nodata, band "
        "statistics, layers, fields, feature counts, ordered FIDs and extents as GDAL reports them (FIDs exact, other numbers within "
        "1e-6 relative, statistics within 1e-4), and every raster pixel exactly.",
    )
    _code, out, err = run([sys.executable, str(SCRIPTS / "compare_with_gdal.py"), "--pixels", "--fids", ctx.data], {"TERRIO_BIN": ctx.terrio})
    for line in out.splitlines():
        m = re.match(r"^(OK|DIFF|FAIL|SKIP)\s+([^:]+?)(?::\s*(.*))?$", line)
        if m:
            status = {"OK": IDENTICAL, "SKIP": NOT_COMPARED}.get(m[1], DIFFERS)
            s.cases.append(Case(group_of_file(m[2], ctx.names), m[2], status, m[3] or ""))
    if not any(case.status != NOT_COMPARED for case in s.cases):
        s.error = tail(err or out)
    return s


def suite_subdatasets(ctx):
    """netCDF groups, HDF5 and HDF4 datasets, subdataset by subdataset, against GDAL."""
    s = Suite(
        "subdatasets",
        "NetCDF, HDF5 and HDF4 subdatasets",
        "GDAL's netCDF, HDF5 and HDF4 drivers",
        "Every netCDF and HDF5 file of the test data (netCDF-4 groups, HDF5 products, GDAL's "
        "HDF-EOS5, complex, COSMO-SkyMed and netCDF geolocation test files, NASA HDF-EOS5 grids and "
        "swaths when fetched, HDF4 files such as MODIS granules placed in `hdf4`, the repository's `_Unsigned`, user-defined attribute and variable order fixtures): the subdataset list (names "
        "and descriptions) and, for HDF5 and HDF4, the metadata as GDAL reports them, then each "
        "subdataset's summary (geolocation arrays included) and every pixel. A documented difference "
        "from GDAL counts as not compared, with its reason.",
    )
    out, err = "", ""
    # The test data's directories, then the repository's fixtures.
    dirs = [(sub, os.path.join(ctx.data, sub)) for sub in ("", "gdal_hdf5", "gdal_netcdf", "hdfeos5", "hdf4")]
    dirs += [(sub, str(ROOT / "crates/terrio/tests/data" / sub)) for sub in ("netcdf_unsigned", "netcdf_int64_unsigned", "netcdf_user_defined", "netcdf_order")]
    for sub, d in dirs:
        if not os.path.isdir(d):
            continue
        code, o, e = run([sys.executable, str(SCRIPTS / "compare_with_gdal.py"), "--subdatasets", d], {"TERRIO_BIN": ctx.terrio})
        out += o
        err += e
        # It exits 1 on a difference; otherwise a nonzero exit is a failed run.
        if code and not re.search(r"^DIFF", o, re.M):
            s.error = tail(e or o)
        for line in o.splitlines():
            m = re.match(r"^(OK|DIFF|KNOWN)\s+(\S+) (.+?)(?::\s+(.*))?$", line)
            if m:
                name = m[2].lower()
                status = {"OK": IDENTICAL, "DIFF": DIFFERS, "KNOWN": NOT_COMPARED}[m[1]]
                group = "HDF-EOS5" if sub == "hdfeos5" else "HDF4" if sub == "hdf4" else "HDF5" if name.endswith((".h5", ".he5")) else "netCDF"
                label = f"{sub}/{m[2]}" if sub else m[2]
                s.cases.append(Case(group, f"{label} {m[3]}", status, m[4] or ""))
    if not s.cases:
        s.error = tail(err or out)
    return s


def suite_histograms(ctx):
    """``terrio info --hist`` against ``gdalinfo -hist``."""
    s = Suite(
        "histograms",
        "Band histograms",
        "`gdalinfo -hist`, `gdalinfo -json -hist`",
        "Rasters of every integer and floating-point type (GeoTIFF strips, tiles and overviews, "
        "statistics in the metadata, and formats read by scanline): the histogram lines of "
        "`gdalinfo -hist` byte for byte, the JSON histograms (with `min` and `max` as GDAL prints "
        "them), with `-stats`, and the histograms GDAL stored in the `.aux.xml` sidecar.",
    )
    _code, out, err = run([sys.executable, str(SCRIPTS / "compare_hist_with_gdal.py"), ctx.data, "--terrio", ctx.terrio, "--json"])
    try:
        results = json.loads(out)
    except json.JSONDecodeError:
        s.error = tail(err or out)
        return s
    for r in results:
        status = IDENTICAL if not r["differences"] else DIFFERS
        s.cases.append(Case(r["case"], r["file"], status, "; ".join(r["differences"])))
    return s


VECTOR_ROUNDTRIPS = [
    ("countries.geojson", ["geojson", "fgb", "gpkg", "shp", "parquet", "csv", "gml", "kml", "mif", "tab", "topojson"]),
    ("cables.geojson", ["fgb", "gpkg", "parquet", "shp"]),
    ("ne_places.parquet", ["geojson", "fgb", "gpkg", "csv", "kml"]),
    ("hike.gpx", ["gpx", "gpkg", "kml"]),
]


def suite_pyogrio_buffers(ctx):
    """Compare signed vector buffers with the installed Pyogrio/GDAL reference.

    Args:
        ctx: Conformance execution context.

    Returns:
        Suite: Exact dataframe comparisons, with unavailable reference drivers reported apart.
    """
    suite = Suite("pyogrio-buffers", "pyogrio signed buffers", "Pyogrio/GDAL",
                  "GeoPackage, FlatGeobuf and GeoParquet uploads: columns, values, dtypes, "
                  "point geometries and CRS match Pyogrio/GDAL. Warning text is not compared.")
    missing = missing_modules("terrio", "pytest", "geopandas", "pyogrio")
    if missing:
        suite.skipped = "needs " + ", ".join(missing)
        return suite
    import pyogrio
    if hasattr(pyogrio, "__terrio_version__"):
        suite.skipped = "needs the independent Pyogrio/GDAL reference, not Terrio's compatibility adapter"
        return suite
    suite.reference = f"GDAL {'.'.join(map(str, pyogrio.__gdal_version__))} via pyogrio {pyogrio.__version__}"
    with tempfile.TemporaryDirectory(prefix="terrio-buffer-conformance-") as directory:
        report = Path(directory) / "results.xml"
        code, out, err = run([sys.executable, "-m", "pytest", "-q",
                              str(ROOT / "python/tests/test_pyogrio_buffer_sources.py") + "::test_signed_buffers_match_gdal",
                              f"--junitxml={report}"])
        try:
            cases = list(ET.parse(report).getroot().iter("testcase"))
        except (OSError, ET.ParseError):
            suite.error = tail(err or out)
            return suite
    for case in cases:
        name = case.get("name", "buffer comparison")
        failure = case.find("failure")
        error = case.find("error")
        if error is not None:
            suite.error = tail(error.text or error.get("message", "pytest error"))
            return suite
        skipped = case.find("skipped")
        if failure is not None:
            status, detail = DIFFERS, tail(failure.text or failure.get("message", "comparison failed"))
        elif skipped is not None:
            status, detail = NOT_COMPARED, skipped.get("message", "reference unavailable")
        else:
            status, detail = IDENTICAL, "dataframe values, dtypes, point geometries and CRS match"
        suite.cases.append(Case("vector buffers", name, status, detail))
    if not cases or (code and not any(case.status == DIFFERS for case in suite.cases)):
        suite.error = tail(err or out)
    return suite


def vector_file_fid_cases(data):
    """Check file drivers outside the round-trip matrix and top-level summary inputs.

    Args:
        data: Directory containing the real-world conformance fixtures.

    Yields:
        Case recording each driver's ordered FID comparison or unavailable fixture.
    """
    missing = missing_modules("terrio", "pyarrow")
    if missing:
        yield Case("FIDs", "supplemental file FIDs", NOT_COMPARED, "needs " + ", ".join(missing))
        return

    import sqlite3
    from contextlib import closing

    from osgeo import gdal
    from compare_with_gdal import compare_vector_fids

    data = Path(data)
    paths = {
        "KMZ": data / "ne_places.kmz",
        "DXF": data / "cad/3dface.dxf",
        "DWG": data / "cad/Line.dwg",
        "MBTiles": data / "countries_mvt.mbtiles",
        "PMTiles": data / "countries_mvt.pmtiles",
    }
    with tempfile.TemporaryDirectory() as directory:
        places = data / "ne_places/ne_10m_populated_places_simple.shp"
        paths.update(GeoJSONSeq=Path(directory, "places.geojsonl"), XLSX=Path(directory, "places.xlsx"),
                     MVT=Path(directory, "countries.mvt"))
        for driver, path in paths.items():
            try:
                if driver in ("GeoJSONSeq", "XLSX") and places.is_file():
                    gdal.VectorTranslate(str(path), str(places), format=driver, options=["-limit", "2"]).Close()
                if driver == "MVT" and paths["MBTiles"].is_file():
                    with closing(sqlite3.connect(paths["MBTiles"])) as database:
                        tile = database.execute("SELECT tile_data FROM tiles WHERE zoom_level = 0").fetchone()
                    if tile:
                        path.write_bytes(tile[0])
                if not path.is_file():
                    yield Case(driver, f"{path.name} FIDs", NOT_COMPARED, "fixture unavailable")
                    continue
                differences = compare_vector_fids(str(path))
                yield Case(driver, f"{path.name} FIDs", DIFFERS if differences else IDENTICAL, "; ".join(differences))
            except Exception as error:
                yield Case(driver, f"{path.name} FIDs", DIFFERS, str(error))


def suite_vector_roundtrip(ctx):
    """Vector files converted by terrio into each format, read back by GDAL."""
    s = Suite(
        "vector-roundtrip",
        "Vector conversions",
        "GDAL reading terrio's output",
        "A file converted by `terrio convert` into each format, then read by GDAL: feature counts, "
        "fields, CRS, extent and a sample of geometries and attribute values must match what GDAL "
        "reads from the original, but for the differences GDAL's reading of `ogr2ogr`'s own "
        "conversion into that format has too (KML naming the `name` field `Name`, shapefiles "
        "truncating field names, MapInfo rounding coordinates to its grid, CSV files without a "
        "CRS). For every source and output, both readers must return exactly the same FIDs in each layer. "
        "Known differences: the countries MBTiles and PMTiles fixtures start at FID 0 in Terrio "
        "and at 32 and 8 respectively in GDAL; their archive FID mappings are reported as differences. "
        "The standalone MVT fixture's 176 FIDs match exactly.",
    )
    errors = []
    for src, exts in VECTOR_ROUNDTRIPS:
        if not os.path.exists(os.path.join(ctx.data, src)):
            continue
        _code, out, err = run(
            [sys.executable, str(SCRIPTS / "compare_with_gdal.py"), "--roundtrip", "--fids", ctx.data, src, *exts], {"TERRIO_BIN": ctx.terrio}
        )
        found = False
        for line in out.splitlines():
            skipped = re.match(r"^SKIP\s+ordered FIDs:\s*(.*)$", line)
            if skipped:
                s.cases.append(Case("FIDs", f"{src} ordered FIDs", NOT_COMPARED, skipped[1]))
                continue
            m = re.match(r"^(OK|DIFF|FAIL)\s+(\S+) -> (\S+?)(?::\s*(.*))?$", line)
            if m:
                found = True
                group = ctx.names.get(m[3], m[3])
                s.cases.append(Case(group, f"{m[2]} to {m[3]}", IDENTICAL if m[1] == "OK" else DIFFERS, m[4] or ""))
        if not found:
            errors.append(f"{src}: {tail(err or out, 5)}")
    s.error = "\n".join(errors) if not any(case.status != NOT_COMPARED for case in s.cases) else ""
    s.cases.extend(vector_file_fid_cases(ctx.data))
    return s


def suite_raster_roundtrip(ctx):
    """Every raster driver, on synthetic rasters: GDAL writes, terrio reads, and back."""
    s = Suite(
        "raster-roundtrip",
        "Raster drivers",
        "GDAL writing what terrio reads, and reading what terrio writes",
        "Synthetic rasters of every data type a format holds (several bands, NaN and finite nodata, "
        "geographic, projected and user-defined CRSs). Read: GDAL writes, terrio reads; write: "
        "terrio writes, GDAL reads. Pixels, type, CRS and nodata must match exactly, geotransforms "
        "within 1e-9.",
    )
    _code, out, err = run([sys.executable, str(SCRIPTS / "raster_roundtrip.py"), "-v"], {"TERRIO_BIN": ctx.terrio})
    failures = {}
    for line in out.splitlines():
        m = re.match(r"^  (\S+) (read|write) (.+?): (.*)$", line)
        if m:
            failures.setdefault((m[1], m[2]), []).append((m[3], m[4]))
    for line in out.splitlines():
        m = re.match(r"^(\S+)\s+(\d+/\d+|-)\s+(\d+/\d+|-)$", line)
        if not m:
            continue
        fmt = m[1]
        for kind, cell in (("read", m[2]), ("write", m[3])):
            if cell == "-":
                continue
            ok, total = map(int, cell.split("/"))
            failed = failures.get((fmt, kind), [])
            failed += [(f"raster {k + 1} of the failures", "") for k in range(len(failed), total - ok)]
            for name, detail in failed:
                s.cases.append(Case(f"{fmt} ({kind})", name, DIFFERS, detail))
            for k in range(ok):
                s.cases.append(Case(f"{fmt} ({kind})", f"raster {k + 1}", IDENTICAL))
    if not s.cases:
        s.error = tail(err or out)
    return s


def suite_windows(ctx):
    """Windowed and overview reads of the GeoTIFFs, JPEG 2000 files and raw-layout rasters, locally
    (and remote files with --remote)."""
    s = Suite(
        "windows",
        "Windowed and overview reads",
        "GDAL reading the same windows",
        "Windows of every GeoTIFF, JPEG 2000 file and raw-layout raster (SRTM HGT, EHdr, ENVI, SAGA, "
        "ERS, Idrisi, Surfer 6) of the test data, at full resolution and from each "
        "overview (JPEG 2000 resolution levels), read "
        "in place by `terrio convert --srcwin --overview`: pixels identical, geotransforms within "
        "1e-9." + (" Remote: the same on public Cloud Optimized GeoTIFFs over HTTP." if ctx.remote else ""),
    )
    modes = [("local", [ctx.data])] + ([("remote", [])] if ctx.remote else [])
    for mode, extra in modes:
        _code, out, err = run([sys.executable, str(SCRIPTS / "compare_windows_with_gdal.py"), mode, *extra], {"TERRIO_BIN": ctx.terrio})
        for line in out.splitlines():
            m = re.match(r"^(.+?): (full|ovr \d+)\s+(\(.*?\)): (.*)$", line)
            if m:
                level = "full resolution" if m[2] == "full" else "overviews"
                if m[1].endswith(".jp2") or "JPEG 2000" in m[1]:
                    fmt = "JPEG 2000"
                elif m[1].endswith((".tif", ".tiff")) or mode == "remote":
                    fmt = "GTiff"
                else:
                    fmt = "Raw layouts"
                group = f"{fmt} {mode}, {level}"
                ok = m[4].strip() == "ok"
                s.cases.append(Case(group, f"{m[1]} {m[2]} {m[3]}", IDENTICAL if ok else DIFFERS, "" if ok else m[4]))
                continue
            m = re.match(r"^(.+?): info (ok|DIFFERENT)", line)
            if m:
                ok = m[2] == "ok"
                fmt = "JPEG 2000" if "JPEG 2000" in m[1] else "GTiff"
                s.cases.append(Case(f"{fmt} {mode}, headers", m[1], IDENTICAL if ok else DIFFERS))
        if not s.cases:
            s.error = tail(err or out)
    if sys.platform == "win32":
        s.cases.append(Case("GTiff identity", "replacement NONE/DEFLATE", NOT_COMPARED,
                            "GDAL 3.13.3 Windows handles do not share delete access"))
    elif missing_modules("terrio", "pytest", "osgeo", "numpy"):
        s.cases.append(Case("GTiff identity", "replacement NONE/DEFLATE", NOT_COMPARED,
                            "needs current Python bindings, pytest, GDAL and NumPy"))
    else:
        code, out, err = run([sys.executable, "-m", "pytest", "-q",
                              str(ROOT / "python/tests/test_raster_file_identity.py")])
        s.cases.append(Case("GTiff identity", "replacement NONE/DEFLATE", IDENTICAL if code == 0 else DIFFERS,
                            "exact original/new pixels with GDAL block cache disabled" if code == 0 else tail(err or out)))
    return s


def classify_raster(r):
    """Classifies a raster comparison of the operation scripts' JSON output.

    Args:
        r: One result.

    Returns:
        A ``(status, detail)`` tuple.
    """
    if "error" in r:
        return DIFFERS, f"error: {r['error']}"
    if not r.get("same_size"):
        return DIFFERS, f"size differs (GDAL {r.get('size')})"
    same = [k for k in ("same_type", "same_crs", "same_nodata", "same_metadata") if r.get(k) is False]
    if same:
        return DIFFERS, ", ".join(k.replace("same_", "") + " differs" for k in same)
    extra_diffs = r.get("extra_diffs") or []
    if extra_diffs:
        return DIFFERS, "; ".join(extra_diffs)
    if r.get("same_georeferencing") is False and not r.get("accepted_georeferencing_difference"):
        return DIFFERS, "georeferencing differs"
    georeferencing_detail = r.get("accepted_georeferencing_difference") if r.get("same_georeferencing") is False else ""
    displacement = r.get("gt_diff_px")
    if displacement is not None:
        if not math.isfinite(displacement) or displacement < 0:
            return DIFFERS, "invalid geotransform displacement"
        if displacement:
            # Explicit flags carry the caller's tolerance; unannotated shifts are failures.
            if r.get("same_georeferencing") is True:
                georeferencing_detail = f"geotransform differs by {displacement:.3g} pixels (within suite tolerance)"
            elif not georeferencing_detail:
                return DIFFERS, "georeferencing differs"
    if r.get("valid_mismatch"):
        return DIFFERS, f"{r['valid_mismatch']} pixels valid in one output only"
    n = r.get("differing", 0)
    if n == 0:
        if georeferencing_detail:
            return TOLERANCE, georeferencing_detail
        return IDENTICAL, ""
    detail = f"{n} pixels differ ({100 * (1 - r['exact']):.4g} %)"
    if r.get("max_diff") == float("inf") or r.get("inf_diff"):
        detail += ", nodata (or NaN) in one output only"
    else:
        detail += f", max difference {r['max_diff']:.3g}"
    if r.get("within_tol") == 1.0:
        if georeferencing_detail:
            detail += f", {georeferencing_detail}"
        return TOLERANCE, detail
    return DIFFERS, detail


def suite_json_ops(ctx, key, script, title, reference, criteria, group_words, extra=(), warp_grid="GDAL", classify=None):
    """A suite of raster operations from a comparison script's JSON output.

    Args:
        ctx: The run's context.
        key: The suite's name.
        script: The script, in this directory.
        title: The report title.
        reference: What terrio is compared with.
        criteria: How cases are judged.
        group_words: How many words of a case's name name its operation.
        extra: Optional arguments passed to the comparison script.
        warp_grid: GDAL sampling for pixel references; None tests the unconfigured default.
        classify: How one result is classified, :func:`classify_raster` when None.

    Returns:
        The suite.
    """
    s = Suite(key, title, reference, criteria)
    # Each suite declares whether it checks reference pixels or stable grid consistency.
    _code, out, err = run(
        [sys.executable, str(SCRIPTS / script), ctx.data, "--terrio", ctx.terrio, "--json", *extra],
        {"TERRIO_WARP_GRID": warp_grid} if warp_grid is not None else None,
    )
    try:
        results = json.loads(out)
    except json.JSONDecodeError:
        s.error = tail(err or out)
        return s
    for r in results:
        status, detail = (classify or classify_raster)(r)
        words = r["name"].split()
        s.cases.append(Case(" ".join(words[:group_words]), r["name"], status, detail))
    return s


def suite_deflate(ctx):
    """Categorical compression bounds and exact independent TIFF decoding."""
    suite = Suite("deflate", "Categorical Deflate TIFFs", "GDAL TIFF decoder",
                  "Exact samples, masks, Byte type, nodata, affine and CRS. The three repeating-class fixtures must each fit in 8500 bytes; no compressed-byte equality is claimed. Includes a WorldCover crop when available.")
    missing = missing_modules("terrio", "numpy", "osgeo")
    if missing:
        suite.skipped = "needs " + ", ".join(missing)
        return suite
    code, out, err = run([sys.executable, str(SCRIPTS / "compare_deflate_with_gdal.py"), ctx.data, "--json"])
    try:
        rows = json.loads(out)
    except json.JSONDecodeError:
        suite.error = tail(err or out)
        return suite
    for row in rows:
        suite.cases.append(Case("Deflate", row["name"], IDENTICAL if row["status"] == "identical" else DIFFERS, row["detail"]))
    if len(rows) < 5 or code and not any(case.status == DIFFERS for case in suite.cases):
        suite.error = tail(err or out) or "incomplete Deflate comparisons"
    return suite


def suite_bigtiff(ctx):
    """GeoTIFF BIGTIFF creation options against GDAL's GTiff driver, at the sizes its choice changes."""
    suite = Suite("bigtiff", "BigTIFF creation options", "GDAL GTiff and COG drivers",
                  "Sparse empty images created by GDAL and by terrio create-raster with BIGTIFF=YES, NO, IF_NEEDED and "
                  "IF_SAFER on both sides of GDAL's 4.2 GB and 2 GB thresholds (padded tiles, strips, bands, compressed "
                  "or not): the same TIFF version or the same refusal, terrio's file read by GDAL; a Float32 raster "
                  "converted with every policy to GeoTIFF and COG, read back by GDAL sample for sample. Not compared: "
                  "the known difference of compressed rows written as they come (IF_NEEDED), a BigTIFF once they could "
                  "exceed 4 GiB.")
    missing = missing_modules("numpy", "osgeo")
    if missing:
        suite.skipped = "needs " + ", ".join(missing)
        return suite
    code, out, err = run([sys.executable, str(SCRIPTS / "compare_bigtiff_with_gdal.py"), "--terrio", ctx.terrio, "--json"])
    try:
        rows = json.loads(out)
    except json.JSONDecodeError:
        suite.error = tail(err or out)
        return suite
    statuses = {"identical": IDENTICAL, "not compared": NOT_COMPARED}
    for row in rows:
        suite.cases.append(Case("BIGTIFF", row["name"], statuses.get(row["status"], DIFFERS), row["detail"]))
    if len(rows) < 33 or (code and not any(case.status == DIFFERS for case in suite.cases)):
        suite.error = tail(err or out) or "incomplete BIGTIFF comparisons"
    return suite


def suite_supplied_overviews(ctx):
    """COG overviews supplied as arrays against GDAL's FORCE_USE_EXISTING copy of the same levels."""
    suite = Suite("supplied-overviews", "Supplied COG overviews", "GDAL COG driver, OVERVIEWS=FORCE_USE_EXISTING",
                  "Hand-written GeoTIFF overview bands at gdaladdo's ceil sizes, copied by GDAL and supplied as arrays to "
                  "terrio: level sizes exact; samples exact for DEFLATE, ZSTD and LZW; LERC levels within MAX_Z_ERROR plus "
                  "one Float32 spacing of the supplied values, as GDAL's are, with nodata exact (LERC encoders' bytes are "
                  "not compared); nodata and metadata items.")
    missing = missing_modules("terrio", "numpy", "osgeo")
    if missing:
        suite.skipped = "needs " + ", ".join(missing)
        return suite
    code, out, err = run([sys.executable, str(SCRIPTS / "compare_supplied_overviews_with_gdal.py"), "--json"])
    try:
        rows = json.loads(out)
    except json.JSONDecodeError:
        suite.error = tail(err or out)
        return suite
    statuses = {"identical": IDENTICAL, "within tolerance": TOLERANCE}
    for row in rows:
        suite.cases.append(Case("Supplied overviews", row["name"], statuses.get(row["status"], DIFFERS), row["detail"]))
    if len(rows) < 4 or code and not any(case.status == DIFFERS for case in suite.cases):
        suite.error = tail(err or out) or "incomplete supplied-overview comparisons"
    return suite


def suite_cog_copy_overviews(ctx):
    """A COG written from a GeoTIFF with overviews against GDAL's COG driver, which copies them."""
    suite = Suite("cog-copy-overviews", "COG copies of source overviews", "GDAL COG driver, OVERVIEWS=AUTO",
                  "GeoTIFFs built by GDAL with overviews at gdaladdo's sizes (including factors 3 and 9, more levels than a COG "
                  "computes, masks and an external .ovr), converted by GDAL and by terrio (convert and Raster.write): level "
                  "sizes, every sample, masks, nodata, georeferencing, metadata and the recorded overview resampling exact, with "
                  "OVERVIEW_COUNT and OVERVIEWS=FORCE_USE_EXISTING, IGNORE_EXISTING and NONE. Resized, windowed and retyped "
                  "translations copy the virtual overviews of GDAL's VRT: level sizes and every sample exact, except a size within a pixel of a source overview's, whose first copied level differs in its samples "
                  "(GDAL stretches the VRT's window by half a pixel).")
    missing = missing_modules("terrio", "numpy", "osgeo")
    if missing:
        suite.skipped = "needs " + ", ".join(missing)
        return suite
    code, out, err = run([sys.executable, str(SCRIPTS / "compare_cog_copy_overviews_with_gdal.py"), "--terrio", ctx.terrio, "--json"])
    try:
        rows = json.loads(out)
    except json.JSONDecodeError:
        suite.error = tail(err or out)
        return suite
    for row in rows:
        suite.cases.append(Case("COG copy", row["name"], IDENTICAL if row["status"] == "identical" else DIFFERS, row["detail"]))
    if len(rows) < 26 or code and not any(case.status == DIFFERS for case in suite.cases):
        suite.error = tail(err or out) or "incomplete COG overview-copy comparisons"
    return suite


def suite_shapefile_archives(ctx):
    """Filesystem-free Shapefile ZIPs cross-read with GDAL on real public geometry."""
    suite = Suite("shapefile-archives", "Shapefile ZIP archives", "GDAL/OGR",
                  "16 Natural Earth places, Las Vegas roads and Tennessee counties each; "
                  "normalized geometry coordinates exactly (including the single-part polygon wrapper), "
                  "scalar attributes/nulls and EPSG:4326; Z without invented M and asterisk text.")
    missing = missing_modules("terrio", "osgeo", "shapely")
    if missing:
        suite.skipped = "needs the Python modules " + ", ".join(missing)
        return suite
    code, out, err = run([sys.executable, str(SCRIPTS / "compare_shapefile_archives.py"), ctx.data, "--json"])
    try:
        results = json.loads(out)
    except json.JSONDecodeError:
        suite.error = tail(err or out)
        return suite
    for result in results:
        suite.cases.append(Case("Shapefile ZIP", result["name"], result["status"], result["detail"]))
    if code and not any(case.status == DIFFERS for case in suite.cases):
        suite.error = tail(err or out) or f"exit {code}"
    return suite


def suite_vector_byte_packaging(ctx):
    """Cross-read GML documents and explicit MapInfo byte archives with GDAL.

    Args:
        ctx: Conformance run context.

    Returns:
        Suite: Document/archive and MIF header comparisons.
    """
    suite = Suite("vector-byte-packaging", "Vector byte packaging", "GDAL/OGR",
                  "16 Natural Earth populated places; feature count, scalar attributes, archive members and CRS exact; coordinates within 1e-6 degrees for MapInfo's grid. "
                  "Explicit MIF driver identification refuses wrong-format bytes and retains valid empty schemas.")
    missing = missing_modules("terrio", "osgeo")
    if missing:
        suite.skipped = "needs the Python modules " + ", ".join(missing)
        return suite
    if not os.path.exists(os.path.join(ctx.data, "ne_places/ne_10m_populated_places_simple.shp")):
        suite.skipped = "needs the Natural Earth populated places fixture"
        return suite
    code, out, err = run([sys.executable, str(SCRIPTS / "compare_vector_byte_packaging.py"), ctx.data, "--json"])
    try:
        results = json.loads(out)
    except json.JSONDecodeError:
        suite.error = tail(err or out)
        return suite
    for result in results:
        status = {"identical": IDENTICAL, "within tolerance": TOLERANCE,
                  "not compared": NOT_COMPARED}.get(result["status"], DIFFERS)
        suite.cases.append(Case("Vector bytes", result["name"], status, result["detail"]))
    expected = ["places.gml", "places.mif.zip", "places.tab.zip", "MIF header recognition"]
    if sorted(result["name"] for result in results) != sorted(expected):
        suite.error = "incomplete vector byte packaging comparisons"
    elif code and not any(case.status == DIFFERS for case in suite.cases):
        suite.error = tail(err or out) or f"exit {code}"
    return suite


def suite_indexes(ctx):
    """Footprint catalogs and GTI virtual mosaics against GDAL 3.13."""
    suite = Suite("indexes", "Raster/vector indexes and GTI creation", "GDAL 3.13.3",
                  "Real COG/DEM and vector catalogs: schema, CRS and text/integer fields exact; "
                  "vertices within 1e-8 index CRS units, real fields within 1e-12 relative/absolute; GTI band metadata and shared-window pixels exact. Default GPKG rounding can add one border pixel; affines within 1e-12. Explicit-grid dimensions exact.")
    missing = missing_modules("osgeo", "numpy")
    if missing or shutil.which("gdal") is None:
        suite.skipped = "needs GDAL 3.13 commands/bindings and NumPy"
        return suite
    from osgeo import gdal

    if int(gdal.VersionInfo("VERSION_NUM")) < 3130000:
        suite.skipped = "needs GDAL >= 3.13 for unified index commands"
        return suite
    code, out, err = run([sys.executable, str(SCRIPTS / "compare_indexes_with_gdal.py"), ctx.data,
                          "--terrio", ctx.terrio, "--json"])
    try:
        results = json.loads(out)
    except json.JSONDecodeError:
        suite.error = tail(err or out) or f"comparison exited {code} without valid JSON"
        return suite
    for result in results:
        status = {"identical": IDENTICAL, "tolerance": TOLERANCE, "not compared": NOT_COMPARED}.get(result["status"], DIFFERS)
        suite.cases.append(Case("dataset indexes", result["name"], status, result["detail"]))
    if not results or (code and not any(case.status == DIFFERS for case in suite.cases)):
        suite.error = tail(err or out) or f"comparison exited {code} without complete results"
    return suite


def suite_raster_manage(ctx):
    """Raster management, cross-read and compared by GDAL."""
    suite = Suite("raster-manage", "Raster management", "GDAL 3.13.3",
                  "Creation types/bands, metadata escaping, nodata, internal overview add/delete and external "
                  "overview add/delete beside read-only GeoTIFFs (left unchanged), "
                  "two-band average overviews of an odd size (non-integer ratios), internal and external "
                  "(band-separate .ovr), "
                  "complex (CInt16, CInt32, CFloat32, CFloat64) average and nearest overviews, internal and "
                  "external, exact; real and complex height-only levels check cascade scheduling, "
                  "exact Landsat Byte/UInt16/Float32 mode on uneven levels, "
                  "internal mask overviews added, refreshed (whole and over an extent) and added again over "
                  "gdaladdo's, external average overviews of masked rasters in several compressed levels and "
                  "rebuilt over levels the .ovr had (levels compared by size, as GDAL appends them), "
                  "and real DEM subset updates: masks, mask blocks, type, nodata, CRS and "
                  "geotransform exact; "
                  "pixel values exact or within 2e-7 relative and 1e-6 absolute tolerance. "
                  "EHdr external overview round trips with exact nodata and a 4e-6 Float32 value tolerance; "
                  "non-GeoTIFF external overviews across VRT, PNG, JPEG, JP2, Imagine and ENVI with exact "
                  "integer samples and masks and a 1e-4 Float32 absolute tolerance.")
    missing = missing_modules("osgeo", "numpy")
    if missing:
        suite.skipped = "needs the Python modules " + ", ".join(missing)
        return suite
    tools = [t for t in ("gdal_create", "gdaladdo", "gdal_edit.py", "gdal") if shutil.which(t) is None]
    if tools:
        suite.skipped = "needs the GDAL commands " + ", ".join(tools) + " (gdal raster update: 3.12 or later)"
        return suite
    code, out, err = run([sys.executable, str(SCRIPTS / "compare_raster_manage_with_gdal.py"), ctx.data,
                          "--terrio", ctx.terrio, "--json"])
    try:
        results = json.loads(out)
    except json.JSONDecodeError:
        suite.error = tail(err or out) or f"comparison exited {code} without valid JSON"
        return suite
    for result in results:
        status = {"identical": IDENTICAL, "tolerance": TOLERANCE}.get(result["status"], DIFFERS)
        suite.cases.append(Case("raster management", result["name"], status, result["detail"]))
    if not results or (code and not any(case.status == DIFFERS for case in suite.cases)):
        suite.error = tail(err or out) or f"comparison exited {code} without complete results"
    if all(shutil.which(t) for t in ("cargo", "gdaladdo", "gdalinfo", "gdal_translate")):
        code, out, err = run(["cargo", "test", "--release", "-p", "terrio", "--test", "ehdr_overviews", "--", "--ignored"])
        suite.cases.append(Case("raster management", "EHdr external overview round trips", TOLERANCE if code == 0 else DIFFERS,
                                "Exact dimensions, data types, nodata, validity and integer samples; Float32 absolute tolerance 4e-6"
                                if code == 0 else tail(out or err)))
        code, out, err = run([
            "cargo", "test", "--release", "-p", "terrio", "--test", "external_overviews",
            "gdal_parity_for_external_overviews_across_formats", "--", "--ignored", "--exact",
        ])
        suite.cases.append(Case("raster management", "Non-GeoTIFF external overviews across formats", TOLERANCE if code == 0 else DIFFERS,
                                "Exact dimensions, band counts, masks and integer samples across VRT, PNG, JPEG, JP2, Imagine and ENVI; Float32 absolute tolerance 1e-4"
                                if code == 0 else tail(out or err)))
        # The reference needs GDAL's GTiff JPEG XL codec and its JP2OpenJPEG driver, probed with the
        # gdalinfo the tests run (TERRIO_GDAL_BIN, else PATH).
        gdal_bin = os.environ.get("TERRIO_GDAL_BIN", "")
        gdalinfo = os.path.join(gdal_bin, "gdalinfo") if gdal_bin else "gdalinfo"
        if shutil.which(gdalinfo):
            gtiff_code, gtiff_info, gtiff_err = run([gdalinfo, "--format", "GTiff"])
            formats_code, formats, formats_err = run([gdalinfo, "--formats"])
        else:
            gtiff_code, gtiff_info, gtiff_err = 127, "", f"{gdalinfo} not found\n"
            formats_code, formats, formats_err = 127, "", ""
        probe_failed = gtiff_code != 0 or formats_code != 0
        missing = [name for name, found in (("GTiff JPEG XL compression", "JXL" in gtiff_info),
                                            ("the JP2OpenJPEG driver", "JP2OpenJPEG" in formats)) if not found]
        if probe_failed:
            suite.cases.append(Case("raster management", "Interleaved JPEG and JPEG XL overviews of JPEG 2000", NOT_COMPARED,
                                    "gdalinfo could not list GDAL's codecs: " + tail(gtiff_err + formats_err)))
        elif missing:
            suite.cases.append(Case("raster management", "Interleaved JPEG and JPEG XL overviews of JPEG 2000", NOT_COMPARED,
                                    "GDAL lacks " + " and ".join(missing)))
        else:
            # The test runs the interpreter whose osgeo and numpy the suite checked.
            code, out, err = run([
                "cargo", "test", "--release", "-p", "terrio", "--test", "external_overviews",
                "gdal_parity_for_interleaved_jpeg_and_jpeg_xl_overviews_of_jpeg_2000", "--", "--ignored", "--exact",
            ], env={"TERRIO_PYTHON": sys.executable})
            suite.cases.append(Case("raster management", "Interleaved JPEG and JPEG XL overviews of JPEG 2000",
                                    TOLERANCE if code == 0 else DIFFERS,
                                    "2-, 4- and 5-band JP2 .ovr against gdaladdo -ro: pixel-interleaved, the codec asked for (JPEG XL as 50002, GDAL 52546), "
                                    "same photometric and extra samples; JPEG XL levels identical; JPEG mean absolute error against "
                                    "the exact levels at most 0.25 above GDAL's (5-band JPEG: GDAL fails, Terrio band-separate)"
                                    if code == 0 else tail(out + err)))
        # GDAL reading Terrio's interleaved JPEG and JPEG XL GeoTIFF tiles needs only its GTiff codecs.
        if probe_failed:
            suite.cases.append(Case("raster management", "GDAL reads interleaved JPEG and JPEG XL GeoTIFF tiles", NOT_COMPARED,
                                    "gdalinfo could not list GDAL's codecs: " + tail(gtiff_err + formats_err)))
        elif "JXL" not in gtiff_info:
            suite.cases.append(Case("raster management", "GDAL reads interleaved JPEG and JPEG XL GeoTIFF tiles", NOT_COMPARED,
                                    "GDAL lacks GTiff JPEG XL compression"))
        else:
            code, out, err = run([
                "cargo", "test", "--release", "-p", "terrio", "--lib",
                "drivers::gtiff_write::tests::gdal_reads_interleaved_jpeg_and_jpeg_xl_tiles_of_two_bands_or_more",
                "--", "--ignored", "--exact",
            ], env={"TERRIO_PYTHON": sys.executable})
            suite.cases.append(Case("raster management", "GDAL reads interleaved JPEG and JPEG XL GeoTIFF tiles",
                                    IDENTICAL if code == 0 else DIFFERS,
                                    "2- to 5-band Byte and UInt16 JPEG XL and 2- and 4-band JPEG tiles: GDAL reports INTERLEAVE=PIXEL "
                                    "and reads the samples Terrio decodes"
                                    if code == 0 else tail(out + err)))
        # The comparison also builds VRTs with gdalbuildvrt and fixtures with osgeo and numpy (checked
        # for the whole suite above): it runs the GDAL tools from TERRIO_GDAL_BIN (else PATH) and,
        # given here, this interpreter.
        if shutil.which(os.path.join(gdal_bin, "gdalbuildvrt") if gdal_bin else "gdalbuildvrt"):
            code, out, err = run([
                "cargo", "test", "--release", "-p", "terrio", "--test", "external_overviews",
                "gdal_parity_for_partial_external_refreshes_of_vrt_and_png", "--", "--ignored", "--exact", "--nocapture",
            ], env={"TERRIO_PYTHON": sys.executable})
            # The test prints a `PARITY OK: <ovr> <method> ...` line for each source and method that
            # agrees, so each method's case stands on its own lines (a failure stops the test).
            agreed = re.findall(r"PARITY OK: \S+\s+(\w+) partial refresh", out + err)
            reference = ("VRT and PNG .ovr refreshed over an extent after the source changed, against gdaladdo "
                         "--partial-refresh-from-projwin (GDAL refuses it under -ro; the PNG's reference is a VRT over it)")
            suite.cases.append(Case("raster management", "Partial external refreshes of VRT and PNG (average)",
                                    IDENTICAL if agreed.count("average") == 2 else DIFFERS,
                                    f"{reference}: both levels identical, every band"
                                    if agreed.count("average") == 2 else tail(out + err)))
            # Only the first nearest level is compared, so the case names it.
            suite.cases.append(Case("raster management", "Partial external refreshes of VRT and PNG (nearest, first level)",
                                    IDENTICAL if agreed.count("nearest") == 2 else DIFFERS,
                                    f"{reference}: first level identical; the second level is not compared, as GDAL's differs over "
                                    "the extent from its own whole refresh (also for GeoTIFF), while Terrio's equals its whole refresh"
                                    if agreed.count("nearest") == 2 else tail(out + err)))
        else:
            for method in ("average", "nearest, first level"):
                suite.cases.append(Case("raster management", f"Partial external refreshes of VRT and PNG ({method})", NOT_COMPARED,
                                        "Needs gdalbuildvrt"))
    else:
        suite.cases.append(Case("raster management", "EHdr external overview round trips", NOT_COMPARED,
                                "Needs cargo, gdaladdo, gdalinfo and gdal_translate"))
        suite.cases.append(Case("raster management", "Non-GeoTIFF external overviews across formats", NOT_COMPARED,
                                "Needs cargo, gdaladdo, gdalinfo and gdal_translate"))
        suite.cases.append(Case("raster management", "Interleaved JPEG and JPEG XL overviews of JPEG 2000", NOT_COMPARED,
                                "Needs cargo, gdaladdo, gdalinfo and gdal_translate"))
        suite.cases.append(Case("raster management", "GDAL reads interleaved JPEG and JPEG XL GeoTIFF tiles", NOT_COMPARED,
                                "Needs cargo, gdaladdo, gdalinfo and gdal_translate"))
        for method in ("average", "nearest, first level"):
            suite.cases.append(Case("raster management", f"Partial external refreshes of VRT and PNG ({method})", NOT_COMPARED,
                                    "Needs cargo, gdaladdo, gdalbuildvrt and GDAL Python bindings"))
    return suite


def suite_vsi(ctx):
    """File management (list, copy, sync, move, delete) against gdal vsi on real files."""
    suite = Suite("vsi", "File management (vsi)", "GDAL gdal vsi",
                  "Recursive long listings of the test data, real zip archives, a Zarr store and tar archives of it; "
                  "trees copied, extracted and synchronized by both tools; uploads, listings, server-side copies, "
                  "re-syncs and bounded deletions on a local S3-compatible server; with --remote, public S3, GCS, "
                  "Azure (SAS) and HTTP index listings and a remote zip archive. Names, types and file sizes exactly, "
                  "dates to the second, copied bytes by SHA-256.")
    if shutil.which("gdal") is None:
        suite.skipped = "needs GDAL's gdal command (3.12 or later)"
        return suite
    cmd = [sys.executable, str(SCRIPTS / "compare_vsi_with_gdal.py"), ctx.data, "--terrio", ctx.terrio, "--json"]
    if ctx.remote:
        cmd.append("--remote")
    code, out, err = run(cmd)
    try:
        results = json.loads(out)
    except json.JSONDecodeError:
        suite.error = tail(err or out) or f"comparison exited {code} without valid JSON"
        return suite
    for result in results:
        suite.cases.append(Case("vsi", result["name"], result["status"], result["detail"]))
    if code and not any(case.status == DIFFERS for case in suite.cases):
        suite.error = tail(err or out) or f"exit {code}"
    return suite


def suite_shapefile_deleted(ctx):
    """Deleted DBF slots, physical FIDs and live-feature paging against OGR."""
    suite = Suite("shapefile-deleted", "Shapefile deleted records", "GDAL/OGR 3.13.3",
                  "90 generated-file cases: whole/streamed reads, FIDs, exact scalar attributes/nulls and ISO WKB; "
                  "live-feature skip/max with and without SHX, including null geometry.")
    if missing_modules("osgeo"):
        suite.skipped = "needs GDAL Python bindings"
        return suite
    probe = Path(ctx.terrio).parent / "examples" / ("shapefile_rows.exe" if os.name == "nt" else "shapefile_rows")
    if not probe.is_file():
        suite.error = "needs cargo build -p terrio --example shapefile_rows in the CLI's build profile"
        return suite
    code, out, err = run([sys.executable, str(SCRIPTS / "compare_shapefile_deleted.py"), "--probe", str(probe), "--json"])
    try:
        results = json.loads(out)
    except json.JSONDecodeError:
        suite.error = tail(err or out)
        return suite
    for result in results:
        suite.cases.append(Case("Shapefile deleted records", result["name"], result["status"], result["detail"]))
    if code and not any(case.status == DIFFERS for case in suite.cases):
        suite.error = tail(err or out) or f"exit {code}"
    return suite


def suite_shapefile_rings(ctx):
    """Self-touching Shapefile polygon rings, split as GDAL 3.13 does (#308)."""
    suite = Suite("shapefile-rings", "Shapefile self-touching rings", "GDAL/OGR (3.13.1 reading frozen for GDAL 3.12)",
                  "18 synthetic records written by OGR, read by OGR and converted by terrio to GeoPackage. "
                  "Identical: the same ISO WKB bytes. Within tolerance: equal under GEOS and both valid, with rings "
                  "in another direction or from another start. GDAL 3.12 keeps these rings as stored; with it, "
                  "terrio is compared with GDAL 3.13.1's reading, frozen in the script. With GDAL 3.13 or later, "
                  "each record is also read with the DEFAULT, CCW_INNER_JUST_AFTER_CW_OUTER and SKIP methods of "
                  "OGR_ORGANIZE_POLYGONS; known differences are reported as not compared.")
    if missing_modules("osgeo"):
        suite.skipped = "needs GDAL Python bindings"
        return suite
    code, out, err = run([sys.executable, str(SCRIPTS / "compare_shapefile_rings_with_gdal.py"), "--terrio", ctx.terrio, "--json"])
    try:
        results = json.loads(out)
    except json.JSONDecodeError:
        suite.error = tail(err or out)
        return suite
    for result in results:
        suite.cases.append(Case("Shapefile rings", result["name"], result["status"], result["detail"]))
    if code and not any(case.status == DIFFERS for case in suite.cases):
        suite.error = tail(err or out) or f"exit {code}"
    return suite


def suite_shapefile_multipatch(ctx):
    """Compare Shapefile MultiPatch (shape type 31) decoding against live GDAL/OGR (#1619)."""
    suite = Suite(
        "shapefile-multipatch",
        "Shapefile MultiPatch records",
        "GDAL/OGR",
        "OGR-authored MultiPatch shapefiles (3D PolyhedralSurface with vertical wall hole and TIN "
        "TriangleStrip) plus generated records covering all 6 ESRI part types and unknown part skipping: "
        "exact 3D MultiPolygon rings and XYZ coordinates against GDAL/OGR ForceToMultiPolygon "
        "(unordered polygon set for mixed ring + triangle records, where GDAL places TINs before rings).",
    )
    missing = missing_modules("terrio", "pytest", "osgeo")
    if missing:
        suite.skipped = "needs the Python modules " + ", ".join(missing)
        return suite
    code, version, _ = run([sys.executable, "-c", "from osgeo import gdal; print(gdal.VersionInfo('RELEASE_NAME'))"])
    if code == 0 and version.strip():
        suite.reference = f"GDAL {version.strip()} (ESRI Shapefile driver)"
    complete, detail = _pytest_module_conformance(
        ctx, "test_shapefile_multipatch.py", selection="gdal", expected_count=2
    )
    suite.cases.append(Case("Shapefile MultiPatch", "OGR-authored and part-type parity", IDENTICAL if complete else DIFFERS, detail))
    return suite


def suite_citygml(ctx):
    """CityGML is checked against schemas and source coordinates, not GDAL's subset."""
    suite = Suite("citygml", "CityGML reader", "OGC CityGML 2.0/3.0 encoding schemas and source XML",
                  "Real citygml4j 2.0/3.0 building examples, validated with published XSDs cached "
                  "offline; exact XYZ, holes, owner/type, LoD, thematic class and source scalar "
                  "attributes across CLI, Python path/bytes and optional Node/WASM. Compound "
                  "CRS is checked. Synthetic tests cover implicit geometry and invalid links. "
                  "GDAL 3.13.3 is informational only.")
    missing = missing_modules("terrio", "lxml")
    if missing:
        suite.skipped = "needs the Python modules " + ", ".join(missing)
        return suite
    root = Path(ctx.data) / "citymodels"
    if not all((root / name).is_file() for name in ("lod3_building_v2.gml", "lod2_buildings_v3.gml")) or not (root / "gml-schemas").is_dir():
        suite.skipped = "prepare fixtures and schemas with scripts/compare_citygml.py DATA --fetch"
        return suite
    command = [sys.executable, str(SCRIPTS / "compare_citygml.py"), ctx.data, "--terrio", ctx.terrio, "--json"]
    node = ROOT / "js/pkg-node/terrio.js"
    if node_exports_available(node, ["open"]):
        command += ["--node-package", str(node)]
    code, out, err = run(command)
    try:
        results = json.loads(out)
    except json.JSONDecodeError:
        suite.error = tail(err or out)
        return suite
    for result in results:
        suite.cases.append(Case("city models", result["name"], result["status"], result["detail"]))
    if code or not results:
        suite.error = tail(err or out) or "no comparison results"
    return suite


def suite_cityjson(ctx):
    """CityJSON's specification is authoritative; GDAL has no CityJSON driver."""
    suite = Suite(
        "cityjson", "CityJSON reader", "CityJSON 1.1/2.0 specifications and published JSON Schemas",
        "Real Den Haag, Delft and Rotterdam models validated with published schemas; CLI and "
        "Python path/bytes reads compared against an independent boundary/coordinate traversal. "
        "Exact XYZ (including vertical faces), holes, primitive counts, object identity/type, "
        "LoD, parents, attributes, semantics text and CRS. This is a flat vector view, not a "
        "lossless city-model round trip. GDAL 3.13.3 has no CityJSON driver.",
    )
    missing = missing_modules("terrio", "jsonschema", "referencing")
    if missing:
        suite.skipped = "needs the Python modules " + ", ".join(missing)
        return suite
    root = Path(ctx.data) / "citymodels"
    required = [root / name for name in ("DH_01_subs.city.json", "delft.json", "rotterdam_subset.json")]
    required += [root / "schemas" / version / "cityjson.schema.json" for version in ("1.1.3", "2.0.2")]
    required.append(root / "schemas/2.0.2/cityobjects.schema.json")
    if any(not p.is_file() for p in required):
        suite.skipped = "prepare fixtures/schemas with scripts/compare_cityjson.py DATA --fetch"
        return suite
    command = [sys.executable, str(SCRIPTS / "compare_cityjson.py"), ctx.data, "--terrio", ctx.terrio, "--json"]
    node = ROOT / "js/pkg-node/terrio.js"
    if node_exports_available(node, ["open"]):
        command += ["--node-package", str(node)]
    code, out, err = run(command)
    try:
        results = json.loads(out)
    except json.JSONDecodeError:
        suite.error = tail(err or out)
        return suite
    for result in results:
        suite.cases.append(Case("city models", result["name"], result["status"], result["detail"]))
    if code or not results:
        suite.error = tail(err or out) or "no comparison results"
    return suite


def suite_cityjson_write(ctx):
    """Both writer versions are checked against schemas and the shared reader-reference XYZ traversal."""
    suite = Suite("cityjson-write", "CityJSON writer", "CityJSON 1.1/2.0 specifications and published JSON Schemas",
                  "Real Den Haag, Delft and Rotterdam sources (plus cached 3DBAG pages) and a schema-derived core-type sample written "
                  "as 1.1 and 2.0 through CLI, Python paths/bytes and optional Node/WASM. "
                  "GenericCityObject sources must reject 1.1; a labelled compatible subset is also checked. "
                  "Schemas, primitive structure, identity/type, parents, attributes, LoD, face "
                  "classification and CRS are checked. XYZ tolerance: half an output quantization "
                  "step plus four floating-point ULPs; constant axes use ULPs only. "
                  "Solid topology, semantic hierarchy and appearance are outside the flat model.")
    missing = missing_modules("terrio", "jsonschema", "referencing")
    if missing:
        suite.skipped = "needs the Python modules " + ", ".join(missing)
        return suite
    root = Path(ctx.data) / "citymodels"
    required = [root / name for name in ("DH_01_subs.city.json", "delft.json", "rotterdam_subset.json")]
    required += [root / "schemas" / version / "cityjson.schema.json" for version in ("1.1.3", "2.0.2")]
    required.append(root / "schemas/2.0.2/cityobjects.schema.json")
    if any(not path.is_file() for path in required):
        suite.skipped = "prepare fixtures/schemas with scripts/compare_cityjson.py DATA --fetch"
        return suite
    command = [sys.executable, str(SCRIPTS / "compare_cityjson_writer.py"), ctx.data, "--terrio", ctx.terrio, "--json"]
    node = ROOT / "js/pkg-node/terrio.js"
    if node_cityjson_writer_available(node):
        command += ["--node-package", str(node)]
    code, out, err = run(command)
    try:
        results = json.loads(out)
    except json.JSONDecodeError:
        suite.error = tail(err or out)
        return suite
    for result in results:
        suite.cases.append(Case("city models", result["name"], result["status"], result["detail"]))
    if code or not results:
        suite.error = tail(err or out) or "no comparison results"
    return suite


def suite_citygml_write(ctx):
    """Published native XML schemas and an independent primitive/metadata traversal."""
    suite = Suite("citygml-write", "CityGML writer", "OGC CityGML 2.0/3.0 schemas and published CityJSON source models",
                  "Both native versions through CLI, Python paths/bytes and optional Node/WASM. "
                  "Native XML coordinates, holes, object types, owning hierarchy, integer LoD and CRS "
                  "are checked independently of Terrio's reader; standard generic annotations retain "
                  "typed flat attributes, original IDs/types, fractional LoD and per-face properties. "
                  "Includes published CityGML models, Den Haag/Delft/Rotterdam, cached 3DBAG pages "
                  "all 33 schema-derived CityJSON core classes for CityGML 3.0, per-patch TIN fields "
                  "and both explicit 2.0 building LoD 0 property choices. Exact XYZ; no quantization. "
                  "This does not reconstruct source solids, appearance or semantic tables.")
    missing = missing_modules("terrio", "lxml", "pyproj")
    if missing:
        suite.skipped = "needs the Python modules " + ", ".join(missing)
        return suite
    root = Path(ctx.data) / "citymodels"
    required = [root/name for name in ("lod3_building_v2.gml", "lod2_buildings_v3.gml", "DH_01_subs.city.json", "delft.json", "rotterdam_subset.json")]
    required += [root/"gml-schemas", root/"schemas/2.0.2/cityobjects.schema.json"]
    if any(not path.exists() for path in required):
        suite.skipped = "prepare CityGML and CityJSON fixtures/schemas with their comparison scripts' --fetch options"
        return suite
    command = [sys.executable, str(SCRIPTS/"compare_citygml_writer.py"), ctx.data, "--terrio", ctx.terrio, "--json"]
    node = ROOT/"js/pkg-node/terrio.js"
    if node_citygml_writer_available(node):
        command += ["--node-package",str(node)]
    code,out,err = run(command)
    try:
        results = json.loads(out)
    except json.JSONDecodeError:
        suite.error = tail(err or out)
        return suite
    for result in results:
        suite.cases.append(Case("city models",result["name"],result["status"],result["detail"]))
    if code or not results:
        suite.error = tail(err or out) or "no comparison results"
    return suite


def suite_cad(ctx):
    """CAD geometry interchange against public GDAL drawings and real OSM roads."""
    suite = Suite(
        "cad", "DWG and DXF", "GDAL DXF and libopencad CAD drivers",
        "Feature counts, geometry types, layer names and drawing coordinates. Linear geometry: "
        "1e-8; curves: Hausdorff distance 0.001 times geometry diagonal and relative length/area "
        "0.002. Z bounds checked separately. Independent R2000 DWG reference coordinates were "
        "checked with libopencad; generated DWG is cross-read via DXF. GDAL uses unmerged "
        "blocks and a UTF-8 override for the mislabeled Russian hatch fixture.",
    )
    missing = missing_modules("osgeo", "numpy", "shapely")
    if missing:
        suite.skipped = "needs the Python modules " + ", ".join(missing)
        return suite
    required = [Path(ctx.data) / "las_vegas_roads.geojson"] + [
        Path(ctx.data) / "cad" / name
        for name in (
            "3dface.dxf", "LWPOLYLINE-OCS.dxf", "circle.dxf", "closed_polyline_with_bulge.dxf",
            "solid-vertex-ordering.dxf", "hatch_as_multipolygon.dxf", "bin_dxf_r2000.dxf",
            "block-basepoint.dxf", "Line.dwg", "Point.dwg",
        )
    ]
    if any(not path.is_file() for path in required):
        suite.skipped = "needs CAD fixtures and Las Vegas roads (scripts/fetch_test_data.sh)"
        return suite
    code, out, err = run([
        sys.executable, str(SCRIPTS / "compare_cad_with_gdal.py"), ctx.data,
        "--terrio", ctx.terrio, "--json",
    ])
    try:
        results = json.loads(out)
    except json.JSONDecodeError:
        suite.error = tail(err or out)
        return suite
    for result in results:
        suite.cases.append(Case(result["name"].split()[0], result["name"], result["status"], result["detail"]))
    if code and not any(r["status"] == DIFFERS for r in results):
        suite.error = tail(err or out)
    return suite


def suite_ops(ctx):
    """translate, warp and mosaic against gdal_translate, gdalwarp, gdalbuildvrt and gdal_merge."""
    suite = suite_json_ops(
        ctx,
        "ops",
        "compare_ops_with_gdal.py",
        "Raster operations",
        "`gdal_translate`, `gdalwarp`, `gdalbuildvrt`, `gdal_merge.py`",
        "The outputs of the same command lines on real files: size, type, CRS and geotransform must "
        "match, then pixels are compared. Identical: every pixel equal. Within tolerance: every "
        "pixel within the case's tolerance (1e-2 for interpolating resamplings). Known average/RMS "
        "footprint-edge weighting differences (#703) remain reported as differences: no pixels "
        "are excluded and the tolerances are unchanged.",
        1,
    )

    edge_weight_cases = {
        "warp DEM NAD83->UTM average",
        "warp DEM NAD83->UTM rms",
        "warp DEM ->3857 tr 100 tap average (-ovr NONE)",
    }
    for case in suite.cases:
        if case.name in edge_weight_cases and case.status == DIFFERS and " pixels differ (" in case.detail:
            case.detail += "; case has known #703 area-overlap edge-weight divergence; full comparison retained"
    return suite


def suite_raster_masks(ctx):
    """Mask preservation and validity across the conversion and warp paths."""
    suite = Suite("raster-masks", "Raster dataset masks", "GDAL gdal_translate/gdalwarp (3.13.2 reference)",
                  "Synthetic Byte and real Landsat rasters with internal and sidecar masks: "
                  "every pixel, mask, type, nodata, CRS and geotransform, including regenerated COG "
                  "overviews, extracted windows/levels and single/multiple-source/cutline warps. "
                  "Landsat forced-overview bilinear and average warps allow one value of rounding "
                  "difference and must also match GDAL -wt Float32 exactly. Cutlines use the same binary mask as alpha "
                  "because GDAL 3.13.2 drops a per-dataset mask when adding a cutline. "
                  "A local masked COG counts HTTP payload bytes and requires small windows to fetch less than whole conversion.")
    code, out, err = run([sys.executable, str(SCRIPTS / "compare_raster_masks_with_gdal.py"), ctx.data, "--terrio", ctx.terrio, "--json"], {"TERRIO_WARP_GRID": "GDAL"})
    try:
        results = json.loads(out)
    except json.JSONDecodeError:
        suite.error = tail(err or out) or f"comparison exited {code} without JSON"
        return suite
    for result in results:
        suite.cases.append(Case(result["name"].split()[0], result["name"], result["status"], result["detail"]))
    if code and not any(case.status == DIFFERS for case in suite.cases):
        suite.error = tail(err or out) or f"comparison exited {code}"
    return suite


def suite_integer_nodata_masks(ctx):
    """Compare exact native TIFF integer masks with the GDAL mask band."""
    suite = Suite("integer-nodata-masks", "Native integer nodata masks", "GDAL GetMaskBand",
                  "Synthetic signed and unsigned 64-bit GeoTIFFs and real Landsat samples. "
                  "Exact native pixels and masks for base resolution, windows, overviews and "
                  "nearest reads, with an Average case checking nodata weights.")
    missing = missing_modules("pytest", "terrio")
    if missing:
        suite.skipped = "needs the Python modules " + ", ".join(missing)
        return suite
    code, version, err = run([sys.executable, "-c",
                             "from osgeo import gdal; print(gdal.VersionInfo('RELEASE_NAME'))"])
    if code:
        suite.error = tail(err)
        return suite
    suite.reference = "GDAL " + version.strip() + " GetMaskBand"
    module = "test_integer_nodata_masks.py"
    complete, detail = _pytest_module_conformance(
        ctx, module, selection="test_native_integer_nodata_masks_match_gdal", expected_count=4)
    suite.cases.append(Case("Synthetic GeoTIFF", "Native Int64/UInt64 samples and masks",
                            IDENTICAL if complete else DIFFERS, detail))
    if (Path(ctx.data) / "landsat7.tif").is_file():
        complete, detail = _pytest_module_conformance(
            ctx, module, selection="test_native_integer_nodata_masks_on_landsat_samples", expected_count=1)
        status = IDENTICAL if complete else DIFFERS
    else:
        status, detail = NOT_COMPARED, "needs landsat7.tif"
    suite.cases.append(Case("landsat7.tif", "UInt64 derivative of Landsat samples", status, detail))
    return suite


def suite_exact_integer_nodata(ctx):
    """Compare exact 64-bit integer nodata round trips and raw typed metadata against GDAL 3.13.3."""
    suite = Suite(
        "exact-integer-nodata",
        "Exact 64-bit integer nodata round trips",
        "GDAL 3.13.3 + raw TIFF/Zarr metadata",
        "Signed and unsigned 64-bit integer nodata values whose float64 projections collide with "
        "adjacent valid pixels (-9223372036854775806, 18446744073709551614, ±(2^53+1)) across "
        "GeoTIFF, COG, and Zarr v2/v3: raw persisted metadata (TIFF tag 42113 ASCII; Zarr JSON "
        "integer fill_value), GDAL GetNoDataValueAsInt64/GetNoDataValueAsUInt64, pixel values, "
        "and GetMaskBand() match exactly. Unsupported GDAL paths (Zarr UInt64 > i64::MAX and "
        "unavailable GDAL netCDF driver) are reported as not compared and verified natively.",
    )
    code, version, err = run([sys.executable, "-c",
                             "from osgeo import gdal; print(gdal.VersionInfo('RELEASE_NAME'))"])
    if code:
        suite.error = tail(err)
        return suite
    suite.reference = f"GDAL {version.strip()} + raw TIFF/Zarr metadata"
    rc, out, err = run(
        [sys.executable, str(SCRIPTS / "compare_exact_integer_nodata_with_gdal.py"), ctx.data, "--terrio", ctx.terrio, "--json"]
    )
    try:
        results = json.loads(out)
    except json.JSONDecodeError:
        suite.error = tail(err or out) or f"comparison exited {rc} without JSON"
        return suite
    status_map = {"identical": IDENTICAL, "not compared": NOT_COMPARED}
    for r in results:
        suite.cases.append(Case(r["group"], r["name"], status_map.get(r["status"], DIFFERS), r.get("detail", "")))
    if rc and not any(c.status == DIFFERS for c in suite.cases):
        suite.error = tail(err or out) or f"comparison exited {rc}"
    return suite


def suite_benchmark_metadata(ctx):
    """Full real-data regressions for the metadata/schema defects from #253."""
    return suite_json_ops(
        ctx,
        "benchmark-metadata",
        "compare_benchmark_metadata_with_gdal.py",
        "Benchmark color and schema preservation",
        "GDAL Zarr, gdalbuildvrt and ogr2ogr",
        "GCP-only COGs retain 1,599 points and their CRS without an invented affine. "
        "Real SRTM Zarr, four-tile USGS base-resolution VRT and Natural Earth places "
        "GeoPackage: exact color interpretation, schemas, pixels, masks and normalized features. "
        "Zarr stores without color interpretations copied to GeoTIFF and COG (1, 3 and 4 bands): "
        "exact band color interpretations, as gdal_translate writes them.",
        1,
    )


def suite_benchmark_compat(ctx):
    """GDAL-versioned pyramids, terrain arithmetic and portable codec contracts."""
    return suite_json_ops(
        ctx, "benchmark-compat", "compare_benchmark_compat_with_gdal.py",
        "Benchmark compatibility and codec roundtrips", "Installed GDAL independent decoder",
        "On glibc Linux the suite checks for exact agreement with GDAL 3.13 on recursive COG pyramids, "
        "versioned slope and hillshade, the bilinear NAD83 to UTM warp and counties to Conus Albers. "
        "WebP lossless pixels/masks, JPEG XL Byte/UInt16 layouts and JPEG XL tiles of noise over a "
        "uniform run roundtrip exactly; "
        "lossy WebP quality must change valid decoded output, with no cross-encoder pixel equality claim.", 1,
    )


def suite_longitude_period(ctx):
    """Compare real global country coverage across stored longitude ranges.

    Args:
        ctx: Conformance execution context.

    Returns:
        Suite: Twelve required real-data comparisons with explicit GDAL policy scope.
    """
    suite = Suite("longitude-period", "Periodic geographic storage", "GDAL via rasterio",
                  "Natural Earth country coverage stored from zero and minus 180 degrees: "
                  "each grid policy's two storage layouts agree within 1e-8 for nearest, bilinear, average and sum. "
                  "Nearest, average and chunk-dependent bilinear also match GDAL within 1e-6. "
                  "Stable bilinear uses local scales; exact sum preserves the source-area "
                  "total but can distribute it differently from GDAL among output rows. "
                  "Three polar meridian samples of real country coverage match GDAL within 1e-8 "
                  "for bilinear and sum under both policies and storage layouts. "
                  "Regional Pacific country coverage matches GDAL exactly with nearest under both policies. "
                  "Wider-source average and sum include both nonduplicated placements and match "
                  "independent source-area integrals within 1e-9; average matches GDAL within 1e-9, "
                  "while GDAL's approximate sum weights differ by at most 0.03.")
    missing = missing_modules("terrio", "pytest", "numpy", "rasterio")
    if missing:
        suite.skipped = "needs " + ", ".join(missing)
        return suite
    import rasterio
    suite.reference = f"GDAL {rasterio.__gdal_version__} via rasterio {rasterio.__version__}"
    complete, detail = _pytest_module_conformance(
        ctx, "test_warp_longitude_period.py", selection="real_world_field_storage_equivalence", expected_count=4)
    suite.cases.append(Case("Global rasters", "Natural Earth countries", TOLERANCE if complete else DIFFERS, detail))
    complete, detail = _pytest_module_conformance(
        ctx, "test_warp_meridian_footprints.py", selection="real_country_coverage", expected_count=2)
    suite.cases.append(Case("Polar meridian footprints", "Natural Earth countries", TOLERANCE if complete else DIFFERS, detail))
    complete, detail = _pytest_module_conformance(
        ctx, "test_warp_regional_longitudes.py", selection="real_country_regional_coverage", expected_count=2)
    suite.cases.append(Case("Regional longitude numbering", "Natural Earth Pacific countries", IDENTICAL if complete else DIFFERS, detail))
    complete, detail = _pytest_module_conformance(
        ctx, "test_warp_wider_source_placements.py", selection="real_country_coverage", expected_count=4)
    suite.cases.append(Case("Wider-source footprint placements", "Natural Earth countries", TOLERANCE if complete else DIFFERS, detail))
    return suite


def suite_warp_policy(ctx):
    """Version-specific warp kernels and point-raster metadata on real terrain."""
    return suite_json_ops(
        ctx, "warp-policy", "compare_warp_policy_with_gdal.py", "Warp kernels and raster type",
        "Installed GDAL (3.12 or 3.13 kernel selected explicitly)",
        "Real USGS DEM clips marked PixelIsPoint: GTiff/COG translations and projected/rotated "
        "warps preserve raster type, CRS, transform, nodata and masks. Nearest is exact; "
        "interpolated Float32 values allow 0.002 m.", 2,
    )


def classify_warp_matrix(r):
    """Classifies a case of the warp matrix, which may hold pixels that only GDAL has wrong.

    Args:
        r: One result.

    Returns:
        A ``(status, detail)`` tuple.
    """
    status, detail = classify_raster(r)
    notes = [detail] if detail else []
    if r.get("gdal_only"):
        notes.append(f"{r['gdal_only']} pixels differ where terrio has the source's exact overlap "
                     "and GDAL does not (#703)")
    if r.get("rounding_ties"):
        notes.append(f"{r['rounding_ties']} halves rounded the other way")
    if len(notes) > bool(detail) and status == IDENTICAL:
        status = TOLERANCE
    return status, "; ".join(notes)


def suite_warp_matrix(ctx):
    """Every resampler over synthetic sources of each geotransform, pixel kind and output grid."""
    return suite_json_ops(
        ctx, "warp-matrix", "compare_warp_matrix_with_gdal.py", "Warp and resampled-read matrix",
        "`gdalwarp`, `gdal_translate`",
        "Synthetic sources: north-up, south-up, mirrored, rotated, quarter-turn and non-square grids; "
        "nodata, NaN, dataset masks and alpha; external `.ovr`; VRT nodata; 0.1 m pixels. Size, type, CRS, "
        "geotransform, nodata and valid pixels must match. Values are exact for integers and for "
        "resamplers that pick a source value; other floating-point values allow 1e-3. Where an area "
        "resampler differs from GDAL, terrio must have the exact overlap of the source (#703).",
        2, classify=classify_warp_matrix,
    )


def suite_catalogs(ctx):
    """Indexed GeoPackage/FlatGeobuf real DEM mosaics against GDAL GTI."""
    return suite_json_ops(
        ctx, "catalogs", "compare_catalogs_with_gdal.py", "Indexed raster catalogs",
        "GDAL GTI (GDAL 3.12.2)",
        "Real DEM windows indexed by GeoPackage/FlatGeobuf, z-order, nodata, masks, alpha, "
        "mixed CRS and Terrio-written indexes cross-read by GDAL. Grids, masks and pixels "
        "are compared (1e-4 numerical tolerance). A small HTTP window verifies one source "
        "opened from a 1,002-feature index and records actual bytes for both implementations.", 2,
    )


def suite_vrt(ctx):
    """Cross-read virtual rasters, including cropped requests and serialized transformers."""
    return suite_json_ops(
        ctx, "vrt", "compare_vrt_with_gdal.py", "VRT interoperability",
        "GDAL VRT driver, gdalwarp and gdal_translate",
        "Real USGS pixels through derived bands, kernel filters, masks, source-aware resampling and warped VRTs, "
        "including polynomial GCPs, TPS, homographies and RPCs. Whole and cropped reads "
        "must preserve types, nodata, georeferencing and values; Terrio-authored warped "
        "descriptions are also read by GDAL. The band descriptions and default-domain items "
        "a VRT declares are compared in `info`; a GeoTIFF written by convert must also keep "
        "its scales, offsets and units. Datum grid availability is matched.",
        2,
    )


def suite_packed_tiff(ctx):
    """Packed raster creation and preservation through copies."""
    suite = Suite("packed-tiff", "Packed unsigned TIFF output", "GDAL TIFF decoder",
                  "GTiff/COG writes, Python copies and CLI copies: exact base/overview samples, bit widths, container types, masks, nodata, affine and CRS. An independent GDAL CUBIC bright-edge pyramid checks generated packed overview values. An available WorldCover crop also checks the first 128 palette entries. JP2 AUTO copies retain precision; overview-only masks compare with source validity (GDAL COG copying drops them). Compressed bytes are not compared.")
    missing = missing_modules("terrio", "numpy", "osgeo")
    if missing:
        suite.skipped = "needs " + ", ".join(missing)
        return suite
    code, out, err = run([sys.executable, str(SCRIPTS / "compare_packed_tiff_with_gdal.py"), ctx.data, "--terrio", ctx.terrio, "--json"])
    try:
        rows = json.loads(out)
    except json.JSONDecodeError:
        suite.error = tail(err or out)
        return suite
    for row in rows:
        suite.cases.append(Case("packed TIFF", row["name"], {"identical": IDENTICAL, "not compared": NOT_COMPARED}.get(row["status"], DIFFERS), row["detail"]))
    required = {f"{driver} {bits}-bit" for driver in ("GTiff", "COG") for bits in (1, 4, 7, 12, 24, 31)}
    required.update(("COG 4-bit CUBIC bright edge", "WorldCover palette", "JP2 15-bit AUTO to GTiff",
                     "JP2 15-bit AUTO to COG", "COG overview-only source masks"))
    if not required.issubset(row["name"] for row in rows) or (
        code and not any(case.status == DIFFERS for case in suite.cases)
    ):
        suite.error = tail(err or out) or "incomplete packed TIFF comparisons"
    return suite


def classify_metadata(r):
    """Classifies a metadata-only comparison, which compares no pixels.

    Args:
        r: One result, with ``same_metadata`` and optionally ``error`` and ``differences``, or
            ``not_compared`` giving why a case did not run.

    Returns:
        A ``(status, detail)`` tuple.
    """
    if "error" in r:
        return DIFFERS, f"error: {r['error']}"
    if "not_compared" in r:
        return NOT_COMPARED, r["not_compared"]
    if r.get("same_metadata") is not True:
        return DIFFERS, f"metadata differs: {json.dumps(r.get('differences'))}"
    return IDENTICAL, ""


def suite_pam_metadata(ctx):
    """Band descriptions, metadata, scales, offsets and units from PAM sidecars."""
    return suite_json_ops(
        ctx, "pam-metadata", "compare_pam_metadata_with_gdal.py", "PAM band metadata",
        "gdalinfo -json",
        "Dataset items and band descriptions, offsets, scales, units and items read from GDAL-written "
        ".aux.xml sidecars (GeoTIFF, PNG, EHdr, JPEG), a sidecar overriding a GeoTIFF's GDAL_METADATA, "
        "a PNG copy terrio writes, and the real files with sidecars; and, with sidecars off, the items an "
        "ERDAS Imagine file holds itself, a JPEG 2000 file's GDAL metadata box (its named domains too) "
        "and GeoTIFF and JPEG 2000 copies of them: exactly equal, but for AREA_OR_POINT=Area, which "
        "gdal_translate's GeoTIFF copy of a JPEG 2000 file declares and terrio's does not: a known "
        "difference, compared in a case of its own, which reports it as differing, so that the copy's "
        "other items are compared exactly. The dataset items terrio translate copies from VRT, ERDAS Imagine "
        "and JPEG 2000 files to GeoTIFF and ERMapper (sidecar) outputs, for each option that changes which "
        "items gdal_translate copies (-ot, -scale, -a_nodata, -srcwin, -projwin, -outsize, -tr, -a_ullr, -a_srs, -ovr NONE, -b), "
        "both outputs read by GDAL: exactly equal, AREA_OR_POINT of a JPEG 2000 source aside. The items, "
        "descriptions and units terrio warp (one and two sources, --nomd, --dstalpha) and raster-clip (bbox and "
        "polygon) keep of usgs_dem.tif with items added: exactly those of gdalwarp and gdal raster clip, but "
        "for the band unit of a bbox clip, which GDAL loses and terrio keeps.", 3,
        # No warp pixels are compared; the script's records, not its exit code, judge each case.
        warp_grid=None, classify=classify_metadata,
    )


def suite_jp2_colors(ctx):
    """Real Landsat component values, channel roles and masks through each writer."""
    package = ROOT / "js/pkg-node/terrio.js"
    extra = ("--node-package", str(package)) if node_exports_available(package, ["open"]) else ()
    return suite_json_ops(
        ctx, "jp2-colors", "compare_jp2_color_roles.py", "JPEG 2000 channel roles",
        "GDAL JP2OpenJPEG reader",
        "Real Landsat components written with undefined, BGR, RGBA and ARGB roles. "
        "Python paths/bytes, CLI and optional Node/WASM must retain exact pixel values, "
        "types, masks and channel roles, preserving rotated/south-up affine grids and "
        "absence of georeferencing. Two Gray "
        "components also retain their stored Y association through rio copies. These are "
        "reader comparisons, not compressed-byte identity with GDAL's encoder.", 2, extra=extra,
    )


def suite_overviews(ctx):
    """Stored source levels and HTTP COG transfers against gdalwarp."""
    return suite_json_ops(
        ctx, "overviews", "compare_overviews_with_gdal.py", "Warp source overviews",
        "`gdalwarp -ovr`",
        "Full-resolution target grids, source-level selection and output pixels must match GDAL. "
        "Synthetic level markers and real USGS terrain exercise AUTO, AUTO-n, NONE and forced levels. "
        "A real COG served over HTTP must transfer less than half as many raster bytes with AUTO as NONE.",
        2,
    )


def suite_warp_grid(ctx):
    """Aligned tiles and windows retain real terrain values and validity."""
    return suite_json_ops(
        ctx, "warp-grid", "compare_warp_grid_invariance.py", "Warp grid consistency",
        "Terrio whole-grid sampling; GDAL prepares real terrain fixtures",
        "All 14 resamplers, both kernel versions and thresholds 0/0.125 must retain "
        "whole-grid values in independent aligned tiles and WarpedVRT windows. "
        "Validity is exact, Float64 values use absolute tolerance 1e-7. The USGS crop "
        "includes an interior nodata hole. This is not pixel equality with GDAL warps.", 2,
        warp_grid=None,
    )


def suite_sum_overviews(ctx):
    """Extensive overview estimates and exact full-resolution sum controls."""
    return suite_json_ops(
        ctx, "sum-overviews", "compare_warp_sum_overviews.py", "Overview sum estimates",
        "GDAL 3.13.3 full-resolution sums and explicitly area-scaled overview sums",
        "NONE matches GDAL directly; overview estimates match its sum times the exact pixel-area "
        "ratio, preserving masks, nodata, type, CRS and geotransform. Absolute tolerance 1e-8 "
        "on controlled TIFFs and 1e-4 on real USGS terrain. Cropped cells, integer means and "
        "partly nodata blocks are estimates, not claims of equality to full-resolution totals. "
        "Default-grid cases (no extent; no size or resolution, --ts alone or --tr alone) must match "
        "GDAL's rounded-up size, type, nodata, CRS and geotransform. Without --tr, terrio's total "
        "must be within 1e-9 (UTM fixture) or 1e-6 (USGS) relative of both the source's and GDAL's; "
        "with --tr, whose grid need not cover the source, within 5e-4 relative of GDAL's. Their "
        "pixels are not compared. Fixed-grid USGS sums at thresholds 0, 0.125 and 4 also check "
        "metadata, masks, total tolerances and bitwise threshold independence; per-pixel differences "
        "from GDAL are recorded as an intentional area-kernel difference.",
        2,
    )


def suite_translate_overviews(ctx):
    """Resized translations read from overviews against gdal_translate -outsize/-ovr."""
    return suite_json_ops(
        ctx, "translate-overviews", "compare_translate_overviews_with_gdal.py", "Translate source overviews",
        "`gdal_translate -outsize/-ovr`",
        "Level markers, internal and in an external `.ovr`, check the stored resolution of AUTO, AUTO-n, "
        "NONE and forced levels; real USGS "
        "terrain (Float32, nodata) and Landsat RGB (Byte, internal mask) check every resampling. Pixels, "
        "types, nodata and geotransforms must match; differences of one value are reported within "
        "tolerance (arm64 GDAL builds round fused multiply-adds). OPERA palette Average and RMS "
        "compare exact indices, color entries, masks, nodata, type, CRS and geotransform at integer "
        "and fractional windows. Outputs of another data type (`-ot`) are compared exactly. A real COG served over HTTP must "
        "transfer less than half as many raster bytes with AUTO as NONE.",
        2,
    )


def suite_geolocation(ctx):
    """Scientific swaths and subsampled geolocation arrays against GDAL -geoloc."""
    return suite_json_ops(
        ctx, "geolocation", "compare_geolocation_with_gdal.py", "Geolocation-array warping",
        "`gdalwarp -geoloc` (GDAL 3.12.2)",
        "Real Sentinel-5P swaths, both sides of the antimeridian, and extracted real data in "
        "HDF-EOS full/subsampled dimension maps, with and without invalid coordinate holes. "
        "Fixed output grids and exact transforms; every pixel and nodata mask is compared. "
        "Boundary differences from GDAL's inverse backmap are reported, not hidden.", 1,
    )


def suite_cumulative_viewshed(ctx):
    """GDAL 3.13.3 cumulative visibility through CLI, Python and optional Node/WASM."""
    suite = Suite("cumulative-viewshed", "Cumulative viewshed", "GDAL 3.13.3 gdal_viewshed -om ACCUM",
                  "Real USGS DEM: every Byte pixel, mask, nodata, type, dimensions and CRS exact; "
                  "geotransform within 1e-8 pixels. Observer spacing, a single observer, target height "
                  "and GDAL's ignored curvature. Sequential execution; complete input extent.")
    missing = missing_modules("terrio", "osgeo", "numpy")
    if missing:
        suite.skipped = "needs current Python bindings, GDAL and NumPy: " + ", ".join(missing)
        return suite
    args = [sys.executable, str(SCRIPTS / "compare_dem_calc_with_gdal.py"), ctx.data,
            "--terrio", ctx.terrio, "--only", "viewshed cumulative", "--bindings", "--json"]
    package = ROOT / "js/pkg-node/terrio.js"
    node = package.is_file() and shutil.which("node") is not None
    if node:
        args += ["--node-package", str(package)]
    code, out, err = run(args)
    try:
        results = json.loads(out)
    except json.JSONDecodeError:
        suite.error = tail(err or out)
        return suite
    for result in results:
        status, detail = classify_raster(result)
        suite.cases.append(Case("cumulative", result["name"], status, detail))
    if code or len(results) != (15 if node else 10):
        suite.error = tail(err) or "incomplete cumulative comparison results"
    if not node:
        suite.cases.append(Case("cumulative", "Node/WASM", NOT_COMPARED, "build js/pkg-node and install Node"))
    return suite



def suite_fractional_zonal(ctx):
    """Fractional coverage and weight rasters against GDAL and exactextract."""
    suite = Suite("fractional-zonal", "Fractional and weighted zonal statistics", "GDAL 3.13.3 and exactextract 0.3.0",
                  "Real USGS DEM and NLCD pixels with partial boundaries, holes and multipolygons. "
                  "Count/min/max/mean/sum/population standard deviation and weighted mean/sum/standard deviation "
                  "against GDAL and exactextract; median against exactextract on the same stored samples promoted to Float64 (it otherwise casts quantiles to the source type); GDAL 3.13.3 advertises but rejects median. "
                  "Numeric relative tolerance 2e-7 or absolute 1e-7 (reference coverage uses Float32); "
                  "nulls, Real schema, source geometry, attributes and CRS exact. "
                  "Inputs and weights use identical affine grids. Native empty zones retain null sums rather than the references' zero sums.")
    missing = missing_modules("terrio", "osgeo", "numpy", "shapely", "exactextract")
    if missing:
        suite.skipped = "needs current Python bindings and " + ", ".join(missing)
        return suite
    from osgeo import gdal
    if int(gdal.VersionInfo("VERSION_NUM")) < 3130000:
        suite.skipped = "needs GDAL >= 3.13 for fractional zonal-stats"
        return suite
    args = [sys.executable, str(SCRIPTS / "compare_fractional_zonal_with_gdal.py"), ctx.data,
            "--terrio", ctx.terrio, "--json"]
    package = ROOT / "js/pkg-node/terrio.js"
    node = node_exports_available(package, ["zonalStats"])
    if node:
        args += ["--node-package", str(package)]
    code, out, err = run(args)
    try:
        results = json.loads(out)
    except json.JSONDecodeError:
        suite.error = tail(err or out)
        return suite
    for result in results:
        status = {"identical": IDENTICAL, "tolerance": TOLERANCE}.get(result["status"], DIFFERS)
        suite.cases.append(Case("fractional zonal", result["name"], status, result["detail"]))
    if len(results) != (18 if node else 12) or code and not any(c.status == DIFFERS for c in suite.cases):
        suite.error = tail(err or out) or "incomplete fractional zonal comparisons"
    if not node:
        suite.cases.append(Case("fractional zonal", "Node/WASM", NOT_COMPARED, "build js/pkg-node and install Node"))
    return suite


def suite_dem_calc(ctx):
    """Terrain, viewshed, algebra, proximity and sieve against GDAL tools."""
    return suite_json_ops(
        ctx,
        "dem-calc",
        "compare_dem_calc_with_gdal.py",
        "Terrain analysis and raster algebra",
        "`gdaldem`, `gdal_viewshed`, `gdal_calc.py`, `gdal_proximity.py`, `gdal_sieve.py`, `gdal_fillnodata`",
        "The outputs of the same command lines on real DEMs and land cover: size, type, nodata and "
        "geotransform must match, then pixels are compared. Within tolerance: every pixel within "
        "the case's tolerance (float32 rounding of NumPy's SIMD functions, for example). "
        "Viewshed outside-observer/radius cases independently verify the radius mask, then "
        "compare in-radius pixels, avoiding GDAL's nondeterministic out-of-range boundary race. "
        "Cumulative viewshed is tested by its dedicated suite.",
        2,
        extra=("--skip-cumulative",),
    )


def suite_mdmosaic(ctx):
    """Coordinate-aligned scientific mosaics against GDAL."""
    suite = Suite("mdmosaic", "Multidimensional mosaics", "`gdal mdim mosaic`",
                  "NOAA wind spatial/temporal tiles, gaps, overlap/nodata, nested selection, "
                  "netCDF/Zarr snapshots, Float32-coordinate gaps, unindexed CF bounds and all ten numeric types: exact coordinate-aligned data values, "
                  "types, nodata, units and axis names. Descending inputs are normalized for a GDAL "
                  "3.13.3 invalid-VRT bug. Within tolerance: source group paths retained rather than flattened, "
                  "and source coordinate values/types retained exactly; GDAL regenerated-grid rounding differences are accepted only where input samples prove the expected value, and gap coordinates must match the rounded reference.")
    if missing_modules("osgeo", "numpy"):
        suite.skipped = "needs osgeo and numpy"
        return suite
    if shutil.which("gdal") is None or run(["gdal", "mdim", "mosaic", "--help"])[0] != 0:
        suite.skipped = "needs a GDAL release with the gdal mdim mosaic command"
        return suite
    _code, out, err = run([sys.executable, str(SCRIPTS / "compare_mdmosaic_with_gdal.py"), ctx.data, "--terrio", ctx.terrio, "--json"])
    try:
        results = json.loads(out)
    except json.JSONDecodeError:
        suite.error = tail(err or out)
        return suite
    for result in results:
        if result.get("expected_rejection"):
            suite.cases.append(Case("Multidimensional mosaics", result["name"], IDENTICAL if result.get("same_rejection") else DIFFERS,
                                    "both reject; Terrio preserves the absent destination" if result.get("same_rejection") else "rejection differs"))
            continue
        classified = dict(result)
        if result.get("permitted_coordinate_type_difference"):
            classified["same_type"] = True
        status, detail = classify_raster(classified)
        differences = [result.get("path_difference"),result.get("coordinate_difference")]
        if status in (IDENTICAL,TOLERANCE) and any(differences):
            status, detail = TOLERANCE, "; ".join(filter(None,[detail,*differences]))
        suite.cases.append(Case("Multidimensional mosaics", result["name"], status, detail))
    return suite


def suite_multidim(ctx):
    """Native groups, dimensions, slices and snapshots against GDAL MD and xarray."""
    suite = Suite(
        "multidim", "Native multidimensional arrays", "GDAL multidimensional API and xarray",
        "Real NOAA wind, JPSS HDF5, Sentinel-5P and SRTM Zarr arrays: native types, packed values, "
        "named axes, indexing variables and sliced/transposed values must match exactly. "
        "netCDF-Zarr snapshots retain coordinate values, chunk shapes and unlimited-axis metadata. "
        "Damaged unselected chunks must not affect metadata inspection or selected reads.",
    )
    _code, out, err = run([sys.executable, str(SCRIPTS / "compare_multidim_with_gdal.py"), ctx.data, "--terrio", ctx.terrio, "--json"])
    try:
        results = json.loads(out)
    except json.JSONDecodeError:
        suite.error = tail(err or out)
        return suite
    for result in results:
        status = IDENTICAL if result["status"] == "identical" else DIFFERS
        suite.cases.append(Case(result["operation"], result["name"], status, result.get("detail", "")))
    return suite


def suite_incremental_netcdf(ctx):
    """Synthetic incremental NetCDF-4 fixtures against independent native libraries."""
    suite = Suite(
        "netcdf-incremental", "Incremental NetCDF-4 writes", "netCDF-C and HDF5 through netCDF4/h5py",
        "Numeric schema without payloads; compressed arbitrary windows, typed fill/attributes, "
        "physical dimension scales, streamed copies and native-file batch appends across reopens. "
        "Input refusal must precede mutation. No crash atomicity is claimed.",
    )
    if missing_modules("numpy", "h5py", "netCDF4"):
        suite.skipped = "needs numpy, h5py and netCDF4"
        return suite
    code, out, err = run([sys.executable, str(SCRIPTS / "compare_incremental_netcdf.py"), "--terrio", ctx.terrio, "--json"])
    try:
        results = json.loads(out)
    except json.JSONDecodeError:
        suite.error = tail(err or out)
        return suite
    # Harness faults are suite errors, not format divergences.
    faults = [result for result in results if result["status"] == "error"]
    for result in results:
        if result["status"] != "error":
            suite.cases.append(Case(result["operation"], result["name"],
                                    IDENTICAL if result["status"] == "identical" else DIFFERS,
                                    result.get("detail", "")))
    if faults:
        suite.error = "; ".join(f"{result['name']}: {result['detail']}" for result in faults)
    elif code and not any(result["status"] != "identical" for result in results):
        suite.error = tail(err or out)
    return suite


def suite_gpkg_validate(ctx):
    suite = Suite("gpkg-validate", "GeoPackage specification validation", "GDAL 3.13.3",
                  "Natural Earth vector and USGS raster derivatives: valid/invalid verdicts, core requirement diagnostics, default and full checks. Incomplete SQL/codec checks must never report validity; diagnostic wording is not compared.")
    if missing_modules("osgeo"):
        suite.skipped = "needs osgeo"
        return suite
    if shutil.which("gdal") is None or run(["gdal", "driver", "gpkg", "validate", "--help"])[0] != 0:
        suite.skipped = "needs gdal driver gpkg validate"
        return suite
    code, out, err = run([sys.executable, str(SCRIPTS / "compare_gpkg_validation_with_gdal.py"), ctx.data, "--terrio", ctx.terrio, "--json"])
    try:
        results = json.loads(out)
    except json.JSONDecodeError:
        suite.error = tail(err or out)
        return suite
    for result in results:
        status = {"identical": IDENTICAL, "not compared": NOT_COMPARED}.get(result["status"], DIFFERS)
        suite.cases.append(Case("GeoPackage validation", result["name"], status, result["reference"]))
    if code and not any(case.status == DIFFERS for case in suite.cases):
        suite.error = tail(err or out)
    return suite


def suite_gpkg_repack(ctx):
    suite = Suite("gpkg-repack", "GeoPackage storage repacking", "GDAL 3.13.3 / SQLite VACUUM",
                "Natural Earth and USGS derivatives: all SQL records/objects/rowids, GDAL features and raster pixels/masks, types, CRS and metadata. Covers arbitrary indexes, WITHOUT ROWID, encodings, auto-vacuum, page sizes and mutation guards. Physical page layouts may differ.")
    if missing_modules("osgeo"):
        suite.skipped = "needs osgeo"
        return suite
    if shutil.which("gdal") is None or run(["gdal", "driver", "gpkg", "repack", "--help"])[0] != 0:
        suite.skipped = "needs gdal driver gpkg repack"
        return suite
    code, out, err = run([sys.executable,str(SCRIPTS/"compare_gpkg_repack_with_gdal.py"),ctx.data,"--terrio",ctx.terrio,"--json"])
    try:
        results = json.loads(out)
    except json.JSONDecodeError:
        suite.error = tail(err or out)
        return suite
    for result in results:
        suite.cases.append(Case("GeoPackage repack",result["name"],IDENTICAL if result["status"] == "identical" else DIFFERS,result["detail"]))
    if code and not any(case.status == DIFFERS for case in suite.cases):
        suite.error = tail(err or out)
    return suite


def suite_gpkg_tables(ctx):
    suite = Suite("gpkg-tables", "GeoPackage stored tables", "SQLite (Python sqlite3) / GDAL 3.13.3 SQL",
                  "Natural Earth countries and SQLite-written fixtures (UTF-8, UTF-16le/be, defaults, REAL affinity, kinds): every table of the schema, and the rowid, storage class and value of every row of every rowid table, reals by their bits, compared with sqlite3 and with typeof() queries run through GDAL where GDAL opens the file.")
    code, out, err = run([sys.executable, str(SCRIPTS / "compare_gpkg_tables.py"), ctx.data, "--terrio", ctx.terrio, "--json"])
    try:
        results = json.loads(out)
    except json.JSONDecodeError:
        suite.error = tail(err or out)
        return suite
    for result in results:
        suite.cases.append(Case("GeoPackage stored tables", result["name"], IDENTICAL if result["status"] == "identical" else DIFFERS, result["detail"]))
    if code and not any(case.status == DIFFERS for case in suite.cases):
        suite.error = tail(err or out)
    return suite


def suite_pansharpen(ctx):
    """Real Landsat panchromatic/spectral pairs against GDAL's weighted Brovey."""
    return suite_json_ops(
        ctx, "pansharpen", "compare_pansharpen_with_gdal.py", "Pansharpening", "`gdal_pansharpen`",
        "Real Landsat 8 B8/B4/B3/B2 images at unequal resolutions, including all six resamplers, "
        "weights, selected outputs, bit depth, nodata borders, integer clipping and union/intersection "
        "extents. Compare every pixel, dimensions, type, nodata and geotransform; integer cases "
        "are exact, and Float32 allows 0.002 (one ULP at the scene's radiometric scale).", 1,
    )


def suite_dataset_check(ctx):
    suite = Suite("dataset-check", "Dataset content read checks", "`gdal dataset check` and GDAL all-level/mask reads (3.13.3)",
                  "Real imagery, scientific arrays and vector files, plus derived grouped wind arrays and damaged compressed tiles/GeoJSON. Compare read success/failure status and all-level/mask sample counts, not checksums or pixel equality. A malformed GeoPackage geometry blob is accepted by both readers and is reported explicitly; successful reads cannot detect every mutation.")
    if missing_modules("osgeo", "numpy") or shutil.which("gdal") is None:
        suite.skipped = "needs GDAL 3.13 commands/bindings and NumPy"
        return suite
    from osgeo import gdal

    if int(gdal.VersionInfo("VERSION_NUM")) < 3130000:
        suite.skipped = "needs GDAL >= 3.13 for dataset check"
        return suite
    code, out, err = run([sys.executable, str(SCRIPTS / "compare_check_with_gdal.py"), ctx.data, "--terrio", ctx.terrio, "--json"])
    try:
        results = json.loads(out)
    except json.JSONDecodeError:
        suite.error = tail(err or out)
        return suite
    statuses = {"identical": IDENTICAL, "not compared": NOT_COMPARED}
    for result in results:
        suite.cases.append(Case("Dataset content check", result["name"], statuses.get(result["status"], DIFFERS), result["detail"]))
    if code and not any(case.status == DIFFERS for case in suite.cases):
        suite.error = tail(err or out)
    return suite


def suite_parquet_zstd(ctx):
    suite = Suite("parquet-zstd", "Zstandard GeoParquet pages", "GDAL 3.13.3 / Arrow",
                  "Fixtures with v1, v2 and per-column compression: feature ids, attributes and points, read whole")
    if missing_modules("osgeo"):
        suite.skipped = "needs osgeo"
        return suite
    from osgeo import ogr

    ogr.UseExceptions()
    fixtures = SCRIPTS.parent / "crates/terrio/tests/data/parquet_zstd"
    for path in sorted(fixtures.glob("*.parquet")):
        ds = ogr.Open(str(path))
        reference = [
            (f.GetField("id"), f.GetField("name"), f.GetField("value"), f.GetGeometryRef().GetX(), f.GetGeometryRef().GetY())
            for f in ds.GetLayer(0)
        ]
        with tempfile.TemporaryDirectory() as tmp:
            out_path = Path(tmp) / "out.geojson"
            code, out, err = run([ctx.terrio, "convert", str(path), str(out_path)])
            if code:
                suite.cases.append(Case("GeoParquet", path.name, DIFFERS, tail(err or out)))
                continue
            features = json.loads(out_path.read_text())["features"]
        got = [
            (f["properties"]["id"], f["properties"]["name"], f["properties"]["value"], *f["geometry"]["coordinates"][:2])
            for f in features
        ]
        status = IDENTICAL if got == reference else DIFFERS
        detail = "" if got == reference else f"{len(got)} features, GDAL {len(reference)}"
        suite.cases.append(Case("GeoParquet", path.name, status, detail))
    return suite


def suite_parquet_metadata(ctx):
    suite = Suite("parquet-metadata", "Parquet metadata aggregation", "GDAL 3.13.3 / Arrow dataset reader",
                  "Natural Earth partitions: row groups, column offsets/statistics, all values, CRS, geometry types and merged GeoParquet metadata; reference CRS loss explicitly reported.")
    if missing_modules("osgeo", "pyarrow"):
        suite.skipped = "needs osgeo and pyarrow"
        return suite
    code_help, _, _ = run(["gdal", "driver", "parquet", "create-metadata-file", "--help"])
    if code_help:
        suite.skipped = "needs GDAL 3.13+ with the Parquet metadata command"
        return suite
    code, out, err = run([sys.executable, str(SCRIPTS / "compare_parquet_metadata_with_gdal.py"), ctx.data, "--terrio", ctx.terrio, "--json"])
    try:
        results = json.loads(out)
    except json.JSONDecodeError:
        suite.error = tail(err or out)
        return suite
    statuses = {"identical": IDENTICAL, "tolerance": TOLERANCE}
    for result in results:
        suite.cases.append(Case("Parquet metadata", result["name"], statuses.get(result["status"], DIFFERS), result["detail"]))
    if code and not any(case.status == DIFFERS for case in suite.cases):
        suite.error = tail(err or out)
    return suite


def suite_dataset_files(ctx):
    suite = Suite(
        "dataset-files", "Dataset file management", "GDAL 3.13.3 dataset commands and recursive VSI copy",
        "Real Landsat and Natural Earth derivatives: encoded bytes, owned companion files, "
        "pixels/features, masks, overviews, types, CRS, transforms and metadata. VRT references "
        "are rebased and CSV CRS .prj files retained rather than repeating GDAL's copy losses. "
        "HTTP requests and transferred bytes are measured, with metadata-only overhead bounded.",
    )
    if missing_modules("osgeo") or shutil.which("gdal") is None:
        suite.skipped = "needs osgeo and the gdal command"
        return suite
    code, out, err = run([
        sys.executable, str(SCRIPTS / "compare_dataset_files_with_gdal.py"),
        ctx.data, "--terrio", ctx.terrio, "--json",
    ])
    try:
        results = json.loads(out)
    except json.JSONDecodeError:
        suite.error = tail(err or out)
        return suite
    statuses = {"identical": IDENTICAL, "tolerance": TOLERANCE}
    for result in results:
        suite.cases.append(Case("Dataset file management", result["name"],
                                statuses.get(result["status"], DIFFERS), result["detail"]))
    if code and not any(case.status == DIFFERS for case in suite.cases):
        suite.error = tail(err or out)
    return suite


def suite_identify(ctx):
    suite = Suite("identify", "Dataset identification", "`gdal dataset identify` / GDALIdentifyDriverEx (GDAL 3.13.3)",
                  "Real Landsat, USGS, OPERA, SRTM, NOAA scientific data and vector files, plus derived raster encodings. Exact driver labels; generic JP2, KML and HDF5 label families are reported within tolerance. Companion-file formats use the explicit deep fallback. Unknown inputs must remain unknown; no pixel/feature values are decoded by the bounded header path.")
    if missing_modules("osgeo"):
        suite.skipped = "needs osgeo"
        return suite
    code, out, err = run([sys.executable, str(SCRIPTS / "compare_identify_with_gdal.py"), ctx.data, "--terrio", ctx.terrio, "--json"])
    try:
        results = json.loads(out)
    except json.JSONDecodeError:
        suite.error = tail(err or out)
        return suite
    statuses = {"identical":IDENTICAL,"tolerance":TOLERANCE,"not compared":NOT_COMPARED}
    for result in results:
        suite.cases.append(Case("Dataset identification",result["name"],statuses.get(result["status"],DIFFERS),result["detail"]))
    if code and not any(case.status == DIFFERS for case in suite.cases):
        suite.error = tail(err or out)
    return suite


def suite_cog_validate(ctx):
    suite = Suite("cog-validate", "Cloud Optimized GeoTIFF validation", "`gdal driver cog validate` (GDAL 3.13.3)",
                  "Real Landsat/DEM COGs, pixel/band/tile interleave, classic/BigTIFF, corrupt leaders/trailers, striped TIFFs and external overviews. Full checks on/off: exact validity, exit status, error/warning counts, IFD and first-block offsets. Diagnostic wording is not compared; no pixel decoding is performed.")
    try:
        missing = missing_modules("osgeo", "numpy", "osgeo_utils.samples.validate_cloud_optimized_geotiff")
    except (ImportError, ModuleNotFoundError):
        missing = ["osgeo_utils.samples.validate_cloud_optimized_geotiff"]
    if missing:
        suite.skipped = "needs " + ", ".join(missing)
        return suite
    if shutil.which("gdal") is None or run(["gdal", "driver", "cog", "validate", "--help"])[0] != 0:
        suite.skipped = "needs a GDAL release with the gdal driver cog validate command"
        return suite
    from osgeo import gdal

    if int(gdal.VersionInfo("VERSION_NUM")) < 3130000:
        suite.skipped = "needs GDAL >= 3.13 for the cog validate reference"
        return suite
    suite.reference = f"`gdal driver cog validate` (GDAL {gdal.VersionInfo('RELEASE_NAME')})"
    code, out, err = run([sys.executable, str(SCRIPTS / "compare_cog_validate_with_gdal.py"), ctx.data, "--terrio", ctx.terrio, "--json"])
    try:
        results = json.loads(out)
    except json.JSONDecodeError:
        suite.error = tail(err or out)
        return suite
    for result in results:
        suite.cases.append(Case("COG validation", result["name"], IDENTICAL if result["status"] == "identical" else DIFFERS, result["detail"]))
    if len(results) != 44:
        suite.cases.append(Case("COG validation", "case count", DIFFERS, f"expected 44 results, got {len(results)}"))
    if code and not any(case.status == DIFFERS for case in suite.cases):
        suite.error = tail(err or out)
    return suite


def suite_cog_area_matched(ctx):
    """Area-matched COG overviews written by terrio, read, validated and copied by GDAL."""
    suite = Suite("cog-area-matched", "Area-matched COG overviews", "GDAL's COG driver (sizes, reading, validation, copy)",
                  "Real Float32 (NaN and -inf nodata), Float64 and paletted Byte rasters: overview sizes, the "
                  "full-resolution band and the valid cells of each level (round(valid x level area / image "
                  "area)) exact as GDAL reads them; band items OVERVIEW_AREA_RATIOS (to 1e-12) and "
                  "OVERVIEW_BASE_VALID_PIXELS equal to those recomputed; no COG validator error; items kept by "
                  "GDAL's COG CreateCopy. Within tolerance: the ratios agree to 1e-12, and the overview pixels differ "
                  "from those of every GDAL method by design. The detail gives the area each level keeps with GDAL's "
                  "average and nearest.")
    missing = missing_modules("osgeo", "numpy")
    if missing:
        suite.skipped = "needs " + ", ".join(missing)
        return suite
    from osgeo import gdal

    suite.reference = f"GDAL {gdal.VersionInfo('RELEASE_NAME')}'s COG driver (sizes, reading, validation, copy)"
    code, out, err = run([sys.executable, str(SCRIPTS / "compare_cog_area_matched_with_gdal.py"), ctx.data, "--terrio", ctx.terrio, "--json"])
    try:
        results = json.loads(out)
    except json.JSONDecodeError:
        suite.error = tail(err or out)
        return suite
    for result in results:
        status = {"agrees": TOLERANCE, "not compared": NOT_COMPARED}.get(result["status"], DIFFERS)
        suite.cases.append(Case("Area-matched overviews", result["name"], status, result["detail"]))
    if code and not any(case.status == DIFFERS for case in suite.cases):
        suite.error = tail(err or out)
    return suite


def suite_vector_grid(ctx):
    """Scattered points gridded by every gdal_grid algorithm, against GDAL."""
    return suite_json_ops(
        ctx, "vector-grid", "compare_vector_grid_with_gdal.py", "Vector gridding", "`gdal_grid`",
        "Natural Earth populated places (geographic, above and below GDAL's 100-point quadtree "
        "threshold), GDAL's regular grid test points and an Autzen lidar subset (3D) gridded by "
        "every algorithm (invdist, invdistnn, average, nearest, the data metrics and linear) with "
        "search ellipses, rotations, point and per-quadrant limits, and the Z, WHERE, SQL, layer, "
        "clipping, extent, size, resolution, type and CRS options. Every pixel, the type, nodata "
        "and geotransform are compared. GDAL's default invdist is also run with its double-"
        "precision code (`GDAL_USE_AVX=NO`, `GDAL_USE_SSE=NO`). Known differences: linear "
        "interpolation rounds differently (vertex order of spade's triangles against "
        "qhull's) and breaks the ties of a regular grid's co-circular points differently; GDAL's "
        "default SIMD invdist is single precision; GDAL 3.12 sums rotated ellipses in another "
        "order than GDAL 3.13 and terrio.", 1,
    )


def suite_lineref(ctx):
    """ogrlineref's parts, positions, coordinates and sublines on a real route."""
    s = Suite(
        "lineref",
        "Linear referencing",
        "`ogrlineref`",
        "GDAL's test route (geographic, projected to UTM, and as two routes told apart by a field, "
        "one drawn backwards) with its milestones: the parts' positions, scales and vertices, the "
        "positions and coordinates as ogrlineref prints them, and sublines vertex by vertex. The "
        "first and last parts of a geographic route are measured in UTM by terrio's projection "
        "rather than PROJ (within 1e-9).",
    )
    _code, out, err = run([sys.executable, str(SCRIPTS / "compare_lineref_with_gdal.py"), ctx.data, "--terrio", ctx.terrio, "--json"])
    try:
        results = json.loads(out)
    except json.JSONDecodeError:
        s.error = tail(err or out)
        return s
    status = {"identical": IDENTICAL, "tolerance": TOLERANCE}
    for r in results:
        s.cases.append(Case(r["operation"], r["name"], status.get(r["status"], DIFFERS), r.get("detail", "")))
    return s


def suite_raster_query(ctx):
    """terrio compare, pixel-info and xyz against GDAL's raster compare, pixel-info and gdal2xyz."""
    suite = Suite(
        "raster-query",
        "Raster comparison, pixel queries and XYZ text",
        "`gdal raster compare`, `gdal raster pixel-info`, `gdallocationinfo`, `gdal2xyz.py` (GDAL 3.13.3)",
        "Real DEMs, Landsat, OPERA, ECOSTRESS, NLCD and netCDF rasters and derived copies. compare: the same "
        "report lines and exit status (CRS WKT text, and the two values GDAL swaps in its metadata value "
        "message, normalized). pixel-info: GeoJSON and CSV values parsed and compared (CSV to GDAL 3.13's "
        "15 significant digits), gdallocationinfo text and -valonly byte for byte. xyz: output byte for "
        "byte. Within tolerance: numbers within 1e-9 relative (terrio's projection arithmetic, one-ULP "
        "scale/offset products).",
    )
    _code, out, err = run([sys.executable, str(SCRIPTS / "compare_raster_query_with_gdal.py"), ctx.data, "--terrio", ctx.terrio, "--json"])
    try:
        results = json.loads(out)
    except json.JSONDecodeError:
        suite.error = tail(err or out)
        return suite
    statuses = {"identical": IDENTICAL, "within tolerance": TOLERANCE}
    for result in results:
        status = statuses.get(result["status"], DIFFERS)
        suite.cases.append(Case(result["operation"], result["name"], status, result.get("detail", "") if status != IDENTICAL else ""))
    return suite


def suite_retile(ctx):
    """Traditional retile layouts on real Landsat and USGS derivatives."""
    suite = Suite("retile", "Retile layouts", "GDAL 3.13.3 gdal_retile",
                  "Real Landsat and USGS raster samples, types, nodata, masks and georeferencing; cropped edge tiles, overlap, row directories, recursive pyramid levels, per-level CSV extents and Shapefile footprint indexes.")
    if missing_modules("osgeo", "numpy"):
        suite.skipped = "needs GDAL bindings and NumPy"
        return suite
    from osgeo import gdal
    if int(gdal.VersionInfo("VERSION_NUM")) < 3130000:
        suite.skipped = "needs GDAL >= 3.13"
        return suite
    code, out, err = run([sys.executable, str(SCRIPTS / "compare_retile_with_gdal.py"), ctx.data, "--terrio", ctx.terrio, "--json"])
    try:
        results = json.loads(out)
    except json.JSONDecodeError:
        suite.error = tail(err or out)
        return suite
    if len(results) != 29:
        suite.cases.append(Case("Retile", "case count", DIFFERS, f"expected 29 results, got {len(results)}"))
    for result in results:
        suite.cases.append(Case("Retile", result["name"], {"identical": IDENTICAL, "tolerance": TOLERANCE}.get(result["status"], DIFFERS), result["detail"]))
    if code and not any(case.status == DIFFERS for case in suite.cases):
        suite.error = tail(err or out)
    return suite


def suite_tile_publication(ctx):
    """Publication semantics and cross-read mosaics on real Landsat imagery."""
    suite = Suite("tile-publication", "Tile publication helpers", "GDAL 3.13.3 raster tile / STACTA",
                  "Real imagery payloads, XYZ/TMS KML overlays and local links, custom MapML substitutions, and GDAL cross-read STACTA grids/samples. Nondefault tile-size reference scale defects are independently verified before normalization. HTML viewers are checked separately in a real browser.")
    if missing_modules("osgeo", "numpy") or shutil.which("gdal") is None:
        suite.skipped = "needs GDAL 3.13 commands/bindings and NumPy"
        return suite
    from osgeo import gdal
    if int(gdal.VersionInfo("VERSION_NUM")) < 3130000:
        suite.skipped = "needs GDAL >= 3.13"
        return suite
    code, out, err = run([sys.executable, str(SCRIPTS / "compare_tile_publication_with_gdal.py"), ctx.data, "--terrio", ctx.terrio, "--json"], {"TERRIO_WARP_GRID": "GDAL"})
    try:
        results = json.loads(out)
    except json.JSONDecodeError:
        suite.error = tail(err or out)
        return suite
    if len(results) != 3:
        suite.cases.append(Case("Tile publication", "case count", DIFFERS, f"expected 3 results, got {len(results)}"))
    for result in results:
        suite.cases.append(Case("Tile publication", result["name"], {"identical": IDENTICAL, "tolerance": TOLERANCE}.get(result["status"], DIFFERS), result["detail"]))
    if code and not any(case.status == DIFFERS for case in suite.cases):
        suite.error = tail(err or out)
    return suite


def suite_raster_tiles(ctx):
    """Folder tile pixels, filenames, masks and grids on real imagery/elevation."""
    suite = Suite("raster-tiles", "Separate-file raster tiles", "GDAL 3.13.3 raster tile / alpha warp",
                  "Real Landsat and USGS derivatives; XYZ/TMS, raster/global grids, Byte PNG alpha/nodata/masks and typed GeoTIFF tiles. Exact nearest-neighbor samples, names, masks, types and TIFF georeferencing; independent GDAL alpha warps check masked UInt16/Float32 outputs, and two remote COG probes measure payload reads. Lower zooms built from child tiles match GDAL's generated pyramids (raster and WebMercatorQuad); direct-source lower zooms match independent GDAL warps. The no-alpha blank-tile difference is independently checked and reported; interpolating-kernel agreement is not asserted.")
    if missing_modules("osgeo", "numpy") or shutil.which("gdal") is None:
        suite.skipped = "needs GDAL 3.13 commands/bindings and NumPy"
        return suite
    from osgeo import gdal
    if int(gdal.VersionInfo("VERSION_NUM")) < 3130000:
        suite.skipped = "needs GDAL >= 3.13"
        return suite
    code, out, err = run([sys.executable, str(SCRIPTS / "compare_raster_tiles_with_gdal.py"), ctx.data, "--terrio", ctx.terrio, "--json"], {"TERRIO_WARP_GRID": "GDAL"})
    try:
        results = json.loads(out)
    except json.JSONDecodeError:
        suite.error = tail(err or out)
        return suite
    for result in results:
        suite.cases.append(Case("Raster tiles", result["name"], {"identical": IDENTICAL, "tolerance": TOLERANCE}.get(result["status"], DIFFERS), result["detail"]))
    if code and not any(case.status == DIFFERS for case in suite.cases):
        suite.error = tail(err or out)
    return suite


def suite_palette(ctx):
    """Indexed colors on real Landsat and OPERA imagery."""
    if missing_modules("osgeo", "numpy") or shutil.which("gdal") is None:
        suite = Suite("palette", "Palette conversion", "GDAL 3.13", "Exact palettes and pixels.")
        suite.skipped = "needs GDAL 3.13 commands/bindings and NumPy"
        return suite
    from osgeo import gdal

    if int(gdal.VersionInfo("VERSION_NUM")) < 3130000 or run(["gdal", "raster", "rgb-to-palette", "--help"])[0] != 0:
        suite = Suite("palette", "Palette conversion", "GDAL 3.13", "Exact palettes and pixels.")
        suite.skipped = "needs GDAL >= 3.13 for rgb-to-palette"
        return suite
    return suite_json_ops(
        ctx, "palette", "compare_palette_with_gdal.py", "Palette conversion",
        "`gdal raster rgb-to-palette`, `gdal_translate -expand`, GDAL SetRasterColorTable",
        "Landsat median cut and diffusion at 5/8 bits, supplied raster/text tables, "
        "nodata, masks, alpha, OPERA expansion and attachment: exact pixels, palettes, "
        "types, nodata, masks, CRS and georeferencing.", 1,
    )


def suite_blend(ctx):
    """Raster image composition against GDAL 3.13."""
    if missing_modules("osgeo"):
        s = Suite("blend", "Raster blending", "`gdal raster blend`", "All ten operators need GDAL >= 3.13.")
        s.skipped = "needs osgeo"
        return s
    from osgeo import gdal

    if int(gdal.VersionInfo("VERSION_NUM")) < 3130000:
        s = Suite("blend", "Raster blending", "`gdal raster blend`", "All ten operators need GDAL >= 3.13.")
        s.skipped = "needs GDAL >= 3.13 for all ten blend operators"
        return s
    return suite_json_ops(
        ctx, "blend", "compare_blend_with_gdal.py", "Raster blending",
        "`gdal raster blend`",
        "Landsat colors: all ten operators, 1–4 band inputs, zero/partial/full opacity, "
        "alpha and byte boundaries, plus OPERA GeoTIFF/PNG palettes. Pixels, type, nodata, CRS, "
        "geotransform and color interpretations. GDAL reference kernels use whole datasets for generic "
        "operators and lazy GDALG bands for source-over/HSV; unsafe mixed-band and gray-alpha "
        "reference inputs are normalized to RGBA (documented GDAL 3.13.3 bugs).",
        1,
    )


def suite_raster_pixel(ctx):
    """Pixel-wise raster commands against GDAL's unified ``gdal raster`` commands."""
    return suite_json_ops(
        ctx, "raster-pixel", "compare_raster_pixel_with_gdal.py", "Pixel-wise raster commands",
        "`gdal raster unscale`, `nodata-to-alpha`, `reclassify` and `as-features`",
        "Real USGS, Landsat, ECOSTRESS, NLCD and Sentinel-5P rasters (windows, packed copies with "
        "band scales and offsets, and controlled nodata holes): size, type, nodata, CRS, band color "
        "interpretations, scales, offsets and affine transforms must match, then every pixel is compared exactly. "
        "The known Sentinel-5P default-grid difference is reported separately as within tolerance. "
        "Feature outputs: feature count, field names, every field value and geometry vertex, exactly.",
        1,
    )


def suite_focal(ctx):
    """Real imagery and terrain against gdal raster neighbors, nearblack, clean-collar and gdalenhance."""
    return suite_json_ops(
        ctx, "focal", "compare_focal_with_gdal.py", "Focal statistics, collars and enhancement",
        "`gdal raster neighbors`, `nearblack`, `gdal raster clean-collar`, `gdalenhance`",
        "Sentinel-2 true-color and red-band images, the Landsat 7 scene (with and without an alpha "
        "band or mask) and a USGS DEM (also with deliberate nodata holes): every built-in kernel, "
        "matrix kernels, every method, output types and nodata; both collar algorithms with colors, "
        "thresholds, distances, alpha, masks and in-place updates; equalization, LUT file output "
        "and LUT file input. Every pixel, mask, type, nodata and geotransform must match exactly "
        "(tolerance 0); LUT files are compared token by token. For the in-place flood fill of a raster "
        "with an alpha band, GDAL 3.12 writes stale alpha values on modified lines; that case compares "
        "the color bands with GDAL's update and the alpha band with GDAL's new-file output.", 1,
    )


def suite_grouped_spatial_sql(ctx):
    """Grouped and spatial SQL on Natural Earth against GDAL SQLite."""
    suite = Suite("grouped-spatial-sql", "Grouped and spatial SQL", "GDAL 3.13.3 SQLite",
                  "CLI/MCP, convert, Python and optional Node/WASM queries. Counts, nulls, text, "
                  "logical schemas and CRS are exact; numeric values allow relative/absolute 1e-10, "
                  "constructed point coordinates absolute 1e-7 CRS units, buffer symmetric-difference "
                  "area relative 1e-7 and envelopes absolute 1e-7 source units. Original geometry WKB is exact. "
                  "Two explicit static-type policies cover empty groups and all-null spatial scalar expressions; "
                  "unordered GROUP BY compares complete rows without requiring row order.")
    if missing_modules("osgeo", "terrio"):
        suite.skipped = "needs GDAL with SQLite/SpatiaLite and current Python bindings"
        return suite
    if not (Path(ctx.data) / "countries.geojson").is_file():
        suite.skipped = "needs Natural Earth countries (scripts/fetch_test_data.sh)"
        return suite
    code, out, err = run([sys.executable, str(SCRIPTS / "compare_grouped_spatial_sql_with_gdal.py"), ctx.data, "--terrio", ctx.terrio, "--json"])
    try:
        for row in json.loads(out):
            suite.cases.append(Case("grouped-spatial-sql", row["name"], row["status"], row["detail"]))
    except (ValueError, KeyError, TypeError) as error:
        suite.error = f"{error}: {tail(err or out)}"
        return suite
    if code and not any(case.status == DIFFERS for case in suite.cases):
        suite.error = tail(err or "SQL depth comparison failed")
    return suite


def suite_vector_ops(ctx):
    """ogr2ogr's options, gdal_rasterize and gdal_polygonize."""
    s = Suite(
        "vector-ops",
        "Vector operations",
        "`ogr2ogr`, `gdal_rasterize`, `gdal_polygonize.py`",
        "Conversions with `ogr2ogr`'s options (where, spat, select, sql, nlt...) compared feature "
        "by feature. Exact rasterized pixels include polygon edges at pixel centers and edits over existing rasters. "
        "Nodata backgrounds, masks, types and CRSs are checked (ENVI uses a GDAL-converted GeoTIFF reference). "
        "Polygons are compared by count, holes and validity, and by rasterizing them back.",
    )
    _code, out, err = run([sys.executable, str(SCRIPTS / "compare_vector_ops_with_gdal.py"), ctx.data, "--terrio", ctx.terrio])
    section = None
    for line in out.splitlines():
        if line.startswith("## "):
            section = line[3:].split(" vs ")[0].split(" --")[0]
            section = {"convert": "convert (ogr2ogr options)"}.get(section, section)
            if "append" in line:
                section = "convert --append/--overwrite"
            continue
        if not section or not line.strip() or line.startswith(("Warning", "More than")):
            continue
        name = re.split(r"\s{2,}", line.strip())[0]
        if " DIFF " in line or line.rstrip().endswith(" DIFF") or " ERROR " in line:
            detail = line.split(" DIFF ", 1)[-1] if " DIFF " in line else line.split(" ERROR ", 1)[-1]
            s.cases.append(Case(section, name, DIFFERS, detail.strip()))
        elif re.search(r"\sOK(\s|$)", line):
            s.cases.append(Case(section, name, IDENTICAL))
        else:
            m = re.search(r"(\d+) of (\d+) pixels differ", line)
            if m:
                n = int(m[1])
                status = IDENTICAL if n == 0 else TOLERANCE
                s.cases.append(Case(section, name, status, "" if n == 0 else f"{n} of {m[2]} pixels differ (reprojected input)"))
    if not s.cases:
        s.error = tail(err or out) or "Vector comparison subprocess produced no cases"
    elif "# vector comparisons complete" not in out.splitlines():
        s.error = tail(err) or "Vector comparison subprocess did not complete"
    elif _code and not any(case.status == DIFFERS for case in s.cases):
        s.error = tail(err or out) or "Vector comparison subprocess failed"
    return s


def suite_pointclouds(ctx):
    """LAS, LAZ, COPC, EPT, PLY and E57 against laspy, PDAL and gdal_grid."""
    s = Suite(
        "pointclouds",
        "Point clouds",
        "laspy (every value), PDAL (headers, PLY, E57 and EPT, COPC and EPT queries, filters, grids, "
        "reprojection) and gdal_grid (TIN and nearest-neighbour grids)",
        "Every dimension of every point equal to laspy's; headers equal to laspy's and PDAL's; "
        "written files read back identically by laspy and PDAL; PLY, E57 and EPT points equal to "
        "PDAL's; COPC and EPT queries returning the same points as PDAL's; waveform samples equal "
        "to the file's packets; filters giving the same classes or points as PDAL's; grids equal "
        "to PDAL's `writers.gdal`. Reprojections are within 2e-7 degrees or 2 mm of PDAL's; TIN "
        "grids differ from `gdal_grid`'s where points share an x and y.",
    )
    missing = missing_modules("terrio", "laspy", "numpy")
    if missing:
        s.skipped = "needs the Python modules " + ", ".join(missing)
        return s
    # CI runs compare_pointclouds.py as its own (failing) step first; its output is reused here
    # rather than running the comparison again.
    log = os.environ.get("TERRIO_POINTCLOUDS_LOG")
    if log and os.path.exists(log):
        out, err = Path(log).read_text(), ""
    else:
        _code, out, err = run([sys.executable, str(SCRIPTS / "compare_pointclouds.py"), ctx.data])
    for line in out.splitlines():
        m = re.match(r"^(ok  |FAIL) (.+)$", line)
        if not m:
            continue
        text = m[2]
        name, _, detail = text.partition(": ") if m[1] == "FAIL" else (text, "", "")
        tolerance = re.match(r"^(.*) \[within tolerance: (.*)\]$", name)
        if tolerance:
            name, detail = tolerance[1], tolerance[2]
        first = name.split()[0]
        against = "PDAL" if "PDAL" in name or "pdal" in name else "laspy"
        group = {
            "read": f"read vs {against}",
            "header": f"header vs {against}",
            "COPC": "COPC queries vs PDAL",
            "EPT": "EPT queries vs PDAL",
            "readfmt": "PLY, E57 and EPT vs PDAL",
            "writefmt": "PLY, E57 and EPT written, read back",
            "waveform": "waveforms",
            "filter": "filters vs PDAL",
            "grid": "grid vs PDAL writers.gdal",
            "interp": "TIN and nearest grids vs gdal_grid",
            "reproject": "reproject vs PDAL",
        }.get(first, f"write and read back ({against})")
        if m[1] == "FAIL":
            s.cases.append(Case(group, name, DIFFERS, detail))
        elif tolerance:
            s.cases.append(Case(group, name, TOLERANCE, detail))
        elif first == "reproject":
            s.cases.append(Case(group, name.split(" vs PDAL")[0], TOLERANCE, name.split(": ", 1)[-1]))
        else:
            s.cases.append(Case(group, name, IDENTICAL))
    if not s.cases:
        s.error = tail(err or out)
    return s


def epsg_cases(s, ctx, test, points, suffix=""):
    """Runs an EPSG accuracy test and adds a case per CRS (per pair of CRSs from CRS to CRS),
    judged by its worst reference point.

    Args:
        s: The suite the cases go to.
        ctx: The run's context.
        test: The test (``epsg_accuracy`` or ``epsg_accuracy_grids``).
        points: The reference file, in the test data.
        suffix: Appended to the group names.

    Returns:
        Whether the test ran.
    """
    with tempfile.TemporaryDirectory() as tmp:
        report = os.path.join(tmp, "epsg.tsv")
        env = {"TERRIO_TEST_DATA": os.path.abspath(ctx.data), "TERRIO_EPSG_REPORT": report}
        _code, out, err = run(["cargo", "test", "--release", "-p", "terrio-crs", "--features", "wbprojection-fallback", "--test", test, "--", "--nocapture"], env)
        if not os.path.exists(report):
            s.error = tail(err or out)
            return False
        groups = {"F": "forward (WGS 84 to CRS)", "I": "inverse (CRS to WGS 84)", "X": "CRS to CRS"}
        with open(report) as f:
            for line in f:
                # kind, the code (source and target codes from CRS to CRS), the number of points,
                # how many terrio cannot transform, the largest error and that point's input.
                parts = line.rstrip("\n").split("\t")
                kind = parts[0]
                codes = parts[1:3] if kind == "X" else parts[1:2]
                n, failed, value, x, y = parts[len(codes) + 1 :]
                name = " to ".join(f"EPSG:{c}" for c in codes)
                group = groups[kind] + suffix
                tolerance = 1.0 if kind == "X" else 0.01
                at = f"({float(x):.10g}, {float(y):.10g})"
                if value == "fail":
                    detail = f"terrio cannot transform {failed} of {n} points, the first at {at}"
                    s.cases.append(Case(group, name, DIFFERS, detail))
                    continue
                e = float(value)
                detail = f"{e:.4f} m at {at}, the largest of {n} points"
                if e <= 0.001:
                    s.cases.append(Case(group, name, IDENTICAL))
                elif e <= tolerance:
                    s.cases.append(Case(group, name, TOLERANCE, detail))
                else:
                    s.cases.append(Case(group, name, DIFFERS, detail))
    return True


def suite_iau(ctx):
    """All IAU_2015 projected definitions against live GDAL/PROJ."""
    suite = Suite("iau", "IAU_2015 planetary CRSs", "GDAL/PROJ",
                  "2,074 registered pairs plus unit/offset cases, planetary latitudes and axes. "
                  "Component tolerances: 1 mm projected; 1e-8 degrees geographic.")
    if missing_modules("osgeo"):
        suite.skipped = "needs GDAL Python bindings"
        return suite
    code, out, err = run([sys.executable, str(SCRIPTS / "compare_iau_with_gdal.py"), ctx.data, "--terrio", ctx.terrio, "--json"])
    try:
        cases = json.loads(out)
    except json.JSONDecodeError:
        suite.error = tail(err or out)
        return suite
    for case in cases:
        suite.cases.append(Case("IAU_2015", case["name"], case["status"], case["detail"]))
    if code and not any(c.status == DIFFERS for c in suite.cases):
        suite.error = tail(err or out)
    return suite


def suite_compound_crs(ctx):
    """Compare compound EPSG URN components and GML coordinates with GDAL.

    Args:
        ctx: Conformance run context.

    Returns:
        Suite: Component and coordinate comparison results.
    """
    suite = Suite("compound-crs", "Compound CRS references", "GDAL/OGR",
                  "Three projected/geographic plus vertical EPSG pairs: component authorities/codes, "
                  "2+1 axes and GML normalized XYZ match exactly through Python path/bytes and CLI CRS export. "
                  "GDAL uses GML_REPORT_COMPD_CS=YES to retain both GML components. "
                  "Names and serialized PROJJSON text are not compared.")
    if missing_modules("terrio", "osgeo"):
        suite.skipped = "needs terrio and GDAL Python bindings"
        return suite
    from osgeo import gdal

    suite.reference = f"GDAL {gdal.__version__}/OGR"
    code, out, err = run([sys.executable, str(SCRIPTS / "compare_compound_crs_with_gdal.py"), ctx.data, "--terrio", ctx.terrio, "--json"])
    try:
        results = json.loads(out)
    except json.JSONDecodeError:
        suite.error = tail(err or out)
        return suite
    for result in results:
        suite.cases.append(Case("Compound CRS", result["name"], result["status"], result["detail"]))
    if code or len(results) != 6:
        suite.error = tail(err or out) or "expected six component/coordinate comparisons"
    return suite


def suite_wkt_keywords(ctx):
    """Engineering and vertical WKT roots through native bindings and CLI."""
    suite = Suite("wkt-keywords", "Engineering and vertical WKT keywords", "GDAL/OGR",
                  "Engineering/vertical definitions: exact root authority and CRS kind, "
                  "CLI and GTiff/COG WKT retention and unchanged real USGS elevation pixels, type, nodata and affine. "
                  "GDAL reads equivalent output CRSs; engineering-to-Earth warps are refused.")
    if missing_modules("terrio", "osgeo", "numpy"):
        suite.skipped = "needs current Python bindings, GDAL and NumPy"
        return suite
    if not (Path(ctx.data) / "usgs_dem.tif").exists():
        suite.skipped = "usgs_dem.tif is missing (scripts/fetch_test_data.sh)"
        return suite
    from osgeo import gdal
    suite.reference = f"GDAL {gdal.VersionInfo('RELEASE_NAME')}"
    code, out, err = run([sys.executable, str(SCRIPTS / "compare_wkt_keywords_with_gdal.py"),
                          ctx.data, "--terrio", ctx.terrio, "--json"])
    try:
        results = json.loads(out)
    except json.JSONDecodeError:
        suite.error = tail(err or out)
        return suite
    for result in results:
        status = IDENTICAL if result["status"] == "identical" else DIFFERS
        suite.cases.append(Case("WKT keywords", result["name"], status, result["detail"]))
    fixture = SCRIPTS.parent / "crates/terrio-crs/tests/data/wkt_keywords_reference.json"
    cases = json.loads(fixture.read_text())["cases"]
    expected_names = [case["name"] for case in cases] + [case["name"] + "-root-id" for case in cases if case["local"]]
    if sorted(result["name"] for result in results) != sorted(expected_names) or (code and not any(c.status == DIFFERS for c in suite.cases)):
        suite.error = tail(err or out) or "incomplete WKT keyword comparisons"
    return suite


def suite_crs_list(ctx):
    """The registry CRSs ``terrio list-crs`` lists against GDAL's CRS info list."""
    suite = Suite("crs-list", "Registry CRS listing", "GDAL/PROJ",
                  "Every EPSG, ESRI and IAU_2015 CRS terrio lists vs osr.GetCRSInfoListFromDatabase: name, "
                  "kind, deprecation, area of use and its bounds, projection method and celestial body.")
    if missing_modules("osgeo"):
        suite.skipped = "needs GDAL Python bindings"
        return suite
    code, out, err = run([sys.executable, str(SCRIPTS / "compare_crs_list_with_gdal.py"), "--terrio", ctx.terrio, "--json"])
    try:
        cases = json.loads(out)
    except json.JSONDecodeError:
        suite.error = tail(err or out)
        return suite
    for case in cases:
        suite.cases.append(Case("list-crs", case["name"], case["status"], case["detail"]))
    if code and not any(c.status == DIFFERS for c in suite.cases):
        suite.error = tail(err or out)
    return suite


def suite_perspective(ctx):
    """Native near-sided and tilted perspective, including visibility/domain limits."""
    suite = Suite("perspective", "Perspective projections", "GDAL/PROJ",
                  "20 spherical/WGS84 configurations and 2,500 geographic samples; "
                  "all aspects, horizon sides, tilt/azimuth, units and offsets. "
                  "Projected allowance 1 mm; inverse 1e-8 degrees, longitude weighted "
                  "by cos(latitude). PROJ strings and WKT2 are checked.")
    if missing_modules("osgeo"):
        suite.skipped = "needs GDAL Python bindings"
        return suite
    code, out, err = run([sys.executable, str(SCRIPTS / "compare_perspective_with_gdal.py"), ctx.data, "--terrio", ctx.terrio, "--json"])
    try:
        cases = json.loads(out)
    except json.JSONDecodeError:
        suite.error = tail(err or out)
        return suite
    for case in cases:
        suite.cases.append(Case("Perspective", case["name"], case["status"], case["detail"]))
    if code and not any(c.status == DIFFERS for c in suite.cases):
        suite.error = tail(err or out)
    return suite


def suite_igh(ctx):
    """The interrupted Goode homolosine, as PROJ strings and as GDAL's WKT, and its inverse refusals."""
    suite = Suite("igh", "Interrupted Goode homolosine", "GDAL/PROJ",
                  "8 spherical/WGS84 configurations (central meridians, units and false offsets) and "
                  "5,120 geographic samples over every zone, the sinusoidal/Mollweide boundary and each "
                  "side of the interruptions, as PROJ strings, WKT2, WKT1 and ESRI WKT1; inverse refusals "
                  "in the interruptions and past the poles. Projected allowance 1 mm; inverse 1e-8 "
                  "degrees, longitude weighted by cos(latitude).")
    if missing_modules("osgeo"):
        suite.skipped = "needs GDAL Python bindings"
        return suite
    code, out, err = run([sys.executable, str(SCRIPTS / "compare_igh_with_gdal.py"), ctx.data, "--terrio", ctx.terrio, "--json"])
    try:
        cases = json.loads(out)
    except json.JSONDecodeError:
        suite.error = tail(err or out)
        return suite
    for case in cases:
        suite.cases.append(Case("Interrupted Goode homolosine", case["name"], case["status"], case["detail"]))
    if code and not any(c.status == DIFFERS for c in suite.cases):
        suite.error = tail(err or out)
    return suite


def suite_ob_tran(ctx):
    """PROJ's general oblique transformation of projections other than longlat, and its refusals."""
    suite = Suite("ob_tran", "General oblique transformation", "GDAL/PROJ",
                  "19 spherical/WGS84 configurations of 10 rotated projections (moll, wag4, wag5, merc, eqc, sinu, ortho, "
                  "robin, lcc, utm), with the pole given in each of PROJ's three forms and a transverse "
                  "rotation, and geographic samples, as PROJ strings, WKT2 and WKT1; forward and "
                  "inverse refusals. Projected allowance 1 mm; inverse 1e-8 degrees, longitude weighted "
                  "by cos(latitude).")
    if missing_modules("osgeo"):
        suite.skipped = "needs GDAL Python bindings"
        return suite
    code, out, err = run([sys.executable, str(SCRIPTS / "compare_ob_tran_with_gdal.py"), ctx.data, "--terrio", ctx.terrio, "--json"])
    try:
        cases = json.loads(out)
    except json.JSONDecodeError:
        suite.error = tail(err or out)
        return suite
    for case in cases:
        suite.cases.append(Case("General oblique transformation", case["name"], case["status"], case["detail"]))
    if code and not any(c.status == DIFFERS for c in suite.cases):
        suite.error = tail(err or out)
    return suite


def suite_qsc(ctx):
    """The quadrilateralized spherical cube on each face, as PROJ strings and as GDAL's WKT."""
    suite = Suite("qsc", "Quadrilateralized spherical cube", "GDAL/PROJ",
                  "16 spherical/WGS84 configurations (the six cube faces, centres between faces, units "
                  "and false offsets) and 4,288 geographic samples over the whole globe and each side "
                  "of the face and area edges, as PROJ strings, WKT2, WKT1 and ESRI WKT1, and inverse "
                  "points on and beyond the face. Projected allowance 1 mm; inverse 1e-8 degrees, "
                  "longitude weighted by cos(latitude); at the antipode of the face centre, 1e-5 degrees "
                  "and 1 mm of projected residual.")
    if missing_modules("osgeo"):
        suite.skipped = "needs GDAL Python bindings"
        return suite
    code, out, err = run([sys.executable, str(SCRIPTS / "compare_qsc_with_gdal.py"), ctx.data, "--terrio", ctx.terrio, "--json"])
    try:
        cases = json.loads(out)
    except json.JSONDecodeError:
        suite.error = tail(err or out)
        return suite
    for case in cases:
        suite.cases.append(Case("Quadrilateralized spherical cube", case["name"], case["status"], case["detail"]))
    if code and not any(c.status == DIFFERS for c in suite.cases):
        suite.error = tail(err or out)
    return suite


def suite_healpix(ctx):
    """HEALPix and rHEALPix, as PROJ strings and as GDAL's and ESRI's WKT, and their inverse refusals."""
    suite = Suite("healpix", "HEALPix and rHEALPix", "GDAL/PROJ",
                  "22 spherical/WGS84/flattened configurations (central meridians, rot_xy, polar squares, "
                  "units and false offsets) and 6,600 geographic samples over the equatorial region, each "
                  "side of the polar caps' edges and the poles, as PROJ strings, WKT2, WKT1 and ESRI WKT1; "
                  "inverse refusals outside the image. Projected allowance 1 mm; inverse 1e-8 degrees, "
                  "longitude weighted by cos(latitude).")
    if missing_modules("osgeo"):
        suite.skipped = "needs GDAL Python bindings"
        return suite
    code, out, err = run([sys.executable, str(SCRIPTS / "compare_healpix_with_gdal.py"), ctx.data, "--terrio", ctx.terrio, "--json"])
    try:
        cases = json.loads(out)
    except json.JSONDecodeError:
        suite.error = tail(err or out)
        return suite
    for case in cases:
        suite.cases.append(Case("HEALPix and rHEALPix", case["name"], case["status"], case["detail"]))
    if code and not any(c.status == DIFFERS for c in suite.cases):
        suite.error = tail(err or out)
    return suite


def suite_isea(ctx):
    """ISEA, as PROJ strings and as GDAL's and ESRI's WKT, and its inverse refusals."""
    suite = Suite("isea", "Icosahedral Snyder Equal Area", "GDAL/PROJ",
                  "24 configurations on the authalic sphere of WGS 84 and on WGS 84 (both orientations, "
                  "the projected origin by lat_0 and lon_0, azi, orient_lat and orient_lon, the "
                  "dodecahedral dual and its nets, ignored resolution and aperture, units and false "
                  "offsets) and 13,344 geographic samples, as PROJ strings, WKT2, WKT1 and ESRI WKT1; "
                  "PROJ's inverse and its refusals. Projected allowance 1 mm; inverse 1e-8 degrees "
                  "(1e-5 within 0.001 degrees of a pole), longitude weighted by cos(latitude). Not "
                  "compared with a PROJ whose isea differs from PROJ 9.9.0's.")
    if missing_modules("osgeo"):
        suite.skipped = "needs GDAL Python bindings"
        return suite
    code, out, err = run([sys.executable, str(SCRIPTS / "compare_isea_with_gdal.py"), ctx.data, "--terrio", ctx.terrio, "--json"])
    try:
        cases = json.loads(out)
    except json.JSONDecodeError:
        suite.error = tail(err or out)
        return suite
    for case in cases:
        suite.cases.append(Case("ISEA", case["name"], case["status"], case["detail"]))
    if code and not any(c.status == DIFFERS for c in suite.cases):
        suite.error = tail(err or out)
    return suite


def suite_omerc_two_point(ctx):
    """The two-point oblique Mercator, as PROJ strings and as GDAL's WKT, and its refusals."""
    suite = Suite("omerc-two-point", "Two-point oblique Mercator", "GDAL/PROJ",
                  "12 spherical/WGS84 lines (both hemispheres, swapped points, across the antimeridian, "
                  "near a meridian; units and false offsets) and 1,524 geographic samples, as PROJ "
                  "strings, WKT2, WKT1 and ESRI WKT1; PROJ's invalid-parameter refusals. Projected "
                  "allowance 1 mm; inverse 1e-8 degrees, longitude weighted by cos(latitude).")
    if missing_modules("osgeo"):
        suite.skipped = "needs GDAL Python bindings"
        return suite
    code, out, err = run([sys.executable, str(SCRIPTS / "compare_omerc_two_point_with_gdal.py"), ctx.data, "--terrio", ctx.terrio, "--json"])
    try:
        cases = json.loads(out)
    except json.JSONDecodeError:
        suite.error = tail(err or out)
        return suite
    for case in cases:
        suite.cases.append(Case("Two-point oblique Mercator", case["name"], case["status"], case["detail"]))
    if code and not any(c.status == DIFFERS for c in suite.cases):
        suite.error = tail(err or out)
    return suite


def suite_projjson(ctx):
    """PROJJSON units, axes and bound transformations, with and without IDs."""
    suite = Suite("projjson", "PROJJSON CRS definitions", "GDAL/PROJ",
                  "Supported two-dimensional geographic, projected and bound definitions. "
                  "Component tolerances: 1 mm projected; 1e-8 degrees geographic.")
    if missing_modules("osgeo"):
        suite.skipped = "needs GDAL Python bindings"
        return suite
    code, out, err = run([sys.executable, str(SCRIPTS / "compare_projjson_with_gdal.py"), ctx.data, "--terrio", ctx.terrio, "--json"])
    try:
        cases = json.loads(out)
    except json.JSONDecodeError:
        suite.error = tail(err or out)
        return suite
    for case in cases:
        suite.cases.append(Case("PROJJSON", case["name"], case["status"], case["detail"]))
    if code and not any(c.status == DIFFERS for c in suite.cases):
        suite.error = tail(err or out)
    return suite


def suite_projjson_export(ctx):
    """terrio's PROJJSON export against live PROJ's PROJJSON and GDAL reading it."""
    suite = Suite("projjson-export", "PROJJSON export", "PROJ/GDAL",
                  "`SpatialRef::to_projjson` of 52 CRSs compared with PROJ's PROJJSON by meaning and read by "
                  "GDAL, which transforms points as from the original (vertical CRSs paired with WGS 84; "
                  "no grids); every IAU_2015 CRS read by GDAL with its code's coordinates, per body; and "
                  "7 misdescriptions refused for their reasons. Tolerance: 1e-8 degrees, 1 mm. Not compared: "
                  "no point the original CRS transforms.")
    if missing_modules("osgeo"):
        suite.skipped = "needs GDAL Python bindings"
        return suite
    code, out, err = run([sys.executable, str(SCRIPTS / "compare_projjson_export_with_gdal.py"), "--json"])
    try:
        cases = json.loads(out)
    except json.JSONDecodeError:
        suite.error = tail(err or out)
        return suite
    for case in cases:
        suite.cases.append(Case(case["group"], case["name"], case["status"], case["detail"]))
    if code and not any(c.status == DIFFERS for c in suite.cases):
        suite.error = tail(err or out)
    return suite


def suite_wkt1_strict_export(ctx):
    """terrio's strict WKT 1 (`--wkt1-strict`) of custom definitions, read by live PROJ."""
    suite = Suite("wkt1-strict-export", "Strict WKT 1 export", "PROJ",
                  "`SpatialRef::to_wkt1_strict` of every custom definition of "
                  "`tests/data/wkt1_strict_export.tsv` (PROJ strings, WKT 1 and 2, references, IAU_2015 "
                  "CRSs), read by PROJ (as GDAL reads a `.prj`): points around each CRS's origin "
                  "transform as from the original, within 1 mm or 1e-8 degrees; none written where "
                  "PROJ has no WKT 1 without extension. Not compared: the known differences (terrio "
                  "writes none), Halley's and Eros's projected CRSs, and CRSs PROJ transforms no "
                  "point to.")
    if missing_modules("pyproj"):
        suite.skipped = "needs pyproj"
        return suite
    code, out, err = run([sys.executable, str(SCRIPTS / "compare_wkt1_strict_with_proj.py"), "--terrio", ctx.terrio, "--json"])
    try:
        cases = json.loads(out)
    except json.JSONDecodeError:
        suite.error = tail(err or out)
        return suite
    statuses = {"identical": IDENTICAL, "within tolerance": TOLERANCE, "expected rejection": EXPECTED_REJECTION,
                "not compared": NOT_COMPARED}
    for case in cases:
        suite.cases.append(Case(case["group"], case["name"], statuses.get(case["status"], DIFFERS), case["detail"]))
    if code and not any(c.status == DIFFERS for c in suite.cases):
        suite.error = tail(err or out)
    return suite


def suite_tiff_block_tags(ctx):
    """Compare TIFF block addresses with file tables and GDAL.

    Args:
        ctx: Conformance execution context.

    Returns:
        Suite: Exact block offsets and sizes, with measured remote-read bounds.
    """
    suite = Suite("tiff-block-tags", "TIFF block metadata", "GDAL via rasterio",
                  "Classic TIFF and BigTIFF tiles/strips, planar/interleaved bands, "
                  "complex samples, internal/external overviews and real Landsat storage: "
                  "offsets and sizes match exactly. HTTP COG queries transfer less than "
                  "one quarter of the file and repeated queries send no requests.")
    missing = missing_modules("terrio", "pytest", "numpy", "rasterio", "osgeo")
    if missing:
        suite.skipped = "needs " + ", ".join(missing)
        return suite
    import rasterio
    suite.reference = f"GDAL {rasterio.__gdal_version__} via rasterio {rasterio.__version__}"
    complete, detail = _pytest_module_conformance(ctx, "test_rio_block_tags.py", expected_count=15)
    suite.cases.append(Case("TIFF", "stored block addresses", IDENTICAL if complete else DIFFERS, detail))
    return suite


def suite_geojson_crs(ctx):
    """Compare GeoJSON CRS names and projected boundary coordinates with GDAL.

    Args:
        ctx: Conformance execution context.

    Returns:
        Suite: Eight real-data comparisons, or a prerequisite skip.
    """
    suite = Suite("geojson-crs", "GeoJSON CRS names", "GDAL/OGR",
                  "Real US boundaries projected by GDAL to EPSG:32615 and ESRI:102003, "
                  "written through Layer, bytes, convert and pyogrio. CRS authority/code, "
                  "feature count and scalar attributes exact; coordinates within 1e-7 metres. "
                  "Unnamed-CRS refusal is Terrio policy, not a GDAL equivalence claim.")
    missing = missing_modules("terrio", "pytest", "osgeo", "shapely", "numpy", "geopandas")
    if missing:
        suite.skipped = "needs " + ", ".join(missing)
        return suite
    if not (Path(ctx.data) / "countries.gpkg").exists():
        suite.error = "needs countries.gpkg from scripts/fetch_test_data.sh"
        return suite
    from osgeo import gdal
    suite.reference = f"GDAL {gdal.VersionInfo('RELEASE_NAME')}"
    complete, detail = _pytest_module_conformance(
        ctx, "test_geojson_write_crs.py", selection="matches_gdal", expected_count=8)
    suite.cases.append(Case("GeoJSON", "projected US boundaries", TOLERANCE if complete else DIFFERS, detail))
    return suite


def suite_transform_batches(ctx):
    """Check single-call point failures and successful real coordinates against GDAL.

    Args:
        ctx: Conformance execution context.

    Returns:
        Suite: Batch policy regressions and real point comparisons within 1e-7 metres.
    """
    suite = Suite("transform-batches", "Mixed-validity coordinate batches", "GDAL via rasterio",
                  "61 Python checks across test_rio_transform_batch.py (22) and "
                  "test_rio_warp_domain_errors.py (39): one native call raising TransformError for "
                  "mixed-validity, out-of-domain, and non-finite rio coordinate/geometry batches "
                  "(matching rasterio on non-identity CRSs), strict native defaults, optional "
                  "infinite failed ordinates (errcheck=False), and empty/setup controls. "
                  "Two sets of 1,000 Natural Earth populated places match GDAL within 1e-7 metres, "
                  "raise in both terrio.rio and rasterio when a NaN is inserted, and preserve the "
                  "valid points under native errcheck=False. "
                  "Timing is measured separately, not asserted in conformance.")
    missing = missing_modules("terrio", "pytest", "numpy", "rasterio", "osgeo")
    if missing:
        suite.skipped = "needs " + ", ".join(missing)
        return suite
    if not (Path(ctx.data) / "ne_places/ne_10m_populated_places_simple.shp").exists():
        suite.skipped = "needs Natural Earth populated places"
        return suite
    import rasterio
    suite.reference = f"GDAL {rasterio.__gdal_version__} / PROJ {rasterio.__proj_version__} via rasterio {rasterio.__version__}"
    complete, detail = _pytest_module_conformance(ctx, "test_rio_transform_batch.py", expected_count=22)
    suite.cases.append(Case("Coordinate batches", "failure policy and real places", TOLERANCE if complete else DIFFERS, detail))
    domain_ok, domain_detail = _pytest_module_conformance(ctx, "test_rio_warp_domain_errors.py", expected_count=39)
    suite.cases.append(Case("Domain errors", "transform and transform_geom raising", TOLERANCE if domain_ok else DIFFERS, domain_detail))
    return suite


def suite_transform_bounds(ctx):
    """Compare polar and regional transformed bounds with live GDAL.

    Args:
        ctx: Conformance execution context.

    Returns:
        Suite: Bounds comparisons within 1e-8 target units, or a prerequisite skip.
    """
    suite = Suite("transform-bounds", "Transformed bounds", "GDAL via rasterio",
                  "Four polar stereographic CRSs and the northern/southern NSIDC 25 km grid "
                  "extents, EPSG:4326 and OGC:CRS84 targets, and four regional controls. "
                  "48 comparisons at 2, 21 and 40 interior edge points: pole and full longitude "
                  "limits exact, remaining bounds within 1e-8 target units. "
                  "Wrapped antimeridian bounds are outside this suite's scope.")
    missing = missing_modules("terrio", "pytest", "numpy", "rasterio")
    if missing:
        suite.skipped = "needs " + ", ".join(missing)
        return suite
    import rasterio
    suite.reference = f"GDAL {rasterio.__gdal_version__} via rasterio {rasterio.__version__}"
    complete, detail = _pytest_module_conformance(
        ctx, "test_transform_bounds_poles.py", selection="match_gdal", expected_count=48)
    suite.cases.append(Case("Bounds", "polar and regional bounds", TOLERANCE if complete else DIFFERS, detail))
    return suite


def suite_crs_parameters(ctx):
    """Compare exported projection parameters with the active rasterio GDAL oracle.

    Args:
        ctx: Conformance execution context.

    Returns:
        Suite: Forward coordinate comparisons within 1e-5 metres, or a prerequisite skip.
    """
    suite = Suite("crs-parameters", "PROJ parameter exports", "GDAL via rasterio",
                  "Nine WGS 84 projection cases: polar stereographic variants A/B, Mercator "
                  "variant B, Web Mercator and UTM. Exported PROJ strings read back by Terrio "
                  "are compared with GDAL's authority-code coordinates within 1e-5 metres.")
    missing = missing_modules("terrio", "pytest", "numpy", "rasterio")
    if missing:
        suite.skipped = "needs " + ", ".join(missing)
        return suite
    import rasterio
    suite.reference = f"GDAL {rasterio.__gdal_version__} via rasterio {rasterio.__version__}"
    code, out, err = run([sys.executable, "-m", "pytest", "-q",
                          str(ROOT / "python/tests/test_crs_proj_parameters.py") + "::test_exported_projections_match_gdal"])
    if code:
        suite.cases.append(Case("CRS", "projection export coordinates", DIFFERS, tail(err or out)))
    elif "skipped" in out:
        suite.skipped = "GDAL oracle unavailable: " + tail(out)
    else:
        suite.cases.append(Case("CRS", "projection export coordinates", TOLERANCE, tail(out)))
    return suite


def suite_geocentric(ctx):
    """XYZ conversions, units, poles, datum shifts and projected composition."""
    suite = Suite("geocentric", "Geocentric XYZ endpoints", "GDAL/PROJ",
                  "All three ordinates: 1 mm for Cartesian/projected values and heights; "
                  "1e-8 degrees for geographic angles. Includes explicit declared Helmert "
                  "pipelines where PROJ 9.8.1's geocentric BoundCRS factory drops the shift.")
    if missing_modules("osgeo"):
        suite.skipped = "needs GDAL Python bindings"
        return suite
    code, out, err = run([sys.executable, str(SCRIPTS / "compare_geocentric_with_gdal.py"), ctx.data, "--terrio", ctx.terrio, "--json"])
    try:
        cases = json.loads(out)
    except json.JSONDecodeError:
        suite.error = tail(err or out)
        return suite
    for case in cases:
        suite.cases.append(Case("XYZ", case["name"], case["status"], case["detail"]))
    if code and not any(c.status == DIFFERS for c in suite.cases):
        suite.error = tail(err or out)
    return suite


def suite_lazy_geotiff(ctx):
    """Pinned GDAL metadata, sample and external-overview regressions through Rust."""
    suite = Suite("lazy-geotiff", "Lazy GeoTIFF metadata and external overviews", "GDAL",
                  "Frozen GDAL reference checks: sample bits, nodata, band properties, RPCs, "
                  "file lists and external overview dimensions, values and masks. Exact assertions; "
                  "this suite does not regenerate reference files with the installed GDAL.")
    if not shutil.which("cargo"):
        suite.skipped = "needs cargo"
        return suite
    tests = ["external_overviews", "geotiff_nodata", "geotiff_band_metadata",
             "lazy_rpc", "lazy_sample_bits", "file_list"]
    command = ["cargo", "test", "--release", "-p", "terrio"]
    for test in tests:
        command += ["--test", test]
    code, out, err = run(command, {"TERRIO_TEST_DATA": os.path.abspath(ctx.data)})
    for name, result in re.findall(r"^test (\S+) \.\.\. (ok|FAILED)$", out, re.MULTILINE):
        suite.cases.append(Case("GeoTIFF", name, IDENTICAL if result == "ok" else DIFFERS,
                                "Pinned reference assertions passed" if result == "ok" else tail(out)))
    if not suite.cases or (code and not any(case.status == DIFFERS for case in suite.cases)):
        suite.error = tail(err or out)
    return suite


def suite_reduced_first_masks(ctx):
    """Compare reduced-first masks with GDAL's normalized control.

    Args:
        ctx: Conformance run context.

    Returns:
        Suite: Mask and external overview refresh comparisons.
    """
    suite = Suite("reduced-first-masks", "Reduced first-image TIFF masks", "GDAL normalized 0/4 control",
                  "Landsat-derived images and masks match an equivalent ordinary-first-image "
                  "GDAL control before and after bounded external refresh. GDAL 3.13.3 also "
                  "ignores first-image masks marked 5; Terrio intentionally follows the image flag.")
    missing = missing_modules("pytest", "osgeo", "numpy", "terrio")
    if missing:
        suite.skipped = "needs the Python modules " + ", ".join(missing)
        return suite
    if not (Path(ctx.data) / "landsat7.tif").is_file():
        suite.skipped = "needs landsat7.tif"
        return suite
    code, version, err = run([sys.executable, "-c",
                             "from osgeo import gdal; print(gdal.VersionInfo('RELEASE_NAME'))"])
    if code:
        suite.error = tail(err)
        return suite
    suite.reference = "GDAL " + version.strip() + " (normalized 0/4 control)"
    complete, detail = _pytest_module_conformance(ctx, "test_reduced_first_mask.py")
    suite.cases.append(Case("TIFF mask control", "Landsat normalized 0/4 control and external refresh",
                            IDENTICAL if complete else DIFFERS,
                            "Exact agreement with the normalized 0/4 GDAL control, not raw flag-5 parity. " + detail))
    return suite


def suite_crs(ctx):
    """Every EPSG CRS's transformations against GDAL's (crates/terrio-crs/tests/epsg_accuracy.rs)."""
    s = Suite(
        "crs",
        "Coordinate transformations",
        "GDAL 3.13.3 and PROJ 9.9.1 (EPSG reference points), PROJ (`gdaltransform`)",
        "50 reference points per EPSG geographic and projected CRS (the centre of its area of use "
        "and random points of it), transformed from WGS 84 (forward), 50 more back (inverse), and "
        "50 between the CRS and another whose area holds them, compared with GDAL's results, "
        "neither using datum shift grids, a case per CRS (per pair of CRSs from CRS to CRS) "
        "judged by its worst point; then "
        "projections EPSG has no code for, against PROJ "
        "(crates/terrio/tests/geostationary.rs: points from nadir to near the limb, forward "
        "within 1 mm and inverse within 1e-8°, and points the satellite cannot see refused; "
        "crates/terrio-crs/tests/ellipsoidal_projections.rs: points over the globe on WGS 84 and on "
        "a sphere, forward within 1 mm and inverse within 1e-8°, and for the gnomonic points "
        "beyond the horizon refused; crates/terrio-crs/tests/proj_strings.rs: every PROJ projection "
        "with typical parameters, on WGS 84 and on a sphere, as a PROJ string and as pyproj's "
        "WKT1_GDAL and WKT2_2019, 20 points each, matching PROJ or refused; "
        "crates/terrio-crs/tests/crs_benchmark.rs: five 91-point graticules pinned to PROJ "
        "9.10.0 development commit 5fa31c2, forward within 1 mm and inverse within "
        "1e-7 degrees with longitude weighted by cos(latitude) (1e-6 degrees at exact "
        "input poles for platform asin rounding); PROJ-refused inverse "
        "boundary points may be refused or recover the original input). "
        "Then the WKT and PROJ-string readings of opengeos/terrio#1012, against PROJ 9.8.1 "
        "(pyproj 3.8.0, no grids) in JSON fixtures: WKT 1 `AXIS` nodes (wkt1_axes.rs), WKT 1 EPSG "
        "parameter names and two UNIT nodes (wkt1_epsg_names.rs), GeoKeys other writers write, "
        "against GDAL 3.12.2 (geokeys_read_gdal.rs), WKT 2 "
        "`BOUNDCRS` (wkt2_bound.rs), Mercator variant A, unknown node keywords and NULs "
        "(wkt1_proj_reads.rs), grads and prime meridians (grads_and_prime_meridians.rs), datums "
        "known by ID or name (wkt_datum_shift.rs), WKTs PROJ does not resolve to their EPSG CRS "
        "(wkt_unresolved.rs), root codes that are not the CRS (wkt_root_code.rs), unused latitudes "
        "of world projections (wkt2_world_latitude.rs), and PROJ-string ellipsoid parameters and PROJ4 extensions "
        "(proj_ellipsoid_shape.rs, proj_ellipsoid_registry.rs), and deprecated EPSG codes by their own "
        "definition (epsg_deprecated.rs); not compared there: the known "
        "differences each row names (a scale in parts per million, ESRI ATF (Paris), PROJ's datum "
        "pivot and renamed datums, south-orientated Transverse Mercator with offsets, #1012). "
        "Identical: within 1 mm. Within tolerance: within 1 cm (forward, inverse) or 1 m (CRS to "
        "CRS, where the datum transformations GDAL picks can differ by area of use). Known "
        "differences: RRAF 1991 (EPSG:4640 and 2989), deprecated CRSs whose own datum PROJ chains "
        "through its RRAFG transformation, where terrio uses its ballpark (#153). Deprecated "
        "codes have their own definition, as in PROJ (GDAL with OSR_USE_NON_DEPRECATED=NO).",
    )
    if not shutil.which("cargo"):
        s.skipped = "needs cargo"
        return s
    if not os.path.exists(os.path.join(ctx.data, "epsg_points.tsv")):
        s.skipped = "epsg_points.tsv is missing from the test data (scripts/gen_epsg_points.py)"
        return s
    epsg_cases(s, ctx, "epsg_accuracy", "epsg_points.tsv")
    proj_cases(s)
    return s


# The PROJ definitions without an EPSG code that the tests check, by test file and test.
PROJ_CASES = {
    "polar_stereographic": {
        "polar_stereographic_inverse_refuses_nonfinite_coordinates": (
            "Polar stereographic variants A/B/C: non-finite inverse input", EXPECTED_REJECTION,
            "Terrio refuses every non-finite pair; intentionally stricter than GDAL 3.13.3, "
            "which accepts some pairs such as (0, -inf) in EPSG:3413 as a pole",
        ),
        "polar_stereographic_inverse_keeps_distant_finite_coordinates": (
            "Polar stereographic: finite distant points remain valid", NOT_COMPARED,
            "analytic limit checked, not a GDAL coordinate comparison: same-datum inverse "
            "converges to the opposite pole within 2 degrees at 1e9 m, 0.002 degrees at 1e12 m "
            "and 1e-8 degrees at 1e20 and 1e300 m",
        ),
    },
    "crs_benchmark": {
        "unterminated_quoted_proj_values_are_refused": "Malformed quoted PROJ values are refused before parameters or +init can be used, as GDAL 3.12.2 / PROJ 9.8.1",
        "web_mercator_keeps_its_origin_and_false_origin": (
            "Web Mercator (webmerc): lon_0, x_0 and y_0, without the fallback", TOLERANCE,
            "within 1e-9 degrees of GDAL 3.13.3 / PROJ 9.9.0",
        ),
        "versioned_authority_references_match_proj": (
            "Versioned EPSG URN/URL references", TOLERANCE,
            "EPSG:4326 resolution; EPSG:3857 coordinates within 1e-7 m of PROJ 9.8.1",
        ),
        "lcc_omitted_second_parallel_is_zero_in_a_crs": (
            "Lambert Conic Conformal: omitted 2nd parallel is 0 (CRS semantics), PROJ string and WKT", TOLERANCE,
            "within 1e-9 degrees of GDAL 3.13.3 / PROJ 9.9.0",
        ),
        "winkel_tripel_omitted_parallel_preserves_crs_default": (
            "Winkel Tripel: omitted lat_1 equals explicit zero (CRS semantics)", TOLERANCE,
            "omitted and explicit-zero CRS parallel give equal coordinates",
        ),
        "polar_stereographic_hemisphere_follows_lat_ts_in_a_crs": (
            "Polar stereographic: the pole is on lat_ts's side (CRS semantics), PROJ string and WKT", TOLERANCE,
            "within 1e-9 degrees of GDAL 3.13.3 / PROJ 9.9.0",
        ),
        "orthographic_roundtrips_across_origins_scales_and_rotations": (
            "Orthographic: round trips across origins, figures, scales and azimuths", TOLERANCE,
            "round trip <1e-5 degrees at the ill-conditioned limb",
        ),
        "stereographic_origins_near_a_pole_stay_accurate": (
            "Stereographic and Oblique Stereographic: origins within 1e-6 to 1e-12 degrees of a pole", TOLERANCE,
            "within the origin's shift of the pole's answer; sterea within 2 mm of GDAL 3.13.3 at lat_0=89.99999999 (PROJ: 12,714 km at 89.9999999)",
        ),
        **{
            test: (name, TOLERANCE, "forward <1 mm; inverse <1e-7 degrees, or 1e-6 at exact poles (longitude weighted by cos(latitude))")
            for test, name in {
                "mollweide": "Mollweide: pinned PROJ 9.10 operation graticule, including the finite pole approximation",
                "wagner_iv": "Wagner IV: pinned PROJ 9.10 operation graticule, including poles",
                "wagner_v": "Wagner V: pinned PROJ 9.10 operation graticule, including poles",
                "orthographic": "Orthographic: pinned PROJ 9.10 WGS84 oblique graticule, forward/inverse",
                "winkel_tripel_explicit_parallel_matches_operation_oracle": "Winkel Tripel: explicit lat_1=acos(2/pi) against PROJ's operation default",
            }.items()
        },
        "quoted_proj_string_values_read_as_in_proj": (
            "PROJ strings with values in double quotes", TOLERANCE,
            "within 1e-9 degrees of GDAL 3.13.3 / PROJ 9.9.0",
        ),
    },
    "operations": {
        "reports_the_transformation_used": "Operation report: the name and accuracy of PROJ 9.9's first candidate without grids (27700 both ways, 31467, `+towgs84`)",
        "reports_ballparks_and_no_operation": "Operation report: ballparks (4610, EGM96 without its grid) and no operation for one datum",
    },
    "crs_policy": {
        "promoted_vector_heights_match_gdal_and_keep_geometry_dimensions": (
            "Promoted vector heights and preserved geometry dimensions", TOLERANCE,
            "GDAL 3.12.2 / PROJ 9.8.1: RD New to WGS84 3D, 1e-8 degrees / 1 mm; 2D stays 2D",
        ),
    },
    "promote_to_3d": {
        "heights_of_promoted_2d_crss_go_through_the_datum_transformation": (
            "PromoteTo3D: heights of 2D CRSs through the datum transformation (RD New, sterea, sphere)", TOLERANCE,
            "within 1e-8 degrees and 1 mm of GDAL 3.13.3 after OGRSpatialReference::PromoteTo3D",
        ),
    },
    "refusal_kinds": {
        "global_latitude_of_origin_validation_matches_proj": "PROJ 9.8.1 global lat_0 validation for longlat, UTM, geocentric, Web Mercator and ob_tran",
        "strict_policy_allows_vertical_unit_conversion": (
            "Strict NAVD88 metres to US survey feet", TOLERANCE,
            "GDAL 3.12.2 / PROJ 9.8.1 under ONLY_BEST and ALLOW_BALLPARK=NO; 1e-10 height units",
        ),
        "strict_refusals_have_their_own_variants": "ONLY_BEST and ALLOW_BALLPARK refuse where GDAL 3.13.3 does without grids, horizontal and vertical (CH1903+, Tokyo, WGS 84 + EGM96)",
    },
    "geostationary": {
        "goes16_sweep_x_matches_proj": "GOES-16: `+proj=geos +h=35786023 +lon_0=-75 +sweep=x +ellps=GRS80`",
        "seviri_sweep_y_matches_proj": "Meteosat SEVIRI: `+proj=geos +h=35785831 +lon_0=0 +sweep=y +a=6378169 +b=6356583.8`",
    },
    "ellipsoidal_projections": {
        "eqc_matches_proj": "Equidistant Cylindrical: `+proj=eqc +lat_ts=30 +lat_0=10 +lon_0=-20`, WGS 84 and sphere",
        "sinu_matches_proj": "Sinusoidal: `+proj=sinu +lon_0=15`, WGS 84 and sphere",
        "bonne_matches_proj": "Bonne: `+proj=bonne +lat_1=45` and `+lat_1=-30`, WGS 84 and sphere",
        "mill_matches_proj": "Miller Cylindrical: `+proj=mill +lon_0=-90`, WGS 84 and sphere",
        "vandg_matches_proj": "Van der Grinten: `+proj=vandg`, WGS 84 and sphere",
        "vandg_keeps_its_digits_near_the_centre": (
            "Van der Grinten near the centre, where PROJ 9.9.1 loses digits", NOT_COMPARED,
            "Snyder's formulas (29-1) to (29-6) in 80 digits, not PROJ 9.9.1: forward within 1 micrometre, inverse within 1e-11 degrees",
        ),
        "gnom_matches_proj": "Gnomonic: `+proj=gnom` oblique, polar and equatorial, WGS 84 and sphere",
        "gnom_refuses_points_beyond_the_horizon": "Gnomonic near and beyond the horizon: `+proj=gnom +lat_0=40 +lon_0=-100`",
        "cass_matches_proj": "Cassini-Soldner: `+proj=cass +lat_0=48 +lon_0=10` (WGS 84 and sphere) and `+hyperbolic`",
    },
    "proj_strings": {
        "earth_wkt2_negative_axes_match_gdal": (
            "Earth WKT2 west/south geographic axes", TOLERANCE,
            "GDAL 3.12.2/PROJ 9.8.1 traditional GIS order: forward/inverse within 1e-12 degrees for west/south, south/west and north/east controls",
        ),
        "earth_meridian_and_inverse_values_match_proj": (
            "Earth meridian series and inverse normalization", TOLERANCE,
            "nine pinned GDAL 3.12.2/PROJ 9.8.1 points: UTM 10N, equidistant conic and sinusoidal; forward <1 micrometre, inverse <1e-11 degrees",
        ),
        "proj_strings_match_proj_or_are_refused": "Every PROJ projection as a PROJ string (117, WGS 84 and sphere): matches PROJ or is refused",
        "unsupported_projections_are_refused_in_every_encoding": "The projections terrio does not implement, refused as WKT too",
        "pyproj_wkt_matches_proj": "The same CRSs as pyproj's WKT1_GDAL and WKT2_2019 (known differences: #119, #156)",
        "own_wkt_reads_back_as_the_same_crs": "The same CRSs through the WKT terrio writes, read back by terrio",
        "longlat_longitudes_are_relative_to_lon_0": "Geographic PROJ strings with `+lon_0` (`longlat`, `latlong`, `+pm`, `+towgs84`): seven GDAL 3.13.3 points",
    },
    # The WKT and PROJ-string readings of opengeos/terrio#1012, against PROJ 9.8.1 (pyproj 3.8.0, no grids).
    "wkt1_epsg_names": {
        "epsg_parameter_names_in_wkt1_are_read_as_proj_reads_them": (
            "WKT 1 with EPSG parameter names, and two UNIT nodes (12 cases)", IDENTICAL,
            "PROJ 9.8.1 (pyproj 3.8.0): within 1 mm, or refused as PROJ refuses",
        ),
    },
    "geokeys_read_gdal": {
        "user_defined_geokeys_are_read_as_gdal_reads_them": (
            "GeoKeys as other writers write them: user-defined projected CRSs, a projected code alone or with its unit, "
            "ellipsoids, datums and prime meridians by code (28 cases)", TOLERANCE,
            "GDAL 3.12.2 (libgeotiff GTIFFetchProjParms, GTIFGetDefn): within 1 mm",
        ),
    },
    "operation_names": {
        "registered_concatenations_are_named_as_proj_names_them": (
            "operation_at names of registered concatenations (NTF (Paris), Greek, MGI (Ferro)...)", IDENTICAL,
            "PROJ 9.9.0 (pyproj 3.8.0, get_last_used_operation): the same names, both ways",
        ),
        "ballparks_are_named_as_proj_names_them": (
            "operation_at names of ballparks, between CRSs of one or of different prime meridians", IDENTICAL,
            "PROJ 9.9.0 (pyproj 3.8.0, get_last_used_operation): the same names, both ways",
        ),
        "ballparks_keep_crs_names_that_hold_a_plus_whole": (
            "operation_at names of ballparks between CRSs whose names hold ' + '", IDENTICAL,
            "PROJ 9.9.0 (pyproj 3.8.0): the same names, the inverted step quoted",
        ),
        "a_vertical_ballpark_of_an_empty_name_follows_the_horizontal_step": (
            "operation_at name of a ballpark vertical transformation of an empty-named vertical CRS",
            IDENTICAL,
            "PROJ 9.9.0 (pyproj 3.8.0): the same name, after the horizontal ballpark",
        ),
        "vertical_ballparks_are_named_as_proj_names_them": (
            "operation_at names of ballpark vertical transformations, between vertical CRSs or to"
            " and from geographic 3D CRSs, and their order",
            IDENTICAL,
            "PROJ 9.9.0 (pyproj 3.8.0, get_last_used_operation): the same names, in the same order",
        ),
    },
    "proj_edge_values": {
        "longitudes_beyond_ten_radians_are_refused_into_a_shift_or_projection": (
            "Longitudes beyond 10 radians", TOLERANCE, "PROJ 9.9.0: refused into a shift or projection, kept through a ballpark",
        ),
        "conversion_parameters_near_an_integer_are_that_integer": (
            "Conversion parameters within 1e-8 of an integer", TOLERANCE, "PROJ 9.9.0: within 1e-9 m",
        ),
        "krovak_refuses_another_cone_axis": (
            "Krovak's +alpha (co-latitude of the cone axis)", TOLERANCE, "PROJ 9.9.0: within 1 mm; another refused",
        ),
        "the_ellipsoidal_cea_inverse_fails_past_the_pole_line": (
            "Ellipsoidal cea inverse past the pole line", TOLERANCE, "PROJ 9.9.0: refused (NaN); within 1e-9 degrees",
        ),
        "the_krovak_inverse_keeps_a_false_easting_other_than_the_northing": (
            "Krovak inverse with a false easting other than the false northing", TOLERANCE,
            "PROJ 9.9.1: within 1e-9 degrees (PROJ up to 9.9.0 swaps them, OSGeo/PROJ#4915)",
        ),
        "the_ellipsoidal_orthographic_inverse_follows_alpha_and_k": (
            "Ellipsoidal orthographic inverse with +alpha and +k", TOLERANCE,
            "PROJ 9.9.1: within 1e-9 degrees (PROJ up to 9.9.0 fails or finds another point, OSGeo/PROJ#4916)",
        ),
        "spherical_transverse_mercator_keeps_precision_near_the_equator": (
            "Spherical Transverse Mercator within 1e-7 degrees of the equator", TOLERANCE,
            "PROJ 9.9.1: easting within 1e-6 m, northing within 1e-12 m (PROJ up to 9.9.0 gives a northing of 0, OSGeo/PROJ#4945)",
        ),
        "polar_laea_has_polar_axes_and_a_vertical_crs_no_body": (
            "Polar LAEA axis order, vertical CRS body", IDENTICAL, "PROJ 9.9.0 (pyproj 3.8.0)",
        ),
        "over_keeps_longitudes_past_the_antimeridian": (
            "+over in Eckert IV and Van der Grinten", TOLERANCE, "PROJ 9.9.0: within 1e-9",
        ),
    },
    "wkt_axes_and_units": {
        "a_wkt1_geographic_crs_follows_its_axis_directions": (
            "WKT 1 GEOGCS AXIS directions (west, south, in their order)", TOLERANCE, "PROJ 9.9.0 (always_xy): within 1e-9 degrees",
        ),
        "wkt2_parameters_without_a_unit_are_in_degrees_and_metres": (
            "WKT 2 conversion parameters without a unit", TOLERANCE, "PROJ 9.9.0: within 1e-9 degrees",
        ),
        "south_orientated_transverse_mercator_in_wkt1_is_westing_first": (
            "South-orientated Transverse Mercator in WKT 1, whatever its AXIS", TOLERANCE, "PROJ 9.9.0 (always_xy): within 1 mm",
        ),
    },
    "wkt1_axes": {
        "projected_axes_are_read_and_written_as_proj_does": (
            "WKT 1 projected CRSs with `AXIS` nodes in every direction and order (54 cases)", IDENTICAL,
            "PROJ 9.8.1 (pyproj 3.8.0, no grids): within 1 mm; `+axis` of `to_proj4()` as PROJ's",
        ),
        "geographic_and_bound_exports_match_proj": "WKT 2 export: geographic CS axes omitted, also under a BOUNDCRS, as PROJ 9.8.1",
        "wkt2_exports_follow_geographic_and_method_axis_rules": (
            "WKT 2 export: method-defined projected axes kept, as PROJ 9.8.1", IDENTICAL,
            "PROJ 9.8.1: a point on a west-counted Mars CRS within 1e-10 degrees",
        ),
    },
    "proj_string_strict": {
        "angles_are_read_as_proj_reads_them": (
            "PROJ-string angles: D, °, implied minutes and seconds, radians with a hemisphere, trailing text (29 cases)", TOLERANCE,
            "PROJ 9.8.1 (pyproj 3.8.0): within 1 mm, or refused as PROJ refuses",
        ),
        "names_proj_does_not_know_are_refused": (
            "Unknown ellipsoid, datum, units and vunits names, and vto_meter values, false origins of nan or inf (28 cases)", TOLERANCE,
            "PROJ 9.8.1 (pyproj 3.8.0): within 1 mm, or refused as PROJ refuses",
        ),
        "a_wkt_proj4_extension_is_read_as_a_pipeline_step": (
            "WKT PROJ4 extensions with unreadable values, angle prefixes, fractions and unknown names (14 cases: 9 read, 5 refused)", TOLERANCE,
            "PROJ 9.8.1 (pyproj 3.8.0): within 1 mm",
        ),
        "an_overflowing_angle_is_refused_and_a_fraction_reads_beside_a_geoid": (
            "An angle of 1e400, and a PROJ4 extension's vto_meter fraction or negative value with geoidgrids, an overflow in an extension, and empty values (8 cases)", TOLERANCE,
            "PROJ 9.8.1 (pyproj 3.8.0): 1e400, -1 and empty mapped values refused; the fraction and robin read, within 1 mm",
        ),
        "an_unknown_ellipsoid_is_ignored_beside_a_sphere_radius_only": (
            "+ellps beside +R, refused beside +a (3 cases)", TOLERANCE,
            "PROJ 9.8.1 (pyproj 3.8.0): within 1 mm, or refused as PROJ refuses",
        ),
    },
    "esri_datum_altered_ellipsoid": {
        "an_esri_datum_on_an_altered_ellipsoid_keeps_its_transformation": (
            "Esri D_Monte_Mario on an International 1924 of another axis (3 points)", TOLERANCE,
            "PROJ 9.8.1 (pyproj 3.8.0, no grids): Monte Mario to WGS 84 (4) on the file's ellipsoid, within 1e-9°",
        ),
        "esri_datums_on_altered_ellipsoids_keep_their_transformations": (
            "Esri OSGB 1936, ED50 and Tokyo on an ellipsoid 88 m shorter", TOLERANCE,
            "PROJ 9.8.1 (pyproj 3.8.0, no grids): the datum's transformation on the file's ellipsoid, within 1e-9°",
        ),
        "a_datum_found_by_its_name_keeps_its_missing_grids_for_only_best": (
            "Esri OSGB 1936 on an altered Airy, no grids: refused under ONLY_BEST (OSTN15 missing)", EXPECTED_REJECTION,
            "PROJ 9.8.1 (pyproj 3.8.0, no grids): refused under only_best; the Helmert otherwise, within 1e-9°",
        ),
        "a_datum_on_an_altered_ellipsoid_is_found_by_its_name_only_as_proj_finds_it": (
            "Datum names PROJ finds (underscores, D_) or not (spaces, EPSG alias) on an altered ellipsoid (9 cases)", IDENTICAL,
            "PROJ 9.8.1 (pyproj 3.8.0, no grids): shifted or ballpark as PROJ",
        ),
        "a_null_transformation_on_another_ellipsoid_is_applied_geocentrically": (
            "Esri TWD97, RDN2008, IGM95 and MAGNA-SIRGAS on other ellipsoids, and TWD97 on its own: name, flag, point and height", TOLERANCE,
            "PROJ 9.8.1 (pyproj 3.8.0, no grids): within 1e-9°",
        ),
        "null_transformations_on_another_ellipsoid_stop_where_proj_stops": (
            "ETRF89 and D_GR96 (geocentric), NAD83(CSRS)v6 and Greenland_1996 with GR96's ID (kept) on GRS 1980 88 m shorter", TOLERANCE,
            (
                "PROJ 9.8.1 (pyproj 3.8.0, no grids): within 1e-9°; known difference: PROJ reports NAD83(CSRS)v6 as a ballpark "
                "before its registered operation, terrio by the operation alone (opengeos/terrio#1012 item 56)"
            ),
        ),
    },
    "wkt_root_code": {
        "a_wkt_is_read_by_its_nodes_not_its_root_code": (
            "WKT root code not the CRS of its nodes, and an ESRI name on another datum, with controls (34 cases)", IDENTICAL,
            "PROJ 9.8.1 (pyproj 3.8.0, no grids): within 1 mm, or refused as PROJ refuses; a declared code that is not the CRS not kept",
        ),
        "an_unread_method_under_another_code_is_refused": (
            "WKT 2 of a method terrio does not read (Belgian Lambert 72) declaring another code", EXPECTED_REJECTION,
            "refused, not read as the code; PROJ 9.8.1 reads its content (#1012 item 43)",
        ),
    },
    "wkt2_world_latitude": {
        "an_unused_latitude_of_a_world_projection_is_ignored": (
            "WKT 2 world projections with an unused latitude of natural origin (10 cases)", IDENTICAL,
            "PROJ 9.8.1 (pyproj 3.8.0): PROJ string and point within 1 mm",
        ),
    },
    "south_orientated_offsets": {
        "a_negative_transverse_mercator_scale_without_offsets_is_south_orientated": (
            "ESRI's Lo zones and other negative Transverse Mercator scales without offsets, ESRI and GDAL WKT 1", TOLERANCE,
            "PROJ 9.9.0 (pyproj 3.8.0): within 1 mm; refused with offsets or north-east axes, as PROJ refuses them",
        ),
        "south_orientated_transverse_mercator_subtracts_its_offsets": (
            "South-orientated Transverse Mercator with a false easting and northing", NOT_COMPARED,
            (
                "PROJ 9.8.1 refuses it; checked against EPSG method 9808 (W = FE - x, S = FN - y) from "
                "the placement without offsets, which matches PROJ"
            ),
        ),
    },
    "wkt2_bound": {
        "bound_crss_place_points_as_proj_does": (
            "WKT 2 BOUNDCRS to WGS 84 and to another CRS (ED50, OSGB36), over WKT 2 and WKT 1 source CRSs", IDENTICAL, "PROJ 9.8.1 (pyproj 3.8.0, no grids): within 1 mm",
        ),
        "the_bound_transformation_is_undone_the_other_way": (
            "WKT 2 BOUNDCRS: the shift undone from a CRS on the target's datum", IDENTICAL, "PROJ 9.8.1 (pyproj 3.8.0, no grids): within 1 mm",
        ),
        "only_best_transforms_a_bound_crs_as_proj_does": (
            "WKT 2 BOUNDCRS under ONLY_BEST", IDENTICAL, "PROJ 9.8.1 (pyproj 3.8.0, no grids): within 1 mm",
        ),
        "a_time_specific_helmert_transformation_is_refused_and_rates_are_left_out": (
            "WKT 2 BOUNDCRS: time-specific Helmert refused, time-dependent rates left out", IDENTICAL,
            "PROJ 9.8.1 (pyproj 3.8.0): refused; within 1 mm",
        ),
        "a_bound_crs_without_its_transformation_is_refused": (
            "WKT 2 BOUNDCRS without its transformation refused", IDENTICAL, "PROJ 9.8.1 (pyproj 3.8.0): refused",
        ),
        "a_wgs84_target_is_known_by_any_datum_keyword": (
            "WKT 2 BOUNDCRS: WGS 84 target by `DATUM`, `GEODETICDATUM` or `TRF`", IDENTICAL, "PROJ 9.8.1 (pyproj 3.8.0, no grids): within 1 mm",
        ),
        "a_scale_difference_in_parts_per_million_is_read_in_that_unit": (
            "WKT 2 BOUNDCRS: scale difference in parts per million", NOT_COMPARED,
            (
                "known difference: PROJ 9.8.1 reads an abridged transformation's scale as a ratio whatever its unit; "
                "terrio reads it in its unit"
            ),
        ),
        "an_exact_or_evaluation_point_shift_to_an_unread_target_is_left_out": (
            "WKT 2 BOUNDCRS: a full-matrix or evaluation-point shift to a target terrio cannot convert", NOT_COMPARED,
            "left out with its WKT 1 target, as PROJ 9.9.0 leaves it out: placed as the source CRS alone",
        ),
        "a_wkt1_target_is_chained_through_its_own_transformations": (
            "WKT 2 BOUNDCRS to a WKT 1 GEOGCS target (ESRI's D_Monte_Mario, or with its codes)", TOLERANCE,
            "PROJ 9.9.0 (no grids): within 1 mm; the shift then Monte Mario to WGS 84 (4), and back; with a TOWGS84 on the "
            "target, its ballpark",
        ),
        "an_unapplied_transformation_method_is_refused": (
            "WKT 2 BOUNDCRS: a transformation method terrio does not apply", EXPECTED_REJECTION,
            "PROJ 9.8.1 (pyproj 3.8.0): unknown names refused; Molodensky applied, refused rather than left out",
        ),
        "an_unreadable_shift_to_another_crs_is_refused": (
            "WKT 2 BOUNDCRS: a Helmert transformation terrio cannot read", EXPECTED_REJECTION,
            "refused rather than left out, which would place points unshifted",
        ),
    },
    "wkt1_proj_reads": {
        "wkt_read_by_proj_places_points_as_proj_does": (
            "WKT 1/2 PROJ reads: Mercator variant A and nodes of unknown keywords (26 cases)", IDENTICAL, "PROJ 9.8.1 (pyproj 3.8.0, no grids): within 1 mm, or 1e-9 degrees",
        ),
        "wkt_read_by_proj_exports_proj_strings_as_proj_does": (
            "WKT 1/2 PROJ reads: the PROJ string is PROJ 9.8.1's", IDENTICAL,
            "PROJ 9.8.1: the same parameters, numeric values within a relative 1e-12",
        ),
        "wkt_read_by_proj_is_identified_as_proj_identifies_it": "WKT 1/2 PROJ reads: identified as the EPSG code PROJ 9.8.1 identifies",
        "wkt_refused_by_proj_is_refused": (
            "WKT keywords with a space, vertical tab, NUL or unclosed quote", EXPECTED_REJECTION, "refused as PROJ 9.8.1 refuses them",
        ),
        "makassar_neiez_goes_to_wgs84_as_in_proj": (
            "ESRI `.prj` Makassar / NEIEZ (EPSG:3002, Mercator variant A) to WGS 84", IDENTICAL, "PROJ 9.8.1 (pyproj 3.8.0, no grids): within 1e-8 degrees",
        ),
        "mercator_variant_a_with_a_latitude_of_origin_is_refused_as_in_proj": (
            "EPSG Mercator (variant A) with a latitude of origin", EXPECTED_REJECTION,
            "PROJ 9.8.1 reads it but neither transforms it nor writes a PROJ string",
        ),
        "a_nul_in_a_projjson_name_is_read_as_in_proj": (
            "PROJJSON with a NUL in a name; raw NUL ends the text", IDENTICAL, "PROJ 9.8.1 C API: within 1e-3 m",
        ),
        "geoascii_params_end_at_their_first_nul": "GeoAsciiParamsTag ends at its first NUL, as GDAL 3.12.1 reads it",
        "geoascii_params_are_read_per_key_and_need_the_tag": "GeoAsciiParamsTag keys read per key, non-UTF-8 bytes as U+FFFD, as GDAL 3.12.1",
        "a_stored_wkt_is_written_for_files_with_names_cut_at_a_nul": "Stored WKT written for files with names cut at a NUL, as PROJ 9.8.1 gives such a name",
    },
    "grads_and_prime_meridians": {
        "crss_in_grads_place_points_as_proj_does": (
            "WKT 1/2 in grads and with prime meridians: NTF (Paris), ATF (Paris), Krovak, Ferro, Lisbon (116 cases)", IDENTICAL,
            "PROJ 9.8.1 (pyproj 3.8.0, no grids): within 1 mm, or 1e-9 of an angular unit",
        ),
        "prime_meridians_within_1e_10_radians_of_paris_are_paris": (
            "Prime meridians within 1e-10 radians of Paris, Copenhagen and Greenwich", IDENTICAL, "PROJ 9.8.1: within 1e-12 degrees",
        ),
        "paris_is_written_as_proj_writes_it": (
            "NTF (Paris) Lambert II: Paris written as PROJ 9.8.1 writes it (PROJ string, WKT 1, PROJJSON, GeoKeys)", IDENTICAL,
            "PROJ 9.8.1: within 1e-12 degrees",
        ),
        "a_prime_meridian_unit_without_its_size_is_refused": (
            "WKT 2 prime meridian unit without its size", EXPECTED_REJECTION, "refused as PROJ 9.8.1 refuses it",
        ),
        "esri_atf_paris_is_identified_as_its_code": (
            "ESRI ATF (Paris) and Nord de Guerre identified as EPSG:4901 and 27500", NOT_COMPARED,
            (
                "known difference: PROJ's transformation of the bare ESRI WKT applies the Paris meridian twice (IGNF chain); "
                "terrio places it as PROJ places the code, within 1 mm"
            ),
        ),
    },
    "wkt_datum_shift": {
        "datums_known_by_id_or_esri_name_are_shifted_as_proj_does": (
            "WKTs whose datum is known by its EPSG ID or ESRI name, to WGS 84 (180 cases)", IDENTICAL, "PROJ 9.8.1 (pyproj 3.8.0, no grids): within 1 mm",
        ),
        "wkts_proj_does_not_resolve_are_placed_through_other_datums_as_proj_does": (
            "WKTs PROJ places through other datums than their code's", IDENTICAL, "PROJ 9.8.1 (pyproj 3.8.0, no grids): within 1 mm",
        ),
        "a_wkt_proj_places_by_its_datum_pivot_is_placed_as_proj_does": (
            "EPSG:7373's ESRI WKT 1 (ONGD14), which PROJ places by its datum pivot", IDENTICAL,
            "PROJ 9.8.1 (pyproj 3.8.0, no grids): within 1 mm, through the datum's geocentric CRSs' transformation",
        ),
    },
    "wkt_unresolved": {
        "wkts_proj_does_not_resolve_are_placed_as_proj_does": (
            "WKTs PROJ does not resolve to their EPSG CRS: ESRI, renamed, on a renamed datum, WKT 2 without IDs (1,120 cases)", IDENTICAL,
            "PROJ 9.8.1 (pyproj 3.8.0, no grids): within 1 mm",
        ),
        "a_crs_with_an_unknown_authority_is_placed_by_its_datum_pivot": (
            "ONGD14 renamed with an ID of an authority PROJ does not know (AUTHORITY[\"LOCAL\",\"1\"])", TOLERANCE,
            "PROJ 9.9.0 (pyproj 3.8.0, no grids): within 1 mm, by the first CRS of its datum with transformations (opengeos/terrio#1012, item 7)",
        ),
        "transformations_framed_by_the_ballpark_are_refused_with_it": (
            "renamed Monte Mario (Rome), Tokyo 1892 and Georgia Geodetic Datum with ALLOW_BALLPARK=NO", IDENTICAL,
            "PROJ 9.9.0 (pyproj, no grids, allow_ballpark=False): within 1 mm, and no operation for the Georgia datum",
        ),
    },
    "compound_heights": {
        "compound_crss_are_placed_as_proj_places_them": (
            "EPSG compound CRSs to and from WGS 84 (3D, geocentric, 2D) and between compound CRSs of one horizontal CRS, without grids (1,768 cases)",
            TOLERANCE, "PROJ 9.9.1 (pyproj, no grids): within 1 mm, heights too, Belfast height to Malin Head height (1) outside its area, which PROJ runs as the only operation",
        ),
        "heights_through_the_ballpark_make_every_transformation_of_unknown_accuracy": (
            "EPSG:7405 from WGS 84 (3D) and (2D): the point, in 2D too, and the operation's accuracy and ballpark flag", IDENTICAL,
            "PROJ 9.9.0 (pyproj, no grids): within 1 mm",
        ),
        "heights_through_the_ballpark_are_refused_with_it": (
            "EPSG:7405 and EPSG:5707 from WGS 84 (3D) with ALLOW_BALLPARK=NO and ONLY_BEST=YES", IDENTICAL,
            "PROJ 9.9.0 (pyproj, no grids): no operation, and no point",
        ),
        "a_compound_crs_on_a_datum_without_code_is_placed_by_the_ballpark": (
            "British National Grid's projection on a datum without code, with ODN heights, from WGS 84 (3D) and (2D)", IDENTICAL,
            "PROJ 9.9.0 (pyproj, no grids): within 1 mm, PROJ's ballparks",
        ),
        "registered_no_step_geoid_models_report_their_accuracy": (
            "Saba's registered no-step geoid model reports its declared accuracy with and without ALLOW_BALLPARK=NO", IDENTICAL,
            "EPSG operation 4679: 0.2 m accuracy, not ballpark; independently checked with PROJ 9.7.1",
        ),
        "only_best_keeps_ballpark_height_operation_order": (
            "WGS 84 (3D) to British National Grid + Fao height retains the ballpark-height ordering with ONLY_BEST=YES", IDENTICAL,
            "PROJ 9.7.1, no grids: OSGB36 to WGS 84 (3), within 1 mm, with or without ONLY_BEST=YES",
        ),
        "ballpark_heights_list_the_geographic_ballpark_too": (
            "NTF (Paris), NTF, DHDN and WGS 72 compound CRSs to and from WGS 84 (3D), geocentric and ED50 + EGM2008,"
            " outside and inside their transformations' areas",
            TOLERANCE, "PROJ 9.9.0 (pyproj, no grids): within 1 mm, PROJ's geographic ballpark outside the areas",
        ),
    },
    "null_transformations": {
        "geographic_null_operations_preserve_coordinate_bits": (
            "SIRGAS 2000 and WGS 84: exact longitude and latitude in both directions",
            IDENTICAL, "Frozen GDAL 3.13.3 / PROJ 9.9.0 reference (offline): bit for bit, including negative zero and strict operation selection",
        ),
        "geographic_datum_shifts_still_change_coordinates": (
            "ED50 to WGS 84: datum shift at 10° E, 45° N",
            TOLERANCE, "Frozen GDAL 3.13.3 / PROJ 9.9.0 reference (offline): within 1e-10 degrees",
        ),
        "geographic_null_operations_preserve_horizontal_bits_in_3d": (
            "SIRGAS 2000 3D to WGS 84 2D and 3D, and NAVD88 metres to US survey feet",
            TOLERANCE, "Frozen GDAL 3.13.3 / PROJ 9.9.0 reference (offline): horizontal bits and unchanged height exact, converted height within 1e-10 US survey feet",
        ),
        "geographic_null_operations_still_convert_units_meridians_and_axes": (
            "WGS 84 with grads, the Paris prime meridian, or a west-positive axis to EPSG:4326",
            TOLERANCE, "Frozen GDAL 3.13.3 / PROJ 9.9.0 reference (offline): within 1e-10 degrees",
        ),
        "null_transformations_are_named_not_ballparks": (
            "EPSG null transformations (SWEREF99, ETRS89, NZGD2000, REGVEN, SIRGAS 2000 to WGS 84) and their concatenations: name, accuracy, ballpark flag",
            IDENTICAL, "PROJ 9.8.1 (pyproj 3.8.0): proj_trans_get_last_used_operation's name and accuracy",
        ),
        "a_wkt2_projected_crs_on_a_null_transformation_datum_is_not_a_ballpark": (
            "SWEREF99 TM as WKT 2 without its ID, to WGS 84: the null transformation, not a ballpark",
            IDENTICAL,
            (
                "PROJ 9.8.1 (pyproj 3.8.0): proj_trans_get_last_used_operation's name to WGS 84; known difference from WGS 84: "
                "PROJ adds \"+ SWEREF99 TM\", terrio leaves the projection unnamed"
            ),
        ),
    },
    "proj_ellipsoid_shape": {
        "ellipsoid_parameters_are_read_as_proj_reads_them": (
            "PROJ strings with `+R`, `+ellps`, `+datum`, `+a`, `+b`, `+rf`, `+f`, `+es`, `+e` and spherification flags (484 cases)",
            IDENTICAL, "PROJ 9.8.1 (pyproj 3.8.0, no grids): within 1 mm and the ellipsoid's axes within 1e-3 m",
        ),
        "a_wkt_proj4_extension_is_computed_on_as_a_pipeline_step": (
            "WKT `EXTENSION[\"PROJ4\", ...]` computed on as a PROJ pipeline step (27 cases)", IDENTICAL, "PROJ 9.8.1 (pyproj 3.8.0, no grids): within 1 mm",
        ),
        "a_written_wkt_reads_back_as_its_proj_string": (
            "terrio's WKT of a PROJ string read back by PROJ", IDENTICAL, "PROJ 9.8.1 (pyproj 3.8.0, no grids): within 1 mm",
        ),
        "wkt_writes_the_crs_ellipsoid_under_a_spherification_flag": "WKT 1 of a PROJ string with a spherification flag: the CRS's ellipsoid, as PROJ 9.8.1 writes it",
        "a_null_grid_is_no_shift_and_keeps_the_datum": (
            "`+nadgrids=@null` beside `+datum` and `+towgs84`", IDENTICAL, "PROJ 9.8.1: within 1e-9 degrees",
        ),
        "projjson_is_refused_on_another_figure": (
            "PROJJSON of a CRS that would describe another figure", EXPECTED_REJECTION,
            "refused where PROJ 9.8.1 writes another ellipsoid than the CRS computes on",
        ),
    },
    "proj_ellipsoid_registry": {
        "registry_proj_strings_keep_their_ellipsoids": (
            "EPSG and ESRI registry PROJ strings keep their WKT's ellipsoid", IDENTICAL, "within 1e-6 m",
        ),
    },
    "vertical_axis": {
        "codes_give_their_vertical_crs_axis_as_proj": (
            "Vertical CRS unit, direction and code of EPSG codes and A+B compounds (heights in metres,"
            " US survey and international feet, depths)", TOLERANCE,
            "PROJ 9.9.0 (pyproj axis_info): same code and direction, unit within 1e-12; None without a vertical CRS",
        ),
        "wkt_gives_its_vertical_crs_axis_as_proj": (
            "Vertical axis of WKT 1, WKT 2 and ESRI VERTCS (alone and after a horizontal CRS)", TOLERANCE,
            "PROJ 9.9.0: same code and direction, unit within 1e-12, also through PROJJSON",
        ),
        "geoid_grid_proj_strings_give_their_vertical_unit_as_proj": (
            "Vertical unit of PROJ strings with +geoidgrids and +vunits", TOLERANCE,
            "PROJ 9.9.0: unit within 1e-12, up, no code",
        ),
        "a_proj_string_beside_a_vertical_wkt_defines_axis_order_body_and_axes": (
            "A PROJ string beside a vertical WKT defines the vertical axis", IDENTICAL,
            "PROJ 9.9.0 reading of the PROJ string: metres, up, no code",
        ),
    },
    "geodetic_3d": {
        "custom_shift_beside_geocentric_keeps_chain_height": (
            "Custom 2D datum shift through WGS 84 into PZ-90 and PZ-90.11, forward and reverse", TOLERANCE,
            "PROJ 9.7.1 (offline): within 1 mm; height kept across the WGS 84 chain before geocentric prelegs",
        ),
        "custom_datum_beside_geocentric_keeps_hub_height": (
            "Custom OSGB datum through the WGS 84 hub into PZ-90, forward and reverse", TOLERANCE,
            "PROJ 9.7.1 (offline): ellipsoidal height preserved within 1 mm",
        ),
        "custom_shift_beside_geographic_3d_keeps_chain_height": (
            "Custom 2D datum shift through WGS 84 into ETRS89 geographic 3D, forward and reverse", TOLERANCE,
            "PROJ 9.7.1 (offline): ellipsoidal height preserved within 1 mm",
        ),
        "geodetic_3d_crss_are_placed_as_proj_places_them": (
            "EPSG geocentric and geographic 3D CRSs from and into WGS 84 (2D) and (3D) (2,140 cases)", TOLERANCE,
            "PROJ 9.9.1 (no grids): within 1 mm; heights kept through the datum shift beside WGS 84 (2D); PROJ's "
            "transformations for each direction (GDA94 (geocentric), ONGD14, LUREF)",
        ),
        "heights_beside_wgs_84_2d_are_kept_through_the_shift": (
            "Heights beside a CRS without heights kept through the datum shift (PZ-90, WGS 72BE, PZ-90.11, chains from OSGB36)", TOLERANCE,
            "PROJ 9.9.0 (no grids): within 1 mm",
        ),
        "heights_are_kept_through_a_prime_meridian_chain": (
            "ETRS89 (3D) to and from NTF (Paris), Lambert zone II, S-JTSK (Ferro), MGI (Ferro),"
            " Monte Mario (Rome) and NTF (Paris) + EGM96: heights through a prime meridian chain",
            TOLERANCE, "PROJ 9.9.0 (pyproj, no grids): within 1 mm, heights kept",
        ),
    },
    "epsg_deprecated": {
        "deprecated_codes_are_placed_by_their_own_definition_as_proj_does": (
            "Deprecated EPSG CRSs by their own definition (501 cases)", TOLERANCE,
            "PROJ 9.9.1 (pyproj 3.8.0, no grids): within 1 mm (1e-8 degrees geographic)",
        ),
        "replacements_are_those_proj_lists": "Deprecated EPSG CRSs: their replacements are PROJ 9.9.1's, GDAL's substitution of a single one",
        "codes_proj_cannot_transform": (
            "Deprecated EPSG CRSs PROJ cannot transform (8 cases)", NOT_COMPARED,
            "PROJ 9.9.1 refuses them; terrio refuses the 6 it cannot write as PROJ strings and transforms the RRAF 1991 "
            "geocentric CRSs (EPSG:4384, 4972) by their datum's ballpark",
        ),
        "geokeys_of_deprecated_codes_read_as_their_own_definition": (
            "Deprecated EPSG CRSs GDAL substitutes are written to GeoKeys by an identical replacement or as WKT", IDENTICAL,
            "PROJ 9.8.1 (pyproj 3.8.0, no grids): EPSG:4855's keys read back within 1 mm; GDAL 3.12 reads a code with a single "
            "replacement as the replacement; EPSG:6986's WKT is read 0.3 m from PROJ (opengeos/terrio#1012, item 19)",
        ),
        "geokeys_of_deprecated_codes_read_as_gdal_reads_them": (
            "GeoKeys giving a deprecated projected code read as GDAL reads them", IDENTICAL,
            "GDAL 3.12.2: a single replacement's CRS (EPSG:4855 as 5105, 2036 as 2953, 3752 as 3994), another code its own (2191)",
        ),
        "ntm_zone_5_keeps_its_own_false_origin": (
            "EPSG:4855 (deprecated ETRS89 / NTM zone 5) keeps its own false origin", IDENTICAL, "PROJ 9.8.1 (pyproj 3.8.0, no grids): within 1 mm",
        ),
    },
}


def proj_cases(s):
    """Runs the tests of projections EPSG has no code for and adds a case per definition.

    Args:
        s: The suite the cases go to.
    """
    group = "CRS references and projection definitions"
    for file, tests in PROJ_CASES.items():
        package = "terrio" if file in {"geostationary", "crs_policy"} else "terrio-crs"
        features = [] if package == "terrio" else ["--features", "wbprojection-fallback"]
        code, out, err = run(["cargo", "test", "--release", "-p", package, *features, "--test", file])
        first_case = len(s.cases)
        for test, description in tests.items():
            name, status, detail = (description, IDENTICAL, "") if isinstance(description, str) else description
            m = re.search(rf"^test {test} \.\.\. (\w+)$", out, re.M)
            if not m:
                s.cases.append(Case(group, name, DIFFERS, "the test did not run: " + tail(err or out, 3)))
            elif m.group(1) == "ok":
                s.cases.append(Case(group, name, status, detail))
            else:
                s.cases.append(Case(group, name, DIFFERS, "differs from PROJ"))
        if code != 0 and not any(case.status == DIFFERS for case in s.cases[first_case:]):
            s.cases.append(Case(group, f"{file}: Cargo test process", DIFFERS, tail(err or out, 5)))


def suite_crs_grids(ctx):
    """Transformations with datum shift grids, geoid models and coordinate epochs vs GDAL's."""
    s = Suite(
        "crs-grids",
        "Datum shift grids, geoid models and coordinate epochs",
        "GDAL 3.13.3 and PROJ 9.9.1 (EPSG reference points), GDAL 3.12 and PROJ, with the same grids",
        "The EPSG reference points again, GDAL and terrio both using the grids of "
        "`scripts/proj_grids.txt` (crates/terrio-crs/tests/epsg_accuracy_grids.rs); then random "
        "points through every horizontal shift grid (NTv2 and GeoTIFF, forward and inverse), "
        "geoid models (GeoTIFF and GTX), NADCON5 and geocentric translation grids, compound CRSs "
        "and time-dependent transformations with coordinate epochs "
        "(scripts/compare_crs_grids_with_gdal.py), with the largest difference of each case. "
        "Identical: within 1 mm. Within tolerance: within 1 cm, or 1 m from CRS to CRS. Known "
        "differences: RRAF 1991 (EPSG:4640 and 2989), deprecated CRSs whose own datum PROJ chains "
        "through its RRAFG transformation, where terrio uses its ballpark (#153). Deprecated "
        "codes have their own definition, as in PROJ (GDAL with OSR_USE_NON_DEPRECATED=NO).",
    )
    if not shutil.which("cargo"):
        s.skipped = "needs cargo"
        return s
    if not os.path.exists(os.path.join(ctx.data, "grids", "us_noaa_conus.tif")):
        s.skipped = "the grids are missing from the test data (scripts/fetch_test_data.sh)"
        return s
    if os.path.exists(os.path.join(ctx.data, "epsg_points_grids.tsv")):
        if not epsg_cases(s, ctx, "epsg_accuracy_grids", "epsg_points_grids.tsv", " with grids"):
            return s
    missing = missing_modules("osgeo", "numpy")
    if missing:
        return s
    _code, out, err = run([sys.executable, str(SCRIPTS / "compare_crs_grids_with_gdal.py"), ctx.data, "--terrio", ctx.terrio])
    row = re.compile(r"^(.+?)\s+(\d+)\s+(\d+)\s+(\S+)\s+(\S+)\s+(\S+)$")
    for line in out.splitlines():
        m = row.match(line)
        if not m or line.startswith("case"):
            continue
        name, n, only, largest, _mean, dz = m.group(1).strip(), int(m.group(2)), int(m.group(3)), float(m.group(4)), m.group(5), float(m.group(6))
        group = "grids, geoids and epochs"
        worst = max(largest, dz)
        detail = f"{n} points, largest difference {worst:.2e} m" + (f", {only} transformed by only one" if only else "")
        if only or worst > 0.01:
            s.cases.append(Case(group, name, DIFFERS, detail))
        elif worst > 0.001:
            s.cases.append(Case(group, name, TOLERANCE, detail))
        else:
            s.cases.append(Case(group, name, IDENTICAL, detail))
    if not any(c.group.startswith("grids") for c in s.cases):
        s.error = tail(err or out)
    return s


def _arrow_scalar_inf_cases():
    """Verify scalar ±Inf parity across Arrow streams and GeoParquet against GDAL."""
    try:
        import pyarrow as pa
        import pyarrow.parquet as pq
        import shapely
        from osgeo import gdal, ogr
        import terrio

        ogr.UseExceptions()
        vals = [1.5, float("inf"), float("-inf"), None]
        wkb = shapely.to_wkb(shapely.Point(1.0, 2.0), byte_order=1, flavor="iso")
        geom_field = pa.field(
            "geometry",
            pa.binary(),
            metadata={"ARROW:extension:name": "geoarrow.wkb", "ARROW:extension:metadata": "{}"},
        )
        tbl = pa.table(
            {"val": pa.array(vals, type=pa.float64()), "geometry": pa.array([wkb] * 4, type=pa.binary())},
            schema=pa.schema([pa.field("val", pa.float64()), geom_field]),
        )
        mem_ds = ogr.GetDriverByName("Memory").CreateDataSource("")
        mem_lyr = mem_ds.CreateLayer("inf_test", None, ogr.wkbPoint)
        mem_lyr.WriteArrow(tbl)
        gdal_vals = [None if f.IsFieldNull("val") else f.GetFieldAsDouble("val") for f in mem_lyr]
        imported = terrio.from_arrow(tbl)
        got_vals = imported.columns()["val"]
        exported_vals = pa.table(imported.to_arrow()).column("val").to_pylist()

        with tempfile.TemporaryDirectory() as tmp:
            pq_path = Path(tmp) / "scalar_inf.parquet"
            geo_meta = json.dumps(
                {
                    "version": "1.1.0",
                    "primary_column": "geometry",
                    "columns": {"geometry": {"encoding": "WKB", "geometry_types": ["Point"]}},
                }
            )
            pq.write_table(tbl.replace_schema_metadata({"geo": geo_meta}), pq_path)
            pq_vals = terrio.open_vector(str(pq_path))[0].columns()["val"]
            if ogr.GetDriverByName("Parquet") is None:
                pq_case = Case("scalar ±Inf", "GeoParquet float64 ±Inf vs GDAL", NOT_COMPARED, "GDAL Parquet driver is not available")
            else:
                pq_ds = ogr.Open(str(pq_path))
                try:
                    pq_gdal_vals = [None if f.IsFieldNull("val") else f.GetFieldAsDouble("val") for f in pq_ds.GetLayer(0)]
                finally:
                    pq_ds = None
                pq_ok = pq_vals == pq_gdal_vals
                pq_detail = "" if pq_ok else f"GDAL {gdal.__version__}: parquet={pq_vals}, gdal_pq={pq_gdal_vals}"
                pq_case = Case("scalar ±Inf", "GeoParquet float64 ±Inf vs GDAL", IDENTICAL if pq_ok else DIFFERS, pq_detail)

        ok = got_vals == gdal_vals == exported_vals == pq_vals
        detail = "" if ok else f"GDAL {gdal.__version__}: arrow={got_vals}, gdal={gdal_vals}, exported={exported_vals}, parquet={pq_vals}"
        return [Case("scalar ±Inf", "Arrow stream float64 ±Inf vs GDAL", IDENTICAL if ok else DIFFERS, detail), pq_case]
    except (RuntimeError, ValueError, OSError, KeyError, TypeError) as exc:
        return [Case("scalar ±Inf", "Arrow stream float64 ±Inf vs GDAL", DIFFERS, f"{type(exc).__name__}: {exc}")]


def _arrow_empty_polygon_case():
    """Verify non-null 0-ring native GeoArrow polygon decoding vs NULL."""
    try:
        import pyarrow as pa
        import pyarrow.ipc as pa_ipc
        import pyarrow.parquet as pq
        import shapely
        from osgeo import ogr
        import terrio

        ogr.UseExceptions()
        poly_wkb = shapely.to_wkb(shapely.from_wkt("POLYGON ((0 0, 2 0, 2 2, 0 2, 0 0))"), byte_order=1, flavor="iso")
        empty_wkb = shapely.to_wkb(shapely.from_wkt("POLYGON EMPTY"), byte_order=1, flavor="iso")
        geom_field = pa.field(
            "geometry",
            pa.binary(),
            metadata={"ARROW:extension:name": "geoarrow.wkb", "ARROW:extension:metadata": "{}"},
        )
        wkb_tbl = pa.table({"geometry": pa.array([poly_wkb, empty_wkb, None], type=pa.binary())}, schema=pa.schema([geom_field]))
        base = terrio.from_arrow(wkb_tbl)
        expected = [(True, "Polygon", False), (True, "Polygon", True), (False, None, False)]

        def shapes_of(wkbs):
            out = []
            for w in wkbs:
                if w is None:
                    out.append((False, None, False))
                else:
                    g = shapely.from_wkb(w)
                    out.append((True, g.geom_type, bool(g.is_empty)))
            return out

        def gdal_shapes(path):
            ds = ogr.Open(str(path))
            if ds is None:
                raise RuntimeError(f"GDAL could not open {path}")
            try:
                lyr = ds.GetLayer(0)
                return [
                    (True, "Polygon" if g.GetGeometryName().upper() == "POLYGON" else g.GetGeometryName(), bool(g.IsEmpty()))
                    if g is not None
                    else (False, None, False)
                    for f in lyr
                    for g in (f.GetGeometryRef(),)
                ]
            finally:
                ds = None

        mismatches = []
        with tempfile.TemporaryDirectory() as tmp:
            separated_tbl = None
            for coords in ("separated", "interleaved"):
                got = shapes_of(terrio.from_arrow(base.to_arrow(geometry_encoding="geoarrow", coordinates=coords)).to_wkb())
                if got != expected:
                    mismatches.append(f"terrio({coords})={got}")
                tbl = pa.table(base.to_arrow(geometry_encoding="geoarrow", coordinates=coords))
                if coords == "separated":
                    separated_tbl = tbl
                # GDAL 3.13.3 OGRLayer.WriteArrow only accepts WKB Arrow columns; its Arrow IPC
                # reader decodes native geoarrow.polygon directly in both coordinate layouts.
                arrow_path = Path(tmp) / f"empty_poly_{coords}.arrow"
                with pa_ipc.new_file(arrow_path, tbl.schema) as writer:
                    writer.write_table(tbl)
                gdal_got = gdal_shapes(arrow_path)
                if gdal_got != expected:
                    mismatches.append(f"gdal({coords})={gdal_got}")

            pq_path = Path(tmp) / "empty_poly.parquet"
            geo_meta = json.dumps(
                {
                    "version": "1.1.0",
                    "primary_column": "geometry",
                    "columns": {"geometry": {"encoding": "polygon", "geometry_types": ["Polygon"]}},
                }
            )
            pq.write_table(separated_tbl.replace_schema_metadata({"geo": geo_meta}), pq_path)
            pq_got = shapes_of(terrio.open_vector(str(pq_path))[0].to_wkb())
            if pq_got != expected:
                mismatches.append(f"parquet={pq_got}")
            gdal_pq_got = gdal_shapes(pq_path)
            if gdal_pq_got != expected:
                mismatches.append(f"gdal_parquet={gdal_pq_got}")

        ok = not mismatches
        return Case("empty native GeoArrow polygon", "geoarrow.polygon 0-ring empty vs null", IDENTICAL if ok else DIFFERS, "; ".join(mismatches))
    except (RuntimeError, ValueError, OSError, KeyError, TypeError) as exc:
        return Case("empty native GeoArrow polygon", "geoarrow.polygon 0-ring empty vs null", DIFFERS, f"{type(exc).__name__}: {exc}")


def suite_arrow(ctx):
    """Arrow and GeoArrow export and import of vector layers, against GDAL, pyarrow and GeoPandas."""
    s = Suite(
        "arrow",
        "Arrow and GeoArrow",
        "GDAL's Arrow streams, pyarrow, GeoPandas",
        "Every layer of the test data exported with `Layer.to_arrow()` (WKB and native GeoArrow) "
        "against GDAL's Arrow stream of the same layer, through pyarrow and GeoPandas, and imported "
        "back with `terrio.from_arrow()` (and by GDAL's `WriteArrow`): rows, geometries, attribute "
        "values and CRS; plus scalar ±Inf parity and non-null empty native GeoArrow polygon "
        "decoding. Within tolerance: geometries equal up to vertex order.",
    )
    missing = missing_modules("terrio", "pyarrow", "geopandas", "shapely")
    if missing:
        s.skipped = "needs the Python modules " + ", ".join(missing)
        return s
    _code, out, err = run([sys.executable, str(SCRIPTS / "compare_arrow_with_gdal.py"), ctx.data])
    for line in out.splitlines():
        m = re.match(r"^(ok |~ok|BAD) (\S+) (.+?)\s{2,}(rows .*)$", line)
        if not m:
            continue
        status = {"ok ": IDENTICAL, "~ok": TOLERANCE}.get(m[1], DIFFERS)
        s.cases.append(Case(m[3].strip(), m[2], status, "" if status == IDENTICAL else m[4]))
    if not s.cases:
        s.error = tail(err or out)
    else:
        s.cases.extend(_arrow_scalar_inf_cases())
        s.cases.append(_arrow_empty_polygon_case())
    return s


def suite_gpkg_paging(ctx):
    """Real GeoPackage feature pages through Python paths/bytes and the CLI."""
    suite = Suite("gpkg-paging", "GeoPackage feature pages", "GDAL vector reader",
                  "Exact FIDs/order, attributes, geometry WKB, fields and CRS for full, head, middle, tail, empty and spatially filtered pages. CLI limits check values/geometries/CRS, not output-writer FID policy.")
    missing = missing_modules("terrio", "pandas", "geopandas", "osgeo")
    if missing:
        suite.error = "missing modules: " + ", ".join(missing)
        return suite
    code, out, err = run([sys.executable, str(SCRIPTS / "compare_gpkg_paging_with_gdal.py"), ctx.data, "--terrio", ctx.terrio, "--json"])
    try:
        rows = json.loads(out)
    except json.JSONDecodeError:
        suite.error = tail(err or out)
        return suite
    names = {f"{source} {label}" for source in ("path", "bytes") for label in ("full", "head", "middle", "tail", "empty", "bbox")} | {"CLI limit"}
    if not isinstance(rows, list) or len(rows) != len(names) or {r.get("name") for r in rows} != names:
        suite.error = "incomplete GeoPackage paging comparisons"
        return suite
    for row in rows:
        status = {"identical": IDENTICAL, "not compared": NOT_COMPARED}.get(row.get("status"), DIFFERS)
        suite.cases.append(Case("GeoPackage page", row["name"], status, row.get("detail", "missing comparison detail")))
    if code:
        errors = [f"{row['name']}: {row.get('detail', '')}" for row in rows if row.get("status") == "error"]
        if code != 1 or err.strip() or errors or not any(c.status == DIFFERS for c in suite.cases):
            suite.error = tail(err) or "; ".join(errors) or f"GeoPackage paging comparisons failed (exit {code})"
    return suite


def suite_gpkg_tiles(ctx):
    """GeoPackage tile pyramids GDAL writes from real imagery, read by window and overview."""
    suite = Suite("gpkg-tiles", "GeoPackage tile pyramids", "GDAL 3.13.3",
                  "Exact size, bands, geotransform, overview sizes, nodata and every sample of the whole raster, a window "
                  "across partial tiles, each overview and a nearest read decimated by 8, for PNG, JPEG, lossy and "
                  "lossless WebP tiles, a GoogleMapsCompatible tiling and an RGBA pyramid with missing tiles. "
                  "Lossy tiles are compared through each reader's own decoder (image-webp and terrio's JPEG decoder "
                  "against libwebp and libjpeg): identical on these fixtures, not a decoder equality claim.")
    missing = missing_modules("terrio", "numpy", "osgeo")
    if missing:
        suite.error = "missing modules: " + ", ".join(missing)
        return suite
    if not (Path(ctx.data) / "landsat7.tif").exists():
        suite.error = "needs landsat7.tif from scripts/fetch_test_data.sh"
        return suite
    code, out, err = run([sys.executable, str(SCRIPTS / "compare_gpkg_tiles_with_gdal.py"), ctx.data, "--json"])
    try:
        rows = json.loads(out)
    except json.JSONDecodeError:
        suite.error = tail(err or out)
        return suite
    for row in rows:
        status = IDENTICAL if row.get("status") == "identical" else DIFFERS
        suite.cases.append(Case("GeoPackage tiles", row["name"], status, row.get("detail", "missing comparison detail")))
    # A difference is a DIFFERS case; a fixture that could not be compared, or a failure no case
    # explains, is a suite error.
    errors = [f"{row['name']}: {row.get('detail', '')}" for row in rows if row.get("status") == "error"]
    if errors or (code and not any(case.status == DIFFERS for case in suite.cases)):
        suite.error = "; ".join(errors) or tail(err) or "GeoPackage tile comparisons failed"
    return suite


def suite_png_jpeg_reads(ctx):
    """Lazy PNG and JPEG reads (windows, bands, DCT-scaled overviews, sidecars) vs GDAL's."""
    suite = Suite("png-jpeg-reads", "PNG and JPEG reads", "GDAL",
                  "Tolerance 0: size, bands, type, overview sizes, nodata, colour table, file set, laziness, "
                  "masks and every sample of the whole raster, a forward and a backward window on one open "
                  "raster, a single-band window, every overview (GetOverview) and a window of the first, "
                  "for baseline and progressive grayscale, 4:2:0, 4:2:2, 4:4:0, 4:4:4 and restart-interval "
                  "JPEGs (odd, threshold and strip sizes), progressive JPEGs with omitted or unrefined scans "
                  "(libjpeg block smoothing), restart intervals cut short by a following SOS, DHT or EOI and "
                  "restart markers renumbered ahead or behind (libjpeg's resynchronization, with its warning "
                  "required), 1 to 16-bit gray, gray+alpha, RGB, RGBA, palette+tRNS and Adam7 "
                  "PNGs, a PNG with .ovr and .msk and a JPEG with .ovr. GDAL writes the inputs except the "
                  "committed cjpeg/jpegtran fixtures and the Adam7 PNG; the file set is compared as a set.")
    missing = missing_modules("terrio", "numpy", "osgeo")
    if missing:
        suite.skipped = "needs the Python modules " + ", ".join(missing)
        return suite
    code, version, err = run([sys.executable, "-c", "from osgeo import gdal; print(gdal.VersionInfo('RELEASE_NAME'))"])
    if code:
        suite.error = tail(err)
        return suite
    suite.reference = "GDAL " + version.strip()
    code, out, err = run([sys.executable, str(SCRIPTS / "compare_png_jpeg_with_gdal.py"), "--json"])
    try:
        rows = json.loads(out)
    except json.JSONDecodeError:
        suite.error = tail(err or out)
        return suite
    for row in rows:
        status = IDENTICAL if row.get("status") == "identical" else DIFFERS
        suite.cases.append(Case(row["group"], row["name"], status, row.get("detail", "missing comparison detail")))
    # A difference is a DIFFERS case; a file that could not be compared, or a failure no case
    # explains, is a suite error.
    errors = [f"{row['name']}: {row.get('detail', '')}" for row in rows if row.get("status") == "error"]
    if errors or (code and not any(case.status == DIFFERS for case in suite.cases)):
        suite.error = "; ".join(errors) or tail(err) or "PNG and JPEG comparisons failed"
    return suite


def suite_gpkg(ctx):
    """GeoPackage updates, FID column collisions and spatial filters vs ogr2ogr."""
    s = Suite(
        "gpkg",
        "GeoPackage updates and spatial filters",
        "`ogr2ogr`, GDAL's `validate_gpkg.py`",
        "`--append`, `--overwrite` and added layers compared with `ogr2ogr` (features, extents, "
        "counts, sequences, R-trees, `integrity_check`, the GeoPackage validator, rasters kept, the "
        "file changed in place), `--spat` through the R-tree compared with `ogr2ogr -spat`, appends "
        "to a file of 200,000 points compared with `ogr2ogr -append`, and terrio killed while it "
        "commits an append (SQLite must then find the file intact, with all or none of the new "
        "features). `--preserve-fid` compared with `ogr2ogr -preserve_fid`, including "
        "the SQLite primary keys from the #1220 fixture. Non-integer and duplicate fid fields "
        "are refused by both tools; FID=gpkg_fid preserves their names and values.",
    )
    _code, out, err = run(
        [sys.executable, str(SCRIPTS / "compare_gpkg_with_gdal.py"), ctx.data, "--terrio", ctx.terrio, "--points", "200000"]
    )
    current = None
    for line in out.splitlines():
        m = re.match(r"^(ok |BAD) (.+)$", line)
        if m:
            current = Case(m[2].split()[0], m[2], IDENTICAL if m[1] == "ok " else DIFFERS)
            s.cases.append(current)
        elif current is not None and current.status == DIFFERS and line.startswith("      "):
            current.detail = "; ".join(filter(None, [current.detail, line.strip()]))
    if not s.cases:
        s.error = tail(err or out)
    return s


def suite_vector_cursor(ctx):
    """Compare Rust feature cursors with GDAL/OGR on real FlatGeobuf and GeoPackage files.

    Args:
        ctx: Conformance execution context.

    Returns:
        Suite: Declared field, CRS, native ID, value and ISO WKB comparisons.
    """
    suite = Suite("vector-cursor", "Declared vector feature cursors", "GDAL/OGR 3.12.1",
                  "Real county and Natural Earth data. Field names and types, authority code, native IDs, "
                  "values and ISO WKB checked on indexed/unindexed FlatGeobuf and GeoPackage.")
    if missing_modules("osgeo"):
        suite.skipped = "needs osgeo"
        return suite
    needed = ("UScounties.fgb", "countries.gpkg", "countries.geojson")
    if missing := [name for name in needed if not os.path.isfile(os.path.join(ctx.data, name))]:
        suite.skipped = "needs " + ", ".join(missing)
        return suite
    # Cargo runs the test from the package directory, so a relative data path would not resolve.
    env = {"TERRIO_TEST_DATA": os.path.abspath(ctx.data), "GDAL_PYTHON": sys.executable}
    code, out, err = run(["cargo", "test", "--locked", "-p", "terrio", "--test", "vector_cursor_reference",
                          "--", "--ignored", "--nocapture"], env)
    for name, label in (("UScounties.fgb", "Indexed FlatGeobuf"), ("countries.gpkg", "GeoPackage"),
                        ("unindexed.fgb", "Unindexed FlatGeobuf")):
        matched = next((line for line in out.splitlines() if f"{name}:" in line and "matched OGR" in line), None)
        detail = matched.rsplit(": ", 1)[-1] if matched else tail(err or out, 5)
        suite.cases.append(Case("Feature cursors", label, IDENTICAL if matched else DIFFERS, detail))
    if code and all(case.status == IDENTICAL for case in suite.cases):
        suite.error = tail(err or out)
    return suite


def suite_ring_vertices(ctx):
    """Verify repeated ring vertices in stored GeoPackage and FlatGeobuf geometries.

    Args:
        ctx: Conformance execution context.

    Returns:
        Suite: Exact coordinate comparisons independently decoded by GDAL/OGR.
    """
    suite = Suite("ring-vertices", "Repeated polygon ring vertices", "GDAL/OGR",
                  "Exact XYZ coordinates and point counts for repeated terminal and interior vertices, "
                  "including degenerate rings, holes and MultiPolygons; whole writes, streamed conversions "
                  "and read/write cycles. GeoPackage SQLite integrity is also checked.")
    missing = missing_modules("terrio", "pytest", "osgeo")
    if missing:
        suite.skipped = "needs " + ", ".join(missing)
        return suite
    complete, detail = _pytest_module_conformance(
        ctx, "test_vertical_ring_closure.py", selection="repeated_closing_vertices", expected_count=4)
    suite.cases.append(Case("ring sequences", "GeoPackage and FlatGeobuf", IDENTICAL if complete else DIFFERS, detail))
    return suite


def suite_vector_ranges(ctx):
    """Compare STAC vector asset ranges with GDAL on Natural Earth point data.

    Args:
        ctx: Conformance execution context.

    Returns:
        Suite: GeoJSON and GeoPackage layer, value, CRS and coordinate comparisons.
    """
    suite = Suite("vector-ranges", "Vector source ranges", "GDAL/OGR",
                  "16 Natural Earth points; layer names, order, scalar values and CRS exact; coordinates within 1e-9 degrees.")
    missing = missing_modules("terrio", "geopandas", "osgeo")
    if missing:
        suite.skipped = "needs " + ", ".join(missing)
        return suite
    if not os.path.exists(os.path.join(ctx.data, "ne_places/ne_10m_populated_places_simple.shp")):
        suite.skipped = "needs the Natural Earth populated places fixture"
        return suite
    code, out, err = run([sys.executable, str(SCRIPTS / "compare_vector_ranges.py"), ctx.data, "--json"])
    try:
        results = json.loads(out)
    except json.JSONDecodeError:
        suite.error = tail(err or out)
        return suite
    for result in results:
        status = {"identical": IDENTICAL, "within tolerance": TOLERANCE}.get(result["status"], DIFFERS)
        suite.cases.append(Case("STAC ranges", result["name"], status, result["detail"]))
    if not results or (code and not any(case.status == DIFFERS for case in suite.cases)):
        suite.error = tail(err or out) or "no vector range comparisons"
    return suite


def suite_streams(ctx):
    """Streamed vector conversions vs whole-layer ones, and a large layer vs ogr2ogr."""
    s = Suite(
        "streams",
        "Streamed vector conversions",
        "terrio's whole-layer conversions, `ogr2ogr`",
        "Vector conversions read and written a chunk of features at a time, compared with the same "
        "conversions of whole layers (identical files; GeoParquet by content) and read back by GDAL; "
        "a synthetic layer of 100,000 polygons converted by terrio and `ogr2ogr`, compared by feature "
        "count and a sample of features.",
    )
    _code, out, err = run(
        [sys.executable, str(SCRIPTS / "compare_streams_with_gdal.py"), ctx.data, "--terrio", ctx.terrio, "--features", "100000"]
    )
    for line in out.splitlines():
        m = re.match(r"^(ok |BAD) (\S+)->(\S+)\s{2}(.*)$", line)
        if m:
            status = IDENTICAL if m[1] == "ok " else DIFFERS
            s.cases.append(Case(f"stream to {m[3]}", m[2], status, "" if status == IDENTICAL else m[4]))
            continue
        m = re.match(r"^\s+(\S+ -> \S+)\s.*\s(same|DIFFERS) \((.*)\)$", line)
        if m:
            status = IDENTICAL if m[2] == "same" else DIFFERS
            s.cases.append(Case("large layer vs ogr2ogr", m[1], status, "" if status == IDENTICAL else m[3]))
    if not s.cases:
        s.error = tail(err or out)
    return s


def suite_tiles(ctx):
    """PMTiles, MBTiles and MVT: raster and vector tiles read and written, vs GDAL."""
    s = Suite(
        "tiles",
        "Tile archives",
        "GDAL's MBTiles, PMTiles and MVT drivers",
        "Raster tile pyramids written by both tools and read by GDAL (pixels at full resolution and "
        "in each overview), vector tiles read by both tools and written by both (feature counts, "
        "areas and lengths by feature), invalid polygons GDAL repairs with GEOS's `MakeValid` or "
        "fails to clip (tiles read unclipped), and archives updated in place.",
    )
    _code, out, err = run([sys.executable, str(SCRIPTS / "compare_tiles_with_gdal.py"), ctx.data, "--terrio", ctx.terrio], {"TERRIO_WARP_GRID": "GDAL"})
    group, raster = "", ""
    for line in out.splitlines():
        if not line.startswith(" "):
            header = line.rstrip(":")
            if header.startswith("Vector tiles read"):
                group = "vector tiles read"
            elif header.startswith("Vector tiles written"):
                group = "vector tiles written"
            elif header.startswith("A directory"):
                group = "MVT directories"
            elif header.startswith("Invalid polygons"):
                group = "invalid polygons (MakeValid)"
            elif header.startswith("Updates"):
                group = "archive updates"
            elif header.startswith("AVIF"):
                group = "AVIF tiles"
            else:
                group, raster = "raster tiles", header
            continue
        text = line.strip()
        m = re.match(r"^(.+?): (\d+) vs (\d+) features, area rel\. diff (\S+), length rel\. diff (\S+), (\d+) of (\d+) keys differ", text)
        if m:
            same_count = m[2] == m[3]
            close = float(m[4]) < 1e-9 and float(m[5]) < 1e-9
            status = IDENTICAL if same_count and close and m[6] == "0" else TOLERANCE if same_count and m[6] == "0" else DIFFERS
            s.cases.append(Case(group, m[1], status, "" if status == IDENTICAL else text.split(": ", 1)[1]))
            continue
        m = re.match(r"^(.+?): ([\d.]+)% identical, max diff (\d+), mean ([\d.]+)", text)
        if m:
            status = IDENTICAL if m[3] == "0" else TOLERANCE if float(m[4]) < 1.0 else DIFFERS
            name = f"{raster}: {m[1]}" if group == "raster tiles" else m[1]
            s.cases.append(Case(group, name, status, "" if status == IDENTICAL else text.split(": ", 1)[1]))
    if not s.cases:
        s.error = tail(err or out)
    return s


def suite_grib(ctx):
    """GRIB files, band by band, against GDAL's GRIB driver."""
    s = Suite(
        "grib",
        "GRIB",
        "GDAL's GRIB driver (degrib and g2clib)",
        "GRIB1 and GRIB2 files band by band: sizes, geotransforms, CRSs, every band's description, "
        "`GRIB_*` metadata, nodata value, mask and pixels.",
    )
    missing = missing_modules("terrio", "rasterio")
    if missing:
        s.skipped = "needs the Python modules " + ", ".join(missing)
        return s
    # The repository's GRIB fixtures and the GRIB files of the test data, one case each:
    # compare_grib_with_gdal.py reads a file locally and as a URL (by range), and counts the
    # problems it finds; a file GDAL refuses must be refused by terrio too.
    exts = (".grib2", ".grb2", ".grib", ".grb")

    def head(path):
        with open(path, "rb") as f:
            return f.read(4096)

    def is_grib(path):
        # By extension, or a .bin file that starts a GRIB message (after a bulletin header).
        b = head(path) if path.suffix.lower() == ".bin" else b""
        return path.suffix.lower() in exts or any(b[i : i + 4] == b"GRIB" and b[i + 7] in (1, 2) for i in range(len(b) - 7))

    fixtures = ROOT / "crates" / "terrio" / "tests" / "data" / "grib"
    files = sorted(p for p in fixtures.iterdir() if p.is_file() and (is_grib(p) or p.suffix == ".begin"))
    data = Path(ctx.data)
    if data.is_dir():
        files += sorted(p for p in data.rglob("*") if p.is_file() and is_grib(p))
    with tempfile.TemporaryDirectory() as out:
        for path in files:
            first = head(path)
            at = first.find(b"GRIB")
            group = {1: "GRIB1", 2: "GRIB2"}.get(first[at + 7] if 0 <= at < len(first) - 7 else 0, "GRIB")
            code, text, err = run(
                [sys.executable, str(SCRIPTS / "compare_grib_with_gdal.py"), out, path.resolve().as_uri()],
                timeout=1800,
            )
            m = re.search(r"^(\d+) problem\(s\)$", text, re.MULTILINE)
            if code == 0 and m and m[1] == "0":
                refused = "both refuse" in text
                s.cases.append(Case(group, path.name, IDENTICAL, "both refuse" if refused else ""))
                continue
            bad = [line.strip() for line in text.splitlines() if re.search(r"differ|!=|SIZE|False|GDAL refuses", line)]
            s.cases.append(Case(group, path.name, DIFFERS, "; ".join(bad[:3]) or tail(err or text, 3)))
    if not s.cases:
        s.error = "no GRIB file found"
    return s


def suite_analysis_output(ctx):
    """Output reprojection and decimal rounding for zonal statistics and point sampling."""
    suite = Suite(
        "analysis-output", "Zonal and point-sampling output", "GDAL, NumPy and OGR",
        "Real Tennessee zones, DEM, Landsat and NLCD rasters. Baseline values are checked "
        "against GDAL/NumPy; output-only reprojection agrees within 1e-5 m in EPSG:3857. "
        "Without --band, every Landsat band is summarized. Rounded statistics/samples, nulls, counts and source attributes must agree exactly.",
    )
    if missing_modules("osgeo", "numpy", "shapely"):
        suite.skipped = "needs osgeo, numpy and shapely"
        return suite
    code, out, err = run([
        sys.executable, str(SCRIPTS / "compare_analysis_output_with_gdal.py"), ctx.data,
        "--terrio", ctx.terrio,
    ])
    for line in out.splitlines():
        if line.startswith("PASS "):
            name, _, detail = line[5:].partition(": ")
            suite.cases.append(Case("analysis-output", name, TOLERANCE, detail))
    if code != 0 or len(suite.cases) != 7:
        suite.error = tail(err or out)
    return suite


def node_exports_available(module, names):
    """An optional Node backend needs a complete package and the requested exports."""
    if shutil.which("node") is None or not module.is_file() or not module.with_name("terrio_bg.wasm").is_file():
        return False
    try:
        result = subprocess.run([
            "node", "-e",
            "const t=require(process.argv[1]);process.exit(process.argv.slice(2).every(n=>typeof t[n]==='function'&&(n!=='openOapif'||typeof fetch==='function'))?0:1)",
            str(module.resolve()), *names,
        ], capture_output=True, text=True, timeout=30)
    except (OSError, subprocess.TimeoutExpired):
        return False
    return result.returncode == 0


def node_cityjson_writer_available(module):
    """Probe the instance method and version option required by the writer suite."""
    if not node_exports_available(module, ["open"]):
        return False
    code = """const t=require(process.argv[1]);
const doc={type:'CityJSON',version:'2.0',transform:{scale:[1,1,1],translate:[0,0,0]},CityObjects:{probe:{type:'Building'}},vertices:[]};
const d=t.open(new TextEncoder().encode(JSON.stringify(doc)),'probe.city.json');
try {const out=JSON.parse(new TextDecoder().decode(d.toBytes('probe.city.json',{cityjsonVersion:'1.1'})));process.exitCode=out.version==='1.1'?0:1;}finally{d.free();}"""
    try:
        result = subprocess.run(["node", "-e", code, str(module.resolve())], capture_output=True, text=True, timeout=30)
    except (OSError, subprocess.TimeoutExpired):
        return False
    return result.returncode == 0


def node_gpkg_writer_available(module):
    """Probe GeoPackage output, which needs the sqlite feature, not just the export list."""
    if not node_exports_available(module, ["open"]):
        return False
    code = """const t=require(process.argv[1]);
const d=t.open(new TextEncoder().encode('{"type":"FeatureCollection","features":[{"type":"Feature","properties":{},"geometry":{"type":"Point","coordinates":[0,0]}}]}'),'probe.geojson');
try{process.exitCode=d.toBytes('probe.gpkg').length>0?0:1;}finally{d.free();}"""
    try:
        result = subprocess.run(["node", "-e", code, str(module.resolve())], capture_output=True, text=True, timeout=30)
    except (OSError, subprocess.TimeoutExpired):
        return False
    return result.returncode == 0


def node_citygml_writer_available(module):
    """Check the instance method and actual 2.0 namespace, not just the export list."""
    if not node_exports_available(module,["open"]):
        return False
    code = """const t=require(process.argv[1]);
const doc={type:'CityJSON',version:'2.0',transform:{scale:[1,1,1],translate:[0,0,0]},CityObjects:{probe:{type:'Building'}},vertices:[]};
const d=t.open(new TextEncoder().encode(JSON.stringify(doc)),'probe.city.json');
try{const xml=new TextDecoder().decode(d.toBytes('probe.citygml',{citygmlVersion:'2.0'}));process.exitCode=xml.includes('xmlns:core="http://www.opengis.net/citygml/2.0"')?0:1;}finally{d.free();}"""
    try:
        result = subprocess.run(["node","-e",code,str(module.resolve())],capture_output=True,text=True,timeout=30)
    except (OSError,subprocess.TimeoutExpired):
        return False
    return result.returncode == 0


def suite_rpftoc(ctx):
    """All RPF TOC surfaces cross-read by GDAL 3.13.3 on prepared CADRG frames."""
    suite = Suite("rpftoc", "CADRG RPF table of contents", "GDAL 3.13.3 RPFTOC/NITF",
                  "Flat two-scale Landsat mosaics, a historical polar frame, nominal WI 3.5M and independent synthetic frames centered on both poles: exact samples, masks, palettes, types, nodata and CRS; affine tolerance 1e-7 CRS units. Native metadata reads stay below 1 KiB/frame. Fractional scale uses GDAL's explicit 3.5M override to correct its verified default 3M truncation.")
    if missing_modules("osgeo", "numpy", "terrio"):
        suite.skipped = "needs GDAL >= 3.13, NumPy and current RPF Python bindings"
        return suite
    from osgeo import gdal
    import terrio
    if int(gdal.VersionInfo("VERSION_NUM")) < 3130000 or not hasattr(terrio, "rpftoc_bytes"):
        suite.skipped = "needs GDAL >= 3.13 and current RPF Python bindings"
        return suite
    driver_algorithm = gdal.GetGlobalAlgorithmRegistry().InstantiateAlg("driver")
    if (gdal.GetDriverByName("NITF") is None or gdal.GetDriverByName("RPFTOC") is None
            or "rpftoc" not in driver_algorithm.GetSubAlgorithmNames()):
        suite.skipped = "needs GDAL NITF/RPFTOC drivers and the rpftoc algorithm"
        return suite
    if any(not (Path(ctx.data) / directory).is_dir() for directory in ["rpftoc_landsat", "rpftoc_polar", "rpftoc_fractional3500000", "rpftoc_pole_centers/north-rgb", "rpftoc_pole_centers/south-rgb"]):
        suite.skipped = "run scripts/make_rpftoc_fixtures.py DATA to prepare CADRG references"
        return suite
    command = [sys.executable, str(SCRIPTS / "compare_rpftoc_with_gdal.py"), ctx.data, "--terrio", ctx.terrio, "--json"]
    module = ROOT / "js" / "pkg-node" / "terrio.js"
    node = node_exports_available(module, ["rpftocCreate"])
    if node:
        command += ["--js", module]
    else:
        suite.cases.append(Case("RPFTOC", "Node backend", NOT_COMPARED, "needs Node and both js/pkg-node/terrio.js and terrio_bg.wasm"))
    code, out, err = run(command)
    try:
        results = json.loads(out)
    except json.JSONDecodeError:
        suite.error = tail(err or out)
        return suite
    expected = 25 if node else 20
    if len(results) != expected:
        suite.cases.append(Case("RPFTOC", "case count", DIFFERS, f"expected {expected} results, got {len(results)}"))
    for result in results:
        suite.cases.append(Case("RPFTOC", result["name"], {"identical": IDENTICAL, "tolerance": TOLERANCE}.get(result["status"], DIFFERS), result["detail"]))
    if code and not any(case.status == DIFFERS for case in suite.cases):
        suite.error = tail(err or out)
    return suite


def suite_zonal_bindings(ctx):
    """Zonal language surfaces, using GDAL pixel membership and NumPy statistics."""
    suite = Suite("zonal-bindings", "Remaining analysis bindings", "GDAL 3.13.3 / NumPy",
                  "Real Tennessee counties on DEM/NLCD grids and Landsat polygon zones: centers/all-touched, multiple rasters/bands, seven statistics, nodata/nulls, source attributes, output CRS and rounding. Counts/nulls exact; floating statistics relative 1e-10 or absolute 1e-9; geometry 1e-12 source degrees or 1e-5 projected metres.")
    if missing_modules("osgeo", "numpy", "shapely", "terrio"):
        suite.skipped = "needs current zonal bindings, GDAL 3.13, NumPy and Shapely"
        return suite
    import terrio
    from osgeo import gdal
    if int(gdal.VersionInfo("VERSION_NUM")) < 3130000 or any(not hasattr(terrio, name) for name in ["zonal_stats", "singlepart"]):
        suite.skipped = "needs GDAL >= 3.13 and current zonal bindings"
        return suite
    required = ["TN_Counties.geojson", "dem.tif", "nlcd_knoxville.tif", "landsat.tif", "countries.geojson", "countries.fgb"]
    missing = [name for name in required if not (Path(ctx.data) / name).is_file()]
    if missing:
        suite.skipped = "missing zonal comparison data: " + ", ".join(missing)
        return suite
    command = [sys.executable, str(SCRIPTS / "compare_zonal_bindings_with_gdal.py"), ctx.data, "--json"]
    module = ROOT / "js" / "pkg-node" / "terrio.js"
    node = node_exports_available(module, ["zonalStats", "singlepart"])
    if node:
        command += ["--js", module]
    else:
        suite.cases.append(Case("Zonal bindings", "Node backend", NOT_COMPARED, "needs a complete Node package exporting zonalStats and singlepart"))
    code, out, err = run(command)
    try:
        results = json.loads(out)
    except json.JSONDecodeError:
        suite.error = tail(err or out)
        return suite
    expected = 12 if node else 6
    if len(results) != expected:
        suite.cases.append(Case("Zonal bindings", "case count", DIFFERS, f"expected {expected} results, got {len(results)}"))
    for result in results:
        suite.cases.append(Case("Zonal bindings", result["name"], {"identical": IDENTICAL, "tolerance": TOLERANCE}.get(result["status"], DIFFERS), result["detail"]))
    if code and not any(case.status == DIFFERS for case in suite.cases):
        suite.error = tail(err or out)
    return suite


def suite_analysis_bindings(ctx):
    """Real-data analysis results through the installed Python and optional Node APIs."""
    suite = Suite("analysis-bindings", "Analysis language bindings", "GDAL 3.13.3 / OGR / GEOS",
                  "Real DEM contour lines (GDAL's line order, IDs, elevations, Z, direction and vertex order, pixel-scaled vertex distance) and contour polygons (bands, attributes, rings and vertex order, Z, pixel-scaled vertex distance and relative area 1e-10), on a crop and on the whole DEM read by window in strips; imagery footprints; county/road buffers; grouped dissolve; invalid-county diagnostics and repair. Attributes/CRS are checked, and footprint, buffer, dissolve and repair output must be valid polygons; contour polygons are compared ring by ring with GDAL's, whose bands can hold a degenerate hole. Geometry tolerances and diagnostic wording limits are explicit per case.")
    if missing_modules("osgeo", "numpy", "shapely", "terrio"):
        suite.skipped = "needs current terrio Python bindings, GDAL 3.13, NumPy and Shapely"
        return suite
    import terrio
    from osgeo import gdal
    if int(gdal.VersionInfo("VERSION_NUM")) < 3130000 or any(not hasattr(terrio, name) for name in ["contour", "footprint", "buffer", "dissolve", "check_geometry", "make_valid"]):
        suite.skipped = "needs GDAL >= 3.13 and current analysis bindings"
        return suite
    command = [sys.executable, str(SCRIPTS / "compare_analysis_bindings_with_gdal.py"), ctx.data, "--json"]
    module = ROOT / "js" / "pkg-node" / "terrio.js"
    node = shutil.which("node") is not None and module.is_file()
    if node:
        command += ["--js", module]
    code, out, err = run(command)
    try:
        results = json.loads(out)
    except json.JSONDecodeError:
        suite.error = tail(err or out)
        return suite
    expected = 24 if node else 12
    if len(results) != expected:
        suite.cases.append(Case("Analysis bindings", "case count", DIFFERS, f"expected {expected} results, got {len(results)}"))
    for result in results:
        suite.cases.append(Case("Analysis bindings", result["name"], {"identical": IDENTICAL, "tolerance": TOLERANCE}.get(result["status"], DIFFERS), result["detail"]))
    if code and not any(case.status == DIFFERS for case in suite.cases):
        suite.error = tail(err or out)
    return suite


def suite_footprint(ctx):
    """Source attributes and multipart/singlepart footprints on real rasters."""
    suite = Suite(
        "footprint", "Raster footprints", "GDAL Footprint and OGR",
        "DEM and Landsat footprints with added nodata gaps, union/intersection and multipart/singlepart, "
        "written as Shapefiles. Feature counts, source paths, custom text and CRS must match; "
        "symmetric-difference area <= max(1e-6, reference area * 1e-12).",
    )
    if missing_modules("osgeo"):
        suite.skipped = "needs osgeo"
        return suite
    code, out, err = run([
        sys.executable, str(SCRIPTS / "compare_processing_with_gdal.py"), ctx.data,
        "--terrio", ctx.terrio, "--only-footprint",
    ])
    for line in out.splitlines():
        if line.startswith("PASS "):
            suite.cases.append(Case("footprint", line[5:].split(":", 1)[0], TOLERANCE, line.split(":", 1)[1].strip()))
    if code != 0 or len(suite.cases) != 8:
        suite.error = tail(err or out)
    return suite


def suite_hecras(ctx):
    """HEC-RAS 7.0.1 geometry and plan HDF files against an independent h5py reading."""
    s = Suite(
        "hecras",
        "HEC-RAS",
        "h5py and NumPy, reading the datasets as ras-commander does (`scripts/hecras_oracle.py`)",
        "The HEC-RAS 7.0.1 files of a corpus directory (`--hecras-data`, or `hecras/` in the test "
        "data), a case per file: CRS text, units, mesh names, every cell polygon, face polyline and "
        "perimeter ring, ghost counts, family features and their stored identities, and every "
        "joined stored value (summaries with their time rows, static mesh arrays, time-step values "
        "and series maxima, cross-section, structure, boundary-condition and reference results) "
        "bit for bit. A refusal is accepted only where the test lists it. GDAL has no HEC-RAS "
        "driver, so the reference is h5py, which ras-commander reads these files with.",
    )
    corpus = ctx.hecras_data or os.path.join(ctx.data, "hecras")
    if not os.path.isdir(corpus):
        s.skipped = f"no HEC-RAS corpus ({corpus}; set --hecras-data)"
        return s
    missing = missing_modules("h5py", "numpy")
    if missing or not shutil.which("cargo"):
        s.skipped = f"needs {', '.join(missing + ([] if shutil.which('cargo') else ['cargo']))}"
        return s
    code, out, err = run([sys.executable, str(SCRIPTS / "compare_hecras_with_h5py.py"), corpus])
    # Exit 1 is a comparison with differences, which are DIFF lines; without one it is a failure.
    if code not in (0, 1) or code == 1 and not re.search(r"^DIFF ", out, re.M):
        s.error = tail(err or out)
    for line in out.splitlines():
        m = re.match(r"^(OK|DIFF) (.+?)(?:: (.*))?$", line)
        if m:
            model = m[2].split("/")[0]
            s.cases.append(Case(model, m[2], IDENTICAL if m[1] == "OK" else DIFFERS, m[3] or ""))
    if not s.cases and not s.error:
        s.error = tail(err or out)
    return s


def suite_topology(ctx):
    """Vector topology on real counties and roads against GDAL/GEOS."""
    s = Suite(
        "topology",
        "Vector topology",
        "GDAL/OGR with GEOS",
        "Tennessee counties and Las Vegas roads, projected into metre-based CRSs: source "
        "attributes, validity, and geometry coverage by source IDs. Relative symmetric-"
        "difference area <= 1e-7 for topology and <= 5e-4 for tessellated buffers. "
        "Collapsed polygon linework is excluded from the area comparison.",
    )
    if missing_modules("osgeo"):
        s.skipped = "needs osgeo with GEOS"
        return s
    if any(
        not os.path.isfile(os.path.join(ctx.data, name))
        for name in ("TN_Counties.geojson", "las_vegas_roads.geojson")
    ):
        s.skipped = (
            "needs Tennessee counties and Las Vegas roads (scripts/fetch_test_data.sh)"
        )
        return s
    with tempfile.TemporaryDirectory(prefix="terrio-topology-") as tmp:
        report = os.path.join(tmp, "report.json")
        code, out, err = run(
            [
                sys.executable,
                str(SCRIPTS / "compare_topology_with_gdal.py"),
                ctx.data,
                "--terrio",
                ctx.terrio,
                "--work-dir",
                os.path.join(tmp, "outputs"),
                "--json",
                report,
            ]
        )
        if code != 0:
            s.error = tail(err or out)
            return s
        try:
            results = json.loads(Path(report).read_text())["cases"]
        except (OSError, KeyError, json.JSONDecodeError) as e:
            s.error = str(e)
            return s
        for r in results:
            name = r["name"]
            group = (
                "make-valid" if name.startswith("make-valid") else name.split("-")[0]
            )
            detail = ""
            if r["status"] == TOLERANCE:
                detail = f"relative symmetric-difference area {r['max_relative_symmetric_difference']:.3g} (limit {r['tolerance']:.3g})"
            s.cases.append(Case(group, name, r["status"], detail))
    return s


def _clear_flatgeobuf_has_z(path):
    """Clears the ``has_z`` flag of a FlatGeobuf file's header in place, keeping its features' Z values.

    The header is a size-prefixed flatbuffer after the 8 magic bytes; ``has_z`` is field 3 of its
    ``Header`` table, a one-byte bool that GDAL stores whenever it is true.

    Args:
        path: The FlatGeobuf file to patch.

    Raises:
        ValueError: The header stores no ``has_z`` field.
    """
    with open(path, "r+b") as f:
        data = bytearray(f.read())
        table = 12 + struct.unpack_from("<I", data, 12)[0]
        vtable = table - struct.unpack_from("<i", data, table)[0]
        slot = vtable + 4 + 2 * 3
        offset = struct.unpack_from("<H", data, slot)[0] if slot + 2 <= vtable + struct.unpack_from("<H", data, vtable)[0] else 0
        if offset == 0:
            raise ValueError(f"{path}: the header stores no has_z field")
        data[table + offset] = 0
        f.seek(0)
        f.write(data)


def suite_schema_dimensions(ctx):
    """Declared Z and M of FlatGeobuf layers: terrio's export-schema vs GDAL's layer type.

    The empty layers are generated by GDAL's FlatGeobuf driver with no features, so only the header's
    declaration can give their dimensions. Two layers have features with Z: one as GDAL writes it,
    and one whose header is patched to declare no Z, which both read as 2D. No downloaded data is needed.

    Args:
        ctx: Conformance run context.

    Returns:
        Suite: One case per declared dimension combination, and the two layers with features.
    """
    suite = Suite("schema-dimensions", "Declared geometry dimensions", "GDAL/OGR (FlatGeobuf driver)",
                  "FlatGeobuf layers that GDAL generates: empty with each Z and M declaration, and with Z-bearing "
                  "features under a header that declares Z or (patched) does not. The geometry type from terrio's "
                  "export-schema must equal the layer's geometry type in GDAL, exactly.")
    missing = missing_modules("osgeo")
    if missing:
        suite.skipped = "needs the Python module " + ", ".join(missing)
        return suite
    if not os.path.exists(ctx.terrio):
        suite.skipped = f"needs the terrio command-line tool at {ctx.terrio}"
        return suite
    from osgeo import gdal, ogr, osr

    suite.reference = f"GDAL {gdal.__version__} (FlatGeobuf driver)"
    # Bindings without ``wkbPointZ`` spell the Z point ``wkbPoint25D``, the same type.
    kinds = {"Point": ogr.wkbPoint, "PointZ": ogr.wkbPoint25D, "PointM": ogr.wkbPointM, "PointZM": ogr.wkbPointZM}
    names = {wkb: name for name, wkb in kinds.items()}
    # GDAL may report the ISO code for the Z point (1001) rather than the 2.5D code.
    names[getattr(ogr, "wkbPointZ", ogr.wkbPoint25D)] = "PointZ"
    # (case name, layer type, features with Z, clear the header's has_z, expected type)
    layers = [(f"empty {kind}", wkb, 0, False, kind) for kind, wkb in kinds.items()]
    layers += [("PointZ features", ogr.wkbPoint25D, 3, False, "PointZ"),
               ("PointZ features, header without Z", ogr.wkbPoint25D, 3, True, "Point")]
    srs = osr.SpatialReference()
    srs.ImportFromEPSG(4326)
    driver = ogr.GetDriverByName("FlatGeobuf")
    with tempfile.TemporaryDirectory(prefix="terrio-schema-dimensions-") as tmp:
        for index, (case, wkb, count, clear_z, expected) in enumerate(layers):
            path = os.path.join(tmp, f"layer_{index}.fgb")
            ds = driver.CreateDataSource(path)
            layer = ds.CreateLayer("empty" if count == 0 else "features", srs, wkb)
            for i in range(count):
                feature = ogr.Feature(layer.GetLayerDefn())
                feature.SetGeometry(ogr.CreateGeometryFromWkt(f"POINT Z ({i} {i} {i + 10})"))
                layer.CreateFeature(feature)
            layer = ds = None  # closing the dataset writes the file
            if clear_z:
                try:
                    _clear_flatgeobuf_has_z(path)
                except ValueError as e:
                    suite.cases.append(Case("Declared dimensions", case, DIFFERS, str(e)))
                    continue
            opened = ogr.Open(path)
            if opened is None:
                suite.cases.append(Case("Declared dimensions", case, DIFFERS, "GDAL could not reopen the file"))
                continue
            gdal_type = opened.GetLayer(0).GetGeomType()
            opened = None
            gdal_name = names.get(gdal_type, ogr.GeometryTypeToName(gdal_type))
            code, out, err = run([ctx.terrio, "export-schema", path])
            try:
                terrio_name = json.loads(out)["layers"][0]["geometryFields"][0]["type"]
            except (json.JSONDecodeError, KeyError, IndexError, TypeError):
                suite.cases.append(Case("Declared dimensions", case, DIFFERS, tail(err or out) or f"exit {code}"))
                continue
            status = IDENTICAL if terrio_name == gdal_name == expected else DIFFERS
            detail = "" if status == IDENTICAL else f"GDAL {gdal_name}, terrio {terrio_name}, expected {expected}"
            suite.cases.append(Case("Declared dimensions", case, status, detail))
    return suite


def suite_flatgeobuf_output(ctx):
    """Read Terrio's fixed-schema FlatGeobuf files in GDAL/OGR."""
    suite = Suite(
        "flatgeobuf-output",
        "Declared FlatGeobuf output",
        "GDAL/OGR FlatGeobuf",
        "Empty and populated Polygon ZM declarations, Int16, Float32 and Boolean subtypes, exact values and "
        "coordinate bits. GDAL may expose native FlatGeobuf JSON as plain strings (for example, GDAL 3.10.3); "
        "either String subtype is accepted if the JSON text is exact. The Rust tests assert the native JSON "
        "column type. Ordered US county attributes and geometry, and indexed US county attributes and a spatial filter.",
    )
    if missing_modules("osgeo"):
        suite.skipped = "needs GDAL Python bindings"
        return suite
    from osgeo import gdal, ogr

    source = Path(ctx.data).resolve() / "UScounties.fgb"
    if not source.is_file():
        suite.skipped = "needs UScounties.fgb (scripts/fetch_test_data.sh)"
        return suite
    suite.reference = f"GDAL {gdal.__version__} (FlatGeobuf)"
    # Prefer Cargo, which rebuilds the example when the source changed; a prebuilt example may be stale.
    probe = Path(ctx.terrio).parent / "examples" / ("flatgeobuf_output.exe" if os.name == "nt" else "flatgeobuf_output")
    if shutil.which("cargo"):
        cmd = ["cargo", "run", "--release", "--locked", "-p", "terrio", "--example", "flatgeobuf_output", "--"]
    elif probe.is_file():
        cmd = [str(probe)]
    else:
        suite.skipped = "needs the flatgeobuf_output Rust example or Cargo"
        return suite

    def compare(group, case, actual, expected):
        detail = "" if actual == expected else "GDAL-read result differs from the reference"
        suite.cases.append(Case(group, case, IDENTICAL if not detail else DIFFERS, detail))

    def read(layer):
        layer.ResetReading()
        return [(tuple(f.items().values()), bytes(f.GetGeometryRef().ExportToIsoWkb())) for f in layer]

    with tempfile.TemporaryDirectory(prefix="terrio-fgb-output-") as tmp:
        code, out, err = run([*cmd, str(source), tmp])
        if code:
            suite.error = tail(err or out)
            return suite
        try:
            expected_fields = [
                ("rank", ogr.OFTInteger, {ogr.OFSTInt16}, False),
                ("level", ogr.OFTReal, {ogr.OFSTFloat32}, True),
                ("active", ogr.OFTInteger, {ogr.OFSTBoolean}, True),
                ("details", ogr.OFTString, {ogr.OFSTNone, ogr.OFSTJSON}, True),
            ]
            for name, count in (("empty.fgb", 0), ("outlets.fgb", 4)):
                data = ogr.Open(str(Path(tmp, name)))
                layer = data.GetLayer(0)
                definition = layer.GetLayerDefn()
                fields = [definition.GetFieldDefn(i) for i in range(definition.GetFieldCount())]
                declarations = [
                    (f.GetName(), f.GetType(), f.GetSubType() in subtypes, bool(f.IsNullable()))
                    for f, (_, _, subtypes, _) in zip(fields, expected_fields)
                ]
                expected = [(n, t, True, nullable) for n, t, _, nullable in expected_fields]
                compare("Declared schema", name,
                        (layer.GetGeomType(), declarations, len(fields), layer.GetFeatureCount()),
                        (ogr.wkbPolygonZM, expected, len(expected_fields), count))
                if not count:
                    continue
                actual = [
                    (f["rank"], f["level"], f["active"], f["details"],
                     [struct.pack("<4d", *ring.GetPointZM(i)) for i in range(ring.GetPointCount())])
                    for f in layer for ring in [f.GetGeometryRef().GetGeometryRef(0)]
                ]
                expected = []
                for i in (2, 0, 9, 1):
                    x = float(i) if i else -0.0
                    points = [(x, 0.0, 5.0, -0.0), (x + 0.5, 0.0, 6.0, 2.0), (x + 0.5, 1.0, 7.0, 3.0), (x, 0.0, 5.0, 4.0)]
                    expected.append((i - 32768, float(i) + 0.25 if i else -0.0, i % 2 == 0,
                                     f'{{ "rank": {i} }}' if i != 9 else None,
                                     [struct.pack("<4d", *p) for p in points]))
                compare("Declared schema", "unindexed feature order, attributes and ZM coordinate bits", actual, expected)
                compare("Declared schema", "Float32 negative zero", struct.pack("<d", actual[1][1]), struct.pack("<d", -0.0))

            orig = ogr.Open(str(source))
            ordered = ogr.Open(str(Path(tmp, "counties-ordered.fgb")))
            indexed = ogr.Open(str(Path(tmp, "counties-indexed.fgb")))
            orig_layer, ordered_layer, indexed_layer = [d.GetLayer(0) for d in (orig, ordered, indexed)]
            expected = read(orig_layer)
            compare("US counties", "unindexed feature order, attributes and geometry", read(ordered_layer), expected)
            compare("US counties", "indexed attributes and geometry", sorted(read(indexed_layer), key=repr), sorted(expected, key=repr))
            compare("US counties", "CRS", bool(indexed_layer.GetSpatialRef().IsSame(orig_layer.GetSpatialRef())), True)
            for layer in (orig_layer, indexed_layer):
                layer.SetSpatialFilterRect(-85.0, 35.0, -84.0, 36.0)
            control = read(orig_layer)
            if not control or len(control) == len(expected):
                suite.error = "county spatial-filter comparison selected an empty or complete layer"
            else:
                compare("US counties", "indexed spatial filter", sorted(read(indexed_layer), key=repr), sorted(control, key=repr))
        except (AttributeError, IndexError, RuntimeError, TypeError, ValueError) as exc:
            suite.error = f"GDAL could not read the FlatGeobuf output: {exc}"
    return suite


def suite_vector_dataset(ctx):
    """Dataset-level vector commands against GDAL's gdal vector commands."""
    s = Suite(
        "vector-dataset",
        "Vector dataset commands",
        "GDAL vector concat, partition, set-field-type, make-point, create, export-schema, rename-layer, edit and update",
        "Natural Earth countries and places, US and Tennessee counties, Las Vegas roads and "
        "a GPS trace: OGR_SCHEMA members, created schemas, field type conversions, "
        "GeoJSON and TopoJSON list properties (types, and values converted and read back by GDAL), "
        "Parquet list columns (types, and values converted to GeoParquet and read back by GDAL), "
        "concatenated, partitioned and point layers read back by GDAL. Values exact; "
        "coordinates of layers reprojected to a common CRS within 1e-9 (degrees) or 1e-6 "
        "(metres). Int16, Float32 and JSON subtypes stored without the subtype are within "
        "tolerance. Renames use OGRLayer::Rename as the reference; edits use gdal vector edit; "
        "updates use GDAL's 3.13 update API. GeoPackage validity and R-tree results are checked.",
    )
    if missing_modules("osgeo"):
        s.skipped = "needs osgeo"
        return s
    from osgeo import gdal

    if int(gdal.VersionInfo("VERSION_NUM")) < 3130000:
        s.skipped = "needs GDAL >= 3.13 for the complete vector dataset suite"
        return s
    tools = [t for t in ("gdal", "ogr2ogr", "ogrinfo", "ogrmerge.py") if shutil.which(t) is None]
    if tools:
        s.skipped = "needs the GDAL command-line tools (" + ", ".join(tools) + ")"
        return s
    needed = ("countries.gpkg", "UScounties.gpkg", "multi.gpkg", "TN_Counties.geojson", "las_vegas_roads.geojson", "hike_gps_trace.csv", "ne_places/ne_10m_populated_places_simple.shp")
    if any(not os.path.isfile(os.path.join(ctx.data, name)) for name in needed):
        s.skipped = "needs the vector test data (scripts/fetch_test_data.sh)"
        return s
    with tempfile.TemporaryDirectory(prefix="terrio-vector-dataset-") as tmp:
        report = os.path.join(tmp, "report.json")
        code, out, err = run(
            [
                sys.executable,
                str(SCRIPTS / "compare_vector_dataset_with_gdal.py"),
                ctx.data,
                "--terrio",
                ctx.terrio,
                "--work-dir",
                os.path.join(tmp, "outputs"),
                "--json",
                report,
            ]
        )
        if code != 0:
            s.error = tail(err or out)
            return s
        try:
            payload = json.loads(Path(report).read_text())
            results = payload["cases"]
            if payload.get("skipped"):
                s.criteria += " Reference skips: " + "; ".join(f"{item['name']}: {item['detail']}" for item in payload["skipped"])
        except (OSError, KeyError, json.JSONDecodeError) as e:
            s.error = str(e)
            return s
        for r in results:
            name = r["name"]
            group = next(
                (g for g in ("export-schema", "set-field-type", "make-point") if name.startswith(g)),
                name.split("-")[0],
            )
            s.cases.append(Case(group, name, r["status"], r.get("detail", "")))
    return s



def suite_xlsx(ctx):
    """XLSX workbooks read and written by terrio against GDAL's driver."""
    s = Suite(
        "xlsx",
        "XLSX workbooks",
        "GDAL's XLSX driver",
        "A workbook of hand-laid sheets (types, widening, gaps, formulas, blank and repeated headings) "
        "read by both drivers under each HEADERS and FIELD_TYPES option, an ogr2ogr workbook read by "
        "terrio, and terrio's workbooks read by GDAL. Field names, feature counts and values must "
        "match; numbers compared as numbers, fractions of a second within 2 ms. Known differences, "
        "reported as not compared: a boolean column with other numbers stays boolean in GDAL, which "
        "loses the values, and GDAL ignored HEADERS=DISABLE on a sheet of cells without references.",
    )
    if missing_modules("osgeo"):
        s.skipped = "needs osgeo"
        return s
    if shutil.which("ogr2ogr") is None:
        s.skipped = "needs the GDAL command-line tools (ogr2ogr)"
        return s
    with tempfile.TemporaryDirectory(prefix="terrio-xlsx-suite-") as tmp:
        report = os.path.join(tmp, "report.json")
        code, out, err = run([sys.executable, str(SCRIPTS / "compare_xlsx_with_gdal.py"), "--terrio", ctx.terrio, "--json", report])
        if not os.path.isfile(report):
            s.error = tail(err or out)
            return s
        for r in json.loads(Path(report).read_text())["cases"]:
            status = NOT_COMPARED if r.get("known") else r["status"]
            s.cases.append(Case(r["name"].split(":")[0], r["name"], status, r.get("detail", "")))
    return s


def suite_xlsx_layout(ctx):
    """XLSX layout options against openpyxl, which GDAL has no behavior to compare with."""
    s = Suite(
        "xlsx-layout",
        "XLSX layout options",
        "openpyxl",
        "Workbooks written with terrio's layout options loaded by openpyxl: values, bold headers, frozen "
        "panes, filters, column widths, number formats and the creation time. Workbooks written by "
        "openpyxl, with merged headings over several rows and a table away from A1, read by terrio.",
    )
    if missing_modules("openpyxl"):
        s.skipped = "needs openpyxl"
        return s
    with tempfile.TemporaryDirectory(prefix="terrio-xlsx-layout-") as tmp:
        report = os.path.join(tmp, "report.json")
        code, out, err = run([sys.executable, str(SCRIPTS / "compare_xlsx_with_openpyxl.py"), "--terrio", ctx.terrio, "--json", report])
        if not os.path.isfile(report):
            s.error = tail(err or out)
            return s
        for r in json.loads(Path(report).read_text())["cases"]:
            s.cases.append(Case("xlsx layout", r["name"], r["status"], r.get("detail", "")))
    return s


def suite_xlsx_workbook(ctx):
    """Workbook authoring and lossless editing against openpyxl."""
    s = Suite(
        "xlsx-workbook", "XLSX workbook model", "openpyxl",
        "Authored typed cells, cached formulas, styles, dimensions, sheet views, validation, "
        "comments and print settings read by openpyxl. An openpyxl workbook edited by terrio "
        "keeps other cells and its chart, drawing, table and theme parts byte-for-byte. "
        "Formula expressions and supplied caches are checked; formulas are not evaluated.",
    )
    if missing_modules("openpyxl"):
        s.skipped = "needs openpyxl"
        return s
    example = Path(ctx.terrio).parent / "examples" / ("xlsx_workbook.exe" if os.name == "nt" else "xlsx_workbook")
    if not example.is_file():
        s.error = "needs cargo build -p terrio --example xlsx_workbook in the CLI's build profile"
        return s
    with tempfile.TemporaryDirectory(prefix="terrio-xlsx-workbook-") as tmp:
        workbook = Path(tmp, "workbook.xlsx")
        code, out, err = run([str(example), str(workbook)])
        if code:
            s.error = "Workbook authoring failed: " + tail(err or out)
            return s
        for group, script, source in (
            ("writer", "compare_xlsx_workbook_with_openpyxl.py", workbook),
            ("edit", "compare_xlsx_edit_with_openpyxl.py", example),
        ):
            report = Path(tmp, group + ".json")
            code, out, err = run([sys.executable, str(SCRIPTS / script), str(source), "--json", str(report)])
            try:
                rows = json.loads(report.read_text())["cases"]
                if not isinstance(rows, list) or not rows:
                    raise ValueError("empty or invalid cases")
                for row in rows:
                    status = row["status"]
                    if status not in (IDENTICAL, DIFFERS):
                        raise ValueError(f"invalid status: {status}")
                    s.cases.append(Case(group, row["name"], status, row.get("detail", "")))
            except (OSError, ValueError, KeyError, TypeError) as exc:
                s.error = f"{group} comparison report failed: {exc}; " + tail(err or out)
                return s
            if code and not (code == 1 and any(row["status"] == DIFFERS for row in rows)):
                s.error = f"{group} comparison exited {code}: " + tail(err or out)
                return s
    return s


def suite_vector_geom(ctx):
    """Vector geometry commands on real data against gdal vector and GEOS."""
    s = Suite(
        "vector-geom",
        "Vector geometry commands",
        "gdal vector, OGR and GEOS",
        "Tennessee and US counties, Las Vegas roads and Natural Earth countries and places: "
        "simplify, segmentize, swap-xy and set-geom-type against gdal vector, coordinate by "
        "coordinate; simplify --method douglas-peucker against OGR's Simplify (GEOS) coordinate by "
        "coordinate, leaving out features where either result is invalid; convex hulls by canonical WKB, concave hulls against OGR/GEOS by their edges (relative "
        "symmetric-difference area <= 1e-10, scaled Hausdorff distance <= 1e-10, both valid); combine and sort "
        "against GDAL 3.13's algorithms (GEOS's STR tree, GDAL's Hilbert code), ties aside.",
    )
    if missing_modules("osgeo", "shapely"):
        s.skipped = "needs osgeo with GEOS and shapely"
        return s
    if not shutil.which("gdal"):
        s.skipped = "needs the gdal command (GDAL >= 3.12)"
        return s
    from osgeo import gdal

    if int(gdal.VersionInfo("VERSION_NUM")) < 3120000:
        s.skipped = "needs GDAL >= 3.12 for the vector geometry commands"
        return s
    needed = ("TN_Counties.geojson", "UScounties.fgb", "las_vegas_roads.geojson", "ne_countries.zip", "ne_places.zip")
    if any(not os.path.isfile(os.path.join(ctx.data, name)) for name in needed):
        s.skipped = "needs " + ", ".join(needed) + " (scripts/fetch_test_data.sh)"
        return s
    with tempfile.TemporaryDirectory(prefix="terrio-vector-geom-") as tmp:
        report = os.path.join(tmp, "report.json")
        code, out, err = run(
            [
                sys.executable,
                str(SCRIPTS / "compare_vector_geom_with_gdal.py"),
                ctx.data,
                "--terrio",
                ctx.terrio,
                "--work-dir",
                os.path.join(tmp, "outputs"),
                "--json",
                report,
            ]
        )
        if code != 0:
            s.error = tail(err or out)
            return s
        try:
            results = json.loads(Path(report).read_text())["cases"]
        except (OSError, KeyError, json.JSONDecodeError) as e:
            s.error = str(e)
            return s
        for r in results:
            name = r["name"]
            group = next(g for g in ("simplify", "segmentize", "swap-xy", "set-geom-type", "convert", "convex-hull", "concave-hull", "combine", "sort") if name.startswith(g))
            detail = ""
            if r["status"] != IDENTICAL:
                detail = ", ".join(f"{k} {v:.3g}" if isinstance(v, float) else f"{k} {v}" for k, v in r.items() if k not in ("name", "status"))
            s.cases.append(Case(group, name, r["status"], detail))
    return s


def suite_curves(ctx):
    """RFC 49 circular-arc curves in GML/XPlanGML, GeoPackage, GeoParquet, INTERLIS and set-geom-type."""
    s = Suite(
        "curves",
        "Curved geometries (RFC 49)",
        "GDAL 3.13.3 (OGR, ogr2ogr, gdal vector)",
        "GML 3.2 / XPlanGML curves (Arc, ArcString, Circle, CircleByCenterPoint, ArcByCenterPoint, "
        "CompositeCurve, Polygon/Ring, Surface/PolygonPatch, MultiCurve, MultiSurface), GeoPackage "
        "round-trips with gpkg_extensions registration and exact arc R-tree envelopes, GML export "
        "read back by GDAL, set-geom-type (--linear, --curve, --multi, --single, --geometry-type), "
        "EPSG:25832 -> EPSG:4326 control-point reprojection, GeoParquet WKB round-trips, GeoJSON "
        "linearization and INTERLIS 2.3 ARC import. Exact ISO WKB for lossless round-trips; "
        "<= 1e-6 m for linearized UTM arcs (GDAL's unshifted circumcenter rounds ~2e-7 m at 5700 km) "
        "and trig-derived GML center-point arcs; <= 1e-8 deg for reprojected control points.",
    )
    if missing_modules("osgeo"):
        s.skipped = "needs osgeo"
        return s
    if not shutil.which("gdal") or not shutil.which("ogr2ogr"):
        s.skipped = "needs gdal and ogr2ogr (GDAL >= 3.12)"
        return s
    from osgeo import gdal

    if int(gdal.VersionInfo("VERSION_NUM")) < 3120000:
        s.skipped = "needs GDAL >= 3.12 for gdal vector set-geom-type"
        return s
    with tempfile.TemporaryDirectory(prefix="terrio-curves-") as tmp:
        report = os.path.join(tmp, "report.json")
        code, out, err = run(
            [
                sys.executable,
                str(SCRIPTS / "compare_curves_with_gdal.py"),
                "--terrio",
                ctx.terrio,
                "--work-dir",
                os.path.join(tmp, "outputs"),
                "--json",
                report,
            ]
        )
        if code != 0 and not os.path.isfile(report):
            s.error = tail(err or out)
            return s
        try:
            results = json.loads(Path(report).read_text())["cases"]
        except (OSError, KeyError, json.JSONDecodeError) as e:
            s.error = str(e)
            return s
        for r in results:
            name = r["name"]
            group = next(
                (
                    g
                    for g in (
                        "gml-read",
                        "gml-write",
                        "gpkg",
                        "set-geom-type",
                        "reproject",
                        "geoparquet",
                        "geojson",
                        "interlis",
                    )
                    if name.startswith(g)
                ),
                "curves",
            )
            detail = ""
            if r["status"] != IDENTICAL:
                detail = ", ".join(
                    f"{k} {v:.3g}" if isinstance(v, float) else f"{k} {v}"
                    for k, v in r.items()
                    if k not in ("name", "status")
                )
            s.cases.append(Case(group, name, r["status"], detail))
    return s


def suite_vector_clip(ctx):
    """Vector clipping on real county, road and place features."""
    suite = Suite("vector-clip", "Vector clipping", "GDAL 3.13.3 gdal vector clip",
                  "Tennessee counties, Las Vegas roads and Natural Earth places: bbox, polygon, "
                  "filtered vector templates, raster bounds and clipping-CRS transforms. "
                  "Exact schema/attributes/CRS/types and source IDs, per-dimension coverage. "
                  "Area symmetric difference <= 1e-9, relative line length <= 1e-9; "
                  "coordinate-scaled Hausdorff distance <= 1e-9. Transformed-boundary point inclusion is exact.")
    if missing_modules("osgeo", "shapely") or not shutil.which("gdal") or run(["gdal", "vector", "clip", "--help"])[0] != 0:
        suite.skipped = "needs GDAL 3.13 with the vector clip command, GEOS and shapely"
        return suite
    needed = ("TN_Counties.geojson", "las_vegas_roads.geojson", "ne_places/ne_10m_populated_places_simple.shp", "usgs_dem.tif")
    if any(not os.path.isfile(os.path.join(ctx.data, name)) for name in needed):
        suite.skipped = "needs " + ", ".join(needed)
        return suite
    code, out, err = run([sys.executable, str(SCRIPTS / "compare_vector_clip_with_gdal.py"), ctx.data,
                          "--terrio", ctx.terrio, "--json"])
    try:
        rows = json.loads(out)
    except (ValueError, TypeError) as error:
        suite.error = str(error) + ": " + tail(err or out)
        return suite
    if len(rows) != 27:
        suite.error = f"expected 27 vector clip comparisons, got {len(rows)}"
    for row in rows:
        suite.cases.append(Case("vector-clip", row["name"], row["status"], row.get("detail", "")))
    if code:
        suite.error = tail(err or out)
    return suite


def suite_raster_clip(ctx):
    """Raster clipping by bbox, polygon mask and template, on a real DEM and synthetic rasters."""
    suite = Suite("raster-clip", "Raster clipping", "GDAL 3.13.3 gdal raster clip",
                  "usgs_dem.tif with a Tennessee county moved onto it, plus synthetic UTM, internal-mask and "
                  "orthographic rasters: bbox and bbox CRS, geometry and template with --only-bbox and as a mask "
                  "(same and other CRS), --add-alpha, outside extents refused and allowed, point/line/mixed "
                  "templates. Size, geotransform, CRS, band count, data type, nodata, mask flags and masks, and "
                  "every pixel are exact. Both refusing is an expected rejection. Not compared, with the "
                  "differing pixels counted: an all-touched edge through pixel corners, the dataset mask "
                  "of a source clipped by a polygon (which terrio applies and GDAL's cutline warp ignores), and a "
                  "1-row extent difference on a sparse cross-CRS `warp` cutline from the curved Albers "
                  "`EPSG:5070 -> EPSG:4269` densified edge in `cutline_extent` (overlap pixels and metadata match).")
    if (
        missing_modules("osgeo", "numpy")
        or not shutil.which("gdal")
        or not shutil.which("gdalwarp")
        or run(["gdal", "raster", "clip", "--help"])[0] != 0
    ):
        suite.skipped = "needs GDAL 3.13 with the raster clip command, gdalwarp, and numpy"
        return suite
    needed = ("TN_Counties.geojson", "usgs_dem.tif")
    if any(not os.path.isfile(os.path.join(ctx.data, name)) for name in needed):
        suite.skipped = "needs " + ", ".join(needed)
        return suite
    code, out, err = run([sys.executable, str(SCRIPTS / "compare_raster_clip_with_gdal.py"), ctx.data,
                          "--terrio", ctx.terrio, "--json"])
    try:
        rows = json.loads(out)
    except (ValueError, TypeError) as error:
        suite.error = str(error) + ": " + tail(err or out)
        return suite
    if len(rows) != 40:
        suite.error = f"expected 40 raster clip comparisons, got {len(rows)}"
        return suite
    statuses = {"identical": IDENTICAL, "expected rejection": EXPECTED_REJECTION, "not compared": NOT_COMPARED}
    for row in rows:
        suite.cases.append(Case("raster-clip", row["name"], statuses.get(row["status"], DIFFERS), row.get("detail", "")))
    if code and not any(case.status == DIFFERS for case in suite.cases):
        suite.error = tail(err or out)
    return suite


def suite_coverage(ctx):
    """Polygon coverage errors against GDAL on real county boundaries."""
    suite = Suite("coverage", "Polygon coverage validation", "GDAL 3.13.3 gdal vector check-coverage",
                  "Projected Tennessee counties and derived splits, overlaps, duplicates and gaps. "
                  "Exact invalid edge sets, empty schema, output IDs, CRS, types and layer names; "
                  "valid feature correspondence with include-valid.")
    if missing_modules("osgeo") or not shutil.which("gdal") or run(["gdal", "vector", "check-coverage", "--help"])[0] != 0:
        suite.skipped = "needs GDAL with GEOS and the vector check-coverage command"
        return suite
    if not os.path.isfile(os.path.join(ctx.data, "TN_Counties.geojson")):
        suite.skipped = "needs TN_Counties.geojson (scripts/fetch_test_data.sh)"
        return suite
    code, out, err = run([sys.executable, str(SCRIPTS / "compare_coverage_with_gdal.py"), ctx.data, "--terrio", ctx.terrio, "--json"])
    try:
        rows = json.loads(out)
        for row in rows:
            suite.cases.append(Case("check-coverage", row["name"], row["status"], row["detail"]))
    except (ValueError, KeyError, TypeError) as error:
        suite.error = f"{error}: {tail(err or out)}"
        return suite
    if code:
        suite.error = tail(err or "coverage comparison process failed")
    return suite


def suite_coverage_simplify(ctx):
    """Shared coverage simplification, including metadata and global topology."""
    suite = Suite("coverage-simplify", "Coverage simplification", "GDAL 3.13.3 gdal vector simplify-coverage",
                  "Projected Tennessee counties, shared zigzags, holes, islands, empty polygons and active-layer copying. "
                  "Exact retained edge coordinates/multiplicity, attributes, output IDs, types, CRS and names. "
                  "GDAL independently checks output coverage validity.")
    if missing_modules("osgeo") or not shutil.which("gdal") or run(["gdal", "vector", "simplify-coverage", "--help"])[0] != 0:
        suite.skipped = "needs GDAL with GEOS and the vector simplify-coverage command"
        return suite
    if not os.path.isfile(os.path.join(ctx.data, "TN_Counties.geojson")):
        suite.skipped = "needs TN_Counties.geojson (scripts/fetch_test_data.sh)"
        return suite
    code, out, err = run([sys.executable, str(SCRIPTS / "compare_coverage_simplify_with_gdal.py"), ctx.data, "--terrio", ctx.terrio, "--json"])
    try:
        for row in json.loads(out):
            suite.cases.append(Case("simplify-coverage", row["name"], row["status"], row["detail"]))
    except (ValueError, KeyError, TypeError) as error:
        suite.error = f"{error}: {tail(err or out)}"
        return suite
    if code and (code != 1 or err.strip() or not any(c.status == DIFFERS for c in suite.cases)):
        suite.error = tail(err or f"coverage simplification comparison process failed (exit {code})")
    return suite


def suite_layer_algebra(ctx):
    """All seven layer-algebra operations on polygons, lines, points and collections."""
    suite = Suite("layer-algebra", "Vector layer algebra", "GDAL 3.13.3 / OGR layer algebra",
                  "Seven operations, both lower-dimension settings, null/empty and collection inputs, "
                  "projected Tennessee counties and Las Vegas roads. Schema, attributes, sequential IDs, CRS, feature types and validity; "
                  "exact normalized WKB where equal, otherwise polygon relative area tolerance 1e-7, "
                  "line relative length 1e-8 and bidirectional vertex distance 1e-7 CRS units.")
    if missing_modules("osgeo"):
        suite.skipped = "needs GDAL with GEOS"
        return suite
    from osgeo import gdal, ogr
    suite.reference = f"GDAL {gdal.VersionInfo('RELEASE_NAME')} / OGR layer algebra"
    try:
        if ogr.CreateGeometryFromWkt("POINT (0 0)").Buffer(1) is None:
            raise RuntimeError("GEOS unavailable")
    except Exception:
        suite.skipped = "needs GDAL with GEOS"
        return suite
    if not all(os.path.isfile(os.path.join(ctx.data, name)) for name in ["TN_Counties.geojson", "las_vegas_roads.geojson"]):
        suite.skipped = "needs real counties and roads (scripts/fetch_test_data.sh)"
        return suite
    code, out, err = run([sys.executable, str(SCRIPTS / "compare_layer_algebra_with_gdal.py"), ctx.data, "--terrio", ctx.terrio, "--json"])
    try:
        for row in json.loads(out):
            suite.cases.append(Case("layer-algebra", row["name"], row["status"], row["detail"]))
    except (ValueError, KeyError, TypeError) as error:
        suite.error = f"{error}: {tail(err or out)}"
        return suite
    if code and not any(case.status == DIFFERS for case in suite.cases):
        suite.error = tail(err or "layer algebra comparison process failed")
    return suite


def suite_pipeline(ctx):
    """Composed raster/vector operations and bidirectional saved definitions."""
    suite = Suite("pipeline", "Raster/vector pipelines", "GDAL 3.13.3 pipelines",
                  "Pixels, masks, types, nodata, color, CRS and affine transforms; vector schemas, "
                  "attributes, validity and geometry. Polygon relative area tolerance 1e-7 (buffer 5e-4), "
                  "line relative length 1e-8 and displacement 1e-7, point displacement 1e-8. "
                  "Derived statistics and GDALG definitions produced by each implementation. "
                  "A discrete GeoPackage writer-ID policy difference is explicitly recorded; native sequential IDs are independently checked.")
    if missing_modules("osgeo", "numpy") or shutil.which("gdal") is None or run(["gdal", "pipeline", "--help"])[0] != 0:
        suite.skipped = "needs GDAL pipeline command, bindings and NumPy"
        return suite
    if not all(os.path.isfile(os.path.join(ctx.data, name)) for name in ["usgs_dem.tif", "TN_Counties.geojson"]):
        suite.skipped = "needs real DEM and counties (scripts/fetch_test_data.sh)"
        return suite
    code, out, err = run([sys.executable, str(SCRIPTS / "compare_pipeline_with_gdal.py"), ctx.data, "--terrio", ctx.terrio, "--json"], {"TERRIO_WARP_GRID": "GDAL"})
    try:
        for row in json.loads(out):
            suite.cases.append(Case("pipeline", row["name"], row["status"], row["detail"]))
    except (ValueError, KeyError, TypeError) as error:
        suite.error = f"{error}: {tail(err or out)}"
        return suite
    if code and not any(case.status == DIFFERS for case in suite.cases):
        suite.error = tail(err or "pipeline comparison process failed")
    return suite


def suite_coverage_clean(ctx):
    """Coverage cleaning against GDAL on county boundaries and overlaps."""
    suite = Suite("coverage-clean", "Polygon coverage cleaning", "GDAL 3.13.3 gdal vector clean-coverage",
                  "Projected Tennessee counties, overlaps, duplicates, enclosed gaps and inlets; "
                  "all four merge strategies and deterministic three-rectangle probes. Exact schema/attributes/IDs/types/CRS; "
                  "relative symmetric-difference area tolerance 1e-8 and independent coverage validity. "
                  "Ordering differences require an exact cyclic-input GDAL match or independent legal greedy-merge witnesses for both outputs; "
                  "the latter do not claim per-feature geometry/type equality.")
    if missing_modules("osgeo") or not shutil.which("gdal") or run(["gdal", "vector", "clean-coverage", "--help"])[0] != 0:
        suite.skipped = "needs GDAL with GEOS and the vector clean-coverage command"
        return suite
    if not os.path.isfile(os.path.join(ctx.data, "TN_Counties.geojson")):
        suite.skipped = "needs TN_Counties.geojson (scripts/fetch_test_data.sh)"
        return suite
    code, out, err = run([sys.executable, str(SCRIPTS / "compare_coverage_clean_with_gdal.py"), ctx.data, "--terrio", ctx.terrio, "--json"])
    try:
        rows = json.loads(out)
        for row in rows:
            suite.cases.append(Case("clean-coverage", row["name"], row["status"], row["detail"]))
    except (ValueError, KeyError, TypeError) as error:
        suite.error = f"{error}: {tail(err or out)}"
        return suite
    if code:
        suite.error = tail(err or "coverage cleaning comparison process failed")
    return suite


def suite_stac_metadata(ctx):
    """Compare local STAC band metadata with GDAL and declared STAC values.

    Args:
        ctx: Conformance context with the Terrio executable path.

    Returns:
        Suite: Shared-field comparisons and explicitly additional STAC metadata checks.
    """
    suite = Suite(
        "stac-metadata",
        "STAC mosaic band metadata",
        "GDAL STACIT and STAC 1.1",
        "Local two-band fixtures in STAC 1.0 and 1.1 form. Descriptions, colour interpretations, "
        "shared metadata values, pixels, types, nodata and georeferencing agree "
        "with GDAL. Additional raster metadata and warnings are checked against declared STAC "
        "values; raster scale and offset remain metadata rather than applied pixel transforms. "
        "Unset TIFF scale/offset and GDAL's explicit identity values 1/0 are normalized.",
    )
    if missing_modules("osgeo", "numpy"):
        suite.skipped = "needs GDAL Python bindings and NumPy"
        return suite
    from osgeo import gdal

    if gdal.GetDriverByName("STACIT") is None:
        suite.skipped = "needs GDAL with the STACIT driver"
        return suite
    suite.reference = (
        "GDAL " + gdal.VersionInfo("RELEASE_NAME") + " STACIT; STAC 1.1 raster metadata"
    )
    code, out, err = run(
        [sys.executable, str(SCRIPTS / "compare_stac_geozarr.py"), "stac-metadata"],
        {"TERRIO_BIN": ctx.terrio},
    )
    for line in out.splitlines():
        if line.startswith(("ok   ", "FAIL ")):
            suite.cases.append(
                Case(
                    "STACIT",
                    line[5:],
                    IDENTICAL if line.startswith("ok   ") else DIFFERS,
                )
            )
    if len(suite.cases) != 14:
        suite.error = (
            f"expected 14 metadata comparisons, got {len(suite.cases)}: "
            + tail(err or out)
        )
    elif code and not any(case.status == DIFFERS for case in suite.cases):
        suite.error = tail(err or "STAC metadata comparison failed")
    return suite


def suite_wfs(ctx):
    """Local GML authority exports, axis controls and public WFS reads versus GDAL."""
    suite = Suite("wfs", "WFS services and extensionless responses", "GDAL WFS/GML/GeoJSON",
                  "Local GML EPSG/ESRI/IAU authority exports and northing-first/easting-first/geographic controls with URN/URL/legacy names and reprojection. "
                  "Public WFS 1.0/1.1/2.0 catalogs; selected complete layers and opaque GetFeature URLs. "
                  "Exact field names, attributes, source IDs and CRS; field types checked, with direct GML integer inference differences reported. "
                  "Every linear geometry vertex within 1e-8 CRS units. Unavailable reference services are not compared. Generated numeric FIDs are ignored. "
                  "GML open options on northing-first EPSG:2180 parcels: exact coordinates, CRS, field names, types and values, "
                  "with GDAL's dropped leading spaces and its schema types under GML_FIELDTYPES=ALWAYS_STRING reported as known differences.")
    if missing_modules("osgeo"):
        suite.skipped = "needs GDAL Python bindings"
        return suite
    command = [sys.executable, str(SCRIPTS / "compare_wfs_with_gdal.py"), "--terrio", ctx.terrio, "--json"]
    if ctx.remote:
        command.append("--remote")
    code, out, err = run(command)
    try:
        for row in json.loads(out):
            suite.cases.append(Case("wfs", row["name"], row["status"], row["detail"]))
    except (ValueError, KeyError, TypeError) as error:
        suite.error = f"{error}: {tail(err or out)}"
    if code and not suite.error and not any(case.status == DIFFERS for case in suite.cases):
        suite.error = tail(err or "WFS comparison failed")
    complete, detail = _pytest_module_conformance(
        ctx, "test_vector_export_crs_loss.py", selection="named_gml_coordinates_agree_with_gdal", expected_count=3)
    suite.cases.append(Case("GML", "EPSG, ESRI and IAU authority-order exports", IDENTICAL if complete else DIFFERS, detail))
    complete, detail = _pytest_module_conformance(
        ctx, "test_gml_open_options.py", selection="agree_with_gdal", expected_count=12)
    suite.cases.append(Case("GML", "SWAP_COORDINATES, INVERT_AXIS_ORDER_IF_LAT_LONG, GML_FIELDTYPES and XSD open options "
                            "(coordinates, CRS, field names and types, values other than surrounding spaces)",
                            IDENTICAL if complete else DIFFERS, detail))
    # Documented differences stay DIFFERS whether or not their tests confirm them.
    confirmed, detail = _pytest_module_conformance(
        ctx, "test_gml_open_options.py", selection="differ_from_gdal or differs_from_gdal", expected_count=4)
    suite.cases.append(Case("GML", "GML open options: known differences (GDAL drops leading spaces; "
                            "GDAL keeps schema types under GML_FIELDTYPES=ALWAYS_STRING)", DIFFERS,
                            ("Documented differences confirmed. " if confirmed else "Documented differences not confirmed. ") + detail))
    return suite


def suite_oapif(ctx):
    """Public OGC API Features pages through every supported surface."""
    suite = Suite("oapif", "OGC API Features", "GDAL 3.13.3 OAPIF",
                  "Live pygeoapi lakes and PDOK BAG buildings; paging, schema, bbox, storage CRS and authority axes. "
                  "Every attribute and geometry coordinate checked, coordinates within 1e-8 source units. "
                  "Advertised string dates and nested JSON remain lossless native representations; "
                  "GDAL inferred dates and href StringLists are explicitly normalized and reported; advertised absent fields checked null. "
                  "Source IDs checked as attributes where present; generated output FIDs excluded.")
    if missing_modules("osgeo", "terrio"):
        suite.skipped = "needs GDAL and current Python bindings"
        return suite
    from osgeo import gdal
    if int(gdal.VersionInfo("VERSION_NUM")) < 3130000:
        suite.skipped = "needs GDAL >= 3.13 for the reference comparisons"
        return suite
    command = [sys.executable, str(SCRIPTS / "compare_oapif_with_gdal.py"), "--terrio", ctx.terrio, "--json"]
    package = ROOT / "js/pkg-node/terrio.js"
    node = node_exports_available(package, ["openOapif"]) and node_gpkg_writer_available(package)
    if node:
        command += ["--node-package", str(package)]
    if ctx.remote:
        command.append("--remote")
    code, out, err = run(command)
    try:
        rows = json.loads(out)
        for row in rows:
            status = {"identical": IDENTICAL, "tolerance": TOLERANCE, "not compared": NOT_COMPARED}.get(row["status"], DIFFERS)
            suite.cases.append(Case("oapif", row["name"], status, row["detail"]))
        if ctx.remote and len(rows) != (15 if node else 10):
            suite.cases.append(Case("oapif", "complete public comparisons", NOT_COMPARED, "one or more public reference services unavailable"))
    except (ValueError, KeyError, TypeError) as error:
        suite.error = f"{error}: {tail(err or out)}"
    if code and not suite.error and not any(case.status == DIFFERS for case in suite.cases):
        suite.error = tail(err or "OAPIF comparison failed")
    if not node:
        suite.cases.append(Case("oapif", "Node/WASM", NOT_COMPARED, "build js/pkg-node and install Node"))
    return suite


def suite_complex_writes(ctx):
    suite = Suite("complex-writes", "Complex GeoTIFF writes", "GDAL",
                  "Exact sample types, values, nodata, masks, CRS and transforms for complex "
                  "whole/streamed writes and copies; CInt32 values above 2^24, integer saturation "
                  "and a real Landsat-derived complex grid are included. Compressed byte identity "
                  "with GDAL is not asserted.")
    missing = missing_modules("pytest", "osgeo", "numpy", "terrio")
    if missing:
        suite.skipped = "needs the Python modules " + ", ".join(missing)
        return suite
    code, version, err = run([sys.executable, "-c", "from osgeo import gdal, gdal_array; print(gdal.VersionInfo('RELEASE_NAME'))"])
    if code:
        suite.skipped = "needs GDAL's NumPy bindings (osgeo.gdal_array): " + tail(err)
        return suite
    if not (Path(ctx.data) / "landsat7.tif").is_file():
        suite.skipped = "needs landsat7.tif to run the complete complex-write comparison module"
        return suite
    suite.reference = "GDAL " + version.strip()
    passed, detail = _pytest_module_conformance(ctx, "test_rio_complex_writer.py")
    suite.cases.append(Case("Complex GDAL decoding", "write and copy assertions including Landsat",
                            IDENTICAL if passed else DIFFERS, detail))
    return suite


def _pytest_module_conformance(ctx, filename, *, selection=None, expected_count=None):
    """Require every intended comparison and its successful JUnit report.

    Args:
        ctx: Conformance context with a data directory.
        filename: Test module under python/tests.
        selection: Optional explicit pytest keyword expression.
        expected_count: Required number of comparisons, when known.

    Returns:
        tuple: Whether all comparisons passed, and a report detail string.
    """
    command = [sys.executable, "-m", "pytest", "-o", "addopts=", "-q",
               str(ROOT / "python/tests" / filename)]
    if selection is not None:
        command += ["-k", selection]
    env = {"TERRIO_TEST_DATA": os.path.abspath(ctx.data), "PYTEST_ADDOPTS": ""}
    code, collected, err = run(command + ["--collect-only"], env)
    expected = sum("::" in line and Path(line.split("::", 1)[0]).name == filename
                   for line in collected.splitlines())
    if (code or not expected or (selection is None and "deselected" in collected)
            or (expected_count is not None and expected != expected_count)):
        return False, "Could not collect the complete test module. " + tail(err or collected)
    with tempfile.TemporaryDirectory(prefix="terrio-pytest-conformance-") as directory:
        report = Path(directory) / "results.xml"
        code, out, err = run(command + [f"--junitxml={report}"], env)
        try:
            cases = ET.parse(report).getroot().findall(".//testcase")
            complete = len(cases) == expected and all(
                case.find("failure") is None and case.find("error") is None and case.find("skipped") is None
                for case in cases)
            detail = f"{len(cases)} of {expected} collected tests reported. "
        except (OSError, ET.ParseError) as error:
            complete = False
            detail = f"Pytest report unavailable: {error}. "
    return code == 0 and complete and (selection is not None or "deselected" not in out), detail + tail(err or out)


def suite_jp2_writer(ctx):
    code, version, _ = run([sys.executable, "-c", "import rasterio; print(rasterio.__gdal_version__)"])
    reference = f"GDAL {version.strip()} (rasterio)" if code == 0 else "GDAL (rasterio unavailable)"
    suite = Suite("jp2-writer", "JPEG 2000 creation options", reference,
                  "Lossless defaults and progressive final layers preserve exact pixels. "
                  "Lossy quality changes sizes and pixels; independent GDAL decoding, types, "
                  "georeferencing and reversibility match, including real Landsat RGB. "
                  "Rate targets are approximate; encoder byte identity is not claimed.")
    missing = missing_modules("rasterio", "pytest", "terrio", "numpy")
    if missing:
        suite.skipped = "needs the Python modules " + ", ".join(missing)
        return suite
    complete, detail = _pytest_module_conformance(ctx, "test_jp2_writer.py")
    suite.cases.append(Case("JP2 GDAL decoding", "path/memory options and Landsat decoding",
                            IDENTICAL if complete else DIFFERS,
                            "Exact decoding/metadata comparisons and creation-option assertions; "
                            "GDAL encoder parity is not asserted. " + detail))
    return suite


def suite_lerc_writer(ctx):
    code, version, _ = run([sys.executable, "-c", "import rasterio; print(rasterio.__gdal_version__)"])
    reference = f"GDAL {version.strip()} (rasterio)" if code == 0 else "GDAL (rasterio unavailable)"
    s = Suite("lerc-writer", "LERC GeoTIFF and COG tiles", reference,
              "Synthetic 300 x 200 rasters in 128 x 128 tiles, so the right and bottom tiles are "
              "partial: the valid-pixel mask of every stored LERC blob, padding included, and the "
              "padding bytes of uncompressed tiles, at every COG level; the pixels read back are "
              "GDAL's exactly.")
    missing = missing_modules("rasterio", "pytest", "terrio", "numpy")
    if missing:
        s.skipped = "needs the Python modules " + ", ".join(missing)
        return s
    complete, detail = _pytest_module_conformance(ctx, "test_gtiff_padding.py", expected_count=36)
    s.cases.append(Case("Edge-tile padding", "float, integer, band- and pixel-interleaved; GTiff and COG",
                        IDENTICAL if complete else DIFFERS, detail))
    return s


def suite_webp_writer(ctx):
    code, version, _ = run([sys.executable, "-c", "import rasterio; print(rasterio.__gdal_version__)"])
    reference = f"GDAL {version.strip()} (rasterio)" if code == 0 else "GDAL (rasterio unavailable)"
    s = Suite("webp-writer", "WebP creation options", reference,
              "Default/explicit lossless pixels are exact; lossy quality changes bytes and pixels, "
              "with exact alpha and independent GDAL decoding, including real Landsat RGB. "
              "Malformed QUALITY is refused rather than parsed as zero, a deliberate difference from GDAL. "
              "Lossy encoder bytes, size and PSNR are not compared with libwebp. "
              "Synthetic tile controls require at least 30 dB PSNR and no damaged macroblocks, "
              "using independent libwebp/GDAL decoding.")
    missing = missing_modules("rasterio", "pytest", "terrio", "numpy", "PIL")
    if missing:
        s.skipped = "needs the Python modules " + ", ".join(missing)
        return s
    complete, detail = _pytest_module_conformance(ctx, "test_webp_writer.py")
    s.cases.append(Case("WEBP GDAL decoding", "path/memory options and Landsat decoding",
                        IDENTICAL if complete else DIFFERS,
                        "Exact decoding/alpha comparisons and creation-option assertions; "
                        "GDAL encoder parity is not asserted. " + detail))
    complete, detail = _pytest_module_conformance(ctx, "test_webp_lossy_damage.py", expected_count=17)
    s.cases.append(Case("Lossy VP8", "30 tiles at 11 qualities and default GeoTIFF WebP",
                        TOLERANCE if complete else DIFFERS,
                        "At least 30 dB PSNR versus input; no 16x16 macroblock with mean error above 20. "
                        "Independent libwebp/GDAL decoding, not encoder parity. " + detail))
    return s


SUITES = OrderedDict(
    [
        ("summaries", suite_summaries),
        ("subdatasets", suite_subdatasets),
        ("histograms", suite_histograms),
        ("vector-roundtrip", suite_vector_roundtrip),
        ("vector-cursor", suite_vector_cursor),
        ("pyogrio-buffers", suite_pyogrio_buffers),
        ("cad", suite_cad),
        ("cityjson", suite_cityjson),
        ("cityjson-write", suite_cityjson_write),
        ("citygml-write", suite_citygml_write),
        ("citygml", suite_citygml),
        ("shapefile-archives", suite_shapefile_archives),
        ("vsi", suite_vsi),
        ("vector-byte-packaging", suite_vector_byte_packaging),
        ("shapefile-rings", suite_shapefile_rings),
        ("shapefile-multipatch", suite_shapefile_multipatch),
        ("shapefile-deleted", suite_shapefile_deleted),
        ("raster-roundtrip", suite_raster_roundtrip),
        ("complex-writes", suite_complex_writes),
        ("jp2-writer", suite_jp2_writer),
        ("lerc-writer", suite_lerc_writer),
        ("webp-writer", suite_webp_writer),
        ("deflate", suite_deflate),
        ("bigtiff", suite_bigtiff),
        ("supplied-overviews", suite_supplied_overviews),
        ("cog-copy-overviews", suite_cog_copy_overviews),
        ("windows", suite_windows),
        ("ops", suite_ops),
        ("raster-masks", suite_raster_masks),
        ("integer-nodata-masks", suite_integer_nodata_masks),
        ("exact-integer-nodata", suite_exact_integer_nodata),
        ("warp-policy", suite_warp_policy),
        ("warp-matrix", suite_warp_matrix),
        ("benchmark-metadata", suite_benchmark_metadata),
        ("benchmark-compat", suite_benchmark_compat),
        ("catalogs", suite_catalogs),
        ("stac-metadata", suite_stac_metadata),
        ("vrt", suite_vrt),
        ("jp2-colors", suite_jp2_colors),
        ("pam-metadata", suite_pam_metadata),
        ("overviews", suite_overviews),
        ("packed-tiff", suite_packed_tiff),
        ("warp-grid", suite_warp_grid),
        ("longitude-period", suite_longitude_period),
        ("sum-overviews", suite_sum_overviews),
        ("translate-overviews", suite_translate_overviews),
        ("raster-manage", suite_raster_manage),
        ("indexes", suite_indexes),
        ("geolocation", suite_geolocation),
        ("dem-calc", suite_dem_calc),
        ("cumulative-viewshed", suite_cumulative_viewshed),
        ("fractional-zonal", suite_fractional_zonal),
        ("gpkg-repack", suite_gpkg_repack),
        ("gpkg-validate", suite_gpkg_validate),
        ("gpkg-tables", suite_gpkg_tables),
        ("pansharpen", suite_pansharpen),
        ("vector-grid", suite_vector_grid),
        ("lineref", suite_lineref),


        ("raster-query", suite_raster_query),
        ("raster-pixel", suite_raster_pixel),
        ("blend", suite_blend),
        ("palette", suite_palette),
        ("raster-tiles", suite_raster_tiles),
        ("retile", suite_retile),
        ("tile-publication", suite_tile_publication),
        ("cog-validate", suite_cog_validate),
        ("cog-area-matched", suite_cog_area_matched),
        ("identify", suite_identify),
        ("dataset-files", suite_dataset_files),
        ("parquet-metadata", suite_parquet_metadata),
        ("parquet-zstd", suite_parquet_zstd),
        ("dataset-check", suite_dataset_check),
        ("focal", suite_focal),
        ("vector-ops", suite_vector_ops),
        ("grouped-spatial-sql", suite_grouped_spatial_sql),
        ("multidim", suite_multidim),
        ("netcdf-incremental", suite_incremental_netcdf),
        ("mdmosaic", suite_mdmosaic),
        ("topology", suite_topology),
        ("layer-algebra", suite_layer_algebra),
        ("pipeline", suite_pipeline),
        ("coverage", suite_coverage),
        ("coverage-simplify", suite_coverage_simplify),
        ("coverage-clean", suite_coverage_clean),
        ("vector-geom", suite_vector_geom),
        ("curves", suite_curves),
        ("vector-clip", suite_vector_clip),
        ("raster-clip", suite_raster_clip),
        ("vector-dataset", suite_vector_dataset),
        ("schema-dimensions", suite_schema_dimensions),
        ("flatgeobuf-output", suite_flatgeobuf_output),
        ("xlsx", suite_xlsx),
        ("xlsx-layout", suite_xlsx_layout),
        ("xlsx-workbook", suite_xlsx_workbook),
        ("rpftoc", suite_rpftoc),
        ("footprint", suite_footprint),
        ("analysis-bindings", suite_analysis_bindings),
        ("zonal-bindings", suite_zonal_bindings),
        ("analysis-output", suite_analysis_output),
        ("arrow", suite_arrow),
        ("gpkg", suite_gpkg),
        ("gpkg-paging", suite_gpkg_paging),
        ("gpkg-tiles", suite_gpkg_tiles),
        ("png-jpeg-reads", suite_png_jpeg_reads),
        ("streams", suite_streams),
        ("vector-ranges", suite_vector_ranges),
        ("ring-vertices", suite_ring_vertices),
        ("wfs", suite_wfs),
        ("oapif", suite_oapif),
        ("tiles", suite_tiles),
        ("grib", suite_grib),
        ("pointclouds", suite_pointclouds),
        ("lazy-geotiff", suite_lazy_geotiff),
        ("reduced-first-masks", suite_reduced_first_masks),
        ("hecras", suite_hecras),
        ("crs", suite_crs),
        ("crs-parameters", suite_crs_parameters),
        ("transform-batches", suite_transform_batches),
        ("transform-bounds", suite_transform_bounds),
        ("tiff-block-tags", suite_tiff_block_tags),
        ("geojson-crs", suite_geojson_crs),
        ("geocentric", suite_geocentric),
        ("perspective", suite_perspective),
        ("omerc-two-point", suite_omerc_two_point),
        ("igh", suite_igh),
        ("ob_tran", suite_ob_tran),
        ("qsc", suite_qsc),
        ("healpix", suite_healpix),
        ("isea", suite_isea),
        ("projjson", suite_projjson),
        ("projjson-export", suite_projjson_export),
        ("wkt1-strict-export", suite_wkt1_strict_export),
        ("iau", suite_iau),
        ("compound-crs", suite_compound_crs),
        ("wkt-keywords", suite_wkt_keywords),
        ("crs-list", suite_crs_list),
        ("crs-grids", suite_crs_grids),
    ]
)


def tally(cases):
    """Counts cases by status.

    Args:
        cases: The cases.

    Returns:
        A ``(total, identical, within tolerance, expected rejections, not compared, differing)`` tuple.
    """
    n = len(cases)
    same = sum(1 for c in cases if c.status == IDENTICAL)
    tol = sum(1 for c in cases if c.status == TOLERANCE)
    rejected = sum(1 for c in cases if c.status == EXPECTED_REJECTION)
    unchecked = sum(1 for c in cases if c.status == NOT_COMPARED)
    return n, same, tol, rejected, unchecked, n - same - tol - rejected - unchecked


def versions(ctx):
    """The versions of the tools compared, for the report header.

    Args:
        ctx: The run's context.

    Returns:
        A list of ``(name, version)`` pairs.
    """
    out = []
    code, rev, _ = run(["git", "rev-parse", "--short", "HEAD"])
    code_v, tv, _ = run([ctx.terrio, "--version"])
    out.append(("terrio", (tv.strip().split()[-1] if code_v == 0 else "?") + (f" ({rev.strip()})" if code == 0 else "")))
    try:
        from osgeo import gdal, osr

        out.append(("GDAL", gdal.__version__))
        out.append(("PROJ", ".".join(str(v) for v in proj_version(osr))))
    except ImportError:
        pass
    if shutil.which("pdal"):
        code, v, _ = run(["pdal", "--version"])
        m = re.search(r"pdal (\S+)", v)
        if m:
            out.append(("PDAL", m[1]))
    if importlib.util.find_spec("laspy"):
        import laspy

        out.append(("laspy", laspy.__version__))
    return out


def proj_version(osr):
    """PROJ's version as GDAL reports it.

    Args:
        osr: GDAL's ``osr`` module.

    Returns:
        ``(major, minor, patch)``.
    """
    return osr.GetPROJVersionMajor(), osr.GetPROJVersionMinor(), osr.GetPROJVersionMicro()


def md_escape(text):
    """Escapes text for a Markdown table cell.

    Args:
        text: The text.

    Returns:
        The escaped text, on one line.
    """
    return text.replace("|", "\\|").replace("\n", " ").strip()


def markdown(suites, ctx, vers):
    """Writes the report.

    Args:
        suites: The suites that ran.
        ctx: The run's context.
        vers: Tool versions, from ``versions``.

    Returns:
        The Markdown text.
    """
    lines = [
        "# Conformance",
        "",
        "<!-- Generated by scripts/conformance.py: do not edit by hand. -->",
        "",
        (
            "terrio's results compared with GDAL's (and laspy's and PDAL's for point clouds) on real-world "
            "files: the files of `scripts/fetch_test_data.sh` (Natural Earth, USGS 3DEP, Sentinel-2, NASA "
            "ECOSTRESS and OPERA, OpenStreetMap and more, with copies GDAL derives in other formats), and "
            "synthetic rasters for the driver round trips. Each case is **identical** to the reference, "
            "**within tolerance** (the suite says which), an **expected rejection**, **not compared**, "
            "or **differs**."
        ),
        "",
        "Warp reference comparisons select `TERRIO_WARP_GRID=GDAL`; the separate warp-grid suite checks the default stable policy.",
        "",
        "See https://terrio.dev/testing/#the-conformance-suite for reference environment and build setup.",
        "Write fresh reports under the build directory; docs/conformance.md contains a dated CI snapshot.",
        "",
        f"Generated on {datetime.date.today().isoformat()} with " + ", ".join(f"{name} {v}" for name, v in vers) + ".",
        "",
        "## Summary",
        "",
        "| Suite | Reference | Cases | Identical | Within tolerance | Expected rejection | Not compared | Differs |",
        "|---|---|---:|---:|---:|---:|---:|---:|",
    ]
    totals = [0, 0, 0, 0, 0, 0]
    for s in suites:
        link = f"[{s.title}](#{re.sub(r'[^a-z0-9_ -]', '', s.title.lower()).replace(' ', '-')})"
        if s.skipped or s.error:
            note = f"skipped: {s.skipped}" if s.skipped else "could not run"
            lines.append(f"| {link} | {s.reference} | {note} | | | | | |")
            continue
        n, same, tol, rejected, unchecked, diff = tally(s.cases)
        totals = [a + b for a, b in zip(totals, (n, same, tol, rejected, unchecked, diff), strict=True)]
        lines.append(f"| {link} | {s.reference} | {n:,} | {same:,} | {tol:,} | {rejected:,} | {unchecked:,} | {diff:,} |")
    lines.append("| **All** | | " + " | ".join(f"**{t:,}**" for t in totals) + " |")
    for s in suites:
        lines += ["", f"## {s.title}", "", s.criteria, ""]
        if s.skipped:
            lines += [f"Skipped: {s.skipped}."]
            continue
        if s.error:
            lines += ["The suite could not run:", "", "```text", s.error, "```"]
            continue
        lines += ["| Format or operation | Cases | Identical | Within tolerance | Expected rejection | Not compared | Differs |", "|---|---:|---:|---:|---:|---:|---:|"]
        groups = OrderedDict()
        for c in s.cases:
            groups.setdefault(c.group, []).append(c)
        for group, cases in groups.items():
            n, same, tol, rejected, unchecked, diff = tally(cases)
            lines.append(f"| {md_escape(group)} | {n:,} | {same:,} | {tol:,} | {rejected:,} | {unchecked:,} | {diff:,} |")
        others = [c for c in s.cases if c.status != IDENTICAL]
        if others:
            limit = ctx.max_details
            lines += ["", "Cases that are not identical:", "", "| Format or operation | Case | Result | Details |", "|---|---|---|---|"]
            # Differences first, then the cases within tolerance.
            for c in sorted(others, key=lambda c: c.status != DIFFERS)[:limit]:
                lines.append(f"| {md_escape(c.group)} | {md_escape(c.name)} | {c.status} | {md_escape(c.detail)[:300]} |")
            if len(others) > limit:
                lines.append(f"| | ... and {len(others) - limit:,} more | | |")
    return "\n".join(lines) + "\n"


def load_baseline(path):
    """Load and validate a conformance baseline JSON file.

    Args:
        path: Path to the baseline JSON document.

    Returns:
        A normalized dict with ``allowed_skips`` (suite -> reason) and
        ``allowed_diffs`` (suite -> {case_name: reason}).
    """
    raw = json.loads(Path(path).read_text())
    if not isinstance(raw, dict):
        raise ValueError("conformance baseline must be a JSON object")
    if raw.get("schema_version") != 1:
        raise ValueError(f"unsupported baseline schema_version: {raw.get('schema_version')!r}")
    allowed_skips = raw.get("allowed_skips", {})
    allowed_diffs = raw.get("allowed_diffs", {})
    if not isinstance(allowed_skips, dict) or not all(isinstance(k, str) and isinstance(v, str) for k, v in allowed_skips.items()):
        raise ValueError("baseline allowed_skips must map suite names to reason strings")
    if not isinstance(allowed_diffs, dict):
        raise ValueError("baseline allowed_diffs must map suite names to case-name dicts")
    normalized_diffs = {}
    for suite_key, cases in allowed_diffs.items():
        if not isinstance(suite_key, str) or not isinstance(cases, dict):
            raise ValueError(f"baseline allowed_diffs[{suite_key!r}] must be an object")
        if not all(isinstance(name, str) and isinstance(reason, str) for name, reason in cases.items()):
            raise ValueError(f"baseline allowed_diffs[{suite_key!r}] entries must map case names to reason strings")
        normalized_diffs[suite_key] = dict(cases)
    return {
        "schema_version": 1,
        "description": str(raw.get("description", "")),
        "allowed_skips": dict(allowed_skips),
        "allowed_diffs": normalized_diffs,
    }


def baseline_case_key(case):
    """Return the stable baseline key for a case, scoping by group when present."""
    return f"{case.group}::{case.name}" if case.group else case.name


def evaluate_baseline(suites, baseline):
    """Compare executed suites against a ratcheted baseline.

    Only suites present in ``suites`` are checked, so ``--only`` subsets reuse
    the repository-wide baseline without flagging unexecuted suites.

    Args:
        suites: Executed ``Suite`` objects.
        baseline: Normalized dict from :func:`load_baseline`.

    Returns:
        A dict with ``errors``, ``unexpected_skips``, ``unexpected_diffs``,
        ``resolved_skips`` and ``resolved_diffs``.
    """
    allowed_skips = baseline["allowed_skips"]
    allowed_diffs = baseline["allowed_diffs"]
    errors = []
    unexpected_skips = []
    unexpected_diffs = []
    resolved_skips = []
    resolved_diffs = []

    for s in suites:
        if s.error:
            errors.append((s.key, s.error))
            continue
        if s.skipped:
            if s.key not in allowed_skips:
                unexpected_skips.append((s.key, s.skipped))
            continue
        if s.key in allowed_skips:
            resolved_skips.append(s.key)

        suite_allowed = allowed_diffs.get(s.key, {})
        actual_diffs = {}
        duplicate_diff_keys = []
        for c in s.cases:
            if c.status == DIFFERS:
                key = baseline_case_key(c)
                if key in actual_diffs:
                    duplicate_diff_keys.append(key)
                    continue
                actual_diffs[key] = c.detail
                if key not in suite_allowed:
                    unexpected_diffs.append((s.key, c.group, c.name, c.detail))
        if duplicate_diff_keys:
            errors.append((s.key, f"duplicate differing case key(s): {', '.join(sorted(set(duplicate_diff_keys)))}"))
        for key in sorted(suite_allowed):
            if key not in actual_diffs:
                resolved_diffs.append((s.key, key))

    return {
        "errors": errors,
        "unexpected_skips": unexpected_skips,
        "unexpected_diffs": unexpected_diffs,
        "resolved_skips": resolved_skips,
        "resolved_diffs": resolved_diffs,
    }


def write_baseline(suites, path, existing=None):
    """Write a baseline JSON file from executed suites.

    Preserves existing reasons for matching entries and keeps unexecuted suites
    from ``existing`` so partial ``--only`` updates remain safe.
    """
    allowed_skips = dict(existing["allowed_skips"]) if existing else {}
    allowed_diffs = {k: dict(v) for k, v in existing["allowed_diffs"].items()} if existing else {}
    added_diffs = []
    for s in suites:
        if s.error:
            continue
        if s.skipped:
            allowed_skips.setdefault(s.key, s.skipped)
            continue
        allowed_skips.pop(s.key, None)
        prior = allowed_diffs.get(s.key, {})
        diffs = {}
        for c in s.cases:
            if c.status == DIFFERS:
                key = baseline_case_key(c)
                if key in diffs:
                    raise ValueError(f"suite {s.key!r} has duplicate differing case key {key!r}")
                if key not in prior:
                    added_diffs.append((s.key, key))
                diffs[key] = prior.get(key, c.detail[:200] or "known difference")
        if diffs:
            allowed_diffs[s.key] = dict(sorted(diffs.items()))
        else:
            allowed_diffs.pop(s.key, None)
    if added_diffs:
        print(
            f"Note: --write-baseline recorded {len(added_diffs)} new differing case(s); review each reason before committing:",
            file=sys.stderr,
        )
        for suite_key, case_key in sorted(added_diffs):
            print(f"  + {suite_key} / {case_key}", file=sys.stderr)
    payload = {
        "schema_version": 1,
        "description": (
            "Explicitly documented known conformance differences and CI skips. "
            "Any new differs case, errored suite, or unlisted skipped suite fails CI."
        ),
        "allowed_skips": dict(sorted(allowed_skips.items())),
        "allowed_diffs": dict(sorted(allowed_diffs.items())),
    }
    Path(path).write_text(json.dumps(payload, indent=2) + "\n")


def baseline_markdown(check):
    """Render baseline check results as a Markdown section."""
    lines = ["", "## Baseline check", ""]
    if not (check["errors"] or check["unexpected_skips"] or check["unexpected_diffs"]):
        lines.append("Baseline check passed: zero suite errors, zero unexpected skips, zero new differences.")
    else:
        lines.append(
            f"Baseline check failed: {len(check['errors'])} suite error(s), "
            f"{len(check['unexpected_skips'])} unexpected skip(s), "
            f"{len(check['unexpected_diffs'])} new difference(s)."
        )
    if check["errors"]:
        lines += ["", "Suite errors:", ""]
        for suite_key, error in check["errors"]:
            lines.append(f"- `{suite_key}`: {md_escape(error)}")
    if check["unexpected_skips"]:
        lines += ["", "Unexpected skipped suites:", ""]
        for suite_key, reason in check["unexpected_skips"]:
            lines.append(f"- `{suite_key}`: {md_escape(reason)}")
    if check["unexpected_diffs"]:
        lines += ["", "New differences not in baseline:", "", "| Suite | Group | Case | Details |", "|---|---|---|---|"]
        for suite_key, group, name, detail in check["unexpected_diffs"]:
            lines.append(f"| `{suite_key}` | {md_escape(group)} | {md_escape(name)} | {md_escape(detail)[:300]} |")
    if check["resolved_skips"] or check["resolved_diffs"]:
        lines += ["", "Improvements (baseline entries now passing that can be removed):", ""]
        for suite_key in check["resolved_skips"]:
            lines.append(f"- Skip resolved: `{suite_key}`")
        for suite_key, name in check["resolved_diffs"]:
            lines.append(f"- Difference resolved: `{suite_key}` / `{name}`")
    return "\n".join(lines) + "\n"


def run_suites(names, runner, jobs):
    """Run ``names`` through ``runner`` using up to ``jobs`` worker threads in ``names`` order.

    Serializes ``DATA_WRITING_SUITES`` with respect to each other and defers
    ``DATA_SCANNING_SUITES`` until all selected ``DATA_WRITING_SUITES`` finish so
    concurrent GDAL PAM ``.aux.xml`` writes in the shared test data directory
    cannot race with recursive listings or PAM sidecar reads.
    """
    max_workers = max(1, jobs)
    if max_workers == 1 or len(names) <= 1:
        return [runner(name) for name in names]

    writers = [(idx, name) for idx, name in enumerate(names) if name in DATA_WRITING_SUITES]
    scanners = [(idx, name) for idx, name in enumerate(names) if name in DATA_SCANNING_SUITES]
    others = [
        (idx, name)
        for idx, name in enumerate(names)
        if name not in DATA_WRITING_SUITES and name not in DATA_SCANNING_SUITES
    ]

    results = [None] * len(names)
    writer_iter = iter(writers)
    scanner_iter = iter(scanners)
    other_iter = iter(others)
    in_flight = {}
    writer_active = False
    writers_done = not writers

    with concurrent.futures.ThreadPoolExecutor(max_workers=max_workers) as pool:

        def fill():
            nonlocal writer_active, writers_done
            while len(in_flight) < max_workers:
                if not writer_active and not writers_done:
                    nxt = next(writer_iter, None)
                    if nxt is not None:
                        idx, name = nxt
                        in_flight[pool.submit(runner, name)] = (idx, True)
                        writer_active = True
                        continue
                    writers_done = True
                if writers_done:
                    nxt = next(scanner_iter, None)
                    if nxt is not None:
                        idx, name = nxt
                        in_flight[pool.submit(runner, name)] = (idx, False)
                        continue
                nxt = next(other_iter, None)
                if nxt is not None:
                    idx, name = nxt
                    in_flight[pool.submit(runner, name)] = (idx, False)
                    continue
                break

        fill()
        while in_flight:
            done, _ = concurrent.futures.wait(in_flight, return_when=concurrent.futures.FIRST_COMPLETED)
            for fut in done:
                idx, is_writer = in_flight.pop(fut)
                results[idx] = fut.result()
                if is_writer:
                    writer_active = False
            fill()

    return results


def main():
    """Runs the suites and writes the report.

    Returns:
        The exit status.
    """
    ap = argparse.ArgumentParser(
        description=__doc__.splitlines()[0], formatter_class=argparse.RawDescriptionHelpFormatter, epilog="Suites: " + ", ".join(SUITES)
    )
    ap.add_argument("data", help="the test data directory (scripts/fetch_test_data.sh)")
    ap.add_argument("--terrio", default=str(ROOT / "target" / "release" / "terrio"), help="the terrio executable")
    ap.add_argument("--output", "-o", help="write the Markdown report here (default: standard output)")
    ap.add_argument("--json", help="also write every case as JSON here")
    ap.add_argument("--only", help="run only these suites (comma-separated)")
    ap.add_argument("--skip", help="skip these suites (comma-separated)")
    ap.add_argument("--jobs", "-j", type=int, default=3, help="suites run at once (default 3)")
    ap.add_argument("--remote", action="store_true", help="also compare windowed reads of public COGs over HTTP")
    ap.add_argument("--max-details", type=int, default=60, help="non-identical cases listed per suite (default 60)")
    ap.add_argument("--strict", action="store_true", help="exit non-zero when any case differs")
    ap.add_argument("--baseline", help="JSON baseline of allowed skips/diffs; fail on any new difference, skip or error")
    ap.add_argument("--write-baseline", help="write/update a baseline JSON file from this run's results")
    ap.add_argument("--hecras-data", help="the HEC-RAS corpus directory (default: hecras/ in the test data)")
    a = ap.parse_args()

    names = list(SUITES)
    if a.only:
        names = [n.strip() for n in a.only.split(",")]
    if a.skip:
        names = [n for n in names if n not in {s.strip() for s in a.skip.split(",")}]
    unknown = [n for n in names if n not in SUITES]
    if unknown:
        ap.error(f"unknown suite(s) {', '.join(unknown)} (suites: {', '.join(SUITES)})")
    if not os.path.isdir(a.data):
        ap.error(f"{a.data} is not a directory")
    baseline = load_baseline(a.baseline) if a.baseline else None
    # The HEC-RAS suite runs the library's tests through Cargo, not the CLI.
    hecras_only = names == ["hecras"]
    if not hecras_only and not os.path.exists(a.terrio):
        ap.error(f"{a.terrio} does not exist: run `cargo build --release` first, or pass --terrio")

    ctx = argparse.Namespace(
        data=a.data, terrio=os.path.abspath(a.terrio), remote=a.remote, max_details=a.max_details, hecras_data=a.hecras_data
    )
    ctx.names = {} if hecras_only else format_names(ctx.terrio)
    gdal_missing = missing_modules("osgeo", "numpy")

    def go(name):
        start = datetime.datetime.now()
        if gdal_missing and name not in GDAL_FREE_SUITES:
            fn = SUITES[name]
            s = Suite(name, name, "", fn.__doc__ or "")
            s.skipped = "needs the Python modules " + ", ".join(gdal_missing)
        else:
            try:
                s = SUITES[name](ctx)
            except Exception as e:  # noqa: BLE001 - report the suite as broken and go on
                s = Suite(name, name, "", "")
                s.error = f"{type(e).__name__}: {e}"
        s.seconds = (datetime.datetime.now() - start).total_seconds()
        n, same, tol, rejected, unchecked, diff = tally(s.cases)
        state = (
            f"skipped ({s.skipped})"
            if s.skipped
            else ("ERROR" if s.error else f"{n} cases: {same} identical, {tol} within tolerance, {rejected} expected rejection, {unchecked} not compared, {diff} differ")
        )
        print(f"{name:<17} {state} [{s.seconds:.0f} s]", file=sys.stderr, flush=True)
        return s

    suites = run_suites(names, go, a.jobs)

    if a.write_baseline:
        existing = load_baseline(a.write_baseline) if Path(a.write_baseline).is_file() else baseline
        write_baseline(suites, a.write_baseline, existing=existing)
        if a.baseline and Path(a.write_baseline).resolve() == Path(a.baseline).resolve():
            baseline = load_baseline(a.baseline)

    baseline_check = evaluate_baseline(suites, baseline) if baseline is not None else None
    report = markdown(suites, ctx, versions(ctx))
    if baseline_check is not None:
        report += baseline_markdown(baseline_check)
    if a.output:
        Path(a.output).write_text(report)
    else:
        sys.stdout.write(report)
    if a.json:
        data = [
            {
                "suite": s.key,
                "title": s.title,
                "skipped": s.skipped,
                "error": s.error,
                "seconds": s.seconds,
                "cases": [dataclasses.asdict(c) for c in s.cases],
            }
            for s in suites
        ]
        Path(a.json).write_text(json.dumps(data, indent=1))
    if any(s.error for s in suites):
        return 2
    if baseline_check is not None:
        if baseline_check["errors"] or baseline_check["unexpected_skips"] or baseline_check["unexpected_diffs"]:
            print(baseline_markdown(baseline_check), file=sys.stderr)
            return 1
        if baseline_check["resolved_skips"] or baseline_check["resolved_diffs"]:
            print(baseline_markdown(baseline_check), file=sys.stderr)
    if a.strict and any(c.status == DIFFERS for s in suites for c in s.cases):
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
