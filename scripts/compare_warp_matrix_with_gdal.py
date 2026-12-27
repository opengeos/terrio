#!/usr/bin/env python3
# SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
# SPDX-License-Identifier: MIT
"""Compare warps and resampled reads with GDAL's over a matrix of small synthetic rasters.

The matrix crosses the 14 resamplers with the geotransform of the source (north-up, south-up,
mirrored, rotated, turned by 90 degrees, non-square), the kind of its pixels (data types, nodata,
NaN, a dataset mask, an alpha band) and the output grid (whole-pixel shift, fractional shift,
coarser, finer, reprojected, and the grid chosen without any option). Sources with an external
``.ovr`` and VRTs over a source with nodata are warped, and read resampled, as well. Sources of
0.1 m pixels are warped to finer grids whose lines fall on the source's: at these coordinates,
rounding moves the output pixels' edges by more than the 1e-10 of a source pixel GDAL allows.

Every case compares the size, type, geotransform, nodata, which pixels are valid, and the values.

GDAL's area resamplers misweigh or invent some pixels, where terrio differs by design (#703): an
output pixel that overhangs the source's edge, one that only touches it on a flipped source, one
that rounding alone puts over a source pixel, and the mode of floating-point values. Where the two differ for one of them, the source's exact
overlap with the output pixel's footprint is computed here (the quadrilateral of its corners for
``sum``, the box between two opposite corners for the others, as in GDAL), and terrio must agree.
Such pixels are counted as GDAL's in the report, and any other difference fails.

Checked against GDAL 3.13.3 and 3.12.1. No data is downloaded.
"""

import argparse
from concurrent.futures import ThreadPoolExecutor
import json
import math
import os
from pathlib import Path
import subprocess
import tempfile

# Neither side may fetch a datum grid the other does not use.
os.environ["PROJ_NETWORK"] = "OFF"

import numpy as np  # noqa: E402
from osgeo import gdal, osr  # noqa: E402

gdal.UseExceptions()

RESAMPLERS = (
    "near", "bilinear", "cubic", "cubicspline", "lanczos", "average", "rms", "mode",
    "min", "max", "med", "q1", "q3", "sum",
)
AREA = RESAMPLERS[5:]
READ_RESAMPLERS = ("near", "bilinear", "cubic", "cubicspline", "lanczos", "average", "rms", "mode")
WIDTH, HEIGHT = 64, 48
EAST, NORTH = 500000.0, 4100000.0
# (a, b, d, e) of the pixel vectors, and the corner the raster starts from.
AFFINES = {
    "north-up": (EAST, 30.0, 0.0, NORTH, 0.0, -30.0),
    "south-up": (EAST, 30.0, 0.0, NORTH - 30.0 * HEIGHT, 0.0, 30.0),
    "mirrored": (EAST + 30.0 * WIDTH, -30.0, 0.0, NORTH, 0.0, -30.0),
    "rotated": (EAST, 26.0, 15.0, NORTH, 15.0, -26.0),
    "quarter-turn": (EAST, 0.0, 30.0, NORTH, -30.0, 0.0),
    "non-square": (EAST, 30.0, 0.0, NORTH, 0.0, -12.0),
}
# The same for the fine sources, whose corner is not a round number of pixels either.
FINE = {
    "north-up": (EAST + 0.1, 0.1, 0.0, NORTH + 0.3, 0.0, -0.1),
    "south-up": (EAST + 0.1, 0.1, 0.0, NORTH + 0.3, 0.0, 0.1),
    "quarter-turn": (EAST + 0.1, 0.0, 0.1, NORTH + 0.3, -0.1, 0.0),
}
# data type, nodata, validity
KINDS = {
    "byte": (gdal.GDT_Byte, None, None),
    "byte-nodata": (gdal.GDT_Byte, 0, "nodata"),
    "int16-nodata": (gdal.GDT_Int16, -32768, "nodata"),
    "uint16-mask": (gdal.GDT_UInt16, None, "mask"),
    "byte-alpha": (gdal.GDT_Byte, None, "alpha"),
    "float32-nodata": (gdal.GDT_Float32, -9999, "nodata"),
    "float64-nan": (gdal.GDT_Float64, float("nan"), "nodata"),
}


def srs(epsg):
    """Returns the spatial reference of an EPSG code.

    Args:
        epsg: The code.

    Returns:
        The reference.
    """
    reference = osr.SpatialReference()
    reference.ImportFromEPSG(epsg)
    return reference


def write_source(path, kind, affine, width=WIDTH, height=HEIGHT, overviews=None):
    """Writes one synthetic source: smooth relief with noise, and holes when the kind has some.

    Args:
        path: The GeoTIFF to write.
        kind: A key of KINDS.
        affine: A GDAL geotransform.
        width: Its columns.
        height: Its rows.
        overviews: The method of the overviews 2 and 4 put in an external ``.ovr``, or None.

    Returns:
        The path.
    """
    dtype, nodata, validity = KINDS[kind]
    rng = np.random.default_rng(1739)
    y, x = np.mgrid[0:height, 0:width]
    values = 90 + 60 * np.sin(x / 7) * np.cos(y / 5) + rng.uniform(-20, 20, (height, width))
    if dtype not in (gdal.GDT_Float32, gdal.GDT_Float64):
        values = np.rint(values)
    hole = np.zeros((height, width), bool)
    hole[:7, :9] = True
    hole[height // 2 : height // 2 + 5, width // 2 : width // 2 + 8] = True
    hole[height - 11, width - 14] = True
    bands = 2 if validity == "alpha" else 1
    ds = gdal.GetDriverByName("GTiff").Create(str(path), width, height, bands, dtype)
    ds.SetGeoTransform(affine)
    ds.SetSpatialRef(srs(32611))
    band = ds.GetRasterBand(1)
    if validity == "nodata":
        band.SetNoDataValue(nodata)
        values[hole] = nodata
    band.WriteArray(values)
    if validity == "alpha":
        ds.GetRasterBand(2).SetColorInterpretation(gdal.GCI_AlphaBand)
        ds.GetRasterBand(2).WriteArray(np.where(hole, 0, 255).astype("uint8"))
    if validity == "mask":
        ds.CreateMaskBand(gdal.GMF_PER_DATASET)
        band.GetMaskBand().WriteArray(np.where(hole, 0, 255).astype("uint8"))
    ds = band = None
    if overviews:
        # Read-only, so that GDAL writes PATH.ovr beside the file.
        gdal.Open(str(path)).BuildOverviews(overviews, [2, 4])
        assert Path(f"{path}.ovr").exists()
    return path


def extent(affine, width=WIDTH, height=HEIGHT):
    """Returns the bounding box of a raster.

    Args:
        affine: Its geotransform.
        width: Its columns.
        height: Its rows.

    Returns:
        ``(xmin, ymin, xmax, ymax)``.
    """
    x0, a, b, y0, d, e = affine
    xs = [x0 + a * c + b * r for c in (0, width) for r in (0, height)]
    ys = [y0 + d * c + e * r for c in (0, width) for r in (0, height)]
    return min(xs), min(ys), max(xs), max(ys)


def grids(affine):
    """Returns the output grids of a source, as gdalwarp arguments.

    Args:
        affine: The source's geotransform.

    Returns:
        A dict of names to argument lists.
    """
    xmin, ymin, xmax, ymax = extent(affine)
    xres = abs(affine[1]) + abs(affine[2])
    yres = abs(affine[4]) + abs(affine[5])

    def grid(dx, dy, factor):
        """An extent of whole pixels inside and around the source, shifted by (dx, dy) of its pixels."""
        x, y = xmin + dx * xres, ymax - dy * yres
        cols, rows = round((xmax - xmin) / xres / factor), round((ymax - ymin) / yres / factor)
        return ["-te", x, y - rows * yres * factor, x + cols * xres * factor, y, "-ts", cols, rows]

    return {
        "whole-shift": grid(3, 2, 1),
        "fraction-shift": grid(-2.3, 1.6, 1),
        "coarser": grid(-1.2, -0.7, 2.6),
        "finer": grid(4.1, 3.3, 0.37),
        "reprojected": ["-t_srs", "EPSG:3857", "-tr", 71, 67],
        "chosen": ["-t_srs", "EPSG:4326"],
    }


def terrio_arguments(arguments):
    """Turns gdalwarp or gdal_translate arguments into terrio's.

    Args:
        arguments: The arguments.

    Returns:
        A list of strings.
    """
    return [
        "-" + a.replace("_", "-") if a.startswith("-") and a[1:2].isalpha() and a != "-r" else a
        for a in map(str, arguments)
    ]


def valid(ds, band):
    """Returns which pixels of a band are valid, whichever way the dataset says it.

    Args:
        ds: The dataset.
        band: The band.

    Returns:
        A boolean array.
    """
    return ds.GetRasterBand(band).GetMaskBand().ReadAsArray() != 0


def clip(polygon, axis, bound, sign):
    """Clips a polygon to one side of a line.

    Args:
        polygon: Its corners.
        axis: 0 for a vertical line, 1 for a horizontal one.
        bound: The line's position.
        sign: 1 to keep what lies above the bound, -1 for below.

    Returns:
        The corners of the part kept.
    """
    out = []
    for u, v in zip(polygon, polygon[1:] + polygon[:1]):
        du, dv = sign * (u[axis] - bound), sign * (v[axis] - bound)
        if du >= 0:
            out.append(u)
        if (du >= 0) != (dv >= 0):
            k = du / (du - dv)
            out.append((u[0] + k * (v[0] - u[0]), u[1] + k * (v[1] - u[1])))
    return out


def area(polygon):
    """Returns the area of a polygon.

    Args:
        polygon: Its corners.

    Returns:
        The area.
    """
    pairs = zip(polygon, polygon[1:] + polygon[:1])
    return abs(sum(u[0] * v[1] - v[0] * u[1] for u, v in pairs)) / 2


def exact_value(values, ok, corners, resampler, least):
    """Summarizes the source under one output pixel from exact overlaps.

    Args:
        values: The source's pixels, as a list of rows.
        ok: Which are valid, likewise.
        corners: The output pixel's corners on the source grid, in order around it.
        resampler: An area resampler. ``sum`` takes the quadrilateral of the corners, the others the
            box between the first corner and the opposite one, as GDAL does.
        least: The overlap, in source pixels, that rounding of the corners can give.

    Returns:
        The values that are right, or None when no valid source pixel
        lies under the output pixel.
    """
    height, width = len(values), len(values[0])
    if resampler != "sum":
        (ax, ay), (bx, by) = corners[0], corners[2]
        x0, x1, y0, y1 = min(ax, bx), max(ax, bx), min(ay, by), max(ay, by)
    else:
        xs, ys = [c[0] for c in corners], [c[1] for c in corners]
        x0, x1, y0, y1 = min(xs), max(xs), min(ys), max(ys)
    pairs = []
    for row in range(max(0, math.floor(y0)), min(height, math.ceil(y1))):
        tall = min(y1, row + 1) - max(y0, row)
        strip = clip(clip(corners, 1, row, 1), 1, row + 1, -1) if resampler == "sum" else None
        for col in range(max(0, math.floor(x0)), min(width, math.ceil(x1))):
            if not ok[row][col]:
                continue
            if resampler == "sum":
                part = clip(clip(strip, 0, col, 1), 0, col + 1, -1)
                weight = area(part) if part else 0
            else:
                weight = tall * (min(x1, col + 1) - max(x0, col))
            if weight > least:
                pairs.append((values[row][col], weight))
    if not pairs:
        return None
    total = sum(w for _, w in pairs)
    if resampler == "sum":
        return [sum(v * w for v, w in pairs)]
    if resampler == "average":
        return [sum(v * w for v, w in pairs) / total]
    if resampler == "rms":
        return [(sum(v * v * w for v, w in pairs) / total) ** 0.5]
    if resampler == "mode":
        weights = {}
        for v, w in pairs:
            weights[v] = weights.get(v, 0) + w
        most = max(weights.values())
        return [v for v, w in weights.items() if w > most - 1e-5]
    if resampler in ("min", "max"):
        return [(min if resampler == "min" else max)(v for v, _ in pairs)]
    # Quantiles only differ beside the source, which has no value at all, or inside one of its pixels.
    return [pairs[0][0]] if len(pairs) == 1 else []


def unexplained(source, reference, actual, wrong, resampler, limit):
    """Counts the differences where terrio is not what the source's exact overlaps give.

    Args:
        source: The source dataset.
        reference: GDAL's output, for its grid.
        actual: terrio's output.
        wrong: Which pixels differ, in the values of band 1 or in being valid.
        resampler: The resampler.
        limit: The tolerance for floating-point values.

    Returns:
        How many pixels are unexplained. Every differing pixel is checked.
    """
    band, out = source.GetRasterBand(1), actual.GetRasterBand(1)
    levels = [(band, band.GetMaskBand())]
    levels += [(band.GetOverview(i), band.GetOverview(i).GetMaskBand()) for i in range(band.GetOverviewCount())]
    result, mask = out.ReadAsArray(), valid(actual, 1)
    integer = np.issubdtype(result.dtype, np.integer)
    nodata = out.GetNoDataValue()
    # Neither nodata, a mask nor an alpha band marks this output's invalid pixels.
    unmarked = out.GetMaskFlags() == gdal.GMF_ALL_VALID
    transformer = gdal.Transformer(source, reference, [])
    # The corners are rounded by up to about 2e-8 of a pixel of the fine sources.
    transform = source.GetGeoTransform()
    least = 1e-7 if math.hypot(transform[1], transform[4]) < 1 else 1e-9

    def count_bad(pixels, values, ok, scale):
        """How many of the pixels are not what one level of the source gives."""
        points = [(float(x + dx), float(y + dy)) for y, x in pixels for dx, dy in ((0, 0), (1, 0), (1, 1), (0, 1))]
        points = [(p[0] * scale[0], p[1] * scale[1]) for p in transformer.TransformPoints(1, points)[0]]
        bad = 0
        for i, (y, x) in enumerate(pixels):
            expected = exact_value(values, ok, points[4 * i : 4 * i + 4], resampler, least)
            got = float(result[y, x])
            if expected is None:
                # Left as the output began: invalid, or 0 where nothing marks invalid pixels.
                good = not mask[y, x] or (unmarked and got == 0)
            elif not mask[y, x]:
                good = False
            elif integer:
                top = np.iinfo(result.dtype).max
                good = any(abs(got - min(e, top)) <= 0.5 + 1e-6 for e in expected) or (
                    # A value that would read as nodata is moved off it.
                    nodata is not None and abs(got - nodata) == 1 and any(abs(e - nodata) <= 0.5 for e in expected))
            else:
                good = any(abs(got - e) <= limit for e in expected)
            bad += not good
        return bad

    # GDAL chooses the level read. One level must give every differing pixel, and, where there are
    # several, every other pixel as well.
    best = None
    for level, level_mask in levels:
        grid = (
            level.ReadAsArray().astype("float64").tolist(),
            (level_mask.ReadAsArray() != 0).tolist(),
            (level.XSize / band.XSize, level.YSize / band.YSize),
        )
        bad = count_bad(np.argwhere(wrong), *grid)
        if best is None or bad < best[0]:
            best = (bad, grid)
    if not best[0] and len(levels) > 1:
        return count_bad(np.argwhere(~wrong), *best[1])
    return best[0]


def compare(source, reference, actual, resampler, limit, exact_reference=None):
    """Compares two outputs.

    Args:
        source: The source dataset.
        reference: GDAL's dataset.
        actual: terrio's dataset.
        resampler: The resampler.
        limit: The difference allowed between two values.
        exact_reference: Makes GDAL's output of an integer source as Float64, before rounding.

    Returns:
        A dict that conformance.py classifies.
    """
    def shape(ds):
        """The columns, rows and bands of a dataset."""
        return ds.RasterXSize, ds.RasterYSize, ds.RasterCount

    record = {"size": "x".join(map(str, shape(reference))), "same_size": shape(reference) == shape(actual)}
    if not record["same_size"]:
        record["terrio_size"] = "x".join(map(str, shape(actual)))
        return record
    ga, ta = reference.GetGeoTransform(), actual.GetGeoTransform()
    # The displacement of the farthest corner, in pixels.
    record["gt_diff_px"] = max(
        abs((ga[i] - ta[i]) + (ga[i + 1] - ta[i + 1]) * c + (ga[i + 2] - ta[i + 2]) * r) / math.hypot(ga[i + 1], ga[i + 2])
        for i in (0, 3) for c in (0, reference.RasterXSize) for r in (0, reference.RasterYSize)
    )
    record["same_georeferencing"] = record["gt_diff_px"] <= 1e-6
    record["same_crs"] = bool(reference.GetSpatialRef().IsSame(actual.GetSpatialRef()))
    bands = range(1, reference.RasterCount + 1)
    pairs = [(reference.GetRasterBand(b), actual.GetRasterBand(b)) for b in bands]
    record["same_type"] = all(g.DataType == t.DataType for g, t in pairs)
    record["same_nodata"] = all(str(g.GetNoDataValue()) == str(t.GetNoDataValue()) for g, t in pairs)
    gv, tv = valid(reference, 1), valid(actual, 1)
    both = gv & tv
    differences = []
    for g, t in pairs:
        difference = np.abs(g.ReadAsArray().astype("float64") - t.ReadAsArray().astype("float64"))
        differences.append(np.where(both, difference, 0))
    difference = np.max(differences, axis=0)
    wrong = (gv != tv) | (differences[0] > limit)
    record["gdal_only"] = 0
    if wrong.any() and resampler in AREA:
        bad = unexplained(source, reference, actual, wrong, resampler, limit)
        if not bad:
            record["gdal_only"] = int(wrong.sum())
            # An alpha band is not part of what was checked: it must agree where both are valid.
            alpha = np.max(differences[1:], axis=0, initial=0)
            gv, difference = np.where(wrong, tv, gv), np.where(wrong, alpha, difference)
            both &= ~wrong | (alpha > 0)
        else:
            record["unexplained"] = bad
    elif wrong.any() and exact_reference is not None and np.array_equal(gv, tv):
        # A value halfway between two integers rounds either way, by the last bit of a weight.
        unrounded = exact_reference()
        halves = unrounded.GetRasterBand(1).ReadAsArray()
        got = pairs[0][1].ReadAsArray().astype("float64")
        ties = wrong & (difference == 1) & (np.abs(np.abs(got - halves) - 0.5) < 1e-9)
        record["rounding_ties"] = int(ties.sum())
        difference = np.where(ties, 0, difference)
    total = int(both.sum())
    record["valid_mismatch"] = int((gv != tv).sum())
    record["differing"] = int((difference != 0).sum())
    record["max_diff"] = float(difference.max(initial=0))
    record["exact"] = 1 - record["differing"] / total if total else 1.0
    record["compared"] = total
    record["within_tol"] = float(record["max_diff"] <= limit)
    return record


def tolerance(kind, resampler):
    """Returns the difference allowed between two values.

    Args:
        kind: A key of KINDS.
        resampler: The resampler.

    Returns:
        0 for the resamplers that pick a source value and for integers.
    """
    if kind.startswith("float") and resampler not in ("near", "mode", "min", "max", "med", "q1", "q3"):
        return 1e-3
    return 0


def main():
    """Runs the matrix.

    Returns:
        1 when a case differs.
    """
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("data", nargs="?", help="Ignored: every source is synthetic")
    parser.add_argument("--terrio", default="target/debug/terrio")
    parser.add_argument("--json", action="store_true")
    parser.add_argument("--only", default="", help="Run the cases whose name contains this text")
    parser.add_argument("--jobs", type=int, default=min(8, os.cpu_count() or 1))
    args = parser.parse_args()
    version = "3.13" if int(gdal.VersionInfo("VERSION_NUM")) >= 3130000 else "3.12"
    env = {**os.environ, "TERRIO_NETWORK": "OFF", "TERRIO_WARP_GRID": "GDAL",
           "TERRIO_GDAL_COMPAT": version, "RAYON_NUM_THREADS": "1"}
    with tempfile.TemporaryDirectory(prefix="terrio-warp-matrix-") as directory:
        tmp = Path(directory)
        cases = []
        for affine_name, affine in AFFINES.items():
            for kind in KINDS:
                source = write_source(tmp / f"{affine_name}-{kind}.tif", kind, affine)
                for grid, options in grids(affine).items():
                    for r in RESAMPLERS:
                        cases.append((f"warp {grid} {affine_name} {kind} {r}", "warp", source, options, kind, r))
        for affine_name, affine in FINE.items():
            for kind in ("int16-nodata", "float32-nodata"):
                source = write_source(tmp / f"fine-{affine_name}-{kind}.tif", kind, affine, 24, 20)
                xmin, ymin, xmax, ymax = extent(affine, 24, 20)
                cols, rows = round((xmax - xmin) / 0.1), round((ymax - ymin) / 0.1)
                for factor in (3, 7):
                    options = ["-te", xmin, ymin, xmax, ymax, "-ts", cols * factor, rows * factor]
                    for r in AREA:
                        cases.append((f"warp fine x{factor} {affine_name} {kind} {r}", "warp", source, options, kind, r))
        for affine_name in ("north-up", "south-up", "rotated"):
            affine = AFFINES[affine_name]
            for kind in ("byte-nodata", "float32-nodata", "uint16-mask"):
                source = write_source(tmp / f"ovr-{affine_name}-{kind}.tif", kind, affine, 256, 200, "AVERAGE")
                xmin, ymin, xmax, ymax = extent(affine, 256, 200)
                for factor in (2, 3.3, 4, 6.5):
                    size = [round(256 / factor), round(200 / factor)]
                    # What `sum` takes from an overview differs by design: see compare_warp_sum_overviews.py.
                    for r in RESAMPLERS[:-1]:
                        cases.append((f"overview-warp x{factor} {affine_name} {kind} {r}", "warp", source,
                                      ["-te", xmin, ymin, xmax, ymax, "-ts", *size], kind, r))
                    for r in READ_RESAMPLERS:
                        cases.append((f"overview-read x{factor} {affine_name} {kind} {r}", "translate", source,
                                      ["-outsize", *size], kind, r))
        for kind in ("byte-nodata", "float32-nodata"):
            dtype, nodata, _ = KINDS[kind]
            source = tmp / f"north-up-{kind}.tif"
            for declared in (False, True):
                vrt = tmp / f"{kind}-{'declared' if declared else 'plain'}.vrt"
                rect = f'xOff="0" yOff="0" xSize="{WIDTH}" ySize="{HEIGHT}"'
                vrt.write_text(
                    f'<VRTDataset rasterXSize="{WIDTH}" rasterYSize="{HEIGHT}"><SRS>EPSG:32611</SRS>'
                    f'<GeoTransform>{", ".join(map(str, AFFINES["north-up"]))}</GeoTransform>'
                    f'<VRTRasterBand dataType="{gdal.GetDataTypeName(dtype)}" band="1">'
                    + (f"<NoDataValue>{nodata}</NoDataValue>" if declared else "")
                    + f'<SimpleSource><SourceFilename relativeToVRT="0">{source}</SourceFilename>'
                    f"<SourceBand>1</SourceBand><SrcRect {rect}/><DstRect {rect}/></SimpleSource>"
                    "</VRTRasterBand></VRTDataset>")
                name = f"{'declared' if declared else 'plain'} {kind}"
                for r in RESAMPLERS:
                    cases.append((f"vrt-warp {name} {r}", "warp", vrt, grids(AFFINES["north-up"])["coarser"], kind, r))
                for r in READ_RESAMPLERS:
                    cases.append((f"vrt-read {name} {r}", "translate", vrt, ["-outsize", 23, 19], kind, r))
        for affine_name in AFFINES:
            for kind in KINDS:
                source = tmp / f"{affine_name}-{kind}.tif"
                for label, size in {"half": (32, 24), "coarser": (23, 19), "finer": (150, 101)}.items():
                    for r in READ_RESAMPLERS:
                        cases.append((f"read {label} {affine_name} {kind} {r}", "translate", source,
                                      ["-outsize", *size], kind, r))
        window = ["-srcwin", 2.5, 1.25, 51.5, 40.5, "-outsize", 23, 19]
        for affine_name in AFFINES:
            for kind in ("byte-nodata", "float32-nodata"):
                source = tmp / f"{affine_name}-{kind}.tif"
                for r in READ_RESAMPLERS:
                    cases.append((f"read window {affine_name} {kind} {r}", "translate", source, window, kind, r))
        for affine_name in ("south-up", "mirrored", "rotated"):
            vrt = tmp / f"copy-{affine_name}.vrt"
            gdal.Translate(str(vrt), str(tmp / f"{affine_name}-float32-nodata.tif"), format="VRT").FlushCache()
            for r in READ_RESAMPLERS:
                cases.append((f"vrt-read {affine_name} {r}", "translate", vrt, window, "float32-nodata", r))
            for r in RESAMPLERS:
                cases.append((f"vrt-warp {affine_name} {r}", "warp", vrt, grids(AFFINES[affine_name])["coarser"],
                              "float32-nodata", r))
        cases = [c for c in cases if args.only in c[0]]
        if not cases:
            parser.error(f"no case's name contains {args.only!r}")

        def run(item):
            """Runs one case with both tools and compares the outputs."""
            index, (name, command, source, options, kind, resampler) = item
            reference, actual = tmp / f"g{index}.tif", tmp / f"t{index}.tif"
            exact = ["-et", 0] if command == "warp" else []
            arguments = [*options, *exact, "-r", resampler]
            limit = tolerance(kind, resampler)
            try:
                call = gdal.Warp if command == "warp" else gdal.Translate
                call(str(reference), str(source), options=[str(a) for a in arguments]).FlushCache()
                process = subprocess.run(
                    [args.terrio, command, str(source), str(actual), *terrio_arguments(arguments)],
                    capture_output=True, text=True, env=env)
                if process.returncode:
                    raise RuntimeError(process.stderr.strip())

                def unrounded():
                    """GDAL's output as Float64."""
                    options = [*map(str, arguments), "-ot", "Float64", "-of", "MEM"]
                    return call("", str(source), options=options)

                record = compare(*(gdal.Open(str(p)) for p in (source, reference, actual)), resampler, limit,
                                 None if kind.startswith("float") else unrounded)
            except Exception as error:
                record = {"error": str(error)}
            finally:
                for path in (reference, actual):
                    path.unlink(missing_ok=True)
            return {"name": name, "tolerance": limit, **record}

        with ThreadPoolExecutor(args.jobs) as pool:
            records = list(pool.map(run, enumerate(cases)))

    def same(r):
        """Whether a case agrees within its tolerance."""
        return "error" not in r and r["same_size"] and all(
            r[k] for k in ("same_type", "same_crs", "same_nodata", "same_georeferencing")
        ) and not r["valid_mismatch"] and r["within_tol"] == 1

    different = [r for r in records if not same(r)]
    if args.json:
        print(json.dumps(records))
    else:
        for r in different:
            print(r)
        exact = [r for r in records if r.get("gdal_only")]
        print(f"{len(records) - len(different)} of {len(records)} cases agree; in {len(exact)} of them, "
              f"{sum(r['gdal_only'] for r in exact)} pixels differ from GDAL and terrio has the "
              "exact overlap at each")
    return int(bool(different))


if __name__ == "__main__":
    raise SystemExit(main())
