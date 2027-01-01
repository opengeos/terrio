#!/usr/bin/env python3
"""Compare terrio's raster operations with GDAL's tools on real files.

Runs ``terrio translate``/``warp``/``mosaic`` and the equivalent ``gdal_translate``,
``gdalwarp``, ``gdalbuildvrt`` and ``gdal_merge.py`` commands on the files fetched by
``scripts/fetch_test_data.sh``, then reports for each case whether the outputs have the same
size, geotransform and CRS, and how many pixels agree.

Usage:
    python scripts/compare_ops_with_gdal.py ../terrio-data [--terrio target/release/terrio]
        [--only NAME] [--json]

Needs GDAL's command-line tools and Python bindings (``osgeo``) with NumPy.
"""

import argparse
import json
import os
import shutil
import subprocess
import sys
import tempfile

import numpy as np
from osgeo import gdal, osr

import gdal_oracle

gdal.UseExceptions()


def run(cmd):
    """Runs a command and raises with its output when it fails.

    Args:
        cmd: The command and its arguments.
    """
    p = subprocess.run(cmd, capture_output=True, text=True)
    if p.returncode != 0:
        raise RuntimeError(f"{' '.join(cmd)}\n{p.stdout}{p.stderr}")


NETCDF_ATTRIBUTES = {
    "Conventions",
    "long_name",
    "standard_name",
    "units",
    "_FillValue",
    "_Unsigned",
    "valid_range",
    "grid_mapping",
    "grid_mapping_name",
    "crs_wkt",
    "spatial_ref",
    "GeoTransform",
    "semi_major_axis",
    "semi_minor_axis",
    "inverse_flattening",
    "longitude_of_prime_meridian",
    "longitude_of_central_meridian",
    "longitude_of_projection_origin",
    "latitude_of_projection_origin",
    "straight_vertical_longitude_from_pole",
    "standard_parallel",
    "scale_factor_at_central_meridian",
    "scale_factor_at_projection_origin",
    "false_easting",
    "false_northing",
}


def read(path):
    """Reads a raster's pixels, geotransform, CRS and nodata values.

    Args:
        path: The raster's path.

    Returns:
        A dict with ``data`` (bands × rows × cols, float64), ``gt``, ``srs`` and ``nodata``.
    """
    ds = gdal.Open(path)
    data = ds.ReadAsArray().astype(np.float64)
    if data.ndim == 2:
        data = data[np.newaxis]
    srs = ds.GetSpatialRef()
    nodata = [ds.GetRasterBand(i + 1).GetNoDataValue() for i in range(ds.RasterCount)]
    types = {gdal.GetDataTypeName(ds.GetRasterBand(i + 1).DataType) for i in range(ds.RasterCount)}
    # The netCDF attributes the writers record (not the source's own metadata, which GDAL copies,
    # nor what names the writer: GDAL's version and the history).
    md = {k: v for k, v in ds.GetMetadata().items() if "#" in k and k.split("#", 1)[1] in NETCDF_ATTRIBUTES}
    return {"data": data, "gt": ds.GetGeoTransform(), "srs": srs, "nodata": nodata, "type": ",".join(sorted(types)), "metadata": md}


def compare(gdal_path, terrio_path, tol, *, check_metadata=True):
    """Compares two rasters.

    Pixels are compared where GDAL's output is valid (not nodata). A pixel agrees exactly when
    the values are equal, and within tolerance when they differ by at most ``tol``.

    Args:
        gdal_path: GDAL's output.
        terrio_path: terrio's output.
        tol: The tolerance for the "within tolerance" count.
        check_metadata: Compare default-domain dataset/band metadata via :mod:`gdal_oracle`.

    Returns:
        A dict of comparison results.
    """
    g, t = read(gdal_path), read(terrio_path)
    res = {
        "size": f"{g['data'].shape[2]}x{g['data'].shape[1]}x{g['data'].shape[0]}",
        "same_size": g["data"].shape == t["data"].shape,
        "type": g["type"],
        "same_type": g["type"] == t["type"],
    }
    px = abs(g["gt"][1]) or 1.0
    res["gt_diff_px"] = max(abs(a - b) for a, b in zip(g["gt"], t["gt"])) / px
    lower_path = gdal_path.lower()
    is_tif = lower_path.endswith((".tif", ".tiff"))
    is_vrt = lower_path.endswith(".vrt")
    crs_diffs = gdal_oracle.compare_srs(
        g["srs"],
        t["srs"],
        check_datum_ellipsoid_names=is_tif or is_vrt,
        check_proj4_present=is_tif or is_vrt,
    )
    res["same_crs"] = not crs_diffs
    if gdal_path.endswith(".nc"):
        # netCDF attributes, as GDAL reads them from both files.
        res["same_metadata"] = g["metadata"] == t["metadata"]
    if not res["same_size"]:
        return res
    # Check full raster properties (nodata, masks, color tables/interp, metadata,
    # IMAGE_STRUCTURE, statistics, and overviews) via the shared GDAL oracle.
    check_ct = is_tif or is_vrt or lower_path.endswith(".png")
    check_ci = is_tif or is_vrt
    if check_ct or check_ci:
        g_ds, t_ds = gdal.Open(gdal_path), gdal.Open(terrio_path)
        extra_diffs = gdal_oracle.compare_raster_datasets(
            g_ds,
            t_ds,
            check_geotransform=False,
            check_pixels=False,
            check_crs=False,
            check_nodata=is_tif or is_vrt,
            check_type=False,
            check_masks=is_tif or is_vrt,
            check_color_table=check_ct,
            check_color_interp=check_ci,
            check_metadata=is_tif and check_metadata,
            check_image_structure=is_tif,
            check_statistics=is_tif,
            check_overviews=is_tif,
        )
        if extra_diffs:
            res["extra_diffs"] = extra_diffs
    gd, td = g["data"], t["data"]
    gnd = g["nodata"][0]
    tnd = t["nodata"][0]

    def invalid(a, nd):
        if nd is None:
            return np.zeros(a.shape, bool)
        return np.isnan(a) if np.isnan(nd) else a == nd

    gv, tv = ~invalid(gd, gnd), ~invalid(td, tnd)
    both = gv & tv
    n = int(both.sum())
    with np.errstate(invalid="ignore"):
        diff = np.abs(gd - td)
    diff[np.isnan(gd) & np.isnan(td)] = 0
    # Equal infinities (valid pixels once a nodata other than -inf is assigned) are equal.
    diff[gd == td] = 0
    diff[np.isnan(diff)] = np.inf
    diff = diff[both]
    res["valid_gdal"] = int(gv.sum())
    res["valid_mismatch"] = int((gv != tv).sum())
    res["differing"] = int((diff != 0).sum())
    res["exact"] = float((diff == 0).sum() / n) if n else 1.0
    res["within_tol"] = float((diff <= tol).sum() / n) if n else 1.0
    res["max_diff"] = float(diff.max()) if n else 0.0
    res["mean_diff"] = float(diff.mean()) if n else 0.0
    return res


def inner_cutline(raster, path):
    """Write a cutline within a raster's footprint: a pentagon inset from its corners, in WGS 84.

    Args:
        raster: The raster's path.
        path: The GeoJSON file to write.

    Returns:
        The path.
    """
    ds = gdal.Open(raster)
    gt, w, h = ds.GetGeoTransform(), ds.RasterXSize, ds.RasterYSize
    src = osr.SpatialReference(wkt=ds.GetProjection())
    dst = osr.SpatialReference()
    dst.ImportFromEPSG(4326)
    for s in (src, dst):
        s.SetAxisMappingStrategy(osr.OAMS_TRADITIONAL_GIS_ORDER)
    ct = osr.CoordinateTransformation(src, dst)
    # Fractions of the width and height.
    corners = [(0.15, 0.2), (0.85, 0.15), (0.9, 0.7), (0.5, 0.9), (0.1, 0.75), (0.15, 0.2)]
    ring = []
    for fx, fy in corners:
        x, y = gt[0] + fx * w * gt[1] + fy * h * gt[2], gt[3] + fx * w * gt[4] + fy * h * gt[5]
        lon, lat, _ = ct.TransformPoint(x, y)
        ring.append([lon, lat])
    feature = {"type": "Feature", "properties": {}, "geometry": {"type": "Polygon", "coordinates": [ring]}}
    with open(path, "w") as f:
        json.dump({"type": "FeatureCollection", "features": [feature]}, f)
    return path


def dem_with_holes(raster, path):
    """Write a 400 x 400 crop of a DEM with nodata holes: a disc, a band of rows and a lattice.

    Args:
        raster: The DEM's path (Float32 with a nodata value).
        path: The GeoTIFF file to write.

    Returns:
        The path.
    """
    ds = gdal.Translate(path, raster, srcWin=[1000, 1000, 400, 400])
    band = ds.GetRasterBand(1)
    nodata = band.GetNoDataValue()
    a = band.ReadAsArray()
    yy, xx = np.mgrid[:400, :400]
    a[(yy - 120) ** 2 + (xx - 200) ** 2 < 30**2] = nodata
    a[300:303, :] = nodata
    a[::17, ::23] = nodata
    band.WriteArray(a)
    ds = None
    return path


def integer_copy(raster, path, data_type, nodata):
    """Write an integer copy of a DEM with nodata holes (see ``dem_with_holes``).

    Args:
        raster: The Float32 DEM with holes.
        path: The GeoTIFF file to write.
        data_type: ``"Int16"`` (elevations as they are) or ``"Byte"`` (elevations in 4 m steps
            above 3000 m, clamped to 1-255).
        nodata: The copy's nodata value.

    Returns:
        The path.
    """
    src = gdal.Open(raster)
    band = src.GetRasterBand(1)
    a = band.ReadAsArray()
    valid = a != band.GetNoDataValue()
    if data_type == "Byte":
        values = np.clip((a - 3000) / 4, 1, 255).astype("uint8")
    else:
        values = np.round(a).astype("int16")
    values[~valid] = nodata
    ds = gdal.GetDriverByName("GTiff").Create(path, src.RasterXSize, src.RasterYSize, 1, gdal.GetDataTypeByName(data_type))
    ds.SetGeoTransform(src.GetGeoTransform())
    ds.SetProjection(src.GetProjection())
    ds.GetRasterBand(1).SetNoDataValue(nodata)
    ds.GetRasterBand(1).WriteArray(values)
    ds = None
    return path


def rgba_with_holes(raster, path):
    """Write a 256 x 256 Byte RGBA crop of a multiband raster with transparent holes and partial alpha.

    Args:
        raster: A multiband Byte raster path (e.g. Landsat).
        path: The GeoTIFF file to write.

    Returns:
        The path.
    """
    src = gdal.Open(raster)
    w, h = min(256, src.RasterXSize), min(256, src.RasterYSize)
    ds = gdal.Translate(path, src, srcWin=[200, 200, w, h], bandList=[1, 2, 3, 4], outputType=gdal.GDT_Byte)
    yy, xx = np.mgrid[:h, :w]
    alpha = np.full((h, w), 255, dtype="uint8")
    alpha[(yy - h // 2) ** 2 + (xx - w // 2) ** 2 < 28**2] = 0
    alpha[:12, :] = 0
    alpha[:, -12:] = 0
    alpha[h - 32 : h - 16, :] = np.linspace(0, 255, w, dtype="uint8")
    for idx, ci in enumerate((gdal.GCI_RedBand, gdal.GCI_GreenBand, gdal.GCI_BlueBand, gdal.GCI_AlphaBand), start=1):
        band = ds.GetRasterBand(idx)
        band.SetColorInterpretation(ci)
        band.DeleteNoDataValue()
    ds.GetRasterBand(4).WriteArray(alpha)
    ds = None
    return path


def cases(d, tmp):
    """The comparison cases: name, GDAL commands, terrio commands, outputs and tolerance.

    Args:
        d: The test data directory.
        tmp: A directory for intermediate files (VRTs written by GDAL).

    Returns:
        A list of dicts.
    """
    dem = f"{d}/usgs_dem.tif"
    lv = f"{d}/las_vegas_dem.tif"
    landsat = f"{d}/landsat.tif"
    eco = f"{d}/ECOv002_L2T_LSTE_26860_001_10SGD_20230401T203733_0710_01_LST.tif"
    cog = f"{d}/cog.tif"
    srtm = f"{d}/srtm90.tif"
    tiles = [f"{d}/USGS_1_n40w106.tif", f"{d}/USGS_1_n40w107.tif", f"{d}/USGS_1_n41w106.tif", f"{d}/USGS_1_n41w107.tif"]
    cut = f"{d}/las_vegas_bounds.geojson"
    out = []

    def add(name, gdal_cmd, terrio_args, tol=0.0, out_ext="tif"):
        if gdal_cmd[0] == "gdalwarp" and "-ovr" in gdal_cmd:
            terrio_args = [*terrio_args, "--overview", gdal_cmd[gdal_cmd.index("-ovr") + 1]]
        out.append({"name": name, "gdal": gdal_cmd, "terrio": terrio_args, "tol": tol, "ext": out_ext})

    # netCDF-4 written by gdal_translate and by terrio, read by GDAL (attributes included).
    nc = ["-of", "netCDF"]
    add("translate netCDF-4", ["gdal_translate", *nc, "-co", "FORMAT=NC4", lv], ["translate", lv, "--co", "FORMAT=NC4"], out_ext="nc")
    add(
        "translate netCDF-4 deflate",
        ["gdal_translate", *nc, "-co", "FORMAT=NC4", "-co", "COMPRESS=DEFLATE", "-co", "ZLEVEL=6", srtm],
        ["translate", srtm, "--co", "FORMAT=NC4", "--co", "COMPRESS=DEFLATE", "--co", "ZLEVEL=6"],
        out_ext="nc",
    )
    add(
        "translate netCDF-4 classic deflate",
        ["gdal_translate", *nc, "-co", "FORMAT=NC4C", "-co", "COMPRESS=DEFLATE", eco],
        ["translate", eco, "--co", "FORMAT=NC4C", "--co", "COMPRESS=DEFLATE"],
        out_ext="nc",
    )
    add(
        "translate netCDF-4 projected",
        ["gdal_translate", *nc, "-co", "FORMAT=NC4", "-co", "COMPRESS=DEFLATE", "-b", "1", landsat],
        ["translate", landsat, "-b", "1", "--co", "FORMAT=NC4", "--co", "COMPRESS=DEFLATE"],
        out_ext="nc",
    )

    # gdal_translate
    add("translate srcwin", ["gdal_translate", "-srcwin", "100", "200", "500", "400", dem], ["translate", dem, "--srcwin", "100", "200", "500", "400"])
    add("translate projwin", ["gdal_translate", "-projwin", "-105.7", "39.8", "-105.3", "39.5", dem], ["translate", dem, "--projwin", "-105.7", "39.8", "-105.3", "39.5"])
    add(
        "translate projwin_srs",
        ["gdal_translate", "-projwin", "450000", "4400000", "470000", "4380000", "-projwin_srs", "EPSG:32613", dem],
        ["translate", dem, "--projwin", "450000", "4400000", "470000", "4380000", "--projwin-srs", "EPSG:32613"],
    )
    add("translate outsize 25% near", ["gdal_translate", "-outsize", "25%", "25%", lv], ["translate", lv, "--outsize", "25%", "25%"])
    add("translate outsize 37% near (no ovr)", ["gdal_translate", "-oo", "OVERVIEW_LEVEL=NONE", "-outsize", "37%", "37%", landsat], ["translate", landsat, "--outsize", "37%", "37%"])
    add("translate outsize 333 bilinear", ["gdal_translate", "-outsize", "333", "0", "-r", "bilinear", lv], ["translate", lv, "--outsize", "333", "0", "-r", "bilinear"], 1e-3)
    add("translate outsize 50% cubic", ["gdal_translate", "-outsize", "50%", "50%", "-r", "cubic", lv], ["translate", lv, "--outsize", "50%", "50%", "-r", "cubic"], 1e-3)
    add("translate outsize 200% bilinear", ["gdal_translate", "-outsize", "200%", "200%", "-r", "bilinear", lv], ["translate", lv, "--outsize", "200%", "200%", "-r", "bilinear"], 1e-3)
    add("translate outsize 30% average", ["gdal_translate", "-outsize", "30%", "30%", "-r", "average", lv], ["translate", lv, "--outsize", "30%", "30%", "-r", "average"], 1e-3)
    add("translate bands + ot", ["gdal_translate", "-b", "3", "-b", "1", "-ot", "Int16", landsat], ["translate", landsat, "-b", "3", "-b", "1", "--ot", "Int16"])
    add(
        "translate scale Byte",
        ["gdal_translate", "-ot", "Byte", "-scale", "1000", "4000", "0", "255", dem],
        ["translate", dem, "--ot", "Byte", "--scale", "1000", "4000", "0", "255"],
    )
    add(
        "translate scale exponent",
        ["gdal_translate", "-ot", "UInt16", "-scale", "1000", "4000", "0", "1000", "-exponent", "0.5", dem],
        ["translate", dem, "--ot", "UInt16", "--scale", "1000", "4000", "0", "1000", "--exponent", "0.5"],
    )
    add("translate ot Byte clamp", ["gdal_translate", "-ot", "Byte", eco], ["translate", eco, "--ot", "Byte"])
    add(
        "translate a_nodata a_ullr a_srs",
        ["gdal_translate", "-a_nodata", "0", "-a_ullr", "0", "100", "200", "0", "-a_srs", "EPSG:3857", lv],
        ["translate", lv, "--a-nodata", "0", "--a-ullr", "0", "100", "200", "0", "--a-srs", "EPSG:3857"],
    )
    # gdalwarp
    for method, tol in [("near", 0.0), ("bilinear", 1e-2), ("cubic", 1e-2), ("cubicspline", 1e-2), ("lanczos", 1e-2), ("average", 1e-2), ("mode", 0.0), ("max", 0.0), ("min", 0.0), ("med", 0.0), ("q1", 0.0), ("q3", 0.0), ("rms", 1e-2)]:
        add(f"warp DEM NAD83->UTM {method}", ["gdalwarp", "-t_srs", "EPSG:32613", "-r", method, dem], ["warp", dem, "--t-srs", "EPSG:32613", "-r", method], tol)
    add("warp DEM ->3857 near", ["gdalwarp", "-t_srs", "EPSG:3857", dem], ["warp", dem, "--t-srs", "EPSG:3857"])
    add("warp DEM ->3857 tr 100 bilinear (-ovr NONE)", ["gdalwarp", "-ovr", "NONE", "-t_srs", "EPSG:3857", "-tr", "100", "100", "-r", "bilinear", dem], ["warp", dem, "--t-srs", "EPSG:3857", "--tr", "100", "100", "-r", "bilinear"], 1e-2)
    add("warp DEM ->3857 tr 100 tap average (-ovr NONE)", ["gdalwarp", "-ovr", "NONE", "-t_srs", "EPSG:3857", "-tr", "100", "100", "-tap", "-r", "average", dem], ["warp", dem, "--t-srs", "EPSG:3857", "--tr", "100", "100", "--tap", "-r", "average"], 1e-2)
    add(
        "warp DEM te te_srs ts",
        ["gdalwarp", "-ovr", "NONE", "-t_srs", "EPSG:32613", "-te", "-105.8", "39.2", "-105.2", "39.8", "-te_srs", "EPSG:4326", "-ts", "1000", "1000", dem],
        ["warp", dem, "--t-srs", "EPSG:32613", "--te", "-105.8", "39.2", "-105.2", "39.8", "--te-srs", "EPSG:4326", "--ts", "1000", "1000"],
    )
    add(
        "warp DEM te only",
        ["gdalwarp", "-t_srs", "EPSG:32613", "-te", "430000", "4380000", "470000", "4420000", dem],
        ["warp", dem, "--t-srs", "EPSG:32613", "--te", "430000", "4380000", "470000", "4420000"],
    )
    add(
        "warp DEM proj string lcc",
        ["gdalwarp", "-t_srs", "+proj=lcc +lat_1=33 +lat_2=45 +lat_0=39 +lon_0=-96 +x_0=0 +y_0=0 +datum=WGS84 +units=m", dem],
        ["warp", dem, "--t-srs", "+proj=lcc +lat_1=33 +lat_2=45 +lat_0=39 +lon_0=-96 +x_0=0 +y_0=0 +datum=WGS84 +units=m"],
    )
    add("warp UTM->WGS84 ECOSTRESS near", ["gdalwarp", "-t_srs", "EPSG:4326", eco], ["warp", eco, "--t-srs", "EPSG:4326"])
    add("warp UTM->WGS84 ECOSTRESS bilinear", ["gdalwarp", "-t_srs", "EPSG:4326", "-r", "bilinear", eco], ["warp", eco, "--t-srs", "EPSG:4326", "-r", "bilinear"], 1e-3)
    add("warp landsat same-grid cubicspline", ["gdalwarp", "-r", "cubicspline", landsat], ["warp", landsat, "-r", "cubicspline"])
    add("warp landsat ->4326 near", ["gdalwarp", "-t_srs", "EPSG:4326", landsat], ["warp", landsat, "--t-srs", "EPSG:4326"])
    add("warp landsat ->3857 cubic", ["gdalwarp", "-t_srs", "EPSG:3857", "-r", "cubic", landsat], ["warp", landsat, "--t-srs", "EPSG:3857", "-r", "cubic"], 1.0)
    rgba = rgba_with_holes(landsat, os.path.join(tmp, "landsat_rgba.tif"))
    add("warp RGBA ->4326 bilinear", ["gdalwarp", "-t_srs", "EPSG:4326", "-r", "bilinear", rgba], ["warp", rgba, "--t-srs", "EPSG:4326", "-r", "bilinear"])
    add("warp RGBA ->4326 cubic", ["gdalwarp", "-t_srs", "EPSG:4326", "-r", "cubic", rgba], ["warp", rgba, "--t-srs", "EPSG:4326", "-r", "cubic"])
    add("warp RGBA ->4326 nosrcalpha", ["gdalwarp", "-nosrcalpha", "-t_srs", "EPSG:4326", "-r", "bilinear", rgba], ["warp", rgba, "--nosrcalpha", "--t-srs", "EPSG:4326", "-r", "bilinear"])
    add("warp landsat ->4326 dstalpha", ["gdalwarp", "-dstalpha", "-t_srs", "EPSG:4326", "-r", "bilinear", landsat], ["warp", landsat, "--dstalpha", "--t-srs", "EPSG:4326", "-r", "bilinear"])
    add("warp cog 4326->3857 near", ["gdalwarp", "-t_srs", "EPSG:3857", cog], ["warp", cog, "--t-srs", "EPSG:3857"])
    add("warp las vegas ->4326 srcnodata dstnodata", ["gdalwarp", "-t_srs", "EPSG:4326", "-srcnodata", "0", "-dstnodata", "-1", lv], ["warp", lv, "--t-srs", "EPSG:4326", "--srcnodata", "0", "--dstnodata", "-1"])
    # Cropped to a cutline within the DEM (the city's bounds are 2,500 times its area: cropped to
    # them, the output is 56119 × 57327 pixels).
    inner = inner_cutline(lv, os.path.join(tmp, "las_vegas_inner.geojson"))
    add("warp cutline crop", ["gdalwarp", "-cutline", inner, "-crop_to_cutline", lv], ["warp", lv, "--cutline", inner, "--crop-to-cutline"])
    add("warp cutline crop all-touched", ["gdalwarp", "-cutline", inner, "-crop_to_cutline", "-wo", "CUTLINE_ALL_TOUCHED=YES", lv], ["warp", lv, "--cutline", inner, "--crop-to-cutline", "--wo", "CUTLINE_ALL_TOUCHED=YES"])
    # gdalwarp implies -tap here; terrio takes it from --tap (docs/gdal.md, intentional divergences).
    tr = ["1.5", "1.5"]
    add("warp cutline crop all-touched tr", ["gdalwarp", "-cutline", inner, "-crop_to_cutline", "-tr", *tr, "-wo", "CUTLINE_ALL_TOUCHED=YES", lv], ["warp", lv, "--cutline", inner, "--crop-to-cutline", "--tr", *tr, "--tap", "--wo", "CUTLINE_ALL_TOUCHED=YES"])
    add("warp cutline crop all-touched reproject tr", ["gdalwarp", "-t_srs", "EPSG:32611", "-cutline", inner, "-crop_to_cutline", "-tr", *tr, "-wo", "CUTLINE_ALL_TOUCHED=YES", lv], ["warp", lv, "--t-srs", "EPSG:32611", "--cutline", inner, "--crop-to-cutline", "--tr", *tr, "--wo", "CUTLINE_ALL_TOUCHED=YES"])
    add("warp cutline reproject", ["gdalwarp", "-t_srs", "EPSG:32611", "-cutline", cut, "-dstnodata", "-9999", lv], ["warp", lv, "--t-srs", "EPSG:32611", "--cutline", cut, "--dstnodata", "-9999"])
    landsat_cut = inner_cutline(landsat, os.path.join(tmp, "landsat_inner.geojson"))
    add(
        "warp multiband cutline bilinear UNIFIED_SRC_NODATA=NO",
        ["gdalwarp", "-t_srs", "EPSG:4326", "-r", "bilinear", "-cutline", landsat_cut, "-wo", "UNIFIED_SRC_NODATA=NO", landsat],
        ["warp", landsat, "--t-srs", "EPSG:4326", "-r", "bilinear", "--cutline", landsat_cut, "--wo", "UNIFIED_SRC_NODATA=NO"],
    )
    if all(os.path.exists(t) for t in tiles):
        add("warp mosaic 4 tiles ->UTM (-ovr NONE)", ["gdalwarp", "-ovr", "NONE", "-t_srs", "EPSG:32613", "-tr", "90", "90"] + tiles, ["warp"] + tiles + ["--t-srs", "EPSG:32613", "--tr", "90", "90"])
        # Mosaics
        add("mosaic 4 tiles vs gdal_merge", ["gdal_merge.py", "-q"] + tiles[::-1], ["mosaic"] + tiles[::-1])
        add("mosaic vrt vs gdalbuildvrt", ["gdalbuildvrt"] + tiles, ["mosaic"] + tiles, out_ext="vrt")
        add("mosaic separate", ["gdalbuildvrt", "-separate"] + tiles[:2], ["mosaic"] + tiles[:2] + ["--separate"], out_ext="vrt")
        add("mosaic tr nodata", ["gdalbuildvrt", "-tr", "0.001", "0.001", "-srcnodata", "-999999", "-vrtnodata", "-1"] + tiles, ["mosaic"] + tiles + ["--tr", "0.001", "0.001", "--srcnodata", "-999999", "--dstnodata", "-1"], out_ext="vrt")
        add(
            "mosaic tr tap",
            ["gdalbuildvrt", "-tr", "0.0005", "0.0005", "-tap"] + tiles,
            ["mosaic"] + tiles + ["--tr", "0.0005", "0.0005", "--tap"],
            out_ext="vrt",
        )
        # terrio reading VRTs written by GDAL.
        mosaic_vrt = os.path.join(tmp, "gdal_mosaic.vrt")
        run(["gdalbuildvrt", "-q", mosaic_vrt] + tiles)
        add("read GDAL mosaic VRT", ["gdal_translate", mosaic_vrt], ["translate", mosaic_vrt])
    # Interpolating VRT sources with nodata: each row is averaged over its valid pixels, then the rows.
    holes = dem_with_holes(dem, os.path.join(tmp, "dem_holes.tif"))
    for method in ("bilinear", "cubic", "lanczos", "cubicspline"):
        for tr in ("0.0001", "0.0007"):
            vrt = os.path.join(tmp, f"gdal_holes_{method}_{tr}.vrt")
            run(["gdalbuildvrt", "-q", "-r", method, "-tr", tr, tr, vrt, holes])
            add(f"read GDAL {method} VRT with nodata tr {tr}", ["gdal_translate", vrt], ["translate", vrt], 1e-5)
        # A mosaic written directly at tr 0.0007 matches GDAL's VRT read. At tr 0.0001 (upsampled
        # by 2.8), not registered here, a cubic or Lanczos mosaic still differs from it next to
        # some isolated nodata pixels (under 0.1 % of them).
        mosaic_vrt = os.path.join(tmp, f"gdal_holes_{method}_0.0007.vrt")
        add(f"mosaic {method} tr 0.0007 with nodata vs gdalbuildvrt", ["gdal_translate", mosaic_vrt], ["mosaic", holes, "-r", method, "--tr", "0.0007", "0.0007"], 1e-5)
    # Integer sources, whose results GDAL rounds to its float work type. An 8-bit cubic or Lanczos
    # result clamped onto the nodata value is not moved off it as GDAL does, so Byte is bilinear.
    for data_type, nodata, methods in (("Int16", -32768, ("bilinear", "cubic", "lanczos")), ("Byte", 0, ("bilinear",))):
        source = integer_copy(holes, os.path.join(tmp, f"dem_holes_{data_type}.tif"), data_type, nodata)
        for method in methods:
            vrt = os.path.join(tmp, f"gdal_holes_{data_type}_{method}.vrt")
            run(["gdalbuildvrt", "-q", "-r", method, "-tr", "0.0001", "0.0001", vrt, source])
            add(f"read GDAL {method} {data_type} VRT with nodata tr 0.0001", ["gdal_translate", vrt], ["translate", vrt])
    subset_vrt = os.path.join(tmp, "gdal_subset.vrt")
    run(["gdal_translate", "-q", "-of", "VRT", "-srcwin", "10", "20", "300", "200", "-scale", "500", "1500", "0", "1", "-ot", "Float32", lv, subset_vrt])
    add("read GDAL scaled subset VRT", ["gdal_translate", subset_vrt], ["translate", subset_vrt])
    return [c for c in out if c["terrio"] is not None]


def main():
    """Runs the comparisons and prints a report."""
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    ap.add_argument("data", help="the test data directory")
    ap.add_argument("--terrio", default=os.path.join(os.path.dirname(__file__), "..", "target", "release", "terrio"))
    ap.add_argument("--only", help="only cases whose name contains this")
    ap.add_argument("--json", action="store_true", help="print JSON")
    ap.add_argument("--keep", help="keep the outputs in this directory")
    a = ap.parse_args()
    tmp = a.keep or tempfile.mkdtemp(prefix="terrio_ops_")
    os.makedirs(tmp, exist_ok=True)
    results = []
    for i, c in enumerate(cases(os.path.abspath(a.data), tmp)):
        if a.only and a.only not in c["name"]:
            continue
        gout = os.path.join(tmp, f"case{i}_gdal.{c['ext']}")
        tout = os.path.join(tmp, f"case{i}_terrio.{c['ext']}")
        for p in (gout, tout):
            if os.path.exists(p):
                os.remove(p)
        try:
            run(gdal_command(c["gdal"], gout))
            run(terrio_command(a.terrio, c["terrio"], tout))
            r = compare(gout, tout, c["tol"], check_metadata=not c["name"].startswith("mosaic"))
        except Exception as e:  # noqa: BLE001 - report and continue
            r = {"error": str(e).strip().splitlines()[-1][:200]}
        r["name"] = c["name"]
        results.append(r)
        if not a.json:
            print(format_row(r), flush=True)
    if a.json:
        print(json.dumps(results, indent=2))
    if not a.keep:
        shutil.rmtree(tmp, ignore_errors=True)


def gdal_command(g, out):
    """Builds the GDAL command line of a case.

    Args:
        g: The tool and its arguments, without the output.
        out: The output path.

    Returns:
        The command line.
    """
    if g[0] == "gdal_merge.py":
        return [g[0], "-o", out] + g[1:]
    if g[0] == "gdalbuildvrt":
        return [g[0], "-q", out] + g[1:]
    if g[0] == "gdalwarp":
        return [g[0], "-q", "-overwrite"] + g[1:] + [out]
    return [g[0], "-q"] + g[1:] + [out]


def terrio_command(exe, t, out):
    """Builds the terrio command line of a case: the output follows the inputs.

    Args:
        exe: The terrio executable.
        t: The subcommand, its inputs, then its options.
        out: The output path.

    Returns:
        The command line.
    """
    args = t[1:]
    n = next((i for i, x in enumerate(args) if x.startswith("-")), len(args))
    return [exe, t[0]] + args[:n] + [out] + args[n:]


def format_row(r):
    """Formats one result as a line of text.

    Args:
        r: A result from ``compare``.

    Returns:
        The line.
    """
    if "error" in r:
        return f"{r['name']:<42} ERROR {r['error']}"
    if not r["same_size"]:
        return f"{r['name']:<42} size differs (GDAL {r['size']})"
    extra = r.get("extra_diffs") or []
    return (
        f"{r['name']:<42} {r['size']:>14} type={'ok' if r['same_type'] else 'DIFF'} crs={'ok' if r['same_crs'] else 'DIFF'} "
        f"gt={r['gt_diff_px']:.1e}px valid_mismatch={r['valid_mismatch']} exact={100 * r['exact']:.3f}% ({r['differing']} differ) "
        f"tol={100 * r['within_tol']:.2f}% max={r['max_diff']:.3g}"
        + ("" if r.get("same_metadata", True) else " metadata=DIFF")
        + (f" extra={'; '.join(extra)}" if extra else "")
    )


if __name__ == "__main__":
    sys.exit(main())
