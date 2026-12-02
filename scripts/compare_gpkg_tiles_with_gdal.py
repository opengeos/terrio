# SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
# SPDX-License-Identifier: MIT
"""Compare GeoPackage tile pyramids GDAL writes from real imagery with GDAL's reads of them.

The fixtures are written by GDAL in a temporary directory from a 700 x 600 crop of the real
`landsat7.tif` (3 bands, EPSG:3857), so that the right and bottom tiles are partial: PNG, JPEG
and WebP tiles on the raster's own grid (`TILING_SCHEME=CUSTOM`) with two overview levels, WebP
tiles on the GoogleMapsCompatible grid (an offset into the tile matrix, partial tiles with
alpha), lossless WebP tiles (GDAL's WEBP driver with `LOSSLESS=TRUE` in place of the PNG tiles,
as the GeoPackage driver writes only lossy WebP), and an RGBA pyramid with missing tiles. Each is
compared on its size, bands, geotransform, overview sizes, nodata, the whole raster, a window across
tile edges, each overview and a read decimated by 8 (`read_resampled`, nearest, which reads an
overview as GDAL's `RasterIO` does).
"""

import argparse
import json
import sqlite3
import tempfile
from contextlib import closing
from pathlib import Path

import numpy as np
from osgeo import gdal

import terrio

gdal.UseExceptions()

# name: (tile format, tiling scheme)
FIXTURES = {
    "png_custom": ("PNG", "CUSTOM"),
    "jpeg_custom": ("JPEG", "CUSTOM"),
    "webp_custom": ("WEBP", "CUSTOM"),
    # Written with PNG tiles, then re-encoded as lossless WebP tiles by `write`.
    "webp_lossless": ("PNG", "CUSTOM"),
    "webp_mercator": ("WEBP", "GoogleMapsCompatible"),
    "png_rgba_missing": ("PNG", "CUSTOM"),
}
# Across tile edges, within the smallest fixture (549 x 471).
WINDOW = (150, 120, 300, 300)


def write(directory, source, name):
    """Writes a fixture with GDAL.

    Args:
        directory: Where to write it.
        source: The real 3-band image.
        name: The fixture's name in `FIXTURES`.

    Returns:
        The fixture's path.
    """
    tile_format, scheme = FIXTURES[name]
    path = directory / f"{name}.gpkg"
    src = gdal.Translate("", source, format="MEM", srcWin=[500, 500, 700, 600])
    if name == "png_rgba_missing":
        # Transparent where the alpha band is 0: the tiles it covers whole are not written.
        rgba = gdal.GetDriverByName("MEM").Create("", 700, 600, 4)
        rgba.SetGeoTransform(src.GetGeoTransform())
        rgba.SetProjection(src.GetProjection())
        for b in range(3):
            rgba.GetRasterBand(b + 1).WriteArray(src.GetRasterBand(b + 1).ReadAsArray())
        alpha = np.full((600, 700), 255, np.uint8)
        alpha[:256, :256] = 0
        alpha[300:400, 400:500] = 0
        rgba.GetRasterBand(4).WriteArray(alpha)
        src = rgba
    options = [f"TILE_FORMAT={tile_format}", f"TILING_SCHEME={scheme}"]
    gdal.Translate(str(path), src, format="GPKG", creationOptions=options)
    with gdal.OpenEx(str(path), gdal.OF_RASTER | gdal.OF_UPDATE, open_options=[options[0]]) as ds:
        ds.BuildOverviews("AVERAGE", [2, 4] if scheme == "CUSTOM" else [2])
    if name == "webp_lossless":
        # Each PNG tile re-encoded by GDAL's WEBP driver, lossless.
        with closing(sqlite3.connect(path)) as db:
            for rowid, blob in db.execute(f'SELECT id, tile_data FROM "{name}"').fetchall():
                gdal.FileFromMemBuffer("/vsimem/tile.png", bytes(blob))
                gdal.Translate("/vsimem/tile.webp", "/vsimem/tile.png", format="WEBP", creationOptions=["LOSSLESS=TRUE"])
                data = gdal.VSIFOpenL("/vsimem/tile.webp", "rb")
                gdal.VSIFSeekL(data, 0, 2)
                size = gdal.VSIFTellL(data)
                gdal.VSIFSeekL(data, 0, 0)
                webp = gdal.VSIFReadL(1, size, data)
                gdal.VSIFCloseL(data)
                db.execute(f'UPDATE "{name}" SET tile_data = ? WHERE id = ?', (webp, rowid))
            db.commit()
        gdal.Unlink("/vsimem/tile.png")
        gdal.Unlink("/vsimem/tile.webp")
    if name == "png_rgba_missing":
        # One more tile missing, of the full resolution and of the first overview.
        with closing(sqlite3.connect(path)) as db:
            top = db.execute("SELECT max(zoom_level) FROM gpkg_tile_matrix").fetchone()[0]
            db.execute(f'DELETE FROM "{name}" WHERE zoom_level = ? AND tile_column = 1 AND tile_row = 1', (top,))
            db.execute(f'DELETE FROM "{name}" WHERE zoom_level = ? AND tile_column = 0 AND tile_row = 0', (top - 1,))
            db.commit()
    return path


def differences(actual, expected):
    """The largest absolute difference of each band, or why the arrays cannot be compared."""
    actual = np.asarray(actual)
    expected = np.asarray(expected)
    if expected.ndim == 2:
        expected = expected[None]
    if actual.ndim == 2:
        actual = actual[None]
    if actual.shape != expected.shape:
        return f"shape {actual.shape} != {expected.shape}"
    return [int(np.abs(a.astype(np.int64) - e.astype(np.int64)).max()) for a, e in zip(actual, expected)]


def compare(path):
    """Compares a fixture's reads with GDAL's.

    Returns:
        `(status, detail)`: `identical` when every sample is equal.
    """
    ref = gdal.Open(str(path))
    raster = terrio.open_raster(str(path), lazy=True)
    band = ref.GetRasterBand(1)
    expected_overviews = [(band.GetOverview(i).XSize, band.GetOverview(i).YSize) for i in range(band.GetOverviewCount())]
    header = {
        "size": ((raster.width, raster.height, raster.count), (ref.RasterXSize, ref.RasterYSize, ref.RasterCount)),
        "geotransform": (tuple(raster.transform), ref.GetGeoTransform()),
        "overviews": ([tuple(o) for o in raster.overviews], expected_overviews),
        "nodata": ((raster.nodata,), (band.GetNoDataValue(),)),
    }
    same = {key: tuple(a) == tuple(e) for key, (a, e) in header.items()}
    same["geotransform"] = np.allclose(*header["geotransform"], rtol=0, atol=1e-9)
    problems = [f"{key} {a} != {e}" for key, (a, e) in header.items() if not same[key]]
    if problems:
        return "differs", "; ".join(problems)
    w, h = ref.RasterXSize, ref.RasterYSize
    reads = {
        "whole": (raster.read(), ref.ReadAsArray()),
        "window": (raster.read(window=WINDOW), ref.ReadAsArray(*WINDOW)),
        "decimated by 8": (
            raster.read_resampled((w // 8, h // 8)),
            ref.ReadAsArray(buf_xsize=w // 8, buf_ysize=h // 8, resample_alg=gdal.GRIORA_NearestNeighbour),
        ),
    }
    for i, (ow, oh) in enumerate(expected_overviews):
        ov = np.stack([ref.GetRasterBand(b + 1).GetOverview(i).ReadAsArray() for b in range(ref.RasterCount)])
        reads[f"overview {i} ({ow} x {oh})"] = (raster.read(overview=i), ov)
    details = []
    worst = 0
    for label, (actual, expected) in reads.items():
        diff = differences(actual, expected)
        if isinstance(diff, str):
            return "differs", f"{label}: {diff}"
        worst = max(worst, *diff)
        details.append(f"{label} max |diff| per band {diff}")
    status = "identical" if worst == 0 else "differs"
    return status, f"{w} x {h} x {ref.RasterCount}, overviews {expected_overviews}; " + "; ".join(details)


def main():
    """Report every fixture's comparison, failing on differences or infrastructure errors."""
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("data", type=Path)
    parser.add_argument("--json", action="store_true")
    args = parser.parse_args()
    source = args.data / "landsat7.tif"
    results = []
    with tempfile.TemporaryDirectory() as tmp:
        for name in FIXTURES:
            try:
                status, detail = compare(write(Path(tmp), str(source), name))
            except Exception as e:  # noqa: BLE001 - every fixture is reported
                status, detail = "error", f"{type(e).__name__}: {e}"
            results.append({"name": name, "status": status, "detail": detail})
    print(json.dumps(results, indent=2) if args.json else "\n".join(f"{r['name']}: {r['status']}: {r['detail']}" for r in results))
    raise SystemExit(any(r["status"] != "identical" for r in results))


if __name__ == "__main__":
    main()
