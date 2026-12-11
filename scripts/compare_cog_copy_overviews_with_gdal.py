# SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
# SPDX-License-Identifier: MIT
"""A COG written from a GeoTIFF with overviews against GDAL's COG driver (reference GDAL 3.13.3).

`gdal_translate -of COG` copies the overviews a GeoTIFF source has (`OVERVIEWS=AUTO`, the default)
at the sizes it stores them, rather than computing new ones. Each case is a GeoTIFF built here by
GDAL, converted by GDAL and by terrio (`terrio.convert`, the entry point the CLI's `convert`
shares, and `Raster.write`), both to a COG with the same creation options. Compared exactly: the
number and sizes of the levels, every sample of every band at every level, the per-dataset mask of
every level, nodata, the geotransform, the CRS, the dataset metadata items, the `IMAGE_STRUCTURE`
of the COG and the `RESAMPLING` GDAL reports for its overview bands. The `.ovr` case writes an
external overview file beside the source. No data is downloaded.

The `INTERLEAVE` of a band-interleaved source is not compared: GDAL keeps it when the copy gives no
COMPRESS, terrio writes pixel-interleaved COGs (the same with `OVERVIEWS=IGNORE_EXISTING`).
"""

import argparse
import json
from pathlib import Path
import tempfile

import numpy as np
from osgeo import gdal, osr

import terrio

# name: (width, height, bands, GDAL type, nodata, mask (a per-dataset mask: True, or "after" the overviews),
# overview factors, resampling, tiled, COG options)
CASES = {
    "UInt16 gdaladdo sizes, AVERAGE": (3001, 2999, 1, gdal.GDT_UInt16, None, False, [2, 4, 8], "AVERAGE", True, {}),
    "UInt16 nodata, factors 3 and 9": (3001, 2999, 1, gdal.GDT_UInt16, 7, False, [3, 9], "AVERAGE", True, {}),
    "Byte RGB, NEAREST overviews": (2500, 1900, 3, gdal.GDT_Byte, None, False, [2, 4, 8], "NEAREST", True, {}),
    "Byte RGB mask with mask overviews": (2500, 1900, 3, gdal.GDT_Byte, None, True, [2, 4, 8], "AVERAGE", True, {}),
    "Byte RGB mask written after the overviews": (2500, 1900, 3, gdal.GDT_Byte, None, "after", [2, 4, 8], "AVERAGE", True, {}),
    "Float32 nodata, striped source, ZSTD": (
        2100, 1700, 1, gdal.GDT_Float32, -9999.0, False, [2, 4, 8, 16], "AVERAGE", False, {"COMPRESS": "ZSTD", "PREDICTOR": "3"},
    ),
    "more overviews than a COG computes": (3001, 2999, 1, gdal.GDT_UInt16, None, False, [2, 4, 8, 16, 32, 64], "AVERAGE", True, {}),
    "OVERVIEW_COUNT=1": (3001, 2999, 1, gdal.GDT_UInt16, None, False, [2, 4, 8], "AVERAGE", True, {"OVERVIEW_COUNT": "1"}),
    "OVERVIEW_COUNT=0 keeps the resampling": (3001, 2999, 1, gdal.GDT_UInt16, None, False, [2, 4], "AVERAGE", True, {"OVERVIEW_COUNT": "0"}),
    "OVERVIEW_RESAMPLING ignored for copies": (
        3001, 2999, 1, gdal.GDT_UInt16, None, False, [2, 4, 8], "AVERAGE", True, {"OVERVIEW_RESAMPLING": "NEAREST"},
    ),
    "OVERVIEWS=FORCE_USE_EXISTING": (3001, 2999, 1, gdal.GDT_UInt16, None, False, [2, 4], "AVERAGE", True, {"OVERVIEWS": "FORCE_USE_EXISTING"}),
    "OVERVIEWS=IGNORE_EXISTING": (3001, 2999, 1, gdal.GDT_UInt16, None, False, [2, 4], "AVERAGE", True, {"OVERVIEWS": "IGNORE_EXISTING"}),
    "OVERVIEWS=NONE": (3001, 2999, 1, gdal.GDT_UInt16, None, False, [2, 4], "AVERAGE", True, {"OVERVIEWS": "NONE"}),
    "no source overviews": (3001, 2999, 1, gdal.GDT_UInt16, None, False, [], "AVERAGE", True, {}),
    "external .ovr": (2500, 1900, 1, gdal.GDT_UInt16, None, False, "ovr", "AVERAGE", True, {}),
}


def build(path, case):
    width, height, bands, gdt, nodata, mask, factors, resampling, tiled, _ = case
    options = ["COMPRESS=DEFLATE"] + (["TILED=YES", "BLOCKXSIZE=256", "BLOCKYSIZE=256"] if tiled else [])
    ds = gdal.GetDriverByName("GTiff").Create(str(path), width, height, bands, gdt, options)
    ds.SetGeoTransform((500000, 10, 0, 4500000, 0, -10))
    srs = osr.SpatialReference()
    srs.ImportFromEPSG(32631)
    ds.SetProjection(srs.ExportToWkt())
    rng = np.random.default_rng(1)
    for b in range(bands):
        if gdt == gdal.GDT_Float32:
            a = rng.random((height, width)).astype("float32") * 100
        else:
            a = rng.integers(0, 250 if gdt == gdal.GDT_Byte else 60000, (height, width)).astype("uint8" if gdt == gdal.GDT_Byte else "uint16")
        band = ds.GetRasterBand(b + 1)
        if nodata is not None:
            a[rng.random((height, width)) < 0.1] = nodata
            band.SetNoDataValue(nodata)
        band.WriteArray(a)
    mask_values = (rng.random((height, width)) > 0.3).astype("uint8") * 255

    def add_mask(dataset):
        gdal.SetConfigOption("GDAL_TIFF_INTERNAL_MASK", "YES")
        dataset.CreateMaskBand(gdal.GMF_PER_DATASET)
        dataset.GetRasterBand(1).GetMaskBand().WriteArray(mask_values)

    if mask is True:
        add_mask(ds)
    ds.SetMetadataItem("PROVENANCE", "synthetic")
    ds.FlushCache()
    if factors == "ovr":
        gdal.SetConfigOption("USE_RRD", "NO")
        ds = None
        ds = gdal.Open(str(path), gdal.GA_ReadOnly)
        ds.BuildOverviews(resampling, [2, 4, 8])
    elif factors:
        gdal.SetConfigOption("COMPRESS_OVERVIEW", "DEFLATE")
        ds.BuildOverviews(resampling, factors)
    if mask == "after":
        # The mask comes after the overviews, which then have none of their own: GDAL generates the
        # mask pyramid of the COG from the mask.
        add_mask(ds)
    ds = None


def levels(path):
    """Every level's size, bands and mask, and the file's georeferencing and metadata."""
    ds = gdal.Open(str(path))
    first = ds.GetRasterBand(1)
    count = first.GetOverviewCount()
    out = []
    for i in range(count + 1):
        bands = [ds.GetRasterBand(b + 1) if i == 0 else ds.GetRasterBand(b + 1).GetOverview(i - 1) for b in range(ds.RasterCount)]
        masked = bool(first.GetMaskFlags() & gdal.GMF_PER_DATASET)
        out.append((
            (bands[0].XSize, bands[0].YSize),
            [b.ReadAsArray() for b in bands],
            bands[0].GetMaskBand().ReadAsArray() if masked else None,
        ))
    info = dict(
        geotransform=ds.GetGeoTransform(),
        crs=ds.GetProjection(),
        nodata=[ds.GetRasterBand(b + 1).GetNoDataValue() for b in range(ds.RasterCount)],
        metadata=ds.GetMetadata(),
        structure={k: v for k, v in ds.GetMetadata("IMAGE_STRUCTURE").items() if k != "INTERLEAVE"},
        resampling=first.GetOverview(0).GetMetadataItem("RESAMPLING") if count else None,
    )
    return out, info


def compare(name, case, directory):
    co = case[-1]
    src = directory / "src.tif"
    build(src, case)
    options = [f"{k}={v}" for k, v in co.items()]
    reference = directory / "gdal.tif"
    gdal.Translate(str(reference), str(src), format="COG", creationOptions=options)
    expected, expected_info = levels(reference)
    copied = bool(case[6]) and co.get("OVERVIEWS", "AUTO") not in ("IGNORE_EXISTING", "NONE")
    checked = []
    for route in ("convert", "write"):
        out = directory / f"terrio-{route}.tif"
        if route == "convert":
            terrio.convert(str(src), str(out), format="COG", options=co)
        else:
            terrio.open_raster(str(src), lazy=True).write(str(out), driver="COG", options=co)
        got, info = levels(out)
        if [g[0] for g in got] != [e[0] for e in expected]:
            raise ValueError(f"{route}: levels {[g[0] for g in got]}, GDAL {[e[0] for e in expected]}")
        for i, (g, e) in enumerate(zip(got, expected)):
            for b, (ga, ea) in enumerate(zip(g[1], e[1])):
                if not np.array_equal(ga, ea):
                    raise ValueError(f"{route}: level {i} band {b + 1}: {int(np.count_nonzero(ga != ea))} of {ea.size} samples differ")
            if (g[2] is None) != (e[2] is None) or (g[2] is not None and not np.array_equal(g[2], e[2])):
                raise ValueError(f"{route}: level {i} mask differs")
        for key, value in expected_info.items():
            # A raster read lazily and written whole (no overviews to copy) leaves out the dataset's
            # metadata items: `Raster.write` is compared for them only when it copies overviews.
            if key == "metadata" and route == "write" and not copied:
                continue
            if info[key] != value:
                raise ValueError(f"{route}: {key} is {info[key]!r}, GDAL's {value!r}")
        checked.append(route)
    sizes = ", ".join(f"{w}x{h}" for (w, h), *_ in expected)
    return dict(
        name=name,
        status="identical",
        detail=f"levels {sizes} through {' and '.join(checked)}: samples, masks, nodata, georeferencing, metadata and "
        f"overview resampling exact; GDAL {gdal.VersionInfo('RELEASE_NAME')}",
    )


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("data", type=Path, nargs="?")
    parser.add_argument("--json", action="store_true")
    args = parser.parse_args()
    gdal.UseExceptions()
    rows = []
    for name, case in CASES.items():
        with tempfile.TemporaryDirectory(prefix="terrio-cog-copy-") as directory:
            try:
                rows.append(compare(name, case, Path(directory)))
            except Exception as error:
                rows.append(dict(name=name, status="differs", detail=str(error)))
    print(json.dumps(rows, indent=2) if args.json else "\n".join(f"{r['name']}: {r['status']}: {r['detail']}" for r in rows))
    return int(any(r["status"] == "differs" for r in rows))


if __name__ == "__main__":
    raise SystemExit(main())
